// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Workspace persistence: the set of open windows and their tabs.
//!
//! A workspace is the serializable shape of a whole application run: every
//! window's open tabs (as [`SessionConfig`]s) plus which tab was active.
//! It is written to the config directory on quit and read back at launch,
//! so both frontends can save and restore the same
//! `workspace.json` (spec section 8, "workspace, persistence").

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

// Re-exported so callers that already reach for `workspace::config_dir`
// keep working; the canonical home of the helper is `crate::config`.
pub use crate::config::{ConfigDirError, config_dir};
use crate::{
    SessionConfig,
    atomic::{self, FilePermissions},
    error::{self, FsError, FsOperation},
};

/// Schema version of the workspace file, so a future format change can
/// migrate or discard old files instead of failing to parse them.
pub const WORKSPACE_VERSION: u8 = 1;

/// The full set of open windows, as persisted to disk.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct Workspace {
    /// File format version.
    pub version: u8,
    /// One entry per open window, in window-creation order.
    pub windows: Vec<WindowWorkspace>,
}

impl Workspace {
    /// An empty workspace at the current schema version.
    pub fn new() -> Self {
        Self {
            version: WORKSPACE_VERSION,
            windows: Vec::new(),
        }
    }

    /// Whether the workspace holds no tabs in any window.
    pub fn is_empty(&self) -> bool {
        self.windows.iter().all(|w| w.tabs.is_empty())
    }

    /// Total number of tabs across all windows.
    pub fn tab_count(&self) -> usize {
        self.windows.iter().map(|w| w.tabs.len()).sum()
    }
}

impl Default for Workspace {
    fn default() -> Self {
        Self::new()
    }
}

/// One window's tabs, as persisted to disk.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub struct WindowWorkspace {
    /// The window's open tabs, in tab-bar order.
    pub tabs: Vec<SessionConfig>,
    /// Index of the active tab when the workspace was written.
    pub active_index: usize,
}

impl WindowWorkspace {
    /// A window snapshot with the given tabs and active index.
    pub fn new(tabs: Vec<SessionConfig>, active_index: usize) -> Self {
        Self { tabs, active_index }
    }
}

/// Path of the workspace file, `workspace.json` inside
/// [`crate::config::ConfigPaths::config_dir`].
pub fn workspace_path() -> Result<PathBuf, ConfigDirError> {
    Ok(crate::config::ConfigPaths::platform_default()?.workspace_path())
}

/// Load the persisted workspace, if any.
///
/// A missing, unreadable, unparseable, or version-mismatched file yields
/// `Ok(None)`: a broken workspace must never prevent the app from starting.
/// Resolving the configuration directory can still fail, which callers
/// must handle instead of falling back to a working-directory path.
pub fn load_workspace() -> crate::Result<Option<Workspace>> {
    Ok(load_workspace_from(&workspace_path()?))
}

/// Load the workspace persisted at `path`, applying the same tolerance as
/// [`load_workspace`].
pub fn load_workspace_from(path: &Path) -> Option<Workspace> {
    let text = fs_err::read_to_string(path).ok()?;
    let workspace: Workspace = serde_json::from_str(&text).ok()?;
    (workspace.version == WORKSPACE_VERSION).then_some(workspace)
}

/// Persist `workspace` to disk, creating the config directory as needed.
///
/// An empty workspace is never written: the last non-empty state stays on
/// disk, so closing every tab does not erase a restorable workspace.
pub fn save_workspace(workspace: &Workspace) -> crate::Result<()> {
    save_workspace_to(workspace, &workspace_path()?)
}

