// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! SFTP filesystem provider.
//!
//! Provides access to remote SFTP (SSH file transfer) servers through the
//! [`NodeFileSystem`] and [`WritableFileSystem`] traits.
//! Uses `russh` for the SSH transport and `russh-sftp` for the SFTP
//! protocol.
//!
//! # Connection management
//!
//! The SSH connection and SFTP session are established lazily on first use
//! and protected by a [`tokio::sync::Mutex`]. Opened file handles keep the
//! session alive through a shared reference, so they stay usable after the
//! mutex is released.
//!
//! # Host key verification
//!
//! The server host key is verified against `~/.ssh/known_hosts` and
//! `~/.ssh/known_hosts2`. The `~/.ssh` directory is resolved from the passwd
//! database for the current UID on Unix, so an untrusted `HOME` cannot
//! redirect the trust anchors; non-Unix platforms use the platform
//! known-folder lookup. Results from both files are merged with global
//! precedence: a revocation error wins over an accepting entry, which wins
//! over a changed-key error, which wins over an unknown host. Missing files
//! are ignored and other read errors are propagated. `UserKnownHostsFile`
//! and custom `ssh_config` locations are not supported.
//!
//! Unknown or changed keys are refused (fail closed), matching the default
//! behaviour of `ssh`. Entries whose key blob cannot be parsed (e.g. OpenSSH
//! post-quantum host keys such as `ssh-mldsa44-ed25519`, which `ssh-key`
//! does not model yet) are skipped rather than failing the whole check, like
//! OpenSSH does. Verification uses the compatibility layer below instead of
//! `russh::keys::check_known_hosts_path`, which lacks OpenSSH wildcard,
//! negation, marker, and changed-key semantics.
//!
//! # Authentication
//!
//! Methods are tried in order, mirroring `ssh`: the configured key file,
//! identities held by an ssh-agent (`SSH_AUTH_SOCK`), the default identity
//! files in `~/.ssh` (`id_ed25519`, `id_ecdsa`, `id_rsa`), and a password.
//! An empty username falls back to the local user, as with `ssh`.

use std::{
    borrow::Cow,
    collections::hash_map::DefaultHasher,
    ffi::OsStr,
    fmt,
    future::Future,
    hash::{Hash, Hasher},
    io,
    ops::Range,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    task::{Context, Poll},
};

use async_trait::async_trait;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::{Stream, StreamExt};
use hmac::{Hmac, KeyInit, Mac};
#[cfg(unix)]
use nix::unistd::{Uid, User};
use russh::{
    client::{self as ssh_client, Handler as SshHandler},
    keys::{
        PrivateKeyWithHashAlg, PublicKey, PublicKeyOrCertificate,
        agent::client::AgentClient,
    },
};
use russh_sftp::{
    client::{SftpSession, error::Error as SftpError, fs::File as SftpHandle},
    protocol::{FileAttributes, OpenFlags},
};
use sha1::Sha1;
use tokio::io::{
    AsyncRead, AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, ReadBuf,
};

use crate::{
    error::{FsError, FsOperation, Result},
    file::FsFile,
    fs::{CopyOptions, NodeFileSystem, OpenMode, WritableFileSystem},
    identity::{DirId, FileId, FileSystemId, NodeId},
    meta::Metadata,
    node::{Node, NodeKind, SymlinkTarget},
    node_cache::NodeCache,
    profile::ProviderType,
    provider::ProviderKey,
};

// ---------------------------------------------------------------------------
// Type aliases
// ---------------------------------------------------------------------------

/// Concrete node ID type for the SFTP provider.
pub type SftpNodeId = NodeId<u64>;

/// Concrete directory ID type for the SFTP provider.
pub type SftpDirId = DirId<u64>;

/// Concrete file ID type for the SFTP provider.
pub type SftpFileId = FileId<u64>;

// ---------------------------------------------------------------------------
// Configuration
// ---------------------------------------------------------------------------

/// SFTP provider configuration.
///
/// Holds the parameters needed to connect to an SFTP server. SSH encrypts
/// its own transport, so there is no separate TLS flag.
#[derive(Clone)]
pub struct SftpConfig {
    /// Server hostname or IP address.
    pub host: String,
    /// Server port (default 22).
    pub port: u16,
    /// Username for authentication. If empty, the local user is used,
    /// as with `ssh`.
    pub username: String,
    /// Password for authentication. Should be loaded from a secure store.
    pub password: Option<String>,
    /// Path to a private key file for key-based authentication. Takes
    /// precedence over the password when set.
    pub key_file: Option<PathBuf>,
    /// Optional root directory that all paths are relative to.
    pub root_path: Option<PathBuf>,
}

impl fmt::Debug for SftpConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SftpConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("username", &self.username)
            .field("password", &self.password.as_ref().map(|_| "[REDACTED]"))
            .field("key_file", &self.key_file)
            .field("root_path", &self.root_path)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Error conversion
// ---------------------------------------------------------------------------

/// Convert an SFTP client error into an `FsError` with operation context.
fn sftp_error_to_fs(
    err: SftpError,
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

// ---------------------------------------------------------------------------
// SSH client handler
// ---------------------------------------------------------------------------

/// Error type for the SSH client handler.
#[derive(Debug)]
struct SshHandlerError(String);

impl fmt::Display for SshHandlerError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for SshHandlerError {}

impl From<russh::Error> for SshHandlerError {
    fn from(err: russh::Error) -> Self {
        Self(err.to_string())
    }
}

/// SSH client handler that verifies the server host key against the user's
/// `known_hosts` and `known_hosts2` files.
struct HostKeyHandler {
    /// The host the connection is addressed to.
    host: String,
    /// The port the connection is addressed to.
    port: u16,
}

impl HostKeyHandler {
    /// Verify `key` against the known hosts file.
    ///
    /// Fails closed: a host that is not recorded, or whose recorded key no
    /// longer matches, is refused rather than accepted. Unparsable entries
    /// (unknown key types, corrupt lines) are skipped.
    async fn verify_key(
        &self,
        key: &PublicKeyOrCertificate,
    ) -> std::result::Result<bool, SshHandlerError> {
        // A certificate is trusted through a `@cert-authority` entry, which
        // we do not validate; matching its inner public key against
        // known_hosts would accept any key a CA signed without checking
        // principals or validity, so refuse it outright.
        if key.certificate().is_some() {
            return Err(SshHandlerError(format!(
                "host {}:{} presented a certificate, which is not supported; \
                 record its plain host key with `ssh` instead",
                self.host, self.port
            )));
        }
        let pub_key = key.public_key();
        match check_known_hosts(&self.host, self.port, &pub_key).await {
            Ok(true) => Ok(true),
            Ok(false) => Err(SshHandlerError(format!(
                "host {}:{} is not in known_hosts; connect once with `ssh` \
                 to record its key",
                self.host, self.port
            ))),
            Err(e) => Err(SshHandlerError(format!(
                "host key verification failed for {}:{}: {e}",
                self.host, self.port
            ))),
        }
    }
}

impl SshHandler for HostKeyHandler {
    type Error = SshHandlerError;

    fn check_server_key(
        &mut self,
        key: &PublicKeyOrCertificate,
    ) -> impl Future<Output = std::result::Result<bool, Self::Error>> + Send
    {
        self.verify_key(key)
    }
}

// ---------------------------------------------------------------------------
// Lenient known_hosts verification
// ---------------------------------------------------------------------------

/// Known hosts files in `~/.ssh`, in OpenSSH's lookup order.
const KNOWN_HOSTS_FILES: [&str; 2] = ["known_hosts", "known_hosts2"];

/// Test-only environment variable redirecting the trust-anchor home.
#[cfg(test)]
pub(crate) const TEST_TRUST_ANCHOR_HOME_ENV: &str =
    "COCOMO_TEST_TRUST_ANCHOR_HOME";

/// Resolve the home directory holding the SSH trust-anchor files.
///
/// On Unix the home directory comes from the passwd database entry for the
/// current UID rather than `HOME`, so an untrusted environment cannot
/// redirect the trust anchors. Non-Unix platforms fall back to the platform
/// known-folder lookup. Default identity discovery keeps using
/// `dirs::home_dir` so existing overrides of `HOME` still work there.
fn trust_anchor_home() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(home) = std::env::var_os(TEST_TRUST_ANCHOR_HOME_ENV) {
        if !home.is_empty() {
            return Some(PathBuf::from(home));
        }
    }
    #[cfg(unix)]
    {
        let uid = Uid::current();
        match User::from_uid(uid) {
            Ok(Some(user)) if !user.dir.as_os_str().is_empty() => {
                Some(user.dir)
            }
            _ => None,
        }
    }
    #[cfg(not(unix))]
    {
        dirs::home_dir()
    }
}

/// Format `host` and `port` the way OpenSSH records it in known hosts files:
/// the bare host for port 22 and `[host]:port` otherwise.
fn known_hosts_host_port(host: &str, port: u16) -> Cow<'_, str> {
    if port == 22 {
        Cow::Borrowed(host)
    } else {
        Cow::Owned(format!("[{host}]:{port}"))
    }
}

/// Verify `pub_key` against the user's known hosts files.
///
/// This is an intentional compatibility layer rather than a call to
/// `russh::keys::check_known_hosts_path`. The `russh` implementation (in
/// 0.65.3 and 0.67.1) only matches exact or hashed host names, has no
/// wildcard or negation handling, ignores `@revoked` and `@cert-authority`
/// markers, and aborts on the first changed-key entry so a stale entry masks
/// a valid one. It also fails the whole file when a key blob cannot be
/// parsed: a line with an unknown key type (e.g. the OpenSSH 10.x
/// post-quantum host key `ssh-mldsa44-ed25519`) or a corrupt blob would
/// fail verification for every host in the file. OpenSSH semantics are
/// required here, so this module parses and matches entries itself and only
/// uses `russh` to decode key blobs.
async fn check_known_hosts(
    host: &str,
    port: u16,
    pub_key: &PublicKey,
) -> std::result::Result<bool, SshHandlerError> {
    let Some(ssh_dir) = trust_anchor_home().map(|home| home.join(".ssh"))
    else {
        return Ok(false);
    };
    check_known_hosts_dir(host, port, pub_key, &ssh_dir).await
}

