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
//! in a single place keeps all default paths consistent, in particular in
//! the fallback case when the platform reports no configuration directory.

use std::path::PathBuf;

/// Directory holding the application's own state files, i.e.
/// `<platform config dir>/cocomo`.
///
/// The platform configuration directory is `~/.config` (or
/// `$XDG_CONFIG_HOME`) on Unix-like systems and `%APPDATA%` on Windows.
/// If the platform reports no configuration directory, the fallback is the
/// relative path `.cocomo`, resolved against the current working directory;
/// never a path with a literal `~` component, which the filesystem would
/// treat as a directory literally named `~`.
pub fn config_dir() -> PathBuf {
    config_dir_from(dirs::config_dir())
}

/// The [`config_dir`] logic with the platform lookup injected, so the
/// fallback branch stays testable on systems where a home directory can
/// always be resolved.
fn config_dir_from(platform_dir: Option<PathBuf>) -> PathBuf {
    match platform_dir {
        Some(dir) => dir.join("cocomo"),
        None => PathBuf::from(".cocomo"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_dir_appends_cocomo_to_the_platform_dir() {
        assert_eq!(
            config_dir_from(Some(PathBuf::from("/tmp/platform"))),
            PathBuf::from("/tmp/platform/cocomo"),
        );
    }

    #[test]
    fn config_dir_fallback_never_contains_a_literal_home() {
        let dir = config_dir_from(None);
        assert!(!dir.as_os_str().is_empty());
        assert!(
            !dir.components().any(|c| c.as_os_str() == "~"),
            "fallback {dir:?} contains a literal `~` component",
        );
    }

    #[test]
    fn config_dir_is_absolute_when_the_platform_reports_one() {
        // On any normal developer machine `dirs::config_dir()` reports a
        // directory, so the default must be absolute.
        if dirs::config_dir().is_some() {
            assert!(config_dir().is_absolute());
        }
    }
}
