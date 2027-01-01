// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Local filesystem provider using `fs_err::tokio` for rich error context
//! and `tokio` for async I/O.
//!
//! # Pinned directory handles
//!
//! Resolved directory nodes own capability-based `cap-std` directory handles
//! (`Dir`), kept in a per-node table and dropped when a node is tombstoned or
//! removed. Path resolution walks from a root handle with no-follow
//! directory opens, pinning each directory inode along the way. Reads,
//! writes, directory listings, symlink resolution, entry creation, removal,
//! and renaming then operate relative to the pinned parent or owning handle,
//! with final components opened without following symlinks, so a directory
//! component swapped for a symlink after resolution cannot redirect them
//! outside the pinned tree. Recursive copy and the cross-filesystem move
//! fallback still use path-based traversal.

use std::{
    collections::HashMap,
    env,
    ffi::{OsStr, OsString},
    fs, io,
    ops::Range,
    path::{Component, Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
    time::SystemTime,
};

use async_trait::async_trait;
use bytes::Bytes;
use cap_fs_ext::{
    DirExt, FollowSymlinks, OpenOptionsFollowExt, OpenOptionsMaybeDirExt,
};
use cap_std::{
    ambient_authority,
    fs::{Dir, OpenOptions as CapOpenOptions},
};
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt, stream};
use parking_lot::RwLock;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, ReadBuf};

use crate::{
    atomic::{FilePermissions, temp_file_name},
    error::{FsError, FsOperation, Result, wrap},
    file::FsFile,
    fs::{
        CopyOptions, DirEntryMeta, DirStream, NodeFileSystem, OpenMode,
        WritableFileSystem,
    },
    identity::{DirId, FileId, FileSystemId, NodeId},
    meta::Metadata,
    node::{Node, NodeKind, SymlinkTarget, UserPermissions},
    node_cache::NodeCache,
    profile::ProviderType,
    provider::ProviderKey,
};

/// A file handle backed by a local `tokio::fs::File`.
pub struct LocalFile {
    inner: tokio::fs::File,
    meta: Metadata,
    /// If writing via a temp file, the temp file to rename on Drop.
    temp: Option<PinnedTempTarget>,
}

#[async_trait]
impl FsFile for LocalFile {
    fn metadata(&self) -> &Metadata {
        &self.meta
    }

    async fn flush(&mut self) -> Result<()> {
        self.inner.flush().await.map_err(|e| {
            wrap(
                e,
                crate::error::FsOperation::Write,
                PathBuf::from("(local file handle)"),
            )
        })
    }
}

impl Drop for LocalFile {
    fn drop(&mut self) {
        // Commit the temp file to the target path if we have one. `tokio`'s
        // `File` writes straight to the descriptor, so the bytes are in the
        // kernel by the time the rename publishes them; on Unix renaming an
        // open file works fine.
        if let Some(temp) = self.temp.take() {
            let _ = temp.commit();
        }
    }
}

impl AsyncRead for LocalFile {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for LocalFile {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        // Flush the underlying file. The atomic rename is handled by
        // Drop, which is always invoked regardless of whether shutdown
        // is called explicitly.
        let this = self.get_mut();
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

/// An atomic write in progress inside a pinned directory handle.
///
/// The temporary file is created, synced, and renamed over its target
/// relative to the pinned parent directory, so a swapped ancestor path
/// cannot redirect the write.
struct PinnedTempTarget {
    parent: Arc<Dir>,
    temp_name: OsString,
    target_name: OsString,
    target_path: PathBuf,
    source: Option<cap_std::fs::Metadata>,
    perms: FilePermissions,
}

impl PinnedTempTarget {
    /// Create a fresh temporary file for an atomic write of `target_name`
    /// in `parent`.
    fn create(
        parent: &Arc<Dir>,
        target_name: &OsStr,
        target_path: &Path,
        perms: FilePermissions,
    ) -> io::Result<(Self, cap_std::fs::File)> {
        // A symlink is described by its own metadata: the rename replaces
        // the link, it never writes through it.
        let source = match parent.symlink_metadata(target_name) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let mut last_err = None;
        for _ in 0..4 {
            let temp_name = temp_file_name(target_name)?;
            let mut opts = CapOpenOptions::new();
            opts.write(true).create_new(true).follow(FollowSymlinks::No);
            #[cfg(unix)]
            {
                use cap_std::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            match parent.open_with(&temp_name, &opts) {
                Ok(file) => {
                    return Ok((
                        Self {
                            parent: Arc::clone(parent),
                            temp_name,
                            target_name: target_name.to_os_string(),
                            target_path: target_path.to_path_buf(),
                            source,
                            perms,
                        },
                        file,
                    ));
                }
                Err(e) => {
                    if e.kind() != io::ErrorKind::AlreadyExists {
                        return Err(e);
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "temporary file name collision",
            )
        }))
    }

    /// Rename the temporary file over the target, the atomic publication
    /// point of the write.
    fn commit(&self) -> io::Result<()> {
        self.apply_permissions();
        match self.parent.rename(
            &self.temp_name,
            &self.parent,
            &self.target_name,
        ) {
            Ok(()) => {
                #[cfg(unix)]
                if self.perms == FilePermissions::Private {
                    self.verify_owner_only()?;
                }
                Ok(())
            }
            Err(e) => {
                // A rename that cannot happen (the target is a directory,
                // say) must not leave the temp file behind.
                self.cleanup();
                Err(e)
            }
        }
    }

    /// Discard the temporary file after a failed write.
    fn cleanup(&self) {
        let _ = self.parent.remove_file_or_symlink(&self.temp_name);
    }

    /// Give the temp file the access attributes the target must end up
    /// with.
    fn apply_permissions(&self) {
        #[cfg(unix)]
        {
            use cap_std::fs::{MetadataExt, Permissions, PermissionsExt};
            let preserved = match self.perms {
                FilePermissions::Preserve => {
                    self.source.as_ref().map(|m| m.mode() & 0o7777)
                }
                FilePermissions::Private => None,
            };
            let mode = preserved.unwrap_or(0o600);
            let _ = self.parent.set_permissions(
                &self.temp_name,
                Permissions::from_mode(mode),
            );
            if preserved.is_some()
                && self.source.as_ref().is_some_and(|m| m.is_file())
            {
                self.copy_xattrs();
            }
        }
        #[cfg(not(unix))]
        match (self.perms, &self.source) {
            // Only the read-only flag is representable on this platform.
            (FilePermissions::Preserve, Some(meta)) => {
                let _ = self
                    .parent
                    .set_permissions(&self.temp_name, meta.permissions());
            }
            _ => {}
        }
    }

    /// Best-effort copy of the replaced file's xattrs and ACLs to the temp
    /// file using open descriptors relative to the pinned directory.
    #[cfg(unix)]
    fn copy_xattrs(&self) {
        let mut opts = CapOpenOptions::new();
        opts.read(true).follow(FollowSymlinks::No);
        let Ok(src) = self.parent.open_with(&self.target_name, &opts) else {
            return;
        };
        let Ok(dst) = self.parent.open_with(&self.temp_name, &opts) else {
            return;
        };
        copy_xattrs_fd(&src.into_std(), &dst.into_std());
    }

    /// Verify that a private file ended up owner-read/write only.
    #[cfg(unix)]
    fn verify_owner_only(&self) -> io::Result<()> {
        use cap_std::fs::MetadataExt;
        let mode =
            self.parent.symlink_metadata(&self.target_name)?.mode() & 0o777;
        if mode != 0o600 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "{} is {:04o}, not owner-read/write only (0600); its \
                     filesystem does not support POSIX permissions",
                    self.target_path.display(),
                    mode
                ),
            ));
        }
        Ok(())
    }
}

/// Copy user extended attributes and POSIX ACLs between open files.
#[cfg(unix)]
fn copy_xattrs_fd(src: &fs::File, dst: &fs::File) {
    use xattr::FileExt;
    const ACL_XATTRS: [&str; 2] =
        ["system.posix_acl_access", "system.posix_acl_default"];
    let Ok(names) = src.list_xattr() else { return };
    for name in names {
        let name_str = name.to_string_lossy();
        let copyable = name_str.starts_with("user.")
            || ACL_XATTRS.contains(&name_str.as_ref());
        if !copyable {
            continue;
        }
        if let Ok(Some(value)) = src.get_xattr(&name) {
            let _ = dst.set_xattr(&name, &value);
        }
    }
}

/// Concrete node ID type for the local filesystem provider.
pub type LocalNodeId = NodeId<u64>;

/// Concrete directory ID type for the local filesystem provider.
pub type LocalDirId = DirId<u64>;

/// Concrete file ID type for the local filesystem provider.
pub type LocalFileId = FileId<u64>;

/// Local filesystem provider.
///
/// Uses `fs_err::tokio` for filesystem operations to get rich error context,
/// and `walkdir` for directory traversal with inode-based cycle detection.
///
/// # Node cache
///
/// Every resolved path is cached as a [`Node`] keyed by a monotonically
/// increasing [`u64`] identifier. A reverse lookup map maintains path → ID
/// mappings. Deleted nodes are tombstoned rather than removed from the cache,
/// so stale identifiers return [`FsError::StaleNode`] instead of silently
/// resolving to new nodes.
pub struct LocalFs {
    /// Human-readable label for this provider instance.
    label: String,
    /// Structured identity of the source this instance was built from.
    key: ProviderKey,
    /// Filesystem instance identifier (device ID on unix, volume serial on
    /// windows).
    fs_id: FileSystemId<u64>,
    /// Node ID cache keyed by path and ID.
    cache: NodeCache,
    /// Pinned directory handles keyed by directory node ID.
    handles: RwLock<HashMap<u64, Arc<Dir>>>,
}

/// Filesystem snapshot of one directory entry gathered on the blocking pool.
struct ScannedDirEntry {
    name: OsString,
    path: PathBuf,
    meta: cap_std::fs::Metadata,
    symlink_target: Option<PathBuf>,
    child_dir: Option<Arc<Dir>>,
}

/// Filesystem results of scanning a directory node, returned from the
/// blocking pool before any cache state is updated.
struct ScannedDir {
    new_handle: Option<Arc<Dir>>,
    entries: Vec<ScannedDirEntry>,
}

impl LocalFs {
    /// Create a new default-provider `LocalFs` with the given label.
    ///
    /// The filesystem identifier is derived from the current working
    /// directory's device ID on unix, or a default value on other
    /// platforms.
    pub fn new(label: impl Into<String>) -> Self {
        Self::with_key(
            label,
            ProviderKey::default_provider(ProviderType::Local),
        )
    }

    /// Create a new `LocalFs` with an explicit display `label` and
    /// structural [`key`][ProviderKey].
    pub fn with_key(label: impl Into<String>, key: ProviderKey) -> Self {
        let fs_id = detect_device_id();
        Self {
            label: label.into(),
            key,
            fs_id: FileSystemId::new(fs_id),
            cache: NodeCache::new(),
            handles: RwLock::new(HashMap::new()),
        }
    }

    /// Return the structured key naming the source of this instance.
    pub fn provider_key(&self) -> &ProviderKey {
        &self.key
    }

    /// Build crate [`Metadata`] from capability-based OS metadata.
    fn cap_os_metadata(meta: &cap_std::fs::Metadata) -> Metadata {
        let (ino, dev) = platform_ids_cap(meta);
        let perms = platform_permissions_cap(meta);
        let created = meta
            .created()
            .ok()
            .map(|t| DateTime::<Utc>::from(t.into_std()));
        Metadata {
            size: meta.len(),
            created,
            modified: to_utc(meta.modified().ok().map(|t| t.into_std())),
            is_dir: meta.is_dir(),
            is_symlink: meta.is_symlink(),
            inode: Some(ino),
            device_id: Some(dev),
            permissions: perms,
        }
    }

    /// Refresh cached metadata from capability-based OS metadata.
    fn refresh_cached_metadata_cap(
        &self,
        id: u64,
        meta: &cap_std::fs::Metadata,
    ) {
        let metadata = Self::cap_os_metadata(meta);
        self.cache.modify(id, |node| node.set_metadata(metadata));
    }

    /// Rename `name` in `parent` to `new_name` in `new_parent` and update
    /// the cached node `id` from the first path to the second.
    fn rename_cached(
        &self,
        parent: &Dir,
        name: &OsStr,
        new_parent: &Dir,
        new_name: &OsStr,
        paths: (&Path, &Path),
        id: u64,
    ) -> io::Result<()> {
        parent.rename(name, new_parent, new_name)?;
        self.cache.rename_path(paths.0, paths.1, id);
        Ok(())
    }

    /// Return a temporary sibling name in `parent` that does not exist yet.
    fn unique_temp_sibling(
        parent: &Dir,
        base_name: &OsStr,
    ) -> io::Result<OsString> {
        for _ in 0..4 {
            let name = temp_file_name(base_name)?;
            match parent.symlink_metadata(&name) {
                Err(e) if e.kind() == io::ErrorKind::NotFound => {
                    return Ok(name);
                }
                Ok(_) => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            "temporary name collision",
        ))
    }

    /// Build a [`Node`] from already extracted metadata and symlink target.
    fn build_node_from_parts(
        name: OsString,
        path: PathBuf,
        metadata: Metadata,
        symlink_target: Option<PathBuf>,
        parent_id: Option<u64>,
    ) -> Node {
        if metadata.is_symlink {
            Node::symlink(
                name,
                path,
                metadata,
                SymlinkTarget::new(symlink_target.unwrap_or_default()),
            )
            .with_parent(parent_id)
        } else if metadata.is_dir {
            Node::directory(name, path, metadata).with_parent(parent_id)
        } else {
            Node::file(name, path, metadata).with_parent(parent_id)
        }
    }

    /// Build a [`Node`] from metadata obtained relative to a pinned
    /// directory handle.
    fn build_node_pinned(
        parent: &Dir,
        name: &OsStr,
        path: &Path,
        meta: &cap_std::fs::Metadata,
        parent_id: Option<u64>,
    ) -> Node {
        let metadata = Self::cap_os_metadata(meta);
        let symlink_target = if metadata.is_symlink {
            Some(parent.read_link_contents(name).unwrap_or_default())
        } else {
            None
        };
        Self::build_node_from_parts(
            name.to_os_string(),
            path.to_path_buf(),
            metadata,
            symlink_target,
            parent_id,
        )
    }

    /// Return the pinned directory handle for node `id`, if present.
    fn dir_handle(&self, id: u64) -> Option<Arc<Dir>> {
        self.handles.read().get(&id).cloned()
    }

    /// Store `dir` as the pinned handle for node `id`.
    fn store_dir_handle(&self, id: u64, dir: Arc<Dir>) {
        self.handles.write().insert(id, dir);
    }

    /// Drop the pinned handle for node `id`.
    fn remove_dir_handle(&self, id: u64) {
        self.handles.write().remove(&id);
    }

    /// Drop pinned handles for all nodes in `ids`.
    fn remove_dir_handles(&self, ids: impl IntoIterator<Item = u64>) {
        let mut handles = self.handles.write();
        for id in ids {
            handles.remove(&id);
        }
    }

    /// Cache a newly built node or refresh the metadata of an existing
    /// one, preserving the node identity.
    fn register_node(&self, node: Node) -> Result<u64> {
        let path = node.path().to_path_buf();
        if let Some(id) = self.cache.lookup_path(&path) {
            match self.cache.get(id) {
                Some(existing) if existing.is_deleted() => {
                    return Err(FsError::StaleNode);
                }
                Some(_) => {
                    let metadata = node.metadata().clone();
                    self.cache.modify(id, |n| n.set_metadata(metadata));
                    return Ok(id);
                }
                None => return Err(FsError::not_found(path)),
            }
        }
        Ok(self.cache.cache_node(node))
    }

    /// Return the pinned directory handle for directory node `id`.
    fn dir_handle_for_node(&self, id: u64, node: &Node) -> Result<Arc<Dir>> {
        if let Some(handle) = self.dir_handle(id) {
            return Ok(handle);
        }
        let (parent, name) = self.pinned_parent(node)?;
        let dir = parent.open_dir_nofollow(&name).map_err(|e| {
            wrap(e, FsOperation::ReadDir, node.path().to_path_buf())
        })?;
        let handle = Arc::new(dir);
        self.store_dir_handle(id, Arc::clone(&handle));
        Ok(handle)
    }

    /// Return the pinned parent directory handle and entry name for `node`.
    fn pinned_parent(&self, node: &Node) -> Result<(Arc<Dir>, OsString)> {
        let parent_id = node.parent().ok_or_else(|| FsError::Io {
            operation: FsOperation::Resolve,
            path: node.path().to_path_buf(),
            message: "node has no pinned parent directory".into(),
        })?;
        let parent =
            self.dir_handle(parent_id).ok_or_else(|| FsError::Io {
                operation: FsOperation::Resolve,
                path: node.path().to_path_buf(),
                message: "parent directory handle is not pinned".into(),
            })?;
        Ok((parent, node.name().clone()))
    }

