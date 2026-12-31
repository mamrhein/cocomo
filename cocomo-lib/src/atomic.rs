// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Atomic file replacement shared by every persistence path.
//!
//! Writing straight to a destination is not durable: a crash, a full disk,
//! or a denied `write` halfway through leaves the reader with a truncated
//! or half-patched file. Every module that persists state therefore writes
//! through [`TempTarget`] instead: an unguessable temporary file next to the
//! target, flushed to stable storage, then renamed over the destination.
//! `rename` is atomic within one filesystem, so a reader observes either the
//! previous content or the new content, never a mixture of the two, and a
//! failed write leaves the target untouched.
//!
//! The module also owns the permission policy. A replacement keeps the mode
//! the target had ([`FilePermissions::Preserve`], the right policy for user
//! files), while internal state such as profiles, sessions, snapshots, and
//! workspaces is written owner-read/write only
//! ([`FilePermissions::Private`]) because those files expose local paths and
//! encrypted secrets.

use std::{
    ffi::{OsStr, OsString},
    fs, io,
    path::{Path, PathBuf},
};

use getrandom::{SysRng, rand_core::TryRng};

// ---------------------------------------------------------------------------
// Permission policy
// ---------------------------------------------------------------------------

/// The mode an atomically written file ends up with.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FilePermissions {
    /// Keep the mode of the file being replaced, plus its ACLs and extended
    /// attributes; a brand-new file becomes owner-read/write only (0600).
    ///
    /// The right policy for user files: a rewrite must not quietly widen or
    /// narrow who may read them.
    Preserve,
    /// Force 0600, whatever the previous file allowed.
    ///
    /// The right policy for internal state, whose content (local paths,
    /// encrypted secrets) is not meant for other users of the machine. The
    /// result is verified, so a filesystem that ignores permission bits
    /// fails the write instead of silently exposing the content.
    Private,
}

// ---------------------------------------------------------------------------
// Temporary file
// ---------------------------------------------------------------------------

/// An atomic write in progress: an unguessable temporary file next to the
/// target plus the attributes of the file it replaces.
///
/// The temp file is opened with `create_new` (`O_EXCL`) under a name that
/// cannot be guessed, so neither a pre-created file nor a planted symlink
/// at that name is ever truncated or followed. Its content lives under
/// owner-read/write mode until [`TempTarget::commit`] renames it into
/// place, so a concurrent reader never sees a partial file and never sees
/// the new content under a looser mode than the target had.
pub(crate) struct TempTarget {
    /// Path of the temporary file, in the target's parent directory.
    path: PathBuf,
    /// Final destination of the rename.
    target: PathBuf,
    /// Attributes of the file being replaced, captured before the temp
    /// file was created, or `None` when the target does not exist yet.
    source: Option<fs::Metadata>,
    /// Permission policy applied at [`TempTarget::commit`].
    perms: FilePermissions,
}

