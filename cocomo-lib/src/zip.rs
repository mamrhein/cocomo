// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Read-only ZIP archive provider.
//!
//! [`ZipFs`] exposes a single `.zip` archive as a filesystem that can serve
//! one side of a folder comparison. The archive is opened eagerly at
//! construction: the central directory is read once and an in-memory tree of
//! directories and files is built from the entry names. File contents are
//! decompressed on demand, per read.
//!
//! # Read-only
//!
//! ZIP archives have no in-place mutation API, so every mutating
//! [`WritableFileSystem`](crate::fs::WritableFileSystem) method fails with an
//! [`FsError::Io`] whose message states that the provider is read-only.
//!
//! # Paths
//!
//! Paths resolved through [`NodeFileSystem::resolve_path`] address locations
//! *inside* the archive: the archive root is `/`, and entries are addressed
//! as `/dir/file.txt`. Directories that a ZIP lacks an explicit entry for
//! are synthesized from the path prefixes of the file entries.
//!
//! # Node cache
//!
//! Every resolved path is cached as a [`Node`] keyed by a monotonically
//! increasing [`u64`] identifier, mirroring
//! [`LocalFs`](crate::local::LocalFs). Since the archive never changes,
//! nodes are never tombstoned.

use std::{
    collections::{HashMap, hash_map::DefaultHasher},
    ffi::{OsStr, OsString},
    fmt,
    hash::{Hash, Hasher},
    io::{self, Read},
    ops::Range,
    path::{Path, PathBuf},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll},
};

// The crate module is also named `zip`, so the dependency is addressed
// through the extern prelude with a leading `::` to avoid ambiguity.
use ::zip::{DateTime as ZipDateTime, ZipArchive, result::ZipError};
use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, NaiveDate, Utc};
use futures::{Stream, executor::block_on, stream};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::mpsc,
};

use crate::{
    error::{FsError, FsOperation, Result, wrap},
    file::FsFile,
    fs::{CopyOptions, NodeFileSystem, OpenMode, WritableFileSystem},
    identity::{DirId, FileId, FileSystemId, NodeId},
    meta::Metadata,
    node::{Node, NodeKind, UserPermissions},
    provider::ProviderKey,
    url::Url,
};

// ---------------------------------------------------------------------------
// Type aliases
// ---------------------------------------------------------------------------

/// Concrete node ID type for the ZIP provider.
pub type ZipNodeId = NodeId<u64>;

/// Concrete directory ID type for the ZIP provider.
pub type ZipDirId = DirId<u64>;

/// Concrete file ID type for the ZIP provider.
pub type ZipFileId = FileId<u64>;

// ---------------------------------------------------------------------------
// Archive tree
// ---------------------------------------------------------------------------

/// One node of the in-memory archive tree, keyed by normalized in-archive
/// path (the archive root is the empty key).
#[derive(Clone, Debug)]
struct ZipEntryInfo {
    /// Entry name (final path component; empty for the archive root).
    name: String,
    /// `true` for directories, whether explicit or synthesized.
    is_dir: bool,
    /// Index of the entry in the archive's central directory. `None` for
    /// directories.
    entry_index: Option<usize>,
    /// Uncompressed size in bytes (0 for directories).
    size: u64,
    /// Last modification time.
    modified: DateTime<Utc>,
    /// Keys of the child entries (directories only), sorted.
    children: Vec<String>,
}

/// Canonical identity of the archive at `path`.
///
/// Both the provider label and the endpoint identity are derived from
/// this, so two spellings of the same archive (`..` detours, symlinks)
/// resolve to one identity while distinct archives never collapse into
/// one. Falls back to the path as given when the archive cannot be
/// canonicalized; the subsequent open then reports the real error.
pub(crate) fn canonical_archive_path(path: &Path) -> PathBuf {
    fs_err::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// Provider label naming the archive at `path`: the `zip` scheme plus the
/// canonical archive path.
///
/// The `:` separator keeps the label recognizable as an endpoint label
/// (never a profile id) while the archive path keeps it unique per
/// archive.
pub(crate) fn archive_label(path: &Path) -> String {
    format!(
        "{}:{}",
        Url::ZIP_SCHEME,
        canonical_archive_path(path).display()
    )
}

/// Normalize an entry name or caller-supplied path to a tree key:
/// `/`-separated, without leading or trailing separators and without `.`
/// components. The archive root normalizes to the empty string.
fn normalize_key(raw: &str) -> String {
    raw.replace('\\', "/")
        .split('/')
        .filter(|part| !part.is_empty() && *part != ".")
        .collect::<Vec<_>>()
        .join("/")
}

/// Whether a raw archive entry name stays inside the archive root.
///
/// An entry name becomes the chain of path components that a transfer later
/// joins onto a real destination root, so a name that climbs out with a `..`
/// component, is anchored at a filesystem root (a leading `/` or `\`), or
/// carries a Windows drive (`C:`) or UNC (`\\server\share`) prefix is rejected
/// rather than inserted into the tree. `.` components are benign and are
/// dropped by [`normalize_key`], so they do not make an entry unsafe.
fn entry_is_confined(name: &str) -> bool {
    // Fold backslashes to `/`: ZIP names use `/`, but archives written on
    // Windows may embed `\` as a separator, so the Windows prefixes must be
    // caught before the separators are otherwise ignored.
    let folded = name.replace('\\', "/");
    // A leading separator anchors the entry at the filesystem root; a double
    // separator (`\\server\share`) is a Windows UNC prefix. Both escape the
    // archive root once the name is joined onto a real destination.
    if folded.starts_with('/') {
        return false;
    }
    let mut components = folded.split('/').filter(|part| !part.is_empty());
    // A drive prefix (`C:`) can only appear as the first component.
    if let Some(first) = components.next() {
        let bytes = first.as_bytes();
        if bytes.len() >= 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1] == b':'
        {
            return false;
        }
        if first == ".." {
            return false;
        }
    }
    // Every remaining component must be a plain name; only `..` escapes.
    components.all(|part| part != "..")
}

/// Return the parent key of a tree key (the archive root for top-level
/// entries).
fn parent_of(key: &str) -> &str {
    match key.rfind('/') {
        Some(idx) => &key[..idx],
        None => "",
    }
}

