// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! FTP filesystem provider.
//!
//! Provides access to remote FTP/FTPS servers through the
//! [`NodeFileSystem`] and [`WritableFileSystem`] traits. Uses `suppaftp`
//! for the underlying client.
//!
//! # Connection management
//!
//! The FTP connection is lazily established on first use and protected by a
//! [`tokio::sync::Mutex`] because `suppaftp::tokio::ImplAsyncFtpStream`
//! requires `&mut self` for all operations.
//!
//! # Configuration
//!
//! FTP providers are configured via a profile that specifies the host, port,
//! and credentials. The profile is resolved at construction time; see
//! [`FtpConfig`].

use std::{
    collections::hash_map::DefaultHasher,
    ffi::OsStr,
    fmt,
    hash::{Hash, Hasher},
    io,
    ops::Range,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use async_trait::async_trait;
use bytes::{Buf, Bytes};
use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
use futures::{Stream, StreamExt, stream};
use suppaftp::{
    FtpError,
    tokio::{
        AsyncRustlsConnector, AsyncRustlsFtpStream, TokioTlsStream,
        TransferStream,
    },
    types::FileType,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
#[cfg(test)]
use tokio_rustls::rustls::pki_types::CertificateDer;
use tokio_rustls::{
    TlsConnector,
    rustls::{ClientConfig, RootCertStore, pki_types::ServerName},
};

use crate::{
    error::{FsError, FsOperation, Result},
    file::FsFile,
    fs::{CopyOptions, NodeFileSystem, OpenMode, WritableFileSystem},
    identity::{DirId, FileId, FileSystemId, NodeId},
    meta::Metadata,
    node::{Node, NodeKind},
    node_cache::NodeCache,
    profile::ProviderType,
    provider::ProviderKey,
    stream::STREAM_CHUNK_SIZE,
};

// ---------------------------------------------------------------------------
// Type aliases
// ---------------------------------------------------------------------------

/// Concrete node ID type for the FTP provider.
pub type FtpNodeId = NodeId<u64>;

/// Concrete directory ID type for the FTP provider.
pub type FtpDirId = DirId<u64>;

/// Concrete file ID type for the FTP provider.
pub type FtpFileId = FileId<u64>;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// FTP provider configuration.
///
/// Holds the parameters needed to connect to an FTP server.
#[derive(Clone)]
pub struct FtpConfig {
    /// Server hostname or IP address.
    pub host: String,
    /// Server port (default 21; `ftps` is explicit FTPS via `AUTH TLS` on
    /// the ordinary FTP port, not implicit TLS on 990).
    pub port: u16,
    /// Username for authentication.
    pub username: String,
    /// Password for authentication. Should be loaded from a secure store.
    pub password: String,
    /// Use FTPS: upgrade the plaintext connection with `AUTH TLS`
    /// (explicit FTPS) before login. Both the command channel and the data
    /// channel are then protected with TLS (`PBSZ 0` / `PROT P`).
    pub tls: bool,
    /// Optional initial working directory.
    pub root_path: Option<PathBuf>,
}

impl fmt::Debug for FtpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FtpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &"[REDACTED]")
            .field("tls", &self.tls)
            .field("root_path", &self.root_path)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Error conversion
// ---------------------------------------------------------------------------

/// Convert an `FtpError` into an `FsError` with operation context.
fn ftp_error_to_fs(
    err: FtpError,
    operation: FsOperation,
    path: PathBuf,
) -> FsError {
    FsError::Io {
        operation,
        path,
        message: err.to_string(),
    }
}

/// Convert an `io::Error` into an `FsError` with operation context.
fn io_error_to_fs(
    err: io::Error,
    operation: FsOperation,
    path: PathBuf,
) -> FsError {
    crate::error::wrap(err, operation, path)
}

/// Build the rustls client configuration from an explicit root store.
#[expect(
    deprecated,
    reason = "rustls 0.23.49 deprecates the crate-feature default provider \
              builder; ring is the only enabled provider"
)]
fn ftps_client_config_with_roots(root_store: RootCertStore) -> ClientConfig {
    ClientConfig::builder()
        .with_root_certificates(root_store)
        .with_no_client_auth()
}

/// Build the root store from the bundled webpki roots.
fn ftps_webpki_root_store() -> RootCertStore {
    let mut root_store = RootCertStore::empty();
    root_store.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    root_store
}

/// Convert a parsed `MDTM` timestamp into a UTC `chrono` timestamp.
///
/// `MDTM` timestamps are UTC by definition. A value outside `chrono`'s
/// representable range yields `None`.
fn mdtm_to_utc(dt: jiff::civil::DateTime) -> Option<DateTime<Utc>> {
    let date = NaiveDate::from_ymd_opt(
        i32::from(dt.year()),
        u32::try_from(dt.month()).ok()?,
        u32::try_from(dt.day()).ok()?,
    )?;
    let time = NaiveTime::from_hms_nano_opt(
        u32::try_from(dt.hour()).ok()?,
        u32::try_from(dt.minute()).ok()?,
        u32::try_from(dt.second()).ok()?,
        u32::try_from(dt.subsec_nanosecond()).ok()?,
    )?;
    Some(DateTime::from_naive_utc_and_offset(
        date.and_time(time),
        Utc,
    ))
}

/// Build the rustls client configuration used for FTPS connections.
///
/// Certificates are validated against the bundled webpki root store, so a
/// server presenting an unknown or mismatched certificate is refused.
fn ftps_client_config() -> ClientConfig {
    ftps_client_config_with_roots(ftps_webpki_root_store())
}

// ---------------------------------------------------------------------------
// FtpFile — handle for an opened FTP file
// ---------------------------------------------------------------------------

/// Mode for an FTP file handle.
enum FtpFileMode {
    /// Opened for reading; content is loaded at open time.
    Read {
        /// Buffered file content.
        data: Vec<u8>,
        /// Read position within the buffered data.
        pos: usize,
    },
    /// Opened for writing; data is buffered until flush/shutdown/drop.
    Write(Vec<u8>),
}

/// A file handle backed by an FTP connection.
///
/// For reads, the entire file is downloaded at open time and served from
/// memory. For writes, data is buffered and uploaded on `shutdown` or `drop`.
struct FtpFile {
    /// Shared reference to the FTP filesystem provider.
    fs: Arc<FtpFs>,
    /// Absolute path of the file (our internal representation).
    path: PathBuf,
    /// Cached metadata captured at open time.
    meta: Metadata,
    /// Current mode and associated data.
    mode: FtpFileMode,
}

#[async_trait]
impl FsFile for FtpFile {
    fn metadata(&self) -> &Metadata {
        &self.meta
    }

    async fn flush(&mut self) -> Result<()> {
        match &self.mode {
            FtpFileMode::Read { .. } => Ok(()),
            FtpFileMode::Write(data) => {
                if data.is_empty() {
                    return Ok(());
                }
                // Upload the buffered data.
                let data_copy = data.clone();
                let path = self.path.clone();
                let ftp_path = self.fs.to_ftp_path(&path)?;
                let mut conn = self.fs.connection.lock().await;
                let stream = conn.as_mut().ok_or(FsError::Io {
                    operation: FsOperation::Write,
                    path: path.clone(),
                    message: "FTP connection not established".into(),
                })?;
                let _ = stream.transfer_type(FileType::Binary).await;
                let mut cursor = std::io::Cursor::new(data_copy);
                stream.put_file(&ftp_path, &mut cursor).await.map_err(
                    |e| ftp_error_to_fs(e, FsOperation::Write, path.clone()),
                )?;
                // Clear buffered data after successful upload.
                let FtpFileMode::Write(ref mut d) = self.mode else {
                    unreachable!();
                };
                d.clear();
                Ok(())
            }
        }
    }
}

impl AsyncRead for FtpFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let FtpFileMode::Read { data, pos } = &mut self.mode else {
            // In write mode, reading returns EOF.
            return Poll::Ready(Ok(()));
        };

        if *pos >= data.len() {
            return Poll::Ready(Ok(()));
        }

        let remaining = &data[*pos..];
        let to_copy = std::cmp::min(remaining.len(), buf.remaining());
        buf.put_slice(&remaining[..to_copy]);
        *pos += to_copy;

        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for FtpFile {
    fn poll_write(
        mut self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let FtpFileMode::Write(data) = &mut self.mode else {
            // In read mode, writing is a no-op (discard data).
            return Poll::Ready(Ok(buf.len()));
        };
        data.extend_from_slice(buf);
        Poll::Ready(Ok(buf.len()))
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        // FTP writes are streamed; flush is handled by shutdown or
        // FsFile::flush.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        // Upload is triggered by the async FsFile::flush() or happens
        // on explicit flush. Shutdown just signals completion.
        Poll::Ready(Ok(()))
    }
}

impl Drop for FtpFile {
    fn drop(&mut self) {
        // Nothing to clean up; FTP uploads are done via the async flush.
    }
}

// ---------------------------------------------------------------------------
// Chunked upload adapter
// ---------------------------------------------------------------------------

/// Adapts a chunk stream to the `AsyncRead` interface that `suppaftp`'s
/// upload consumes.
///
/// The adapter pulls one chunk at a time from the stream as the upload
/// drains it, so a transfer can be stored without ever holding the whole
/// file in memory.
struct ChunkReader {
    /// The remaining chunks, with provider errors mapped to `io::Error`
    /// (carrying the original error as the payload) so the adapter stays
    /// within the `AsyncRead` error type.
    chunks: Pin<Box<dyn Stream<Item = io::Result<Bytes>> + Send>>,
    /// The chunk currently being drained.
    pending: Option<Bytes>,
    /// `true` once the stream ended, so a drained adapter never polls the
    /// stream again.
    eof: bool,
}