impl TempTarget {
    /// Create a fresh temporary file for an atomic write of `target`.
    ///
    /// Returns the temp file handle together with the bookkeeping needed
    /// to publish or discard it.
    pub(crate) fn create(
        target: &Path,
        perms: FilePermissions,
    ) -> io::Result<(Self, fs_err::File)> {
        let parent = match target.parent() {
            Some(p) if !p.as_os_str().is_empty() => p.to_path_buf(),
            _ => PathBuf::from("."),
        };
        // The attributes of whatever the path currently holds. A symlink
        // is described by its own metadata: the rename below replaces the
        // link, it never writes through it.
        let source = match fs_err::symlink_metadata(target) {
            Ok(meta) => Some(meta),
            Err(e) if e.kind() == io::ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };

        let base_name =
            target.file_name().unwrap_or_else(|| OsStr::new("cocomo"));
        // A collision is practically impossible with a 128-bit random
        // suffix, but `create_new` refuses to clobber instead of silently
        // winning the race, so retry with a fresh name.
        let mut last_err = None;
        for _ in 0..4 {
            let suffix = temp_file_name(base_name)?;
            let path = parent.join(suffix);
            let mut opts = fs_err::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use fs_err::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600).custom_flags(O_NOFOLLOW);
            }
            match opts.open(&path) {
                Ok(file) => {
                    return Ok((
                        Self {
                            path,
                            target: target.to_path_buf(),
                            source,
                            perms,
                        },
                        file,
                    ));
                }
                Err(e) => {
                    if e.kind() != io::ErrorKind::AlreadyExists {
                        return Err(e);
                    }
                    last_err = Some(e);
                }
            }
        }
        Err(last_err.unwrap_or_else(|| {
            io::Error::new(
                io::ErrorKind::AlreadyExists,
                "temporary file name collision",
            )
        }))
    }

    /// Path of the temporary file.
    #[cfg(test)]
    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// Rename the temporary file over the target, the atomic publication
    /// point of the write.
    pub(crate) fn commit(&self) -> io::Result<()> {
        self.apply_permissions();
        match fs_err::rename(&self.path, &self.target) {
            Ok(()) => {
                #[cfg(unix)]
                if self.perms == FilePermissions::Private {
                    // A filesystem without POSIX permission bits (a FAT
                    // volume, some network mounts) would have exposed the
                    // content, so report the write as failed rather than
                    // trusted.
                    verify_owner_only(&self.target)?;
                }
                Ok(())
            }
            Err(e) => {
                // A rename that cannot happen (the target is a directory,
                // say) must not leave the temp file for the next scan.
                self.cleanup();
                Err(e)
            }
        }
    }

    /// Discard the temporary file after a failed write.
    ///
    /// Best-effort: the target was not touched, so a leftover temp file is
    /// noise, never corruption.
    pub(crate) fn cleanup(&self) {
        let _ = fs_err::remove_file(&self.path);
    }

    /// Give the temp file the access attributes the target must end up with.
    ///
    /// A replacement keeps the mode, ACLs, and extended attributes the
    /// target had; a new file stays owner-read/write only, as does any file
    /// under [`FilePermissions::Private`]. Failures are skipped: a
    /// filesystem without xattrs or permission bits must not fail the write
    /// that is already complete.
    fn apply_permissions(&self) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let preserved = match self.perms {
                FilePermissions::Preserve => self
                    .source
                    .as_ref()
                    .map(|m| m.permissions().mode() & 0o7777),
                FilePermissions::Private => None,
            };
            let mode = preserved.unwrap_or(0o600);
            // The mode passed to `open` is masked by the umask, so the
            // intended bits are set explicitly here.
            let _ = fs_err::set_permissions(
                &self.path,
                fs::Permissions::from_mode(mode),
            );
            if preserved.is_some()
                && self.source.as_ref().is_some_and(|m| m.is_file())
            {
                copy_xattrs(&self.target, &self.path);
            }
        }
        #[cfg(not(unix))]
        match (self.perms, &self.source) {
            // Only the read-only flag is representable on this platform.
            (FilePermissions::Preserve, Some(meta)) => {
                let _ =
                    fs_err::set_permissions(&self.path, meta.permissions());
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------
// Whole-content helpers
// ---------------------------------------------------------------------------

/// Write `data` to `path` atomically, following `perms`.
///
/// The target is either left untouched or replaced in full; a failure
/// removes the temporary file and returns the error.
pub(crate) fn write_atomic(
    path: &Path,
    data: &[u8],
    perms: FilePermissions,
) -> io::Result<()> {
    let (temp, mut file) = TempTarget::create(path, perms)?;
    let written = (|| -> io::Result<()> {
        use std::io::Write;
        file.write_all(data)?;
        file.flush()?;
        // The content must be on stable storage before the rename
        // publishes it as the target.
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = written {
        // The target was never touched, so a failed write leaves it intact
        // and no half-written temp file behind.
        temp.cleanup();
        return Err(e);
    }
    temp.commit()
}

/// Write `data` to `path` atomically, following `perms`.
///
/// The public entry point of the atomic write policy for frontends
/// persisting whole user files (CLI reports, exported comparisons): the
/// target is left untouched or replaced in full, a symlink at the
/// destination is replaced rather than followed, and the mode of an
/// existing target is preserved under [`FilePermissions::Preserve`].
pub async fn write_file_atomic(
    path: &Path,
    data: &[u8],
    perms: FilePermissions,
) -> io::Result<()> {
    write_atomic_async(path, data.to_vec(), perms).await
}

/// Async flavor of [`write_atomic`].
///
/// The filesystem calls block, hence the blocking pool: a save from a
/// frontend must not park a runtime worker.
pub(crate) async fn write_atomic_async(
    path: &Path,
    data: Vec<u8>,
    perms: FilePermissions,
) -> io::Result<()> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || write_atomic(&path, &data, perms))
        .await
        .map_err(io::Error::other)?
}

/// Create a directory (and its parents) with owner-only permissions.
///
/// The state directory holds private files, so it must not be readable by
/// anyone else, not even momentarily while a file is being created. On
/// Windows this falls back to the default ACL, which already restricts the
/// per-user application directories.
pub(crate) fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        // `DirBuilder` has no stable recursive mode, and `fs::create_dir_all`
        // would apply the process umask to every directory it creates.
        let mut created = PathBuf::new();
        for component in dir.components() {
            created.push(component);
            if created.is_dir() {
                continue;
            }
            // `fs_err` has no `DirBuilder`, hence the plain `std` one.
            if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&created)
            {
                // Tolerate a concurrent creator, but not a plain file that
                // happens to sit where the directory belongs.
                if !created.is_dir() {
                    return Err(e);
                }
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs_err::create_dir_all(dir)
    }
}

/// Build an unguessable temporary file name for the node `base_name`.
///
/// The name stays hidden (leading dot) and keeps the target's name for
/// debugging, but the random suffix is what keeps a shared directory safe:
/// an attacker cannot pre-create the path we are about to open.
fn temp_file_name(base_name: &OsStr) -> io::Result<OsString> {
    let mut random = [0u8; 16];
    SysRng
        .try_fill_bytes(&mut random)
        .map_err(|e| io::Error::other(format!("no entropy available: {e}")))?;
    let mut name = OsString::from(".cocomo-");
    name.push(base_name);
    name.push(".");
    name.push(hex::encode(random));
    Ok(name)
}

/// The `O_NOFOLLOW` flag of the platform, where it is known.
///
/// `O_EXCL` alone already refuses a path that exists, symlink included; the
/// flag additionally pins the open to the last path component, so a path
/// swap between the collision check and the open cannot redirect the write
/// to a different inode.
///
/// The values are the platform headers' (`asm-generic/fcntl.h` on Linux
/// and Android, `sys/fcntl.h` on the BSDs and Apple platforms, which spells
/// `O_NOFOLLOW` as `0x100`): an unknown bit is not ignored by `open`, it
/// fails the whole call with `EINVAL`, so a mistyped constant turns every
/// atomic write into an error.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const O_NOFOLLOW: i32 = 0o400000;
/// Whether the platform offers a usable `O_NOFOLLOW` open flag.
///
/// Where it is absent the kernel cannot refuse a symlink at open time, so
/// callers protecting a destination path must pre-check it with
/// `symlink_metadata` and accept the remaining check-to-open race window.
#[cfg(any(target_os = "linux", target_os = "android"))]
pub(crate) const HAS_O_NOFOLLOW: bool = true;

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
pub(crate) const O_NOFOLLOW: i32 = 0o400;
#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "tvos",
    target_os = "watchos",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly"
))]
pub(crate) const HAS_O_NOFOLLOW: bool = true;