    /// Open `node` for reading relative to its pinned parent without
    /// following a symlink at the final component.
    fn open_pinned_read(&self, node: &Node) -> Result<tokio::fs::File> {
        let mut options = CapOpenOptions::new();
        options.read(true).follow(FollowSymlinks::No);
        let (parent, name) = self.pinned_parent(node)?;
        let file = parent.open_with(&name, &options).map_err(|e| {
            wrap(e, FsOperation::Open, node.path().to_path_buf())
        })?;
        Ok(tokio::fs::File::from_std(file.into_std()))
    }

    /// Open `node` for appending relative to its pinned parent without
    /// following a symlink at the final component.
    fn open_pinned_append(&self, node: &Node) -> Result<tokio::fs::File> {
        let mut options = CapOpenOptions::new();
        options.append(true).create(true).follow(FollowSymlinks::No);
        let (parent, name) = self.pinned_parent(node)?;
        match parent.open_with(&name, &options) {
            Ok(file) => Ok(tokio::fs::File::from_std(file.into_std())),
            Err(e) => Err(Self::pinned_destination_error(
                &parent,
                &name,
                e,
                node.path(),
                FsOperation::Write,
            )),
        }
    }

    /// Map a failed destination open relative to a pinned directory to a
    /// structured error, reporting a symlink at `name` as
    /// [`FsError::SymlinkNotAllowed`].
    fn pinned_destination_error(
        parent: &Dir,
        name: &OsStr,
        e: io::Error,
        path: &Path,
        op: FsOperation,
    ) -> FsError {
        let is_symlink = parent
            .symlink_metadata(name)
            .map(|m| m.is_symlink())
            .unwrap_or(false);
        if is_symlink {
            FsError::SymlinkNotAllowed {
                operation: op,
                path: path.to_path_buf(),
            }
        } else {
            wrap(e, op, path.to_path_buf())
        }
    }

    /// Resolve `abs` by walking from a root directory handle with
    /// no-follow directory opens, caching and pinning each directory
    /// encountered along the way.
    fn resolve_absolute(&self, abs: &Path) -> Result<NodeId<u64>> {
        let root_path = abs.ancestors().last().unwrap_or(Path::new("/"));
        let root_dir = Arc::new(
            Dir::open_ambient_dir(root_path, ambient_authority()).map_err(
                |e| wrap(e, FsOperation::Resolve, abs.to_path_buf()),
            )?,
        );
        let root_meta = root_dir.dir_metadata().map_err(|e| {
            wrap(e, FsOperation::Resolve, root_path.to_path_buf())
        })?;
        let root_node = Self::build_node_pinned(
            &root_dir,
            OsStr::new(""),
            root_path,
            &root_meta,
            None,
        );
        let mut current_id = self.register_node(root_node)?;
        self.store_dir_handle(current_id, Arc::clone(&root_dir));

        let rel = abs.strip_prefix(root_path).map_err(|e| {
            wrap(io::Error::other(e), FsOperation::Resolve, abs.to_path_buf())
        })?;
        let components: Vec<OsString> = rel
            .components()
            .map(|comp| match comp {
                Component::Normal(name) => Ok(name.to_os_string()),
                Component::CurDir => Ok(OsString::new()),
                _ => Err(wrap(
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "invalid path component",
                    ),
                    FsOperation::Resolve,
                    abs.to_path_buf(),
                )),
            })
            .collect::<Result<Vec<_>>>()?;
        let components: Vec<OsString> =
            components.into_iter().filter(|c| !c.is_empty()).collect();

        let mut current_dir = root_dir;
        let mut current_path = root_path.to_path_buf();
        for (idx, name) in components.iter().enumerate() {
            let is_last = idx + 1 == components.len();
            let next_path = current_path.join(name);
            let meta = current_dir.symlink_metadata(name).map_err(|e| {
                wrap(e, FsOperation::Resolve, next_path.clone())
            })?;
            if meta.is_dir() {
                let child_dir =
                    Arc::new(current_dir.open_dir_nofollow(name).map_err(
                        |e| wrap(e, FsOperation::Resolve, next_path.clone()),
                    )?);
                let child_meta = child_dir.dir_metadata().map_err(|e| {
                    wrap(e, FsOperation::Resolve, next_path.clone())
                })?;
                let node = Self::build_node_pinned(
                    &current_dir,
                    name,
                    &next_path,
                    &child_meta,
                    Some(current_id),
                );
                let id = self.register_node(node)?;
                self.store_dir_handle(id, Arc::clone(&child_dir));
                current_id = id;
                current_dir = child_dir;
                current_path = next_path;
            } else if is_last {
                let node = Self::build_node_pinned(
                    &current_dir,
                    name,
                    &next_path,
                    &meta,
                    Some(current_id),
                );
                let id = self.register_node(node)?;
                return Ok(NodeId::new(id));
            } else {
                return Err(wrap(
                    io::Error::new(
                        io::ErrorKind::NotADirectory,
                        "not a directory",
                    ),
                    FsOperation::Resolve,
                    next_path,
                ));
            }
        }
        Ok(NodeId::new(current_id))
    }

    /// Resolve `target` relative to a pinned directory, following `.` and
    /// `..` against the pinned handles rather than the ambient path.
    fn resolve_relative_from(
        &self,
        start_id: u64,
        start_dir: Arc<Dir>,
        start_path: &Path,
        target: &Path,
    ) -> Result<NodeId<u64>> {
        let components: Vec<Component<'_>> = target.components().collect();
        let mut current_id = start_id;
        let mut current_dir = start_dir;
        let mut current_path = start_path.to_path_buf();
        for (idx, comp) in components.iter().enumerate() {
            let is_last = idx + 1 == components.len();
            match comp {
                Component::CurDir => {
                    if is_last {
                        return Ok(NodeId::new(current_id));
                    }
                }
                Component::ParentDir => {
                    let new_path = current_path.parent().ok_or_else(|| {
                        wrap(
                            io::Error::new(
                                io::ErrorKind::InvalidInput,
                                "path escapes filesystem root",
                            ),
                            FsOperation::Resolve,
                            current_path.clone(),
                        )
                    })?;
                    let new_path = new_path.to_path_buf();
                    let parent_id = self
                        .cache
                        .get(current_id)
                        .and_then(|n| n.parent())
                        .ok_or_else(|| {
                            wrap(
                                io::Error::new(
                                    io::ErrorKind::InvalidInput,
                                    "path escapes pinned root",
                                ),
                                FsOperation::Resolve,
                                current_path.clone(),
                            )
                        })?;
                    let new_dir = Arc::new(
                        current_dir
                            .open_parent_dir(ambient_authority())
                            .map_err(|e| {
                                wrap(e, FsOperation::Resolve, new_path.clone())
                            })?,
                    );
                    let meta = new_dir.dir_metadata().map_err(|e| {
                        wrap(e, FsOperation::Resolve, new_path.clone())
                    })?;
                    let grandparent =
                        self.cache.get(parent_id).and_then(|n| n.parent());
                    let name =
                        new_path.file_name().unwrap_or_else(|| OsStr::new(""));
                    let node = Self::build_node_pinned(
                        &new_dir,
                        name,
                        &new_path,
                        &meta,
                        grandparent,
                    );
                    let id = self.register_node(node)?;
                    self.store_dir_handle(id, Arc::clone(&new_dir));
                    current_id = id;
                    current_dir = new_dir;
                    current_path = new_path;
                    if is_last {
                        return Ok(NodeId::new(current_id));
                    }
                }
                Component::Normal(name) => {
                    let next_path = current_path.join(name);
                    let meta =
                        current_dir.symlink_metadata(name).map_err(|e| {
                            wrap(e, FsOperation::Resolve, next_path.clone())
                        })?;
                    if meta.is_dir() {
                        let child_dir = Arc::new(
                            current_dir.open_dir_nofollow(name).map_err(
                                |e| {
                                    wrap(
                                        e,
                                        FsOperation::Resolve,
                                        next_path.clone(),
                                    )
                                },
                            )?,
                        );
                        let child_meta =
                            child_dir.dir_metadata().map_err(|e| {
                                wrap(
                                    e,
                                    FsOperation::Resolve,
                                    next_path.clone(),
                                )
                            })?;
                        let node = Self::build_node_pinned(
                            &current_dir,
                            name,
                            &next_path,
                            &child_meta,
                            Some(current_id),
                        );
                        let id = self.register_node(node)?;
                        self.store_dir_handle(id, Arc::clone(&child_dir));
                        current_id = id;
                        current_dir = child_dir;
                        current_path = next_path;
                        if is_last {
                            return Ok(NodeId::new(current_id));
                        }
                    } else if is_last {
                        let node = Self::build_node_pinned(
                            &current_dir,
                            name,
                            &next_path,
                            &meta,
                            Some(current_id),
                        );
                        let id = self.register_node(node)?;
                        return Ok(NodeId::new(id));
                    } else {
                        return Err(wrap(
                            io::Error::new(
                                io::ErrorKind::NotADirectory,
                                "not a directory",
                            ),
                            FsOperation::Resolve,
                            next_path,
                        ));
                    }
                }
                Component::RootDir | Component::Prefix(_) => {
                    return Err(wrap(
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "unexpected absolute path component",
                        ),
                        FsOperation::Resolve,
                        current_path.clone(),
                    ));
                }
            }
        }
        Ok(NodeId::new(current_id))
    }

    /// Turn `path` into the cache key for it.
    ///
    /// A relative path is anchored at the working directory and `.` and
    /// `..` components are collapsed, so that the same file addressed
    /// relatively and absolutely maps to a single cache entry. Symlinks are
    /// deliberately left unresolved: resolving them would turn a link into
    /// its target and break symlink detection in [`Self::build_node`].
    fn normalize_path(&self, path: &Path) -> Result<PathBuf> {
        let abs = if path.is_absolute() {
            path.to_path_buf()
        } else {
            env::current_dir()
                .map_err(|e| {
                    wrap(e, FsOperation::Resolve, path.to_path_buf())
                })?
                .join(path)
        };
        Ok(lex_normalize(&abs))
    }

    /// Create a temp file in the pinned parent directory for an atomic
    /// write and return it together with an async handle for its content.
    ///
    /// The temp file is created relative to the pinned directory, so a
    /// swapped ancestor path cannot redirect it.
    fn create_temp_file(
        parent: &Arc<Dir>,
        target_name: &OsStr,
        target_path: &Path,
    ) -> Result<(PinnedTempTarget, tokio::fs::File)> {
        let (temp, file) = PinnedTempTarget::create(
            parent,
            target_name,
            target_path,
            FilePermissions::Preserve,
        )
        .map_err(|e| wrap(e, FsOperation::Write, target_path.to_path_buf()))?;
        Ok((temp, tokio::fs::File::from_std(file.into_std())))
    }

    /// Atomically replace `target_name` in the pinned `parent` directory
    /// with `data`.
    fn write_pinned_atomic(
        parent: &Arc<Dir>,
        target_name: &OsStr,
        target_path: &Path,
        data: &[u8],
    ) -> Result<()> {
        let (temp, mut file) = PinnedTempTarget::create(
            parent,
            target_name,
            target_path,
            FilePermissions::Preserve,
        )
        .map_err(|e| wrap(e, FsOperation::Write, target_path.to_path_buf()))?;
        let written = (|| -> io::Result<()> {
            use std::io::Write;
            file.write_all(data)?;
            file.flush()?;
            file.sync_all()?;
            Ok(())
        })();
        drop(file);
        if let Err(e) = written {
            temp.cleanup();
            return Err(wrap(
                e,
                FsOperation::Write,
                target_path.to_path_buf(),
            ));
        }
        temp.commit().map_err(|e| {
            wrap(e, FsOperation::Write, target_path.to_path_buf())
        })
    }

    /// Open the parent directory of a path-based operation and return it
    /// together with the final entry name.
    fn ambient_parent_dir(
        path: &Path,
        op: FsOperation,
    ) -> Result<(Arc<Dir>, OsString)> {
        let parent = match path.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let name = path
            .file_name()
            .ok_or_else(|| {
                wrap(
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "path has no file name",
                    ),
                    op,
                    path.to_path_buf(),
                )
            })?
            .to_os_string();
        let dir = Dir::open_ambient_dir(parent, ambient_authority())
            .map_err(|e| wrap(e, op, path.to_path_buf()))?;
        Ok((Arc::new(dir), name))
    }

    /// Build metadata from a `fs_err::DirEntry`.
    // Only used by `read_dir`, which the node API does not delegate to.
    #[allow(dead_code)]
    fn entry_meta(entry: &fs_err::DirEntry) -> Metadata {
        Self::entry_meta_at(&entry.path())
    }

    /// Build metadata for the directory entry at `path`.
    #[allow(dead_code)]
    fn entry_meta_at(path: &Path) -> Metadata {
        // Use symlink_metadata to detect symlinks without following them.
        let meta = fs_err::symlink_metadata(path).ok();
        if let Some(m) = &meta {
            let is_sym = m.file_type().is_symlink();
            let (ino, dev) = platform_ids(m);
            let perms = platform_permissions(m);
            let created = m.created().ok().map(DateTime::<Utc>::from);
            return Metadata {
                size: m.len(),
                created,
                modified: to_utc(m.modified().ok()),
                is_dir: m.is_dir(),
                is_symlink: is_sym,
                inode: Some(ino),
                device_id: Some(dev),
                permissions: perms,
            };
        }

        // Fallback when stat fails.
        Metadata {
            size: 0,
            created: None,
            modified: DateTime::default(),
            is_dir: false,
            is_symlink: false,
            inode: None,
            device_id: None,
            permissions: UserPermissions::empty(),
        }
    }
}

// ---------------------------------------------------------------------------
// Path normalization
// ---------------------------------------------------------------------------

/// Collapse `.` and `..` components of an absolute path lexically.
///
/// Unlike `canonicalize`, this never touches the filesystem, so symbolic
/// links survive and a not yet existing path can be normalized too. A
/// `..` above the root has nothing to pop and is kept as-is.
fn lex_normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if !out.pop() {
                    // Nothing to pop above a root or a verbatim prefix.
                    out.push(comp.as_os_str());
                }
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Platform-specific inode / device extraction
// ---------------------------------------------------------------------------

#[cfg(unix)]
fn platform_ids(meta: &fs::Metadata) -> (u64, u64) {
    use std::os::unix::fs::MetadataExt;
    (meta.ino(), meta.dev())
}

#[cfg(not(unix))]
fn platform_ids(_meta: &fs::Metadata) -> (u64, u64) {
    // Windows does not expose inodes via std. Return sentinel values.
    (0, 0)
}

#[cfg(unix)]
fn platform_ids_cap(meta: &cap_std::fs::Metadata) -> (u64, u64) {
    use cap_std::fs::MetadataExt;
    (meta.ino(), meta.dev())
}

#[cfg(not(unix))]
fn platform_ids_cap(_meta: &cap_std::fs::Metadata) -> (u64, u64) {
    // Windows does not expose inodes via std. Return sentinel values.
    (0, 0)
}

#[cfg(unix)]
fn platform_permissions(meta: &fs::Metadata) -> UserPermissions {
    use std::os::unix::fs::PermissionsExt;
    let mode = meta.permissions().mode();
    let mut perms = UserPermissions::empty();
    if mode & 0o400 != 0 {
        perms |= UserPermissions::READ;
    }
    if mode & 0o200 != 0 {
        perms |= UserPermissions::WRITE;
    }
    if mode & 0o100 != 0 {
        perms |= UserPermissions::EXEC;
    }
    perms
}

#[cfg(not(unix))]
fn platform_permissions(_meta: &fs::Metadata) -> UserPermissions {
    // Windows permissions are more complex; default to read+write+exec for
    // accessible files.
    UserPermissions::READ | UserPermissions::WRITE | UserPermissions::EXEC
}

#[cfg(unix)]
fn platform_permissions_cap(meta: &cap_std::fs::Metadata) -> UserPermissions {
    use cap_std::fs::MetadataExt;
    let mode = meta.mode();
    let mut perms = UserPermissions::empty();
    if mode & 0o400 != 0 {
        perms |= UserPermissions::READ;
    }
    if mode & 0o200 != 0 {
        perms |= UserPermissions::WRITE;
    }
    if mode & 0o100 != 0 {
        perms |= UserPermissions::EXEC;
    }
    perms
}

#[cfg(not(unix))]
fn platform_permissions_cap(_meta: &cap_std::fs::Metadata) -> UserPermissions {
    UserPermissions::READ | UserPermissions::WRITE | UserPermissions::EXEC
}

fn to_utc(opt: Option<SystemTime>) -> DateTime<Utc> {
    opt.map(DateTime::<Utc>::from).unwrap_or_default()
}