impl ChunkReader {
    /// Wrap a provider chunk stream for upload.
    fn new(chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>) -> Self {
        let chunks = chunks.map(|item| item.map_err(io::Error::other));
        Self {
            chunks: Box::pin(chunks),
            pending: None,
            eof: false,
        }
    }
}

impl AsyncRead for ChunkReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        loop {
            // Drain the current chunk first; the stream is only polled
            // once it is exhausted.
            if self.pending.as_ref().is_none_or(Bytes::is_empty) {
                if self.eof {
                    return Poll::Ready(Ok(()));
                }
                match self.chunks.as_mut().poll_next(cx) {
                    Poll::Ready(Some(Ok(chunk))) => {
                        self.pending = Some(chunk);
                        continue;
                    }
                    Poll::Ready(Some(Err(e))) => return Poll::Ready(Err(e)),
                    Poll::Ready(None) => {
                        self.eof = true;
                        return Poll::Ready(Ok(()));
                    }
                    Poll::Pending => return Poll::Pending,
                }
            }
            let Some(pending) = self.pending.as_mut() else {
                // Unreachable: the branch above only leaves the loop with
                // a non-empty `pending` or an early return.
                return Poll::Ready(Ok(()));
            };
            let to_copy = std::cmp::min(pending.len(), buf.remaining());
            buf.put_slice(&pending[..to_copy]);
            pending.advance(to_copy);
            if !pending.is_empty() {
                // The caller's buffer is full; report the copied bytes
                // and let the next poll drain the rest.
                return Poll::Ready(Ok(()));
            }
            self.pending = None;
        }
    }
}

// ---------------------------------------------------------------------------
// FtpFs — main provider
// ---------------------------------------------------------------------------

/// FTP filesystem provider.
///
/// # Node cache
///
/// Every resolved remote path is cached as a [`Node`] keyed by a
/// monotonically increasing [`u64`] identifier. A reverse lookup map
/// maintains path \u{2192} ID mappings. Deleted nodes are tombstoned rather
/// than removed from the cache.
///
/// # Connection
///
/// The [`suppaftp::tokio::AsyncRustlsFtpStream`] is wrapped in a
/// [`tokio::sync::Mutex`] because it requires `&mut self` for all
/// operations. The connection is established lazily on first use.
pub struct FtpFs {
    /// Human-readable label for this provider instance.
    label: String,
    /// Structured identity of the source this instance was built from.
    key: ProviderKey,
    /// Filesystem instance identifier (host hash).
    fs_id: FileSystemId<u64>,
    /// FTP configuration.
    config: FtpConfig,
    /// FTP connection, protected by a mutex. `None` means not connected.
    /// The stream is boxed because the rustls session inflates it, and an
    /// unboxed stream would bloat every `Provider` enum instance.
    pub(crate) connection:
        tokio::sync::Mutex<Option<Box<AsyncRustlsFtpStream>>>,
    /// Node ID cache keyed by path and ID.
    cache: NodeCache,
    /// DER-encoded root certificate trusted instead of the bundled webpki
    /// roots when set by tests.
    #[cfg(test)]
    test_root_cert: Option<Vec<u8>>,
}

impl FtpFs {
    /// Create a new default-provider FTP provider instance.
    pub fn new(label: impl Into<String>, config: FtpConfig) -> Self {
        Self::with_key(
            label,
            ProviderKey::default_provider(ProviderType::Ftp),
            config,
        )
    }

    /// Create a new FTP provider instance with an explicit display
    /// `label` and structural [`key`][ProviderKey].
    pub fn with_key(
        label: impl Into<String>,
        key: ProviderKey,
        config: FtpConfig,
    ) -> Self {
        let mut hasher = DefaultHasher::new();
        format!("{}:{}", config.host, config.port).hash(&mut hasher);
        let fs_id_val = hasher.finish();
        Self {
            label: label.into(),
            key,
            fs_id: FileSystemId::new(fs_id_val),
            config,
            connection: tokio::sync::Mutex::new(None),
            cache: NodeCache::new(),
            #[cfg(test)]
            test_root_cert: None,
        }
    }

    /// Trust a single custom root certificate for FTPS connections.
    ///
    /// Test-only hook so tests can trust the locally generated CA instead
    /// of the bundled webpki roots.
    #[cfg(test)]
    pub(crate) fn with_test_root_certificate(
        mut self,
        cert_der: Vec<u8>,
    ) -> Self {
        self.test_root_cert = Some(cert_der);
        self
    }

    /// Build the client TLS configuration for this instance.
    fn client_config(&self) -> ClientConfig {
        #[cfg(test)]
        if let Some(der) = &self.test_root_cert {
            let mut root_store = RootCertStore::empty();
            root_store
                .add(CertificateDer::from(der.clone()))
                .expect("invalid test root certificate");
            return ftps_client_config_with_roots(root_store);
        }
        ftps_client_config()
    }

    /// Return the FTP configuration.
    pub fn config(&self) -> &FtpConfig {
        &self.config
    }

    /// Return the structured key naming the source of this instance.
    pub fn provider_key(&self) -> &ProviderKey {
        &self.key
    }

    // ── Connection management ──