/// Verify `pub_key` against the known hosts files in `ssh_dir`.
///
/// Both `known_hosts` and `known_hosts2` are consulted and their results
/// merged with global precedence: revocation error, accept, changed-key
/// error, unknown.
async fn check_known_hosts_dir(
    host: &str,
    port: u16,
    pub_key: &PublicKey,
    ssh_dir: &Path,
) -> std::result::Result<bool, SshHandlerError> {
    let host_port = known_hosts_host_port(host, port);
    // Read all files before merging so an unreadable file is always
    // reported, even when an earlier file already decides the outcome.
    let mut outcomes = Vec::with_capacity(KNOWN_HOSTS_FILES.len());
    for name in KNOWN_HOSTS_FILES {
        let path = ssh_dir.join(name);
        let outcome =
            load_known_hosts_outcome(pub_key, &path, &host_port).await?;
        outcomes.push((path, outcome));
    }
    let mut accepted = false;
    let mut changed: Option<(&Path, usize)> = None;
    for (path, outcome) in &outcomes {
        match *outcome {
            KnownHostsOutcome::Revoked { line_no } => {
                return Err(revoked_key_error(&host_port, line_no, path));
            }
            KnownHostsOutcome::Accept => accepted = true,
            KnownHostsOutcome::Changed { line_no } => {
                if changed.is_none() {
                    changed = Some((path, line_no));
                }
            }
            KnownHostsOutcome::Unknown => {}
        }
    }
    if accepted {
        return Ok(true);
    }
    match changed {
        Some((path, line_no)) => Err(changed_key_error(path, line_no)),
        None => Ok(false),
    }
}

/// Load the known hosts file at `path` off the async workers and verify
/// `pub_key` against it.
#[cfg(test)]
async fn check_known_hosts_path(
    host: &str,
    port: u16,
    pub_key: &PublicKey,
    path: &Path,
) -> std::result::Result<bool, SshHandlerError> {
    let host_port = known_hosts_host_port(host, port);
    let outcome = load_known_hosts_outcome(pub_key, path, &host_port).await?;
    match outcome {
        KnownHostsOutcome::Unknown => Ok(false),
        KnownHostsOutcome::Accept => Ok(true),
        KnownHostsOutcome::Changed { line_no } => {
            Err(changed_key_error(path, line_no))
        }
        KnownHostsOutcome::Revoked { line_no } => {
            Err(revoked_key_error(&host_port, line_no, path))
        }
    }
}

/// Read `path` off the async workers and evaluate `pub_key` against it.
///
/// A missing file is treated as an unknown host; other read errors are
/// propagated.
async fn load_known_hosts_outcome(
    pub_key: &PublicKey,
    path: &Path,
    host_port: &str,
) -> std::result::Result<KnownHostsOutcome, SshHandlerError> {
    let contents = match fs_err::tokio::read_to_string(path).await {
        Ok(contents) => contents,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(KnownHostsOutcome::Unknown);
        }
        Err(err) => {
            return Err(SshHandlerError(format!(
                "cannot read {}: {err}",
                path.display()
            )));
        }
    };
    Ok(evaluate_known_hosts_contents(host_port, pub_key, &contents))
}

/// Verification outcome against a single known hosts file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum KnownHostsOutcome {
    /// No entry matched the host.
    Unknown,
    /// A matching entry accepts the presented key.
    Accept,
    /// A matching entry records a different key at `line_no`.
    Changed {
        /// One-based line number of the entry.
        line_no: usize,
    },
    /// A matching `@revoked` entry refuses the presented key at `line_no`.
    Revoked {
        /// One-based line number of the entry.
        line_no: usize,
    },
}

/// Error returned when the presented key is revoked.
fn revoked_key_error(
    host_port: &str,
    line_no: usize,
    path: &Path,
) -> SshHandlerError {
    SshHandlerError(format!(
        "key for {host_port} is revoked at line {line_no} of {}",
        path.display()
    ))
}

/// Error returned when a recorded key differs from the presented key.
fn changed_key_error(path: &Path, line_no: usize) -> SshHandlerError {
    SshHandlerError(format!(
        "key changed, remove line {line_no} of {} to re-trust the server",
        path.display()
    ))
}

/// Verify `pub_key` against already-loaded known hosts `contents`.
///
/// Like OpenSSH (and unlike russh 0.65.1): any matching entry accepts the
/// key, so a stale entry no longer masks a current one, and a changed-key
/// error is only reported when no entry matches. `@revoked` entries win over
/// any accepting entry, wherever they appear in the file.
#[cfg(test)]
fn check_known_hosts_contents(
    host: &str,
    port: u16,
    pub_key: &PublicKey,
    path: &Path,
    contents: &str,
) -> std::result::Result<bool, SshHandlerError> {
    let host_port = known_hosts_host_port(host, port);
    match evaluate_known_hosts_contents(&host_port, pub_key, contents) {
        KnownHostsOutcome::Unknown => Ok(false),
        KnownHostsOutcome::Accept => Ok(true),
        KnownHostsOutcome::Changed { line_no } => {
            Err(changed_key_error(path, line_no))
        }
        KnownHostsOutcome::Revoked { line_no } => {
            Err(revoked_key_error(&host_port, line_no, path))
        }
    }
}

/// Evaluate `pub_key` against already-loaded known hosts `contents`.
fn evaluate_known_hosts_contents(
    host_port: &str,
    pub_key: &PublicKey,
    contents: &str,
) -> KnownHostsOutcome {
    let mut match_line = None;
    let mut mismatch_line = None;
    for (idx, line) in contents.lines().enumerate() {
        let line_no = idx + 1;
        let trimmed = line.trim_start();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        // OpenSSH recognizes markers only when the lowercase keyword is
        // followed by a literal space, not by a tab or end of line.
        let (marker, rest) = if let Some(rest) =
            trimmed.strip_prefix("@revoked ")
        {
            (Some(Marker::Revoked), rest)
        } else if let Some(rest) = trimmed.strip_prefix("@cert-authority ") {
            (Some(Marker::CertAuthority), rest)
        } else if trimmed.starts_with('@') {
            // An unknown marker is not a host key entry; OpenSSH rejects
            // such a line, so we do not treat it as an accepting one.
            continue;
        } else {
            (None, trimmed)
        };
        let mut fields = rest.split_whitespace();
        let Some(hosts_field) = fields.next() else {
            continue;
        };
        let (Some(_key_type), Some(key_b64)) = (fields.next(), fields.next())
        else {
            continue;
        };
        if !host_matches(hosts_field, host_port) {
            continue;
        }
        // Skip entries we cannot parse so that a single unsupported key
        // type does not poison the whole file.
        let Ok(recorded) = russh::keys::parse_public_key_base64(key_b64)
        else {
            continue;
        };
        if recorded.algorithm() != pub_key.algorithm() {
            continue;
        }
        // Compare key material only; the comment is not part of the key.
        let matches = recorded.key_data() == pub_key.key_data();
        match marker {
            Some(Marker::Revoked) => {
                if matches {
                    return KnownHostsOutcome::Revoked { line_no };
                }
            }
            Some(Marker::CertAuthority) => {
                // The blob is a CA public key, not a host key: it can only
                // vouch for a certificate, which `verify_key` rejects.
                continue;
            }
            None => {
                if matches {
                    // Keep scanning: a `@revoked` entry further down the
                    // file still has to refuse this key.
                    if match_line.is_none() {
                        match_line = Some(line_no);
                    }
                } else if mismatch_line.is_none() {
                    mismatch_line = Some(line_no);
                }
            }
        }
    }
    if match_line.is_some() {
        return KnownHostsOutcome::Accept;
    }
    match mismatch_line {
        Some(line_no) => KnownHostsOutcome::Changed { line_no },
        None => KnownHostsOutcome::Unknown,
    }
}

/// A known_hosts line marker, as defined by OpenSSH.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Marker {
    /// `@revoked`: the key must never be accepted for these hosts.
    Revoked,
    /// `@cert-authority`: the key is a certification authority.
    CertAuthority,
}

/// Check whether `host_port` matches a comma-separated known_hosts host
/// pattern field, including hashed (`|1|salt|hash`) entries.
///
/// Patterns follow OpenSSH semantics: `*` and `?` are wildcards, a leading
/// `!` negates a pattern, and a negated pattern wins over any match.
fn host_matches(patterns: &str, host_port: &str) -> bool {
    let mut matched = false;
    for pattern in patterns.split(',') {
        if pattern.is_empty() {
            continue;
        }
        if let Some(negated) = pattern.strip_prefix('!') {
            if pattern_matches(negated, host_port) {
                return false;
            }
        } else if pattern_matches(pattern, host_port) {
            matched = true;
        }
    }
    matched
}

/// Check a single host pattern, hashed entry or wildcard alike.
///
/// An entry starting with `|1|` is only checked by the hashed HMAC path and
/// never falls back to wildcard matching, so a malformed hashed entry cannot
/// match any host.
fn pattern_matches(pattern: &str, host_port: &str) -> bool {
    if pattern.starts_with("|1|") {
        matches_hashed_entry(pattern, host_port)
    } else {
        match_pattern(pattern, host_port)
    }
}

/// Match `text` against a shell-style pattern with `*` and `?` wildcards, as
/// OpenSSH's `match_pattern` does.
///
/// Matching is ASCII case-insensitive, and `\` is an ordinary literal
/// character rather than an escape (OpenSSH applies no escaping here).
fn match_pattern(pattern: &str, text: &str) -> bool {
    let pat = pattern.as_bytes();
    let txt = text.as_bytes();
    let mut p = 0usize;
    let mut t = 0usize;
    // Position of the most recent `*`, to backtrack and let it consume one
    // more character on a mismatch.
    let mut star: Option<(usize, usize)> = None;
    loop {
        if t == txt.len() && p == pat.len() {
            return true;
        }
        let mut advanced = false;
        if p < pat.len() {
            match pat[p] {
                b'*' => {
                    star = Some((p + 1, t));
                    p += 1;
                    continue;
                }
                b'?' if t < txt.len() => {
                    p += 1;
                    t += 1;
                    advanced = true;
                }
                byte if t < txt.len()
                    && byte.eq_ignore_ascii_case(&txt[t]) =>
                {
                    p += 1;
                    t += 1;
                    advanced = true;
                }
                _ => {}
            }
        }
        if advanced {
            continue;
        }
        // Mismatch: give the last `*` one more character, if there is one.
        match star {
            Some((next_p, consumed)) if consumed < txt.len() => {
                let consumed = consumed + 1;
                star = Some((next_p, consumed));
                p = next_p;
                t = consumed;
            }
            _ => return false,
        }
    }
}

/// Check a `|1|<base64 salt>|<base64 HMAC-SHA1>` hashed hostname entry,
/// as written by OpenSSH with `HashKnownHosts yes`.
fn matches_hashed_entry(entry: &str, host_port: &str) -> bool {
    let Some(rest) = entry.strip_prefix("|1|") else {
        return false;
    };
    let Some((salt, hash)) = rest.split_once('|') else {
        return false;
    };
    let (Ok(salt), Ok(hash)) = (STANDARD.decode(salt), STANDARD.decode(hash))
    else {
        return false;
    };
    let Ok(mac) = Hmac::<Sha1>::new_from_slice(&salt) else {
        return false;
    };
    mac.chain_update(host_port.as_bytes())
        .verify_slice(&hash)
        .is_ok()
}

