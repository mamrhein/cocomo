// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Resolution of the application's own configuration directory.
//!
//! Every file the application persists for itself (profile store,
//! `config.toml`, `workspace.json`, saved sessions) lives in one directory
//! derived from the platform configuration directory. Resolving that base
//! in a single place keeps all default paths consistent.
//!
//! # Resolution order
//!
//! 1. `<platform config dir>/cocomo`, using `$XDG_CONFIG_HOME` (or
//!    `$HOME/.config`) on Unix-like systems and `%APPDATA%` on Windows.
//! 2. `<home dir>/.cocomo`, when the platform configuration directory is
//!    unavailable. The result is accepted only if it is absolute and has no
//!    literal `~` component, which `Path::join` would not expand.
//! 3. A per-user temporary directory named `cocomo-<user id>`, created with
//!    owner-only permissions (`0700` on Unix). Existing entries are reused
//!    only when they are real directories owned by the current user with
//!    owner-only permissions; symlinks and group/world-writable paths are
//!    refused.
//! 4. [`ConfigDirError::Unavailable`], when none of these yields a safe
//!    absolute directory.
//!
//! Resolution never returns a relative path or a path under the current
//! working directory. When a fallback is used, a warning naming the chosen
//! path and the reason the platform directory was unavailable is emitted
//! once per process to stderr. Callers must treat an `Err` result as fatal
//! at startup: refusing to start is the only safe reaction, because writing
//! state or secrets to an unsafe directory silently leaks them.

use std::{
    env, fmt, fs, io,
    path::{Path, PathBuf},
    sync::Once,
};

#[cfg(unix)]
use nix::unistd::Uid;
use thiserror::Error;

/// Name of the directory the application uses below the platform base.
const APP_DIR_NAME: &str = "cocomo";

/// Fallback name used below the home and temporary directories.
const DOT_APP_DIR_NAME: &str = ".cocomo";

/// File name of the connection profile store.
const PROFILE_STORE_FILE: &str = "profiles.toml";

/// File name of the shared configuration file.
const CONFIG_FILE: &str = "config.toml";

/// File name of the persisted window workspace.
const WORKSPACE_FILE: &str = "workspace.json";

/// Subdirectory holding saved session files.
const SESSIONS_DIR: &str = "sessions";

/// Subdirectory holding saved snapshot files.
const SNAPSHOTS_DIR: &str = "snapshots";

/// Subdirectory holding crash-recovery autosave snapshots.
const AUTOSAVE_DIR: &str = "autosave";

/// File name of the marker recording a live run.
const RUNNING_MARKER_FILE: &str = ".running";

/// File name of the persisted GUI options.
const OPTIONS_FILE: &str = "options.json";

/// Result type alias for configuration-directory resolution.
pub type ConfigDirResult<T> = Result<T, ConfigDirError>;

/// Error returned when no safe configuration directory can be resolved.
#[derive(Clone, Debug, Eq, Error, PartialEq)]
pub enum ConfigDirError {
    /// None of the platform, home, or temporary directory candidates
    /// produced a safe absolute directory.
    #[error("cannot determine a safe configuration directory: {reason}")]
    Unavailable {
        /// Human-readable summary of why every candidate was rejected.
        reason: String,
    },
}

/// Why the platform configuration directory could not be used.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PlatformDirUnavailable {
    /// The platform did not report a configuration directory.
    NotReported,
    /// The platform reported a relative path.
    NotAbsolute,
    /// The platform reported a path with a literal `~` component.
    LiteralTilde,
}

impl fmt::Display for PlatformDirUnavailable {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotReported => {
                write!(f, "the platform reported no configuration directory")
            }
            Self::NotAbsolute => write!(
                f,
                "the platform reported a relative configuration directory"
            ),
            Self::LiteralTilde => write!(
                f,
                "the platform configuration directory contains a literal `~`"
            ),
        }
    }
}

/// Which safe fallback was selected when the platform directory failed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FallbackKind {
    /// `<home dir>/.cocomo`.
    Home,
    /// A per-user temporary directory.
    TempDir,
}

impl fmt::Display for FallbackKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Home => {
                write!(f, "home directory fallback (`<home>/.cocomo`)")
            }
            Self::TempDir => {
                write!(f, "per-user temporary directory fallback")
            }
        }
    }
}

/// A resolved configuration directory together with fallback information.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ResolvedConfigDir {
    /// Absolute path of the resolved configuration directory.
    pub path: PathBuf,
    /// Fallback used when the platform directory was unavailable.
    pub fallback: Option<FallbackKind>,
    /// Why the platform directory was rejected, if a fallback was used.
    pub reason: Option<PlatformDirUnavailable>,
}

