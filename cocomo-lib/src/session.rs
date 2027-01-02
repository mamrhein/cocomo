// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Session management for comparison, merge, and sync workspaces.
//!
//! A session captures everything needed to restore a workspace: the providers
//! (left, right, optionally center), their paths, and all comparison settings.
//! Sessions are serialized to TOML files (`.toml` extension) and can be shared
//! between users or cloned to create variant workspaces.
//!
//! # Architecture
//!
//! Serialization uses paths and provider schemes because they are
//! human-readable and portable. On load, paths are resolved to [`NodeId`]
//! values via
//! [`NodeFileSystem::resolve_path`](crate::fs::NodeFileSystem::resolve_path)
//! so active operations use the node-based API.
//!
//! The [`SessionConfig`] struct is the serializable form. The [`Session`]
//! struct is the runtime form that holds live provider references and resolved
//! node IDs.

use std::{
    fmt, io,
    path::{Path, PathBuf},
    sync::Arc,
};

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::{
    Result,
    atomic::{self, FilePermissions},
    config::{ConfigDirResult, ConfigPaths},
    error::FsOperation,
    fs::{CopyOptions, NodeFileSystem},
    identity::NodeId,
    text::{TextCompareSettings, WhitespaceMode},
};

/// Type alias for a type-erased node-based filesystem.
///
/// All current backends use `u64` for both filesystem and node IDs. This
/// alias enables trait objects so sessions can hold heterogeneous providers.
type AnyNodeFs = dyn NodeFileSystem<Nid = u64, FsId = u64>;

/// Type alias for a resolved node ID in a session.
type SessionNodeId = NodeId<u64>;

// ---------------------------------------------------------------------------
// Session types
// ---------------------------------------------------------------------------

/// The kind of workspace a session represents.
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum SessionType {
    /// Dashboard / session browser.
    Home,
    /// Two-way folder comparison.
    DirCompare,
    /// Three-way folder merge.
    DirMerge,
    /// Folder synchronization.
    DirSync,
    /// Two-way text diff.
    TextCompare,
    /// Three-way text merge.
    TextMerge,
    /// Single-file editor.
    TextEdit,
    /// Apply a patch file.
    TextPatch,
    /// Structured data (table) comparison.
    TableCompare,
    /// Binary comparison.
    HexCompare,
    /// Image comparison.
    PixCompare,
}

impl std::fmt::Display for SessionType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Home => write!(f, "Home"),
            Self::DirCompare => write!(f, "DirCompare"),
            Self::DirMerge => write!(f, "DirMerge"),
            Self::DirSync => write!(f, "DirSync"),
            Self::TextCompare => write!(f, "TextCompare"),
            Self::TextMerge => write!(f, "TextMerge"),
            Self::TextEdit => write!(f, "TextEdit"),
            Self::TextPatch => write!(f, "TextPatch"),
            Self::TableCompare => write!(f, "TableCompare"),
            Self::HexCompare => write!(f, "HexCompare"),
            Self::PixCompare => write!(f, "PixCompare"),
        }
    }
}

// ---------------------------------------------------------------------------
// Serializable provider reference
// ---------------------------------------------------------------------------

/// A serializable reference to a provider and a path within it.
///
/// Stored in session files. On load, this is resolved to a live provider
/// instance and a [`NodeId`] via the provider registry and
/// [`NodeFileSystem::resolve_path`](crate::fs::NodeFileSystem::resolve_path).
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ProviderRef {
    /// Provider scheme (e.g., `"file"`, `"s3"`, `"ftp"`).
    pub provider: String,
    /// Absolute path within the provider.
    pub path: PathBuf,
    /// Profile the credentials were resolved from, `None` when the
    /// endpoint resolved without one. Session files written before this
    /// key existed load as `None`, restoring through the pre-profile
    /// resolution chain.
    #[serde(default)]
    pub profile: Option<String>,
}

// ---------------------------------------------------------------------------
// Serializable session configuration
// ---------------------------------------------------------------------------

/// Serializable settings for a session. Written to `.toml` files.
///
/// This is the on-disk representation. To create a runtime [`Session`],
/// use [`Session::from_config`] after resolving providers and paths.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionConfig {
    /// Human-readable session name.
    pub name: String,
    /// Session kind.
    #[serde(rename = "type")]
    pub session_type: SessionType,
    /// Left provider and path.
    pub left: ProviderRef,
    /// Right provider and path.
    pub right: ProviderRef,
    /// Optional center provider and path (for 3-way operations).
    #[serde(default)]
    pub center: Option<ProviderRef>,
    /// Per-session settings.
    #[serde(default)]
    pub settings: SessionSettings,
}