// ---------------------------------------------------------------------------
// SftpFile — handle for an opened SFTP file
// ---------------------------------------------------------------------------

/// A file handle backed by an SFTP session.
///
/// Reads and writes are streamed directly through the SFTP protocol; the
/// handle keeps the underlying session alive through a shared reference.
struct SftpFile {
    /// Absolute path of the file (our internal representation).
    path: PathBuf,
    /// Cached metadata captured at open time.
    meta: Metadata,
    /// Whether the handle was opened for writing. Read-only handles discard
    /// writes instead of failing them, mirroring the FTP provider.
    writable: bool,
    /// The opened remote file. `None` once the handle has been consumed by
    /// a shutdown.
    file: Option<SftpHandle>,
}

#[async_trait]
impl FsFile for SftpFile {
    fn metadata(&self) -> &Metadata {
        &self.meta
    }

    async fn flush(&mut self) -> Result<()> {
        let Some(file) = self.file.as_mut() else {
            return Ok(());
        };
        file.flush().await.map_err(|e| {
            io_error_to_fs(e, FsOperation::Flush, self.path.clone())
        })
    }
}

impl AsyncRead for SftpFile {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let Some(file) = self.file.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        Pin::new(file).poll_read(cx, buf)
    }
}

impl AsyncWrite for SftpFile {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let writable = self.writable;
        let Some(file) = self.file.as_mut() else {
            return Poll::Ready(Ok(buf.len()));
        };
        if !writable {
            // In read mode, writing discards the data.
            return Poll::Ready(Ok(buf.len()));
        }
        Pin::new(file).poll_write(cx, buf)
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let Some(file) = self.file.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        Pin::new(file).poll_flush(cx)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<io::Result<()>> {
        let Some(file) = self.file.as_mut() else {
            return Poll::Ready(Ok(()));
        };
        Pin::new(file).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------------------
// SftpFs — main provider
// ---------------------------------------------------------------------------

/// SFTP filesystem provider.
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
/// The [`SftpSession`] is wrapped in a [`tokio::sync::Mutex`] because the
/// session is shared between concurrent file handles. The connection is
/// established lazily on first use.
pub struct SftpFs {
    /// Human-readable label for this provider instance.
    label: String,
    /// Structured identity of the source this instance was built from.
    key: ProviderKey,
    /// Filesystem instance identifier (host hash).
    fs_id: FileSystemId<u64>,
    /// SFTP configuration.
    config: SftpConfig,
    /// SFTP session, protected by a mutex. `None` means not connected.
    pub(crate) connection: tokio::sync::Mutex<Option<SftpSession>>,
    /// Node ID cache keyed by path and ID.
    cache: NodeCache,
}

impl SftpFs {
    /// Create a new default-provider SFTP provider instance.
    pub fn new(label: impl Into<String>, config: SftpConfig) -> Self {
        Self::with_key(
            label,
            ProviderKey::default_provider(ProviderType::Sftp),
            config,
        )
    }

    /// Create a new SFTP provider instance with an explicit display
    /// `label` and structural [`key`][ProviderKey].
    pub fn with_key(
        label: impl Into<String>,
        key: ProviderKey,
        config: SftpConfig,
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
        }
    }

    /// Return the SFTP configuration.
    pub fn config(&self) -> &SftpConfig {
        &self.config
    }

    /// Return the structured key naming the source of this instance.
    pub fn provider_key(&self) -> &ProviderKey {
        &self.key
    }

    // ── Connection management ──

    /// Establish or return the existing SFTP session.
    ///
    /// Connects to the server, authenticates, and opens the `sftp`
    /// subsystem. Returns a locked guard over the session.
    async fn connect(
        &self,
    ) -> Result<tokio::sync::MutexGuard<'_, Option<SftpSession>>> {
        let mut conn = self.connection.lock().await;
        if conn.is_none() {
            *conn = Some(self.establish_session().await?);
        }
        Ok(conn)
    }

    /// Open a new SSH connection and SFTP session.
    async fn establish_session(&self) -> Result<SftpSession> {
        let cfg = &self.config;
        let ssh_config = Arc::new(ssh_client::Config::default());
        let handler = HostKeyHandler {
            host: cfg.host.clone(),
            port: cfg.port,
        };
        let mut handle = ssh_client::connect(
            ssh_config,
            (cfg.host.as_str(), cfg.port),
            handler,
        )
        .await
        .map_err(|e| self.conn_error(e.to_string()))?;

        self.authenticate(&mut handle).await?;

        // Open the sftp subsystem on a session channel. The channel stream
        // keeps the SSH connection alive; the handle itself can be dropped.
        let channel = handle
            .channel_open_session()
            .await
            .map_err(|e| self.conn_error(e.to_string()))?;
        channel
            .request_subsystem(true, "sftp")
            .await
            .map_err(|e| self.conn_error(e.to_string()))?;
        let stream = channel.into_stream();

        SftpSession::new(stream)
            .await
            .map_err(|e| self.conn_error(e.to_string()))
    }

    /// Authenticate `handle`, trying in order: the configured key file,
    /// identities held by an ssh-agent (`SSH_AUTH_SOCK`), the default
    /// identity files in `~/.ssh`, and a password. Each step is
    /// best-effort and the first success wins, mirroring `ssh`'s own
    /// fallback behaviour. Fails only when every available method is
    /// rejected or none is available at all.
    async fn authenticate(
        &self,
        handle: &mut ssh_client::Handle<HostKeyHandler>,
    ) -> Result<()> {
        let cfg = &self.config;
        // An empty username means "the local user", as with `ssh`.
        let username = if cfg.username.is_empty() {
            local_username().unwrap_or_default()
        } else {
            cfg.username.clone()
        };

        // 1. The explicitly configured key file. A missing or undecodable file
        //    is a hard error: the user pointed at it deliberately.
        if let Some(key_file) = &cfg.key_file
            && self.try_key_file(handle, &username, key_file).await?
        {
            return Ok(());
        }

        // 2. Identities held by an ssh-agent, if one is reachable.
        if self.try_agent(handle, &username).await {
            return Ok(());
        }

        // 3. Default identity files in ~/.ssh, in OpenSSH's order. Unreadable
        //    or undecodable files are skipped: they may belong to another tool
        //    or user.
        for key_file in default_identity_files() {
            if matches!(
                self.try_key_file(handle, &username, &key_file).await,
                Ok(true)
            ) {
                return Ok(());
            }
        }

        // 4. Password fallback.
        if let Some(password) = &cfg.password {
            let auth = handle
                .authenticate_password(&username, password)
                .await
                .map_err(|e| self.conn_error(e.to_string()))?;
            if auth.success() {
                return Ok(());
            }
        }

        Err(self.conn_error(format!(
            "authentication failed for user `{username}`: no key file, agent \
             identity, default identity, or password was accepted"
        )))
    }

    /// Try publickey authentication with the private key in `key_file`.
    ///
    /// Returns `Ok(true)` on success, `Ok(false)` if the server rejected
    /// the key, and an error if the key could not be read or decoded.
    async fn try_key_file(
        &self,
        handle: &mut ssh_client::Handle<HostKeyHandler>,
        username: &str,
        key_file: &Path,
    ) -> Result<bool> {
        let pem = fs_err::tokio::read_to_string(key_file)
            .await
            .map_err(|e| self.conn_error(e.to_string()))?;
        let key = russh::keys::decode_secret_key(&pem, None)
            .map_err(|e| self.conn_error(e.to_string()))?;
        let auth = handle
            .authenticate_publickey(
                username,
                PrivateKeyWithHashAlg::new(Arc::new(key), None),
            )
            .await
            .map_err(|e| self.conn_error(e.to_string()))?;
        Ok(auth.success())
    }

    /// Try publickey authentication with each identity held by the session
    /// ssh-agent (unix: `SSH_AUTH_SOCK`, windows: pageant). Returns `false`
    /// when no agent is reachable or none of its identities is accepted.
    async fn try_agent(
        &self,
        handle: &mut ssh_client::Handle<HostKeyHandler>,
        username: &str,
    ) -> bool {
        #[cfg(unix)]
        let Ok(agent) = AgentClient::connect_env().await else {
            return false;
        };
        #[cfg(windows)]
        let Ok(agent) = AgentClient::connect_pageant().await else {
            return false;
        };
        // Box the platform-specific stream so the rest of the function is
        // shared between platforms.
        let mut agent = agent.dynamic();

        let Ok(identities) = agent.request_identities().await else {
            return false;
        };
        for identity in identities {
            let key = identity.public_key().into_owned();
            match handle
                .authenticate_publickey_with(username, key, None, &mut agent)
                .await
            {
                Ok(auth) if auth.success() => return true,
                // The server rejected this identity; try the next one.
                Ok(_) => {}
                // The agent refused to sign (e.g. locked); stop here.
                Err(_) => return false,
            }
        }
        false
    }

    /// Build a connection-phase error addressed to the server host.
    fn conn_error(&self, message: String) -> FsError {
        FsError::Io {
            operation: FsOperation::Open,
            path: PathBuf::from(self.config.host.clone()),
            message,
        }
    }