    /// Establish or return the existing FTP connection.
    ///
    /// Returns a locked guard over the pooled connection, connecting on
    /// first use via [`Self::establish_connection`].
    async fn connect(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<Box<AsyncRustlsFtpStream>>>>
    {
        let mut conn = self.connection.lock().await;
        if conn.is_none() {
            let stream = self.establish_connection().await?;
            *conn = Some(Box::new(stream));
        }
        Ok(conn)
    }

    /// Open a fresh FTP connection to the server.
    ///
    /// Connects to the server, upgrades to FTPS when configured, logs in,
    /// and changes to the root directory if configured. Callers that must
    /// keep a connection past the current borrow (e.g. streaming reads,
    /// which own the transfer for the lifetime of the returned stream)
    /// use this directly; pooled operations go through [`Self::connect`].
    async fn establish_connection(&self) -> Result<AsyncRustlsFtpStream> {
        let host_path = PathBuf::from(&*self.config.host);
        let addr = format!("{}:{}", self.config.host, self.config.port);
        let stream =
            AsyncRustlsFtpStream::connect(&addr).await.map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Open, host_path.clone())
            })?;

        // Upgrade to FTPS (explicit `AUTH TLS`) when configured. The
        // command channel is secured before any credential crosses it, and
        // `into_secure` also sends `PBSZ 0` and `PROT P`, so the data
        // channel is encrypted too. The server certificate is validated
        // against the bundled root store for the configured host.
        let mut stream = if self.config.tls {
            ServerName::try_from(self.config.host.as_str()).map_err(|e| {
                FsError::Io {
                    operation: FsOperation::Open,
                    path: host_path.clone(),
                    message: format!(
                        "invalid FTPS host `{}`: {e}",
                        self.config.host
                    ),
                }
            })?;
            let connector = AsyncRustlsConnector::from(TlsConnector::from(
                Arc::new(self.client_config()),
            ));
            stream
                .into_secure(connector, &self.config.host)
                .await
                .map_err(|e| {
                    ftp_error_to_fs(e, FsOperation::Open, host_path.clone())
                })?
        } else {
            stream
        };

        // Login.
        stream
            .login(&self.config.username, &self.config.password)
            .await
            .map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Open, host_path.clone())
            })?;

        // Change to root directory if configured. The root is a path on
        // the server, so it is used verbatim rather than translated
        // through `to_ftp_path` (which would strip it to nothing).
        if let Some(ref root) = self.config.root_path {
            let ftp_root = root.to_string_lossy().into_owned();
            if !ftp_root.is_empty() {
                stream.cwd(&ftp_root).await.map_err(|e| {
                    ftp_error_to_fs(e, FsOperation::Open, root.clone())
                })?;
            }
        }

        Ok(stream)
    }

    // ── Path translation ──

    /// Convert our internal absolute path to an FTP relative path.
    ///
    /// The connection changes into `root_path` at connect time, so remote
    /// paths are relative to it: with `root_path` `Some("/data")`, logical
    /// `/sub` and already-prefixed `/data/sub` both become `"sub"` and the
    /// root itself becomes `""`. Stripping happens on component boundaries
    /// only (so `/database` is not a child of `/data`), and paths that
    /// would escape the root are rejected instead of being sent to the
    /// server.
    fn to_ftp_path(&self, path: &Path) -> Result<String> {
        let rel = crate::remote_path::confine_to_root(
            path,
            self.config.root_path.as_deref(),
        )?;
        Ok(rel.to_string_lossy().into_owned())
    }

    /// Convert an FTP relative path (or name) into our internal absolute path.
    fn to_absolute_path(&self, relative: &str) -> PathBuf {
        let cleaned = relative.trim_start_matches('/');
        if let Some(ref root) = self.config.root_path {
            root.join(cleaned)
        } else {
            PathBuf::from(format!("/{cleaned}"))
        }
    }

    // ── Node helpers ──

    /// Build a [`Node`] from FTP metadata.
    ///
    /// FTP does not expose inodes or device IDs, so those are set to `None`.
    /// Permissions default to read + write (or + exec for directories).
    fn build_node(
        &self,
        path: &Path,
        size: u64,
        modified: DateTime<Utc>,
        is_dir: bool,
        parent_id: Option<u64>,
    ) -> Node {
        let name = path
            .file_name()
            .map(|s| s.to_os_string())
            .unwrap_or_default();
        let metadata = if is_dir {
            Metadata::dir(modified)
        } else {
            Metadata::file(size, modified)
        };

        if is_dir {
            Node::directory(name, path.to_path_buf(), metadata)
                .with_parent(parent_id)
        } else {
            Node::file(name, path.to_path_buf(), metadata)
                .with_parent(parent_id)
        }
    }

    /// Helper to get a mutable reference to the FTP stream from a guard.
    fn stream<'a>(
        guard: &'a mut tokio::sync::MutexGuard<
            '_,
            Option<Box<AsyncRustlsFtpStream>>,
        >,
    ) -> Result<&'a mut AsyncRustlsFtpStream> {
        guard.as_deref_mut().ok_or(FsError::Io {
            operation: FsOperation::Open,
            path: PathBuf::from("(ftp stream)"),
            message: "FTP connection not established".into(),
        })
    }

    /// Stat a path on the FTP server and return metadata.
    ///
    /// Uses `cwd` to detect directories (if `cwd` succeeds, it is a
    /// directory). Uses `size` and `mdtm` for file metadata.
    async fn stat_path(&self, path: &Path) -> Result<Metadata> {
        let ftp_path = self.to_ftp_path(path)?;
        let mut conn = self.connect().await?;
        let stream = Self::stream(&mut conn)?;

        // Ensure binary mode is set.
        let _ = stream.transfer_type(FileType::Binary).await;

        // Some servers reject an empty argument, so stat the current
        // directory explicitly when the path *is* the root.
        let arg = if ftp_path.is_empty() {
            "."
        } else {
            ftp_path.as_str()
        };

        // Remember the working directory before cd-ing so it can be
        // restored afterwards by name.
        let saved_cwd = stream.pwd().await.ok();

        // Detect if it is a directory by attempting to cd into it.
        let is_dir = match stream.cwd(arg).await {
            Ok(()) => {
                // It is a directory; navigate back to the saved working
                // directory. `..` cannot be trusted here: symlinks or
                // server-side normalization can leave the shared connection
                // in the wrong directory, corrupting later relative
                // operations.
                if let Some(ref dir) = saved_cwd {
                    let _ = stream.cwd(dir).await;
                }
                true
            }
            Err(_) => false,
        };

        // Get modification time.
        let modified = stream
            .mdtm(arg)
            .await
            .ok()
            .and_then(mdtm_to_utc)
            .unwrap_or_else(Utc::now);

        if is_dir {
            Ok(Metadata::dir(modified))
        } else {
            let size = stream.size(arg).await.map_or(0, |s| s as u64);
            Ok(Metadata::file(size, modified))
        }
    }

    /// List entries in a directory. Returns `(name, size, modified, is_dir)`
    /// for each entry.
    async fn list_entries(
        &self,
        dir_path: &Path,
    ) -> Result<Vec<(String, u64, DateTime<Utc>, bool)>> {
        let ftp_dir = self.to_ftp_path(dir_path)?;
        let mut conn = self.connect().await?;
        let stream = Self::stream(&mut conn)?;

        // Get the current directory so we can restore it.
        let cwd = stream.pwd().await.map_err(|e| {
            ftp_error_to_fs(e, FsOperation::ReadDir, dir_path.to_path_buf())
        })?;

        // Get names using NLST.
        let names = stream.nlst(Some(&ftp_dir)).await.map_err(|e| {
            ftp_error_to_fs(e, FsOperation::ReadDir, dir_path.to_path_buf())
        })?;

        let mut entries = Vec::new();
        for name in names {
            if name == "." || name == ".." {
                continue;
            }

            let entry_ftp_path = if ftp_dir.is_empty() {
                name.clone()
            } else {
                format!("{ftp_dir}/{name}")
            };

            // Determine if directory by trying to cd into it.
            let is_dir = stream.cwd(&entry_ftp_path).await.is_ok();
            // Navigate back to previous directory.
            if is_dir {
                let _ = stream.cwd(&cwd).await;
            }

            // Get size and modification time.
            let size = stream.size(&entry_ftp_path).await.unwrap_or(0) as u64;
            let modified = stream
                .mdtm(&entry_ftp_path)
                .await
                .ok()
                .and_then(mdtm_to_utc)
                .unwrap_or_else(Utc::now);

            entries.push((name, size, modified, is_dir));
        }

        Ok(entries)
    }

    /// Load file content from FTP into memory.
    async fn load_file_data(&self, path: &Path) -> Result<Vec<u8>> {
        let ftp_path = self.to_ftp_path(path)?;
        let mut conn = self.connect().await?;
        let stream = Self::stream(&mut conn)?;
        let _ = stream.transfer_type(FileType::Binary).await;
        let mut data =
            stream.retr_as_stream(&ftp_path).await.map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
            })?;
        let mut buf = Vec::new();
        let read_res = data.read_to_end(&mut buf).await;
        // Always finish the transfer so the pooled connection reads the
        // completion reply, even when the read failed.
        let finish_res = data.finish().await;
        read_res.map_err(|e| {
            io_error_to_fs(e, FsOperation::Read, path.to_path_buf())
        })?;
        finish_res.map_err(|e| {
            ftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
        })?;
        Ok(buf)
    }
}

// ---------------------------------------------------------------------------
// Streaming read helpers
// ---------------------------------------------------------------------------

/// State of a streaming FTP download that also completes the transfer.
struct FtpReadState<T>
where
    T: TokioTlsStream + Send,
{
    /// The open transfer; `None` once it was finished or abandoned.
    transfer: Option<TransferStream<T>>,
    /// Bytes that may still be delivered before stopping at the range bound.
    remaining: u64,
    /// Error from a read that failed after some bytes were buffered; emitted
    /// after those bytes.
    pending_error: Option<FsError>,
    /// `true` once the stream has ended.
    finished: bool,
}

/// Wrap an FTP transfer stream so that a download that ends at data EOF also
/// finishes the transfer and reads the completion reply, reporting an aborted
/// transfer as a stream error.
///
/// If the data instead stops at the range bound (or the consumer drops the
/// stream early), no completion reply is awaited: dropping the transfer (and
/// with it the dedicated control connection) closes the data connection and
/// unblocks a server that is still sending the rest of the file.
fn finish_ftp_read<T>(
    data: TransferStream<T>,
    limit: u64,
    path: PathBuf,
) -> impl Stream<Item = Result<Bytes>> + Send
where
    T: TokioTlsStream + Send + 'static,
{
    let state = FtpReadState {
        transfer: Some(data),
        remaining: limit,
        pending_error: None,
        finished: false,
    };
    stream::unfold(state, move |mut state| {
        let path = path.clone();
        async move {
            if state.finished {
                return None;
            }
            if let Some(err) = state.pending_error.take() {
                state.finished = true;
                return Some((Err(err), state));
            }
            if state.remaining == 0 {
                // Stop at the range bound without finishing: dropping the
                // state closes the data connection and unblocks a server
                // still streaming the rest of the file.
                return None;
            }
            let Some(mut transfer) = state.transfer.take() else {
                return None;
            };
            let want = usize::try_from(state.remaining)
                .unwrap_or(usize::MAX)
                .min(STREAM_CHUNK_SIZE);
            let mut buf = vec![0u8; want];
            let mut filled = 0usize;
            let mut read_error = None;
            loop {
                match transfer.read(&mut buf[filled..]).await {
                    Ok(0) => break,
                    Ok(n) => {
                        filled += n;
                        if filled == want {
                            break;
                        }
                    }
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
                    Err(e) => {
                        read_error = Some(e);
                        break;
                    }
                }
            }
            if let Some(e) = read_error {
                // Finish the transfer to keep the control connection in
                // sync; the read error takes precedence over a finish error.
                let _ = transfer.finish().await;
                let err = io_error_to_fs(e, FsOperation::Read, path);
                if filled > 0 {
                    buf.truncate(filled);
                    state.remaining -= filled as u64;
                    state.pending_error = Some(err);
                    return Some((Ok(Bytes::from(buf)), state));
                }
                state.finished = true;
                return Some((Err(err), state));
            }
            if filled == 0 {
                // EOF: confirm the transfer with the server.
                state.finished = true;
                return match transfer.finish().await {
                    Ok(()) => None,
                    Err(e) => Some((
                        Err(ftp_error_to_fs(e, FsOperation::Read, path)),
                        state,
                    )),
                };
            }
            buf.truncate(filled);
            state.remaining -= filled as u64;
            state.transfer = Some(transfer);
            Some((Ok(Bytes::from(buf)), state))
        }
    })
}

// ---------------------------------------------------------------------------
// Path-based operation helpers
// ---------------------------------------------------------------------------

