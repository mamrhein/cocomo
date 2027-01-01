// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Filesystem operations backing the folder view's context menu.
//!
//! The comparison, transfer, and folder-row mutation engines live in
//! `cocomo-lib`; this module keeps the GUI-only operations of spec
//! section 4.4: Copy/Move to Folder, opening and revealing entries, and
//! the timestamp helpers used when copying a tree. They run on the shared
//! tokio runtime so errors carry the path that failed: local sides go
//! through `fs_err`, remote sides through the `cocomo-lib` provider
//! traits.

use std::{ffi::OsString, fs::Metadata, path::Path, time::SystemTime};

use cocomo_lib::{
    CopyOptions, DirId, Endpoint, NodeFileSystem, NodeId, NodeKind, Provider,
    WritableFileSystem,
};

/// Human-readable error for the status bar and the log.
pub(crate) type FsResult = Result<(), String>;

/// Open `path` according to its kind and set its modification time.
///
/// Directories are opened read-only (a write open fails on macOS);
/// `futimens` on the resulting descriptor updates the timestamp for both
/// files and directories.
fn open_and_set_modified(
    path: &Path,
    is_dir: bool,
    modified: SystemTime,
) -> std::io::Result<()> {
    let mut options = std::fs::File::options();
    if is_dir {
        options.read(true);
    } else {
        options.write(true);
    }
    options
        .open(path)
        .and_then(|file| file.set_modified(modified))
}

/// Copy or move the entry at `source` into the local folder `dest_dir`.
///
/// A local source prefers a same-filesystem rename for a move, then
/// falls back to a recursive copy. A remote source is pulled through the
/// provider: the node tree is walked with `read_dir_node` and every file
/// is read and written locally; a move removes the remote node once the
/// copy succeeded. The copy honors `copy_options` (links, timestamps,
/// mode bits); a move carries content over unchanged instead.
pub(crate) async fn copy_to_folder(
    source: Endpoint,
    dest_dir: std::path::PathBuf,
    move_entry: bool,
    copy_options: CopyOptions,
) -> FsResult {
    let verb = if move_entry { "Move" } else { "Copy" };
    let Some(name) = source.path().file_name().map(|n| n.to_os_string())
    else {
        return Err("The entry has no name to copy".into());
    };
    let to = dest_dir.join(name);
    if !source.is_local() {
        let fs = source.fs_arc();
        let id = fs
            .resolve_path(source.path())
            .await
            .map_err(|e| format!("{verb} to folder failed: {e}"))?;
        pull_node(&fs, id, &to, &copy_options)
            .await
            .map_err(|e| format!("{verb} to folder failed: {e}"))?;
        if move_entry {
            fs.remove_all_node(id)
                .await
                .map_err(|e| format!("{verb} to folder failed: {e}"))?;
        }
        return Ok(());
    }
    let from = source.path().to_path_buf();
    if move_entry {
        // Prefer a same-filesystem rename; fall back to copy+delete.
        if fs_err::tokio::rename(&from, &to).await.is_ok() {
            return Ok(());
        }
    }
    copy_tree(&from, &to, &copy_options)
        .await
        .map_err(|e| format!("{verb} to folder failed: {e}"))?;
    if move_entry {
        let _ = fs_err::tokio::remove_dir_all(&from).await;
        let _ = fs_err::tokio::remove_file(&from).await;
    }
    Ok(())
}

/// Recursively copy a provider node into the local path `to`.
///
/// `read_dir_node` populates the cached node's child names, so the node
/// is read again after the listing. Errors are the plain strings the
/// row commands report.
async fn pull_node(
    fs: &Provider,
    id: NodeId<u64>,
    to: &Path,
    options: &CopyOptions,
) -> Result<(), String> {
    let node = fs.get_node(id).map_err(|e| e.to_string())?;
    if node.kind().is_symlink() && options.preserve_links {
        // Recreate the link verbatim instead of pulling its target.
        if let NodeKind::Symlink { target } = node.kind() {
            create_local_symlink(target.path(), to)
                .await
                .map_err(|e| e.to_string())?;
        }
        return Ok(());
    }
    if !node.kind().is_directory() {
        let bytes = fs
            .read_node(cocomo_lib::FileId::new(*id.get()), None)
            .await
            .map_err(|e| e.to_string())?;
        fs_err::tokio::write(to, bytes)
            .await
            .map_err(|e| e.to_string())?;
        if options.preserve_timestamps {
            preserve_modified(to, node.metadata().modified).await;
        }
        return Ok(());
    }
    let dir = DirId::new(*id.get());
    fs.read_dir_node(dir).await.map_err(|e| e.to_string())?;
    let names: Vec<OsString> = fs
        .get_node(id)
        .map_err(|e| e.to_string())?
        .kind()
        .children()
        .map(|children| children.to_vec())
        .unwrap_or_default();
    fs_err::tokio::create_dir_all(to)
        .await
        .map_err(|e| e.to_string())?;
    for name in names {
        let child_path = node.path().join(&name);
        let child = fs
            .resolve_path(&child_path)
            .await
            .map_err(|e| e.to_string())?;
        Box::pin(pull_node(fs, child, &to.join(name), options)).await?;
    }
    // The directory's own time goes last: writing the children above
    // bumped it.
    if options.preserve_timestamps {
        preserve_modified(to, node.metadata().modified).await;
    }
    Ok(())
}