/// Per-session comparison and display settings.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct SessionSettings {
    /// Compare file contents (not just metadata).
    #[serde(default = "default_true")]
    pub compare_files: bool,
    /// Compare directory structure.
    #[serde(default = "default_true")]
    pub compare_structure: bool,
    /// Name filter patterns (glob).
    #[serde(default)]
    pub name_filter: Vec<String>,
    /// Full filter editor rules: one glob pattern per entry, `!` prefix
    /// marks an exclude rule. Applied to the displayed rows together with
    /// the quick toolbar pattern.
    #[serde(default)]
    pub filter_rules: Vec<String>,
    /// Ignore whitespace differences in text comparison.
    #[serde(default)]
    pub ignore_whitespace: bool,
    /// Skip blank lines in text comparison.
    #[serde(default)]
    pub skip_blank_lines: bool,
    /// Skip comment lines in text comparison.
    #[serde(default)]
    pub skip_comments: bool,
    /// Show hidden (dot-prefixed) entries in the comparison view.
    #[serde(default = "default_true")]
    pub show_hidden: bool,
    /// Names of the shown `DirEntryStatus` bits (`same`, `equal`,
    /// `left_newer`, `right_newer`, `left_orphan`, `right_orphan`) so the
    /// TOML stays human-readable; see [`DirEntryStatus::bit_name`].
    #[serde(default = "default_all_statuses")]
    pub show_statuses: Vec<String>,
    /// Entry names marked as ignored by the user. Ignored entries stay
    /// visible in the comparison but are rendered neutral and excluded
    /// from synchronization planning.
    #[serde(default)]
    pub ignored: Vec<String>,
    /// Optional row color overrides for the comparison views.
    #[serde(default)]
    pub color_overrides: ColorOverrides,
    /// Resolve links to their final target before comparing them.
    /// `None` inherits the global default; see [`resolve_follow_links`].
    #[serde(default)]
    pub follow_links: Option<bool>,
    /// Copy symbolic links as symbolic links and preserve hard links in
    /// transfers (`cp -d`). `None` inherits the global default; see
    /// [`resolve_copy_options`].
    #[serde(default)]
    pub copy_preserve_links: Option<bool>,
    /// Preserve mode bits, ACLs, and extended attributes in transfers.
    /// `None` inherits the global default.
    #[serde(default)]
    pub copy_preserve_mode: Option<bool>,
    /// Preserve all available timestamps in transfers. `None` inherits the
    /// global default.
    #[serde(default)]
    pub copy_preserve_timestamps: Option<bool>,
    /// Filter by file type: `all`, `files`, `dirs`, or `symlinks`. Kept
    /// as a string so the TOML stays human-readable like
    /// [`show_statuses`](Self::show_statuses).
    #[serde(default = "default_file_type")]
    pub file_type: String,
    /// Hide operating-system metadata entries, see
    /// [`is_system_name`](crate::filter::is_system_name).
    #[serde(default)]
    pub ignore_system: bool,
    /// Only show entries whose size in bytes is at least this value.
    /// `None` leaves sizes unfiltered.
    #[serde(default)]
    pub size_min: Option<u64>,
    /// Only show entries whose size in bytes is below this value.
    /// `None` leaves sizes unfiltered.
    #[serde(default)]
    pub size_max: Option<u64>,
    /// Only show entries modified at or after this RFC 3339 timestamp.
    /// `None` leaves dates unfiltered.
    #[serde(default)]
    pub date_after: Option<String>,
    /// Only show entries modified before this RFC 3339 timestamp.
    /// `None` leaves dates unfiltered.
    #[serde(default)]
    pub date_before: Option<String>,
    /// Regular expression the file content must match to show the entry.
    /// `None` disables content filtering.
    #[serde(default)]
    pub content_filter: Option<String>,
}

impl Default for SessionSettings {
    fn default() -> Self {
        Self {
            compare_files: true,
            compare_structure: true,
            name_filter: Vec::new(),
            filter_rules: Vec::new(),
            ignore_whitespace: false,
            skip_blank_lines: false,
            skip_comments: false,
            show_hidden: true,
            show_statuses: default_all_statuses(),
            ignored: Vec::new(),
            color_overrides: ColorOverrides::default(),
            follow_links: None,
            copy_preserve_links: None,
            copy_preserve_mode: None,
            copy_preserve_timestamps: None,
            file_type: default_file_type(),
            ignore_system: false,
            size_min: None,
            size_max: None,
            date_after: None,
            date_before: None,
            content_filter: None,
        }
    }
}

/// Per-session row color overrides for the comparison views.
///
/// Colors are stored as `#rrggbb` hex strings so session files stay
/// human-readable; `None` keeps the theme-derived default. This is the
/// personalization hook of the UI spec (section 7.1): the views resolve
/// every semantic color role through these overrides before falling
/// back to the active theme.
#[derive(Clone, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub struct ColorOverrides {
    /// Text color for the newer side of an important content difference.
    #[serde(default)]
    pub important: Option<String>,
    /// Text color for the newer side of a minor difference.
    #[serde(default)]
    pub minor: Option<String>,
    /// Text color for orphan entries.
    #[serde(default)]
    pub orphan: Option<String>,
    /// Text color for the older side of a difference.
    #[serde(default)]
    pub other_side: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_file_type() -> String {
    "all".to_string()
}

/// Resolve the effective copy options for a session.
///
/// Explicit per-session settings win; entries left at `None` inherit the
/// `global` defaults (typically from [`crate::copy_defaults`]).
pub fn resolve_copy_options(
    settings: &SessionSettings,
    global: &CopyOptions,
) -> CopyOptions {
    CopyOptions {
        preserve_links: settings
            .copy_preserve_links
            .unwrap_or(global.preserve_links),
        preserve_mode: settings
            .copy_preserve_mode
            .unwrap_or(global.preserve_mode),
        preserve_timestamps: settings
            .copy_preserve_timestamps
            .unwrap_or(global.preserve_timestamps),
        // The transfer size guard stays a global setting for now; no
        // session overrides it yet.
        max_transfer_size: global.max_transfer_size,
    }
}

/// The show-all default of [`SessionSettings::show_statuses`]: every
/// status bit name, so a session file without the entry displays
/// everything.
fn default_all_statuses() -> Vec<String> {
    crate::compare::DirEntryStatus::all_bit_names()
        .map(str::to_string)
        .to_vec()
}

/// Resolve the effective "Follow links" comparison option for a session.
///
/// An explicit per-session setting wins; `None` inherits the `global`
/// default (typically from [`crate::compare_defaults`]).
pub fn resolve_follow_links(settings: &SessionSettings, global: bool) -> bool {
    settings.follow_links.unwrap_or(global)
}

impl SessionConfig {
    /// Serialize this config to a TOML string.
    pub fn to_toml(&self) -> Result<String> {
        toml::to_string_pretty(self).map_err(|e| crate::error::FsError::Io {
            operation: crate::error::FsOperation::Write,
            path: PathBuf::new(),
            message: format!("failed to serialize session: {e}"),
        })
    }

    /// Deserialize a session config from a TOML string.
    pub fn from_toml(toml_str: &str) -> Result<Self> {
        toml::from_str(toml_str).map_err(|e| crate::error::FsError::Io {
            operation: crate::error::FsOperation::Read,
            path: PathBuf::new(),
            message: format!("failed to parse session: {e}"),
        })
    }