impl FtpFs {
    pub(crate) async fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.stat_path(path).await
    }

    pub(crate) async fn open(
        &self,
        path: &Path,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>> {
        let meta = self.metadata(path).await?;

        let ftp_file = match mode {
            OpenMode::Read => {
                // Fetch eagerly so fetch errors surface here and the handle
                // can serve reads without needing a waker.
                let data = self.load_file_data(path).await?;
                FtpFile {
                    fs: Arc::new(self.clone()),
                    path: path.to_path_buf(),
                    meta,
                    mode: FtpFileMode::Read { data, pos: 0 },
                }
            }
            OpenMode::Write | OpenMode::Append => {
                let write_meta = Metadata::file(0, Utc::now());
                FtpFile {
                    fs: Arc::new(self.clone()),
                    path: path.to_path_buf(),
                    meta: write_meta,
                    mode: FtpFileMode::Write(Vec::new()),
                }
            }
        };

        Ok(Box::new(ftp_file))
    }

    pub(crate) async fn read(
        &self,
        path: &Path,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        let data = if let Some(r) = range {
            // Validate the range before allocating or reading.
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
            let ftp_path = self.to_ftp_path(path)?;
            let mut conn = self.connect().await?;
            let stream = Self::stream(&mut conn)?;
            let _ = stream.transfer_type(FileType::Binary).await;

            // Clamp the range to the actual file size before allocating, so
            // a huge or half-open end (e.g. `0..u64::MAX`) cannot force an
            // out-of-bounds allocation and a start past EOF transfers no
            // data at all (mirrors `LocalFs::read`).
            let size = stream.size(&ftp_path).await.map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
            })? as u64;
            let len = if r.start >= size {
                0
            } else {
                std::cmp::min(r.end, size) - r.start
            };
            if len == 0 {
                return Ok(Bytes::new());
            }

            // A non-zero range start is sent as `REST` before the next
            // transfer command.
            let start = usize::try_from(r.start).map_err(|_| {
                FsError::InvalidArgument {
                    operation: FsOperation::Read,
                    path: path.to_path_buf(),
                    message: format!(
                        "range start ({}) exceeds the supported offset range",
                        r.start
                    ),
                }
            })?;
            stream.resume_transfer(start).await.map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
            })?;
            let mut data =
                stream.retr_as_stream(&ftp_path).await.map_err(|e| {
                    ftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
                })?;

            // `take` stops at the clamped length or EOF, so a file that
            // shrank since the size probe yields the available bytes
            // instead of failing, and nothing is allocated for bytes past
            // the end of file.
            let mut buf = Vec::new();
            let mut limited = (&mut data).take(len);
            let read_res = limited.read_to_end(&mut buf).await;
            drop(limited);
            let got = match read_res {
                Ok(got) => got,
                Err(e) => {
                    // Finish the transfer so the pooled connection reads
                    // the completion reply before surfacing the error.
                    let _ = data.finish().await;
                    return Err(io_error_to_fs(
                        e,
                        FsOperation::Read,
                        path.to_path_buf(),
                    ));
                }
            };
            // The transfer length is bounded by the file size on
            // 64-bit targets; only a huge range end can exceed `usize`.
            let wanted = usize::try_from(len).unwrap_or(usize::MAX);
            if got < wanted {
                // The data ended at EOF before the range was exhausted:
                // finish the transfer so the pooled connection stays in
                // sync for the next command.
                data.finish().await.map_err(|e| {
                    ftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
                })?;
            } else {
                // The transfer stopped at the range bound while the
                // server may still be sending the rest of the file:
                // in-flight data and its late reply would desync the
                // pooled connection, so discard it and let the next
                // operation reconnect.
                drop(data);
                *conn = None;
            }
            Bytes::from(buf)
        } else {
            // Full read: load entire file.
            let data = self.load_file_data(path).await?;
            Bytes::from(data)
        };
        Ok(data)
    }

    pub(crate) async fn read_stream(
        &self,
        path: &Path,
        range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
        // Validate the range with the same message as `read` before
        // touching the network.
        let (start, limit) = match range {
            Some(r) => {
                if r.start >= r.end {
                    return Err(FsError::InvalidArgument {
                        operation: FsOperation::Read,
                        path: path.to_path_buf(),
                        message: format!(
                            "invalid range: start ({}) must be less than end \
                             ({})",
                            r.start, r.end
                        ),
                    });
                }
                (r.start, r.end - r.start)
            }
            None => (0, u64::MAX),
        };
        let ftp_path = self.to_ftp_path(path)?;
        let path_buf = path.to_path_buf();

        // A dedicated connection: the returned stream is `'static` and owns
        // the transfer for its whole lifetime, so it cannot hold a borrow
        // of the pooled connection guard.
        let mut ftp = self.establish_connection().await?;
        let _ = ftp.transfer_type(FileType::Binary).await;
        if start > 0 {
            let offset = usize::try_from(start).map_err(|_| {
                FsError::InvalidArgument {
                    operation: FsOperation::Read,
                    path: path_buf.clone(),
                    message: format!(
                        "range start ({start}) exceeds the supported offset \
                         range"
                    ),
                }
            })?;
            ftp.resume_transfer(offset).await.map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Read, path_buf.clone())
            })?;
        }
        // `retr_as_stream` returns the data stream after the `1xx` reply;
        // the completion reply on the control connection is consumed when
        // the data reaches EOF (see `finish_ftp_read`).
        let data = ftp.retr_as_stream(&ftp_path).await.map_err(|e| {
            ftp_error_to_fs(e, FsOperation::Read, path_buf.clone())
        })?;

        Ok(Box::pin(finish_ftp_read(data, limit, path_buf)))
    }

    pub(crate) async fn write(&self, path: &Path, data: Bytes) -> Result<()> {
        let ftp_path = self.to_ftp_path(path)?;
        let mut conn = self.connect().await?;
        let stream = Self::stream(&mut conn)?;
        let _ = stream.transfer_type(FileType::Binary).await;
        let mut cursor = std::io::Cursor::new(data.as_ref());
        stream.put_file(&ftp_path, &mut cursor).await.map_err(|e| {
            ftp_error_to_fs(e, FsOperation::Write, path.to_path_buf())
        })?;
        Ok(())
    }

    pub(crate) async fn create_dir(&self, path: &Path) -> Result<()> {
        let ftp_path = self.to_ftp_path(path)?;
        let mut conn = self.connect().await?;
        let stream = Self::stream(&mut conn)?;
        stream.mkdir(&ftp_path).await.map_err(|e| {
            ftp_error_to_fs(e, FsOperation::CreateDir, path.to_path_buf())
        })?;
        Ok(())
    }

    pub(crate) async fn remove(&self, path: &Path) -> Result<()> {
        let ftp_path = self.to_ftp_path(path)?;
        let mut conn = self.connect().await?;
        let stream = Self::stream(&mut conn)?;

        // Try removing as a file first, then as a directory.
        match stream.rm(&ftp_path).await {
            Ok(()) => Ok(()),
            Err(_) => stream.rmdir(&ftp_path).await.map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Remove, path.to_path_buf())
            }),
        }
    }

    pub(crate) async fn rename(&self, src: &Path, dst: &Path) -> Result<()> {
        let src_ftp = self.to_ftp_path(src)?;
        let dst_ftp = self.to_ftp_path(dst)?;
        let mut conn = self.connect().await?;
        let stream = Self::stream(&mut conn)?;
        stream.rename(&src_ftp, &dst_ftp).await.map_err(|e| {
            ftp_error_to_fs(e, FsOperation::Rename, src.to_path_buf())
        })?;
        Ok(())
    }

    pub(crate) async fn copy(&self, src: &Path, dst: &Path) -> Result<()> {
        // FTP has no native copy; read source then write to destination.
        let data = self.read(src, None).await?;
        self.write(dst, data).await
    }
}

impl FtpFs {
    /// Recursively remove a path from the FTP server.
    async fn remove_all_impl(&self, path: &Path) -> Result<()> {
        // Use boxed future to handle recursive async call.
        Box::pin(async {
            let ftp_path = self.to_ftp_path(path)?;
            let mut conn = self.connect().await?;
            let stream = Self::stream(&mut conn)?;

            // Try to determine if it is a directory.
            let is_dir = stream.cwd(&ftp_path).await.is_ok();
            // Navigate back if we cd'd in.
            if is_dir {
                let _ = stream.cwd("..").await;
            }

            if is_dir {
                // List directory contents and recurse.
                let names =
                    stream.nlst(Some(&ftp_path)).await.unwrap_or_default();

                for name in names {
                    if name == "." || name == ".." {
                        continue;
                    }
                    let child_ftp = format!("{ftp_path}/{name}");
                    let child_abs = self.to_absolute_path(&child_ftp);
                    self.remove_all_impl(&child_abs).await?;
                }

                // Remove the now-empty directory.
                stream.rmdir(&ftp_path).await.map_err(|e| {
                    ftp_error_to_fs(e, FsOperation::Remove, path.to_path_buf())
                })?;
            } else {
                // Remove as a file.
                stream.rm(&ftp_path).await.map_err(|e| {
                    ftp_error_to_fs(e, FsOperation::Remove, path.to_path_buf())
                })?;
            }

            Ok::<_, FsError>(())
        })
        .await
    }

    /// Recursively copy a directory on the FTP server.
    async fn copy_dir_all(&self, src: &Path, dst: &Path) -> Result<()> {
        // Use boxed future to handle recursive async call.
        Box::pin(async {
            self.create_dir(dst).await?;

            let entries = self.list_entries(src).await?;

            for (name, _size, _modified, is_dir) in &entries {
                let src_entry = src.join(name);
                let dst_entry = dst.join(name);

                if *is_dir {
                    self.copy_dir_all(&src_entry, &dst_entry).await?;
                } else {
                    self.copy(&src_entry, &dst_entry).await?;
                }
            }

            Ok::<_, FsError>(())
        })
        .await
    }
}

// ---------------------------------------------------------------------------
// NodeFileSystem trait
// ---------------------------------------------------------------------------

