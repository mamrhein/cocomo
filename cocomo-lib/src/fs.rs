// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Core filesystem traits that every backend implements.
//!
//! # Node-based API
//!
//! The [`NodeFileSystem`] trait operates on opaque [`NodeId`] identifiers.
//! Paths are resolved at entry time via [`NodeFileSystem::resolve_path`],
//! and subsequent operations address node identifiers rather than re-sending
//! the original path. Providers guarantee that a resolved node keeps
//! addressing the entry it resolved to within their own boundary:
//!
//! - Remote providers cache the resolved path and re-issue it to their server
//!   or archive.
//! - The local provider pins every resolved directory node to a
//!   capability-based `cap-std` directory handle and performs file reads,
//!   writes, directory listings, symlink resolution, entry creation, removal,
//!   and renaming relative to the pinned parent or owning handle, opening
//!   final components without following symlinks. Recursive copy and the
//!   cross-filesystem move fallback still traverse paths.
//!
//! Backends may keep path-based helpers as private inherent methods; they
//! are no longer part of the public API.
//!
//! # Read / write split
//!
//! [`NodeFileSystem`] provides read-only operations. [`WritableFileSystem`]
//! extends it with mutations. Read-only providers (archives, Git commits,
//! S3 in read-only mode) implement only the base trait.

use std::{
    ffi::OsStr, fmt::Debug, hash::Hash, ops::Range, path::Path, pin::Pin,
    sync::Arc,
};

use async_trait::async_trait;
use bytes::{Bytes, BytesMut};
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt};
use serde::{Deserialize, Serialize};

use crate::{
    error::{FsError, FsOperation, Result},
    file::FsFile,
    identity::{DirId, FileId, FileSystemId, NodeId},
    meta::Metadata,
    node::Node,
    scan::ScanWarning,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------

/// The built-in default of [`CopyOptions::max_transfer_size`]: one
/// gibibyte per transferred file.
///
/// The default is a bounded value, so the guard is active unless the
/// caller opts out explicitly; [`u64::MAX`] lifts the limit entirely.
pub const DEFAULT_MAX_TRANSFER_SIZE: u64 = 1024 * 1024 * 1024;

/// Mode for opening a file.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum OpenMode {
    /// Open for reading.
    Read,
    /// Open for writing. Creates the file or truncates if it exists.
    Write,
    /// Open for appending. Creates the file if it does not exist.
    /// Implementations must not write through a symlink sitting at the
    /// path; the local implementation refuses such a path.
    Append,
}

/// Options for copy operations, modeled after the POSIX `cp` command.
///
/// Options that a backend cannot support (e.g. links or modes on object
/// stores without such concepts) are ignored; support is never an error.
#[derive(Clone, Copy, Debug, Eq, PartialEq, Deserialize, Serialize)]
pub struct CopyOptions {
    /// Copy symbolic links as symbolic links rather than copying the files
    /// they point to, and preserve hard links between source files in the
    /// copies (like `cp -d`).
    #[serde(default = "default_true")]
    pub preserve_links: bool,
    /// Preserve attributes relevant to access permissions: file mode bits
    /// and, best-effort, ACLs and extended attributes. Copying them is
    /// never an error: anything that cannot be copied is skipped.
    #[serde(default)]
    pub preserve_mode: bool,
    /// Preserve all available timestamps (creation, last access, last
    /// modification).
    #[serde(default = "default_true")]
    pub preserve_timestamps: bool,
    /// Maximum size in bytes of a single file transferred by a copy.
    ///
    /// A transfer that grows past this limit fails with
    /// [`FsError::InvalidArgument`] instead of continuing, bounding what
    /// a sync can write from a hostile or misconfigured source.
    /// [`u64::MAX`] lifts the limit entirely. The default is bounded
    /// (see [`DEFAULT_MAX_TRANSFER_SIZE`]) so the guard is on unless
    /// the caller opts out explicitly.
    #[serde(default = "default_max_transfer_size")]
    pub max_transfer_size: u64,
}

impl Default for CopyOptions {
    fn default() -> Self {
        Self {
            preserve_links: true,
            preserve_mode: false,
            preserve_timestamps: true,
            max_transfer_size: DEFAULT_MAX_TRANSFER_SIZE,
        }
    }
}

fn default_true() -> bool {
    true
}

fn default_max_transfer_size() -> u64 {
    DEFAULT_MAX_TRANSFER_SIZE
}

/// A single directory entry returned by a backend's path-based `read_dir`
/// helper.
#[derive(Clone, Debug, Eq, PartialEq)]
// Only constructed by backend `read_dir` helpers, which the node API does
// not delegate to; exercised by backend unit tests.
#[allow(dead_code)]
pub(crate) struct DirEntryMeta {
    /// File or directory name (not the full path).
    pub name: String,
    /// Metadata for this entry.
    pub meta: Metadata,
}