    /// Serialize this config to a file.
    ///
    /// The write goes through a temp file and a rename, so an interrupted
    /// save leaves the previous session file intact, and the file is
    /// written owner-read/write only since it lists local paths.
    pub async fn save_to_file(&self, path: &Path) -> Result<()> {
        let content = self.to_toml()?;
        atomic::write_atomic_async(
            path,
            content.into_bytes(),
            FilePermissions::Private,
        )
        .await
        .map_err(|e| crate::error::FsError::Io {
            operation: crate::error::FsOperation::Write,
            path: path.to_path_buf(),
            message: format!("failed to write session file: {e}"),
        })
    }

    /// Load a session config from a file.
    pub async fn load_from_file(path: &Path) -> Result<Self> {
        let content =
            fs_err::tokio::read_to_string(path).await.map_err(|e| {
                crate::error::FsError::Io {
                    operation: crate::error::FsOperation::Read,
                    path: path.to_path_buf(),
                    message: format!("failed to read session file: {e}"),
                }
            })?;
        Self::from_toml(&content)
    }
}

// ---------------------------------------------------------------------------
// Session-file location and listing
// ---------------------------------------------------------------------------

/// Return the default directory for saved session files, `sessions` inside
/// [`ConfigPaths::config_dir`].
pub fn default_session_dir() -> ConfigDirResult<PathBuf> {
    Ok(ConfigPaths::platform_default()?.sessions_dir())
}

/// Create the session directory (and its parents) owner-only.
///
/// Saved sessions name local paths, so the directory must not be readable
/// by anyone else, regardless of the process umask.
pub async fn ensure_session_dir(dir: &Path) -> Result<()> {
    atomic::create_private_dir_async(dir).await.map_err(|e| {
        crate::error::wrap(e, FsOperation::CreateDir, dir.to_path_buf())
    })
}

/// List the saved session files (`.toml`) in the default session directory.
pub async fn list_saved_sessions() -> Result<Vec<PathBuf>> {
    let dir = default_session_dir()?;
    list_saved_sessions_in(&dir).await
}

/// List the saved session files (`.toml`) in `dir`, sorted by path.
///
/// A directory that does not exist yet simply means "no saved sessions"; any
/// other I/O failure is returned with path context.
pub async fn list_saved_sessions_in(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut entries = match fs_err::tokio::read_dir(dir).await {
        Ok(entries) => entries,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(e) => {
            return Err(crate::error::wrap(
                e,
                FsOperation::ReadDir,
                dir.to_path_buf(),
            ));
        }
    };

    let mut sessions = Vec::new();
    while let Some(entry) = entries.next_entry().await.map_err(|e| {
        crate::error::wrap(e, FsOperation::ReadDir, dir.to_path_buf())
    })? {
        let path = entry.path();
        if path.extension().is_some_and(|ext| ext == "toml") {
            sessions.push(path);
        }
    }
    sessions.sort();
    Ok(sessions)
}

/// Report whether the named session file (`.toml`) exists in the default
/// session directory.
pub async fn session_file_exists(name: &str) -> Result<bool> {
    let dir = default_session_dir()?;
    session_file_exists_in(&dir, name).await
}

/// Report whether the named session file (`{name}.toml`) exists in `dir`.
///
/// The name is sanitized with [`sanitize_session_file_name`] before probing,
/// so path traversal components cannot escape `dir`. A missing file — or a
/// directory that does not exist yet — simply means "not saved"; any other
/// I/O failure is returned with path context.
pub async fn session_file_exists_in(dir: &Path, name: &str) -> Result<bool> {
    let stem = sanitize_session_file_name(name);
    let path = dir.join(format!("{stem}.toml"));
    match fs_err::tokio::try_exists(&path).await {
        Ok(exists) => Ok(exists),
        // `try_exists` reports NotFound when a parent directory is
        // missing, which likewise means "not saved".
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(crate::error::wrap(e, FsOperation::Open, path)),
    }
}