/// Return the entry name (final path component) of a tree key.
fn name_of(key: &str) -> String {
    match key.rfind('/') {
        Some(idx) => key[idx + 1..].to_owned(),
        None => key.to_owned(),
    }
}

/// Return the node path (an absolute, `/`-rooted path) for a tree key.
fn node_path(key: &str) -> PathBuf {
    if key.is_empty() {
        PathBuf::from("/")
    } else {
        PathBuf::from(format!("/{key}"))
    }
}

/// Convert a ZIP timestamp to UTC. Returns `None` for out-of-range values.
fn to_utc(dt: ZipDateTime) -> Option<DateTime<Utc>> {
    let date = NaiveDate::from_ymd_opt(
        i32::from(dt.year()),
        u32::from(dt.month()),
        u32::from(dt.day()),
    )?;
    let naive = date.and_hms_opt(
        u32::from(dt.hour()),
        u32::from(dt.minute()),
        u32::from(dt.second()),
    )?;
    Some(DateTime::from_naive_utc_and_offset(naive, Utc))
}

/// Convert a [`ZipError`] into an [`FsError`] with operation context.
fn zip_error(err: ZipError, operation: FsOperation, path: &Path) -> FsError {
    match err {
        ZipError::FileNotFound => {
            FsError::not_found_with_message(path, "entry not found in archive")
        }
        ZipError::Io(io_err) => wrap(io_err, operation, path.to_path_buf()),
        other => FsError::Io {
            operation,
            path: path.to_path_buf(),
            message: other.to_string(),
        },
    }
}

/// Chunk size used when streaming entry content: large enough to keep
/// per-chunk overhead low, small enough that nothing is ever allocated from
/// an untrusted, declared decompressed size.
const STREAM_CHUNK_SIZE: usize = 64 * 1024;

/// Number of chunks a streaming producer may buffer ahead of the consumer.
/// Bounds memory use during decompression and applies backpressure through
/// the channel once the consumer lags behind.
const STREAM_CHANNEL_CAPACITY: usize = 8;

/// Read from `reader` until `buf` is full or EOF is reached.
///
/// Returns the number of bytes filled; a count smaller than `buf.len()`
/// signals EOF. Retries on [`io::ErrorKind::Interrupted`].
fn read_fill<R: Read>(reader: &mut R, buf: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0usize;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => break,
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(filled)
}

/// A [`Stream`] over a bounded [`mpsc::Receiver`].
struct ReceiverStream {
    rx: mpsc::Receiver<Result<Bytes>>,
}

impl Stream for ReceiverStream {
    type Item = Result<Bytes>;

    fn poll_next(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Self::Item>> {
        self.get_mut().rx.poll_recv(cx)
    }
}

/// Read the central directory once and build the in-memory tree of
/// directories and files from the entry names.
///
/// `fallback` is the archive file's own modification time, used for entries
/// without a timestamp and for synthesized directories.
///
/// Entries that address a location outside the archive root are skipped and
/// their raw names returned as the second element of the tuple, so the caller
/// can report them; they never reach the tree.
fn build_tree(
    zip: &mut ZipArchive<fs_err::File>,
    fallback: DateTime<Utc>,
) -> (HashMap<String, ZipEntryInfo>, Vec<String>) {
    let mut tree: HashMap<String, ZipEntryInfo> = HashMap::new();
    let mut rejected: Vec<String> = Vec::new();
    tree.insert(
        String::new(),
        ZipEntryInfo {
            name: String::new(),
            is_dir: true,
            entry_index: None,
            size: 0,
            modified: fallback,
            children: Vec::new(),
        },
    );
    for index in 0..zip.len() {
        // Skip entries that cannot be read from the central directory.
        let Ok(entry) = zip.by_index(index) else {
            continue;
        };
        // Skip entries whose name cannot be decoded.
        let Ok(name) = entry.name() else {
            continue;
        };
        // Skip entries that would escape the archive root when later joined
        // onto a real destination, recording them for the caller.
        if !entry_is_confined(&name) {
            rejected.push(name.into_owned());
            continue;
        }
        let key = normalize_key(&name);
        if key.is_empty() {
            continue;
        }
        let modified =
            entry.last_modified().and_then(to_utc).unwrap_or(fallback);
        if entry.is_dir() {
            match tree.get_mut(&key) {
                // An explicit directory entry refines a synthesized one.
                Some(info) if info.is_dir => info.modified = modified,
                // A file with the same name wins; such archives are
                // pathological and not worth special-casing further.
                Some(_) => {}
                None => {
                    tree.insert(
                        key.clone(),
                        ZipEntryInfo {
                            name: name_of(&key),
                            is_dir: true,
                            entry_index: None,
                            size: 0,
                            modified,
                            children: Vec::new(),
                        },
                    );
                }
            }
        } else {
            tree.insert(
                key.clone(),
                ZipEntryInfo {
                    name: name_of(&key),
                    is_dir: false,
                    entry_index: Some(index),
                    size: entry.size(),
                    modified,
                    children: Vec::new(),
                },
            );
            // Synthesize missing ancestor directories from the prefix.
            let mut parent = parent_of(&key);
            while !parent.is_empty() && !tree.contains_key(parent) {
                tree.insert(
                    parent.to_owned(),
                    ZipEntryInfo {
                        name: name_of(parent),
                        is_dir: true,
                        entry_index: None,
                        size: 0,
                        modified: fallback,
                        children: Vec::new(),
                    },
                );
                parent = parent_of(parent);
            }
        }
    }
    // Link every entry into its parent's child list, then sort.
    let keys: Vec<String> =
        tree.keys().filter(|key| !key.is_empty()).cloned().collect();
    for key in keys {
        let parent = parent_of(&key);
        if let Some(dir) = tree.get_mut(parent) {
            dir.children.push(key);
        }
    }
    for info in tree.values_mut() {
        info.children.sort();
    }
    (tree, rejected)
}

// ---------------------------------------------------------------------------
// ZipFile (read-only file handle)
// ---------------------------------------------------------------------------

/// A read-only file handle over the decompressed content of one archive
/// entry.
pub struct ZipFile {
    meta: Metadata,
    data: Bytes,
    /// Read cursor. Kept separate from `data` on purpose: wrapping a
    /// `std::io::Cursor` would make `read` return `WriteZero` when polled
    /// with a full buffer, which hangs `read_to_end`.
    pos: usize,
}

#[async_trait]
impl FsFile for ZipFile {
    fn metadata(&self) -> &Metadata {
        &self.meta
    }