#[async_trait]
impl NodeFileSystem for FtpFs {
    type FsId = u64;
    type Nid = u64;

    fn id(&self) -> FileSystemId<Self::FsId> {
        self.fs_id
    }

    fn label(&self) -> &str {
        &self.label
    }

    async fn resolve_path(&self, path: &Path) -> Result<NodeId<Self::Nid>> {
        // Check cache first.
        if let Some(id) = self.cache.lookup_path(path) {
            let node = self.cache.get(id);
            return match node {
                Some(n) if n.is_deleted() => Err(FsError::StaleNode),
                Some(_) => Ok(NodeId::new(id)),
                None => Err(FsError::not_found(path)),
            };
        }

        // Stat the path to determine node kind.
        let meta = self.stat_path(path).await?;
        let parent_id = self.cache.resolve_parent_id(path);

        let node = self.build_node(
            path,
            meta.size,
            meta.modified,
            meta.is_dir,
            parent_id,
        );
        let id = self.cache.cache_node(node);

        Ok(NodeId::new(id))
    }

    async fn resolve_symlink(
        &self,
        _id: NodeId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>> {
        Err(FsError::Io {
            operation: FsOperation::ReadLink,
            path: PathBuf::new(),
            message: "FTP does not support symbolic links".into(),
        })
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
        let dir_node = self.get_node(dir_id.as_node_id())?;
        let dir_path = dir_node.path();

        // Verify it is actually a directory. The node kind comes from remote
        // metadata; checking the local path would inspect the wrong
        // filesystem.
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

        let entries = self.list_entries(dir_path).await?;

        let mut child_names = Vec::new();
        for (name, size, modified, is_dir) in entries {
            child_names.push(name.clone().into());

            let entry_path = dir_path.join(&name);
            let node = self.build_node(
                &entry_path,
                size,
                modified,
                is_dir,
                Some(*dir_id.get()),
            );
            self.cache.cache_node(node);
        }

        // Update the directory node's children.
        self.cache
            .modify(*dir_id.get(), |node| node.set_children(child_names));

        Ok(())
    }

    async fn open_node(
        &self,
        id: FileId<Self::Nid>,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>> {
        let node = self.get_node(id.as_node_id())?;
        let path = node.path();

        // Delegate to path-based open.
        self.open(path, mode).await
    }

    async fn read_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        let node = self.get_node(id.as_node_id())?;
        // Delegate to path-based read.
        self.read(node.path(), range).await
    }

    async fn read_stream_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
        let node = self.get_node(id.as_node_id())?;
        // Delegate to path-based read_stream.
        self.read_stream(node.path(), range).await
    }
}

// ---------------------------------------------------------------------------
// WritableFileSystem trait
// ---------------------------------------------------------------------------

#[async_trait]
impl WritableFileSystem for FtpFs {
    async fn create_file(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<FileId<Self::Nid>> {
        let parent_node = self.get_node(parent.as_node_id())?;
        let file_path = parent_node.path().join(name);

        // Create the file by uploading empty data.
        self.write(&file_path, Bytes::new()).await?;

        // Stat and cache the new file.
        let meta = self.stat_path(&file_path).await?;
        let node = self.build_node(
            &file_path,
            meta.size,
            meta.modified,
            false,
            Some(*parent.get()),
        );
        let id = self.cache.cache_node(node);

        Ok(FileId::new(id))
    }

    async fn create_dir_node(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<DirId<Self::Nid>> {
        let parent_node = self.get_node(parent.as_node_id())?;
        let dir_path = parent_node.path().join(name);

        // Create the directory on the FTP server.
        self.create_dir(&dir_path).await?;

        // Stat and cache.
        let meta = self.stat_path(&dir_path).await?;
        let node = self.build_node(
            &dir_path,
            meta.size,
            meta.modified,
            true,
            Some(*parent.get()),
        );
        let id = self.cache.cache_node(node);

        Ok(DirId::new(id))
    }

    async fn create_symlink(
        &self,
        _parent: DirId<Self::Nid>,
        _name: &OsStr,
        _target: &Path,
    ) -> Result<NodeId<Self::Nid>> {
        Err(FsError::Io {
            operation: FsOperation::CreateSymlink,
            path: PathBuf::new(),
            message: "FTP does not support symbolic links".into(),
        })
    }

    async fn write_node(
        &self,
        id: FileId<Self::Nid>,
        data: Bytes,
    ) -> Result<()> {
        let node = self.get_node(id.as_node_id())?;
        // Delegate to path-based write.
        self.write(node.path(), data).await?;
        // Re-stat and refresh the cached node so subsequent scans observe
        // the written size and modification time.
        let meta = self.stat_path(node.path()).await?;
        self.cache.modify(*id.get(), |node| node.set_metadata(meta));
        Ok(())
    }

    async fn write_stream_node(
        &self,
        id: FileId<Self::Nid>,
        chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
    ) -> Result<()> {
        let node = self.get_node(id.as_node_id())?;
        let path = node.path();

        // The upload holds the single connection guard for its duration;
        // the block scopes it so the metadata refresh below can
        // re-acquire the connection.
        {
            let ftp_path = self.to_ftp_path(path)?;
            let mut conn = self.connect().await?;
            let stream = Self::stream(&mut conn)?;
            let _ = stream.transfer_type(FileType::Binary).await;
            // Pipe the chunks straight into the upload: the adapter pulls
            // one chunk at a time from the stream as `put_file` drains it,
            // so no whole-file buffer is built.
            let mut reader = ChunkReader::new(chunks);
            stream.put_file(&ftp_path, &mut reader).await.map_err(|e| {
                ftp_error_to_fs(e, FsOperation::Write, path.to_path_buf())
            })?;
        }

        // Re-stat and refresh the cached node so subsequent scans observe
        // the written size and modification time (mirrors `write_node`).
        let meta = self.stat_path(path).await?;
        self.cache.modify(*id.get(), |node| node.set_metadata(meta));
        Ok(())
    }

    async fn flush_node(&self, _id: FileId<Self::Nid>) -> Result<()> {
        // FTP writes are streamed; no flush needed.
        Ok(())
    }

    async fn remove_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        let node = self.get_node(id)?;
        let path = node.path().to_path_buf();

        // Tombstone the node.
        self.cache.tombstone(*id.get());

        // Remove from FTP server.
        self.remove(&path).await?;

        // Remove from cache.
        self.cache.remove_path(&path);

        Ok(())
    }

    async fn remove_all_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        let node = self.get_node(id)?;
        let path = node.path().to_path_buf();

        // Tombstone the node.
        self.cache.tombstone(*id.get());

        // Remove recursively from FTP server.
        self.remove_all_impl(&path).await?;

        // Clean up cache entries for this path and its children.
        self.cache.remove_subtree(&path);

        Ok(())
    }

    async fn rename_node(
        &self,
        id: NodeId<Self::Nid>,
        new_name: &OsStr,
    ) -> Result<()> {
        let node = self.get_node(id)?;
        let old_path = node.path().to_path_buf();
        let parent = old_path.parent().unwrap_or(Path::new("/"));
        let new_path = parent.join(new_name);

        // Rename on FTP server.
        self.rename(&old_path, &new_path).await?;

        // Update cache: remove old entries, insert new node.
        self.cache.rename_path(&old_path, &new_path, *id.get());

        Ok(())
    }

    async fn copy_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
        // The FTP protocol has no links, modes, or server-side timestamps
        // to preserve, so every option is a no-op here.
        _options: &CopyOptions,
    ) -> Result<NodeId<Self::Nid>> {
        let src_node = self.get_node(src)?;
        let dst_node = self.get_node(dst.as_node_id())?;
        let src_path = src_node.path();
        let dst_path = dst_node.path().join(src_node.name());

        // For directories, recurse. For files, read + write.
        if src_node.kind().is_directory() {
            self.copy_dir_all(src_path, &dst_path).await?;
        } else {
            self.copy(src_path, &dst_path).await?;
        }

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
        let dst_path = dst_node.path().join(src_node.name());

        // Rename on FTP server.
        self.rename(&src_path, &dst_path).await?;

        // Tombstone the source and update cache.
        self.cache.tombstone(*src.get());
        self.cache.remove_path(&src_path);

        // Resolve the destination into the cache.
        self.resolve_path(&dst_path).await
    }
}

