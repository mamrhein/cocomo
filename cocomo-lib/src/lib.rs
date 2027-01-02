// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! cocomo_lib — Unified async filesystem library for file/folder comparison,
//! copying, and moving.
//!
//! # Architecture
//!
//! All filesystem I/O is async behind the [`NodeFileSystem`] and
//! [`WritableFileSystem`] traits. Built-in
//! providers include [`LocalFs`] for the local filesystem, [`FtpFs`] for
//! FTP/FTPS, [`SftpFs`] for SFTP, and the read-only [`ZipFs`] for ZIP
//! archives. Front-ends (TUI, GUI, CLI) await on the same abstractions,
//! keeping the library as the single source of business logic.
//!
//! S3 and WebDAV have no backend yet, so their schemes and profile types
//! resolve to [`ProviderError::Unimplemented`] instead of a provider; that
//! keeps any endpoint from reaching a stub whose every method would panic.
//!
//! # Key modules
//!
//! - [`fs`] — Core node-based filesystem traits and related types.
//! - [`identity`] — Opaque identifiers for filesystems and nodes.
//! - [`node`] — Filesystem node model, classification, and symlink targets.
//! - `node_cache` — Shared atomic node ID cache used by all providers.
//! - [`local`] — [`LocalFs`], the local filesystem provider.
//! - [`ftp`] — [`FtpFs`], the FTP/FTPS provider.
//! - [`sftp`] — [`SftpFs`], the SFTP (SSH file transfer) provider.
//! - [`zip`] — [`ZipFs`], the read-only ZIP archive provider.
//! - [`provider`] — [`Provider`] enum and [`ProviderKey`] for unified access
//!   to all backends.
//! - [`resolver`] — Shared endpoint resolution: turns frontend path/URL
//!   arguments into live [`Provider`] instances.
//! - [`hash`] — Content hashing (blake3) and LRU [`ContentCache`].
//! - [`scan`] — Directory scanning that produces a tree of [`ScanEntry`]
//!   nodes.
//! - [`compare`] — Directory comparison engine that merges two scanned trees.
//! - [`filter`] — Name, display, and content filters for comparison results.
//! - [`text`] — Line-based text comparison engine.
#![cfg_attr(
    any(test, feature = "test-support"),
    doc = "- [`mockfs`] — [`MockFs`], an in-memory node-based filesystem \
           double\n  for tests."
)]
//! - [`mutation`] — Endpoint-level mutation helpers (touch, rename, exchange,
//!   folder creation) shared by the frontends.
//! - [`patch`] — Unified diff generation and patch application.
//! - [`grammar`] — Syntax-aware grammar rules for smart diffing.
//! - [`format`] — File format registry and format-specific settings.
//! - [`human`] — Human-readable size and date formatting shared by the
//!   frontends.
//! - [`error`] — Structured [`FsError`] with operation context.
//! - [`meta`] — [`Metadata`] for files and directories.
//! - [`file`] — [`FsFile`] trait for opened file handles.
//! - [`profile`] — Connection profiles with encrypted secrets.
//! - [`secrets`] — Password-safe credential lookup and interactive entry.
//! - [`session`] — Session management for workspaces.
//! - [`snapshot`] — Point-in-time snapshots of directory trees.
//! - `stream` — Lazy, bounded async-read-to-stream helper shared by the
//!   providers.
//! - [`url`] — Credential-free remote-filesystem URL parsing.
//! - [`workspace`] — Window workspace persistence (`workspace.json`), shared
//!   by the frontends.

#![forbid(unsafe_code)]

mod atomic;
pub mod compare;
pub mod config;
pub mod error;
pub mod file;
pub mod filter;
pub mod format;
pub mod fs;
pub mod ftp;
pub mod grammar;
pub mod hash;
pub mod human;
pub mod identity;
pub mod local;
pub mod merge;
pub mod meta;
#[cfg(any(test, feature = "test-support"))]
pub mod mockfs;
pub mod mutation;
pub mod node;
mod node_cache;
pub mod patch;
pub mod profile;
pub mod provider;
#[cfg(test)]
mod read_contract;
mod remote_path;
pub mod report;
pub mod resolver;
pub mod scan;
pub mod secrets;
pub mod session;
pub mod sftp;
pub mod snapshot;
mod stream;
pub mod sync;
#[cfg(test)]
mod test_support;
pub mod text;
pub mod transfer;
pub mod url;
pub mod workspace;
pub mod zip;