/// Best-effort restore of a provider node's modification time onto the
/// local `path`, running the blocking timestamp update off the async
/// workers. Directories are opened read-only (a write open fails on
/// macOS), as in [`open_and_set_modified`].
async fn preserve_modified(
    path: &Path,
    modified: chrono::DateTime<chrono::Utc>,
) {
    let path = path.to_path_buf();
    let modified: SystemTime = modified.into();
    let _ = tokio::task::spawn_blocking(move || {
        let is_dir = fs_err::metadata(&path).is_ok_and(|m| m.is_dir());
        let _ = open_and_set_modified(&path, is_dir, modified);
    })
    .await;
}

/// Copy a file, symlink, or directory tree to `to`, honoring `options`.
///
/// With `preserve_links` a symlink is recreated as a symlink; otherwise
/// the linked file or tree is copied instead (the behavior from before
/// the copy options existed). Timestamps and mode bits are best-effort:
/// the destination is complete even where the platform refuses to
/// restore them.
pub(crate) async fn copy_tree(
    from: &Path,
    to: &Path,
    options: &CopyOptions,
) -> std::io::Result<()> {
    let meta = fs_err::tokio::symlink_metadata(from).await?;
    copy_tree_at(from, to, &meta, options).await
}

/// [`copy_tree`] over a source whose metadata is already known.
async fn copy_tree_at(
    from: &Path,
    to: &Path,
    meta: &Metadata,
    options: &CopyOptions,
) -> std::io::Result<()> {
    if meta.file_type().is_symlink() {
        if options.preserve_links {
            let target = fs_err::tokio::read_link(from).await?;
            create_local_symlink(&target, to).await?;
            if options.preserve_timestamps {
                preserve_timestamps(to, meta).await;
            }
            return Ok(());
        }
        // Dereference: `canonicalize` resolves every link, so the target
        // is never a symlink and cannot re-enter the link branch.
        let target = fs_err::tokio::canonicalize(from).await?;
        let target_meta = fs_err::tokio::symlink_metadata(&target).await?;
        return Box::pin(copy_tree_at(&target, to, &target_meta, options))
            .await;
    }
    if meta.is_dir() {
        fs_err::tokio::create_dir_all(to).await?;
        let mut entries = fs_err::tokio::read_dir(from).await?;
        while let Some(entry) = entries.next_entry().await? {
            let name = entry.file_name();
            Box::pin(copy_tree(&entry.path(), &to.join(name), options))
                .await?;
        }
    } else {
        // Content-only copy: `std::fs::copy` also duplicates mode and (on
        // macOS, via `copyfile`) timestamps and xattrs, which would
        // silently override the `preserve_*` options applied below.
        let mut reader = fs_err::tokio::File::open(from).await?;
        let mut writer = fs_err::tokio::File::create(to).await?;
        tokio::io::copy(&mut reader, &mut writer).await?;
    }
    // Attributes go last: writing the children above bumped a directory's
    // own mtime, and a restrictive source mode applied first would block
    // the child copies.
    if options.preserve_timestamps {
        preserve_timestamps(to, meta).await;
    }
    if options.preserve_mode {
        preserve_mode(to, meta);
    }
    Ok(())
}