    async fn flush(&mut self) -> Result<()> {
        // Nothing is ever buffered, so flushing is trivially successful.
        Ok(())
    }
}

impl AsyncRead for ZipFile {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        let rest = &me.data[me.pos..];
        let n = usize::min(rest.len(), buf.remaining());
        buf.put_slice(&rest[..n]);
        me.pos += n;
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for ZipFile {
    fn poll_write(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Poll::Ready(Err(io::Error::other("ZipFile is read-only")))
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

// ---------------------------------------------------------------------------
// ZipFs
// ---------------------------------------------------------------------------

/// Read-only ZIP archive provider.
///
/// The archive is opened eagerly at construction and its central directory
/// is turned into an in-memory tree, so path resolution and directory
/// listing never touch the archive again. Only file reads decompress, per
/// read.
///
/// # Node cache
///
/// Every resolved path is cached as a [`Node`] keyed by a monotonically
/// increasing [`u64`] identifier, mirroring
/// [`LocalFs`](crate::local::LocalFs). A reverse lookup map maintains node
/// path \u{2192} ID mappings. The archive is immutable, so nodes are never
/// tombstoned.
pub struct ZipFs {
    /// Human-readable label for this provider instance.
    label: String,
    /// Structured identity of the source this instance was built from.
    key: ProviderKey,
    /// Filesystem instance identifier (hash of the canonical archive path).
    fs_id: FileSystemId<u64>,
    /// Canonical absolute path of the backing archive.
    archive_path: PathBuf,
    /// The opened archive. `ZipArchive::by_index` needs `&mut self`, so
    /// content reads go through a mutex. The `Arc` lets a streaming read
    /// hand the same handle to a blocking producer task (see
    /// [`NodeFileSystem::read_stream_node`]).
    archive: Arc<parking_lot::Mutex<ZipArchive<fs_err::File>>>,
    /// In-memory tree of all archive entries, keyed by normalized
    /// in-archive path (the archive root is the empty key).
    tree: HashMap<String, ZipEntryInfo>,
    /// Raw names of archive entries skipped at construction for escaping the
    /// archive root (parent-directory, filesystem-root, or Windows drive/UNC
    /// prefixed names). Exposed through [`Self::rejected_entries`] so a
    /// caller can warn that these entries were dropped.
    rejected_entries: Vec<String>,
    /// Node cache: node ID \u{2192} node.
    nodes: parking_lot::RwLock<HashMap<u64, Arc<Node>>>,
    /// Reverse lookup: node path \u{2192} node ID.
    path_to_id: parking_lot::RwLock<HashMap<PathBuf, u64>>,
    /// Monotonically increasing counter for node ID generation.
    next_id: AtomicU64,
}

impl ZipFs {
    /// Open the ZIP archive at `archive` as a read-only provider, labeled
    /// with the canonical archive path.
    ///
    /// The label is the cache namespace of the instance (see
    /// [`ContentCache`](crate::hash::ContentCache)), so it names the
    /// archive rather than a bare scheme: distinct archives then never
    /// alias each other and equivalent spellings of one archive keep one
    /// label.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the archive cannot be opened or its central
    /// directory cannot be read.
    pub fn open(archive: impl AsRef<Path>) -> Result<Self> {
        let path = archive.as_ref();
        Self::with_label(archive_label(path), path)
    }

    /// Open the ZIP archive at `archive` with an explicit display
    /// `label`, keyed by the canonical archive path.
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the archive cannot be opened or its central
    /// directory cannot be read.
    pub fn with_label(
        label: impl Into<String>,
        archive: impl AsRef<Path>,
    ) -> Result<Self> {
        let path = archive.as_ref();
        let key = ProviderKey::Archive {
            path: canonical_archive_path(path),
        };
        Self::with_key(label, key, path)
    }

    /// Open the ZIP archive at `archive` with an explicit display
    /// `label` and structural [`key`][ProviderKey].
    ///
    /// # Errors
    ///
    /// Returns [`FsError`] if the archive cannot be opened or its central
    /// directory cannot be read.
    pub fn with_key(
        label: impl Into<String>,
        key: ProviderKey,
        archive: impl AsRef<Path>,
    ) -> Result<Self> {
        let path = archive.as_ref();
        let file = fs_err::File::open(path)
            .map_err(|e| wrap(e, FsOperation::Open, path.to_path_buf()))?;
        // The archive's own mtime is the fallback for entries without a
        // timestamp and for synthesized directories.
        let archive_mtime = file
            .metadata()
            .ok()
            .and_then(|m| m.modified().ok())
            .map(DateTime::<Utc>::from)
            .unwrap_or_default();
        let mut zip = ZipArchive::new(file)
            .map_err(|e| zip_error(e, FsOperation::Open, path))?;
        let (tree, rejected_entries) = build_tree(&mut zip, archive_mtime);
        // The canonical path identifies the archive instance regardless of
        // how it was addressed.
        let canonical = canonical_archive_path(path);
        let mut hasher = DefaultHasher::new();
        canonical.hash(&mut hasher);
        Ok(Self {
            label: label.into(),
            key,
            fs_id: FileSystemId::new(hasher.finish()),
            archive_path: canonical,
            archive: Arc::new(parking_lot::Mutex::new(zip)),
            tree,
            rejected_entries,
            nodes: parking_lot::RwLock::new(HashMap::new()),
            path_to_id: parking_lot::RwLock::new(HashMap::new()),
            next_id: AtomicU64::new(1),
        })
    }

    /// Return the canonical path of the backing archive.
    pub fn archive_path(&self) -> &Path {
        &self.archive_path
    }

    /// Return the structured key naming the source of this instance.
    pub fn provider_key(&self) -> &ProviderKey {
        &self.key
    }

    /// Return the raw names of archive entries that were skipped at
    /// construction because they addressed a location outside the archive
    /// root (parent-directory, filesystem-root, or Windows drive/UNC prefixed
    /// names).
    ///
    /// These entries are absent from the exposed tree, so they never appear
    /// in a listing or a transfer; a caller can surface them as a warning so
    /// the user learns the archive was not read in full.
    pub fn rejected_entries(&self) -> &[String] {
        &self.rejected_entries
    }

    /// Build a [`Node`] for a tree entry.
    fn build_node(
        key: &str,
        info: &ZipEntryInfo,
        parent_id: Option<u64>,
    ) -> Node {
        let path = node_path(key);
        let name = OsString::from(&info.name);
        let metadata = Metadata {
            size: if info.is_dir { 0 } else { info.size },
            created: None,
            modified: info.modified,
            is_dir: info.is_dir,
            is_symlink: false,
            inode: None,
            device_id: None,
            // The provider is read-only, so no write permission is ever
            // reported.
            permissions: if info.is_dir {
                UserPermissions::READ | UserPermissions::EXEC
            } else {
                UserPermissions::READ
            },
        };
        let node = if info.is_dir {
            Node::directory(name, path, metadata)
        } else {
            Node::file(name, path, metadata)
        };
        node.with_parent(parent_id)
    }

    /// Cache a node and return its ID. If the path is already cached, return
    /// the existing ID without replacing the node.
    fn cache_node(&self, node: Node) -> u64 {
        let path = node.path().to_path_buf();
        {
            let ptid = self.path_to_id.read();
            if let Some(&id) = ptid.get(&path) {
                return id;
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let arc_node = Arc::new(node);
        self.nodes.write().insert(id, arc_node);
        self.path_to_id.write().insert(path, id);
        id
    }

    /// Lookup a node ID from a node path in the cache.
    fn lookup_path(&self, path: &Path) -> Option<u64> {
        self.path_to_id.read().get(path).copied()
    }

    /// Resolve the parent directory ID for a node path, if cached.
    fn resolve_parent_id(&self, path: &Path) -> Option<u64> {
        path.parent().and_then(|p| self.lookup_path(p))
    }

    /// Decompress the archive entry with the given central-directory index.
    fn read_entry_bytes(&self, index: usize, path: &Path) -> Result<Bytes> {
        let mut archive = self.archive.lock();
        let mut entry = archive
            .by_index(index)
            .map_err(|e| zip_error(e, FsOperation::Read, path))?;
        // Bound the initial reservation so a huge declared size cannot
        // pre-allocate unboundedly before the first read.
        let reserve = usize::try_from(entry.size())
            .unwrap_or(0)
            .min(8 * 1024 * 1024);
        let mut buf = Vec::with_capacity(reserve);
        entry
            .read_to_end(&mut buf)
            .map_err(|e| wrap(e, FsOperation::Read, path.to_path_buf()))?;
        Ok(Bytes::from(buf))
    }

    /// Resolve the file node `id` to its archive entry index, node path,
    /// and the declared decompressed size from the central directory.
    fn file_entry(&self, id: NodeId<u64>) -> Result<(usize, PathBuf, u64)> {
        let node = self.get_node(id)?;
        let path = node.path().to_path_buf();
        let key = normalize_key(&path.to_string_lossy());
        let info = self.tree.get(&key).ok_or(FsError::StaleNode)?;
        if info.is_dir {
            return Err(FsError::WrongKind {
                expected: "file",
                actual: "directory",
            });
        }
        let index = info.entry_index.ok_or(FsError::StaleNode)?;
        Ok((index, path, node.metadata().size))
    }

    /// Return the node path for a node ID, for error context.
    fn node_path_of(&self, id: NodeId<u64>) -> Result<PathBuf> {
        Ok(self.get_node(id)?.path().to_path_buf())
    }

    /// Build the error every mutating operation fails with.
    fn read_only_error(&self, operation: FsOperation, path: &Path) -> FsError {
        FsError::Io {
            operation,
            path: path.to_path_buf(),
            message: format!("{} is read-only", self.label),
        }
    }
}

impl fmt::Debug for ZipFs {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ZipFs")
            .field("label", &self.label)
            .field("archive_path", &self.archive_path)
            .field("entries", &self.tree.len())
            .finish()
    }
}

// ---------------------------------------------------------------------------
// NodeFileSystem implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl NodeFileSystem for ZipFs {
    type FsId = u64;
    type Nid = u64;
    type Error = FsError;

    fn id(&self) -> FileSystemId<Self::FsId> {
        self.fs_id
    }

    fn label(&self) -> &str {
        &self.label
    }

    async fn resolve_path(&self, path: &Path) -> Result<NodeId<Self::Nid>> {
        // Paths address locations inside the archive; the archive root is
        // the empty key.
        let key = normalize_key(&path.to_string_lossy());
        let npath = node_path(&key);

        // Check cache first.
        if let Some(id) = self.lookup_path(&npath) {
            let node = self.nodes.read().get(&id).cloned();
            return match node {
                Some(n) if n.is_deleted() => Err(FsError::StaleNode),
                Some(_) => Ok(NodeId::new(id)),
                None => Err(FsError::not_found(npath)),
            };
        }

        let info = self.tree.get(&key).ok_or_else(|| {
            FsError::not_found_with_message(
                &npath,
                "entry not found in archive",
            )
        })?;
        let parent_id = self.resolve_parent_id(&npath);
        let node = Self::build_node(&key, info, parent_id);
        Ok(NodeId::new(self.cache_node(node)))
    }

    async fn resolve_symlink(
        &self,
        id: NodeId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>> {
        // ZIP entries are never exposed as symlinks, so there is no target
        // to resolve.
        let node = self.get_node(id)?;
        Err(FsError::WrongKind {
            expected: "symlink",
            actual: match node.kind() {
                NodeKind::Directory { .. } => "directory",
                NodeKind::File => "file",
                NodeKind::Symlink { .. } => "symlink",
                NodeKind::Special => "special",
            },
        })
    }

    fn get_node(&self, id: NodeId<Self::Nid>) -> Result<Arc<Node>> {
        let nodes = self.nodes.read();
        match nodes.get(id.get()).cloned() {
            Some(node) if node.is_deleted() => Err(FsError::StaleNode),
            Some(node) => Ok(node),
            None => {
                drop(nodes);
                Err(FsError::not_found_with_message(
                    PathBuf::from("(unknown node)"),
                    "node is not in the cache",
                ))
            }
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
        // Metadata-only cache update, allowed on a read-only provider.
        let mut nodes = self.nodes.write();
        let Some(arc) = nodes.get_mut(id.get()) else {
            return Err(FsError::not_found_with_message(
                PathBuf::from("(unknown node)"),
                "node is not in the cache",
            ));
        };
        Arc::make_mut(arc).set_cached_hash(hash);
        Ok(())
    }

    async fn read_dir_node(&self, dir_id: DirId<Self::Nid>) -> Result<()> {
        let dir_node = self.get_node(dir_id.as_node_id())?;
        if !dir_node.kind().is_directory() {
            return Err(FsError::WrongKind {
                expected: "directory",
                actual: "file",
            });
        }
        let key = normalize_key(&dir_node.path().to_string_lossy());
        let info = self.tree.get(&key).ok_or(FsError::StaleNode)?;

        let mut child_names = Vec::with_capacity(info.children.len());
        for child_key in &info.children {
            let Some(child_info) = self.tree.get(child_key) else {
                continue;
            };
            child_names.push(child_info.name.clone().into());
            let child_node =
                Self::build_node(child_key, child_info, Some(*dir_id.get()));
            self.cache_node(child_node);
        }

        // Update the directory node's children.
        {
            let mut nodes = self.nodes.write();
            if let Some(arc) = nodes.get_mut(dir_id.get()) {
                Arc::make_mut(arc).set_children(child_names);
            }
        }
        Ok(())
    }

    async fn open_node(
        &self,
        id: FileId<Self::Nid>,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>> {
        let node = self.get_node(id.as_node_id())?;
        if !matches!(mode, OpenMode::Read) {
            return Err(self.read_only_error(FsOperation::Open, node.path()));
        }
        let path = node.path().to_path_buf();
        let key = normalize_key(&path.to_string_lossy());
        let info = self.tree.get(&key).ok_or(FsError::StaleNode)?;
        if info.is_dir {
            return Err(FsError::WrongKind {
                expected: "file",
                actual: "directory",
            });
        }
        let index = info.entry_index.ok_or(FsError::StaleNode)?;
        let data = self.read_entry_bytes(index, &path)?;
        Ok(Box::new(ZipFile {
            meta: node.metadata().clone(),
            data,
            pos: 0,
        }))
    }

    async fn read_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        let (index, path, _) = self.file_entry(id.as_node_id())?;
        let data = self.read_entry_bytes(index, &path)?;
        let Some(r) = range else {
            return Ok(data);
        };
        // Validate and clamp the range like LocalFs does.
        if r.start >= r.end {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Read,
                path,
                message: format!(
                    "invalid range: start ({}) must be less than end ({})",
                    r.start, r.end
                ),
            });
        }
        let size = data.len() as u64;
        if r.start >= size {
            return Ok(Bytes::new());
        }
        let end = r.end.min(size);
        Ok(data.slice(r.start as usize..end as usize))
    }

    async fn read_stream_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
        let (index, path, declared) = self.file_entry(id.as_node_id())?;
        // Validate the range before touching the archive.
        if let Some(r) = &range
            && r.start >= r.end
        {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Read,
                path,
                message: format!(
                    "invalid range: start ({}) must be less than end ({})",
                    r.start, r.end
                ),
            });
        }
        // The declared decompressed size only clamps the range end so the
        // stream is finite; chunks are always allocated at a fixed size and
        // reading stops at the entry's real EOF, so an entry lying about its
        // size can never inflate the read.
        let cap = if declared == 0 { u64::MAX } else { declared };
        let (start, end) = match range {
            Some(r) => (r.start, r.end.min(cap)),
            None => (0, cap),
        };
        if start >= end {
            return Ok(Box::pin(stream::empty::<Result<Bytes>>()));
        }
        let total = end - start;
        let archive = Arc::clone(&self.archive);
        let (tx, rx) = mpsc::channel::<Result<Bytes>>(STREAM_CHANNEL_CAPACITY);
        // A blocking producer decompresses the entry through the shared
        // archive handle and pushes fixed-size chunks over a bounded
        // channel: the consumer's pull rate back-pressures decompression,
        // and a dropped receiver stops the read early. The mutex is held
        // while the producer waits on a full channel, so concurrent archive
        // operations on the same handle wait too — the archive is never
        // read faster than the transfer drains it.
        tokio::task::spawn_blocking(move || {
            let mut guard = archive.lock();
            // `Err(None)` signals the consumer vanished; `Err(Some(_))` is
            // a read failure to report through the stream.
            let mut produce =
                || -> std::result::Result<(), Option<FsError>> {
                    let mut entry = guard.by_index(index).map_err(|e| {
                        Some(zip_error(e, FsOperation::Read, &path))
                    })?;
                    let mut buf = vec![0u8; STREAM_CHUNK_SIZE];
                    let mut to_skip = start;
                    let mut remaining = total;
                    while remaining > 0 {
                        let len = if to_skip > 0 {
                            std::cmp::min(to_skip, STREAM_CHUNK_SIZE as u64)
                                as usize
                        } else {
                            std::cmp::min(remaining, STREAM_CHUNK_SIZE as u64)
                                as usize
                        };
                        let n = read_fill(&mut entry, &mut buf[..len])
                            .map_err(|e| {
                                Some(wrap(e, FsOperation::Read, path.clone()))
                            })?;
                        if n == 0 {
                            // Real EOF before the requested region ends.
                            return Ok(());
                        }
                        if to_skip > 0 {
                            to_skip -= n as u64;
                        } else {
                            remaining -= n as u64;
                            let chunk = Bytes::copy_from_slice(&buf[..n]);
                            // Fails once the receiver is dropped: stop.
                            block_on(tx.send(Ok(chunk))).map_err(|_| None)?;
                        }
                    }
                    Ok(())
                };
            if let Err(Some(err)) = produce() {
                // Ignore a send error: the receiver is already gone.
                let _ = block_on(tx.send(Err(err)));
            }
            // Dropping `tx` here ends the receiver's stream.
        });
        Ok(Box::pin(ReceiverStream { rx }))
    }
}

// ---------------------------------------------------------------------------
// WritableFileSystem implementation (all operations refused)
// ---------------------------------------------------------------------------

#[async_trait]
impl WritableFileSystem for ZipFs {
    async fn create_file(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<FileId<Self::Nid>> {
        let path = self.node_path_of(parent.as_node_id())?.join(name);
        Err(self.read_only_error(FsOperation::CreateFile, &path))
    }

    async fn create_dir_node(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<DirId<Self::Nid>> {
        let path = self.node_path_of(parent.as_node_id())?.join(name);
        Err(self.read_only_error(FsOperation::CreateDir, &path))
    }

    async fn create_symlink(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
        _target: &Path,
    ) -> Result<NodeId<Self::Nid>> {
        let path = self.node_path_of(parent.as_node_id())?.join(name);
        Err(self.read_only_error(FsOperation::CreateSymlink, &path))
    }

    async fn write_node(
        &self,
        id: FileId<Self::Nid>,
        _data: Bytes,
    ) -> Result<()> {
        let path = self.node_path_of(id.as_node_id())?;
        Err(self.read_only_error(FsOperation::Write, &path))
    }

    async fn write_stream_node(
        &self,
        id: FileId<Self::Nid>,
        _chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
    ) -> Result<()> {
        // Fail before touching the stream: a read-only archive must not
        // buffer a payload it is going to reject anyway.
        let path = self.node_path_of(id.as_node_id())?;
        Err(self.read_only_error(FsOperation::Write, &path))
    }

    async fn flush_node(&self, id: FileId<Self::Nid>) -> Result<()> {
        let path = self.node_path_of(id.as_node_id())?;
        Err(self.read_only_error(FsOperation::Flush, &path))
    }

    async fn remove_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        let path = self.node_path_of(id)?;
        Err(self.read_only_error(FsOperation::Remove, &path))
    }

    async fn remove_all_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        let path = self.node_path_of(id)?;
        Err(self.read_only_error(FsOperation::Remove, &path))
    }