    /// Helper to get a reference to the SftpSession from a MutexGuard.
    fn session<'a>(
        guard: &'a tokio::sync::MutexGuard<'_, Option<SftpSession>>,
    ) -> Result<&'a SftpSession> {
        guard.as_ref().ok_or(FsError::Io {
            operation: FsOperation::Open,
            path: PathBuf::from("(sftp session)"),
            message: "SFTP connection not established".into(),
        })
    }

    // ── Path translation ──

    /// Convert our internal absolute path to an SFTP path.
    ///
    /// SFTP paths are absolute POSIX paths on the server and the session
    /// has no notion of a working directory, so the logical path is always
    /// mapped under `root_path`: with `root_path` `Some("/data")`, logical
    /// `/sub` and already-prefixed `/data/sub` both become `"/data/sub"`.
    /// Paths that would escape the root are rejected instead of being sent
    /// to the server. Without a `root_path`, the normalized absolute path
    /// is used.
    fn to_sftp_path(&self, path: &Path) -> Result<String> {
        let rel = crate::remote_path::confine_to_root(
            path,
            self.config.root_path.as_deref(),
        )?;
        let rel_str = rel.to_string_lossy();
        match &self.config.root_path {
            Some(root) => {
                let mut root_str = root.to_string_lossy().into_owned();
                while root_str.len() > 1 && root_str.ends_with('/') {
                    root_str.pop();
                }
                Ok(if rel_str.is_empty() {
                    root_str
                } else if root_str.ends_with('/') {
                    format!("{root_str}{rel_str}")
                } else {
                    format!("{root_str}/{rel_str}")
                })
            }
            None => Ok(format!("/{rel_str}")),
        }
    }

    // ── Node helpers ──

    /// Build a [`Node`] from SFTP metadata.
    ///
    /// SFTP does not expose inodes or device IDs, so those are set to
    /// `None`. Symlinks have their target read eagerly so that
    /// [`NodeFileSystem::resolve_symlink`] can use it later.
    async fn build_node(
        &self,
        path: &Path,
        meta: &Metadata,
        parent_id: Option<u64>,
    ) -> Node {
        let name = path
            .file_name()
            .map(|s| s.to_os_string())
            .unwrap_or_default();

        if meta.is_symlink {
            let target = self.read_link(path).await.unwrap_or_default();
            Node::symlink(
                name,
                path.to_path_buf(),
                meta.clone(),
                SymlinkTarget::new(target),
            )
            .with_parent(parent_id)
        } else if meta.is_dir {
            Node::directory(name, path.to_path_buf(), meta.clone())
                .with_parent(parent_id)
        } else {
            Node::file(name, path.to_path_buf(), meta.clone())
                .with_parent(parent_id)
        }
    }

    // ── Server operations ──

    /// Stat a path on the SFTP server without following symlinks and return
    /// metadata.
    async fn lstat_path(&self, path: &Path) -> Result<Metadata> {
        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        let attrs =
            session.symlink_metadata(&sftp_path).await.map_err(|e| {
                sftp_error_to_fs(e, FsOperation::Open, path.to_path_buf())
            })?;
        Ok(attrs_to_metadata(&attrs))
    }

    /// List entries in a directory. Returns `(name, metadata)` for each
    /// entry; symlink attributes are not followed.
    async fn list_entries(
        &self,
        dir_path: &Path,
    ) -> Result<Vec<(String, Metadata)>> {
        let sftp_dir = self.to_sftp_path(dir_path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        let read_dir = session.read_dir(&sftp_dir).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::ReadDir, dir_path.to_path_buf())
        })?;

        let mut entries = Vec::new();
        for entry in read_dir {
            let name = entry.file_name();
            if name == "." || name == ".." {
                continue;
            }
            entries.push((name, attrs_to_metadata(&entry.metadata())));
        }
        Ok(entries)
    }
}

// ---------------------------------------------------------------------------
// Default identity discovery
// ---------------------------------------------------------------------------

/// The identity file names `ssh` tries by default, in that order.
const DEFAULT_IDENTITY_FILES: [&str; 3] = ["id_ed25519", "id_ecdsa", "id_rsa"];

/// The default identity files in `~/.ssh`, in OpenSSH's try order.
///
/// Returns an empty list when the home directory cannot be determined.
fn default_identity_files() -> Vec<PathBuf> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let ssh_dir = home.join(".ssh");
    DEFAULT_IDENTITY_FILES
        .iter()
        .map(|name| ssh_dir.join(name))
        .collect()
}

/// Whether key-based authentication can succeed without a password: an
/// ssh-agent is reachable (unix: `SSH_AUTH_SOCK` set) or one of the default
/// identity files in `~/.ssh` exists. Mirrors the fallback order of
/// [`SftpFs::authenticate`] so callers can skip a pointless password prompt.
pub(crate) fn key_auth_fallback_available() -> bool {
    #[cfg(unix)]
    let agent =
        std::env::var("SSH_AUTH_SOCK").is_ok_and(|sock| !sock.is_empty());
    #[cfg(not(unix))]
    let agent = false;
    agent || default_identity_files().iter().any(|p| p.is_file())
}

/// The local user name, as `ssh` uses it when no user is given.
fn local_username() -> Option<String> {
    #[cfg(unix)]
    let name = std::env::var("USER");
    #[cfg(windows)]
    let name = std::env::var("USERNAME");
    name.ok().filter(|name| !name.is_empty())
}

/// Convert SFTP file attributes into our [`Metadata`].
fn attrs_to_metadata(attrs: &FileAttributes) -> Metadata {
    let modified = attrs
        .mtime
        .and_then(|t| DateTime::from_timestamp(t as i64, 0))
        .unwrap_or_else(Utc::now);
    let size = attrs.size.unwrap_or(0);

    if attrs.is_dir() {
        Metadata::dir(modified)
    } else if attrs.is_symlink() {
        let mut meta = Metadata::file(size, modified);
        meta.is_symlink = true;
        meta
    } else {
        Metadata::file(size, modified)
    }
}

// ---------------------------------------------------------------------------
// Path-based operation helpers
// ---------------------------------------------------------------------------

impl SftpFs {
    pub(crate) async fn metadata(&self, path: &Path) -> Result<Metadata> {
        self.lstat_path(path).await
    }

    pub(crate) async fn open(
        &self,
        path: &Path,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>> {
        let meta = self.metadata(path).await?;

        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;

        let (flags, writable) = match mode {
            OpenMode::Read => (OpenFlags::READ, false),
            OpenMode::Write => (
                OpenFlags::CREATE | OpenFlags::TRUNCATE | OpenFlags::WRITE,
                true,
            ),
            OpenMode::Append => (
                OpenFlags::CREATE | OpenFlags::APPEND | OpenFlags::WRITE,
                true,
            ),
        };

        let mut file = session
            .open_with_flags(&sftp_path, flags)
            .await
            .map_err(|e| {
                sftp_error_to_fs(e, FsOperation::Open, path.to_path_buf())
            })?;

        if matches!(mode, OpenMode::Append) {
            // The SFTP client writes at explicit offsets starting at zero,
            // so move the position to the end for append semantics.
            file.seek(std::io::SeekFrom::End(0)).await.map_err(|e| {
                io_error_to_fs(e, FsOperation::Open, path.to_path_buf())
            })?;
        }

        Ok(Box::new(SftpFile {
            path: path.to_path_buf(),
            meta,
            writable,
            file: Some(file),
        }))
    }

    pub(crate) async fn read(
        &self,
        path: &Path,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        // Validate the range before allocating or reading.
        if let Some(r) = &range
            && r.start >= r.end
        {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Read,
                path: path.to_path_buf(),
                message: format!(
                    "invalid range: start ({}) must be less than end ({})",
                    r.start, r.end
                ),
            });
        }

        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        let mut file = session.open(&sftp_path).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
        })?;

        let mut buf = Vec::new();
        match range {
            Some(r) => {
                file.seek(std::io::SeekFrom::Start(r.start)).await.map_err(
                    |e| {
                        io_error_to_fs(
                            e,
                            FsOperation::Read,
                            path.to_path_buf(),
                        )
                    },
                )?;
                // `take` stops at the range end or EOF, so a short read at
                // the end of file yields the available bytes.
                file.take(r.end - r.start)
                    .read_to_end(&mut buf)
                    .await
                    .map_err(|e| {
                        io_error_to_fs(
                            e,
                            FsOperation::Read,
                            path.to_path_buf(),
                        )
                    })?;
            }
            None => {
                file.read_to_end(&mut buf).await.map_err(|e| {
                    io_error_to_fs(e, FsOperation::Read, path.to_path_buf())
                })?;
            }
        }
        Ok(Bytes::from(buf))
    }

    pub(crate) async fn read_stream(
        &self,
        path: &Path,
        range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
        // Validate the range before connecting, like `read` does.
        if let Some(r) = &range
            && r.start >= r.end
        {
            return Err(FsError::InvalidArgument {
                operation: FsOperation::Read,
                path: path.to_path_buf(),
                message: format!(
                    "invalid range: start ({}) must be less than end ({})",
                    r.start, r.end
                ),
            });
        }

        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        let mut file = session.open(&sftp_path).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::Read, path.to_path_buf())
        })?;
        // The SFTP file handle keeps the session alive by itself, so the
        // connection guard goes back immediately: holding it for the
        // lifetime of the stream would block every other operation on this
        // provider until the consumer finished with the file.
        drop(conn);

        // Seek to the range start and cap the total at the range length;
        // an unbounded read streams to EOF instead.
        let limit = match range {
            Some(r) => {
                file.seek(std::io::SeekFrom::Start(r.start)).await.map_err(
                    |e| {
                        io_error_to_fs(
                            e,
                            FsOperation::Read,
                            path.to_path_buf(),
                        )
                    },
                )?;
                r.end - r.start
            }
            None => u64::MAX,
        };

        // Stream the handle in fixed-size chunks, reading only as the
        // consumer asks: the whole file is never held in memory.
        let path_buf = path.to_path_buf();
        Ok(Box::pin(crate::stream::read_to_stream(
            file,
            limit,
            move |e| io_error_to_fs(e, FsOperation::Read, path_buf.clone()),
        )))
    }

    pub(crate) async fn write(&self, path: &Path, data: Bytes) -> Result<()> {
        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        let mut file = session.create(&sftp_path).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::Write, path.to_path_buf())
        })?;
        file.write_all(data.as_ref()).await.map_err(|e| {
            io_error_to_fs(e, FsOperation::Write, path.to_path_buf())
        })?;
        file.close().await.map_err(|e| {
            io_error_to_fs(e, FsOperation::Write, path.to_path_buf())
        })?;
        Ok(())
    }

    pub(crate) async fn create_dir(&self, path: &Path) -> Result<()> {
        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        session.create_dir(&sftp_path).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::CreateDir, path.to_path_buf())
        })?;
        Ok(())
    }

    pub(crate) async fn remove(&self, path: &Path) -> Result<()> {
        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;

        // Try removing as a file first, then as a directory.
        match session.remove_file(&sftp_path).await {
            Ok(()) => Ok(()),
            Err(_) => session.remove_dir(&sftp_path).await.map_err(|e| {
                sftp_error_to_fs(e, FsOperation::Remove, path.to_path_buf())
            }),
        }
    }

    pub(crate) async fn rename(&self, src: &Path, dst: &Path) -> Result<()> {
        let src_sftp = self.to_sftp_path(src)?;
        let dst_sftp = self.to_sftp_path(dst)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        session.rename(&src_sftp, &dst_sftp).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::Rename, src.to_path_buf())
        })?;
        Ok(())
    }

    pub(crate) async fn copy(&self, src: &Path, dst: &Path) -> Result<()> {
        // SFTP has no native copy; read source then write to destination.
        let data = self.read(src, None).await?;
        self.write(dst, data).await
    }

    pub(crate) async fn read_link(&self, path: &Path) -> Result<PathBuf> {
        let sftp_path = self.to_sftp_path(path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        let target = session.read_link(&sftp_path).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::ReadLink, path.to_path_buf())
        })?;
        Ok(PathBuf::from(target))
    }

    pub(crate) async fn symlink(
        &self,
        target: &Path,
        link: &Path,
    ) -> Result<()> {
        let link_sftp = self.to_sftp_path(link)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        session
            .symlink(&link_sftp, target.to_string_lossy().as_ref())
            .await
            .map_err(|e| {
                sftp_error_to_fs(e, FsOperation::Symlink, link.to_path_buf())
            })?;
        Ok(())
    }
}