/// A stream of directory entries. Used by path-based `read_dir` helpers to
/// handle large directories without loading all entries into memory at once.
#[allow(dead_code)]
pub(crate) type DirStream<'a> =
    Pin<Box<dyn Stream<Item = Result<DirEntryMeta>> + Send + 'a>>;

// ---------------------------------------------------------------------------
// NodeFileSystem trait
// ---------------------------------------------------------------------------

/// A node-oriented filesystem abstraction.
///
/// All operations use opaque [`NodeId`] identifiers. Paths are resolved at
/// entry time via [`NodeFileSystem::resolve_path`], and all subsequent I/O
/// uses node identifiers to avoid TOCTOU races.
#[async_trait]
pub trait NodeFileSystem: Send + Sync {
    /// Concrete type used to identify this filesystem instance.
    type FsId: Copy + Eq + Hash + Debug + Default;

    /// Concrete type used to identify nodes within this filesystem.
    ///
    /// Node identifiers travel across thread boundaries (they are held
    /// across `await` points and inside `Send` streams), hence the `Send`
    /// bound.
    type Nid: Copy + Eq + Hash + Debug + Default + Send;

    /// Return the filesystem instance identifier.
    fn id(&self) -> FileSystemId<Self::FsId>;

    /// Return a human-readable label for this provider instance.
    fn label(&self) -> &str;

    /// Whether this provider addresses a local filesystem.
    ///
    /// Transfer logic uses this to decide how much to trust symlink
    /// targets: a local tree sits under the same user's authority, while
    /// a remote provider (FTP, SFTP, ZIP) may ship links that dangle or
    /// point outside the destination root. Defaults to `false`, so new
    /// providers are treated as untrusted until they say otherwise.
    fn is_local(&self) -> bool {
        false
    }

    /// Return non-fatal warnings collected while preparing this filesystem,
    /// such as archive entries rejected while opening the provider.
    ///
    /// Providers without such diagnostics use the default implementation and
    /// return an empty vector.
    fn scan_warnings(&self) -> Vec<ScanWarning> {
        Vec::new()
    }

    // ── Resolution (path -> node, the entry point) ──

    /// Resolve an absolute path to a node identifier, creating a cached
    /// [`Node`] entry if it does not exist yet.
    async fn resolve_path(&self, path: &Path) -> Result<NodeId<Self::Nid>>;