/// Create a symlink at `link` pointing at `target`, verbatim.
///
/// On Windows the link flavor is picked from what the target currently
/// is; a missing target is treated as a file link.
async fn create_local_symlink(
    target: &Path,
    link: &Path,
) -> std::io::Result<()> {
    #[cfg(unix)]
    let created = fs_err::tokio::symlink(target, link).await;
    #[cfg(windows)]
    let created = if fs_err::tokio::metadata(target)
        .await
        .is_ok_and(|m| m.is_dir())
    {
        fs_err::tokio::symlink_dir(target, link).await
    } else {
        fs_err::tokio::symlink_file(target, link).await
    };
    created
}

/// Best-effort restore of the timestamps `meta` describes onto `dst`.
///
/// `meta` must describe `dst`'s source itself (from `symlink_metadata`)
/// so a symlink is timed without touching its target. Timestamps the
/// source does not expose are skipped; the creation time has no portable
/// setter and is not restored. The blocking timestamp update runs off the
/// async workers.
async fn preserve_timestamps(dst: &Path, meta: &Metadata) {
    let atime = meta.accessed().ok();
    let mtime = meta.modified().ok();
    let is_symlink = meta.is_symlink();
    let dst = dst.to_path_buf();
    let _ = tokio::task::spawn_blocking(move || {
        let mut times = std::fs::FileTimes::new();
        if let Some(a) = atime {
            times = times.set_accessed(a);
        }
        if let Some(m) = mtime {
            times = times.set_modified(m);
        }
        let set = match (atime, mtime) {
            (None, None) => Ok(()),
            (Some(_), Some(_)) if is_symlink => {
                std::fs::set_times_nofollow(&dst, times)
            }
            // A filesystem that hides one timestamp must still not block
            // restoring the other; symlinks only expose both times
            // together.
            _ if !is_symlink => std::fs::set_times(&dst, times),
            _ => Ok(()),
        };
        let _ = set;
    })
    .await;
}

/// Best-effort copy of the source mode bits onto `dst`.
///
/// Mode bits the kernel rejects are skipped, never fatal. ACLs and
/// extended attributes are carried by the transfer engine's copy; this
/// context-menu fallback restores the mode bits only.
fn preserve_mode(dst: &Path, meta: &Metadata) {
    let _ = fs_err::set_permissions(dst, meta.permissions());
}

/// Spawn the platform's "open this path" helper.
///
/// The same command backs both operations: on macOS and Linux `open` /
/// `xdg-open` shows a folder in the file manager and opens a file in its
/// associated application; on Windows `explorer` does the same.
fn open_via_os(
    path: &std::path::Path,
    what: &str,
) -> std::result::Result<(), String> {
    let mut command = {
        #[cfg(target_os = "macos")]
        {
            let mut c = std::process::Command::new("open");
            c.arg(path);
            c
        }
        #[cfg(target_os = "linux")]
        {
            let mut c = std::process::Command::new("xdg-open");
            c.arg(path);
            c
        }
        #[cfg(target_os = "windows")]
        {
            let mut c = std::process::Command::new("explorer");
            c.arg(path);
            c
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows"
        )))]
        {
            let _ = (path, what);
            return Err(format!(
                "Opening a {what} is not supported on this platform"
            ));
        }
    };
    command
        .spawn()
        .map_err(|e| format!("Couldn't open the {what}: {e}"))?;
    Ok(())
}

/// Open `endpoint` in the platform's file explorer with the entry
/// selected.
///
/// A native shell context menu cannot be invoked from a third-party
/// application (it requires a shell extension, see the spec's platform
/// limits), so the closest platform-correct command is a reveal that
/// selects the item. Remote sides have no local path to reveal and
/// report that clearly.
pub(crate) fn reveal_in_explorer(endpoint: &Endpoint) -> FsResult {
    if !endpoint.is_local() {
        return Err("Reveal is only supported for local folders".into());
    }
    let path = endpoint.path();
    let mut command = {
        #[cfg(target_os = "macos")]
        {
            // `-R` reveals the item in Finder with it selected.
            let mut c = std::process::Command::new("open");
            c.arg("-R").arg(path);
            c
        }
        #[cfg(target_os = "windows")]
        {
            // `/select,` opens the parent with the item highlighted; the
            // flag and path are one argument with Windows separators.
            let mut c = std::process::Command::new("explorer");
            c.arg(format!("/select,{}", path.display()));
            c
        }
        #[cfg(target_os = "linux")]
        {
            // No desktop-neutral selection flag exists, so the closest
            // fallback opens the containing folder.
            let mut c = std::process::Command::new("xdg-open");
            c.arg(path.parent().unwrap_or(path));
            c
        }
        #[cfg(not(any(
            target_os = "macos",
            target_os = "linux",
            target_os = "windows"
        )))]
        {
            return Err("Reveal is not supported on this platform".into());
        }
    };
    command
        .spawn()
        .map_err(|e| format!("Couldn't reveal the folder: {e}"))?;
    Ok(())
}