/// Turn a session name into a safe file-name stem for `{stem}.toml` files.
///
/// Alphanumerics, `-`, and `_` are kept; every other character is replaced
/// with `_`. An empty name or the literal name `untitled` maps to
/// `"untitled"`. Both frontends derive session file names with this
/// function, so a session saved by one opens under the same file name in
/// the other.
pub fn sanitize_session_file_name(name: &str) -> String {
    if name == "untitled" || name.is_empty() {
        return "untitled".to_string();
    }
    name.chars()
        .map(|c| {
            if c.is_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect()
}

// ---------------------------------------------------------------------------
// Runtime session
// ---------------------------------------------------------------------------

/// A runtime session holding live provider references and resolved node IDs.
///
/// This is the in-memory representation used by the TUI/GUI. Created by
/// loading a [`SessionConfig`] and resolving providers + paths. The session
/// stores both the original paths (for display and serialization) and the
/// resolved node IDs (for efficient I/O).
pub struct Session {
    /// Unique session identifier.
    pub id: Uuid,
    /// Human-readable session name.
    pub name: String,
    /// Session kind.
    pub session_type: SessionType,
    /// Left provider instance.
    pub left_provider: Arc<AnyNodeFs>,
    /// Right provider instance.
    pub right_provider: Arc<AnyNodeFs>,
    /// Optional center provider (for 3-way operations).
    pub center_provider: Option<Arc<AnyNodeFs>>,
    /// Left path (for display and serialization).
    pub left_path: PathBuf,
    /// Right path (for display and serialization).
    pub right_path: PathBuf,
    /// Optional center path.
    pub center_path: Option<PathBuf>,
    /// Resolved left node ID. Valid as long as the node exists in the cache.
    pub left_node_id: Option<SessionNodeId>,
    /// Resolved right node ID.
    pub right_node_id: Option<SessionNodeId>,
    /// Optional resolved center node ID.
    pub center_node_id: Option<SessionNodeId>,
    /// Per-session settings.
    pub settings: SessionSettings,
    /// When this session was created.
    pub created_at: DateTime<Utc>,
    /// When this session was last modified.
    pub modified_at: DateTime<Utc>,
}

impl Session {
    /// Create a new session from resolved providers and paths.
    ///
    /// This constructor does not resolve paths; the caller must provide
    /// pre-resolved node IDs. Use [`Session::from_config_and_providers`]
    /// to create a session by resolving paths asynchronously.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        name: String,
        session_type: SessionType,
        left_provider: Arc<AnyNodeFs>,
        right_provider: Arc<AnyNodeFs>,
        center_provider: Option<Arc<AnyNodeFs>>,
        left_path: PathBuf,
        right_path: PathBuf,
        center_path: Option<PathBuf>,
        left_node_id: Option<SessionNodeId>,
        right_node_id: Option<SessionNodeId>,
        center_node_id: Option<SessionNodeId>,
        settings: SessionSettings,
    ) -> Self {
        let now = Utc::now();
        Self {
            id: Uuid::new_v4(),
            name,
            session_type,
            left_provider,
            right_provider,
            center_provider,
            left_path,
            right_path,
            center_path,
            left_node_id,
            right_node_id,
            center_node_id,
            settings,
            created_at: now,
            modified_at: now,
        }
    }

    /// Create a session from a config and live providers.
    ///
    /// Resolves paths to node IDs asynchronously. Returns an error if any
    /// path resolution fails.
    pub async fn from_config_and_providers(
        config: &SessionConfig,
        left_provider: Arc<AnyNodeFs>,
        right_provider: Arc<AnyNodeFs>,
        center_provider: Option<Arc<AnyNodeFs>>,
    ) -> Result<Self> {
        let left_node_id =
            left_provider.resolve_path(&config.left.path).await.ok();
        let right_node_id =
            right_provider.resolve_path(&config.right.path).await.ok();
        let center_node_id =
            if let (Some(cp), Some(cr)) = (&center_provider, &config.center) {
                cp.resolve_path(&cr.path).await.ok()
            } else {
                None
            };

        Ok(Self {
            id: Uuid::new_v4(),
            name: config.name.clone(),
            session_type: config.session_type,
            left_provider,
            right_provider,
            center_provider,
            left_path: config.left.path.clone(),
            right_path: config.right.path.clone(),
            center_path: config.center.as_ref().map(|c| c.path.clone()),
            left_node_id,
            right_node_id,
            center_node_id,
            settings: config.settings.clone(),
            created_at: Utc::now(),
            modified_at: Utc::now(),
        })
    }

    /// Convert this session back to a serializable config.
    ///
    /// The session only carries live providers, so no profile id is
    /// recorded here; frontends that resolved through a profile build
    /// their configs from [`Endpoint::to_provider_ref`] instead.
    pub fn to_config(&self) -> SessionConfig {
        SessionConfig {
            name: self.name.clone(),
            session_type: self.session_type,
            left: ProviderRef {
                provider: self.left_provider.label().to_string(),
                path: self.left_path.clone(),
                profile: None,
            },
            right: ProviderRef {
                provider: self.right_provider.label().to_string(),
                path: self.right_path.clone(),
                profile: None,
            },
            center: self.center_path.clone().map(|path| ProviderRef {
                provider: self
                    .center_provider
                    .as_ref()
                    .map(|p| p.label().to_string())
                    .unwrap_or_default(),
                path,
                profile: None,
            }),
            settings: self.settings.clone(),
        }
    }

    /// Save this session to a `.toml` file.
    pub async fn save(&self, path: &Path) -> Result<()> {
        self.to_config().save_to_file(path).await
    }

    /// Update the modified timestamp.
    pub fn touch(&mut self) {
        self.modified_at = Utc::now();
    }

    /// Clone this session with a new name and optionally swapped paths.
    pub fn clone_session(&self, new_name: String) -> Self {
        let mut cloned = self.clone();
        cloned.id = Uuid::new_v4();
        cloned.name = new_name;
        cloned.created_at = Utc::now();
        cloned.modified_at = cloned.created_at;
        cloned
    }

    /// Build [`TextCompareSettings`] from the session settings.
    pub fn text_compare_settings(&self) -> TextCompareSettings {
        TextCompareSettings {
            whitespace_mode: if self.settings.ignore_whitespace {
                WhitespaceMode::Insensitive
            } else {
                WhitespaceMode::Sensitive
            },
            ignore_blank_lines: self.settings.skip_blank_lines,
            ignore_comments: self.settings.skip_comments,
            ..TextCompareSettings::default()
        }
    }
}

impl Clone for Session {
    fn clone(&self) -> Self {
        Self {
            id: self.id,
            name: self.name.clone(),
            session_type: self.session_type,
            left_provider: self.left_provider.clone(),
            right_provider: self.right_provider.clone(),
            center_provider: self.center_provider.clone(),
            left_path: self.left_path.clone(),
            right_path: self.right_path.clone(),
            center_path: self.center_path.clone(),
            left_node_id: self.left_node_id,
            right_node_id: self.right_node_id,
            center_node_id: self.center_node_id,
            settings: self.settings.clone(),
            created_at: self.created_at,
            modified_at: self.modified_at,
        }
    }
}

impl fmt::Debug for Session {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Session")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("session_type", &self.session_type)
            .field("left_label", &self.left_provider.label())
            .field("right_label", &self.right_provider.label())
            .field(
                "center_label",
                &self.center_provider.as_ref().map(|p| p.label()),
            )
            .field("left_path", &self.left_path)
            .field("right_path", &self.right_path)
            .field("center_path", &self.center_path)
            .field("left_node_id", &self.left_node_id)
            .field("right_node_id", &self.right_node_id)
            .field("center_node_id", &self.center_node_id)
            .field("settings", &self.settings)
            .field("created_at", &self.created_at)
            .field("modified_at", &self.modified_at)
            .finish()
    }
}