/// Detect the device ID for the current working directory. Used as the
/// filesystem instance identifier for `LocalFs`.
#[cfg(unix)]
fn detect_device_id() -> u64 {
    use std::os::unix::fs::MetadataExt;
    fs_err::metadata(".").map(|m| m.dev()).unwrap_or(0)
}

#[cfg(not(unix))]
fn detect_device_id() -> u64 {
    // Windows: use volume serial of current directory, or a default.
    // For now, return 0. A real implementation would use
    // GetVolumeInformation or similar.
    0
}

// ---------------------------------------------------------------------------
// Path-based operation helpers
//
// These methods back the former `FileSystem` trait. The node impls delegate
// to the ones they need; the rest are only exercised by this module's unit
// tests, hence their `#[allow(dead_code)]` attributes.
// ---------------------------------------------------------------------------

impl LocalFs {
    #[allow(dead_code)]
    pub(crate) async fn metadata(&self, path: &Path) -> Result<Metadata> {
        let meta =
            fs_err::tokio::symlink_metadata(path).await.map_err(|e| {
                wrap(e, crate::error::FsOperation::Open, path.to_path_buf())
            })?;
        let (ino, dev) = platform_ids(&meta);
        let perms = platform_permissions(&meta);
        let created = meta.created().ok().map(DateTime::<Utc>::from);
        Ok(Metadata {
            size: meta.len(),
            created,
            modified: to_utc(meta.modified().ok()),
            is_dir: meta.is_dir(),
            is_symlink: meta.file_type().is_symlink(),
            inode: Some(ino),
            device_id: Some(dev),
            permissions: perms,
        })
    }

    #[allow(dead_code)]
    pub(crate) async fn read_dir(&self, path: &Path) -> Result<DirStream<'_>> {
        let dir_path = path.to_path_buf();
        let scan_path = dir_path.clone();
        let metas = tokio::task::spawn_blocking(move || -> Result<Vec<DirEntryMeta>> {
            let entries = fs_err::read_dir(&scan_path).map_err(|e| {
                wrap(
                    e,
                    crate::error::FsOperation::ReadDir,
                    scan_path.clone(),
                )
            })?;

            Ok(entries
                .filter_map(|entry| {
                    entry.ok().map(|e| DirEntryMeta {
                        name: e.file_name().to_string_lossy().into_owned(),
                        meta: Self::entry_meta(&e),
                    })
                })
                .filter(|e| e.name != "." && e.name != "..")
                .collect())
        })
        .await
        .map_err(|e| {
            wrap(
                io::Error::other(e),
                crate::error::FsOperation::ReadDir,
                dir_path,
            )
        })??;

        let s: DirStream<'_> =
            Box::pin(stream::iter(metas.into_iter().map(Ok)));
        Ok(s)
    }

    #[allow(dead_code)]
    pub(crate) async fn open(
        &self,
        path: &Path,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>> {
        let (file, temp) = match mode {
            OpenMode::Read => {
                let file = tokio::fs::File::open(path).await.map_err(|e| {
                    wrap(
                        e,
                        crate::error::FsOperation::Open,
                        path.to_path_buf(),
                    )
                })?;
                (file, None)
            }
            OpenMode::Write => {
                // Write to a temp file so that the final rename is atomic.
                let (parent, name) =
                    Self::ambient_parent_dir(path, FsOperation::Write)?;
                let (temp, file) =
                    Self::create_temp_file(&parent, &name, path)?;
                (file, Some(temp))
            }
            OpenMode::Append => {
                let (parent, name) =
                    Self::ambient_parent_dir(path, FsOperation::Write)?;
                let mut opts = CapOpenOptions::new();
                opts.append(true).create(true).follow(FollowSymlinks::No);
                match parent.open_with(&name, &opts) {
                    Ok(file) => {
                        (tokio::fs::File::from_std(file.into_std()), None)
                    }
                    Err(e) => {
                        return Err(Self::pinned_destination_error(
                            &parent,
                            &name,
                            e,
                            path,
                            FsOperation::Write,
                        ));
                    }
                }
            }
        };

        // Capture metadata at open time. For temp files we fabricate
        // metadata for a new empty file since the target doesn't exist yet.
        let meta = file.metadata().await.map_err(|e| {
            wrap(e, crate::error::FsOperation::Open, path.to_path_buf())
        })?;
        let (ino, dev) = platform_ids(&meta);
        let perms = platform_permissions(&meta);
        let created = meta.created().ok().map(DateTime::<Utc>::from);
        let metadata = Metadata {
            size: meta.len(),
            created,
            modified: to_utc(meta.modified().ok()),
            is_dir: meta.is_dir(),
            is_symlink: meta.file_type().is_symlink(),
            inode: Some(ino),
            device_id: Some(dev),
            permissions: perms,
        };

        Ok(Box::new(LocalFile {
            inner: file,
            meta: metadata,
            temp,
        }))
    }

    #[allow(dead_code)]
    pub(crate) async fn read(
        &self,
        path: &Path,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        let data = if let Some(r) = range {
            // Validate the range before allocating or seeking.
            if r.start >= r.end {
                return Err(crate::error::FsError::InvalidArgument {
                    operation: crate::error::FsOperation::Read,
                    path: path.to_path_buf(),
                    message: format!(
                        "invalid range: start ({}) must be less than end ({})",
                        r.start, r.end
                    ),
                });
            }

            // For ranged reads, open the file and seek to the start offset.
            let mut file = tokio::fs::File::open(path).await.map_err(|e| {
                wrap(e, crate::error::FsOperation::Read, path.to_path_buf())
            })?;
            let file_meta = file.metadata().await.map_err(|e| {
                wrap(e, crate::error::FsOperation::Read, path.to_path_buf())
            })?;

            // Clamp the range to the actual file size to avoid allocating
            // beyond EOF and then failing on read_exact.
            let file_size = file_meta.len();
            if r.start >= file_size {
                return Ok(Bytes::new());
            }
            let end = std::cmp::min(r.end, file_size);
            let len = (end - r.start) as usize;

            use tokio::io::AsyncSeekExt;
            file.seek(io::SeekFrom::Start(r.start)).await.map_err(|e| {
                wrap(e, crate::error::FsOperation::Read, path.to_path_buf())
            })?;
            let mut reader = tokio::io::BufReader::new(file);
            use tokio::io::AsyncReadExt;
            let mut buf = vec![0u8; len];
            reader.read_exact(&mut buf).await.map_err(|e| {
                wrap(e, crate::error::FsOperation::Read, path.to_path_buf())
            })?;
            Bytes::from(buf)
        } else {
            fs_err::tokio::read(path)
                .await
                .map_err(|e| {
                    wrap(
                        e,
                        crate::error::FsOperation::Read,
                        path.to_path_buf(),
                    )
                })?
                .into()
        };
        Ok(data)
    }

    #[allow(dead_code)]
    pub(crate) async fn read_stream(
        &self,
        path: &Path,
        range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
        // Mirror `read`: validate the range before touching the file, clamp
        // the end to the actual file size, and yield nothing for starts
        // past EOF.
        if let Some(r) = &range
            && r.start >= r.end
        {
            return Err(crate::error::FsError::InvalidArgument {
                operation: crate::error::FsOperation::Read,
                path: path.to_path_buf(),
                message: format!(
                    "invalid range: start ({}) must be less than end ({})",
                    r.start, r.end
                ),
            });
        }
        let mut file = fs_err::tokio::File::open(path).await.map_err(|e| {
            wrap(e, crate::error::FsOperation::Read, path.to_path_buf())
        })?;
        let (start, len) = match range {
            Some(r) => {
                let meta = file.metadata().await.map_err(|e| {
                    wrap(
                        e,
                        crate::error::FsOperation::Read,
                        path.to_path_buf(),
                    )
                })?;
                let file_size = meta.len();
                if r.start >= file_size {
                    return Ok(Box::pin(futures::stream::empty()));
                }
                let end = std::cmp::min(r.end, file_size);
                (r.start, end - r.start)
            }
            None => (0, u64::MAX),
        };
        if start > 0 {
            tokio::io::AsyncSeekExt::seek(
                &mut file,
                io::SeekFrom::Start(start),
            )
            .await
            .map_err(|e| {
                wrap(e, crate::error::FsOperation::Read, path.to_path_buf())
            })?;
        }
        // Owned path for the closure (avoids lifetime issues).
        let path_owned = path.to_path_buf();
        // Read the (possibly bounded) region in fixed-size chunks: the
        // remaining length caps the stream even if the file grows while
        // streaming, and nothing beyond it is ever read.
        Ok(Box::pin(crate::stream::read_to_stream(
            file,
            len,
            move |e| {
                wrap(e, crate::error::FsOperation::Read, path_owned.clone())
            },
        )))
    }

    #[allow(dead_code)]
    pub(crate) async fn write(&self, path: &Path, data: Bytes) -> Result<()> {
        let (parent, name) =
            Self::ambient_parent_dir(path, FsOperation::Write)?;
        Self::write_pinned_atomic(&parent, &name, path, &data)
    }

    #[allow(dead_code)]
    pub(crate) async fn create_dir(&self, path: &Path) -> Result<()> {
        let (parent, name) =
            Self::ambient_parent_dir(path, FsOperation::CreateDir)?;
        parent.create_dir_all(&name).map_err(|e| {
            wrap(e, FsOperation::CreateDir, path.to_path_buf())
        })?;
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) async fn remove(&self, path: &Path) -> Result<()> {
        let (parent, name) =
            Self::ambient_parent_dir(path, FsOperation::Remove)?;
        // Try removing as a file first, then as a directory.
        match parent.remove_file_or_symlink(&name) {
            Ok(()) => Ok(()),
            Err(e) => {
                if e.kind() == io::ErrorKind::IsADirectory {
                    parent.remove_dir(&name).map_err(|e| {
                        wrap(e, FsOperation::Remove, path.to_path_buf())
                    })?;
                    Ok(())
                } else {
                    Err(wrap(e, FsOperation::Remove, path.to_path_buf()))
                }
            }
        }
    }

    #[allow(dead_code)]
    pub(crate) async fn remove_all(&self, path: &Path) -> Result<()> {
        let (parent, name) =
            Self::ambient_parent_dir(path, FsOperation::Remove)?;
        let meta = parent
            .symlink_metadata(&name)
            .map_err(|e| wrap(e, FsOperation::Remove, path.to_path_buf()))?;
        if meta.is_dir() {
            parent.remove_dir_all(&name).map_err(|e| {
                wrap(e, FsOperation::Remove, path.to_path_buf())
            })?;
        } else {
            parent.remove_file_or_symlink(&name).map_err(|e| {
                wrap(e, FsOperation::Remove, path.to_path_buf())
            })?;
        }
        Ok(())
    }

    #[allow(dead_code)]
    pub(crate) async fn rename(&self, src: &Path, dst: &Path) -> Result<()> {
        let (src_parent, src_name) =
            Self::ambient_parent_dir(src, FsOperation::Rename)?;
        let (dst_parent, dst_name) =
            Self::ambient_parent_dir(dst, FsOperation::Rename)?;
        src_parent
            .rename(&src_name, &dst_parent, &dst_name)
            .map_err(|e| wrap(e, FsOperation::Rename, src.to_path_buf()))?;
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// NodeFileSystem implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl NodeFileSystem for LocalFs {
    type FsId = u64;
    type Nid = u64;

    fn id(&self) -> FileSystemId<Self::FsId> {
        self.fs_id
    }

    fn label(&self) -> &str {
        &self.label
    }

    fn is_local(&self) -> bool {
        true
    }

    async fn resolve_path(&self, path: &Path) -> Result<NodeId<Self::Nid>> {
        let abs = self.normalize_path(path)?;
        self.resolve_absolute(&abs)
    }

    async fn resolve_symlink(
        &self,
        id: NodeId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>> {
        let node = self.get_node(id)?;
        let NodeKind::Symlink { target } = node.kind() else {
            return Err(FsError::WrongKind {
                expected: "symlink",
                actual: match node.kind() {
                    NodeKind::Directory { .. } => "directory",
                    NodeKind::File => "file",
                    NodeKind::Symlink { .. } => "symlink",
                    NodeKind::Special => "special",
                },
            });
        };

        if target.path().is_absolute() {
            self.resolve_path(target.path()).await
        } else {
            let parent_id = node.parent().ok_or_else(|| FsError::Io {
                operation: FsOperation::Resolve,
                path: node.path().to_path_buf(),
                message: "symlink has no pinned parent directory".into(),
            })?;
            let parent_dir =
                self.dir_handle(parent_id).ok_or_else(|| FsError::Io {
                    operation: FsOperation::Resolve,
                    path: node.path().to_path_buf(),
                    message: "parent directory handle is not pinned".into(),
                })?;
            let parent_path = node.path().parent().unwrap_or(Path::new("/"));
            self.resolve_relative_from(
                parent_id,
                parent_dir,
                parent_path,
                target.path(),
            )
        }
    }

    fn get_node(&self, id: NodeId<Self::Nid>) -> Result<Arc<Node>> {
        match self.cache.get(*id.get()) {
            Some(node) if node.is_deleted() => Err(FsError::StaleNode),
            Some(node) => Ok(node),
            None => Err(FsError::not_found_with_message(
                PathBuf::from("(unknown node)"),
                "node is not in the cache",
            )),
        }
    }

    fn node_metadata(&self, id: NodeId<Self::Nid>) -> Result<Metadata> {
        let node = self.get_node(id)?;
        Ok(node.metadata().clone())
    }

    fn set_node_hash(
        &self,
        id: NodeId<Self::Nid>,
        hash: String,
    ) -> Result<()> {
        if self.cache.modify(*id.get(), |node| node.set_cached_hash(hash)) {
            Ok(())
        } else {
            Err(FsError::not_found_with_message(
                PathBuf::from("(unknown node)"),
                "node is not in the cache",
            ))
        }
    }

    async fn read_dir_node(&self, dir_id: DirId<Self::Nid>) -> Result<()> {
        let id = *dir_id.get();
        let dir_node = self.get_node(dir_id.as_node_id())?;

        // Verify it is actually a directory.
        if !dir_node.kind().is_directory() {
            return Err(FsError::WrongKind {
                expected: "directory",
                actual: match dir_node.kind() {
                    NodeKind::File => "file",
                    NodeKind::Symlink { .. } => "symlink",
                    NodeKind::Special => "special",
                    NodeKind::Directory { .. } => "directory",
                },
            });
        }

        let dir_path = dir_node.path().to_path_buf();
        let cached_handle = self.dir_handle(id);
        let open_spec = if cached_handle.is_none() {
            Some(self.pinned_parent(&dir_node)?)
        } else {
            None
        };
        let scan_path = dir_path.clone();
        let scanned = tokio::task::spawn_blocking(move || -> Result<ScannedDir> {
            let (dir_handle, new_handle) = match cached_handle {
                Some(handle) => (handle, None),
                None => {
                    let (parent, name) = open_spec.ok_or_else(|| {
                        wrap(
                            io::Error::other("missing directory open spec"),
                            FsOperation::ReadDir,
                            scan_path.clone(),
                        )
                    })?;
                    let dir = Arc::new(parent.open_dir_nofollow(&name).map_err(
                        |e| wrap(e, FsOperation::ReadDir, scan_path.clone()),
                    )?);
                    (Arc::clone(&dir), Some(dir))
                }
            };
            let entries = dir_handle.entries().map_err(|e| {
                wrap(e, FsOperation::ReadDir, scan_path.clone())
            })?;

            let mut scanned_entries = Vec::new();
            for entry_result in entries {
                let entry = entry_result.map_err(|e| {
                    wrap(e, FsOperation::ReadDir, scan_path.clone())
                })?;
                let name = entry.file_name();

                // Skip "." and ".." entries.
                if name == "." || name == ".." {
                    continue;
                }

                let entry_path = scan_path.join(&name);
                let meta = entry.metadata().map_err(|e| {
                    wrap(e, FsOperation::Resolve, entry_path.clone())
                })?;
                if meta.is_dir() {
                    let child_dir = Arc::new(
                        dir_handle.open_dir_nofollow(&name).map_err(|e| {
                            wrap(e, FsOperation::Resolve, entry_path.clone())
                        })?,
                    );
                    let child_meta = child_dir.dir_metadata().map_err(|e| {
                        wrap(e, FsOperation::Resolve, entry_path.clone())
                    })?;
                    let symlink_target = if child_meta.is_symlink() {
                        Some(
                            dir_handle
                                .read_link_contents(&name)
                                .unwrap_or_default(),
                        )
                    } else {
                        None
                    };
                    scanned_entries.push(ScannedDirEntry {
                        name,
                        path: entry_path,
                        meta: child_meta,
                        symlink_target,
                        child_dir: Some(child_dir),
                    });
                } else {
                    let symlink_target = if meta.is_symlink() {
                        Some(
                            dir_handle
                                .read_link_contents(&name)
                                .unwrap_or_default(),
                        )
                    } else {
                        None
                    };
                    scanned_entries.push(ScannedDirEntry {
                        name,
                        path: entry_path,
                        meta,
                        symlink_target,
                        child_dir: None,
                    });
                }
            }

            Ok(ScannedDir {
                new_handle,
                entries: scanned_entries,
            })
        })
        .await
        .map_err(|e| {
            wrap(io::Error::other(e), FsOperation::ReadDir, dir_path)
        })??;

        if let Some(handle) = scanned.new_handle {
            self.store_dir_handle(id, handle);
        }

        let mut child_names = Vec::with_capacity(scanned.entries.len());
        for entry in scanned.entries {
            let ScannedDirEntry {
                name,
                path,
                meta,
                symlink_target,
                child_dir,
            } = entry;
            let metadata = Self::cap_os_metadata(&meta);
            let node = Self::build_node_from_parts(
                name.clone(),
                path,
                metadata,
                symlink_target,
                Some(id),
            );
            if let Some(child_dir) = child_dir {
                let child_id = self.register_node(node)?;
                self.store_dir_handle(child_id, child_dir);
            } else {
                self.register_node(node)?;
            }
            child_names.push(name);
        }

        // Update the directory node's children.
        self.cache.modify(id, |node| node.set_children(child_names));

        Ok(())
    }

    async fn open_node(
        &self,
        id: FileId<Self::Nid>,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>> {
        let node = self.get_node(id.as_node_id())?;
        let path = node.path();

        // Open through the pinned parent directory and capture metadata
        // from the cache.
        let (file, temp) = match mode {
            OpenMode::Read => (self.open_pinned_read(&node)?, None),
            OpenMode::Write => {
                let (parent, name) = self.pinned_parent(&node)?;
                let (temp, file) =
                    Self::create_temp_file(&parent, &name, path)?;
                (file, Some(temp))
            }
            OpenMode::Append => (self.open_pinned_append(&node)?, None),
        };

        Ok(Box::new(LocalFile {
            inner: file,
            meta: node.metadata().clone(),
            temp,
        }))
    }

    async fn read_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        let node = self.get_node(id.as_node_id())?;
        let file = self.open_pinned_read(&node)?;
        read_open_file(file, range, node.path()).await
    }

    async fn read_stream_node(
        &self,
        id: FileId<Self::Nid>,
        _range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
        let node = self.get_node(id.as_node_id())?;
        let path = node.path().to_path_buf();
        if let Some(r) = &_range
            && r.start >= r.end
        {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Read,
                path: path.clone(),
                message: format!(
                    "invalid range: start ({}) must be less than end ({})",
                    r.start, r.end
                ),
            });
        }
        let mut file = self.open_pinned_read(&node)?;
        let (start, len) = match _range {
            Some(r) => {
                let meta = file
                    .metadata()
                    .await
                    .map_err(|e| wrap(e, FsOperation::Read, path.clone()))?;
                let file_size = meta.len();
                if r.start >= file_size {
                    return Ok(Box::pin(futures::stream::empty()));
                }
                let end = std::cmp::min(r.end, file_size);
                (r.start, end - r.start)
            }
            None => (0, u64::MAX),
        };
        if start > 0 {
            tokio::io::AsyncSeekExt::seek(
                &mut file,
                io::SeekFrom::Start(start),
            )
            .await
            .map_err(|e| wrap(e, FsOperation::Read, path.clone()))?;
        }
        Ok(Box::pin(crate::stream::read_to_stream(
            file,
            len,
            move |e| wrap(e, FsOperation::Read, path.clone()),
        )))
    }
}