    /// Resolve the symlink target to a node identifier. Returns the node
    /// ID of the target (following the link), not the symlink itself.
    async fn resolve_symlink(
        &self,
        id: NodeId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>>;

    // ── Node access ──

    /// Return the cached node for the given identifier.
    ///
    /// Returns [`FsError::NotFound`] if the node does not exist in the cache,
    /// and [`FsError::StaleNode`] if the node has been tombstoned.
    fn get_node(&self, id: NodeId<Self::Nid>) -> Result<Arc<Node>>;

    /// Return the cached metadata for a node without resolving a path.
    fn node_metadata(&self, id: NodeId<Self::Nid>) -> Result<Metadata>;

    /// Store a content hash on a file node.
    ///
    /// This is a metadata update, not a file-system write. Read-only providers
    /// can still implement it to cache hashes in memory.
    fn set_node_hash(&self, id: NodeId<Self::Nid>, hash: String)
    -> Result<()>;

    // ── Directory traversal ──

    /// Populate the children of a directory node. If the children have
    /// already been resolved, this is a no-op.
    async fn read_dir_node(&self, id: DirId<Self::Nid>) -> Result<()>;

    // ── File I/O ──

    /// Open a file for I/O. The returned handle owns the open descriptor.
    async fn open_node(
        &self,
        id: FileId<Self::Nid>,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>>;

    /// Read file content in a single call. `range` is optional for sparse
    /// reads. For large files prefer [`NodeFileSystem::read_stream_node`]
    /// instead.
    async fn read_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Bytes>;

    /// Read file content as a stream. Suitable for large files and
    /// streaming comparison or hashing.
    async fn read_stream_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>>;

    // ── Path conveniences ──

    /// Resolve `path` to a node and return its metadata.
    ///
    /// Convenience for callers that still address nodes by path: the path
    /// is resolved exactly once here, then the metadata is read from the
    /// cached node.
    async fn metadata_path(&self, path: &Path) -> Result<Metadata> {
        let id = self.resolve_path(path).await?;
        self.node_metadata(id)
    }

    /// Resolve `path` to a node and read the file's content in a single
    /// call.
    ///
    /// Convenience for callers that still address files by path: the path
    /// is resolved exactly once here, then all I/O goes through the node
    /// identifier. `range` is optional for sparse reads.
    async fn read_path(
        &self,
        path: &Path,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        let id = self.resolve_path(path).await?;
        self.read_node(FileId::new(*id.get()), range).await
    }
}

// ---------------------------------------------------------------------------
// WritableFileSystem trait (node-based, write operations)
// ---------------------------------------------------------------------------

/// Extension trait for filesystems that support write operations.
///
/// Providers that are read-only (archives, Git commits) implement only
/// [`NodeFileSystem`].
#[async_trait]
pub trait WritableFileSystem: NodeFileSystem {
    /// Check whether this filesystem accepts the given mutating operation.
    ///
    /// Backends that implement this trait directly always allow writes and
    /// keep the default `Ok(())`. Composite providers that wrap read-only
    /// variants alongside writable backends override this hook so a batch
    /// touching a read-only destination is rejected once, before any item
    /// runs.
    fn check_writable(&self, _operation: FsOperation) -> Result<()> {
        Ok(())
    }

    // ── Node creation ──

    /// Create a new empty file in the given parent directory.
    ///
    /// Local implementations create the entry exclusively: an existing
    /// entry at `name` is refused instead of truncated, and a symlink at
    /// that name is refused with [`FsError::SymlinkNotAllowed`] instead
    /// of followed. Callers that want replace semantics remove an
    /// existing entry first.
    async fn create_file(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<FileId<Self::Nid>>;

    /// Create a new directory in the given parent directory.
    async fn create_dir_node(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<DirId<Self::Nid>>;

    /// Create a new symbolic link in the given parent directory.
    async fn create_symlink(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
        target: &Path,
    ) -> Result<NodeId<Self::Nid>>;

    // ── Write I/O ──

    /// Write data to a file.
    async fn write_node(
        &self,
        id: FileId<Self::Nid>,
        data: Bytes,
    ) -> Result<()>;

    /// Write a file's content from a stream, replacing the file's whole
    /// content.
    ///
    /// The destination receives the chunks as the stream produces them,
    /// so a large transfer never accumulates the whole file in memory.
    /// The stream replaces the content like [`WritableFileSystem::write_node`]
    /// does: an empty stream yields an empty file.
    ///
    /// The default implementation collects the chunks and delegates to
    /// [`WritableFileSystem::write_node`]; backends with a native
    /// streaming write path should override it to keep the transfer
    /// bounded.
    async fn write_stream_node(
        &self,
        id: FileId<Self::Nid>,
        chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
    ) -> Result<()> {
        let mut chunks = chunks;
        let mut content = BytesMut::new();
        while let Some(chunk) = chunks.next().await {
            content.extend_from_slice(&chunk?);
        }
        self.write_node(id, content.freeze()).await
    }

    /// Flush any buffered writes for the given file.
    async fn flush_node(&self, id: FileId<Self::Nid>) -> Result<()>;

    // ── High-level operations ──

    /// Delete a file or empty directory.
    async fn remove_node(&self, id: NodeId<Self::Nid>) -> Result<()>;

    /// Delete a file or directory recursively.
    async fn remove_all_node(&self, id: NodeId<Self::Nid>) -> Result<()>;

    /// Rename a node within its parent directory.
    async fn rename_node(
        &self,
        id: NodeId<Self::Nid>,
        new_name: &OsStr,
    ) -> Result<()>;

    /// Set the modification time of a node.
    ///
    /// Providers that cannot update timestamps keep this default
    /// implementation, which returns an [`FsError::Io`] naming the
    /// operation and node path.
    async fn set_mtime(
        &self,
        id: NodeId<Self::Nid>,
        _modified: DateTime<Utc>,
    ) -> Result<()> {
        let path = self.get_node(id)?.path().to_path_buf();
        Err(FsError::Io {
            operation: FsOperation::SetMtime,
            path,
            message: format!(
                "{} does not support setting modification times",
                self.label()
            ),
        })
    }

    /// Exchange the locations of two nodes within the same filesystem.
    ///
    /// Providers that cannot exchange entries keep this default
    /// implementation, which returns an [`FsError::Io`] naming the
    /// operation and node path.
    async fn exchange_node(
        &self,
        a: NodeId<Self::Nid>,
        _b: NodeId<Self::Nid>,
    ) -> Result<()> {
        let path = self.get_node(a)?.path().to_path_buf();
        Err(FsError::Io {
            operation: FsOperation::Exchange,
            path,
            message: format!(
                "{} does not support exchanging entries",
                self.label()
            ),
        })
    }

    /// Copy a node into a different directory within the same filesystem.
    ///
    /// `options` selects the POSIX `cp`-like preservation behavior; see
    /// [`CopyOptions`]. Backends without the corresponding concepts ignore
    /// the inapplicable options.
    async fn copy_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
        options: &CopyOptions,
    ) -> Result<NodeId<Self::Nid>>;

    /// Move a node into a different directory within the same filesystem.
    async fn move_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>>;
}