    async fn rename_node(
        &self,
        id: NodeId<Self::Nid>,
        _new_name: &OsStr,
    ) -> Result<()> {
        let path = self.node_path_of(id)?;
        Err(self.read_only_error(FsOperation::Rename, &path))
    }

    async fn copy_node(
        &self,
        src: NodeId<Self::Nid>,
        _dst: DirId<Self::Nid>,
        _options: &CopyOptions,
    ) -> Result<NodeId<Self::Nid>> {
        let path = self.node_path_of(src)?;
        Err(self.read_only_error(FsOperation::Copy, &path))
    }

    async fn move_node(
        &self,
        src: NodeId<Self::Nid>,
        _dst: DirId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>> {
        let path = self.node_path_of(src)?;
        Err(self.read_only_error(FsOperation::Move, &path))
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use ::zip::{CompressionMethod, ZipWriter, write::SimpleFileOptions};
    use chrono::{TimeZone, Utc};
    use tempfile::tempdir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    /// Item type of the content streams produced by `read_stream_node`.
    type Chunk = crate::error::Result<Bytes>;

    /// The timestamp every sample entry carries.
    fn sample_time() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 1, 2, 3, 4, 6).unwrap()
    }

    /// Build a small archive: two top-level files, a nested directory, and
    /// an explicit empty directory entry.
    fn sample_zip(dir: &Path) -> PathBuf {
        let path = dir.join("archive.zip");
        let file = fs_err::File::create(&path).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated)
            .last_modified_time(
                ::zip::DateTime::from_date_and_time(2026, 1, 2, 3, 4, 6)
                    .unwrap(),
            );
        zw.start_file("hello.txt", opts).unwrap();
        zw.write_all(b"hello zip").unwrap();
        zw.start_file("docs/readme.md", opts).unwrap();
        zw.write_all(b"# readme").unwrap();
        zw.start_file("docs/nested/deep.txt", opts).unwrap();
        zw.write_all(b"deep content").unwrap();
        zw.add_directory("empty/", opts).unwrap();
        zw.finish().unwrap();
        path
    }