impl Clone for FtpFs {
    fn clone(&self) -> Self {
        Self {
            label: self.label.clone(),
            key: self.key.clone(),
            fs_id: self.fs_id,
            config: self.config.clone(),
            connection: tokio::sync::Mutex::new(None),
            cache: self.cache.clone(),
            #[cfg(test)]
            test_root_cert: self.test_root_cert.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod test_server;

#[cfg(test)]
mod tests {
    use super::{
        test_server::{LocalFtpsServer, ServerMode},
        *,
    };

    fn make_config() -> FtpConfig {
        FtpConfig {
            host: "ftp.example.com".into(),
            port: 21,
            username: "user".into(),
            password: "pass".into(),
            tls: false,
            root_path: None,
        }
    }

    fn make_config_with_root(root: &str) -> FtpConfig {
        FtpConfig {
            host: "ftp.example.com".into(),
            port: 21,
            username: "user".into(),
            password: "pass".into(),
            tls: false,
            root_path: Some(PathBuf::from(root)),
        }
    }

    #[test]
    fn ftp_config_smoke() {
        let config = make_config();
        let fs = FtpFs::new("test-ftp", config);
        assert_eq!(fs.label(), "test-ftp");
    }

    #[test]
    fn ftpfs_id_is_deterministic() {
        let config = make_config();
        let fs1 = FtpFs::new("x", config.clone());
        let fs2 = FtpFs::new("y", config);
        assert_eq!(fs1.id(), fs2.id());
    }

    #[test]
    fn path_translation_no_root() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        // Absolute path without root: strip leading slash.
        assert_eq!(
            fs.to_ftp_path(Path::new("/sub/file.txt")).unwrap(),
            "sub/file.txt",
        );
        assert_eq!(
            fs.to_ftp_path(Path::new("/file.txt")).unwrap(),
            "file.txt"
        );
        assert_eq!(fs.to_ftp_path(Path::new("/")).unwrap(), "");
        assert_eq!(fs.to_ftp_path(Path::new("/a/../b")).unwrap(), "b");
        assert!(fs.to_ftp_path(Path::new("/a/../..")).is_err());
    }

    #[test]
    fn path_translation_with_root() {
        let config = make_config_with_root("/data");
        let fs = FtpFs::new("test", config);

        // Path under root: strip root prefix.
        assert_eq!(
            fs.to_ftp_path(Path::new("/data/sub/file.txt")).unwrap(),
            "sub/file.txt",
        );
        assert_eq!(
            fs.to_ftp_path(Path::new("/data/file.txt")).unwrap(),
            "file.txt",
        );
        assert_eq!(fs.to_ftp_path(Path::new("/data")).unwrap(), "");
        // Logical paths map under the root as well.
        assert_eq!(
            fs.to_ftp_path(Path::new("/sub/file.txt")).unwrap(),
            "sub/file.txt",
        );
    }

    #[test]
    fn path_translation_root_boundary() {
        // Regression test for issue #125: stripping the root must happen
        // on component boundaries only, and `..` must not escape the root.
        let fs = FtpFs::new("test", make_config_with_root("/data"));
        assert_eq!(
            fs.to_ftp_path(Path::new("/database/x")).unwrap(),
            "database/x",
        );
        assert_eq!(fs.to_ftp_path(Path::new("/a/../b")).unwrap(), "b");
        assert!(fs.to_ftp_path(Path::new("/a/../../b")).is_err());
        assert!(fs.to_ftp_path(Path::new("/data/../../b")).is_err());
    }

    #[test]
    fn to_absolute_path_no_root() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        assert_eq!(
            fs.to_absolute_path("sub/file.txt"),
            PathBuf::from("/sub/file.txt"),
        );
        assert_eq!(
            fs.to_absolute_path("file.txt"),
            PathBuf::from("/file.txt"),
        );
    }

    #[test]
    fn to_absolute_path_with_root() {
        let config = make_config_with_root("/data");
        let fs = FtpFs::new("test", config);

        assert_eq!(
            fs.to_absolute_path("sub/file.txt"),
            PathBuf::from("/data/sub/file.txt"),
        );
        assert_eq!(
            fs.to_absolute_path("file.txt"),
            PathBuf::from("/data/file.txt"),
        );
    }

    #[test]
    fn roundtrip_path_translation() {
        let config = make_config_with_root("/data");
        let fs = FtpFs::new("test", config);

        let original = PathBuf::from("/data/a/b/c.txt");
        let ftp_rel = fs.to_ftp_path(&original).unwrap();
        let restored = fs.to_absolute_path(&ftp_rel);
        assert_eq!(original, restored);
    }

    #[test]
    fn ftpfs_connection_error_returns_fs_error() {
        // Use a local address with an unlikely port to fail fast.
        let config = FtpConfig {
            host: "127.0.0.1".into(),
            port: 1, // Port 1 is typically refused immediately.
            username: "user".into(),
            password: "pass".into(),
            tls: false,
            root_path: None,
        };
        let fs = FtpFs::new("test", config);

        let rt = tokio::runtime::Runtime::new().unwrap();
        // Attempt to read a file, which triggers a connection.
        let result = rt.block_on(fs.read(Path::new("/test.txt"), None));
        assert!(result.is_err());
        match result {
            Err(FsError::Io { ref message, .. }) => {
                assert!(!message.is_empty());
            }
            Err(_) => {}
            Ok(_) => panic!("expected connection error"),
        }
    }

    #[test]
    fn ftpfs_metadata_returns_error_when_no_server() {
        let config = FtpConfig {
            host: "127.0.0.1".into(),
            port: 1,
            username: "user".into(),
            password: "pass".into(),
            tls: false,
            root_path: None,
        };
        let fs = FtpFs::new("test", config);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.metadata(Path::new("/some/path")));
        assert!(result.is_err());
    }

