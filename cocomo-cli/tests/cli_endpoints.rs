// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Integration tests for endpoint resolution in the COCOMO CLI: endpoint
//! URL and bare-path formats are parsed at the argument level, mixed
//! (cross-provider) pairs resolve per side and reach I/O, the
//! scaffolding `s3` and `webdav` schemes are gated with a clean error
//! instead of a panic, and remote endpoints without credentials fail
//! rather than resolving anonymously (OQ3).

use std::{
    env, fs,
    path::{Path, PathBuf},
    time::Duration,
};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cmd() -> Command {
    Command::cargo_bin("cocomo-cli").unwrap()
}

/// Turn into a `file://` URL argument as a user would type it.
fn file_url(path: impl AsRef<Path>) -> String {
    format!("file://{}", path.as_ref().display())
}

/// Create a temp directory with two directory trees that differ in content.
fn create_test_dirs() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_ep").unwrap();

    let left = dir.path().join("left");
    let right = dir.path().join("right");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();

    // Identical file.
    fs::write(left.join("same.txt"), "hello\n").unwrap();
    fs::write(right.join("same.txt"), "hello\n").unwrap();

    // Different content.
    fs::write(left.join("diff.txt"), "world\n").unwrap();
    fs::write(right.join("diff.txt"), "changed\n").unwrap();

    // Left-only file.
    fs::write(left.join("only_left.txt"), "left content\n").unwrap();

    // Right-only file.
    fs::write(right.join("only_right.txt"), "right content\n").unwrap();

    dir
}

/// Create two identical text files in a fresh temp directory.
fn create_same_text_files() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_ep_same").unwrap();
    fs::write(dir.path().join("a.txt"), "identical content\n").unwrap();
    fs::write(dir.path().join("b.txt"), "identical content\n").unwrap();
    dir
}

// ---------------------------------------------------------------------------
// Cross-provider pairs: mixed pairs resolve per side and reach I/O
// ---------------------------------------------------------------------------

mod cross_provider_pairs {
    use super::*;