/// The reveal command's label in the platform's own vocabulary.
///
/// The command means the same thing everywhere; only the file manager's
/// name differs, so the row menu and the command palette use the name
/// the user's OS actually gives it.
pub(crate) fn reveal_label() -> &'static str {
    #[cfg(target_os = "macos")]
    {
        "Reveal in Finder"
    }
    #[cfg(target_os = "windows")]
    {
        "Show in Explorer"
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        "Open in Files"
    }
}

/// Open `endpoint` with the operating system's associated application.
///
/// Files launch their registered handler; folders open in the file
/// manager (the closest an OS opener gets to "reveal" without extra
/// per-platform flags).
pub(crate) fn open_with_associated_app(endpoint: &Endpoint) -> FsResult {
    open_via_os(endpoint.path(), "file")
}

#[cfg(test)]
mod tests {
    use std::{
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    use tokio::runtime::Runtime;

    use super::*;

    /// A fresh temporary directory, removed when the test ends.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new(tag: &str) -> Self {
            let path = std::env::temp_dir()
                .join(format!("cocomo-fsops-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&path);
            std::fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn runtime() -> Runtime {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
    }

    fn set_timestamp(path: &Path, is_dir: bool, time: SystemTime) {
        let mut options = std::fs::File::options();
        if is_dir {
            options.read(true);
        } else {
            options.write(true);
        }
        options.open(path).unwrap().set_modified(time).unwrap();
    }

    /// Update the modification time of `path` on the blocking pool.
    async fn set_modified(
        path: &Path,
        is_dir: bool,
        modified: SystemTime,
    ) -> std::io::Result<()> {
        let path = path.to_path_buf();
        tokio::task::spawn_blocking(move || {
            open_and_set_modified(&path, is_dir, modified)
        })
        .await
        .map_err(std::io::Error::other)?
    }

    /// Run `operation` on a runtime whose sole blocking thread is held
    /// until another task has been polled, proving the operation yields
    /// while its blocking work runs.
    async fn assert_progress<T, Fut, F>(operation: F, what: &str) -> T
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = T>,
    {
        let (started_tx, started_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let blocker = tokio::task::spawn_blocking(move || {
            let _ = started_tx.send(());
            let _ =
                release_rx.recv_timeout(std::time::Duration::from_millis(500));
        });
        started_rx.await.unwrap();

        let ticks = Arc::new(AtomicUsize::new(0));
        let ticks_task = Arc::clone(&ticks);
        let ticker = tokio::spawn(async move {
            let mut release = Some(release_tx);
            loop {
                ticks_task.fetch_add(1, Ordering::SeqCst);
                if let Some(tx) = release.take() {
                    let _ = tx.send(());
                }
                tokio::task::yield_now().await;
            }
        });

        let result = operation().await;
        let observed = ticks.load(Ordering::SeqCst);
        ticker.abort();
        blocker.await.unwrap();
        assert!(observed > 0, "other task made no progress while {what}");
        result
    }

    #[test]
    fn reveal_names_the_platform_file_manager() {
        assert!(!reveal_label().is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_recreates_symlinks_by_default() {
        let dir = TempDir::new("links");
        let rt = runtime();
        std::fs::create_dir_all(dir.0.join("src")).unwrap();
        std::fs::write(dir.0.join("src/file.txt"), b"content").unwrap();
        std::os::unix::fs::symlink("file.txt", dir.0.join("src/link.txt"))
            .unwrap();
        rt.block_on(copy_tree(
            &dir.0.join("src"),
            &dir.0.join("dst"),
            &CopyOptions::default(),
        ))
        .unwrap();
        let link = dir.0.join("dst/link.txt");
        assert!(
            std::fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "the default options must not dereference the link"
        );
        assert_eq!(std::fs::read_link(&link).unwrap(), Path::new("file.txt"));
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_follows_symlinks_when_links_are_not_preserved() {
        let dir = TempDir::new("follow-links");
        let rt = runtime();
        std::fs::write(dir.0.join("src.txt"), b"content").unwrap();
        std::os::unix::fs::symlink("src.txt", dir.0.join("link.txt")).unwrap();
        let options = CopyOptions {
            preserve_links: false,
            ..CopyOptions::default()
        };
        rt.block_on(copy_tree(
            &dir.0.join("link.txt"),
            &dir.0.join("dst.txt"),
            &options,
        ))
        .unwrap();
        assert!(
            !std::fs::symlink_metadata(dir.0.join("dst.txt"))
                .unwrap()
                .file_type()
                .is_symlink(),
            "without preserve_links the copy holds the linked content"
        );
        assert_eq!(std::fs::read(dir.0.join("dst.txt")).unwrap(), b"content");
    }

    #[test]
    fn copy_tree_restores_timestamps_only_when_asked() {
        let dir = TempDir::new("times");
        let rt = runtime();
        let src = dir.0.join("src.txt");
        std::fs::write(&src, b"x").unwrap();
        let old = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000);
        std::fs::File::options()
            .write(true)
            .open(&src)
            .unwrap()
            .set_modified(old)
            .unwrap();
        rt.block_on(copy_tree(
            &src,
            &dir.0.join("kept.txt"),
            &CopyOptions::default(),
        ))
        .unwrap();
        assert_eq!(
            std::fs::metadata(dir.0.join("kept.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            old,
            "timestamps are preserved by default"
        );
        let options = CopyOptions {
            preserve_timestamps: false,
            ..CopyOptions::default()
        };
        rt.block_on(copy_tree(&src, &dir.0.join("fresh.txt"), &options))
            .unwrap();
        assert_ne!(
            std::fs::metadata(dir.0.join("fresh.txt"))
                .unwrap()
                .modified()
                .unwrap(),
            old,
            "without preserve_timestamps the copy is freshly timed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn copy_tree_carries_mode_bits_when_preserved() {
        use std::os::unix::fs::PermissionsExt;

        let dir = TempDir::new("mode");
        let rt = runtime();
        let src = dir.0.join("src.sh");
        std::fs::write(&src, b"#!/bin/sh\n").unwrap();
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o750))
            .unwrap();
        let options = CopyOptions {
            preserve_mode: true,
            ..CopyOptions::default()
        };
        rt.block_on(copy_tree(&src, &dir.0.join("kept.sh"), &options))
            .unwrap();
        assert_eq!(
            std::fs::metadata(dir.0.join("kept.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o750,
            "preserve_mode must carry the source mode bits"
        );
    }

    #[test]
    fn preserve_modified_restores_file_and_directory_timestamps() {
        let dir = TempDir::new("preserve-modified");
        let rt = runtime();
        let old = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000);
        let file = dir.0.join("file.txt");
        let sub = dir.0.join("sub");
        std::fs::write(&file, b"x").unwrap();
        std::fs::create_dir(&sub).unwrap();

        for path in [&file, &sub] {
            let modified = chrono::DateTime::<chrono::Utc>::from(old);
            rt.block_on(preserve_modified(path, modified));
            assert_eq!(
                std::fs::metadata(path).unwrap().modified().unwrap(),
                old,
                "preserve_modified did not restore the timestamp of {}",
                path.display()
            );
        }
    }

    #[test]
    fn copy_tree_restores_directory_timestamps_after_writing_children() {
        let dir = TempDir::new("dir-times");
        let rt = runtime();
        let src = dir.0.join("src");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("child.txt"), b"x").unwrap();
        let old = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000);
        set_timestamp(&src, true, old);
        let dst = dir.0.join("dst");
        rt.block_on(copy_tree(&src, &dst, &CopyOptions::default()))
            .unwrap();
        assert_eq!(
            std::fs::metadata(&dst).unwrap().modified().unwrap(),
            old,
            "the directory timestamp must survive writing its children"
        );
    }

    #[test]
    fn timestamp_updates_yield_on_single_thread_runtime() {
        let dir = TempDir::new("yield-times");
        let file = dir.0.join("file.txt");
        let sub = dir.0.join("sub");
        std::fs::write(&file, b"x").unwrap();
        std::fs::create_dir(&sub).unwrap();
        let old = std::time::UNIX_EPOCH
            + std::time::Duration::from_secs(1_700_000_000);
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .expect("tokio runtime");
        rt.block_on(async {
            assert_progress(
                || set_modified(&file, false, old),
                "setting a timestamp",
            )
            .await
            .unwrap();

            let modified = chrono::DateTime::<chrono::Utc>::from(old);
            assert_progress(
                || preserve_modified(&sub, modified),
                "restoring a timestamp",
            )
            .await;
        });
    }
}