// ---------------------------------------------------------------------------
// Session management
// ---------------------------------------------------------------------------

/// Manages a collection of sessions.
///
/// Provides persistence of recent sessions and session listing.
pub struct SessionManager {
    /// Directory where `.toml` session files are stored.
    session_dir: PathBuf,
    /// Currently loaded sessions.
    sessions: Vec<Session>,
}

impl SessionManager {
    /// Create a new session manager that stores sessions in the given
    /// directory.
    pub fn new(session_dir: PathBuf) -> Self {
        Self {
            session_dir,
            sessions: Vec::new(),
        }
    }

    /// Add a session to the manager.
    pub fn add_session(&mut self, session: Session) {
        self.sessions.push(session);
    }

    /// Return all managed sessions.
    pub fn sessions(&self) -> &[Session] {
        &self.sessions
    }

    /// Find a session by ID.
    pub fn get_session(&self, id: &Uuid) -> Option<&Session> {
        self.sessions.iter().find(|s| s.id == *id)
    }

    /// Find a mutable session by ID.
    pub fn get_session_mut(&mut self, id: &Uuid) -> Option<&mut Session> {
        self.sessions.iter_mut().find(|s| s.id == *id)
    }

    /// Remove a session by ID. Returns `true` if the session existed.
    pub fn remove_session(&mut self, id: &Uuid) -> bool {
        let before = self.sessions.len();
        self.sessions.retain(|s| s.id != *id);
        self.sessions.len() < before
    }

    /// Save a session to the session directory.
    pub async fn save_session(&self, session: &Session) -> Result<()> {
        let path = self.session_dir.join(format!("{}.toml", session.id));
        session.save(&path).await
    }

    /// List all `.toml` session files in the session directory.
    pub async fn list_session_files(&self) -> Result<Vec<PathBuf>> {
        let mut files = Vec::new();
        if !self.session_dir.exists() {
            return Ok(files);
        }

        let mut entries = fs_err::tokio::read_dir(&self.session_dir)
            .await
            .map_err(|e| crate::error::FsError::Io {
                operation: crate::error::FsOperation::ReadDir,
                path: self.session_dir.clone(),
                message: format!("failed to read session directory: {e}"),
            })?;

        while let Some(entry) = entries.next_entry().await.map_err(|e| {
            crate::error::FsError::Io {
                operation: crate::error::FsOperation::ReadDir,
                path: self.session_dir.clone(),
                message: format!("failed to read directory entry: {e}"),
            }
        })? {
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) == Some("toml") {
                files.push(path);
            }
        }