    #[test]
    fn local_vs_remote_pair_reaches_remote_auth() {
        // The mixed pair passes the endpoint check and resolves per
        // side; the remote side fails credential resolution (no TTY, no
        // secret) instead of a cross-provider refusal. The `.invalid`
        // host is unreachable by design (RFC 6761), which keeps the run
        // bounded even if the environment does supply a
        // `COCOMO_FTP_PASSWORD`.
        cmd()
            .env_remove("COCOMO_FTP_USER")
            .env_remove("COCOMO_FTP_PASSWORD")
            .timeout(Duration::from_secs(30))
            .args(["dir", "compare", "./src", "ftps://ftp.invalid/pub/src"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("authentication required"))
            .stderr(predicate::str::contains("cross-provider").not());
    }

    #[test]
    fn remote_vs_local_sync_reaches_remote_auth() {
        cmd()
            .env_remove("COCOMO_FTP_USER")
            .env_remove("COCOMO_FTP_PASSWORD")
            .timeout(Duration::from_secs(30))
            .args([
                "dir",
                "sync",
                "ftps://ftp.invalid/pub/mirror",
                "./mirror",
                "--mirror-right",
                // Mirror operations need an explicit confirmation; without
                // it the usage gate would fire before endpoint resolution.
                "--yes",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("authentication required"))
            .stderr(predicate::str::contains("cross-provider").not());
    }

    #[test]
    fn two_remote_hosts_resolve_per_side() {
        // Different hosts address two providers, even under one scheme;
        // each side resolves on its own and the first fails credential
        // resolution.
        cmd()
            .env_remove("COCOMO_FTP_USER")
            .env_remove("COCOMO_FTP_PASSWORD")
            .timeout(Duration::from_secs(30))
            .args([
                "dir",
                "compare",
                "ftps://host-a.invalid/pub",
                "ftps://host-b.invalid/pub",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("authentication required"))
            .stderr(predicate::str::contains("different providers").not());
    }

    #[test]
    fn same_host_pair_shares_one_provider() {
        // Both URLs share an endpoint identity, so one provider instance
        // services both sides; the run fails on the credential resolution
        // instead (no TTY, no secret), never on a provider-count refusal.
        cmd()
            .env_remove("COCOMO_FTP_USER")
            .env_remove("COCOMO_FTP_PASSWORD")
            .timeout(Duration::from_secs(30))
            .args([
                "dir",
                "compare",
                "ftps://ftp.invalid/pub/a",
                "ftps://ftp.invalid/pub/b",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("authentication required"))
            .stderr(predicate::str::contains("cross-provider").not());
    }

    #[test]
    fn text_compare_resolves_its_sides_on_its_own() {
        // The text commands read each side through its own provider, so a
        // mixed pair is never refused as such; the remote side errors with
        // its own credential problem instead.
        let dir = create_same_text_files();
        cmd()
            .env_remove("COCOMO_FTP_USER")
            .env_remove("COCOMO_FTP_PASSWORD")
            .timeout(Duration::from_secs(30))
            .current_dir(dir.path())
            .args([
                "text",
                "compare",
                "ftps://ftp.invalid/pub/a.txt",
                "./a.txt",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("cross-provider").not());
        cmd()
            .env_remove("COCOMO_FTP_USER")
            .env_remove("COCOMO_FTP_PASSWORD")
            .timeout(Duration::from_secs(30))
            .current_dir(dir.path())
            .args([
                "text",
                "compare",
                "./a.txt",
                "ftps://ftp.invalid/pub/a.txt",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("cross-provider").not());
    }
}

// ---------------------------------------------------------------------------
// Gated schemes: unimplemented backends yield a clean error, never a panic
// ---------------------------------------------------------------------------

mod gated_schemes {
    use super::*;

    #[test]
    fn s3_pair_in_dir_compare_is_gated() {
        // Exit code 2 (not 101) also proves the gate is a clean error
        // rather than a panic: S3 has no provider at all, so nothing can
        // reach an unimplemented backend.
        cmd()
            .args([
                "dir",
                "compare",
                "s3://my-bucket/a/main.rs",
                "s3://my-bucket/b/main.rs",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "provider for scheme `s3` is not implemented yet",
            ));
    }

    #[test]
    fn s3_mixed_pair_in_text_diff_is_gated() {
        let dir = create_same_text_files();
        cmd()
            .current_dir(dir.path())
            .args([
                "text",
                "diff",
                "s3://my-bucket/a/main.rs",
                "file://./b.txt",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "provider for scheme `s3` is not implemented yet",
            ));
    }

    #[test]
    fn webdav_pair_is_gated() {
        cmd()
            .args([
                "dir",
                "compare",
                "webdav://host.invalid/pub",
                "webdav://host.invalid/pub",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "provider for scheme `webdav` is not implemented yet",
            ));
    }

    #[test]
    fn webdavs_sync_pair_is_gated() {
        cmd()
            .args([
                "dir",
                "sync",
                "--copy-right",
                "--dry-run",
                "webdavs://host.invalid/pub",
                "webdavs://host.invalid/pub",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains(
                "provider for scheme `webdavs` is not implemented yet",
            ));
    }

    #[test]
    fn unknown_scheme_is_rejected() {
        // A mistyped remote scheme must not silently resolve to a local
        // path.
        cmd()
            .args(["dir", "compare", "smb://host.invalid/share", "./local"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("unsupported URL scheme"));
    }
}

// ---------------------------------------------------------------------------
// Rejected endpoint formats (argv-level parsing)
// ---------------------------------------------------------------------------

mod rejected_endpoint_formats {
    use super::*;

    #[test]
    fn empty_argument_is_rejected() {
        cmd()
            .args(["dir", "compare", "", "./dst"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("empty URL"));
    }

    #[test]
    fn userinfo_in_url_is_rejected() {
        cmd()
            .args(["snapshot", "capture", "ftp://user:pass@ftp.invalid/pub"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("contains credentials"));
    }

    #[test]
    fn file_url_with_host_is_rejected() {
        cmd()
            .args(["dir", "compare", "file://host.invalid/tmp/x", "./local"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("invalid host"));
    }
}

// ---------------------------------------------------------------------------
// End-to-end runs through `file://` and bare-path endpoints
// ---------------------------------------------------------------------------

mod file_endpoints {
    use super::*;

    #[test]
    fn dir_compare_of_different_file_urls_exits_with_one() {
        let dir = create_test_dirs();
        cmd()
            .args([
                "dir",
                "compare",
                &file_url(dir.path().join("left")),
                &file_url(dir.path().join("right")),
            ])
            .assert()
            .code(1);
    }

    #[test]
    fn dir_compare_of_identical_endpoints_exits_with_zero() {
        let dir = create_test_dirs();
        let left = dir.path().join("left");
        // A `file://` URL and a bare path address the same provider, so
        // this pair is accepted (and identical, hence exit code `0`).
        cmd()
            .args(["dir", "compare", &file_url(&left), left.to_str().unwrap()])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("Summary:"));
    }

    #[test]
    fn relative_file_urls_are_accepted() {
        let dir = create_same_text_files();
        cmd()
            .current_dir(dir.path())
            .args(["text", "compare", "file://./a.txt", "file://./b.txt"])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("Files are identical."));
    }

    #[test]
    fn dir_sync_dry_run_with_file_urls() {
        let dir = create_test_dirs();
        cmd()
            .args([
                "dir",
                "sync",
                "--mirror-left",
                "--dry-run",
                &file_url(dir.path().join("left")),
                &file_url(dir.path().join("right")),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("[DRY RUN]"));
    }

    #[test]
    fn snapshot_capture_from_file_url() {
        let dir = TempDir::with_prefix("cocomo_ep_snap").unwrap();
        fs::create_dir_all(dir.path().join("src")).unwrap();
        fs::write(dir.path().join("src/a.txt"), "hello\n").unwrap();
        cmd()
            .current_dir(dir.path())
            .args(["snapshot", "capture", &file_url(dir.path().join("src"))])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("Snapshot captured"));
        assert!(dir.path().join("src.snap").exists());
    }
}

// ---------------------------------------------------------------------------
// ZIP endpoints: an argument addresses a location inside the archive
// ---------------------------------------------------------------------------

/// Write an archive named `name` into `dir`, holding `entries`, and return
/// its path.
fn write_zip(dir: &Path, name: &str, entries: &[(&str, &[u8])]) -> PathBuf {
    use std::io::Write;

    let path = dir.join(name);
    let mut zw = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    let opts = zip::write::SimpleFileOptions::default();
    for (entry, content) in entries {
        zw.start_file(*entry, opts).unwrap();
        zw.write_all(content).unwrap();
    }
    zw.finish().unwrap();
    path
}

mod zip_endpoints {
    use super::*;

    #[test]
    fn text_compare_of_a_zip_entry_reads_the_entry() {
        // The argument addresses `docs/file.txt` *inside* the archive; a
        // resolver returning the archive path instead would compare the
        // archive bytes and report a difference.
        let dir = TempDir::with_prefix("cocomo_ep_zip").unwrap();
        let archive =
            write_zip(dir.path(), "a.zip", &[("docs/file.txt", b"hello\n")]);
        fs::write(dir.path().join("file.txt"), "hello\n").unwrap();
        cmd()
            .current_dir(dir.path())
            .args([
                "text",
                "compare",
                &format!("zip://{}!/docs/file.txt", archive.display()),
                "./file.txt",
            ])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("Files are identical."));
    }

    #[test]
    fn dir_compare_surfaces_rejected_zip_entries_as_sanitized_warnings() {
        let dir = TempDir::with_prefix("cocomo_ep_zip_warn").unwrap();
        let archive = write_zip(
            dir.path(),
            "evil.zip",
            &[
                ("../evil.txt", b"escape".as_slice()),
                ("../bad\n\u{1b}[31m.txt", b"escape2".as_slice()),
                ("good.txt", b"ok".as_slice()),
            ],
        );
        let url = format!("zip://{}", archive.display());
        let output = cmd()
            .args(["dir", "compare", &url, &url])
            .assert()
            .code(0)
            .get_output()
            .stderr
            .clone();
        let stderr = String::from_utf8(output).unwrap();

        assert_eq!(
            stderr
                .lines()
                .filter(|line| line.starts_with("warning:"))
                .count(),
            2,
            "unexpected stderr: {stderr}"
        );
        assert!(stderr.contains("`../evil.txt`"));
        assert!(stderr.contains("`../bad\\n\\e[31m.txt`"));
        assert!(!stderr.contains('\u{1b}'));
    }

    #[test]
    fn dir_sync_dry_run_surfaces_zip_warnings_without_changing_exit_code() {
        let dir = TempDir::with_prefix("cocomo_ep_zip_sync_warn").unwrap();
        let archive = write_zip(
            dir.path(),
            "evil.zip",
            &[
                ("../evil.txt", b"escape".as_slice()),
                ("good.txt", b"ok".as_slice()),
            ],
        );
        let url = format!("zip://{}", archive.display());
        cmd()
            .args([
                "dir",
                "sync",
                "--mirror-left",
                "--dry-run",
                &url,
                &url,
            ])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("already in sync"))
            .stderr(
                predicate::str::contains("warning:")
                    .and(predicate::str::contains("`../evil.txt`")),
            );
    }

    #[test]
    fn dir_compare_reports_include_zip_warnings() {
        let dir = TempDir::with_prefix("cocomo_ep_zip_report_warn").unwrap();
        let archive = write_zip(
            dir.path(),
            "evil.zip",
            &[
                ("../evil.txt", b"escape".as_slice()),
                ("good.txt", b"ok".as_slice()),
            ],
        );
        let url = format!("zip://{}", archive.display());

        let text_path = dir.path().join("report.txt");
        cmd()
            .args(["dir", "compare", "--report"])
            .arg(&text_path)
            .args([&url, &url])
            .assert()
            .code(0);
        let text = fs::read_to_string(&text_path).unwrap();
        assert!(text.contains("Warnings: 1"));
        assert!(text.contains("`../evil.txt`"));

        let json_path = dir.path().join("report.json");
        cmd()
            .args([
                "dir",
                "compare",
                "--report-format",
                "json",
                "--report",
            ])
            .arg(&json_path)
            .args([&url, &url])
            .assert()
            .code(0);
        let json: serde_json::Value =
            serde_json::from_str(&fs::read_to_string(&json_path).unwrap())
                .unwrap();
        assert_eq!(
            json["warnings"],
            serde_json::json!([{
                "provider": format!("zip:{}", fs::canonicalize(&archive).unwrap().display()),
                "entry": "../evil.txt",
            }])
        );
    }

    #[test]
    fn dir_compare_of_a_zip_archive_root_reads_the_archive_contents() {
        // Without an `!/` suffix the argument addresses the archive root,
        // which compares against the directory's contents rather than
        // against the archive file itself.
        let dir = TempDir::with_prefix("cocomo_ep_zip_root").unwrap();
        let archive =
            write_zip(dir.path(), "a.zip", &[("file.txt", b"hello\n")]);
        let tree = dir.path().join("tree");
        fs::create_dir(&tree).unwrap();
        fs::write(tree.join("file.txt"), "hello\n").unwrap();
        cmd()
            .args([
                "dir",
                "compare",
                &format!("zip://{}", archive.display()),
                tree.to_str().unwrap(),
            ])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("Summary:"));
    }
}

// ---------------------------------------------------------------------------
// Remote endpoints against a real server (ignored by default)
// ---------------------------------------------------------------------------

/// End-to-end runs against a real FTP server. Run them manually, with a
/// reachable server and working credentials, via
///
/// ```text
/// COCOMO_TEST_FTP_URL=ftp://127.0.0.1/pub \
/// COCOMO_FTP_USER=ftp COCOMO_FTP_PASSWORD=guest \
///     cargo nextest run --run-ignored all --test cli_endpoints
/// ```
///
/// A plaintext URL needs the matching profile's `allow_insecure = true`
/// opt-in, so FTPS is the default path: set
/// `COCOMO_TEST_FTP_URL=ftps://127.0.0.1/pub` with the same
/// `COCOMO_FTP_USER`/`COCOMO_FTP_PASSWORD` variables (one credential
/// family covers `ftp` and `ftps`) to cover the TLS connection end to
/// end.
mod remote_endpoints {
    use super::*;

    /// URL of a readable directory on a reachable FTP server.
    const FTP_URL_ENV: &str = "COCOMO_TEST_FTP_URL";

    fn ftp_url() -> Option<String> {
        env::var(FTP_URL_ENV).ok().filter(|url| !url.is_empty())
    }

    #[test]
    #[ignore = "requires a reachable FTP server in COCOMO_TEST_FTP_URL"]
    fn dir_compare_of_identical_remote_dirs_exits_with_zero() {
        let Some(url) = ftp_url() else {
            eprintln!("skipping: {FTP_URL_ENV} is not set");
            return;
        };
        // Comparing the directory with itself exercises connect, login,
        // listing, and hashing on one provider and must find no
        // differences.
        cmd().args(["dir", "compare", &url, &url]).assert().code(0);
    }

    #[test]
    #[ignore = "requires a reachable FTP server in COCOMO_TEST_FTP_URL"]
    fn snapshot_capture_from_remote_url() {
        let Some(url) = ftp_url() else {
            eprintln!("skipping: {FTP_URL_ENV} is not set");
            return;
        };
        let dir = TempDir::with_prefix("cocomo_ep_remote").unwrap();
        let out = dir.path().join("remote.snap");
        cmd()
            .args(["snapshot", "capture", &url, out.to_str().unwrap()])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("Snapshot captured"));
    }
}

/// End-to-end runs against a real SFTP server. Run them manually, with a
/// reachable server whose host key is in `~/.ssh/known_hosts` and working
/// credentials, via
///
/// ```text
/// COCOMO_TEST_SFTP_URL=sftp://127.0.0.1/pub \
/// COCOMO_SFTP_USER=user COCOMO_SFTP_PASSWORD=secret \
///     cargo nextest run --run-ignored all --test cli_endpoints
/// ```
mod remote_sftp_endpoints {
    use super::*;

    /// URL of a readable directory on a reachable SFTP server.
    const SFTP_URL_ENV: &str = "COCOMO_TEST_SFTP_URL";

    fn sftp_url() -> Option<String> {
        env::var(SFTP_URL_ENV).ok().filter(|url| !url.is_empty())
    }

    #[test]
    #[ignore = "requires a reachable SFTP server in COCOMO_TEST_SFTP_URL"]
    fn dir_compare_of_identical_remote_dirs_exits_with_zero() {
        let Some(url) = sftp_url() else {
            eprintln!("skipping: {SFTP_URL_ENV} is not set");
            return;
        };
        // Comparing the directory with itself exercises connect, auth,
        // listing, and hashing on one provider and must find no
        // differences.
        cmd().args(["dir", "compare", &url, &url]).assert().code(0);
    }

    #[test]
    #[ignore = "requires a reachable SFTP server in COCOMO_TEST_SFTP_URL"]
    fn snapshot_capture_from_remote_url() {
        let Some(url) = sftp_url() else {
            eprintln!("skipping: {SFTP_URL_ENV} is not set");
            return;
        };
        let dir = TempDir::with_prefix("cocomo_ep_remote").unwrap();
        let out = dir.path().join("remote.snap");
        cmd()
            .args(["snapshot", "capture", &url, out.to_str().unwrap()])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("Snapshot captured"));
    }
}