    #[test]
    fn ftpfs_cache_node_allocates_increasing_ids() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        let id1 = fs
            .cache
            .cache_node(fs.build_node(Path::new("/a"), 1, Utc::now(), false, None));
        let id2 = fs
            .cache
            .cache_node(fs.build_node(Path::new("/b"), 1, Utc::now(), false, None));
        let id3 = fs
            .cache
            .cache_node(fs.build_node(Path::new("/c"), 1, Utc::now(), false, None));

        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(id3, 3);
    }

    #[test]
    fn ftpfs_cache_node_returns_existing_id() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        let path = PathBuf::from("/test/file.txt");
        let node1 = fs.build_node(&path, 100, Utc::now(), false, None);
        let id1 = fs.cache.cache_node(node1);

        // Caching the same path should return the same ID.
        let node2 = fs.build_node(&path, 200, Utc::now(), false, None);
        let id2 = fs.cache.cache_node(node2);

        assert_eq!(id1, id2);
        // The original node data should be preserved (size should be 100).
        let cached_size = fs.cache.get(id1).unwrap().metadata().size;
        assert_eq!(cached_size, 100);
    }

    #[test]
    fn ftpfs_lookup_path_returns_none_for_missing() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        assert!(fs.cache.lookup_path(Path::new("/nonexistent")).is_none());
    }

    #[test]
    fn ftpfs_build_node_directory() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        let path = PathBuf::from("/data/mydir");
        let node = fs.build_node(&path, 0, Utc::now(), true, None);

        assert!(node.kind().is_directory());
        assert!(!node.kind().is_file());
        assert!(node.metadata().is_dir);
        assert_eq!(node.metadata().inode, None);
        assert_eq!(node.metadata().device_id, None);
    }

    #[test]
    fn ftpfs_build_node_file() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        let path = PathBuf::from("/data/file.txt");
        let node = fs.build_node(&path, 42, Utc::now(), false, None);

        assert!(node.kind().is_file());
        assert!(!node.kind().is_directory());
        assert_eq!(node.metadata().size, 42);
        assert_eq!(node.metadata().inode, None);
    }

    #[test]
    fn ftpfs_get_node_returns_stale_for_deleted() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        let path = PathBuf::from("/test/file.txt");
        let node = fs.build_node(&path, 100, Utc::now(), false, None);
        let id = fs.cache.cache_node(node);

        // Tombstone the node.
        fs.cache.tombstone(id);

        let result = fs.get_node(NodeId::new(id));
        assert!(matches!(result, Err(FsError::StaleNode)));
    }

    #[test]
    fn ftpfs_set_node_hash_updates_cache() {
        let config = make_config();
        let fs = FtpFs::new("test", config);

        let path = PathBuf::from("/test/file.txt");
        let node = fs.build_node(&path, 100, Utc::now(), false, None);
        let id = fs.cache.cache_node(node);

        assert!(
            fs.get_node(NodeId::new(id))
                .unwrap()
                .cached_hash()
                .is_none()
        );

        fs.set_node_hash(NodeId::new(id), "abc123".into()).unwrap();

        assert_eq!(
            fs.get_node(NodeId::new(id)).unwrap().cached_hash(),
            Some("abc123"),
        );
    }

    #[test]
    fn ftpfs_resolve_symlink_returns_error() {
        let config = make_config();
        let fs = FtpFs::new("test-ftp", config);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.resolve_symlink(NodeId::new(1)));
        assert!(result.is_err());
    }

    #[test]
    fn ftpfs_create_symlink_returns_error() {
        let config = make_config();
        let fs = FtpFs::new("test-ftp", config);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.create_symlink(
            DirId::new(1),
            OsStr::new("link"),
            Path::new("/target"),
        ));
        assert!(result.is_err());
    }

    #[test]
    fn ftpfs_tls_is_not_rejected_at_connect() {
        // `tls = true` must reach the network instead of being rejected
        // upfront with a "secure feature" error. The port is closed, so the
        // failure is the plain connection error, not a capability refusal.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        let config = FtpConfig {
            host: "127.0.0.1".into(),
            port,
            username: "user".into(),
            password: "pass".into(),
            tls: true,
            root_path: None,
        };
        let fs = FtpFs::new("test-ftp", config);
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.metadata(Path::new("/test")));
        assert!(result.is_err());
        let msg = format!("{}", result.unwrap_err());
        assert!(
            !msg.contains("secure feature"),
            "FTPS must be supported, got: {msg}"
        );
    }

    #[test]
    fn ftp_config_debug_redacts_password() {
        let config = FtpConfig {
            host: "ftp.example.com".into(),
            port: 21,
            username: "user".into(),
            password: "xS3cR3tX".into(),
            tls: false,
            root_path: None,
        };
        let debug = format!("{config:?}");
        assert!(debug.contains("ftp.example.com"));
        assert!(debug.contains("user"));
        assert!(debug.contains("REDACTED"));
        assert!(
            !debug.contains("xS3cR3tX"),
            "password should not appear in debug output"
        );
    }

    // -- Streaming against a scripted in-process FTP server -----------------

    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    use tokio::{
        io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt},
        net::tcp::OwnedWriteHalf,
        sync::Notify,
    };

    use crate::test_support::{FTP_TEST_TIMEOUT, TestFtpServer, data_file};

    /// Start a scripted server that serves `data` from offset 0 (or the
    /// `REST` offset) and reports its length to `SIZE`.
    async fn start_blob_server(data: Vec<u8>) -> TestFtpServer {
        let size = data.len();
        let body = {
            let full = data;
            move |offset: u64, mut stream: OwnedWriteHalf| {
                let full = full.clone();
                async move {
                    let from = usize::try_from(offset).unwrap_or(usize::MAX);
                    if from < full.len() {
                        let _ = stream.write_all(&full[from..]).await;
                    }
                }
            }
        };
        TestFtpServer::start_with_size(body, size).await
    }

    /// Serve FTP metadata commands for a 4-byte file, but refuse data
    /// connections with `425` so fetch-on-open fails.
    async fn start_pasv_failing_server() -> u16 {
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind test FTP server");
        let port = listener.local_addr().expect("local addr").port();
        tokio::spawn(async move {
            loop {
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let (read_half, mut writer) = stream.into_split();
                    let mut reader = tokio::io::BufReader::new(read_half);
                    if writer.write_all(b"220 test server\r\n").await.is_err()
                    {
                        return;
                    }
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).await.unwrap_or(0) == 0
                        {
                            return;
                        }
                        let cmd = line.trim_end_matches("\r\n");
                        let (name, _arg) =
                            cmd.split_once(' ').unwrap_or((cmd, ""));
                        let reply = match name.to_ascii_uppercase().as_str() {
                            "USER" | "PASS" => "230 logged in\r\n",
                            "TYPE" => "200 Type set\r\n",
                            "PWD" => "257 \"/\"\r\n",
                            "CWD" => "550 Not a directory\r\n",
                            "SIZE" => "213 4\r\n",
                            "PASV" => "425 No data connection\r\n",
                            _ => "502 Command not implemented\r\n",
                        };
                        if writer.write_all(reply.as_bytes()).await.is_err() {
                            return;
                        }
                    }
                });
            }
        });
        port
    }

    async fn wait_for(flag: &AtomicBool) {
        tokio::time::timeout(FTP_TEST_TIMEOUT, async {
            while !flag.load(Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("timed out waiting for test FTP server flag");
    }

    #[tokio::test]
    async fn ftpfs_read_stream_yields_first_chunk_before_transfer_completes() {
        // Regression test for the buffered `read_stream`: the first chunk
        // must surface while the server still holds the rest of the file,
        // i.e. the stream must not download the whole file up front.
        let data = data_file(160 * 1024 + 7);
        // Pause after more than one stream chunk so the consumer can make
        // progress on the first chunk while the rest is still withheld.
        let first_half = 96 * 1024;
        let first_sent = Arc::new(AtomicBool::new(false));
        let proceed = Arc::new(Notify::new());
        let body = {
            let first_sent = Arc::clone(&first_sent);
            let proceed = Arc::clone(&proceed);
            let full = data.clone();
            move |offset: u64, mut stream: OwnedWriteHalf| {
                let full = full.clone();
                let first_sent = Arc::clone(&first_sent);
                let proceed = Arc::clone(&proceed);
                async move {
                    let from = offset as usize;
                    if stream.write_all(&full[from..first_half]).await.is_err()
                    {
                        return;
                    }
                    first_sent.store(true, Ordering::Relaxed);
                    proceed.notified().await;
                    let _ = stream.write_all(&full[first_half..]).await;
                }
            }
        };
        let server = TestFtpServer::start(body).await;
        let fs = FtpFs::new("test", server.config());
        let path = Path::new("/blob.bin");

        let mut stream =
            tokio::time::timeout(FTP_TEST_TIMEOUT, fs.read_stream(path, None))
                .await
                .expect("read_stream blocked")
                .expect("read_stream ok");
        // The first chunk must surface while the server still holds the
        // rest of the file.
        let first = tokio::time::timeout(FTP_TEST_TIMEOUT, stream.next())
            .await
            .expect(
                "read_stream blocked until the whole file had been \
                 transferred",
            )
            .expect("first chunk")
            .expect("chunk ok");
        assert!(first_sent.load(Ordering::Relaxed), "server sent no data");

        // Release the server and drain the rest: content must be complete.
        proceed.notify_one();
        let mut got = first.to_vec();
        tokio::time::timeout(FTP_TEST_TIMEOUT, async {
            while let Some(chunk) = stream.next().await {
                got.extend_from_slice(&chunk.expect("chunk ok"));
            }
        })
        .await
        .expect("stream stalled after the transfer resumed");
        assert_eq!(got, data);
    }

    #[tokio::test]
    async fn ftpfs_read_stream_range_stops_transfer_early() {
        // A bounded range must send `REST start`, yield exactly the range,
        // and hang up the data connection instead of downloading the rest.
        let data = data_file(256 * 1024);
        let client_stopped = Arc::new(AtomicBool::new(false));
        let body = {
            let client_stopped = Arc::clone(&client_stopped);
            let full = data.clone();
            move |offset: u64, mut stream: OwnedWriteHalf| {
                let full = full.clone();
                let client_stopped = Arc::clone(&client_stopped);
                async move {
                    let from = offset as usize;
                    // Write past any sane range bound until the client hangs
                    // up: a successful write means the client is still
                    // consuming data it does not want.
                    for _ in 0..4096 {
                        if stream.write_all(&full[from..]).await.is_err() {
                            client_stopped.store(true, Ordering::Relaxed);
                            return;
                        }
                    }
                }
            }
        };
        let server = TestFtpServer::start(body).await;
        let fs = FtpFs::new("test", server.config());
        let path = Path::new("/blob.bin");

        let range = 1000..1128u64;
        let mut stream = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.read_stream(path, Some(range.clone())),
        )
        .await
        .expect("read_stream blocked")
        .expect("read_stream ok");
        let mut got = Vec::new();
        tokio::time::timeout(FTP_TEST_TIMEOUT, async {
            while let Some(chunk) = stream.next().await {
                got.extend_from_slice(&chunk.expect("chunk ok"));
            }
        })
        .await
        .expect("ranged stream stalled");
        assert_eq!(got, data[1000..1128]);
        // The stream must end at the range end without waiting for the
        // server to finish the (much larger) file.
        drop(stream);
        wait_for(&client_stopped).await;
    }

    #[tokio::test]
    async fn ftpfs_read_stream_sends_rest_for_nonzero_range_start() {
        let data = data_file(8 * 1024);
        let rest_offset = Arc::new(AtomicU64::new(u64::MAX));
        let body = {
            let rest_offset = Arc::clone(&rest_offset);
            let full = data.clone();
            move |offset: u64, mut stream: OwnedWriteHalf| {
                let full = full.clone();
                let rest_offset = Arc::clone(&rest_offset);
                async move {
                    rest_offset.store(offset, Ordering::Relaxed);
                    let _ = stream.write_all(&full[offset as usize..]).await;
                }
            }
        };
        let server = TestFtpServer::start(body).await;
        let fs = FtpFs::new("test", server.config());
        let path = Path::new("/blob.bin");

        let mut stream = fs
            .read_stream(path, Some(4096..8192))
            .await
            .expect("read_stream ok");
        let mut got = Vec::new();
        while let Some(chunk) = stream.next().await {
            got.extend_from_slice(&chunk.expect("chunk ok"));
        }
        assert_eq!(rest_offset.load(Ordering::Relaxed), 4096);
        assert_eq!(got, data[4096..8192]);
    }

    #[tokio::test]
    async fn ftpfs_read_clamps_end_to_file_size() {
        // Regression test for issue #189: `read` must clamp the range end
        // to the file size (from `SIZE`) instead of allocating `end -
        // start` bytes up front, which aborted the process for a huge
        // range such as `0..u64::MAX`.
        let data = data_file(1024);
        let size = data.len();
        let body = {
            let full = data.clone();
            move |offset: u64, mut stream: OwnedWriteHalf| {
                let full = full.clone();
                async move {
                    // Send the whole file regardless of the requested
                    // range: the client must clamp on its own.
                    let _ = stream.write_all(&full[offset as usize..]).await;
                }
            }
        };
        let server = TestFtpServer::start_with_size(body, size).await;
        let fs = FtpFs::new("test", server.config());
        let path = Path::new("/blob.bin");

        let got = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.read(path, Some(100..u64::MAX)),
        )
        .await
        .expect("read blocked")
        .expect("read ok");
        assert_eq!(got.as_ref(), &data[100..]);
    }

    #[tokio::test]
    async fn ftpfs_read_start_past_file_size_transfers_nothing() {
        // A range that starts at or past EOF must return empty bytes
        // without issuing a `RETR` at all (mirrors `LocalFs::read`).
        let data = data_file(16);
        let size = data.len();
        let body = {
            let full = data.clone();
            move |offset: u64, mut stream: OwnedWriteHalf| {
                let full = full.clone();
                async move {
                    let _ = stream.write_all(&full[offset as usize..]).await;
                }
            }
        };
        let server = TestFtpServer::start_with_size(body, size).await;
        let fs = FtpFs::new("test", server.config());
        let path = Path::new("/blob.bin");
        assert_eq!(server.retr_count.load(Ordering::Relaxed), 0);

        let got = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.read(path, Some(16..32)),
        )
        .await
        .expect("read blocked")
        .expect("read ok");
        assert!(got.is_empty());
        assert_eq!(server.retr_count.load(Ordering::Relaxed), 0);
    }

    #[tokio::test]
    async fn ftpfs_open_read_completes_through_async_read() {
        // Regression test for issue #182: `FtpFile::poll_read` returned
        // `Poll::Pending` without registering a waker, so generic async
        // readers hung forever.
        let data = data_file(4096);
        let server = start_blob_server(data.clone()).await;
        let fs = FtpFs::new("test", server.config());
        let mut file = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.open(Path::new("/blob.bin"), OpenMode::Read),
        )
        .await
        .expect("open blocked")
        .expect("open ok");
        let mut got = Vec::new();
        tokio::time::timeout(FTP_TEST_TIMEOUT, file.read_to_end(&mut got))
            .await
            .expect("async read hung without a waker")
            .expect("read ok");
        assert_eq!(got, data);
    }

    #[tokio::test]
    async fn ftpfs_open_read_returns_eof_and_empty_after_complete() {
        let data = data_file(1024);
        let server = start_blob_server(data.clone()).await;
        let fs = FtpFs::new("test", server.config());
        let mut file = fs
            .open(Path::new("/blob.bin"), OpenMode::Read)
            .await
            .expect("open ok");

        let mut got = Vec::new();
        file.read_to_end(&mut got).await.expect("first read ok");
        assert_eq!(got, data);

        // Reading after the content is exhausted yields EOF and no bytes.
        let mut tail = Vec::new();
        let n = file.read_to_end(&mut tail).await.expect("second read ok");
        assert_eq!(n, 0);
        assert!(tail.is_empty());

        // A zero-length buffer read at EOF makes no progress.
        let mut probe = [0u8; 8];
        let n = file.read(&mut probe).await.expect("eof read ok");
        assert_eq!(n, 0);
    }

    #[tokio::test]
    async fn ftpfs_open_read_empty_file_completes() {
        let server = start_blob_server(Vec::new()).await;
        let fs = FtpFs::new("test", server.config());
        let mut file = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.open(Path::new("/empty.bin"), OpenMode::Read),
        )
        .await
        .expect("open blocked")
        .expect("open ok");

        let mut got = Vec::new();
        let n =
            tokio::time::timeout(FTP_TEST_TIMEOUT, file.read_to_end(&mut got))
                .await
                .expect("empty read blocked")
                .expect("read ok");
        assert_eq!(n, 0);
        assert!(got.is_empty());
    }

    #[tokio::test]
    async fn ftpfs_open_read_propagates_fetch_error() {
        let port = start_pasv_failing_server().await;
        let config = FtpConfig {
            host: "127.0.0.1".into(),
            port,
            username: "user".into(),
            password: "pass".into(),
            tls: false,
            root_path: None,
        };
        let fs = FtpFs::new("test", config);
        let node_id = fs.resolve_path(Path::new("/blob.bin")).await.unwrap();
        let result = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.open_node(FileId::new(*node_id.get()), OpenMode::Read),
        )
        .await
        .expect("open_node blocked");
        let err = match result {
            Ok(_) => panic!("fetch failure must surface from open"),
            Err(e) => e,
        };
        assert!(
            matches!(
                err,
                FsError::Io {
                    operation: FsOperation::Read,
                    ..
                }
            ),
            "expected read fetch error, got: {err:?}"
        );
    }

    // -- FTPS data-channel protection against a local explicit-FTPS server --

    fn ftps_fs(server: &LocalFtpsServer) -> FtpFs {
        FtpFs::new("test", server.config())
            .with_test_root_certificate(server.ca_der().to_vec())
    }

    #[tokio::test]
    async fn ftps_data_channel_uses_pbsz_and_prot_p() {
        let server = LocalFtpsServer::start(ServerMode::Strict).await;
        let fs = ftps_fs(&server);
        let path = Path::new("/sentinel.bin");
        let sentinel = b"strict data channel sentinel payload".to_vec();

        tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.write(path, Bytes::from(sentinel.clone())),
        )
        .await
        .expect("write blocked")
        .expect("write over strict FTPS server must succeed");

        let read_back =
            tokio::time::timeout(FTP_TEST_TIMEOUT, fs.read(path, None))
                .await
                .expect("read blocked")
                .expect("read over strict FTPS server must succeed");
        assert_eq!(read_back.as_ref(), sentinel.as_slice());

        let commands = server.commands();
        let position = |needle: &str| {
            commands
                .iter()
                .position(|cmd| cmd == needle)
                .unwrap_or_else(|| {
                    panic!("missing command `{needle}` in {commands:?}")
                })
        };
        let auth = position("AUTH TLS");
        let pbsz = position("PBSZ 0");
        let prot = position("PROT P");
        let first_data = commands
            .iter()
            .position(|cmd| {
                matches!(
                    cmd.split(' ').next().unwrap_or_default(),
                    "PASV" | "RETR" | "STOR"
                )
            })
            .unwrap_or_else(|| {
                panic!("no data command recorded in {commands:?}")
            });
        assert!(auth < pbsz, "PBSZ must follow AUTH TLS: {commands:?}");
        assert!(pbsz < prot, "PROT P must follow PBSZ 0: {commands:?}");
        assert!(
            prot < first_data,
            "PROT P must precede the first data command: {commands:?}"
        );

        let handshakes = server.data_handshakes();
        assert!(
            !handshakes.is_empty(),
            "expected at least one data connection"
        );
        assert!(
            handshakes.iter().all(|handshake| handshake.tls),
            "every data connection must complete TLS: {handshakes:?}"
        );
    }

    #[tokio::test]
    async fn ftps_rejects_plaintext_data_channel() {
        let sentinel = b"PBSZ-PROT-TRAP-SENTINEL-CONTENT";
        let server = LocalFtpsServer::start(ServerMode::PlaintextTrap).await;
        server.seed_file("/trap-read.bin", sentinel.to_vec());
        let fs = ftps_fs(&server);

        // The client must refuse the plaintext data the trap server sends.
        let read_result = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.read(Path::new("/trap-read.bin"), None),
        )
        .await
        .expect("read blocked");
        assert!(
            read_result.is_err(),
            "plaintext data channel must make reads fail"
        );

        let write_result = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.write(
                Path::new("/trap-write.bin"),
                Bytes::from_static(sentinel),
            ),
        )
        .await
        .expect("write blocked");
        assert!(
            write_result.is_err(),
            "plaintext data channel must make writes fail"
        );

        let received = server.plaintext_payload();
        assert!(
            !received.is_empty(),
            "trap server saw no data-connection bytes; the client failed \
             before opening the data channel"
        );
        assert!(
            !received
                .windows(sentinel.len())
                .any(|window| window == sentinel),
            "trap server received plaintext sentinel bytes: {received:?}"
        );
        let handshakes = server.data_handshakes();
        assert!(
            !handshakes.is_empty()
                && handshakes.iter().all(|handshake| !handshake.tls),
            "trap data connections must not complete TLS: {handshakes:?}"
        );
    }

    #[tokio::test]
    async fn ftps_rejects_untrusted_server_certificate() {
        let server = LocalFtpsServer::start(ServerMode::Strict).await;
        let other = LocalFtpsServer::start(ServerMode::Strict).await;
        // Configure roots from another CA: the server's certificate is
        // validly signed but not in the configured root store.
        let fs = FtpFs::new("test", server.config())
            .with_test_root_certificate(other.ca_der().to_vec());

        let result = tokio::time::timeout(
            FTP_TEST_TIMEOUT,
            fs.metadata(Path::new("/")),
        )
        .await;
        match result {
            Ok(Err(_)) => {}
            Ok(Ok(_)) => {
                panic!("untrusted server certificate must be rejected")
            }
            Err(_) => {
                panic!("FTPS handshake hung instead of rejecting the cert")
            }
        }
    }

    #[test]
    fn ftps_tls_stack_has_no_superseded_rustls() {
        let lock_path =
            Path::new(env!("CARGO_MANIFEST_DIR")).join("../Cargo.lock");
        let text = std::fs::read_to_string(&lock_path).unwrap_or_else(|e| {
            panic!("failed to read {}: {e}", lock_path.display())
        });
        let lock: toml::Value =
            toml::from_str(&text).expect("Cargo.lock must be valid TOML");
        let packages = lock
            .get("package")
            .and_then(toml::Value::as_array)
            .expect("Cargo.lock must contain [[package]] entries");
        let mut superseded = Vec::new();
        for package in packages {
            let name = package
                .get("name")
                .and_then(toml::Value::as_str)
                .unwrap_or_default();
            let version = package
                .get("version")
                .and_then(toml::Value::as_str)
                .unwrap_or_default();
            let banned = match name {
                "async_ftp" | "webpki" => true,
                "rustls" => version.starts_with("0.20."),
                "tokio-rustls" => version.starts_with("0.23."),
                "webpki-roots" => version.starts_with("0.22."),
                "ring" => version.starts_with("0.16."),
                _ => false,
            };
            if banned {
                superseded.push(format!("{name} {version}"));
            }
        }
        assert!(
            superseded.is_empty(),
            "Cargo.lock still contains superseded TLS dependencies: {}",
            superseded.join(", "),
        );
    }
}
