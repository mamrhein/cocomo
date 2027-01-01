// ---------------------------------------------------------------------------
// Copyright:   (c) 2027 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Endpoint-level mutation helpers shared by the frontends.
//!
//! The folder-row commands (touch, rename, exchange, and folder creation)
//! address endpoints through [`Endpoint`] handles and dispatch every
//! operation through [`NodeFileSystem`] and [`WritableFileSystem`]. Local
//! and remote sides therefore follow the same code path and report typed
//! [`FsError`] values instead of provider-specific strings.

use std::ffi::OsStr;

use chrono::Utc;

use crate::{
    DirId, Endpoint, FsError, FsOperation, Provider, Result,
    fs::{NodeFileSystem, WritableFileSystem},
    node::NodeKind,
};

/// Set the modification time of `endpoint` to the current time.
pub async fn touch(endpoint: &Endpoint) -> Result<()> {
    let fs = endpoint.fs();
    let id = fs.resolve_path(endpoint.path()).await?;
    fs.set_mtime(id, Utc::now()).await
}

/// Rename the entry at `endpoint` to `new_name` within its parent.
pub async fn rename(endpoint: &Endpoint, new_name: &OsStr) -> Result<()> {
    let fs = endpoint.fs();
    let id = fs.resolve_path(endpoint.path()).await?;
    fs.rename_node(id, new_name).await
}

/// Exchange the locations of `left` and `right`.
///
/// Both entries must be served by the same provider instance, and a node
/// cannot be exchanged with itself.
pub async fn exchange(left: &Endpoint, right: &Endpoint) -> Result<()> {
    if !left.same_provider(right) {
        return Err(FsError::InvalidArgument {
            operation: FsOperation::Exchange,
            path: left.path().to_path_buf(),
            message: format!(
                "cannot exchange `{}` with `{}` across different providers",
                left.display(),
                right.display(),
            ),
        });
    }
    let fs = left.fs();
    let a = fs.resolve_path(left.path()).await?;
    let b = fs.resolve_path(right.path()).await?;
    if a == b {
        return Err(FsError::InvalidArgument {
            operation: FsOperation::Exchange,
            path: left.path().to_path_buf(),
            message: "cannot exchange a node with itself".into(),
        });
    }
    fs.exchange_node(a, b).await
}

/// Create a uniquely named new folder inside `endpoint`.
///
/// The first free name among `New Folder`, `New Folder (1)`,
/// `New Folder (2)`, … is used and returned.
pub async fn create_folder(endpoint: &Endpoint) -> Result<String> {
    let fs = endpoint.fs();
    let parent = resolve_dir(fs, endpoint).await?;
    let mut name = "New Folder".to_string();
    let mut n = 1;
    while child_exists(endpoint, &name).await? {
        name = format!("New Folder ({n})");
        n += 1;
    }
    fs.create_dir_node(parent, OsStr::new(&name)).await?;
    Ok(name)
}

/// Create a folder with exactly `name` inside `endpoint`.
///
/// A taken name is rejected with [`FsError::InvalidArgument`].
pub async fn create_folder_named(
    endpoint: &Endpoint,
    name: &str,
) -> Result<()> {
    let fs = endpoint.fs();
    let parent = resolve_dir(fs, endpoint).await?;
    if child_exists(endpoint, name).await? {
        return Err(FsError::InvalidArgument {
            operation: FsOperation::CreateDir,
            path: endpoint.join(name).path().to_path_buf(),
            message: format!("entry `{name}` already exists"),
        });
    }
    fs.create_dir_node(parent, OsStr::new(name)).await?;
    Ok(())
}

/// Resolve `endpoint` to a directory identifier, rejecting non-directories.
async fn resolve_dir(
    fs: &Provider,
    endpoint: &Endpoint,
) -> Result<DirId<u64>> {
    let id = fs.resolve_path(endpoint.path()).await?;
    let node = fs.get_node(id)?;
    if !node.kind().is_directory() {
        return Err(FsError::WrongKind {
            expected: "directory",
            actual: kind_label(node.kind()),
        });
    }
    Ok(DirId::new(*id.get()))
}

/// Return the human-readable name of a node kind for error messages.
fn kind_label(kind: &NodeKind) -> &'static str {
    match kind {
        NodeKind::Directory { .. } => "directory",
        NodeKind::File => "file",
        NodeKind::Symlink { .. } => "symlink",
        NodeKind::Special => "special",
    }
}