impl ResolvedConfigDir {
    /// Build the warning that should be shown when a fallback was used.
    ///
    /// The message names both the chosen path and why the platform
    /// configuration directory was unavailable. Returns `None` when the
    /// platform directory was usable.
    pub fn fallback_warning(&self) -> Option<String> {
        let fallback = self.fallback?;
        let reason = self.reason.map_or_else(
            || "the platform configuration directory is unavailable".into(),
            |reason| reason.to_string(),
        );
        Some(format!(
            "cocomo: {reason}; using the {fallback} at {}",
            self.path.display(),
        ))
    }
}

/// Directory holding the application's own state files.
///
/// Resolves to `<platform config dir>/cocomo`, falling back to
/// `<home dir>/.cocomo`, then to a per-user temporary directory, as
/// described in the [module documentation](self). A relative path or a
/// path under the current working directory is never returned; when no
/// safe absolute directory exists the result is
/// [`ConfigDirError::Unavailable`].
///
/// When a fallback is used, a warning naming the chosen path and the
/// reason the platform directory was unavailable is emitted once per
/// process to stderr.
pub fn config_dir() -> Result<PathBuf, ConfigDirError> {
    let resolved = resolve_config_dir()?;
    emit_fallback_warning_once(&resolved);
    Ok(resolved.path)
}

/// The directory holding the application's state files and the paths
/// derived from it.
///
/// Carrying the base directory in a value instead of resolving it on
/// every access makes the storage location injectable: tests can build
/// one from a temporary directory and never touch the user's real
/// configuration.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ConfigPaths {
    /// Base directory holding all application state files.
    dir: PathBuf,
}