/// Persist `workspace` at `path`, applying the same rules as
/// [`save_workspace`].
pub fn save_workspace_to(
    workspace: &Workspace,
    path: &Path,
) -> crate::Result<()> {
    if workspace.is_empty() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        atomic::create_private_dir(parent).map_err(|e| {
            error::wrap(e, FsOperation::CreateDir, parent.to_path_buf())
        })?;
    }
    let text = serde_json::to_string_pretty(workspace).map_err(|e| {
        FsError::InvalidArgument {
            operation: FsOperation::Write,
            path: path.to_path_buf(),
            message: format!("failed to serialize the workspace: {e}"),
        }
    })?;
    // Through a temp file and a rename, so an interrupted save leaves the
    // previous workspace intact, and owner-read/write only since the file
    // lists local paths.
    atomic::write_atomic(path, text.as_bytes(), FilePermissions::Private)
        .map_err(|e| error::wrap(e, FsOperation::Write, path.to_path_buf()))
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::{ProviderRef, SessionSettings, SessionType};

    /// Every default path the library derives for its own state must share
    /// one base directory, be absolute, never contain a literal `~`
    /// component (which `PathBuf::join` would not expand but treat as a
    /// directory named `~`), and never resolve to the relative `.cocomo` or
    /// a path under the current working directory.
    fn assert_default_paths_share_one_base() {
        let cwd = std::env::current_dir().unwrap();
        let paths = [
            crate::profile::default_store_path().unwrap(),
            workspace_path().unwrap(),
            crate::session::default_session_dir().unwrap(),
        ];
        let base = config_dir().unwrap();
        for path in &paths {
            assert!(
                path.starts_with(&base),
                "{} (base {}) does not derive from the shared config dir",
                path.display(),
                base.display(),
            );
            assert!(path.is_absolute(), "{} is not absolute", path.display());
            assert_ne!(
                path.as_path(),
                Path::new(".cocomo"),
                "fallback must not be the CWD-relative `.cocomo`",
            );
            assert!(
                !path.starts_with(&cwd),
                "{} resides under the current working directory {}",
                path.display(),
                cwd.display(),
            );
            assert!(
                !path.components().any(|c| c.as_os_str() == "~"),
                "{} contains a literal `~` component",
                path.display(),
            );
        }
    }

    #[test]
    fn default_paths_share_the_platform_config_dir() {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().display().to_string();
        temp_env::with_vars(
            [
                ("HOME", Some(base.as_str())),
                ("XDG_CONFIG_HOME", Some(base.as_str())),
                ("APPDATA", Some(base.as_str())),
            ],
            assert_default_paths_share_one_base,
        );
    }

    #[test]
    fn default_paths_stay_absolute_without_a_platform_config_dir() {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().display().to_string();
        let env: [(&str, Option<&str>); 4] = [
            ("HOME", Some(home_str.as_str())),
            ("XDG_CONFIG_HOME", None),
            ("APPDATA", None),
            ("USERPROFILE", None),
        ];
        temp_env::with_vars(env, assert_default_paths_share_one_base);
    }

    fn config_named(name: &str) -> SessionConfig {
        SessionConfig {
            name: name.to_string(),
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

    #[test]
    fn workspace_round_trips_through_json() {
        let workspace = Workspace {
            version: WORKSPACE_VERSION,
            windows: vec![
                WindowWorkspace::new(
                    vec![config_named("alpha"), config_named("beta")],
                    1,
                ),
                WindowWorkspace::new(vec![config_named("gamma")], 0),
            ],
        };
        let text = serde_json::to_string(&workspace).unwrap();
        let back: Workspace = serde_json::from_str(&text).unwrap();
        assert_eq!(back.version, WORKSPACE_VERSION);
        assert_eq!(back.tab_count(), 3);
        assert_eq!(back.windows[0].active_index, 1);
        assert_eq!(back.windows[1].tabs[0].name, "gamma");
    }

    #[test]
    fn empty_workspace_reports_no_tabs() {
        let mut workspace = Workspace::new();
        assert!(workspace.is_empty());
        workspace.windows.push(WindowWorkspace::new(Vec::new(), 0));
        assert!(workspace.is_empty());
        workspace
            .windows
            .push(WindowWorkspace::new(vec![config_named("alpha")], 0));
        assert!(!workspace.is_empty());
    }

    #[test]
    fn workspace_round_trips_through_disk() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested").join("workspace.json");
        let workspace = Workspace {
            version: WORKSPACE_VERSION,
            windows: vec![WindowWorkspace::new(
                vec![config_named("alpha")],
                0,
            )],
        };
        save_workspace_to(&workspace, &path).unwrap();
        let back = load_workspace_from(&path).unwrap();
        assert_eq!(back.tab_count(), 1);
        assert_eq!(back.windows[0].tabs[0].name, "alpha");
    }

    #[test]
    fn saving_an_empty_workspace_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        save_workspace_to(&Workspace::new(), &path).unwrap();
        assert!(!path.exists());
    }

    #[test]
    fn loading_a_missing_workspace_yields_none() {
        let dir = tempfile::tempdir().unwrap();
        assert!(load_workspace_from(&dir.path().join("nope.json")).is_none());
    }

    #[test]
    fn loading_a_foreign_workspace_version_yields_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let mut workspace = Workspace::new();
        workspace
            .windows
            .push(WindowWorkspace::new(vec![config_named("alpha")], 0));
        workspace.version = WORKSPACE_VERSION + 1;
        fs_err::write(&path, serde_json::to_string(&workspace).unwrap())
            .unwrap();
        assert!(load_workspace_from(&path).is_none());
    }

    // -- Atomic write tests --

    /// A workspace with a single tab, enough to be worth persisting.
    fn workspace_named(name: &str) -> Workspace {
        let mut workspace = Workspace::new();
        workspace
            .windows
            .push(WindowWorkspace::new(vec![config_named(name)], 0));
        workspace
    }

    #[cfg(unix)]
    #[test]
    fn save_workspace_to_is_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");

        save_workspace_to(&workspace_named("alpha"), &path).unwrap();

        // A saved workspace exposes local paths, so it must not be readable
        // by anyone else, regardless of the process umask.
        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    #[cfg(unix)]
    #[test]
    fn save_workspace_to_creates_private_parent_dir() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("state").join("nested");
        let path = parent.join("workspace.json");

        save_workspace_to(&workspace_named("alpha"), &path).unwrap();

        // The directory holds a workspace that names local paths, so it must
        // not be readable by anyone else, regardless of the process umask.
        let mode =
            fs_err::metadata(&parent).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }

    #[cfg(unix)]
    #[test]
    fn save_workspace_to_failure_leaves_previous_content() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        save_workspace_to(&workspace_named("alpha"), &path).unwrap();
        let before = fs_err::read_to_string(&path).unwrap();

        // No temp file can be created in a directory that cannot be written
        // to, so the save fails before the target is touched.
        fs_err::set_permissions(
            dir.path(),
            std::fs::Permissions::from_mode(0o500),
        )
        .unwrap();
        let result = save_workspace_to(&workspace_named("beta"), &path);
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
            .filter(|e| {
                e.file_name() != std::ffi::OsStr::new("workspace.json")
            })
            .collect();
        assert!(leftovers.is_empty(), "temp files left: {leftovers:?}");
    }
}