        Ok(files)
    }

    /// Load all session configs from the session directory.
    pub async fn load_all_configs(&self) -> Result<Vec<SessionConfig>> {
        let files = self.list_session_files().await?;
        let mut configs = Vec::new();
        for file in files {
            if let Ok(config) = SessionConfig::load_from_file(&file).await {
                configs.push(config);
            }
            // Silently skip corrupted session files.
        }
        Ok(configs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::compare::DirEntryStatus;

    #[test]
    fn session_type_display() {
        assert_eq!(format!("{}", SessionType::DirCompare), "DirCompare");
        assert_eq!(format!("{}", SessionType::TextMerge), "TextMerge");
        assert_eq!(format!("{}", SessionType::PixCompare), "PixCompare");
    }

    #[test]
    fn session_config_roundtrip() {
        let config = SessionConfig {
            name: "Test Session".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/home/user/left"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/home/user/right"),
                profile: None,
            },
            center: None,
            settings: SessionSettings::default(),
        };

        let toml_str = config.to_toml().unwrap();
        let loaded = SessionConfig::from_toml(&toml_str).unwrap();
        assert_eq!(config, loaded);
    }

    #[test]
    fn session_config_with_center() {
        let config = SessionConfig {
            name: "3-way merge".to_string(),
            session_type: SessionType::DirMerge,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/a"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/b"),
                profile: None,
            },
            center: Some(ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/c"),
                profile: None,
            }),
            settings: SessionSettings::default(),
        };

        let toml_str = config.to_toml().unwrap();
        let loaded = SessionConfig::from_toml(&toml_str).unwrap();
        assert_eq!(config, loaded);
        assert!(loaded.center.is_some());
    }

    #[test]
    fn provider_ref_round_trips_the_profile_id() {
        // Issue #146: a session saved from an endpoint resolved through
        // an explicit profile must carry the profile id, so restoring
        // re-resolves with the same credentials.
        let config = SessionConfig {
            name: "Profiled".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "ftp://host.example:21".to_string(),
                path: PathBuf::from("/pub"),
                profile: Some("work-ftp".to_string()),
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/home/user/pub"),
                profile: None,
            },
            center: None,
            settings: SessionSettings::default(),
        };

        let toml_str = config.to_toml().unwrap();
        assert!(toml_str.contains("profile = \"work-ftp\""));
        let loaded = SessionConfig::from_toml(&toml_str).unwrap();
        assert_eq!(config, loaded);
    }

    #[test]
    fn provider_ref_without_a_profile_loads_as_none() {
        // Session files written before the profile key existed must keep
        // loading, restoring through the pre-profile resolution chain.
        let toml_str = "name = \"Legacy\"\ntype = \
                        \"DirCompare\"\n[left]\nprovider = \
                        \"ftp://host.example\"\npath = \"/pub\"\n[right]\n\
                        provider = \"local\"\npath = \"/x\"\n";
        let loaded = SessionConfig::from_toml(toml_str).unwrap();
        assert_eq!(loaded.left.profile, None);
        assert_eq!(loaded.right.profile, None);
    }

    #[test]
    fn session_settings_default() {
        let settings = SessionSettings::default();
        assert!(settings.compare_files);
        assert!(settings.compare_structure);
        assert!(!settings.ignore_whitespace);
        assert!(settings.show_hidden);
        assert_eq!(
            settings.show_statuses,
            DirEntryStatus::all_bit_names().map(str::to_string).to_vec()
        );
        assert_eq!(settings.file_type, "all");
        assert!(!settings.ignore_system);
        assert_eq!(settings.size_min, None);
        assert_eq!(settings.size_max, None);
        assert_eq!(settings.date_after, None);
        assert_eq!(settings.date_before, None);
        assert_eq!(settings.content_filter, None);
    }

    #[test]
    fn session_settings_old_toml_loads_with_filter_defaults() {
        // Session files written before the filter fields existed must
        // keep loading; every new field falls back to its default.
        let toml_str = "\
name = \"Old\"
type = \"DirCompare\"

[left]
provider = \"local\"
path = \"/x\"

[right]
provider = \"local\"
path = \"/y\"
";
        let loaded = SessionConfig::from_toml(toml_str).unwrap();
        assert_eq!(loaded.settings.file_type, "all");
        assert!(!loaded.settings.ignore_system);
        assert_eq!(loaded.settings.size_min, None);
        assert_eq!(loaded.settings.size_max, None);
        assert_eq!(loaded.settings.date_after, None);
        assert_eq!(loaded.settings.date_before, None);
        assert_eq!(loaded.settings.content_filter, None);
    }

    #[test]
    fn session_settings_filter_round_trip() {
        let config = SessionConfig {
            name: "Filtered".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/x"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/y"),
                profile: None,
            },
            center: None,
            settings: SessionSettings {
                file_type: "files".to_string(),
                ignore_system: true,
                size_min: Some(1024),
                size_max: Some(1048576),
                date_after: Some("2026-01-01T00:00:00+00:00".to_string()),
                date_before: Some("2026-07-01T00:00:00+00:00".to_string()),
                content_filter: Some("TODO".to_string()),
                ..SessionSettings::default()
            },
        };

        let toml_str = config.to_toml().unwrap();
        assert!(toml_str.contains("file_type = \"files\""));
        assert!(toml_str.contains("ignore_system = true"));
        let loaded = SessionConfig::from_toml(&toml_str).unwrap();
        assert_eq!(loaded.settings, config.settings);
    }

    #[test]
    fn session_config_serialize_settings() {
        let config = SessionConfig {
            name: "Filtered".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/x"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/y"),
                profile: None,
            },
            center: None,
            settings: SessionSettings {
                name_filter: vec!["*.rs".to_string(), "*.toml".to_string()],
                ignore_whitespace: true,
                show_statuses: vec![
                    "left_newer".to_string(),
                    "right_newer".to_string(),
                ],
                ..SessionSettings::default()
            },
        };

        let toml_str = config.to_toml().unwrap();
        assert!(toml_str.contains("ignore_whitespace = true"));
        assert!(toml_str.contains("left_newer"));
        assert!(toml_str.contains("right_newer"));
    }

    #[test]
    fn copy_options_absent_in_toml_stay_none() {
        // Session files written before the copy options carry none of
        // the three keys; they must load as `None` (inherit the global
        // defaults), not as explicit booleans.
        let toml_str = "name = \"Legacy\"\ntype = \
                        \"DirCompare\"\n[left]\nprovider = \"local\"\npath = \
                        \"/x\"\n[right]\nprovider = \"local\"\npath = \
                        \"/y\"\n";
        let loaded = SessionConfig::from_toml(toml_str).unwrap();
        assert_eq!(loaded.settings.copy_preserve_links, None);
        assert_eq!(loaded.settings.copy_preserve_mode, None);
        assert_eq!(loaded.settings.copy_preserve_timestamps, None);
    }

    #[test]
    fn copy_options_round_trip_through_toml() {
        let config = SessionConfig {
            name: "CopyOpts".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/x"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/y"),
                profile: None,
            },
            center: None,
            settings: SessionSettings {
                copy_preserve_links: Some(false),
                copy_preserve_mode: Some(true),
                copy_preserve_timestamps: Some(false),
                ..SessionSettings::default()
            },
        };

        let toml_str = config.to_toml().unwrap();
        assert!(toml_str.contains("copy_preserve_links = false"));
        assert!(toml_str.contains("copy_preserve_mode = true"));
        assert!(toml_str.contains("copy_preserve_timestamps = false"));
        let loaded = SessionConfig::from_toml(&toml_str).unwrap();
        assert_eq!(config, loaded);
    }

    #[test]
    fn resolve_copy_options_overrides_win_and_none_inherits() {
        let global = CopyOptions {
            preserve_links: false,
            preserve_mode: true,
            preserve_timestamps: false,
            max_transfer_size: u64::MAX,
        };

        // No overrides: everything inherits the global defaults.
        let settings = SessionSettings::default();
        assert_eq!(resolve_copy_options(&settings, &global), global);

        // Explicit per-session values win over the global defaults.
        let settings = SessionSettings {
            copy_preserve_links: Some(true),
            copy_preserve_mode: Some(false),
            copy_preserve_timestamps: Some(true),
            ..SessionSettings::default()
        };
        assert_eq!(
            resolve_copy_options(&settings, &global),
            CopyOptions {
                preserve_links: true,
                preserve_mode: false,
                preserve_timestamps: true,
                // The size guard has no session override and inherits.
                max_transfer_size: u64::MAX,
            }
        );

        // A partial override: the unset entries still inherit.
        let settings = SessionSettings {
            copy_preserve_mode: Some(false),
            ..SessionSettings::default()
        };
        let resolved = resolve_copy_options(&settings, &global);
        assert!(!resolved.preserve_links, "unset entry inherits global");
        assert!(!resolved.preserve_mode, "explicit value wins");
        assert!(!resolved.preserve_timestamps, "unset entry inherits global");
    }

    #[test]
    fn follow_links_absent_in_toml_stays_none() {
        // Session files written before the Follow links option exists
        // carry the key nowhere; they must load as `None` (inherit the
        // global default), not as an explicit boolean.
        let toml_str = r#"
name = "Legacy"
type = "DirCompare"
[left]
provider = "local"
path = "/x"
[right]
provider = "local"
path = "/y"
"#;
        let loaded = SessionConfig::from_toml(toml_str).unwrap();
        assert_eq!(loaded.settings.follow_links, None);
    }

    #[test]
    fn follow_links_round_trip_through_toml() {
        let config = SessionConfig {
            name: "FollowLinks".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/x"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/y"),
                profile: None,
            },
            center: None,
            settings: SessionSettings {
                follow_links: Some(true),
                ..SessionSettings::default()
            },
        };

        let toml_str = config.to_toml().unwrap();
        assert!(toml_str.contains("follow_links = true"));
        let loaded = SessionConfig::from_toml(&toml_str).unwrap();
        assert_eq!(config, loaded);
    }

    #[test]
    fn resolve_follow_links_override_wins_and_none_inherits() {
        // Without an override the global default applies, both ways.
        let settings = SessionSettings::default();
        assert!(!resolve_follow_links(&settings, false));
        assert!(resolve_follow_links(&settings, true));

        // The explicit per-session value wins over the global default.
        let settings = SessionSettings {
            follow_links: Some(true),
            ..SessionSettings::default()
        };
        assert!(resolve_follow_links(&settings, false));
        let settings = SessionSettings {
            follow_links: Some(false),
            ..SessionSettings::default()
        };
        assert!(!resolve_follow_links(&settings, true));
    }

    #[test]
    fn show_statuses_round_trip() {
        let config = SessionConfig {
            name: "Masked".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/x"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/y"),
                profile: None,
            },
            center: None,
            settings: SessionSettings {
                show_hidden: false,
                show_statuses: vec![
                    "equal".to_string(),
                    "left_orphan".to_string(),
                ],
                ..SessionSettings::default()
            },
        };

        let loaded =
            SessionConfig::from_toml(&config.to_toml().unwrap()).unwrap();
        assert!(!loaded.settings.show_hidden);
        assert_eq!(
            loaded.settings.show_statuses,
            vec!["equal".to_string(), "left_orphan".to_string()]
        );
    }

    #[test]
    fn legacy_show_flags_deserialize_to_show_all() {
        // Pre-redesign session files carry `show_same`/`show_different`/
        // `show_orphans`; the unknown fields are ignored and the new ones
        // fall back to the show-all defaults.
        let toml_str = "name = \"Legacy\"\ntype = \
                        \"DirCompare\"\n[left]\nprovider = \"local\"\npath = \
                        \"/x\"\n[right]\nprovider = \"local\"\npath = \
                        \"/y\"\n[settings]\nshow_same = \
                        false\nshow_different = false\nshow_orphans = false\n";
        let loaded = SessionConfig::from_toml(toml_str).unwrap();
        assert!(loaded.settings.show_hidden);
        assert_eq!(
            loaded.settings.show_statuses,
            DirEntryStatus::all_bit_names().map(str::to_string).to_vec()
        );
    }

    #[test]
    fn provider_ref_equality() {
        let a = ProviderRef {
            provider: "local".to_string(),
            path: PathBuf::from("/a/b"),
            profile: None,
        };
        let b = ProviderRef {
            provider: "local".to_string(),
            path: PathBuf::from("/a/b"),
            profile: None,
        };
        let c = ProviderRef {
            provider: "s3".to_string(),
            path: PathBuf::from("/a/b"),
            profile: None,
        };
        // The profile is part of the reference: the same URL backed by
        // another profile is not the same reference (issue #146).
        let d = ProviderRef {
            provider: "local".to_string(),
            path: PathBuf::from("/a/b"),
            profile: Some("work".to_string()),
        };
        assert_eq!(a, b);
        assert_ne!(a, d);
        assert_ne!(a, c);
    }

    #[test]
    fn session_to_config_roundtrip() {
        use crate::local::LocalFs;

        let fs: Arc<AnyNodeFs> = Arc::new(LocalFs::new("local"));
        let session = Session::new(
            "Test".to_string(),
            SessionType::DirCompare,
            fs.clone(),
            fs.clone(),
            None,
            PathBuf::from("/left"),
            PathBuf::from("/right"),
            None,
            None,
            None,
            None,
            SessionSettings::default(),
        );

        let config = session.to_config();
        assert_eq!(config.name, "Test");
        assert_eq!(config.session_type, SessionType::DirCompare);
        assert_eq!(config.left.path, PathBuf::from("/left"));
    }

    #[test]
    fn session_clone_creates_new_id() {
        use crate::local::LocalFs;

        let fs: Arc<AnyNodeFs> = Arc::new(LocalFs::new("local"));
        let session = Session::new(
            "Original".to_string(),
            SessionType::DirCompare,
            fs.clone(),
            fs.clone(),
            None,
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            None,
            None,
            None,
            None,
            SessionSettings::default(),
        );

        let cloned = session.clone_session("Clone".to_string());
        assert_ne!(session.id, cloned.id);
        assert_eq!(cloned.name, "Clone");
        assert_eq!(session.name, "Original");
    }

    #[test]
    fn session_manager_add_and_get() {
        let mut mgr = SessionManager::new(PathBuf::from("/tmp/sessions"));
        let fs: Arc<AnyNodeFs> = Arc::new(crate::local::LocalFs::new("local"));
        let session = Session::new(
            "Test".to_string(),
            SessionType::DirCompare,
            fs.clone(),
            fs.clone(),
            None,
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            None,
            None,
            None,
            None,
            SessionSettings::default(),
        );
        let id = session.id;

        mgr.add_session(session);
        assert_eq!(mgr.sessions().len(), 1);
        assert!(mgr.get_session(&id).is_some());
    }

    #[test]
    fn session_manager_remove() {
        let mut mgr = SessionManager::new(PathBuf::from("/tmp/sessions"));
        let fs: Arc<AnyNodeFs> = Arc::new(crate::local::LocalFs::new("local"));
        let session = Session::new(
            "Test".to_string(),
            SessionType::DirCompare,
            fs.clone(),
            fs.clone(),
            None,
            PathBuf::from("/a"),
            PathBuf::from("/b"),
            None,
            None,
            None,
            None,
            SessionSettings::default(),
        );
        let id = session.id;

        mgr.add_session(session);
        assert!(mgr.remove_session(&id));
        assert!(!mgr.remove_session(&id));
        assert_eq!(mgr.sessions().len(), 0);
    }

    #[test]
    fn default_session_dir_ends_in_cocomo_sessions() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().display().to_string();
        temp_env::with_vars(
            [
                ("HOME", Some(base.as_str())),
                ("XDG_CONFIG_HOME", Some(base.as_str())),
                ("APPDATA", Some(base.as_str())),
            ],
            || {
                let dir = default_session_dir().unwrap();
                assert!(dir.is_absolute(), "not absolute: {dir:?}");
                assert!(
                    dir.ends_with("cocomo/sessions"),
                    "unexpected: {dir:?}"
                );
            },
        );
    }

    #[test]
    fn sanitize_session_file_name_replaces_unsafe_characters() {
        assert_eq!(sanitize_session_file_name("abc vs zyx"), "abc_vs_zyx");
        assert_eq!(sanitize_session_file_name("a/b:c*d?"), "a_b_c_d_");
        assert_eq!(sanitize_session_file_name("keep-able_1"), "keep-able_1");
        assert_eq!(sanitize_session_file_name(""), "untitled");
        assert_eq!(sanitize_session_file_name("untitled"), "untitled");
    }

    #[tokio::test]
    async fn list_saved_sessions_in_missing_dir_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        let sessions = list_saved_sessions_in(&missing).await.unwrap();
        assert!(sessions.is_empty());
    }

    #[tokio::test]
    async fn list_saved_sessions_in_returns_sorted_toml_files() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::tokio::write(dir.path().join("beta.toml"), "")
            .await
            .unwrap();
        fs_err::tokio::write(dir.path().join("alpha.toml"), "")
            .await
            .unwrap();
        // Non-session files are ignored.
        fs_err::tokio::write(dir.path().join("notes.txt"), "")
            .await
            .unwrap();

        let sessions = list_saved_sessions_in(dir.path()).await.unwrap();
        let names: Vec<_> = sessions
            .iter()
            .map(|p| p.file_name().unwrap().to_string_lossy().to_string())
            .collect();
        assert_eq!(names, vec!["alpha.toml", "beta.toml"]);
    }

    #[tokio::test]
    async fn session_file_exists_in_finds_saved_sessions() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::tokio::write(dir.path().join("demo.toml"), "")
            .await
            .unwrap();
        // A non-session file with the same stem does not count.
        fs_err::tokio::write(dir.path().join("other.txt"), "")
            .await
            .unwrap();

        assert!(session_file_exists_in(dir.path(), "demo").await.unwrap());
        assert!(!session_file_exists_in(dir.path(), "other").await.unwrap());
        assert!(!session_file_exists_in(dir.path(), "missing").await.unwrap());
    }

    #[tokio::test]
    async fn session_file_exists_in_missing_dir_is_false() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist");
        assert!(!session_file_exists_in(&missing, "demo").await.unwrap());
    }

    #[tokio::test]
    async fn session_file_exists_in_rejects_path_traversal() {
        let root = tempfile::tempdir().unwrap();
        let sessions = root.path().join("sessions");
        fs_err::tokio::create_dir(&sessions).await.unwrap();
        // A file outside the session directory must never be probed.
        fs_err::tokio::write(root.path().join("escape.toml"), "")
            .await
            .unwrap();
        assert!(
            !session_file_exists_in(&sessions, "../escape")
                .await
                .unwrap()
        );
        // The sanitized stem, with every traversal character replaced, is
        // found inside the session directory.
        let stem = sanitize_session_file_name("../escape");
        assert_eq!(stem, "___escape");
        fs_err::tokio::write(sessions.join(format!("{stem}.toml")), "")
            .await
            .unwrap();
        assert!(
            session_file_exists_in(&sessions, "../escape")
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn session_file_exists_in_sanitizes_path_separators() {
        let dir = tempfile::tempdir().unwrap();
        fs_err::tokio::write(dir.path().join("a_b.toml"), "")
            .await
            .unwrap();
        assert!(session_file_exists_in(dir.path(), "a/b").await.unwrap());
    }

    // -- Atomic write tests --

    /// A minimal session config, enough to serialize and reload.
    fn minimal_config() -> SessionConfig {
        SessionConfig {
            name: "demo".to_string(),
            session_type: SessionType::DirCompare,
            left: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/left"),
                profile: None,
            },
            right: ProviderRef {
                provider: "local".to_string(),
                path: PathBuf::from("/right"),
                profile: None,
            },
            center: None,
            settings: SessionSettings::default(),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_to_file_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.toml");

        minimal_config().save_to_file(&path).await.unwrap();

        // A saved session exposes local paths, so it must not be readable
        // by anyone else, regardless of the process umask.
        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn save_to_file_failure_leaves_previous_content() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.toml");
        minimal_config().save_to_file(&path).await.unwrap();
        let before = fs_err::read_to_string(&path).unwrap();

        // No temp file can be created in a directory that cannot be written
        // to, so the save fails before the target is touched.
        fs_err::set_permissions(
            dir.path(),
            std::fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        let result = minimal_config().save_to_file(&path).await;
        fs_err::set_permissions(
            dir.path(),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();

        assert!(result.is_err());
        assert_eq!(fs_err::read_to_string(&path).unwrap(), before);
        let leftovers: Vec<_> = fs_err::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name() != std::ffi::OsStr::new("demo.toml"))
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn ensure_session_dir_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");

        ensure_session_dir(&sessions).await.unwrap();

        assert!(sessions.is_dir());
        // Saved sessions name local paths, so the directory created for them
        // must be owner-only, regardless of the process umask.
        let mode =
            fs_err::metadata(&sessions).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