/// Whether `name` already addresses an entry inside `endpoint`.
///
/// The child path is resolved through the provider; [`FsError::NotFound`]
/// means the name is free.
async fn child_exists(endpoint: &Endpoint, name: &str) -> Result<bool> {
    let child = endpoint.join(name);
    match endpoint.fs().resolve_path(child.path()).await {
        Ok(_) => Ok(true),
        Err(FsError::NotFound { .. }) => Ok(false),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use std::{
        sync::Arc,
        time::{Duration, SystemTime},
    };

    use tempfile::tempdir;

    use super::*;
    use crate::{LocalEndpoints, LocalFs, Url};

    #[tokio::test]
    async fn create_folder_picks_unique_names() {
        let dir = tempdir().unwrap();
        let endpoint =
            LocalEndpoints::new().endpoint(dir.path().to_path_buf());

        assert_eq!(create_folder(&endpoint).await.unwrap(), "New Folder");
        assert_eq!(create_folder(&endpoint).await.unwrap(), "New Folder (1)");
        assert_eq!(create_folder(&endpoint).await.unwrap(), "New Folder (2)");
        assert!(dir.path().join("New Folder").is_dir());
        assert!(dir.path().join("New Folder (1)").is_dir());
        assert!(dir.path().join("New Folder (2)").is_dir());
    }

    #[tokio::test]
    async fn create_folder_named_rejects_a_taken_name() {
        let dir = tempdir().unwrap();
        let local = LocalEndpoints::new();
        let endpoint = local.endpoint(dir.path().to_path_buf());
        create_folder_named(&endpoint, "docs").await.unwrap();
        assert!(dir.path().join("docs").is_dir());

        let err = create_folder_named(&endpoint, "docs").await.unwrap_err();
        match err {
            FsError::InvalidArgument {
                operation,
                path,
                message,
            } => {
                assert_eq!(operation, FsOperation::CreateDir);
                assert_eq!(path, dir.path().join("docs"));
                assert!(
                    message.contains("already exists"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected InvalidArgument, got {other:?}"),
        }

        // A file occupying the name is rejected just like a folder.
        let file_path = dir.path().join("taken.txt");
        std::fs::write(&file_path, b"data").unwrap();
        let err = create_folder_named(&endpoint, "taken.txt")
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::InvalidArgument { .. }));

        // The parent endpoint itself must be a directory.
        let file_endpoint = local.endpoint(file_path);
        let err = create_folder_named(&file_endpoint, "child")
            .await
            .unwrap_err();
        assert!(matches!(
            err,
            FsError::WrongKind {
                expected: "directory",
                ..
            }
        ));
    }

    #[tokio::test]
    async fn rename_moves_the_entry_to_the_new_name() {
        let dir = tempdir().unwrap();
        let old_path = dir.path().join("old.txt");
        std::fs::write(&old_path, b"payload").unwrap();
        let local = LocalEndpoints::new();
        let endpoint = local.endpoint(old_path.clone());

        rename(&endpoint, OsStr::new("new.txt")).await.unwrap();

        assert!(!old_path.exists());
        let new_path = dir.path().join("new.txt");
        assert_eq!(std::fs::read(&new_path).unwrap(), b"payload");
        assert!(endpoint.fs().resolve_path(&new_path).await.is_ok());
        assert!(matches!(
            endpoint.fs().resolve_path(&old_path).await,
            Err(FsError::NotFound { .. })
        ));

        let missing = local.endpoint(dir.path().join("missing.txt"));
        let err = rename(&missing, OsStr::new("other.txt")).await.unwrap_err();
        assert!(matches!(err, FsError::NotFound { .. }));
    }

    #[tokio::test]
    async fn touch_updates_the_modification_time() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("file.txt");
        let sub = dir.path().join("sub");
        std::fs::write(&file, b"data").unwrap();
        std::fs::create_dir(&sub).unwrap();

        let old_system =
            SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
        let old = chrono::DateTime::<Utc>::from(old_system);
        let local = LocalEndpoints::new();
        for path in [&file, &sub] {
            let endpoint = local.endpoint(path.clone());
            let id =
                endpoint.fs().resolve_path(endpoint.path()).await.unwrap();
            endpoint.fs().set_mtime(id, old).await.unwrap();

            touch(&endpoint).await.unwrap();

            let modified = endpoint.fs().node_metadata(id).unwrap().modified;
            assert!(modified > old, "touch did not advance the node mtime");
            assert!(
                std::fs::metadata(path).unwrap().modified().unwrap()
                    > old_system,
                "touch did not advance the filesystem mtime"
            );
        }
    }

    #[tokio::test]
    async fn exchange_swaps_entries_and_rejects_invalid_requests() {
        let dir = tempdir().unwrap();
        let a_path = dir.path().join("a.txt");
        let b_path = dir.path().join("b.txt");
        std::fs::write(&a_path, b"alpha").unwrap();
        std::fs::write(&b_path, b"bravo").unwrap();
        let local = LocalEndpoints::new();
        let left = local.endpoint(a_path.clone());
        let right = local.endpoint(b_path.clone());

        exchange(&left, &right).await.unwrap();
        assert_eq!(std::fs::read(&a_path).unwrap(), b"bravo");
        assert_eq!(std::fs::read(&b_path).unwrap(), b"alpha");

        let err = exchange(&left, &left).await.unwrap_err();
        match err {
            FsError::InvalidArgument {
                operation, message, ..
            } => {
                assert_eq!(operation, FsOperation::Exchange);
                assert!(
                    message.contains("itself"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected InvalidArgument, got {other:?}"),
        }

        let other_fs = Arc::new(Provider::Local(LocalFs::new("other")));
        let other = Endpoint::new(other_fs, Url::from_path(&a_path));
        let err = exchange(&left, &other).await.unwrap_err();
        match err {
            FsError::InvalidArgument {
                operation, message, ..
            } => {
                assert_eq!(operation, FsOperation::Exchange);
                assert!(
                    message.contains("providers"),
                    "unexpected message: {message}"
                );
            }
            other => panic!("expected InvalidArgument, got {other:?}"),
        }

        let missing = local.endpoint(dir.path().join("missing.txt"));
        let err = exchange(&left, &missing).await.unwrap_err();
        assert!(matches!(err, FsError::NotFound { .. }));
    }
}