    fn sample_fs(dir: &Path) -> ZipFs {
        ZipFs::open(sample_zip(dir)).unwrap()
    }

    async fn file_id(fs: &ZipFs, path: &str) -> FileId<u64> {
        let id = fs.resolve_path(Path::new(path)).await.unwrap();
        FileId::new(*id.get())
    }

    #[tokio::test]
    async fn resolve_and_read_file() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = file_id(&fs, "/hello.txt").await;
        let data = fs.read_node(id, None).await.unwrap();
        assert_eq!(data.as_ref(), b"hello zip");
    }

    #[tokio::test]
    async fn metadata_size_is_dir_and_modified() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());

        let id = fs.resolve_path(Path::new("/hello.txt")).await.unwrap();
        let meta = fs.node_metadata(id).unwrap();
        assert_eq!(meta.size, 9);
        assert!(!meta.is_dir);
        assert_eq!(meta.modified, sample_time());

        // `docs` has no explicit entry: it is synthesized from prefixes.
        let id = fs.resolve_path(Path::new("/docs")).await.unwrap();
        let meta = fs.node_metadata(id).unwrap();
        assert!(meta.is_dir);

        // `empty` is an explicit directory entry.
        let id = fs.resolve_path(Path::new("/empty")).await.unwrap();
        let meta = fs.node_metadata(id).unwrap();
        assert!(meta.is_dir);
        assert_eq!(meta.size, 0);
        assert_eq!(meta.modified, sample_time());
    }

    #[tokio::test]
    async fn read_dir_root_lists_top_level_entries() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = fs.resolve_path(Path::new("/")).await.unwrap();
        let dir_id = DirId::new(*id.get());
        fs.read_dir_node(dir_id).await.unwrap();
        let node = fs.get_node(id).unwrap();
        let NodeKind::Directory { children } = node.kind() else {
            panic!("root must be a directory");
        };
        let children = children.as_deref().unwrap();
        assert_eq!(children, ["docs", "empty", "hello.txt"]);
    }

    #[tokio::test]
    async fn read_nested_dir_and_file() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = fs.resolve_path(Path::new("/docs")).await.unwrap();
        fs.read_dir_node(DirId::new(*id.get())).await.unwrap();
        let node = fs.get_node(id).unwrap();
        let NodeKind::Directory { children } = node.kind() else {
            panic!("docs must be a directory");
        };
        assert_eq!(children.as_deref().unwrap(), ["nested", "readme.md"]);

        let id = fs.resolve_path(Path::new("/docs/nested/deep.txt")).await;
        let data = fs
            .read_node(FileId::new(*id.unwrap().get()), None)
            .await
            .unwrap();
        assert_eq!(data.as_ref(), b"deep content");
    }

    #[tokio::test]
    async fn resolve_relative_paths_works() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        // Both `docs/readme.md` and `/docs/readme.md` address the entry.
        let rel = fs.resolve_path(Path::new("docs/readme.md")).await.unwrap();
        let abs = fs.resolve_path(Path::new("/docs/readme.md")).await.unwrap();
        assert_eq!(rel, abs);
    }

    #[tokio::test]
    async fn missing_entry_is_not_found() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let err = fs
            .resolve_path(Path::new("/missing.txt"))
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::NotFound { .. }));
    }

    #[tokio::test]
    async fn read_range_is_clamped_and_validated() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = file_id(&fs, "/hello.txt").await;

        let data = fs.read_node(id, Some(6..9)).await.unwrap();
        assert_eq!(data.as_ref(), b"zip");
        // End beyond EOF is clamped.
        let data = fs.read_node(id, Some(6..1000)).await.unwrap();
        assert_eq!(data.as_ref(), b"zip");
        // Start beyond EOF yields an empty read.
        let data = fs.read_node(id, Some(100..200)).await.unwrap();
        assert!(data.is_empty());
        // Inverted ranges are rejected.
        let err = fs.read_node(id, Some(5..5)).await.unwrap_err();
        assert!(matches!(err, FsError::InvalidArgument { .. }));
    }

    #[tokio::test]
    async fn open_node_reads_through_handle() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = file_id(&fs, "/docs/readme.md").await;
        let mut handle = fs.open_node(id, OpenMode::Read).await.unwrap();
        assert_eq!(handle.metadata().size, 8);
        let mut buf = Vec::new();
        handle.read_to_end(&mut buf).await.unwrap();
        assert_eq!(buf, b"# readme");
        // Writing through the handle fails.
        let err = match handle.write_all(b"nope").await {
            Ok(()) => panic!("writing to a read-only handle must fail"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("read-only"));
    }

    #[tokio::test]
    async fn open_node_write_mode_is_refused() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = file_id(&fs, "/hello.txt").await;
        let err = match fs.open_node(id, OpenMode::Write).await {
            Ok(_) => panic!("write mode must be refused"),
            Err(e) => e,
        };
        match err {
            FsError::Io { message, .. } => {
                assert!(message.contains("read-only"));
            }
            other => panic!("expected an Io read-only error, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn read_stream_yields_content() {
        use futures::StreamExt;
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = file_id(&fs, "/hello.txt").await;
        let mut s = fs.read_stream_node(id, None).await.unwrap();
        let mut out = Vec::new();
        while let Some(chunk) = s.next().await {
            out.extend_from_slice(&chunk.unwrap());
        }
        assert_eq!(out, b"hello zip");
    }

    /// Deterministic, short-period content so a large entry deflates to a
    /// tiny archive while still being verifiable byte by byte.
    fn pattern_bytes(len: usize) -> Vec<u8> {
        (0..len).map(|i| (i % 251) as u8).collect()
    }

    /// Build an archive with a single deflated `big.bin` entry of
    /// `entry_len` decompressed bytes.
    fn big_zip(dir: &Path, entry_len: usize) -> PathBuf {
        let path = dir.join("big.zip");
        let file = fs_err::File::create(&path).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Deflated);
        zw.start_file("big.bin", opts).unwrap();
        zw.write_all(&pattern_bytes(entry_len)).unwrap();
        zw.finish().unwrap();
        path
    }

    /// Streaming a 10 MiB deflated entry must deliver bounded chunks with
    /// the correct content, never a single 10 MiB `Bytes`.
    #[tokio::test]
    async fn read_stream_yields_bounded_chunks() {
        use futures::StreamExt;
        const TEN_MIB: usize = 10 * 1024 * 1024;
        const MAX_CHUNK: usize = 64 * 1024;
        let dir = tempdir().unwrap();
        let fs = ZipFs::open(big_zip(dir.path(), TEN_MIB)).unwrap();
        let id = file_id(&fs, "/big.bin").await;
        let mut s = fs.read_stream_node(id, None).await.unwrap();
        let mut total = 0usize;
        let mut chunks = 0usize;
        while let Some(chunk) = s.next().await {
            let chunk = chunk.unwrap();
            assert!(
                chunk.len() <= MAX_CHUNK,
                "chunk of {} bytes exceeds the streaming bound",
                chunk.len()
            );
            // The pattern is period-length independent, so each byte must
            // match its absolute offset into the entry.
            for (off, byte) in chunk.iter().enumerate() {
                assert_eq!(*byte, ((total + off) % 251) as u8);
            }
            total += chunk.len();
            chunks += 1;
        }
        assert_eq!(total, TEN_MIB);
        assert!(
            chunks > 1,
            "a 10 MiB entry must not arrive as a single chunk"
        );
    }

    /// `read_stream_node` honors its range argument with the same clamping
    /// and validation rules as `read_node`.
    #[tokio::test]
    async fn read_stream_honors_range() {
        use futures::StreamExt;

        async fn collect(
            mut s: impl futures::Stream<Item = Chunk> + Unpin,
        ) -> Vec<u8> {
            let mut out = Vec::new();
            while let Some(chunk) = s.next().await {
                out.extend_from_slice(&chunk.unwrap());
            }
            out
        }

        const ENTRY: usize = 1024 * 1024;
        let dir = tempdir().unwrap();
        let fs = ZipFs::open(big_zip(dir.path(), ENTRY)).unwrap();
        let id = file_id(&fs, "/big.bin").await;

        let s = fs.read_stream_node(id, Some(1_000..2_048)).await.unwrap();
        assert_eq!(collect(s).await, pattern_bytes(2_048)[1_000..]);

        // An end past the entry size is clamped to the entry size.
        let s = fs
            .read_stream_node(id, Some((ENTRY - 8) as u64..4 * ENTRY as u64))
            .await
            .unwrap();
        let full = pattern_bytes(ENTRY);
        assert_eq!(collect(s).await, full[ENTRY - 8..]);

        // A start at or past the entry size yields an empty stream.
        let s = fs
            .read_stream_node(id, Some(ENTRY as u64..ENTRY as u64 + 10))
            .await
            .unwrap();
        assert!(collect(s).await.is_empty());

        // Inverted ranges are rejected.
        let result = fs.read_stream_node(id, Some(5..5)).await;
        assert!(matches!(result, Err(FsError::InvalidArgument { .. })));
    }

    #[tokio::test]
    async fn mutating_ops_are_refused() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let root = fs.resolve_path(Path::new("/")).await.unwrap();
        let root_dir = DirId::new(*root.get());

        let err = fs
            .create_file(root_dir, OsStr::new("new.txt"))
            .await
            .unwrap_err();
        match err {
            FsError::Io {
                operation, message, ..
            } => {
                assert_eq!(operation, FsOperation::CreateFile);
                assert!(message.contains("read-only"));
            }
            other => panic!("expected an Io read-only error, got {other:?}"),
        }
        let err = fs.remove_node(root).await.unwrap_err();
        assert!(matches!(err, FsError::Io { .. }));
        let hello = fs.resolve_path(Path::new("/hello.txt")).await.unwrap();
        let err = fs
            .rename_node(hello, OsStr::new("x.txt"))
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::Io { .. }));
    }

    #[tokio::test]
    async fn set_node_hash_caches_on_node() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = fs.resolve_path(Path::new("/hello.txt")).await.unwrap();
        fs.set_node_hash(id, "abc123".into()).unwrap();
        assert_eq!(fs.get_node(id).unwrap().cached_hash(), Some("abc123"));
    }

    #[tokio::test]
    async fn resolve_symlink_is_wrong_kind() {
        let dir = tempdir().unwrap();
        let fs = sample_fs(dir.path());
        let id = fs.resolve_path(Path::new("/hello.txt")).await.unwrap();
        let err = fs.resolve_symlink(id).await.unwrap_err();
        assert!(matches!(
            err,
            FsError::WrongKind {
                expected: "symlink",
                actual: "file"
            }
        ));
    }

    #[test]
    fn label_and_deterministic_id() {
        let dir = tempdir().unwrap();
        let path = sample_zip(dir.path());
        let fs1 = ZipFs::with_label("left", &path).unwrap();
        let fs2 = ZipFs::open(&path).unwrap();
        assert_eq!(fs1.label(), "left");
        assert_eq!(fs1.id(), fs2.id());
        assert_eq!(fs1.archive_path(), fs_err::canonicalize(&path).unwrap());
    }

    #[test]
    fn open_missing_archive_fails() {
        let err = ZipFs::open("/nonexistent/archive.zip").unwrap_err();
        assert!(matches!(err, FsError::NotFound { .. }));
    }

    /// Build an archive whose entries try to escape the archive root: a
    /// parent-directory entry, a nested entry that climbs out, a filesystem-
    /// root anchor, and a Windows drive prefix, plus one safe entry.
    fn traversal_zip(dir: &Path) -> PathBuf {
        let path = dir.join("evil.zip");
        let file = fs_err::File::create(&path).unwrap();
        let mut zw = ZipWriter::new(file);
        let opts = SimpleFileOptions::default()
            .compression_method(CompressionMethod::Stored);
        for (name, body) in [
            ("../evil.txt", b"escape".as_slice()),
            ("a/../../evil2.txt", b"escape2".as_slice()),
            ("/etc/passwd", b"root".as_slice()),
            ("C:\\evil.txt", b"win".as_slice()),
            ("good.txt", b"ok".as_slice()),
        ] {
            zw.start_file(name, opts).unwrap();
            zw.write_all(body).unwrap();
        }
        zw.finish().unwrap();
        path
    }

    #[tokio::test]
    async fn escaping_entries_are_rejected_and_recorded() {
        let dir = tempdir().unwrap();
        let fs = ZipFs::open(traversal_zip(dir.path())).unwrap();

        // Only the confined entry reaches the tree.
        assert!(fs.tree.contains_key("good.txt"));
        // No tree key may carry a parent-directory component, and the `..`
        // ancestor directory is never synthesized.
        for key in fs.tree.keys() {
            assert!(
                !key.split('/').any(|part| part == ".."),
                "tree key escapes the archive root: {key:?}"
            );
        }
        assert!(!fs.tree.contains_key(".."));
        assert!(!fs.tree.contains_key("etc/passwd"));

        // The rejected names are recorded so a caller can warn about them.
        let rejected = fs.rejected_entries();
        for name in [
            "../evil.txt",
            "a/../../evil2.txt",
            "/etc/passwd",
            "C:\\evil.txt",
        ] {
            assert!(
                rejected.iter().any(|r| r == name),
                "expected {name:?} to be recorded as rejected, got \
                 {rejected:?}"
            );
        }

        // The provider never resolves an escaped path.
        assert!(fs.resolve_path(Path::new("/../evil.txt")).await.is_err());
        assert!(fs.resolve_path(Path::new("/etc/passwd")).await.is_err());

        // Listing the root never exposes `..`.
        let root = fs.resolve_path(Path::new("/")).await.unwrap();
        fs.read_dir_node(DirId::new(*root.get())).await.unwrap();
        let node = fs.get_node(root).unwrap();
        let NodeKind::Directory { children } = node.kind() else {
            panic!("root must be a directory");
        };
        let children = children.as_deref().unwrap();
        assert!(children.contains(&OsString::from("good.txt")));
        assert!(!children.iter().any(|c| c.as_os_str() == OsStr::new("..")));
    }
}
