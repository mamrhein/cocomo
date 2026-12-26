// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Integration tests that `--report` writes through the atomic
//! replacement policy (issue #154): the destination is never truncated in
//! place, a symlink at the destination is replaced instead of followed, a
//! failing write leaves the previous content untouched, and the mode of an
//! existing report file is preserved.

#![cfg(unix)]

use std::{fs, os::unix::fs::PermissionsExt, path::Path};

use assert_cmd::Command;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cmd() -> Command {
    Command::cargo_bin("cocomo-cli").unwrap()
}

/// Create a temp directory with a differing file pair so that `dir
/// compare` exits with differences and produces a non-empty report.
fn create_diff_dirs() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_report_atomic").unwrap();
    let left = dir.path().join("left");
    let right = dir.path().join("right");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();
    fs::write(left.join("diff.txt"), "world\n").unwrap();
    fs::write(right.join("diff.txt"), "changed\n").unwrap();
    dir
}

fn mode_of(path: &Path) -> u32 {
    fs::symlink_metadata(path).unwrap().permissions().mode() & 0o777
}

/// Run `dir compare --report <report_path>` over the fixture directories
/// and return the process output without asserting on the exit code.
fn compare_with_report(
    dir: &TempDir,
    report_path: &Path,
) -> std::process::Output {
    cmd()
        .args(["dir", "compare", "--report"])
        .arg(report_path)
        .args([
            dir.path().join("left").to_str().unwrap(),
            dir.path().join("right").to_str().unwrap(),
        ])
        .output()
        .unwrap()
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[test]
fn report_over_existing_file_preserves_mode_and_replaces_content() {
    let dir = create_diff_dirs();
    let report_path = dir.path().join("report.txt");
    fs::write(&report_path, "stale report\n").unwrap();
    fs::set_permissions(&report_path, fs::Permissions::from_mode(0o640))
        .unwrap();

    let output = compare_with_report(&dir, &report_path);
    assert!(
        output.status.success() || output.status.code() == Some(1),
        "compare should succeed with diffs: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    let content = fs::read_to_string(&report_path).unwrap();
    assert!(content.contains("Summary:"), "report was not replaced");
    assert!(!content.contains("stale report"));
    // The rewrite must not quietly widen or narrow who may read the file.
    assert_eq!(mode_of(&report_path), 0o640);
}

#[test]
fn report_replaces_symlink_instead_of_following_it() {
    let dir = create_diff_dirs();
    let real = dir.path().join("real.txt");
    fs::write(&real, "original\n").unwrap();
    let report_path = dir.path().join("report.txt");
    std::os::unix::fs::symlink(&real, &report_path).unwrap();

    let output = compare_with_report(&dir, &report_path);
    assert!(
        output.status.success() || output.status.code() == Some(1),
        "compare should succeed with diffs: {}",
        String::from_utf8_lossy(&output.stderr)
    );

    // The link itself must be replaced; its former target is untouched.
    assert_eq!(fs::read_to_string(&real).unwrap(), "original\n");
    assert!(
        !fs::symlink_metadata(&report_path)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the symlink at the report path was followed, not replaced"
    );
    let content = fs::read_to_string(&report_path).unwrap();
    assert!(content.contains("Summary:"));
}

#[test]
fn report_failure_leaves_previous_content_untouched() {
    let dir = create_diff_dirs();
    let report_dir = dir.path().join("reports");
    fs::create_dir(&report_dir).unwrap();
    let report_path = report_dir.join("report.txt");
    fs::write(&report_path, "previous report\n").unwrap();
    // An unwritable directory prevents the temp file the atomic write
    // needs, so the whole write must fail without touching the target.
    fs::set_permissions(&report_dir, fs::Permissions::from_mode(0o500))
        .unwrap();

    let output = compare_with_report(&dir, &report_path);
    // Restore permissions before asserting so the TempDir can clean up.
    fs::set_permissions(&report_dir, fs::Permissions::from_mode(0o700))
        .unwrap();

    assert_eq!(
        output.status.code(),
        Some(2),
        "a failed report write must exit with the error code"
    );
    assert_eq!(
        fs::read_to_string(&report_path).unwrap(),
        "previous report\n",
        "the failed write must not touch the previous report"
    );
    // The failed write must not leave a temp file behind either.
    assert_eq!(
        fs::read_dir(&report_dir).unwrap().count(),
        1,
        "a temp file was left behind"
    );
}