#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))
))]
pub(crate) const O_NOFOLLOW: i32 = 0;
#[cfg(all(
    unix,
    not(any(
        target_os = "linux",
        target_os = "android",
        target_os = "macos",
        target_os = "ios",
        target_os = "tvos",
        target_os = "watchos",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly"
    ))
))]
pub(crate) const HAS_O_NOFOLLOW: bool = false;

#[cfg(windows)]
pub(crate) const HAS_O_NOFOLLOW: bool = false;

/// Verify that a private file ended up owner-read/write only.
#[cfg(unix)]
fn verify_owner_only(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs_err::metadata(path)?.permissions().mode() & 0o777;
    if mode != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is {:04o}, not owner-read/write only (0600); its \
                 filesystem does not support POSIX permissions",
                path.display(),
                mode
            ),
        ));
    }
    Ok(())
}

/// Copy user extended attributes and POSIX ACLs from `src` to `dst`.
///
/// Used by [`TempTarget::apply_permissions`] so that a replacement keeps
/// the ACLs of the file it replaces. Best-effort: the write itself has
/// already succeeded and a filesystem without xattrs must not fail it.
#[cfg(unix)]
pub(crate) fn copy_xattrs(src: &Path, dst: &Path) {
    const ACL_XATTRS: [&str; 2] =
        ["system.posix_acl_access", "system.posix_acl_default"];
    let Ok(names) = xattr::list(src) else { return };
    for name in names {
        let name_str = name.to_string_lossy();
        let copyable = name_str.starts_with("user.")
            || ACL_XATTRS.contains(&name_str.as_ref());
        if !copyable {
            continue;
        }
        if let Ok(Some(value)) = xattr::get(src, &name) {
            let _ = xattr::set(dst, &name, &value);
        }
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[cfg(unix)]
    fn mode_of(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs_err::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn write_atomic_creates_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");

        write_atomic(&path, b"hello", FilePermissions::Preserve).unwrap();

        assert_eq!(fs_err::read(&path).unwrap(), b"hello");
        // Only the target remains, no temporary file.
        assert_eq!(fs_err::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[test]
    fn write_atomic_replaces_previous_content() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");
        write_atomic(&path, b"first", FilePermissions::Preserve).unwrap();

        write_atomic(&path, b"second", FilePermissions::Preserve).unwrap();

        assert_eq!(fs_err::read(&path).unwrap(), b"second");
        assert_eq!(fs_err::read_dir(dir.path()).unwrap().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_preserves_target_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");
        write_atomic(&path, b"first", FilePermissions::Preserve).unwrap();
        fs_err::set_permissions(&path, fs::Permissions::from_mode(0o640))
            .unwrap();

        write_atomic(&path, b"second", FilePermissions::Preserve).unwrap();

        assert_eq!(mode_of(&path), 0o640);
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_private_overrides_existing_mode() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("state.toml");
        fs_err::write(&path, b"public").unwrap();
        fs_err::set_permissions(&path, fs::Permissions::from_mode(0o644))
            .unwrap();

        write_atomic(&path, b"private", FilePermissions::Private).unwrap();

        assert_eq!(mode_of(&path), 0o600);
        assert_eq!(fs_err::read(&path).unwrap(), b"private");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_new_file_is_private() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");

        write_atomic(&path, b"hello", FilePermissions::Preserve).unwrap();

        // A new user file has no mode to preserve, so it stays private
        // instead of inheriting a permissive umask.
        assert_eq!(mode_of(&path), 0o600);
    }

    #[test]
    fn write_atomic_failure_leaves_target_and_removes_temp() {
        let dir = tempfile::tempdir().unwrap();
        // A directory cannot be replaced by a rename of a file, so the
        // write fails after the temp file exists.
        let target = dir.path().join("sub");
        fs_err::create_dir(&target).unwrap();
        fs_err::write(target.join("keep.txt"), b"keep").unwrap();

        let result = write_atomic(&target, b"new", FilePermissions::Preserve);

        assert!(result.is_err());
        assert!(target.is_dir());
        assert_eq!(
            fs_err::read_dir(dir.path())
                .unwrap()
                .filter_map(|e| e.ok())
                .filter(|e| e.path() != target)
                .count(),
            0,
            "the failed write must not leave a temp file behind"
        );
    }

    #[test]
    fn write_atomic_failure_in_unwritable_dir_keeps_target() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");
        write_atomic(&path, b"first", FilePermissions::Preserve).unwrap();
        // Opening the existing file for writing would succeed, but no temp
        // file can be created, so the whole write fails.
        fs_err::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))
            .unwrap();

        let result = write_atomic(&path, b"second", FilePermissions::Preserve);
        fs_err::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .unwrap();

        assert!(result.is_err());
        assert_eq!(fs_err::read(&path).unwrap(), b"first");
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_replaces_symlink_instead_of_following_it() {
        let dir = tempfile::tempdir().unwrap();
        let real = dir.path().join("real.txt");
        fs_err::write(&real, b"original").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();

        write_atomic(&link, b"new", FilePermissions::Preserve).unwrap();

        // The link itself was replaced; its former target is untouched.
        assert_eq!(fs_err::read_to_string(&real).unwrap(), "original");
        assert!(
            !fs_err::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs_err::read(&link).unwrap(), b"new");
    }

    #[cfg(unix)]
    #[test]
    fn create_private_dir_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let created = dir.path().join("state/nested");

        create_private_dir(&created).unwrap();

        assert!(created.is_dir());
        // The parent already exists and keeps its mode; only new
        // directories are created owner-only.
        assert_eq!(mode_of(&created), 0o700);
    }

    #[tokio::test]
    async fn write_atomic_async_matches_sync_behavior() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.txt");

        write_atomic_async(
            &path,
            b"async".to_vec(),
            FilePermissions::Preserve,
        )
        .await
        .unwrap();

        assert_eq!(fs_err::read(&path).unwrap(), b"async");
    }
}
