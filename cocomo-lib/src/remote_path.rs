// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Root confinement for remote filesystem providers.
//!
//! Remote providers (`sftp`, `ftp`) expose a subtree of a server through an
//! optional `root_path`. This module maps logical paths to paths relative
//! to that root using purely lexical normalization (no I/O), so a provider
//! can never be tricked into operating outside its configured root by
//! `..` components or near-miss prefixes such as `/database` vs `/data`.

use std::{
    ffi::OsStr,
    path::{Component, Path, PathBuf},
};

use crate::error::{FsError, FsOperation, Result};

/// Lexically normalize `path` and express it relative to `root`.
///
/// A logical path is interpreted relative to the root: `/sub` with root
/// `/data` yields `sub`. An absolute path that already carries the root
/// prefix (whole components only, so `/database` is not a child of `/data`)
/// has the prefix stripped; anything else is treated as relative to the
/// root. `.` and `..` are resolved lexically; a path that would climb above
/// the root is rejected with [`FsError::InvalidArgument`] instead of being
/// handed to the server.
///
/// With `root` of `None` (or a root without components, such as `/`), the
/// path is normalized relative to the logical filesystem root.
pub(crate) fn confine_to_root(
    path: &Path,
    root: Option<&Path>,
) -> Result<PathBuf> {
    let root_prefix = root_components(root);
    let components: Vec<Component> = path.components().collect();
    let absolute = matches!(components.first(), Some(Component::RootDir));
    let mut rest = if absolute {
        &components[1..]
    } else {
        &components[..]
    };
    // Strip an already-present root prefix from an absolute path, but only
    // on a component boundary so `/database` is not mistaken for a child of
    // `/data`.
    if absolute
        && !root_prefix.is_empty()
        && rest.len() >= root_prefix.len()
        && rest[..root_prefix.len()]
            .iter()
            .zip(root_prefix.iter())
            .all(|(comp, name)| comp.as_os_str() == *name)
    {
        rest = &rest[root_prefix.len()..];
    }
    let mut out: Vec<&OsStr> = Vec::new();
    for comp in rest {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                if out.pop().is_none() {
                    return Err(escape_error(path, root));
                }
            }
            Component::Normal(name) => out.push(name),
            // A second root anchor or a Windows prefix cannot stay inside
            // the confinement root.
            Component::RootDir | Component::Prefix(_) => {
                return Err(escape_error(path, root));
            }
        }
    }
    let mut relative = PathBuf::new();
    for name in out {
        relative.push(name);
    }
    Ok(relative)
}

/// The root's `Normal` components, ignoring separators and `.` entries.
pub(crate) fn root_components(root: Option<&Path>) -> Vec<&OsStr> {
    let mut names = Vec::new();
    if let Some(root) = root {
        for comp in root.components() {
            if let Component::Normal(name) = comp {
                names.push(name);
            }
        }
    }
    names
}

/// Error reporting that `path` cannot be confined to `root`.
fn escape_error(path: &Path, root: Option<&Path>) -> FsError {
    FsError::InvalidArgument {
        operation: FsOperation::Resolve,
        path: path.to_path_buf(),
        message: match root {
            Some(root) => format!(
                "path `{}` escapes the configured root `{}`",
                path.display(),
                root.display(),
            ),
            None => {
                format!(
                    "path `{}` escapes the filesystem root",
                    path.display()
                )
            }
        },
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relative_without_root() {
        assert_eq!(
            confine_to_root(Path::new("a/b"), None).unwrap(),
            PathBuf::from("a/b")
        );
        assert_eq!(
            confine_to_root(Path::new("/a/b"), None).unwrap(),
            PathBuf::from("a/b")
        );
        assert_eq!(
            confine_to_root(Path::new("/"), None).unwrap(),
            PathBuf::from("")
        );
    }

    #[test]
    fn lexical_normalization() {
        assert_eq!(
            confine_to_root(Path::new("/a/../b"), None).unwrap(),
            PathBuf::from("b")
        );
        assert_eq!(
            confine_to_root(Path::new("/a/./b"), None).unwrap(),
            PathBuf::from("a/b")
        );
        assert_eq!(
            confine_to_root(Path::new("a/b/.."), None).unwrap(),
            PathBuf::from("a")
        );
    }

    #[test]
    fn escapes_are_rejected() {
        assert!(confine_to_root(Path::new("/a/../.."), None).is_err());
        assert!(confine_to_root(Path::new("../x"), None).is_err());
        assert!(
            confine_to_root(Path::new("/x/../../y"), Some(Path::new("/data")))
                .is_err()
        );
    }

    #[test]
    fn root_prefix_stripped_on_component_boundaries() {
        let root = Some(Path::new("/data"));
        assert_eq!(
            confine_to_root(Path::new("/data/sub/f.txt"), root).unwrap(),
            PathBuf::from("sub/f.txt"),
        );
        assert_eq!(
            confine_to_root(Path::new("/data"), root).unwrap(),
            PathBuf::from("")
        );
        // `/database` is not a child of `/data`: it stays a logical path.
        assert_eq!(
            confine_to_root(Path::new("/database/x"), root).unwrap(),
            PathBuf::from("database/x"),
        );
        // Trailing slashes in the root do not matter.
        assert_eq!(
            confine_to_root(Path::new("/data/sub"), Some(Path::new("/data/")))
                .unwrap(),
            PathBuf::from("sub"),
        );
    }

    #[test]
    fn logical_paths_are_relative_to_root() {
        let root = Some(Path::new("/data"));
        assert_eq!(
            confine_to_root(Path::new("/sub"), root).unwrap(),
            PathBuf::from("sub")
        );
        assert_eq!(
            confine_to_root(Path::new("pub/file"), root).unwrap(),
            PathBuf::from("pub/file"),
        );
        // `..` cannot leave the root even in logical space.
        assert!(confine_to_root(Path::new("/a/../../b"), root).is_err());
    }
}