// Re-exports for convenience.
pub use atomic::{
    FilePermissions, create_private_dir, create_private_dir_async,
    write_file_atomic,
};
pub use compare::{
    CompareConfig, DirComparison, DirEntry, DirEntryStatus, EntryInfo,
    StatusColor, SummaryBucket, compare_content_pair_node,
    compare_directories_node, compare_directories_pair_node,
};
pub use config::{
    ConfigDirError, ConfigDirResult, ConfigPaths, FallbackKind,
    PlatformDirUnavailable, ResolvedConfigDir, config_dir, resolve_config_dir,
};
pub use error::{FsError, FsOperation, Result};
pub use file::FsFile;
pub use format::{
    FileFormat, FormatRegistry, FormatSettings, FormatType, LineEnding,
    TableParser, TextEncoding,
};
pub use fs::{CopyOptions, NodeFileSystem, OpenMode, WritableFileSystem};
pub use ftp::{FtpConfig, FtpDirId, FtpFileId, FtpFs, FtpNodeId};
pub use grammar::{Grammar, GrammarRule, Importance};
pub use hash::{
    ContentCache, ContentCacheConfig, ContentId, hash_and_cache_node,
    hash_bytes, hash_file_node,
};
pub use human::{
    ParseSizeError, format_date, format_size, parse_size, sanitize_name,
};
pub use identity::{DirId, FileId, FileSystemId, NodeId};
pub use local::LocalFs;
pub use merge::{MergeKind, MergeResult, MergeSection, merge_texts};
pub use meta::Metadata;
#[cfg(any(test, feature = "test-support"))]
pub use mockfs::{MockFile, MockFs, MockWritableFile};
pub use mutation::{
    create_folder, create_folder_named, exchange, rename, touch,
};
pub use node::{Node, NodeKind, SymlinkTarget, UserPermissions};
pub use patch::{
    PatchError, PatchResult, apply_patch, generate_unified_diff,
    generate_unified_diff_with_settings,
};
pub use profile::{
    EncryptedSecrets, FieldKind, FieldSpec, KINDS, PlainProfile, PlainSecrets,
    Profile, ProfileError, ProfileStore, ProviderType, SecretState,
    StoredProfile, compare_defaults, compare_defaults_at, copy_defaults,
    copy_defaults_at, default_config_path, default_master_key,
    default_store_path, fields_for, has_secret, master_key, profile_summary,
    set_compare_defaults, set_compare_defaults_at, set_copy_defaults,
    set_copy_defaults_at,
};
pub use provider::{Credentials, Provider, ProviderError, ProviderKey};
pub use report::entry_to_json;
pub use resolver::{
    Endpoint, EndpointIdentity, EndpointPair, LocalEndpoints,
    ResolvedEndpoint, ResolverError, endpoint_identity, endpoint_pair_with,
    provider_path, resolve_endpoint, resolve_endpoint_pair, resolve_provider,
    resolve_provider_with_paths,
};
pub use scan::{
    ScanConfig, ScanEntry, ScanResult, ScanWarning, resolve_final_target,
    scan_directory_node,
};
pub use secrets::{NullPrompter, Prompter, Secrets, TtyPrompter};
pub use session::{
    ColorOverrides, ProviderRef, Session, SessionConfig, SessionManager,
    SessionSettings, SessionType, default_session_dir, ensure_session_dir,
    list_saved_sessions, list_saved_sessions_in, resolve_copy_options,
    resolve_follow_links, sanitize_session_file_name, session_file_exists,
    session_file_exists_in,
};
pub use sftp::{SftpConfig, SftpDirId, SftpFileId, SftpFs, SftpNodeId};
pub use snapshot::{
    ProviderId, Snapshot, SnapshotEntry, SnapshotEntryStatus, SnapshotManager,
    capture_snapshot_node, default_snapshot_dir, entry_matches_node,
};
pub use sync::{
    NameConflict, SyncOperation, SyncResult, SyncRules, plan_sync,
    plan_sync_pair, sync_directories, sync_directories_pair,
};
pub use text::{
    AlignmentMode, LineInfo, MergedDiffRow, MergedRowStatus,
    TextCompareSettings, TextContentEdit, TextDiff, TextDifference, TextOp,
    TextSide, Token, WhitespaceMode, apply_text_op, compare_texts,
    lines_equal, write_content,
};
// Re-exported so callers can build cancellation tokens without depending
// on `tokio-util` directly.
pub use tokio_util::sync::CancellationToken;
pub use transfer::{
    FsPair, TransferAction, TransferFailure, TransferItem, TransferResult,
    execute_transfers, plan_transfers,
};
pub use url::{Url, UrlError};
pub use zip::{ZipDirId, ZipFile, ZipFileId, ZipFs, ZipNodeId};