/// Read all or a range of bytes from an already opened file.
async fn read_open_file(
    mut file: tokio::fs::File,
    range: Option<Range<u64>>,
    path: &Path,
) -> Result<Bytes> {
    if let Some(r) = range {
        if r.start >= r.end {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Read,
                path: path.to_path_buf(),
                message: format!(
                    "invalid range: start ({}) must be less than end ({})",
                    r.start, r.end
                ),
            });
        }
        let file_meta = file
            .metadata()
            .await
            .map_err(|e| wrap(e, FsOperation::Read, path.to_path_buf()))?;
        let file_size = file_meta.len();
        if r.start >= file_size {
            return Ok(Bytes::new());
        }
        let end = std::cmp::min(r.end, file_size);
        let len = (end - r.start) as usize;
        use tokio::io::AsyncSeekExt;
        file.seek(io::SeekFrom::Start(r.start))
            .await
            .map_err(|e| wrap(e, FsOperation::Read, path.to_path_buf()))?;
        let mut reader = tokio::io::BufReader::new(file);
        use tokio::io::AsyncReadExt;
        let mut buf = vec![0u8; len];
        reader
            .read_exact(&mut buf)
            .await
            .map_err(|e| wrap(e, FsOperation::Read, path.to_path_buf()))?;
        Ok(Bytes::from(buf))
    } else {
        use tokio::io::AsyncReadExt;
        let mut buf = Vec::new();
        file.read_to_end(&mut buf)
            .await
            .map_err(|e| wrap(e, FsOperation::Read, path.to_path_buf()))?;
        Ok(Bytes::from(buf))
    }
}

// ---------------------------------------------------------------------------
// WritableFileSystem implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl WritableFileSystem for LocalFs {
    async fn create_file(
        &self,
        parent: DirId<Self::Nid>,
        name: &std::ffi::OsStr,
    ) -> Result<FileId<Self::Nid>> {
        let parent_node = self.get_node(parent.as_node_id())?;
        let parent_handle =
            self.dir_handle_for_node(*parent.get(), &parent_node)?;
        let file_path = parent_node.path().join(name);

        // Create the file relative to the pinned parent. `create_new`
        // never follows a symlink planted at the destination name, and an
        // existing entry fails with a distinct error instead of being
        // truncated.
        let mut opts = CapOpenOptions::new();
        opts.write(true).create_new(true).follow(FollowSymlinks::No);
        if let Err(e) = parent_handle.open_with(name, &opts) {
            return Err(Self::pinned_destination_error(
                &parent_handle,
                name,
                e,
                &file_path,
                FsOperation::CreateFile,
            ));
        }

        // Stat the new file relative to the parent and cache it.
        let meta = parent_handle
            .symlink_metadata(name)
            .map_err(|e| wrap(e, FsOperation::Resolve, file_path.clone()))?;
        let node = Self::build_node_pinned(
            &parent_handle,
            name,
            &file_path,
            &meta,
            Some(*parent.get()),
        );
        let id = self.register_node(node)?;

        Ok(FileId::new(id))
    }

    async fn create_dir_node(
        &self,
        parent: DirId<Self::Nid>,
        name: &std::ffi::OsStr,
    ) -> Result<DirId<Self::Nid>> {
        let parent_node = self.get_node(parent.as_node_id())?;
        let parent_handle =
            self.dir_handle_for_node(*parent.get(), &parent_node)?;
        let dir_path = parent_node.path().join(name);

        // Create the directory relative to the pinned parent.
        if let Err(e) = parent_handle.create_dir(name) {
            return Err(Self::pinned_destination_error(
                &parent_handle,
                name,
                e,
                &dir_path,
                FsOperation::CreateDir,
            ));
        }

        // Pin and cache the new directory.
        let dir_handle =
            Arc::new(parent_handle.open_dir_nofollow(name).map_err(|e| {
                wrap(e, FsOperation::Resolve, dir_path.clone())
            })?);
        let meta = dir_handle
            .dir_metadata()
            .map_err(|e| wrap(e, FsOperation::Resolve, dir_path.clone()))?;
        let node = Self::build_node_pinned(
            &parent_handle,
            name,
            &dir_path,
            &meta,
            Some(*parent.get()),
        );
        let id = self.register_node(node)?;
        self.store_dir_handle(id, dir_handle);

        Ok(DirId::new(id))
    }

    async fn create_symlink(
        &self,
        parent: DirId<Self::Nid>,
        name: &std::ffi::OsStr,
        target: &Path,
    ) -> Result<NodeId<Self::Nid>> {
        let parent_node = self.get_node(parent.as_node_id())?;
        let parent_handle =
            self.dir_handle_for_node(*parent.get(), &parent_node)?;
        let link_path = parent_node.path().join(name);

        // Create the symlink relative to the pinned parent.
        #[cfg(unix)]
        {
            parent_handle.symlink_contents(target, name).map_err(|e| {
                wrap(e, FsOperation::CreateSymlink, link_path.clone())
            })?;
        }
        #[cfg(windows)]
        {
            let created = if target.is_absolute() {
                if target.is_dir() {
                    tokio::fs::symlink_dir(target, &link_path).await
                } else {
                    tokio::fs::symlink_file(target, &link_path).await
                }
            } else if target.is_dir() {
                parent_handle.symlink_dir(target, name)
            } else {
                parent_handle.symlink_file(target, name)
            };
            created.map_err(|e| {
                wrap(e, FsOperation::CreateSymlink, link_path.clone())
            })?;
        }
        #[cfg(not(any(unix, windows)))]
        {
            return Err(wrap(
                io::Error::new(
                    io::ErrorKind::Unsupported,
                    "symlinks are not supported on this platform",
                ),
                FsOperation::CreateSymlink,
                link_path,
            ));
        }

        // Stat and cache.
        let meta = parent_handle
            .symlink_metadata(name)
            .map_err(|e| wrap(e, FsOperation::Resolve, link_path.clone()))?;
        let node = Self::build_node_pinned(
            &parent_handle,
            name,
            &link_path,
            &meta,
            Some(*parent.get()),
        );
        let id = self.register_node(node)?;

        Ok(NodeId::new(id))
    }

    async fn write_node(
        &self,
        id: FileId<Self::Nid>,
        data: Bytes,
    ) -> Result<()> {
        let node = self.get_node(id.as_node_id())?;
        let (parent, name) = self.pinned_parent(&node)?;
        let path = node.path().to_path_buf();
        Self::write_pinned_atomic(&parent, &name, &path, &data)?;
        // Re-stat and refresh the cached node so subsequent scans observe
        // the written size and modification time.
        let meta = parent
            .symlink_metadata(&name)
            .map_err(|e| wrap(e, FsOperation::Resolve, path))?;
        self.refresh_cached_metadata_cap(*id.get(), &meta);
        Ok(())
    }

    async fn write_stream_node(
        &self,
        id: FileId<Self::Nid>,
        mut chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
    ) -> Result<()> {
        let node = self.get_node(id.as_node_id())?;
        let path = node.path().to_path_buf();
        let (parent, name) = self.pinned_parent(&node)?;

        // Stream into the same temp-file target `write_node` uses and
        // publish it with an atomic rename once the stream ended, so a
        // reader never observes a partially written file and a failed
        // stream leaves the target untouched.
        let (temp, mut file) = Self::create_temp_file(&parent, &name, &path)?;
        let written = async {
            while let Some(chunk) = chunks.next().await {
                let chunk = chunk?;
                file.write_all(&chunk)
                    .await
                    .map_err(|e| wrap(e, FsOperation::Write, path.clone()))?;
            }
            file.flush()
                .await
                .map_err(|e| wrap(e, FsOperation::Flush, path.clone()))?;
            // The content must be on stable storage before the rename
            // publishes it as the target (mirrors `write_pinned_atomic`).
            file.sync_all()
                .await
                .map_err(|e| wrap(e, FsOperation::Write, path.clone()))?;
            Ok::<_, FsError>(())
        }
        .await;
        // Close the descriptor before the rename publishes the temp
        // file; a failed stream discards the temp file instead.
        drop(file);
        if let Err(e) = written {
            temp.cleanup();
            return Err(e);
        }
        temp.commit()
            .map_err(|e| wrap(e, FsOperation::Write, path.clone()))?;

        // Re-stat and refresh the cached node so subsequent scans observe
        // the written size and modification time.
        let meta = parent
            .symlink_metadata(&name)
            .map_err(|e| wrap(e, FsOperation::Resolve, path))?;
        self.refresh_cached_metadata_cap(*id.get(), &meta);
        Ok(())
    }

    async fn flush_node(&self, id: FileId<Self::Nid>) -> Result<()> {
        let node = self.get_node(id.as_node_id())?;
        let mut file = self.open_pinned_read(&node)?;
        file.flush().await.map_err(|e| {
            wrap(e, FsOperation::Flush, node.path().to_path_buf())
        })
    }

    async fn remove_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        let node = self.get_node(id)?;
        let path = node.path().to_path_buf();
        let (parent, name) = self.pinned_parent(&node)?;

        // Tombstone the node.
        self.cache.tombstone(*id.get());
        self.remove_dir_handle(*id.get());

        // Remove from filesystem relative to the pinned parent.
        if node.kind().is_directory() {
            parent
                .remove_dir(&name)
                .map_err(|e| wrap(e, FsOperation::Remove, path.clone()))?;
        } else {
            parent
                .remove_file_or_symlink(&name)
                .map_err(|e| wrap(e, FsOperation::Remove, path.clone()))?;
        }
        self.cache.remove_path(&path);
        Ok(())
    }

    async fn remove_all_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        let node = self.get_node(id)?;
        let path = node.path().to_path_buf();
        let (parent, name) = self.pinned_parent(&node)?;

        // Tombstone the node.
        self.cache.tombstone(*id.get());
        self.remove_dir_handle(*id.get());

        // Remove recursively from filesystem relative to the pinned parent.
        if node.kind().is_directory() {
            parent
                .remove_dir_all(&name)
                .map_err(|e| wrap(e, FsOperation::Remove, path.clone()))?;
        } else {
            parent
                .remove_file_or_symlink(&name)
                .map_err(|e| wrap(e, FsOperation::Remove, path.clone()))?;
        }

        // Clean up cache entries for this path and its descendants. The
        // check is component-aware: `/a/foobar` merely shares a textual
        // prefix with `/a/foo` and must survive its deletion. Affected node
        // IDs are tombstoned, so a handle to a removed descendant reports
        // `StaleNode` instead of resolving to whatever occupies its path.
        let removed = self.cache.remove_subtree(&path);
        self.remove_dir_handles(removed);

        Ok(())
    }

    async fn rename_node(
        &self,
        id: NodeId<Self::Nid>,
        new_name: &std::ffi::OsStr,
    ) -> Result<()> {
        let node = self.get_node(id)?;
        let old_path = node.path().to_path_buf();
        let new_path =
            old_path.parent().unwrap_or(Path::new("/")).join(new_name);
        let (parent, old_name) = self.pinned_parent(&node)?;

        // Rename relative to the pinned parent and update the cache.
        self.rename_cached(
            &parent,
            &old_name,
            &parent,
            new_name,
            (&old_path, &new_path),
            *id.get(),
        )
        .map_err(|e| wrap(e, FsOperation::Rename, old_path))?;

        Ok(())
    }

    async fn set_mtime(
        &self,
        id: NodeId<Self::Nid>,
        modified: DateTime<Utc>,
    ) -> Result<()> {
        let node = self.get_node(id)?;
        let path = node.path().to_path_buf();
        let (parent, name) = self.pinned_parent(&node)?;
        // Directories are opened read-only (a write open fails on macOS),
        // files for writing; the timestamp update works on both descriptors.
        let is_dir = parent
            .metadata(&name)
            .map_err(|e| wrap(e, FsOperation::SetMtime, path.clone()))?
            .is_dir();
        let mut options = CapOpenOptions::new();
        if is_dir {
            options.read(true).maybe_dir(true);
        } else {
            options.write(true);
        }
        let file = parent
            .open_with(&name, &options)
            .map_err(|e| wrap(e, FsOperation::SetMtime, path.clone()))?;
        let modified: SystemTime = modified.into();
        file.into_std()
            .set_modified(modified)
            .map_err(|e| wrap(e, FsOperation::SetMtime, path.clone()))?;

        // Re-stat and refresh the cached node so subsequent scans observe the
        // updated modification time.
        let meta = parent
            .symlink_metadata(&name)
            .map_err(|e| wrap(e, FsOperation::SetMtime, path))?;
        self.refresh_cached_metadata_cap(*id.get(), &meta);
        Ok(())
    }

    async fn exchange_node(
        &self,
        a: NodeId<Self::Nid>,
        b: NodeId<Self::Nid>,
    ) -> Result<()> {
        if *a.get() == *b.get() {
            let path = self.get_node(a)?.path().to_path_buf();
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Exchange,
                path,
                message: "cannot exchange a node with itself".into(),
            });
        }
        let node_a = self.get_node(a)?;
        let node_b = self.get_node(b)?;
        let a_path = node_a.path().to_path_buf();
        let b_path = node_b.path().to_path_buf();
        let (a_parent, a_name) = self.pinned_parent(&node_a)?;
        let (b_parent, b_name) = self.pinned_parent(&node_b)?;
        let temp_name = Self::unique_temp_sibling(&a_parent, &a_name)
            .map_err(|e| wrap(e, FsOperation::Exchange, a_path.clone()))?;
        let temp_path =
            a_path.parent().unwrap_or(Path::new("/")).join(&temp_name);
        let id_a = *a.get();
        let id_b = *b.get();

        // Step 1: move `a` aside to a unique temporary sibling name.
        self.rename_cached(
            &a_parent,
            &a_name,
            &a_parent,
            &temp_name,
            (&a_path, &temp_path),
            id_a,
        )
        .map_err(|e| wrap(e, FsOperation::Exchange, a_path.clone()))?;

        // Step 2: move `b` to `a`'s old location, restoring `a` on failure.
        if let Err(e) = self.rename_cached(
            &b_parent,
            &b_name,
            &a_parent,
            &a_name,
            (&b_path, &a_path),
            id_b,
        ) {
            let _ = self.rename_cached(
                &a_parent,
                &temp_name,
                &a_parent,
                &a_name,
                (&temp_path, &a_path),
                id_a,
            );
            return Err(wrap(e, FsOperation::Exchange, b_path));
        }

        // Step 3: move `a` from the temporary name to `b`'s old location,
        // rolling both earlier moves back on failure.
        if let Err(e) = self.rename_cached(
            &a_parent,
            &temp_name,
            &b_parent,
            &b_name,
            (&temp_path, &b_path),
            id_a,
        ) {
            if self
                .rename_cached(
                    &a_parent,
                    &a_name,
                    &b_parent,
                    &b_name,
                    (&a_path, &b_path),
                    id_b,
                )
                .is_ok()
            {
                let _ = self.rename_cached(
                    &a_parent,
                    &temp_name,
                    &a_parent,
                    &a_name,
                    (&temp_path, &a_path),
                    id_a,
                );
            }
            return Err(wrap(e, FsOperation::Exchange, b_path));
        }

        Ok(())
    }

    async fn copy_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
        options: &CopyOptions,
    ) -> Result<NodeId<Self::Nid>> {
        let src_node = self.get_node(src)?;
        let dst_node = self.get_node(dst.as_node_id())?;
        let src_path = src_node.path();
        let dst_path = dst_node.path().join(src_node.name());

        // Copy on filesystem. `symlink_metadata` does not follow links, so
        // `copy_node_at` can honor `preserve_links`: a symlink is recreated
        // as a link instead of being dereferenced (following it would
        // duplicate the target's content or fail for a dangling or
        // directory target).
        let meta = fs_err::symlink_metadata(src_path).map_err(|e| {
            wrap(e, FsOperation::Resolve, src_path.to_path_buf())
        })?;
        copy_node_at(
            src_path,
            &dst_path,
            &meta,
            options,
            &mut HardLinks::default(),
        )
        .await?;

        // Resolve the new path into the cache.
        self.resolve_path(&dst_path).await
    }

    async fn move_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>> {
        let src_node = self.get_node(src)?;
        let dst_node = self.get_node(dst.as_node_id())?;
        let src_path = src_node.path().to_path_buf();
        let dst_name = src_node.name().clone();
        let dst_path = dst_node.path().join(&dst_name);
        let (src_parent, src_name) = self.pinned_parent(&src_node)?;
        let dst_handle = self.dir_handle_for_node(*dst.get(), &dst_node)?;

        // Try atomic rename first relative to the pinned parent handles;
        // fall back to copy+delete for cross-filesystem moves.
        let moved = match src_parent.rename(&src_name, &dst_handle, &dst_name)
        {
            Ok(()) => true,
            Err(rename_err) => {
                // Cross-filesystem fallback. `symlink_metadata` does not
                // follow links, so a symlink (even one pointing at a
                // directory) is moved as a link rather than dereferenced.
                let meta =
                    fs_err::symlink_metadata(&src_path).map_err(|e| {
                        wrap(e, FsOperation::Resolve, src_path.clone())
                    })?;
                if meta.file_type().is_symlink() {
                    // Recreate the link at the destination; following it
                    // with `fs_err::copy` would duplicate the target's
                    // content or fail (dangling or directory target),
                    // leaving an empty file behind.
                    copy_symlink(&src_path, &dst_path).await?;
                    // Remove the link itself, not its target.
                    fs_err::remove_file(&src_path).map_err(|e| {
                        wrap(e, FsOperation::Remove, src_path.clone())
                    })?;
                } else if meta.is_dir() {
                    copy_dir_all(
                        &src_path,
                        &dst_path,
                        &meta,
                        &CopyOptions::default(),
                        &mut HardLinks::default(),
                    )
                    .await?;
                    fs_err::remove_dir_all(&src_path).map_err(|e| {
                        wrap(e, FsOperation::Move, src_path.clone())
                    })?;
                } else {
                    fs_err::copy(&src_path, &dst_path).map_err(|e| {
                        wrap(e, FsOperation::Copy, src_path.clone())
                    })?;
                    fs_err::remove_file(&src_path).map_err(|e| {
                        wrap(e, FsOperation::Remove, src_path.clone())
                    })?;
                }
                // Suppress the unused rename_err.
                let _ = rename_err;
                true
            }
        };
        let _ = moved;

        // Tombstone the source and update cache.
        self.cache.tombstone(*src.get());
        self.remove_dir_handle(*src.get());
        self.cache.remove_path(&src_path);

        // Resolve the destination into the cache.
        self.resolve_path(&dst_path).await
    }
}