impl ConfigPaths {
    /// Paths rooted at the explicit configuration directory `dir`.
    pub fn from_dir(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Paths rooted at the platform default configuration directory, as
    /// resolved by [`config_dir`].
    pub fn platform_default() -> Result<Self, ConfigDirError> {
        Ok(Self::from_dir(config_dir()?))
    }

    /// The base configuration directory.
    pub fn config_dir(&self) -> &Path {
        &self.dir
    }

    /// Path of the connection profile store (`profiles.toml`).
    pub fn store_path(&self) -> PathBuf {
        self.dir.join(PROFILE_STORE_FILE)
    }

    /// Path of the shared `config.toml`.
    pub fn config_path(&self) -> PathBuf {
        self.dir.join(CONFIG_FILE)
    }

    /// Path of the persisted workspace (`workspace.json`).
    pub fn workspace_path(&self) -> PathBuf {
        self.dir.join(WORKSPACE_FILE)
    }

    /// Directory holding saved session files.
    pub fn sessions_dir(&self) -> PathBuf {
        self.dir.join(SESSIONS_DIR)
    }

    /// Directory holding saved snapshot files.
    pub fn snapshots_dir(&self) -> PathBuf {
        self.dir.join(SNAPSHOTS_DIR)
    }

    /// Directory holding crash-recovery autosave snapshots.
    pub fn autosave_dir(&self) -> PathBuf {
        self.dir.join(AUTOSAVE_DIR)
    }

    /// Path of the marker file that records a live (or crashed) run.
    pub fn running_marker_path(&self) -> PathBuf {
        self.dir.join(RUNNING_MARKER_FILE)
    }

    /// Path of the persisted application options (`options.json`).
    pub fn options_path(&self) -> PathBuf {
        self.dir.join(OPTIONS_FILE)
    }
}

/// Resolve the configuration directory and report any fallback used.
///
/// Unlike [`config_dir`], this does not emit the fallback warning, so
/// callers that log through a frontend logger can report it themselves
/// using [`ResolvedConfigDir::fallback_warning`].
pub fn resolve_config_dir() -> Result<ResolvedConfigDir, ConfigDirError> {
    resolve_config_dir_from(
        dirs::config_dir(),
        dirs::home_dir(),
        Some(env::temp_dir()),
    )
}

/// The [`resolve_config_dir`] logic with every platform lookup injected,
/// so each fallback branch stays testable.
fn resolve_config_dir_from(
    platform_dir: Option<PathBuf>,
    home_dir: Option<PathBuf>,
    temp_base: Option<PathBuf>,
) -> Result<ResolvedConfigDir, ConfigDirError> {
    let (platform_dir, platform_reason) = match platform_dir {
        Some(dir) => match platform_dir_unavailable_reason(&dir) {
            Some(reason) => (None, Some(reason)),
            None => (Some(dir), None),
        },
        None => (None, Some(PlatformDirUnavailable::NotReported)),
    };

    if let Some(dir) = platform_dir {
        return Ok(ResolvedConfigDir {
            path: dir.join(APP_DIR_NAME),
            fallback: None,
            reason: None,
        });
    }
    let reason =
        platform_reason.unwrap_or(PlatformDirUnavailable::NotReported);

    let home_err = match home_fallback(home_dir) {
        Ok(path) => {
            return Ok(ResolvedConfigDir {
                path,
                fallback: Some(FallbackKind::Home),
                reason: Some(reason),
            });
        }
        Err(err) => err,
    };

    match temp_fallback(temp_base) {
        Ok(path) => Ok(ResolvedConfigDir {
            path,
            fallback: Some(FallbackKind::TempDir),
            reason: Some(reason),
        }),
        Err(temp_err) => Err(ConfigDirError::Unavailable {
            reason: format!("{reason}; {home_err}; {temp_err}"),
        }),
    }
}

/// Test seam for [`resolve_config_dir`] that forces the platform lookup
/// result while keeping the real home and temporary directory lookups.
#[cfg(test)]
fn config_dir_from(
    platform_dir: Option<PathBuf>,
) -> Result<ResolvedConfigDir, ConfigDirError> {
    resolve_config_dir_from(
        platform_dir,
        dirs::home_dir(),
        Some(env::temp_dir()),
    )
}

/// Emit the fallback warning exactly once per process.
fn emit_fallback_warning_once(resolved: &ResolvedConfigDir) {
    static WARNING_EMITTED: Once = Once::new();
    if let Some(warning) = resolved.fallback_warning() {
        WARNING_EMITTED.call_once(|| eprintln!("{warning}"));
    }
}

/// Why `dir` cannot serve as a configuration base, if it cannot.
fn platform_dir_unavailable_reason(
    dir: &Path,
) -> Option<PlatformDirUnavailable> {
    if !dir.is_absolute() {
        Some(PlatformDirUnavailable::NotAbsolute)
    } else if has_literal_tilde(dir) {
        Some(PlatformDirUnavailable::LiteralTilde)
    } else {
        None
    }
}

/// Whether `path` contains a component literally named `~`.
fn has_literal_tilde(path: &Path) -> bool {
    path.components()
        .any(|component| component.as_os_str() == "~")
}

/// Whether `path` is absolute and free of a literal `~` component.
fn is_safe_absolute(path: &Path) -> bool {
    path.is_absolute() && !has_literal_tilde(path)
}

/// Resolve `<home>/.cocomo`, validating the result is safe.
fn home_fallback(home_dir: Option<PathBuf>) -> Result<PathBuf, String> {
    let Some(home) = home_dir else {
        return Err("no home directory is available".to_string());
    };
    let candidate = home.join(DOT_APP_DIR_NAME);
    if !is_safe_absolute(&candidate) {
        return Err(format!(
            "home directory fallback {} is not an absolute path without a \
             literal `~`",
            candidate.display(),
        ));
    }
    Ok(candidate)
}

/// Resolve and prepare the per-user temporary directory.
fn temp_fallback(temp_base: Option<PathBuf>) -> Result<PathBuf, String> {
    let Some(base) = temp_base else {
        return Err("no temporary directory is available".to_string());
    };
    if !is_safe_absolute(&base) {
        return Err(format!(
            "temporary directory {} is not an absolute path without a \
             literal `~`",
            base.display(),
        ));
    }
    let user_id = current_user_id().ok_or_else(|| {
        "the current user ID cannot be determined".to_string()
    })?;
    let path = base.join(format!("cocomo-{user_id}"));
    if !is_safe_absolute(&path) {
        return Err(format!(
            "temporary fallback {} is not an absolute path without a literal \
             `~`",
            path.display(),
        ));
    }
    ensure_owner_only_dir(&path)
        .map_err(|e| format!("{} is not usable: {e}", path.display()))?;
    Ok(path)
}

/// The current user's ID, stable for the lifetime of the account.
#[cfg(unix)]
fn current_user_id() -> Option<String> {
    Some(Uid::current().as_raw().to_string())
}

/// The current user's ID, read from the login environment on Windows.
#[cfg(not(unix))]
fn current_user_id() -> Option<String> {
    env::var("USERNAME")
        .or_else(|_| env::var("USER"))
        .ok()
        .filter(|id| {
            !id.is_empty()
                && id
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        })
}

/// Create `path` owner-only, tolerating a concurrently or previously
/// created directory.
fn ensure_owner_only_dir(path: &Path) -> io::Result<()> {
    match create_owner_only_dir(path) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    validate_owner_only_dir(path)
}

/// Create a single owner-only directory.
#[cfg(unix)]
fn create_owner_only_dir(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;

    // `DirBuilder::mode` applies before the process umask, so the directory
    // is never group- or world-readable, not even momentarily.
    fs::DirBuilder::new().mode(0o700).create(path)
}

/// Create a single directory.
#[cfg(not(unix))]
fn create_owner_only_dir(path: &Path) -> io::Result<()> {
    fs::create_dir(path)
}

/// Verify `path` is a real directory owned by the current user and
/// inaccessible to anyone else, refusing symlinks and shared paths.
fn validate_owner_only_dir(path: &Path) -> io::Result<()> {
    let meta = fs_err::symlink_metadata(path)?;
    if meta.file_type().is_symlink() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing a symlink",
        ));
    }
    if !meta.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "not a directory",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};

        let mode = meta.permissions().mode() & 0o777;
        if mode != 0o700 {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!(
                    "permissions are {mode:04o}, expected owner-only 0700"
                ),
            ));
        }
        let current_uid = Uid::current().as_raw();
        if meta.uid() != current_uid {
            return Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                format!("owned by uid {}, expected {current_uid}", meta.uid()),
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_appends_cocomo_to_the_platform_dir() {
        let resolved = resolve_config_dir_from(
            Some(PathBuf::from("/tmp/platform")),
            Some(PathBuf::from("/home/user")),
            None,
        )
        .unwrap();
        assert_eq!(resolved.path, PathBuf::from("/tmp/platform/cocomo"));
        assert_eq!(resolved.fallback, None);
        assert_eq!(resolved.reason, None);
        assert!(resolved.fallback_warning().is_none());
    }

    #[test]
    fn config_dir_fallback_never_contains_a_literal_home() {
        let resolved = resolve_config_dir_from(
            None,
            Some(PathBuf::from("/home/user")),
            None,
        )
        .unwrap();
        assert!(!resolved.path.as_os_str().is_empty());
        assert!(
            !has_literal_tilde(&resolved.path),
            "fallback {:?} contains a literal `~` component",
            resolved.path,
        );
    }

    #[test]
    fn config_dir_fallback_rejects_a_home_with_a_literal_tilde() {
        let err = resolve_config_dir_from(
            None,
            Some(PathBuf::from("/tmp/~/home")),
            None,
        )
        .unwrap_err();
        assert!(matches!(err, ConfigDirError::Unavailable { .. }));
        assert!(err.to_string().contains("literal `~`"));
    }

    #[test]
    fn config_dir_fallback_uses_home_when_platform_dir_is_absent() {
        let home = tempfile::tempdir().unwrap();
        let home_str = home.path().display().to_string();
        let cwd = std::env::current_dir().unwrap();
        let env: [(&str, Option<&str>); 4] = [
            ("HOME", Some(home_str.as_str())),
            ("XDG_CONFIG_HOME", None),
            ("APPDATA", None),
            ("USERPROFILE", None),
        ];
        temp_env::with_vars(env, || {
            let resolved = config_dir_from(None).unwrap();
            let dir = resolved.path;
            assert!(dir.is_absolute(), "fallback {dir:?} is not absolute");
            assert_eq!(dir, home.path().join(".cocomo"));
            assert_eq!(resolved.fallback, Some(FallbackKind::Home));
            assert_eq!(
                resolved.reason,
                Some(PlatformDirUnavailable::NotReported)
            );
            assert!(
                !dir.starts_with(&cwd),
                "fallback {dir:?} resides under the current working \
                 directory {cwd:?}",
            );
            assert_ne!(
                dir,
                PathBuf::from(".cocomo"),
                "fallback must not be the CWD-relative `.cocomo`",
            );
        });
    }

    #[test]
    fn config_dir_fallback_without_platform_dir_or_home_is_unavailable() {
        // Without a platform config directory, a home directory, or a
        // temporary directory there is no safe base for the application's
        // state, so resolution must report an error instead of a path.
        let err = resolve_config_dir_from(None, None, None).unwrap_err();
        assert!(matches!(err, ConfigDirError::Unavailable { .. }));
        let message = err.to_string();
        assert!(message.contains("no home directory"));
        assert!(message.contains("no temporary directory"));
    }

    #[test]
    fn config_dir_fallback_uses_per_user_temp_dir_without_home() {
        let base = tempfile::tempdir().unwrap();
        let resolved = resolve_config_dir_from(
            None,
            None,
            Some(base.path().to_path_buf()),
        )
        .unwrap();
        assert_eq!(resolved.fallback, Some(FallbackKind::TempDir));
        assert_eq!(resolved.reason, Some(PlatformDirUnavailable::NotReported));
        let user_id = current_user_id().unwrap();
        assert_eq!(
            resolved.path,
            base.path().join(format!("cocomo-{user_id}"))
        );
        assert!(resolved.path.is_absolute());
        assert!(!has_literal_tilde(&resolved.path));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs_err::metadata(&resolved.path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn temp_fallback_refuses_a_symlink() {
        let base = tempfile::tempdir().unwrap();
        let victim = tempfile::tempdir().unwrap();
        let user_id = current_user_id().unwrap();
        let link = base.path().join(format!("cocomo-{user_id}"));
        std::os::unix::fs::symlink(victim.path(), &link).unwrap();
        let err = resolve_config_dir_from(
            None,
            None,
            Some(base.path().to_path_buf()),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigDirError::Unavailable { .. }));
        assert!(err.to_string().contains("symlink"));
    }

    #[cfg(unix)]
    #[test]
    fn temp_fallback_refuses_a_world_writable_dir() {
        use std::os::unix::fs::PermissionsExt;

        let base = tempfile::tempdir().unwrap();
        let user_id = current_user_id().unwrap();
        let path = base.path().join(format!("cocomo-{user_id}"));
        fs_err::create_dir(&path).unwrap();
        fs_err::set_permissions(&path, fs::Permissions::from_mode(0o777))
            .unwrap();
        let err = resolve_config_dir_from(
            None,
            None,
            Some(base.path().to_path_buf()),
        )
        .unwrap_err();
        assert!(matches!(err, ConfigDirError::Unavailable { .. }));
        assert!(err.to_string().contains("0700"));
    }

    #[test]
    fn relative_platform_dir_falls_back_to_home() {
        let resolved = resolve_config_dir_from(
            Some(PathBuf::from("relative/config")),
            Some(PathBuf::from("/home/user")),
            None,
        )
        .unwrap();
        assert_eq!(resolved.path, PathBuf::from("/home/user/.cocomo"));
        assert_eq!(resolved.fallback, Some(FallbackKind::Home));
        assert_eq!(resolved.reason, Some(PlatformDirUnavailable::NotAbsolute));
    }

    #[test]
    fn fallback_warning_names_the_path_and_reason() {
        let base = tempfile::tempdir().unwrap();
        let resolved = resolve_config_dir_from(
            None,
            None,
            Some(base.path().to_path_buf()),
        )
        .unwrap();
        let warning = resolved.fallback_warning().unwrap();
        assert!(warning.contains(&resolved.path.display().to_string()));
        assert!(
            warning
                .contains("the platform reported no configuration directory")
        );
        assert!(warning.contains("temporary"));
    }

    #[test]
    fn config_dir_is_absolute_when_the_platform_reports_one() {
        // On any normal developer machine `dirs::config_dir()` reports a
        // directory, so the default must be absolute.
        if dirs::config_dir().is_some() {
            assert!(config_dir().unwrap().is_absolute());
        }
    }

    #[test]
    fn config_paths_derives_every_state_path_from_the_base_dir() {
        let paths = ConfigPaths::from_dir("/tmp/cocomo-state");
        assert_eq!(paths.config_dir(), Path::new("/tmp/cocomo-state"));
        assert_eq!(
            paths.store_path(),
            PathBuf::from("/tmp/cocomo-state/profiles.toml")
        );
        assert_eq!(
            paths.config_path(),
            PathBuf::from("/tmp/cocomo-state/config.toml")
        );
        assert_eq!(
            paths.workspace_path(),
            PathBuf::from("/tmp/cocomo-state/workspace.json")
        );
        assert_eq!(
            paths.sessions_dir(),
            PathBuf::from("/tmp/cocomo-state/sessions")
        );
        assert_eq!(
            paths.snapshots_dir(),
            PathBuf::from("/tmp/cocomo-state/snapshots")
        );
        assert_eq!(
            paths.autosave_dir(),
            PathBuf::from("/tmp/cocomo-state/autosave")
        );
        assert_eq!(
            paths.running_marker_path(),
            PathBuf::from("/tmp/cocomo-state/.running")
        );
        assert_eq!(
            paths.options_path(),
            PathBuf::from("/tmp/cocomo-state/options.json")
        );
    }

    #[test]
    fn config_paths_platform_default_uses_the_platform_config_dir() {
        if dirs::config_dir().is_some() {
            let paths = ConfigPaths::platform_default().unwrap();
            assert_eq!(paths.config_dir(), config_dir().unwrap());
        }
    }
}