impl SftpFs {
    /// Recursively remove a path from the SFTP server.
    async fn remove_all_impl(&self, path: &Path) -> Result<()> {
        // Use boxed future to handle recursive async call.
        Box::pin(async {
            // lstat so that symlinks are removed as links, not followed.
            let meta = self.lstat_path(path).await?;

            if meta.is_dir {
                let entries = self.list_entries(path).await?;
                for (name, _) in &entries {
                    self.remove_all_impl(&path.join(name)).await?;
                }

                let sftp_path = self.to_sftp_path(path)?;
                let conn = self.connect().await?;
                let session = Self::session(&conn)?;
                session.remove_dir(&sftp_path).await.map_err(|e| {
                    sftp_error_to_fs(
                        e,
                        FsOperation::Remove,
                        path.to_path_buf(),
                    )
                })?;
            } else {
                self.remove(path).await?;
            }

            Ok::<_, FsError>(())
        })
        .await
    }

    /// Recursively copy a directory on the SFTP server.
    async fn copy_dir_all(&self, src: &Path, dst: &Path) -> Result<()> {
        // Use boxed future to handle recursive async call.
        Box::pin(async {
            self.create_dir(dst).await?;

            let entries = self.list_entries(src).await?;

            for (name, meta) in &entries {
                let src_entry = src.join(name);
                let dst_entry = dst.join(name);

                if meta.is_symlink {
                    // Recreate nested links as links; following them would
                    // copy the target's content or fail on a dangling link.
                    let target = self.read_link(&src_entry).await?;
                    self.symlink(&target, &dst_entry).await?;
                } else if meta.is_dir {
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
impl NodeFileSystem for SftpFs {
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

        // lstat the path to determine node kind without following symlinks.
        let meta = self.lstat_path(path).await?;
        let parent_id = self.cache.resolve_parent_id(path);

        let node = self.build_node(path, &meta, parent_id).await;
        let id = self.cache.cache_node(node);

        Ok(NodeId::new(id))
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

        // Resolve the target path relative to the symlink's parent.
        let symlink_dir = node.path().parent().unwrap_or(Path::new("/"));
        let target_path = if target.path().is_absolute() {
            target.path().to_path_buf()
        } else {
            symlink_dir.join(target.path())
        };

        // Resolve the target to a node.
        self.resolve_path(&target_path).await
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
        if self
            .cache
            .modify(*id.get(), |node| node.set_cached_hash(hash))
        {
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
        // lstat metadata; checking the local path would inspect the wrong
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
        for (name, meta) in entries {
            child_names.push(name.clone().into());

            let entry_path = dir_path.join(&name);
            let node = self
                .build_node(&entry_path, &meta, Some(*dir_id.get()))
                .await;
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
impl WritableFileSystem for SftpFs {
    async fn create_file(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<FileId<Self::Nid>> {
        let parent_node = self.get_node(parent.as_node_id())?;
        let file_path = parent_node.path().join(name);

        // Create the empty file on the server.
        let sftp_path = self.to_sftp_path(&file_path)?;
        let conn = self.connect().await?;
        let session = Self::session(&conn)?;
        session.create(&sftp_path).await.map_err(|e| {
            sftp_error_to_fs(e, FsOperation::CreateFile, file_path.clone())
        })?;

        // Stat and cache the new file.
        let meta = self.lstat_path(&file_path).await?;
        let node = self
            .build_node(&file_path, &meta, Some(*parent.get()))
            .await;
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

        // Create the directory on the SFTP server.
        self.create_dir(&dir_path).await?;

        // Stat and cache.
        let meta = self.lstat_path(&dir_path).await?;
        let node =
            self.build_node(&dir_path, &meta, Some(*parent.get())).await;
        let id = self.cache.cache_node(node);

        Ok(DirId::new(id))
    }

    async fn create_symlink(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
        target: &Path,
    ) -> Result<NodeId<Self::Nid>> {
        let parent_node = self.get_node(parent.as_node_id())?;
        let link_path = parent_node.path().join(name);

        // Create the symlink on the SFTP server.
        self.symlink(target, &link_path).await?;

        // Stat and cache the new symlink.
        let meta = self.lstat_path(&link_path).await?;
        let node = self
            .build_node(&link_path, &meta, Some(*parent.get()))
            .await;
        let id = self.cache.cache_node(node);

        Ok(NodeId::new(id))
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
        let meta = self.lstat_path(node.path()).await?;
        self.cache.modify(*id.get(), |node| node.set_metadata(meta));
        Ok(())
    }

    async fn write_stream_node(
        &self,
        id: FileId<Self::Nid>,
        mut chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
    ) -> Result<()> {
        let node = self.get_node(id.as_node_id())?;
        let path = node.path();

        // The upload holds the single session guard for its duration; the
        // block scopes it so the metadata refresh below can re-acquire it.
        // `create` truncates, so the stream replaces the whole content
        // like `write_node` does.
        {
            let sftp_path = self.to_sftp_path(path)?;
            let conn = self.connect().await?;
            let session = Self::session(&conn)?;
            let mut file = session.create(&sftp_path).await.map_err(|e| {
                sftp_error_to_fs(e, FsOperation::Write, path.to_path_buf())
            })?;
            // Write the chunks as they arrive, so the transfer never
            // accumulates the whole file in memory.
            let written = async {
                while let Some(chunk) = chunks.next().await {
                    let chunk = chunk?;
                    file.write_all(&chunk).await.map_err(|e| {
                        io_error_to_fs(
                            e,
                            FsOperation::Write,
                            path.to_path_buf(),
                        )
                    })?;
                }
                Ok::<_, FsError>(())
            }
            .await;
            // Close the handle and wait for the pending writes, whether
            // the stream ended cleanly or failed; the stream error wins
            // when both fail.
            let closed = file.close().await;
            written?;
            closed.map_err(|e| {
                io_error_to_fs(e, FsOperation::Write, path.to_path_buf())
            })?;
        }

        // Re-stat and refresh the cached node so subsequent scans observe
        // the written size and modification time (mirrors `write_node`).
        let meta = self.lstat_path(path).await?;
        self.cache.modify(*id.get(), |node| node.set_metadata(meta));
        Ok(())
    }

    async fn flush_node(&self, _id: FileId<Self::Nid>) -> Result<()> {
        // SFTP writes are streamed; no flush needed.
        Ok(())
    }

    async fn remove_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        let node = self.get_node(id)?;
        let path = node.path().to_path_buf();

        // Tombstone the node.
        self.cache.tombstone(*id.get());

        // Remove from the SFTP server.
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

        // Remove recursively from the SFTP server.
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

        // Rename on the SFTP server.
        self.rename(&old_path, &new_path).await?;

        // Update cache: remove old entries, insert new node.
        self.cache.rename_path(&old_path, &new_path, *id.get());

        Ok(())
    }

    async fn copy_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
        // Symlinks are always recreated as links; modes and timestamps are
        // not exposed by the SFTP attribute model we use, so the
        // corresponding options are no-ops here.
        _options: &CopyOptions,
    ) -> Result<NodeId<Self::Nid>> {
        let src_node = self.get_node(src)?;
        let dst_node = self.get_node(dst.as_node_id())?;
        let src_path = src_node.path();
        let dst_path = dst_node.path().join(src_node.name());

        // For directories, recurse. For symlinks, recreate the link with
        // its raw target so the copy stays a link. For files, read + write.
        if src_node.kind().is_directory() {
            self.copy_dir_all(src_path, &dst_path).await?;
        } else if let NodeKind::Symlink { target } = src_node.kind() {
            self.symlink(target.path(), &dst_path).await?;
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

        // Rename on the SFTP server.
        self.rename(&src_path, &dst_path).await?;

        // Tombstone the source and update cache.
        self.cache.tombstone(*src.get());
        self.cache.remove_path(&src_path);

        // Resolve the destination into the cache.
        self.resolve_path(&dst_path).await
    }
}

impl Clone for SftpFs {
    fn clone(&self) -> Self {
        Self {
            label: self.label.clone(),
            key: self.key.clone(),
            fs_id: self.fs_id,
            config: self.config.clone(),
            connection: tokio::sync::Mutex::new(None),
            cache: self.cache.clone(),
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    use std::{
        process::{Command, Stdio},
        sync::atomic::{AtomicUsize, Ordering},
    };

    use super::*;

    fn make_config() -> SftpConfig {
        SftpConfig {
            host: "sftp.example.com".into(),
            port: 22,
            username: "user".into(),
            password: Some("pass".into()),
            key_file: None,
            root_path: None,
        }
    }

    fn make_config_with_root(root: &str) -> SftpConfig {
        SftpConfig {
            host: "sftp.example.com".into(),
            port: 22,
            username: "user".into(),
            password: Some("pass".into()),
            key_file: None,
            root_path: Some(PathBuf::from(root)),
        }
    }

    /// Config pointing at a port that refuses connections immediately, so
    /// tests reach the failure path without a live server.
    fn unreachable_config() -> SftpConfig {
        SftpConfig {
            host: "127.0.0.1".into(),
            port: 1,
            username: "user".into(),
            password: Some("pass".into()),
            key_file: None,
            root_path: None,
        }
    }

    #[test]
    fn sftp_config_smoke() {
        let config = make_config();
        let fs = SftpFs::new("test-sftp", config);
        assert_eq!(fs.label(), "test-sftp");
    }

    #[test]
    fn sftpfs_id_is_deterministic() {
        let config = make_config();
        let fs1 = SftpFs::new("x", config.clone());
        let fs2 = SftpFs::new("y", config);
        assert_eq!(fs1.id(), fs2.id());
    }

    #[test]
    fn path_translation_no_root() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        // Without a root, normalized absolute paths are used as-is (SFTP
        // paths are absolute on the server).
        assert_eq!(
            fs.to_sftp_path(Path::new("/sub/file.txt")).unwrap(),
            "/sub/file.txt",
        );
        assert_eq!(
            fs.to_sftp_path(Path::new("/file.txt")).unwrap(),
            "/file.txt"
        );
        assert_eq!(fs.to_sftp_path(Path::new("/")).unwrap(), "/");
        assert_eq!(fs.to_sftp_path(Path::new("/a/../b")).unwrap(), "/b",);
        assert!(fs.to_sftp_path(Path::new("/a/../..")).is_err());
    }

    #[test]
    fn path_translation_with_root() {
        let config = make_config_with_root("/data");
        let fs = SftpFs::new("test", config);

        // The session has no working directory, so the remote path is the
        // root joined with the logical remainder.
        assert_eq!(
            fs.to_sftp_path(Path::new("/data/sub/file.txt")).unwrap(),
            "/data/sub/file.txt",
        );
        assert_eq!(
            fs.to_sftp_path(Path::new("/data/file.txt")).unwrap(),
            "/data/file.txt",
        );
        assert_eq!(fs.to_sftp_path(Path::new("/data")).unwrap(), "/data");
        assert_eq!(fs.to_sftp_path(Path::new("/")).unwrap(), "/data");

        // A sibling of the root is a logical path, not outside the root.
        assert_eq!(
            fs.to_sftp_path(Path::new("/datafoo/file.txt")).unwrap(),
            "/data/datafoo/file.txt",
        );
    }

    #[test]
    fn path_translation_under_root_is_prefixed() {
        // Regression test for issue #125: logical `/sub` must map to the
        // configured root, and a path outside the root must be rejected
        // rather than sent to the server unchanged.
        let fs = SftpFs::new("test", make_config_with_root("/data"));
        assert_eq!(fs.to_sftp_path(Path::new("/sub")).unwrap(), "/data/sub");
        assert_eq!(
            fs.to_sftp_path(Path::new("pub/file")).unwrap(),
            "/data/pub/file",
        );
        assert_eq!(
            fs.to_sftp_path(Path::new("/sub/../x")).unwrap(),
            "/data/x",
        );
        // A sibling of the root is not a child of it.
        assert_eq!(
            fs.to_sftp_path(Path::new("/datafoo/f.txt")).unwrap(),
            "/data/datafoo/f.txt",
        );
        // `..` must not escape the root.
        assert!(fs.to_sftp_path(Path::new("/sub/../../x")).is_err());
        assert!(fs.to_sftp_path(Path::new("/data/../../x")).is_err());
    }

    #[test]
    fn sftpfs_connection_error_returns_fs_error() {
        // Use a local address with an unlikely port to fail fast.
        let config = SftpConfig {
            host: "127.0.0.1".into(),
            port: 1, // Port 1 is typically refused immediately.
            username: "user".into(),
            password: Some("pass".into()),
            key_file: None,
            root_path: None,
        };
        let fs = SftpFs::new("test", config);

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

    /// Take the error out of a result whose `Ok` value isn't `Debug`.
    fn err_of<T>(result: Result<T>, msg: &str) -> FsError {
        match result {
            Err(e) => e,
            Ok(_) => panic!("{msg}"),
        }
    }

    #[test]
    fn sftpfs_read_stream_rejects_invalid_range_without_connecting() {
        // Streaming validates the range like `read` does, before a
        // connection is even attempted: an invalid range is a caller
        // error, not an I/O failure.
        let fs = SftpFs::new("test", unreachable_config());

        let rt = tokio::runtime::Runtime::new().unwrap();
        let streamed = err_of(
            rt.block_on(fs.read_stream(Path::new("/test.txt"), Some(5..5))),
            "inverted range must be rejected",
        );
        let read = err_of(
            rt.block_on(fs.read(Path::new("/test.txt"), Some(5..5))),
            "inverted range must be rejected",
        );
        match (streamed, read) {
            (
                FsError::InvalidArgument {
                    operation: op_stream,
                    path: path_stream,
                    message: msg_stream,
                },
                FsError::InvalidArgument {
                    operation: op_read,
                    path: path_read,
                    message: msg_read,
                },
            ) => {
                assert!(matches!(op_stream, FsOperation::Read));
                assert_eq!(op_stream, op_read);
                assert_eq!(path_stream, path_read);
                assert_eq!(msg_stream, msg_read);
            }
            _ => panic!("expected InvalidArgument from both reads"),
        }
    }

    #[test]
    fn sftpfs_read_stream_reports_connection_error() {
        // A connection failure surfaces from the call itself, before any
        // stream exists to carry it.
        let fs = SftpFs::new("test", unreachable_config());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.read_stream(Path::new("/test.txt"), None));
        assert!(matches!(result, Err(FsError::Io { .. })));
    }

    #[test]
    fn sftpfs_metadata_returns_error_when_no_server() {
        let config = SftpConfig {
            host: "127.0.0.1".into(),
            port: 1,
            username: "user".into(),
            password: Some("pass".into()),
            key_file: None,
            root_path: None,
        };
        let fs = SftpFs::new("test", config);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.metadata(Path::new("/some/path")));
        assert!(result.is_err());
    }

    #[test]
    fn sftpfs_cache_node_allocates_increasing_ids() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        let id1 = fs.cache.cache_node(Node::file(
            "a".into(),
            PathBuf::from("/a"),
            Metadata::file(1, Utc::now()),
        ));
        let id2 = fs.cache.cache_node(Node::file(
            "b".into(),
            PathBuf::from("/b"),
            Metadata::file(1, Utc::now()),
        ));
        let id3 = fs.cache.cache_node(Node::file(
            "c".into(),
            PathBuf::from("/c"),
            Metadata::file(1, Utc::now()),
        ));

        assert_eq!(id1, 1);
        assert_eq!(id2, 2);
        assert_eq!(id3, 3);
    }

    #[test]
    fn sftpfs_cache_node_returns_existing_id() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        let path = PathBuf::from("/test/file.txt");
        let node1 = Node::file(
            "file.txt".into(),
            path.clone(),
            Metadata::file(100, Utc::now()),
        );
        let id1 = fs.cache.cache_node(node1);

        // Caching the same path should return the same ID.
        let node2 = Node::file(
            "file.txt".into(),
            path.clone(),
            Metadata::file(200, Utc::now()),
        );
        let id2 = fs.cache.cache_node(node2);

        assert_eq!(id1, id2);
        // The original node data should be preserved (size should be 100).
        let cached_size = fs.cache.get(id1).unwrap().metadata().size;
        assert_eq!(cached_size, 100);
    }

    #[test]
    fn sftpfs_lookup_path_returns_none_for_missing() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        assert!(fs.cache.lookup_path(Path::new("/nonexistent")).is_none());
    }

    #[test]
    fn sftpfs_build_node_directory() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        let path = PathBuf::from("/data/mydir");
        let meta = Metadata::dir(Utc::now());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let node = rt.block_on(fs.build_node(&path, &meta, None));

        assert!(node.kind().is_directory());
        assert!(!node.kind().is_file());
        assert!(node.metadata().is_dir);
        assert_eq!(node.metadata().inode, None);
        assert_eq!(node.metadata().device_id, None);
    }

    #[test]
    fn sftpfs_build_node_file() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        let path = PathBuf::from("/data/file.txt");
        let meta = Metadata::file(42, Utc::now());
        let rt = tokio::runtime::Runtime::new().unwrap();
        let node = rt.block_on(fs.build_node(&path, &meta, None));

        assert!(node.kind().is_file());
        assert!(!node.kind().is_directory());
        assert_eq!(node.metadata().size, 42);
        assert_eq!(node.metadata().inode, None);
    }

    #[test]
    fn sftpfs_get_node_returns_stale_for_deleted() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        let path = PathBuf::from("/test/file.txt");
        let node = Node::file(
            "file.txt".into(),
            path.clone(),
            Metadata::file(100, Utc::now()),
        );
        let id = fs.cache.cache_node(node);

        // Tombstone the node.
        fs.cache.tombstone(id);

        let result = fs.get_node(NodeId::new(id));
        assert!(matches!(result, Err(FsError::StaleNode)));
    }

    #[test]
    fn sftpfs_set_node_hash_updates_cache() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        let path = PathBuf::from("/test/file.txt");
        let node = Node::file(
            "file.txt".into(),
            path.clone(),
            Metadata::file(100, Utc::now()),
        );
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
    fn sftpfs_read_dir_node_on_file_returns_wrong_kind() {
        let config = make_config();
        let fs = SftpFs::new("test", config);

        // A remote path that does not exist locally; the kind check must
        // rely on the node, not the local filesystem.
        let path = PathBuf::from("/remote-only/file.txt");
        assert!(!path.is_dir());
        let node = Node::file(
            "file.txt".into(),
            path.clone(),
            Metadata::file(100, Utc::now()),
        );
        let id = fs.cache.cache_node(node);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.read_dir_node(DirId::new(id)));

        match result {
            Err(FsError::WrongKind { expected, actual }) => {
                assert_eq!(expected, "directory");
                assert_eq!(actual, "file");
            }
            other => panic!("expected WrongKind, got {other:?}"),
        }
    }

    #[test]
    fn sftpfs_read_dir_node_on_dir_ignores_local_path() {
        // Regression test: the kind check must not consult the local
        // filesystem. A remote directory whose path does not exist locally
        // must pass the kind check and fail later at the connection step.
        let config = SftpConfig {
            host: "127.0.0.1".into(),
            port: 1, // Port 1 is typically refused immediately.
            username: "user".into(),
            password: Some("pass".into()),
            key_file: None,
            root_path: None,
        };
        let fs = SftpFs::new("test", config);

        let path = PathBuf::from("/remote-only/dir");
        assert!(!path.is_dir());
        let node =
            Node::directory("dir".into(), path, Metadata::dir(Utc::now()));
        let id = fs.cache.cache_node(node);

        let rt = tokio::runtime::Runtime::new().unwrap();
        let result = rt.block_on(fs.read_dir_node(DirId::new(id)));

        // The kind check passed; the failure comes from the missing server.
        match result {
            Err(FsError::WrongKind { .. }) => {
                panic!("local path check leaked into remote kind check")
            }
            Err(_) => {}
            Ok(_) => panic!("expected connection error"),
        }
    }

    #[test]
    fn sftp_config_debug_redacts_password() {
        let config = SftpConfig {
            host: "sftp.example.com".into(),
            port: 22,
            username: "user".into(),
            password: Some("xS3cR3tX".into()),
            key_file: None,
            root_path: None,
        };
        let debug = format!("{config:?}");
        assert!(debug.contains("sftp.example.com"));
        assert!(debug.contains("user"));
        assert!(debug.contains("REDACTED"));
        assert!(
            !debug.contains("xS3cR3tX"),
            "password should not appear in debug output"
        );
    }

    #[test]
    fn attrs_to_metadata_maps_kinds() {
        let mut dir = FileAttributes::default();
        dir.set_dir(true);
        dir.mtime = Some(0);
        let meta = attrs_to_metadata(&dir);
        assert!(meta.is_dir);
        assert!(!meta.is_symlink);

        let mut link = FileAttributes::default();
        link.set_symlink(true);
        link.size = Some(12);
        let meta = attrs_to_metadata(&link);
        assert!(meta.is_symlink);
        assert_eq!(meta.size, 12);

        let mut file = FileAttributes::default();
        file.set_regular(true);
        file.size = Some(7);
        let meta = attrs_to_metadata(&file);
        assert!(meta.is_file());
        assert_eq!(meta.size, 7);
    }

    #[test]
    fn default_identity_files_follow_openssh_order() {
        let dir = tempfile::tempdir().unwrap();
        temp_env::with_var("HOME", Some(dir.path()), || {
            let files = default_identity_files();
            // OpenSSH's try order, all under the home .ssh directory.
            let ssh_dir = dir.path().join(".ssh");
            assert_eq!(files[0], ssh_dir.join("id_ed25519"));
            assert_eq!(files[1], ssh_dir.join("id_ecdsa"));
            assert_eq!(files[2], ssh_dir.join("id_rsa"));
        });
    }

    #[test]
    fn local_username_reads_env() {
        #[cfg(unix)]
        temp_env::with_var("USER", Some("testuser"), || {
            assert_eq!(local_username().as_deref(), Some("testuser"))
        });
        #[cfg(windows)]
        temp_env::with_var("USERNAME", Some("testuser"), || {
            assert_eq!(local_username().as_deref(), Some("testuser"))
        });
    }

    #[test]
    fn local_username_empty_env_is_none() {
        #[cfg(unix)]
        temp_env::with_var("USER", Some(""), || {
            assert_eq!(local_username(), None)
        });
        #[cfg(windows)]
        temp_env::with_var("USERNAME", Some(""), || {
            assert_eq!(local_username(), None)
        });
    }

    /// A valid OpenSSH-ed25519 key blob (from the russh test suite).
    const ED25519_KEY: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIJdD7y3aLq454yWBdwLWbieU1ebz9/cu7/QEXn9OIeZJ";

    /// A different valid ed25519 key blob (from the russh test suite).
    const ED25519_KEY_2: &str =
        "AAAAC3NzaC1lZDI1NTE5AAAAIA6rWI3G2sz07DnfFlrouTcysQlj2P+jpNSOEWD9OJ3X";

    /// An OpenSSH host certificate signed by a throwaway CA, produced with
    /// `ssh-keygen -s`. Only its structure matters to the tests below.
    const ED25519_CERT: &str = concat!(
        "AAAAIHNzaC1lZDI1NTE5LWNlcnQtdjAxQG9wZW5zc2guY29tAAAAIJuaV",
        "uzgUgSgh5E7hWXJ3UhjpMWkn6yp1hcnhW/CPvmBAAAAIMmgHrmsaU/OzC",
        "gpFUcyjlMW5pUnuBKChVpoEJIkOfG1AAAAAAAAAAAAAAABAAAABnRlc3R",
        "pZAAAAA8AAAALZXhhbXBsZS5jb20AAAAAAAAAAP//////////AAAAAAAA",
        "AIIAAAAVcGVybWl0LVgxMS1mb3J3YXJkaW5nAAAAAAAAABdwZXJtaXQtY",
        "WdlbnQtZm9yd2FyZGluZwAAAAAAAAAWcGVybWl0LXBvcnQtZm9yd2FyZG",
        "luZwAAAAAAAAAKcGVybWl0LXB0eQAAAAAAAAAOcGVybWl0LXVzZXItcmM",
        "AAAAAAAAAAAAAADMAAAALc3NoLWVkMjU1MTkAAAAgbPjNkfzmoyCFHIjJ",
        "m2pHKQ39makJon7P+8LwWor/AakAAABTAAAAC3NzaC1lZDI1NTE5AAAAQ",
        "IRlXJSiByRCpYTbjCTJ9aZInHlv0VuKCJTNl46Ex1LdNwQ0jAkSFRzp/R",
        "F2FdVoWS0guVDZYa46Bv9vDyywKQU=",
    );

    /// A blob labelled with the OpenSSH 10.x post-quantum host key type
    /// `ssh-mldsa44-ed25519`, which `ssh-key` cannot represent (its
    /// algorithm parser rejects bare names without `@domain`).
    fn unparsable_key_blob() -> String {
        let label = b"ssh-mldsa44-ed25519";
        let mut blob = Vec::new();
        blob.extend_from_slice(&(label.len() as u32).to_be_bytes());
        blob.extend_from_slice(label);
        blob.extend_from_slice(&[0u8; 32]);
        STANDARD.encode(blob)
    }

    fn write_known_hosts(contents: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs_err::write(dir.path().join("known_hosts"), contents).unwrap();
        dir
    }

    /// Exercise the synchronous parser seam through a file-backed fixture.
    fn check_known_hosts_file(
        host: &str,
        port: u16,
        pub_key: &PublicKey,
        path: &Path,
    ) -> std::result::Result<bool, SshHandlerError> {
        let contents = fs_err::read_to_string(path).unwrap();
        check_known_hosts_contents(host, port, pub_key, path, &contents)
    }

    fn key(base64: &str) -> PublicKey {
        russh::keys::parse_public_key_base64(base64).unwrap()
    }

    #[test]
    fn known_hosts_lenient_accepts_valid_key_beside_unparsable() {
        let dir = write_known_hosts(&format!(
            "example.com ssh-mldsa44-ed25519 {}\nexample.com ssh-ed25519 \
             {ED25519_KEY}\n",
            unparsable_key_blob()
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_lenient_unknown_host_when_only_unparsable() {
        let dir = write_known_hosts(&format!(
            "example.com ssh-mldsa44-ed25519 {}\n",
            unparsable_key_blob()
        ));
        let path = dir.path().join("known_hosts");
        // The unparsable entry is skipped, so the host counts as unknown
        // rather than producing a parse error.
        assert!(
            !check_known_hosts_file(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_lenient_corrupt_line_does_not_break_other_hosts() {
        let dir = write_known_hosts(&format!(
            "other.com ssh-ed25519 not-base64!!\nexample.com ssh-ed25519 \
             {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_lenient_stale_entry_does_not_mask_match() {
        let dir = write_known_hosts(&format!(
            "example.com ssh-ed25519 {ED25519_KEY_2}\nexample.com \
             ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_lenient_reports_changed_key_with_line() {
        let dir = write_known_hosts(&format!(
            "example.com ssh-ed25519 {ED25519_KEY_2}\n"
        ));
        let path = dir.path().join("known_hosts");
        let err = check_known_hosts_file(
            "example.com",
            22,
            &key(ED25519_KEY),
            &path,
        )
        .unwrap_err();
        assert!(err.to_string().contains("key changed"));
        assert!(err.to_string().contains("line 1"));
    }

    #[test]
    fn known_hosts_lenient_matches_hashed_host() {
        // Hashed entry for `example.com` (vector from the russh test suite).
        let dir = write_known_hosts(
            "|1|O33ESRMWPVkMYIwJ1Uw+n877jTo=|nuuC5vEqXlEZ/8BXQR7m619W6Ak= \
             ssh-ed25519 \
             AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/\
             B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF\n",
        );
        let path = dir.path().join("known_hosts");
        let hashed_key = russh::keys::parse_public_key_base64(
            "AAAAC3NzaC1lZDI1NTE5AAAAILIG2T/\
             B0l0gaqj3puu510tu9N1OkQ4znY3LYuEm5zCF",
        )
        .unwrap();
        assert!(
            check_known_hosts_file("example.com", 22, &hashed_key, &path)
                .unwrap()
        );
    }

    #[test]
    fn known_hosts_lenient_scopes_entries_by_port() {
        let dir = write_known_hosts(&format!(
            "[example.com]:2222 ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "example.com",
                2222,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
        assert!(
            !check_known_hosts_file(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn known_hosts_lenient_missing_file_is_unknown_host() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("no-such-known_hosts");
        assert!(
            !check_known_hosts_path(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .await
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_revoked_key_refused_deside_matching_entry() {
        let dir = write_known_hosts(&format!(
            "example.com ssh-ed25519 {ED25519_KEY}\n@revoked example.com \
             ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        let err = check_known_hosts_file(
            "example.com",
            22,
            &key(ED25519_KEY),
            &path,
        )
        .unwrap_err();
        assert!(err.to_string().contains("revoked"));
        assert!(err.to_string().contains("line 2"));
    }

    #[test]
    fn known_hosts_revoked_wildcard_refuses_any_host() {
        let dir = write_known_hosts(&format!(
            "@revoked * ssh-ed25519 {ED25519_KEY}\nexample.com ssh-ed25519 \
             {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        let err = check_known_hosts_file(
            "anywhere.example.org",
            22,
            &key(ED25519_KEY),
            &path,
        )
        .unwrap_err();
        assert!(err.to_string().contains("revoked"));
    }

    #[test]
    fn known_hosts_revoked_other_key_still_accepts() {
        let dir = write_known_hosts(&format!(
            "@revoked example.com ssh-ed25519 {ED25519_KEY_2}\nexample.com \
             ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_revoked_other_host_does_not_refuse() {
        let dir = write_known_hosts(&format!(
            "@revoked other.com ssh-ed25519 {ED25519_KEY}\nexample.com \
             ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_matches_wildcard_pattern() {
        let dir = write_known_hosts(&format!(
            "*.example.com,!www.example.com ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "db.example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
        // A negated pattern excludes the host even though the wildcard
        // matches it.
        assert!(
            !check_known_hosts_file(
                "www.example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn known_hosts_wildcard_matches_port_and_single_label() {
        let dir = write_known_hosts(&format!(
            "[*.example.com]:2222 ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            check_known_hosts_file(
                "db.example.com",
                2222,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
        assert!(
            !check_known_hosts_file(
                "db.example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[test]
    fn match_pattern_wildcards_and_literal_backslash() {
        assert!(match_pattern("*", "example.com"));
        assert!(match_pattern("ex*.com", "example.com"));
        assert!(match_pattern("example.c?m", "example.com"));
        assert!(match_pattern("a*b*c", "axxbxxc"));
        // Host patterns are matched ASCII case-insensitively.
        assert!(match_pattern("EXAMPLE.CoM", "example.com"));
        assert!(match_pattern("example.com", "EXAMPLE.COM"));
        // A backslash is a literal character, not an escape.
        assert!(match_pattern("lit\\*.example", "lit\\abc.example"));
        assert!(match_pattern("lit\\*.example", "lit\\*.example"));
        assert!(!match_pattern("lit\\*.example", "lit*.example"));
        assert!(!match_pattern("*.com", "example.org"));
        assert!(!match_pattern("example.com", "example.com.au"));
        assert!(!match_pattern("a*b", "abx"));
    }

    #[test]
    fn known_hosts_cert_authority_line_is_not_a_host_match() {
        // A `@cert-authority` line holds a CA key, not a host key: it must
        // never accept a presented key on its own.
        let dir = write_known_hosts(&format!(
            "@cert-authority *.example.com ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        assert!(
            !check_known_hosts_file(
                "db.example.com",
                22,
                &key(ED25519_KEY),
                &path
            )
            .unwrap()
        );
    }

    #[tokio::test]
    async fn certificate_keys_are_refused() {
        // A certificate is only trusted through a `@cert-authority` line,
        // which we do not validate, so it must be refused rather than
        // matched against its inner public key.
        let handler = HostKeyHandler {
            host: "example.com".to_string(),
            port: 22,
        };
        let cert = russh::keys::Certificate::from_openssh(&format!(
            "ssh-ed25519-cert-v01@openssh.com {}\n",
            ED25519_CERT
        ))
        .unwrap();
        let err = handler
            .verify_key(&PublicKeyOrCertificate::Certificate(cert))
            .await
            .unwrap_err();
        assert!(err.to_string().contains("certificate"));
    }

    #[tokio::test(flavor = "current_thread")]
    async fn host_key_verification_yields_while_reading_known_hosts() {
        let home = tempfile::tempdir().unwrap();
        let ssh_dir = home.path().join(".ssh");
        fs_err::create_dir_all(&ssh_dir).unwrap();
        let mut contents = String::new();
        for _ in 0..2048 {
            contents.push_str(
                "# padding padding padding padding padding padding\n",
            );
        }
        contents.push_str(&format!("example.com ssh-ed25519 {ED25519_KEY}\n"));
        fs_err::write(ssh_dir.join("known_hosts"), contents).unwrap();
        let home_dir = home.path().display().to_string();

        temp_env::async_with_vars(
            [
                ("HOME", Some(home_dir.as_str())),
                (TEST_TRUST_ANCHOR_HOME_ENV, Some(home_dir.as_str())),
            ],
            async {
                let mut handler = HostKeyHandler {
                    host: "example.com".to_string(),
                    port: 22,
                };
                let presented = PublicKeyOrCertificate::from(key(ED25519_KEY));

                // A tight task queued before verification must get polled
                // while the known_hosts read awaits the blocking pool.
                let ticks = Arc::new(AtomicUsize::new(0));
                let ticks_task = Arc::clone(&ticks);
                let ticker = tokio::spawn(async move {
                    loop {
                        ticks_task.fetch_add(1, Ordering::SeqCst);
                        tokio::task::yield_now().await;
                    }
                });

                assert!(
                    SshHandler::check_server_key(&mut handler, &presented)
                        .await
                        .unwrap()
                );
                let observed = ticks.load(Ordering::SeqCst);
                ticker.abort();
                assert!(
                    observed > 0,
                    "other task made no progress while verifying host key"
                );
            },
        )
        .await;
    }

    /// Outcome of verifying a presented key against a known hosts fixture.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum FixtureOutcome {
        Accept,
        Unknown,
        Revoked,
        Changed,
    }

    impl FixtureOutcome {
        fn from_result(
            result: std::result::Result<bool, SshHandlerError>,
        ) -> Self {
            match result {
                Ok(true) => Self::Accept,
                Ok(false) => Self::Unknown,
                Err(err) => {
                    let message = err.to_string();
                    if message.contains("revoked") {
                        Self::Revoked
                    } else if message.contains("key changed") {
                        Self::Changed
                    } else {
                        panic!("unexpected known_hosts error: {message}")
                    }
                }
            }
        }

        fn parse(field: &str) -> Self {
            match field {
                "accept" => Self::Accept,
                "unknown" => Self::Unknown,
                "revoked" => Self::Revoked,
                "changed" => Self::Changed,
                other => panic!("unknown fixture outcome `{other}`"),
            }
        }

        /// Whether `ssh-keygen -F` reports the host as found.
        fn ssh_keygen_found(self) -> bool {
            !matches!(self, Self::Unknown)
        }
    }

    struct FixtureCase {
        fixture: String,
        host: String,
        port: u16,
        expected: FixtureOutcome,
    }

    fn fixture_dir() -> PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("fixtures")
            .join("known_hosts")
    }

    fn load_fixture_cases() -> Vec<FixtureCase> {
        let manifest =
            fs_err::read_to_string(fixture_dir().join("cases.tsv")).unwrap();
        manifest
            .lines()
            .map(str::trim_end)
            .filter(|line| !line.is_empty() && !line.starts_with('#'))
            .map(|line| {
                let fields: Vec<&str> = line.split('\t').collect();
                assert_eq!(fields.len(), 4, "malformed fixture case: {line}");
                FixtureCase {
                    fixture: fields[0].into(),
                    host: fields[1].into(),
                    port: fields[2].parse().unwrap(),
                    expected: FixtureOutcome::parse(fields[3]),
                }
            })
            .collect()
    }

    fn ssh_keygen_available() -> bool {
        Command::new("ssh-keygen")
            .arg("-?")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok()
    }

    #[test]
    fn known_hosts_malformed_hashed_entry_with_wildcard_never_matches() {
        let dir = write_known_hosts(&format!(
            "|1|bad|hash* ssh-ed25519 {ED25519_KEY}\n"
        ));
        let path = dir.path().join("known_hosts");
        for host in ["example.com", "anything.example.org", "|1|bad|hashX"] {
            assert!(
                !check_known_hosts_file(host, 22, &key(ED25519_KEY), &path)
                    .unwrap(),
                "malformed hashed entry matched host `{host}`"
            );
        }
    }

    #[test]
    fn known_hosts_fixtures_match_recorded_expectations() {
        let presented = key(ED25519_KEY);
        let dir = fixture_dir();
        let mut mismatches = Vec::new();
        for case in load_fixture_cases() {
            let path = dir.join(&case.fixture);
            let contents = fs_err::read_to_string(&path).unwrap();
            let outcome =
                FixtureOutcome::from_result(check_known_hosts_contents(
                    &case.host, case.port, &presented, &path, &contents,
                ));
            if outcome != case.expected {
                mismatches.push(format!(
                    "{} host {}:{}: expected {:?}, got {:?}",
                    case.fixture, case.host, case.port, case.expected, outcome
                ));
            }
        }
        assert!(
            mismatches.is_empty(),
            "known_hosts fixture mismatches:\n{}",
            mismatches.join("\n")
        );
    }

    #[test]
    fn known_hosts_fixtures_match_live_ssh_keygen() {
        if !ssh_keygen_available() {
            return;
        }
        let dir = fixture_dir();
        for case in load_fixture_cases() {
            let lookup = if case.port == 22 {
                case.host.clone()
            } else {
                format!("[{}]:{}", case.host, case.port)
            };
            let output = Command::new("ssh-keygen")
                .arg("-F")
                .arg(&lookup)
                .arg("-f")
                .arg(dir.join(&case.fixture))
                .output()
                .unwrap();
            let code = output.status.code();
            assert!(
                matches!(code, Some(0) | Some(1)),
                "ssh-keygen failed for {} host {lookup}: {}{}",
                case.fixture,
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
            assert_eq!(
                code == Some(0),
                case.expected.ssh_keygen_found(),
                "ssh-keygen -F {lookup} -f {}",
                case.fixture
            );
            if case.expected == FixtureOutcome::Revoked {
                assert!(
                    String::from_utf8_lossy(&output.stdout)
                        .contains("REVOKED"),
                    "ssh-keygen did not report REVOKED for {} host {lookup}",
                    case.fixture,
                );
            }
        }
    }

    #[cfg(unix)]
    fn passwd_home_for_current_uid() -> Option<PathBuf> {
        let uid = fs_err::metadata(".").ok()?.uid().to_string();
        let passwd = fs_err::read_to_string("/etc/passwd").ok()?;
        passwd.lines().find_map(|line| {
            let fields: Vec<&str> = line.split(':').collect();
            (fields.len() >= 7 && fields[2] == uid)
                .then(|| PathBuf::from(fields[5]))
        })
    }

    #[cfg(unix)]
    #[test]
    fn trust_anchor_home_ignores_home_env() {
        let Some(expected) = passwd_home_for_current_uid() else {
            // Without a passwd entry (e.g. macOS directory services), the
            // passwd lookup cannot be cross-checked here.
            return;
        };
        let fake_home = tempfile::tempdir().unwrap();
        temp_env::with_var("HOME", Some(fake_home.path()), || {
            assert_eq!(trust_anchor_home(), Some(expected));
        });
    }

    fn write_known_hosts_pair(
        known_hosts: Option<&str>,
        known_hosts2: Option<&str>,
    ) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        if let Some(contents) = known_hosts {
            fs_err::write(dir.path().join("known_hosts"), contents).unwrap();
        }
        if let Some(contents) = known_hosts2 {
            fs_err::write(dir.path().join("known_hosts2"), contents).unwrap();
        }
        dir
    }

    #[tokio::test]
    async fn known_hosts_dir_merges_known_hosts_and_known_hosts2() {
        let presented = key(ED25519_KEY);
        let accept = format!("example.com ssh-ed25519 {ED25519_KEY}\n");

        // An accepting entry only in known_hosts2 is still found.
        let dir = write_known_hosts_pair(None, Some(accept.as_str()));
        assert!(
            check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap()
        );

        // An accepting entry in either file accepts.
        let dir = write_known_hosts_pair(
            Some(accept.as_str()),
            Some(accept.as_str()),
        );
        assert!(
            check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap()
        );

        // Missing files are treated as unknown hosts.
        let dir = write_known_hosts_pair(None, None);
        assert!(
            !check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn known_hosts_dir_revocation_in_either_file_wins() {
        let presented = key(ED25519_KEY);
        let accept = format!("example.com ssh-ed25519 {ED25519_KEY}\n");
        let revoked =
            format!("@revoked example.com ssh-ed25519 {ED25519_KEY}\n");

        // Revoked in known_hosts2 overrides an accepting entry in known_hosts.
        let dir = write_known_hosts_pair(
            Some(accept.as_str()),
            Some(revoked.as_str()),
        );
        let err =
            check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap_err();
        assert!(err.to_string().contains("revoked"));

        // Revoked in known_hosts overrides an accepting entry in known_hosts2.
        let dir = write_known_hosts_pair(
            Some(revoked.as_str()),
            Some(accept.as_str()),
        );
        let err =
            check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap_err();
        assert!(err.to_string().contains("revoked"));
    }

    #[tokio::test]
    async fn known_hosts_dir_global_precedence() {
        let presented = key(ED25519_KEY);
        let accept = format!("example.com ssh-ed25519 {ED25519_KEY}\n");
        let changed = format!("example.com ssh-ed25519 {ED25519_KEY_2}\n");

        // An accepting entry beats a changed-key entry in the other file.
        let dir = write_known_hosts_pair(
            Some(changed.as_str()),
            Some(accept.as_str()),
        );
        assert!(
            check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap()
        );
        let dir = write_known_hosts_pair(
            Some(accept.as_str()),
            Some(changed.as_str()),
        );
        assert!(
            check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap()
        );

        // A changed key in known_hosts2 is reported when no file accepts.
        let dir = write_known_hosts_pair(
            Some("# no entry for this host\n"),
            Some(changed.as_str()),
        );
        let err =
            check_known_hosts_dir("example.com", 22, &presented, dir.path())
                .await
                .unwrap_err();
        assert!(err.to_string().contains("key changed"));
    }
}