/// Hard links seen during one recursive copy, keyed by `(device, inode)`.
///
/// A source file with more than one link is copied in full the first time
/// it is met; later occurrences become hard links to that first copy, so
/// the link relation between source files survives in the destination
/// (like `cp -d`). Only meaningful on Unix; inert elsewhere.
#[derive(Default)]
struct HardLinks {
    #[cfg(unix)]
    first_dst: HashMap<(u64, u64), PathBuf>,
}

impl HardLinks {
    /// Destination path of an earlier copy of the same `(dev, ino)` if
    /// `meta` describes a multiply-linked regular file already seen in
    /// this run.
    #[cfg(unix)]
    fn linked_dst(&self, meta: &fs::Metadata) -> Option<PathBuf> {
        use std::os::unix::fs::MetadataExt;
        if meta.file_type().is_file() && meta.nlink() > 1 {
            self.first_dst.get(&(meta.dev(), meta.ino())).cloned()
        } else {
            None
        }
    }

    /// Remember `dst` as the first copy of a multiply-linked source file.
    #[cfg(unix)]
    fn record(&mut self, meta: &fs::Metadata, dst: &Path) {
        use std::os::unix::fs::MetadataExt;
        if meta.file_type().is_file() && meta.nlink() > 1 {
            self.first_dst
                .insert((meta.dev(), meta.ino()), dst.to_path_buf());
        }
    }

    #[cfg(not(unix))]
    fn linked_dst(&self, _meta: &fs::Metadata) -> Option<PathBuf> {
        None
    }

    #[cfg(not(unix))]
    fn record(&mut self, _meta: &fs::Metadata, _dst: &Path) {}
}

/// Copy the node at `src` — whose metadata `meta` was captured without
/// following links — to `dst`, honoring `options`.
async fn copy_node_at(
    src: &Path,
    dst: &Path,
    meta: &fs::Metadata,
    options: &CopyOptions,
    hard_links: &mut HardLinks,
) -> Result<()> {
    if meta.file_type().is_symlink() {
        if options.preserve_links {
            copy_symlink(src, dst).await?;
            if options.preserve_timestamps {
                preserve_timestamps(dst, meta);
            }
        } else {
            // Dereference: copy the linked file or tree instead of the
            // link itself. `canonicalize` resolves every link, so the
            // target is never a symlink and cannot recurse here again.
            let target = fs_err::canonicalize(src).map_err(|e| {
                wrap(e, FsOperation::Resolve, src.to_path_buf())
            })?;
            let target_meta = target
                .metadata()
                .map_err(|e| wrap(e, FsOperation::Resolve, target.clone()))?;
            if target_meta.is_dir() {
                copy_dir_all(&target, dst, &target_meta, options, hard_links)
                    .await?;
            } else {
                copy_file(&target, dst, &target_meta, options, hard_links)
                    .await?;
            }
        }
    } else if meta.is_dir() {
        copy_dir_all(src, dst, meta, options, hard_links).await?;
    } else {
        copy_file(src, dst, meta, options, hard_links).await?;
    }
    Ok(())
}

/// Copy the regular file `src` to `dst`, honoring `options`.
async fn copy_file(
    src: &Path,
    dst: &Path,
    meta: &fs::Metadata,
    options: &CopyOptions,
    hard_links: &mut HardLinks,
) -> Result<()> {
    if options.preserve_links
        && let Some(existing) = hard_links.linked_dst(meta)
    {
        // Second occurrence of a multi-linked source file: mirror the
        // link instead of copying the content again.
        std::fs::hard_link(&existing, dst)
            .map_err(|e| wrap(e, FsOperation::Copy, dst.to_path_buf()))?;
        return Ok(());
    }
    // Content-only copy: `std::fs::copy` (behind `tokio::fs::copy`) also
    // duplicates the mode everywhere, and on macOS its `copyfile` backend
    // duplicates timestamps and xattrs too. That would silently override
    // the `preserve_*` options applied below, so copy bytes only.
    let mut reader = fs_err::tokio::File::open(src)
        .await
        .map_err(|e| wrap(e, FsOperation::Open, src.to_path_buf()))?;
    let mut writer = fs_err::tokio::File::create(dst)
        .await
        .map_err(|e| wrap(e, FsOperation::CreateFile, dst.to_path_buf()))?;
    tokio::io::copy(&mut reader, &mut writer)
        .await
        .map_err(|e| wrap(e, FsOperation::Copy, src.to_path_buf()))?;
    hard_links.record(meta, dst);
    // Timestamps before mode: restoring the creation time needs a writable
    // handle, and `chmod` never disturbs the times we just set.
    if options.preserve_timestamps {
        preserve_timestamps(dst, meta);
    }
    if options.preserve_mode {
        preserve_mode(src, dst, meta);
    }
    Ok(())
}

/// Recursively copy a directory, honoring `options`.
async fn copy_dir_all(
    src: &Path,
    dst: &Path,
    meta: &fs::Metadata,
    options: &CopyOptions,
    hard_links: &mut HardLinks,
) -> Result<()> {
    // Use boxed future to handle recursive async call.
    Box::pin(async move {
        fs_err::tokio::create_dir_all(dst)
            .await
            .map_err(|e| wrap(e, FsOperation::CreateDir, dst.to_path_buf()))?;

        let entries = fs_err::read_dir(src)
            .map_err(|e| wrap(e, FsOperation::ReadDir, src.to_path_buf()))?;

        for entry in entries {
            let entry = entry.map_err(|e| {
                wrap(e, FsOperation::ReadDir, src.to_path_buf())
            })?;
            let src_entry = entry.path();
            let dst_entry = dst.join(entry.file_name());

            let entry_meta =
                fs_err::symlink_metadata(&src_entry).map_err(|e| {
                    wrap(e, FsOperation::Resolve, src_entry.clone())
                })?;

            copy_node_at(
                &src_entry,
                &dst_entry,
                &entry_meta,
                options,
                hard_links,
            )
            .await?;
        }

        // Directory attributes go last: writing the entries above bumped
        // the directory's own mtime, and a restrictive source mode applied
        // first would block the child copies.
        if options.preserve_timestamps {
            preserve_timestamps(dst, meta);
        }
        if options.preserve_mode {
            preserve_mode(src, dst, meta);
        }

        Ok(())
    })
    .await
}

#[cfg(unix)]
use crate::atomic::copy_xattrs;

/// Best-effort copy of `src`'s access attributes to `dst`.
///
/// Failures are skipped, never fatal: mode bits the kernel rejects and
/// ACLs or extended attributes the filesystem or platform does not
/// support must not fail the copy.
fn preserve_mode(src: &Path, dst: &Path, meta: &fs::Metadata) {
    let _ = fs_err::set_permissions(dst, meta.permissions());
    #[cfg(unix)]
    copy_xattrs(src, dst);
}

/// Best-effort restore of the timestamps `meta` describes onto `dst`.
///
/// `meta` must describe `dst`'s source itself (from `symlink_metadata`)
/// so a symlink is timed via `lutimes` instead of touching its target.
/// Timestamps the source does not expose (or the platform cannot set) are
/// skipped; note that the *creation* time has no portable setter and is
/// therefore not restored.
fn preserve_timestamps(dst: &Path, meta: &fs::Metadata) {
    let atime = meta.accessed().ok();
    let mtime = meta.modified().ok();
    let mut times = fs::FileTimes::new();
    if let Some(a) = atime {
        times = times.set_accessed(a);
    }
    if let Some(m) = mtime {
        times = times.set_modified(m);
    }
    let set = match (atime, mtime) {
        (None, None) => Ok(()),
        (Some(_), Some(_)) if meta.is_symlink() => {
            fs::set_times_nofollow(dst, times)
        }
        // A filesystem that hides one timestamp must still not block
        // restoring the other; the partial setters leave the unknown
        // value untouched. Symlinks only expose both times together.
        _ if !meta.is_symlink() => fs::set_times(dst, times),
        _ => Ok(()),
    };
    let _ = set;
}

/// Create a symlink at `link` pointing at `target`, verbatim.
///
/// On Windows the link flavor is picked from what the target currently is;
/// a missing target is treated as a file link.
async fn create_symlink_at(
    target: &Path,
    link: &Path,
    op: FsOperation,
) -> Result<()> {
    #[cfg(unix)]
    let created = tokio::fs::symlink(target, link).await;
    #[cfg(windows)]
    let created = if target.is_dir() {
        tokio::fs::symlink_dir(target, link).await
    } else {
        tokio::fs::symlink_file(target, link).await
    };
    #[cfg(not(any(unix, windows)))]
    let created: std::io::Result<()> = Err(std::io::Error::new(
        std::io::ErrorKind::Unsupported,
        "symlinks are not supported on this platform",
    ));
    created.map_err(|e| wrap(e, op, link.to_path_buf()))
}

/// Recreate the symlink stored at `src` at `dst`, keeping its raw target
/// byte for byte (relative targets stay relative and resolve against the
/// destination directory).
async fn copy_symlink(src: &Path, dst: &Path) -> Result<()> {
    let target = fs_err::read_link(src)
        .map_err(|e| wrap(e, FsOperation::ReadLink, src.to_path_buf()))?;
    create_symlink_at(&target, dst, FsOperation::Symlink).await
}

#[cfg(test)]
mod tests {
    use std::{
        env,
        ffi::OsStr,
        process,
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;
    use crate::atomic::TempTarget;

    fn temp_dir() -> PathBuf {
        env::temp_dir().join(format!("cocomo_test_{}", process::id()))
    }

    /// Express `target` relative to `base` using `..` components.
    ///
    /// Both paths must be absolute and already free of symlinks, as the
    /// working directory and `env::temp_dir()` are on the platforms the
    /// tests run on.
    fn relative_to(base: &Path, target: &Path) -> PathBuf {
        let base_parts: Vec<_> = base.components().collect();
        let target_parts: Vec<_> = target.components().collect();
        let common = base_parts
            .iter()
            .zip(target_parts.iter())
            .take_while(|(a, b)| a == b)
            .count();
        let mut rel = PathBuf::new();
        for _ in common..base_parts.len() {
            rel.push("..");
        }
        for part in &target_parts[common..] {
            rel.push(part.as_os_str());
        }
        rel
    }

    /// Move `dir` aside and replace its path with a symlink to `evil_dir`.
    #[cfg(unix)]
    fn swap_dir_for_symlink(dir: &Path, original_dir: &Path, evil_dir: &Path) {
        fs_err::rename(dir, original_dir).unwrap();
        std::os::unix::fs::symlink(evil_dir, dir).unwrap();
    }

    #[tokio::test]
    async fn create_and_list_dir() {
        let base = temp_dir().join("create_list");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        fs.create_dir(&base.join("sub")).await.unwrap();

        let entries: Vec<_> =
            fs.read_dir(&base).await.unwrap().collect().await;
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].as_ref().unwrap().name, "sub");

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn write_and_read_file() {
        let base = temp_dir().join("write_read");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("hello.txt");
        let data = Bytes::from_static(b"hello, cocomo");
        fs.write(&path, data.clone()).await.unwrap();

        let content = fs.read(&path, None).await.unwrap();
        assert_eq!(content, data);

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_preserves_existing_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let base = temp_dir().join("write_preserve_mode");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("private.txt");
        fs.write(&path, Bytes::from_static(b"old")).await.unwrap();
        // A 0600 file must stay 0600 across an atomic replace: the temp
        // file carries the target's mode into the rename.
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();

        fs.write(&path, Bytes::from_static(b"new")).await.unwrap();

        assert_eq!(&*fs.read(&path, None).await.unwrap(), b"new");
        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "replacing a file must keep its mode");

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn temp_targets_are_unique_and_private() {
        use std::os::unix::fs::PermissionsExt;

        let base = temp_dir().join("temp_target_private");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let path = base.join("target.txt");

        // Two concurrent writes to the same target get distinct names, so
        // neither can observe or clobber the other's temp file, and both
        // start out owner-read/write only.
        let (t1, f1) =
            TempTarget::create(&path, FilePermissions::Preserve).unwrap();
        let (t2, f2) =
            TempTarget::create(&path, FilePermissions::Preserve).unwrap();
        assert_ne!(t1.path(), t2.path());
        for temp in [&t1, &t2] {
            let mode = fs_err::symlink_metadata(temp.path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600, "a fresh temp file must be private");
        }
        drop((f1, f2));
        t1.cleanup();
        t2.cleanup();
        assert_eq!(fs_err::read_dir(&base).unwrap().count(), 0);

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_write_preserves_existing_file_mode() {
        use std::os::unix::fs::PermissionsExt;

        let base = temp_dir().join("open_write_preserve_mode");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("executable.sh");
        fs_err::write(&path, "#!/bin/sh\n").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();

        let mut handle = fs.open(&path, OpenMode::Write).await.unwrap();
        handle.write_all(b"#!/bin/sh\necho hi\n").await.unwrap();
        handle.flush().await.unwrap();
        drop(handle);

        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "a streamed write must keep its mode");

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn write_leaves_no_temp_files_behind() {
        let base = temp_dir().join("write_no_temp_leftovers");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("clean.txt");
        fs.write(&path, Bytes::from_static(b"payload"))
            .await
            .unwrap();
        fs.write(&path, Bytes::from_static(b"payload2"))
            .await
            .unwrap();

        let names: Vec<String> = fs_err::read_dir(&base)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["clean.txt".to_string()]);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn failed_write_leaves_no_temp_file_behind() {
        let base = temp_dir().join("failed_write_no_temp");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        // Renaming a file over a directory fails, so the write must clean
        // up the temp file it already created.
        let dir_target = base.join("blocked");
        fs_err::create_dir(&dir_target).unwrap();

        let result = fs.write(&dir_target, Bytes::from_static(b"x")).await;
        assert!(result.is_err());

        let names: Vec<String> = fs_err::read_dir(&base)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec!["blocked".to_string()]);

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn write_does_not_follow_symlink_at_target() {
        let base = temp_dir().join("write_symlink_target");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let victim = base.join("victim.txt");
        fs_err::write(&victim, "do not touch").unwrap();
        let link = base.join("link.txt");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        fs.write(&link, Bytes::from_static(b"new content"))
            .await
            .unwrap();

        // The rename replaces the symlink itself instead of writing through
        // it, so the victim keeps its content.
        assert_eq!(fs_err::read_to_string(&victim).unwrap(), "do not touch");
        assert!(
            !fs_err::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(&*fs.read(&link, None).await.unwrap(), b"new content");

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn create_file_refuses_symlink_at_destination() {
        let base = temp_dir().join("create_file_symlink");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let dir = base.join("tree");
        fs_err::create_dir_all(&dir).unwrap();
        let victim = base.join("victim.txt");
        fs_err::write(&victim, "do not touch").unwrap();
        let link = dir.join("planted.txt");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let dir_id = fs.resolve_path(&dir).await.unwrap();
        let result = fs
            .create_file(DirId::new(*dir_id.get()), OsStr::new("planted.txt"))
            .await;
        assert!(
            matches!(
                result,
                Err(FsError::SymlinkNotAllowed {
                    operation: FsOperation::CreateFile,
                    ..
                })
            ),
            "expected SymlinkNotAllowed, got {result:?}"
        );
        // The planted link still is a link and its target is intact.
        assert!(
            fs_err::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs_err::read_to_string(&victim).unwrap(), "do not touch");

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_append_refuses_symlink_at_destination() {
        let base = temp_dir().join("open_append_symlink");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let victim = base.join("victim.txt");
        fs_err::write(&victim, "do not touch").unwrap();
        let link = base.join("link.txt");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let result = fs.open(&link, OpenMode::Append).await.map(|_| ());
        assert!(
            matches!(
                result,
                Err(FsError::SymlinkNotAllowed {
                    operation: FsOperation::Write,
                    ..
                })
            ),
            "expected SymlinkNotAllowed, got {result:?}"
        );
        assert!(
            fs_err::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs_err::read_to_string(&victim).unwrap(), "do not touch");

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn open_node_append_refuses_symlink_at_destination() {
        let base = temp_dir().join("open_node_append_symlink");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let victim = base.join("victim.txt");
        fs_err::write(&victim, "do not touch").unwrap();
        let link = base.join("link.txt");
        std::os::unix::fs::symlink(&victim, &link).unwrap();

        let node_id = fs.resolve_path(&link).await.unwrap();
        let result = fs
            .open_node(FileId::new(*node_id.get()), OpenMode::Append)
            .await
            .map(|_| ());
        assert!(
            matches!(
                result,
                Err(FsError::SymlinkNotAllowed {
                    operation: FsOperation::Write,
                    ..
                })
            ),
            "expected SymlinkNotAllowed, got {result:?}"
        );
        assert!(
            fs_err::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs_err::read_to_string(&victim).unwrap(), "do not touch");

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn open_append_still_appends_to_regular_files() {
        let base = temp_dir().join("open_append_regular");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("log.txt");
        fs_err::write(&path, "first\n").unwrap();

        let mut handle = fs.open(&path, OpenMode::Append).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut handle, b"second\n")
            .await
            .unwrap();
        handle.flush().await.unwrap();
        drop(handle);

        assert_eq!(fs_err::read_to_string(&path).unwrap(), "first\nsecond\n");

        // Appending to a name that does not exist yet creates the file.
        let fresh = base.join("fresh.txt");
        let mut handle = fs.open(&fresh, OpenMode::Append).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut handle, b"created\n")
            .await
            .unwrap();
        handle.flush().await.unwrap();
        drop(handle);
        assert_eq!(fs_err::read_to_string(&fresh).unwrap(), "created\n");

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn write_node_refreshes_cached_node_metadata() {
        let base = temp_dir().join("write_node_meta");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let dir_id = fs.resolve_path(&base).await.unwrap();
        let file_id = fs
            .create_file(DirId::new(*dir_id.get()), OsStr::new("copied.txt"))
            .await
            .unwrap();

        // A freshly created file is cached with a size of zero.
        assert_eq!(fs.node_metadata(file_id.as_node_id()).unwrap().size, 0);

        // Writing through the node API must refresh the cached node: the
        // comparison layer reads size and mtime from the cache, which
        // `cache_node` never replaces.
        let data = Bytes::from_static(b"1234567890");
        fs.write_node(file_id, data.clone()).await.unwrap();
        assert_eq!(
            fs.node_metadata(file_id.as_node_id()).unwrap().size,
            data.len() as u64
        );
        assert_eq!(fs.read_node(file_id, None).await.unwrap(), data);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn metadata_file() {
        let base = temp_dir().join("meta_file");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("data.bin");
        fs.write(&path, Bytes::from_static(b"12345")).await.unwrap();

        let meta = fs.metadata(&path).await.unwrap();
        assert!(!meta.is_dir);
        assert_eq!(meta.size, 5);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn metadata_dir() {
        let base = temp_dir().join("meta_dir");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let meta = fs.metadata(&base).await.unwrap();
        assert!(meta.is_dir);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn remove_file() {
        let base = temp_dir().join("remove_file");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("gone.txt");
        fs.write(&path, Bytes::from_static(b"x")).await.unwrap();

        fs.remove(&path).await.unwrap();
        assert!(!path.exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn remove_all_recursive() {
        let base = temp_dir().join("remove_all");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(base.join("a/b/c")).unwrap();

        let fs = LocalFs::new("test");
        fs.remove_all(&base).await.unwrap();
        assert!(!base.exists());
    }

    #[tokio::test]
    async fn rename_file() {
        let base = temp_dir().join("rename_file");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let src = base.join("old.txt");
        let dst = base.join("new.txt");
        fs.write(&src, Bytes::from_static(b"data")).await.unwrap();

        fs.rename(&src, &dst).await.unwrap();
        assert!(!src.exists());
        assert!(dst.exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn not_found_error() {
        let fs = LocalFs::new("test");
        let result = fs
            .metadata(&PathBuf::from("/nonexistent/cocomo_test_xyz"))
            .await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn label_returns_set_value() {
        let fs = LocalFs::new("my-label");
        assert_eq!(fs.label(), "my-label");
    }

    #[tokio::test]
    async fn open_and_flush() {
        let base = temp_dir().join("open_flush");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("flush.txt");
        let mut handle = fs.open(&path, OpenMode::Write).await.unwrap();
        handle.write_all(b"flush test").await.unwrap();
        handle.flush().await.unwrap();

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn read_range_inverted_returns_error() {
        let base = temp_dir().join("read_range_inv");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("data.txt");
        fs.write(&path, Bytes::from_static(b"hello world"))
            .await
            .unwrap();

        #[allow(clippy::reversed_empty_ranges)]
        let result = fs.read(&path, Some(10..5)).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, crate::error::FsError::InvalidArgument { .. }));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn read_range_equal_returns_error() {
        let base = temp_dir().join("read_range_eq");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("data.txt");
        fs.write(&path, Bytes::from_static(b"hello world"))
            .await
            .unwrap();

        let result = fs.read(&path, Some(5..5)).await;
        assert!(result.is_err());
        let err = result.unwrap_err();
        assert!(matches!(err, crate::error::FsError::InvalidArgument { .. }));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn read_range_clamped_to_file_size() {
        let base = temp_dir().join("read_range_clamp");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("data.txt");
        // File is 11 bytes.
        fs.write(&path, Bytes::from_static(b"hello world"))
            .await
            .unwrap();

        // Request bytes 8..100, should be clamped to 8..11.
        let content = fs.read(&path, Some(8..100)).await.unwrap();
        assert_eq!(content, Bytes::from_static(b"rld"));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn read_range_beyond_file_size_returns_empty() {
        let base = temp_dir().join("read_range_beyond");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("data.txt");
        fs.write(&path, Bytes::from_static(b"hi")).await.unwrap();

        // Start is beyond file size.
        let content = fs.read(&path, Some(100..200)).await.unwrap();
        assert!(content.is_empty());

        fs_err::remove_dir_all(&base).ok();
    }

    /// `read_stream` honors its range argument with the same clamping and
    /// validation rules as `read`.
    #[tokio::test]
    async fn read_stream_honors_range() {
        let base = temp_dir().join("read_stream_range");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("data.bin");
        let content: Vec<u8> =
            (0..20_000u32).map(|i| (i % 251) as u8).collect();
        fs.write(&path, Bytes::from(content.clone())).await.unwrap();

        // A middle range yields exactly the addressed bytes.
        let mut stream =
            fs.read_stream(&path, Some(500..1_500)).await.unwrap();
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(got, content[500..1_500]);

        // An end past the file size is clamped to the file size.
        let mut stream =
            fs.read_stream(&path, Some(19_000..60_000)).await.unwrap();
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(got, content[19_000..]);

        // A start at or past the file size yields an empty stream.
        let mut stream =
            fs.read_stream(&path, Some(20_000..30_000)).await.unwrap();
        assert!(stream.next().await.is_none());

        // An inverted range is rejected like `read` rejects it.
        #[expect(clippy::reversed_empty_ranges, reason = "testing rejection")]
        let result = fs.read_stream(&path, Some(10..5)).await;
        assert!(matches!(
            result,
            Err(crate::error::FsError::InvalidArgument { .. })
        ));

        // No range streams the whole file.
        let mut stream = fs.read_stream(&path, None).await.unwrap();
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await {
            got.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(got, content);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn atomic_write_no_temp_file_left() {
        let base = temp_dir().join("atomic_write");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("output.txt");
        fs.write(&path, Bytes::from_static(b"atomic data"))
            .await
            .unwrap();

        // The file exists and has the correct content.
        assert!(path.exists());
        let content = fs.read(&path, None).await.unwrap();
        assert_eq!(content, Bytes::from_static(b"atomic data"));

        // No temp files remain in the directory.
        let entries: Vec<_> = fs_err::read_dir(&base).unwrap().collect();
        assert_eq!(entries.len(), 1);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn atomic_open_write_shutdown() {
        let base = temp_dir().join("atomic_open");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("output.txt");
        {
            let mut handle = fs.open(&path, OpenMode::Write).await.unwrap();
            handle.write_all(b"from handle").await.unwrap();
            handle.shutdown().await.unwrap();
        }

        // The file exists and has the correct content.
        assert!(path.exists());
        let content = fs.read(&path, None).await.unwrap();
        assert_eq!(content, Bytes::from_static(b"from handle"));

        // No temp files remain in the directory.
        let entries: Vec<_> = fs_err::read_dir(&base).unwrap().collect();
        assert_eq!(entries.len(), 1);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn temp_file_committed_on_drop_without_shutdown() {
        // Drop without explicit shutdown still commits the file via Drop.
        let base = temp_dir().join("drop_commit");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("test");
        let path = base.join("output.txt");

        // Open a write handle and drop it without calling shutdown.
        {
            let mut handle = fs.open(&path, OpenMode::Write).await.unwrap();
            handle.write_all(b"partial write").await.unwrap();
            // Handle is dropped here without shutdown.
        }

        // Drop still commits the file via atomic rename.
        assert!(path.exists());
        let content = fs.read(&path, None).await.unwrap();
        assert_eq!(content, Bytes::from_static(b"partial write"));

        // No temp files remain in the directory.
        let entries: Vec<_> = fs_err::read_dir(&base).unwrap().collect();
        assert_eq!(entries.len(), 1);

        fs_err::remove_dir_all(&base).ok();
    }

    // ── Node-based API tests ──

    #[tokio::test]
    async fn node_resolve_path_creates_cache_entry() {
        let base = temp_dir().join("node_resolve");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let file_path = base.join("test.txt");
        fs_err::write(&file_path, "hello").unwrap();

        let fs = LocalFs::new("node_test");
        let nid = fs.resolve_path(&file_path).await.unwrap();

        // The node is now cached.
        let node = fs.get_node(nid).unwrap();
        assert_eq!(node.name(), "test.txt");
        assert!(node.kind().is_file());

        // Second resolve returns the same ID.
        let nid2 = fs.resolve_path(&file_path).await.unwrap();
        assert_eq!(nid, nid2);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_resolve_directory() {
        let base = temp_dir().join("node_dir");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("node_test");
        let did = fs.resolve_path(&base).await.unwrap();
        let node = fs.get_node(did).unwrap();
        assert!(node.kind().is_directory());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_metadata_from_cache() {
        let base = temp_dir().join("node_meta");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let file_path = base.join("meta.txt");
        fs_err::write(&file_path, "content").unwrap();

        let fs = LocalFs::new("node_test");
        let nid = fs.resolve_path(&file_path).await.unwrap();
        let meta = fs.node_metadata(nid).unwrap();
        assert!(meta.is_file());
        assert_eq!(meta.size, 7);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_read_dir_populates_children() {
        let base = temp_dir().join("node_readdir");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        fs_err::write(base.join("a.txt"), "a").unwrap();
        fs_err::write(base.join("b.txt"), "b").unwrap();

        let fs = LocalFs::new("node_test");
        let did = fs.resolve_path(&base).await.unwrap();
        let dir_id = DirId::<u64>::new(*did.get());

        // Before read_dir, children are None.
        let node = fs.get_node(did).unwrap();
        assert!(node.kind().children().is_none());

        // After read_dir_node, children are populated.
        fs.read_dir_node(dir_id).await.unwrap();
        let node = fs.get_node(did).unwrap();
        let children = node.kind().children().unwrap();
        assert_eq!(children.len(), 2);
        assert!(children.contains(&OsString::from("a.txt")));
        assert!(children.contains(&OsString::from("b.txt")));

        // Children are also cached as individual nodes.
        let a_id = fs.resolve_path(&base.join("a.txt")).await.unwrap();
        let a_node = fs.get_node(a_id).unwrap();
        assert!(a_node.kind().is_file());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test(flavor = "current_thread")]
    async fn node_read_dir_yields_while_scanning() {
        let base = temp_dir().join("node_readdir_yield");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let entries = 128;
        for i in 0..entries {
            fs_err::write(base.join(format!("entry_{i:03}.txt")), "x").unwrap();
        }

        let fs = LocalFs::new("node_test");
        let did = fs.resolve_path(&base).await.unwrap();
        let dir_id = DirId::<u64>::new(*did.get());

        // A tight task queued before the scan must get polled while the scan
        // awaits directory I/O on the blocking pool.
        let ticks = Arc::new(AtomicUsize::new(0));
        let ticks_task = Arc::clone(&ticks);
        let ticker = tokio::spawn(async move {
            loop {
                ticks_task.fetch_add(1, Ordering::SeqCst);
                tokio::task::yield_now().await;
            }
        });

        fs.read_dir_node(dir_id).await.unwrap();
        let observed = ticks.load(Ordering::SeqCst);
        ticker.abort();
        assert!(
            observed > 0,
            "other task made no progress while scanning the directory"
        );
        let node = fs.get_node(did).unwrap();
        assert_eq!(node.kind().children().unwrap().len(), entries);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_create_file_and_remove() {
        let base = temp_dir().join("node_create_remove");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("node_test");
        let did = fs.resolve_path(&base).await.unwrap();
        let dir_id = DirId::<u64>::new(*did.get());

        // Create a file.
        let fid = fs
            .create_file(dir_id, "newfile.txt".as_ref())
            .await
            .unwrap();
        assert!(base.join("newfile.txt").exists());

        // Verify the node is cached.
        let node = fs.get_node(fid.as_node_id()).unwrap();
        assert!(node.kind().is_file());

        // Remove the file.
        fs.remove_node(fid.as_node_id()).await.unwrap();
        assert!(!base.join("newfile.txt").exists());

        // The node is tombstoned.
        assert!(matches!(
            fs.get_node(fid.as_node_id()),
            Err(FsError::StaleNode)
        ));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_create_dir_and_remove() {
        let base = temp_dir().join("node_create_dir_rm");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("node_test");
        let did = fs.resolve_path(&base).await.unwrap();
        let dir_id = DirId::<u64>::new(*did.get());

        // Create a subdirectory.
        let new_did =
            fs.create_dir_node(dir_id, "subdir".as_ref()).await.unwrap();
        assert!(base.join("subdir").is_dir());

        // Remove it.
        fs.remove_node(new_did.as_node_id()).await.unwrap();
        assert!(!base.join("subdir").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_rename() {
        let base = temp_dir().join("node_rename");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        fs_err::write(base.join("old.txt"), "data").unwrap();

        let fs = LocalFs::new("node_test");
        let nid = fs.resolve_path(&base.join("old.txt")).await.unwrap();

        fs.rename_node(nid, "new.txt".as_ref()).await.unwrap();
        assert!(!base.join("old.txt").exists());
        assert!(base.join("new.txt").exists());

        // The cached node has the updated name and path.
        let node = fs.get_node(nid).unwrap();
        assert_eq!(node.name(), "new.txt");
        assert_eq!(node.path(), base.join("new.txt"));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_copy_file() {
        let base = temp_dir().join("node_copy");
        let src_dir_path = base.join("src");
        let src_file_path = src_dir_path.join("src.txt");
        let dst_dir_path = base.join("dst");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&src_dir_path).unwrap();
        fs_err::write(&src_file_path, "copy me").unwrap();
        fs_err::create_dir_all(&dst_dir_path).unwrap();

        let fs = LocalFs::new("node_test");
        let src_nodeid = fs.resolve_path(&src_file_path).await.unwrap();
        let dst_nodeid = fs.resolve_path(&base).await.unwrap();
        let dst_dirid = DirId::<u64>::new(*dst_nodeid.get());

        let new_id = fs
            .copy_node(src_nodeid, dst_dirid, &CopyOptions::default())
            .await
            .unwrap();
        assert!(src_file_path.exists());
        // The copy gets the same name in the destination directory.
        let new_node = fs.get_node(new_id).unwrap();
        assert!(new_node.kind().is_file());
        assert_eq!(new_node.name(), "src.txt");
        let content = fs
            .read_node(FileId::new(*new_id.get()), None)
            .await
            .unwrap();
        assert_eq!(content, Bytes::from("copy me"));

        fs_err::remove_dir_all(&base).ok();
    }

    /// `copy_node` preserves symlinks: the destination is a link carrying
    /// the same raw target, for a dangling link alike.
    #[cfg(unix)]
    #[tokio::test]
    async fn node_copy_symlink_is_copied_as_link() {
        let base = temp_dir().join("node_copy_sym");
        let dst_dir_path = base.join("dst");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&dst_dir_path).unwrap();
        fs_err::write(base.join("target.txt"), "payload").unwrap();
        std::os::unix::fs::symlink("target.txt", base.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere.txt", base.join("dangling"))
            .unwrap();

        let fs = LocalFs::new("node_test");
        let dst_nodeid = fs.resolve_path(&dst_dir_path).await.unwrap();
        let dst_dirid = DirId::<u64>::new(*dst_nodeid.get());

        for (name, want) in
            [("link", "target.txt"), ("dangling", "nowhere.txt")]
        {
            let src = fs.resolve_path(&base.join(name)).await.unwrap();
            let new_id = fs
                .copy_node(src, dst_dirid, &CopyOptions::default())
                .await
                .unwrap();
            let new_node = fs.get_node(new_id).unwrap();
            assert!(
                new_node.kind().is_symlink(),
                "{name} copied as {new_node}"
            );
            let copied = dst_dir_path.join(name);
            assert_eq!(
                fs_err::read_link(&copied).unwrap(),
                PathBuf::from(want)
            );
        }
        // The source links were not dereferenced or removed.
        assert!(
            fs_err::symlink_metadata(base.join("link"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// A symlink pointing at a directory is copied as a link, not expanded
    /// into a copy of the target's content.
    #[cfg(unix)]
    #[tokio::test]
    async fn node_copy_dir_symlink_is_copied_as_link() {
        let base = temp_dir().join("node_copy_dirsym");
        let dst_dir_path = base.join("dst");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(base.join("realdir")).unwrap();
        fs_err::create_dir_all(&dst_dir_path).unwrap();
        fs_err::write(base.join("realdir/inner.txt"), "inner").unwrap();
        std::os::unix::fs::symlink("realdir", base.join("dirlink")).unwrap();

        let fs = LocalFs::new("node_test");
        let src = fs.resolve_path(&base.join("dirlink")).await.unwrap();
        let dst_nodeid = fs.resolve_path(&dst_dir_path).await.unwrap();
        let dst_dirid = DirId::<u64>::new(*dst_nodeid.get());

        let new_id = fs
            .copy_node(src, dst_dirid, &CopyOptions::default())
            .await
            .unwrap();
        assert!(fs.get_node(new_id).unwrap().kind().is_symlink());
        let copied = dst_dir_path.join("dirlink");
        assert!(
            fs_err::symlink_metadata(&copied)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the directory link should stay a link"
        );
        assert_eq!(
            fs_err::read_link(&copied).unwrap(),
            PathBuf::from("realdir")
        );
        // The target directory's content was not duplicated into the copy.
        assert!(!dst_dir_path.join("realdir").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    /// With the default options, hard-linked source files stay linked
    /// inside the copy: both destination entries share one inode.
    #[cfg(unix)]
    #[tokio::test]
    async fn node_copy_preserves_hard_links() {
        use std::os::unix::fs::MetadataExt;

        let base = temp_dir().join("node_copy_hardlink");
        let src_dir_path = base.join("src");
        let dst_dir_path = base.join("dst");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&src_dir_path).unwrap();
        fs_err::create_dir_all(&dst_dir_path).unwrap();
        let a = src_dir_path.join("a.txt");
        fs_err::write(&a, "linked content").unwrap();
        std::fs::hard_link(&a, src_dir_path.join("b.txt")).unwrap();

        let fs = LocalFs::new("node_test");
        let src = fs.resolve_path(&src_dir_path).await.unwrap();
        let dst_nodeid = fs.resolve_path(&dst_dir_path).await.unwrap();
        let dst_dirid = DirId::<u64>::new(*dst_nodeid.get());
        fs.copy_node(src, dst_dirid, &CopyOptions::default())
            .await
            .unwrap();

        let ca =
            fs_err::symlink_metadata(dst_dir_path.join("src/a.txt")).unwrap();
        let cb =
            fs_err::symlink_metadata(dst_dir_path.join("src/b.txt")).unwrap();
        assert_eq!(ca.ino(), cb.ino(), "hard-linked sources stay linked");
        assert_eq!(ca.nlink(), 2, "only the two copies share the inode");
        assert_eq!(
            fs_err::read_to_string(dst_dir_path.join("src/a.txt")).unwrap(),
            "linked content"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// With `preserve_links` off a symlink is dereferenced: the copy is a
    /// regular file carrying the target's content.
    #[cfg(unix)]
    #[tokio::test]
    async fn node_copy_dereferences_symlink_when_unpreserved() {
        let base = temp_dir().join("node_copy_deref");
        let dst_dir_path = base.join("dst");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&dst_dir_path).unwrap();
        fs_err::write(base.join("target.txt"), "payload").unwrap();
        std::os::unix::fs::symlink("target.txt", base.join("link")).unwrap();

        let fs = LocalFs::new("node_test");
        let src = fs.resolve_path(&base.join("link")).await.unwrap();
        let dst_nodeid = fs.resolve_path(&dst_dir_path).await.unwrap();
        let dst_dirid = DirId::<u64>::new(*dst_nodeid.get());
        fs.copy_node(
            src,
            dst_dirid,
            &CopyOptions {
                preserve_links: false,
                ..CopyOptions::default()
            },
        )
        .await
        .unwrap();

        let copied = dst_dir_path.join("link");
        let meta = fs_err::symlink_metadata(&copied).unwrap();
        assert!(meta.is_file(), "the copy dereferences the link");
        assert_eq!(fs_err::read_to_string(&copied).unwrap(), "payload");

        fs_err::remove_dir_all(&base).ok();
    }

    /// Copying with the default options restores mtime and atime; turning
    /// `preserve_timestamps` off leaves the destination freshly timed.
    #[tokio::test]
    async fn node_copy_preserves_timestamps() {
        use std::time::Duration;

        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let base = temp_dir().join("node_copy_times");
        let src_dir_path = base.join("src");
        let dst_dir_path = base.join("dst");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(src_dir_path.join("sub")).unwrap();
        fs_err::create_dir_all(&dst_dir_path).unwrap();
        let src_file = src_dir_path.join("timed.txt");
        fs_err::write(&src_file, "time me").unwrap();
        let timed = fs::FileTimes::new().set_accessed(old).set_modified(old);
        fs::set_times(&src_file, timed).unwrap();

        let fs = LocalFs::new("node_test");
        let src = fs.resolve_path(&src_dir_path).await.unwrap();
        let dst_nodeid = fs.resolve_path(&dst_dir_path).await.unwrap();
        let dst_dirid = DirId::<u64>::new(*dst_nodeid.get());
        fs.copy_node(src, dst_dirid, &CopyOptions::default())
            .await
            .unwrap();

        let copied = dst_dir_path.join("src/timed.txt");
        let meta = fs_err::metadata(&copied).unwrap();
        assert_eq!(meta.modified().unwrap(), old);
        assert_eq!(meta.accessed().unwrap(), old);

        // Without the option the destination keeps its fresh times.
        let dst2 = dst_dir_path.join("off");
        fs_err::create_dir_all(&dst2).unwrap();
        let dst2_id = fs.resolve_path(&dst2).await.unwrap();
        fs.copy_node(
            src,
            DirId::<u64>::new(*dst2_id.get()),
            &CopyOptions {
                preserve_timestamps: false,
                ..CopyOptions::default()
            },
        )
        .await
        .unwrap();
        let meta = fs_err::metadata(dst2.join("src/timed.txt")).unwrap();
        assert!(
            meta.modified().unwrap() > old,
            "disabling the option must not restore the old time"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    /// `preserve_mode` copies directory mode bits and user extended
    /// attributes that a plain content copy does not carry over.
    #[cfg(unix)]
    #[tokio::test]
    async fn node_copy_preserves_mode() {
        use std::os::unix::fs::PermissionsExt;

        let base = temp_dir().join("node_copy_mode");
        let src_dir_path = base.join("src");
        let dst_dir_path = base.join("dst");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&src_dir_path).unwrap();
        fs_err::create_dir_all(&dst_dir_path).unwrap();
        let src_file = src_dir_path.join("f.txt");
        fs_err::write(&src_file, "m").unwrap();
        fs_err::set_permissions(
            &src_dir_path,
            fs::Permissions::from_mode(0o750),
        )
        .unwrap();
        // A tmpfs without user xattr support makes the setter fail; the
        // mode half of the test still runs, the xattr half is skipped.
        let no_xattrs =
            xattr::set(&src_file, "user.cocomo", b"tagged").is_err();

        let fs = LocalFs::new("node_test");
        let src = fs.resolve_path(&src_dir_path).await.unwrap();
        let dst_nodeid = fs.resolve_path(&dst_dir_path).await.unwrap();
        let dst_dirid = DirId::<u64>::new(*dst_nodeid.get());
        fs.copy_node(
            src,
            dst_dirid,
            &CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            },
        )
        .await
        .unwrap();

        let copied_dir = dst_dir_path.join("src");
        assert_eq!(
            fs_err::metadata(&copied_dir).unwrap().permissions().mode()
                & 0o777,
            0o750,
            "the source directory mode is carried over"
        );
        if !no_xattrs {
            assert_eq!(
                xattr::get(copied_dir.join("f.txt"), "user.cocomo").unwrap(),
                Some(b"tagged".to_vec())
            );
        }

        // Without the option the user xattr is not carried over.
        let dst2 = dst_dir_path.join("off");
        fs_err::create_dir_all(&dst2).unwrap();
        let dst2_id = fs.resolve_path(&dst2).await.unwrap();
        fs.copy_node(
            src,
            DirId::<u64>::new(*dst2_id.get()),
            &CopyOptions::default(),
        )
        .await
        .unwrap();
        if !no_xattrs {
            assert_eq!(
                xattr::get(dst2.join("src/f.txt"), "user.cocomo").unwrap(),
                None
            );
        }

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_write_and_read() {
        let base = temp_dir().join("node_wr");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("node_test");
        let did = fs.resolve_path(&base).await.unwrap();
        let dir_id = DirId::<u64>::new(*did.get());

        // Create and write to a file.
        let fid = fs
            .create_file(dir_id, "writeme.txt".as_ref())
            .await
            .unwrap();
        fs.write_node(fid, Bytes::from("node data")).await.unwrap();

        // Read it back.
        let content = fs.read_node(fid, None).await.unwrap();
        assert_eq!(content, Bytes::from("node data"));

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_read_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_read_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("data.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("data.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let file_id = fs.resolve_path(&dir.join("data.txt")).await.unwrap();

        // Move the pinned directory aside and replace its path with a
        // symlink to a separate directory holding the same file name.
        fs_err::rename(&dir, &original_dir).unwrap();
        std::os::unix::fs::symlink(&evil_dir, &dir).unwrap();

        let content = fs
            .read_node(FileId::new(*file_id.get()), None)
            .await
            .unwrap();
        assert_eq!(
            content,
            Bytes::from_static(b"original"),
            "reading a resolved node must not follow a swapped ancestor"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_write_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_write_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("data.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("data.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let file_id = fs.resolve_path(&dir.join("data.txt")).await.unwrap();

        // Move the pinned directory aside and replace its path with a
        // symlink to a separate directory holding the same file name.
        fs_err::rename(&dir, &original_dir).unwrap();
        std::os::unix::fs::symlink(&evil_dir, &dir).unwrap();

        fs.write_node(
            FileId::new(*file_id.get()),
            Bytes::from_static(b"updated"),
        )
        .await
        .unwrap();
        assert_eq!(
            fs_err::read_to_string(original_dir.join("data.txt")).unwrap(),
            "updated",
            "writing a resolved node must land in the pinned directory tree"
        );
        assert_eq!(
            fs_err::read_to_string(evil_dir.join("data.txt")).unwrap(),
            "attacker",
            "writing a resolved node must not touch the symlink target"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_read_dir_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_read_dir_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("original.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("attacker.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let dir_id = fs.resolve_path(&dir).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        fs.read_dir_node(DirId::new(*dir_id.get())).await.unwrap();
        let node = fs.get_node(dir_id).unwrap();
        let children = node.kind().children().unwrap();
        assert_eq!(children, &[OsString::from("original.txt")]);

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_symlink_resolve_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_symlink_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("target.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("target.txt"), "attacker").unwrap();
        std::os::unix::fs::symlink("target.txt", dir.join("link.txt"))
            .unwrap();

        let fs = LocalFs::new("test");
        let link_id = fs.resolve_path(&dir.join("link.txt")).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        let target_id = fs.resolve_symlink(link_id).await.unwrap();
        let content = fs
            .read_node(FileId::new(*target_id.get()), None)
            .await
            .unwrap();
        assert_eq!(content, Bytes::from_static(b"original"));

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_open_write_commits_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_open_write_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("data.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("data.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let file_id = fs.resolve_path(&dir.join("data.txt")).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        let mut handle = fs
            .open_node(FileId::new(*file_id.get()), OpenMode::Write)
            .await
            .unwrap();
        handle.write_all(b"updated").await.unwrap();
        handle.flush().await.unwrap();
        drop(handle);

        assert_eq!(
            fs_err::read_to_string(original_dir.join("data.txt")).unwrap(),
            "updated"
        );
        assert_eq!(
            fs_err::read_to_string(evil_dir.join("data.txt")).unwrap(),
            "attacker"
        );
        assert_eq!(
            fs_err::read_dir(&original_dir).unwrap().count(),
            1,
            "temp file must be committed without leftovers"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_write_stream_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_write_stream_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("data.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("data.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let file_id = fs.resolve_path(&dir.join("data.txt")).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        let chunks = Box::pin(futures::stream::iter([Ok::<_, FsError>(
            Bytes::from_static(b"streamed"),
        )]));
        fs.write_stream_node(FileId::new(*file_id.get()), chunks)
            .await
            .unwrap();

        assert_eq!(
            fs_err::read_to_string(original_dir.join("data.txt")).unwrap(),
            "streamed"
        );
        assert_eq!(
            fs_err::read_to_string(evil_dir.join("data.txt")).unwrap(),
            "attacker"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_create_file_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_create_file_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();

        let fs = LocalFs::new("test");
        let dir_id = fs.resolve_path(&dir).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        fs.create_file(DirId::new(*dir_id.get()), OsStr::new("new.txt"))
            .await
            .unwrap();

        assert!(original_dir.join("new.txt").exists());
        assert!(!evil_dir.join("new.txt").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_rename_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_rename_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("old.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("old.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let file_id = fs.resolve_path(&dir.join("old.txt")).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        fs.rename_node(file_id, OsStr::new("new.txt"))
            .await
            .unwrap();

        assert!(!original_dir.join("old.txt").exists());
        assert_eq!(
            fs_err::read_to_string(original_dir.join("new.txt")).unwrap(),
            "original"
        );
        assert_eq!(
            fs_err::read_to_string(evil_dir.join("old.txt")).unwrap(),
            "attacker"
        );
        assert!(!evil_dir.join("new.txt").exists());
        let node = fs.get_node(file_id).unwrap();
        assert_eq!(node.name(), "new.txt");

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_remove_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_remove_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::create_dir_all(&evil_dir).unwrap();
        fs_err::write(dir.join("victim.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("victim.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let victim_id =
            fs.resolve_path(&dir.join("victim.txt")).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        fs.remove_node(victim_id).await.unwrap();

        assert!(!original_dir.join("victim.txt").exists());
        assert_eq!(
            fs_err::read_to_string(evil_dir.join("victim.txt")).unwrap(),
            "attacker"
        );
        assert!(matches!(fs.get_node(victim_id), Err(FsError::StaleNode)));

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn node_remove_all_stays_on_pinned_tree_after_ancestor_swap() {
        let base = temp_dir().join("node_remove_all_pinned");
        let _ = fs_err::remove_dir_all(&base);
        let tree = base.join("tree");
        let dir = tree.join("dir");
        let original_dir = tree.join("dir_orig");
        let evil_dir = base.join("evil");
        fs_err::create_dir_all(dir.join("sub")).unwrap();
        fs_err::create_dir_all(evil_dir.join("sub")).unwrap();
        fs_err::write(dir.join("sub/victim.txt"), "original").unwrap();
        fs_err::write(evil_dir.join("sub/victim.txt"), "attacker").unwrap();

        let fs = LocalFs::new("test");
        let sub_id = fs.resolve_path(&dir.join("sub")).await.unwrap();
        swap_dir_for_symlink(&dir, &original_dir, &evil_dir);

        fs.remove_all_node(sub_id).await.unwrap();

        assert!(!original_dir.join("sub").exists());
        assert_eq!(
            fs_err::read_to_string(evil_dir.join("sub/victim.txt")).unwrap(),
            "attacker"
        );

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_remove_all_recursive() {
        let base = temp_dir().join("node_rmall");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(base.join("a/b/c")).unwrap();
        fs_err::write(base.join("a/b/c/deep.txt"), "deep").unwrap();
        fs_err::write(base.join("a/shallow.txt"), "shallow").unwrap();

        let fs = LocalFs::new("node_test");
        let a_id = fs.resolve_path(&base.join("a")).await.unwrap();

        // Resolve some children so they enter the cache.
        fs.resolve_path(&base.join("a/shallow.txt")).await.ok();
        fs.resolve_path(&base.join("a/b")).await.ok();

        fs.remove_all_node(a_id).await.unwrap();
        assert!(!base.join("a").exists());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_stale_after_remove() {
        let base = temp_dir().join("node_stale");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        fs_err::write(base.join("victim.txt"), "bye").unwrap();

        let fs = LocalFs::new("node_test");
        let nid = fs.resolve_path(&base.join("victim.txt")).await.unwrap();

        // Access works.
        assert!(fs.get_node(nid).is_ok());

        // remove_node tombstones the node and deletes the file.
        fs.remove_node(nid).await.unwrap();

        // Now it is stale.
        assert!(matches!(fs.get_node(nid), Err(FsError::StaleNode)));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_symlink_resolve() {
        let base = temp_dir().join("node_sym");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let target = base.join("target.txt");
        fs_err::write(&target, "linked").unwrap();
        let link = base.join("link.txt");

        let fs = LocalFs::new("node_test");

        // Create a symlink via path-based API.
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).unwrap();
        }
        #[cfg(windows)]
        {
            std::os::windows::fs::symlink_file(target, link).unwrap();
        }

        let link_id = fs.resolve_path(&base.join("link.txt")).await.unwrap();
        let link_node = fs.get_node(link_id).unwrap();
        assert!(link_node.kind().is_symlink());

        // Resolve the symlink target.
        let target_id = fs.resolve_symlink(link_id).await.unwrap();
        let target_node = fs.get_node(target_id).unwrap();
        assert!(target_node.kind().is_file());
        assert_eq!(target_node.name(), "target.txt");

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_id_is_reusable_after_tombstone() {
        let base = temp_dir().join("node_reuse");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();

        let fs = LocalFs::new("node_test");

        // Create, resolve, remove a file.
        fs_err::write(base.join("temp.txt"), "x").unwrap();
        let id1 = fs.resolve_path(&base.join("temp.txt")).await.unwrap();
        fs.remove_node(id1).await.unwrap();

        // Create a different file.
        fs_err::write(base.join("other.txt"), "y").unwrap();
        let id2 = fs.resolve_path(&base.join("other.txt")).await.unwrap();

        // IDs are different.
        assert_ne!(id1, id2);

        // The old ID is stale, the new ID works.
        assert!(matches!(fs.get_node(id1), Err(FsError::StaleNode)));
        assert!(fs.get_node(id2).is_ok());

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn remove_all_keeps_sibling_with_shared_name_prefix() {
        let base = temp_dir().join("node_remove_all_prefix");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(base.join("foo/bar")).unwrap();
        fs_err::write(base.join("foo/bar/inner.txt"), "inner").unwrap();
        fs_err::write(base.join("foobar.txt"), "sibling").unwrap();

        let fs = LocalFs::new("node_test");
        let victim_id = fs.resolve_path(&base.join("foo")).await.unwrap();
        let inner_id = fs
            .resolve_path(&base.join("foo/bar/inner.txt"))
            .await
            .unwrap();
        let sibling_id =
            fs.resolve_path(&base.join("foobar.txt")).await.unwrap();

        fs.remove_all_node(victim_id).await.unwrap();

        // The sibling shares a textual prefix but is not a descendant, so
        // it must keep its node and its path mapping.
        let sibling = fs.get_node(sibling_id).unwrap();
        assert!(sibling.kind().is_file());
        assert_eq!(
            fs.resolve_path(&base.join("foobar.txt")).await.unwrap(),
            sibling_id
        );

        // The victim and its descendants are gone from the cache.
        assert!(matches!(fs.get_node(victim_id), Err(FsError::StaleNode)));
        assert!(matches!(fs.get_node(inner_id), Err(FsError::StaleNode)));

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn relative_and_absolute_paths_resolve_to_same_node() {
        // A path expressed relative to the working directory and the
        // equivalent absolute path must describe one node, otherwise the
        // very same file occupies two cache entries.
        let base = temp_dir().join("node_rel_abs");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let file_path = base.join("same.txt");
        fs_err::write(&file_path, "same").unwrap();

        let fs = LocalFs::new("node_test");
        let abs_id = fs.resolve_path(&file_path).await.unwrap();
        let rel = relative_to(&env::current_dir().unwrap(), &file_path);
        let rel_id = fs.resolve_path(&rel).await.unwrap();
        assert_eq!(abs_id, rel_id);

        fs_err::remove_dir_all(&base).ok();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn relative_path_does_not_resolve_symlink_component() {
        // Normalizing a relative path must not canonicalize it: the final
        // component stays the link itself, so a link addressed relatively
        // is classified the same as one addressed absolutely.
        let base = temp_dir().join("node_rel_link");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let target = base.join("target.txt");
        let link = base.join("link.txt");
        fs_err::write(&target, "t").unwrap();
        std::os::unix::fs::symlink(&target, &link).unwrap();

        let fs = LocalFs::new("node_test");
        let rel = relative_to(&env::current_dir().unwrap(), &link);
        let rel_id = fs.resolve_path(&rel).await.unwrap();
        let abs_id = fs.resolve_path(&link).await.unwrap();
        assert_eq!(rel_id, abs_id);
        assert!(fs.get_node(rel_id).unwrap().kind().is_symlink());

        fs_err::remove_dir_all(&base).ok();
    }

    // APFS rejects filenames that are not valid UTF-8, so the round-trip
    // can only be exercised on platforms that allow raw bytes in names.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn non_utf8_child_name_round_trips() {
        use std::os::unix::ffi::OsStrExt;

        let base = temp_dir().join("node_non_utf8");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        // A lone 0xFF byte is invalid UTF-8 but a legal Unix filename byte.
        let raw_name = OsStr::from_bytes(b"bad\xffname.txt");
        fs_err::write(base.join(raw_name), "data").unwrap();

        let fs = LocalFs::new("node_test");
        let did = fs.resolve_path(&base).await.unwrap();
        fs.read_dir_node(DirId::new(*did.get())).await.unwrap();

        let dir_node = fs.get_node(did).unwrap();
        let children = dir_node.kind().children().unwrap();
        assert_eq!(children.len(), 1);
        assert_eq!(OsStr::new(&children[0]), raw_name);

        // The listed name addresses the same node as the original path.
        let child_id = fs.resolve_path(&base.join(raw_name)).await.unwrap();
        let child = fs.get_node(child_id).unwrap();
        assert_eq!(OsStr::new(child.name()), raw_name);

        fs_err::remove_dir_all(&base).ok();
    }

    #[test]
    fn concurrent_cache_node_returns_single_id() {
        use std::{
            sync::Barrier,
            thread,
        };

        const THREADS: usize = 8;
        const ROUNDS: usize = 500;

        let cache = LocalFs::new("race");
        let barrier = Barrier::new(THREADS);
        let base = temp_dir().join("concurrent_cache_node");
        let results: Vec<Vec<u64>> = thread::scope(|scope| {
            let handles: Vec<_> = (0..THREADS)
                .map(|tid| {
                    let cache = &cache;
                    let barrier = &barrier;
                    let base = &base;
                    scope.spawn(move || {
                        let mut ids = Vec::with_capacity(ROUNDS);
                        for round in 0..ROUNDS {
                            // Use a fresh path each round so the check/insert
                            // window is exercised repeatedly, not just once.
                            let path = base.join(format!("f{round}"));
                            barrier.wait();
                            let node = Node::file(
                                path.file_name().unwrap().to_os_string(),
                                path,
                                Metadata::file(
                                    tid as u64,
                                    DateTime::<Utc>::default(),
                                ),
                            );
                            ids.push(cache.cache.cache_node(node));
                        }
                        ids
                    })
                })
                .collect();
            handles.into_iter().map(|h| h.join().unwrap()).collect()
        });

        // Every call for a path must return the same ID, the cache must hold
        // exactly one node per path, and that node's metadata must come from
        // the thread whose call won the insert.
        for round in 0..ROUNDS {
            let first = results[0][round];
            assert!(
                results.iter().all(|ids| ids[round] == first),
                "concurrent cache_node calls minted divergent IDs"
            );
            let path = base.join(format!("f{round}"));
            assert_eq!(
                cache.cache.lookup_path(&path),
                Some(first),
                "the path must map to the winning ID"
            );
        }
        assert_eq!(
            cache.cache.len(),
            ROUNDS,
            "each path must have exactly one cached node"
        );
        for round in 0..ROUNDS {
            let id = results[0][round];
            let node = cache.get_node(NodeId::new(id)).unwrap();
            let owner = node.metadata().size as usize;
            assert!(owner < THREADS, "cached metadata came from no thread");
            assert_eq!(
                results[owner][round], id,
                "cached node's metadata must match the ID's owning thread"
            );
        }
    }

    #[tokio::test]
    async fn resolve_path_refreshes_metadata_after_external_change() {
        let base = temp_dir().join("node_external_change");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let file_path = base.join("grew.txt");
        fs_err::write(&file_path, "a").unwrap();

        let fs = LocalFs::new("node_test");
        let id = fs.resolve_path(&file_path).await.unwrap();
        assert_eq!(fs.node_metadata(id).unwrap().size, 1);

        // A write that bypasses the provider must not leave a stale size
        // and mtime in the cached node.
        fs_err::write(&file_path, "0123456789").unwrap();
        let id2 = fs.resolve_path(&file_path).await.unwrap();
        assert_eq!(id, id2);
        assert_eq!(fs.node_metadata(id2).unwrap().size, 10);

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_set_mtime_updates_file_and_directory() {
        use std::time::Duration;

        let base = temp_dir().join("node_set_mtime");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let file = base.join("file.txt");
        let sub = base.join("sub");
        fs_err::write(&file, "data").unwrap();
        fs_err::create_dir(&sub).unwrap();

        let modified =
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let expected = DateTime::<Utc>::from(modified);
        let fs = LocalFs::new("node_test");
        for path in [&file, &sub] {
            let id = fs.resolve_path(path).await.unwrap();
            fs.set_mtime(id, expected).await.unwrap();
            assert_eq!(fs.node_metadata(id).unwrap().modified, expected);
            assert_eq!(
                fs_err::metadata(path).unwrap().modified().unwrap(),
                modified
            );
        }

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_exchange_swaps_entries_and_cache() {
        let base = temp_dir().join("node_exchange");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let a = base.join("a.txt");
        let b = base.join("b_dir");
        fs_err::write(&a, "alpha").unwrap();
        fs_err::create_dir(&b).unwrap();

        let fs = LocalFs::new("node_test");
        let id_a = fs.resolve_path(&a).await.unwrap();
        let id_b = fs.resolve_path(&b).await.unwrap();

        fs.exchange_node(id_a, id_b).await.unwrap();

        assert!(a.is_dir());
        assert_eq!(fs_err::read_to_string(&b).unwrap(), "alpha");
        let node_a = fs.get_node(id_a).unwrap();
        assert_eq!(node_a.path(), b.as_path());
        assert_eq!(node_a.name(), OsStr::new("b_dir"));
        let node_b = fs.get_node(id_b).unwrap();
        assert_eq!(node_b.path(), a.as_path());
        assert_eq!(node_b.name(), OsStr::new("a.txt"));
        assert_eq!(fs.cache.lookup_path(&a), Some(*id_b.get()));
        assert_eq!(fs.cache.lookup_path(&b), Some(*id_a.get()));
        let entries: Vec<_> = fs_err::read_dir(&base)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries.len(), 2, "no temporary sibling may remain");

        fs_err::remove_dir_all(&base).ok();
    }

    #[tokio::test]
    async fn node_exchange_rolls_back_on_failure() {
        let base = temp_dir().join("node_exchange_rollback");
        let _ = fs_err::remove_dir_all(&base);
        fs_err::create_dir_all(&base).unwrap();
        let a = base.join("a.txt");
        let b = base.join("b.txt");
        fs_err::write(&a, "alpha").unwrap();
        fs_err::write(&b, "bravo").unwrap();

        let fs = LocalFs::new("node_test");
        let id_a = fs.resolve_path(&a).await.unwrap();
        let id_b = fs.resolve_path(&b).await.unwrap();
        // Remove `b` behind the provider's back so the second rename fails.
        fs_err::remove_file(&b).unwrap();

        assert!(fs.exchange_node(id_a, id_b).await.is_err());

        assert_eq!(fs_err::read_to_string(&a).unwrap(), "alpha");
        assert!(!b.exists());
        let node_a = fs.get_node(id_a).unwrap();
        assert_eq!(node_a.path(), a.as_path());
        assert_eq!(node_a.name(), OsStr::new("a.txt"));
        assert_eq!(fs.cache.lookup_path(&a), Some(*id_a.get()));
        let entries: Vec<_> = fs_err::read_dir(&base)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        assert_eq!(entries, [OsString::from("a.txt")]);

        fs_err::remove_dir_all(&base).ok();
    }
}
