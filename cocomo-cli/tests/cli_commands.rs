// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Integration tests for the COCOMO CLI commands run against file
//! structures.

use std::{fs, path::Path};

use assert_cmd::Command;
use predicates::prelude::*;
use tempfile::TempDir;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cmd() -> Command {
    Command::cargo_bin("cocomo-cli").unwrap()
}

/// Create a temp directory with a known file structure for directory tests.
fn create_test_dirs() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_test").unwrap();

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

/// Create a temp directory whose two sides hold a file of equal size and
/// mtime but differing content, to test metadata-only comparison.
fn create_same_meta_diff_content_dirs() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_meta_only").unwrap();

    let left = dir.path().join("left");
    let right = dir.path().join("right");
    fs::create_dir_all(&left).unwrap();
    fs::create_dir_all(&right).unwrap();

    // Same length ("aaaa" vs. "bbbb"), pinned to the same mtime so that a
    // size/mtime comparison cannot tell the files apart.
    let mtime = std::time::SystemTime::UNIX_EPOCH
        + std::time::Duration::from_secs(1_700_000_000);
    for (side, content) in [(&left, "aaaa\n"), (&right, "bbbb\n")] {
        let path = side.join("pair.txt");
        fs::write(&path, content).unwrap();
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_times(fs::FileTimes::new().set_modified(mtime))
            .unwrap();
    }

    dir
}

/// Set a file's modification time, so a test does not depend on the order
/// in which the writes happened.
fn pin_modified(path: &Path, since_epoch: std::time::Duration) {
    let file = fs::OpenOptions::new().write(true).open(path).unwrap();
    file.set_times(
        fs::FileTimes::new().set_modified(std::time::UNIX_EPOCH + since_epoch),
    )
    .unwrap();
}

/// Create a temp directory with nested subdirectories for tree-view tests.
fn create_nested_test_dirs() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_nested").unwrap();

    let left = dir.path().join("left");
    let right = dir.path().join("right");
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::create_dir_all(right.join("sub")).unwrap();

    // Identical file at root.
    fs::write(left.join("same.txt"), "hello\n").unwrap();
    fs::write(right.join("same.txt"), "hello\n").unwrap();

    // Identical file in subdir.
    fs::write(left.join("sub").join("same.txt"), "hello\n").unwrap();
    fs::write(right.join("sub").join("same.txt"), "hello\n").unwrap();

    // Different file in subdir.
    fs::write(left.join("sub").join("diff.txt"), "world\n").unwrap();
    fs::write(right.join("sub").join("diff.txt"), "changed\n").unwrap();

    // Left-only file in subdir.
    fs::write(left.join("sub").join("only_left.txt"), "left\n").unwrap();

    dir
}

/// Create a temp dir where an orphan directory inside a shared nested dir
/// carries its own nested children, and a top-level orphan dir exists.
fn create_dirs_with_nested_orphans() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_nest_orphan").unwrap();

    let left = dir.path().join("left");
    let right = dir.path().join("right");
    fs::create_dir_all(left.join("sub/orphan_sub/deeper")).unwrap();
    fs::create_dir_all(right.join("sub")).unwrap();
    fs::write(left.join("sub/orphan_sub/deeper/deep.txt"), "deep\n").unwrap();
    fs::create_dir_all(left.join("top_orphan/inner")).unwrap();
    fs::write(left.join("top_orphan/inner/g.txt"), "g\n").unwrap();

    dir
}

/// Create a temp directory with hidden files and nested directories for
/// testing --excl-hidden and --dirs-only filters.
fn create_test_dirs_with_hidden() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_hidden").unwrap();

    let left = dir.path().join("left");
    let right = dir.path().join("right");
    fs::create_dir_all(left.join("sub")).unwrap();
    fs::create_dir_all(right.join("sub")).unwrap();
    fs::create_dir_all(left.join(".hidden_dir")).unwrap();
    fs::create_dir_all(right.join(".hidden_dir")).unwrap();

    // Visible identical file.
    fs::write(left.join("same.txt"), "hello\n").unwrap();
    fs::write(right.join("same.txt"), "hello\n").unwrap();

    // Visible different file.
    fs::write(left.join("diff.txt"), "world\n").unwrap();
    fs::write(right.join("diff.txt"), "changed\n").unwrap();

    // Hidden file.
    fs::write(left.join(".hidden"), "secret\n").unwrap();
    fs::write(right.join(".hidden"), "secret\n").unwrap();

    // Hidden directory with a visible child.
    fs::write(left.join(".hidden_dir").join("inside.txt"), "x\n").unwrap();
    fs::write(right.join(".hidden_dir").join("inside.txt"), "x\n").unwrap();

    // Visible file in subdir.
    fs::write(left.join("sub").join("nested.txt"), "nested\n").unwrap();
    fs::write(right.join("sub").join("nested.txt"), "nested\n").unwrap();

    // Left-only file.
    fs::write(left.join("only_left.txt"), "left\n").unwrap();

    // Right-only file.
    fs::write(right.join("only_right.txt"), "right\n").unwrap();

    dir
}

/// Create two temp text files with different content.
fn create_diff_text_files() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_text").unwrap();

    let left = dir.path().join("left.txt");
    let right = dir.path().join("right.txt");

    fs::write(&left, "line one\nline two\nline three\nline four\n").unwrap();
    fs::write(
        &right,
        "line one\nLINE TWO\nline three\nextra line\nline four\n",
    )
    .unwrap();

    dir
}

/// Create two identical text files.
fn create_same_text_files() -> TempDir {
    let dir = TempDir::with_prefix("cocomo_same").unwrap();

    let content = "identical content\n";
    fs::write(dir.path().join("a.txt"), content).unwrap();
    fs::write(dir.path().join("b.txt"), content).unwrap();

    dir
}

// ---------------------------------------------------------------------------
// Dir compare
// ---------------------------------------------------------------------------

mod dir_compare {
    use super::*;

    #[test]
    fn left_missing_fails() {
        cmd()
            .args(["dir", "compare"])
            .args(["/nonexistent/path/left", "/nonexistent/path/right"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn right_missing_fails() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                "/nonexistent/path/right",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn identical_dirs_exit_zero() {
        let dir = create_test_dirs();
        // Compare a dir with itself — should be identical.
        cmd()
            .args(["dir", "compare"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("left").to_str().unwrap(),
            ])
            .assert()
            .success();
    }

    #[test]
    fn different_dirs_exit_one() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1);
    }

    #[test]
    fn content_flag() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--content"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("Summary:"));
    }

    #[test]
    fn format_csv() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--format", "csv", "--no-summary"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains(
                "status,name,is_dir,left_size,right_size",
            ))
            .stdout(predicate::str::contains("equal"))
            .stdout(predicate::str::contains("newer"))
            .stdout(predicate::str::contains("left_orphan"))
            .stdout(predicate::str::contains("right_orphan"));
    }

    #[test]
    fn format_json() {
        let dir = create_test_dirs();
        let output = cmd()
            .args(["dir", "compare", "--format", "json"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();

        // Extract the JSON object from stdout (summary line is appended
        // after).
        let stdout_str = String::from_utf8(output).unwrap();
        let json_end = stdout_str.rfind('}').unwrap() + 1;
        let json_str = &stdout_str[..json_end];
        let parsed: serde_json::Value =
            serde_json::from_str(json_str).unwrap();

        assert_eq!(parsed["summary"]["total"], 4);
        assert_eq!(parsed["summary"]["same"], 1);
        assert_eq!(parsed["summary"]["different"], 1);
        assert_eq!(parsed["summary"]["orphans"], 2);
    }

    #[test]
    fn show_different_filter() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--show-different"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("diff.txt"))
            .stdout(predicate::str::contains("same.txt").not())
            .stdout(predicate::str::contains("only_left").not());
    }

    #[test]
    fn show_orphans_filter() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--show-orphans"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            // Orphan symbols: right-pointing triangle for a left orphan,
            // left-pointing triangle for a right orphan.
            .stdout(predicate::str::contains("\u{25B6}"))
            .stdout(predicate::str::contains("\u{25C0}"))
            .stdout(predicate::str::contains("same.txt").not());
    }

    #[test]
    fn nested_orphan_dirs_are_listed() {
        // Contents of orphan directories must appear in the comparison;
        // with an unlimited output depth the full tree is listed.
        let dir = create_dirs_with_nested_orphans();
        cmd()
            .args(["dir", "compare", "-m"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("orphan_sub"))
            .stdout(predicate::str::contains("deeper"))
            .stdout(predicate::str::contains("deep.txt"))
            .stdout(predicate::str::contains("top_orphan"))
            .stdout(predicate::str::contains("inner"))
            .stdout(predicate::str::contains("g.txt"))
            // The six orphan nodes count as orphans; the shared `sub/`
            // directory, whose aggregated bitmap carries `Equal |
            // LeftOrphan` from its orphaned subtree, counts once as
            // different, so the buckets add up to the total.
            .stdout(predicate::str::contains(
                "7 total, 0 same, 1 different, 6 orphans",
            ));
    }

    #[test]
    fn default_depth_limits_output_to_top_level() {
        // Without -m, only the top level of each directory is listed, even
        // though the scan and comparison always cover the full tree.
        let dir = create_dirs_with_nested_orphans();
        cmd()
            .args(["dir", "compare"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            // Top-level rows are listed.
            .stdout(predicate::str::contains("sub/"))
            .stdout(predicate::str::contains("top_orphan"))
            // Deeper entries are not.
            .stdout(predicate::str::contains("deep.txt").not())
            .stdout(predicate::str::contains("g.txt").not());
    }

    #[test]
    fn both_filters_show_differences_and_orphans() {
        // With both flags the show-mask is DIFFERENT | ORPHAN, so equal
        // entries stay hidden.
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--show-different", "--show-orphans"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("diff.txt"))
            .stdout(predicate::str::contains("only_left"))
            .stdout(predicate::str::contains("same.txt").not());
    }

    #[test]
    fn report_text_writes_file() {
        let dir = create_test_dirs();
        let report_path = dir.path().join("report.txt");
        cmd()
            .args(["dir", "compare", "--report"])
            .arg(&report_path)
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("Report written to"));
        assert!(report_path.exists());
        let content = std::fs::read_to_string(&report_path).unwrap();
        assert!(content.contains("Summary:"));
    }

    #[test]
    fn report_csv_writes_file() {
        let dir = create_test_dirs();
        let report_path = dir.path().join("report.csv");
        cmd()
            .args(["dir", "compare", "--report-format", "csv"])
            .arg("--report")
            .arg(&report_path)
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1);
        assert!(report_path.exists());
        let content = std::fs::read_to_string(&report_path).unwrap();
        assert!(content.contains("status,name"));
    }

    #[test]
    fn report_json_writes_valid_json() {
        let dir = create_test_dirs();
        let report_path = dir.path().join("report.json");
        cmd()
            .args(["dir", "compare", "--report-format", "json"])
            .arg("--report")
            .arg(&report_path)
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1);
        assert!(report_path.exists());
        let content = std::fs::read_to_string(&report_path).unwrap();
        let parsed: serde_json::Value =
            serde_json::from_str(&content).expect("valid json");
        assert!(parsed.get("summary").is_some());
        assert!(parsed.get("entries").is_some());
    }

    #[test]
    fn report_respects_show_different_filter() {
        let dir = create_test_dirs();
        let report_path = dir.path().join("report.txt");
        cmd()
            .args(["dir", "compare", "--show-different"])
            .arg("--report")
            .arg(&report_path)
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1);
        let content = std::fs::read_to_string(&report_path).unwrap();
        // With --show-different, same entries should be excluded from the
        // report.
        assert!(!content.contains("same.txt"));
        assert!(content.contains("diff.txt"));
    }

    #[test]
    fn tree_output_produces_tree_chars() {
        // Only entries below the top-most level carry tree indicators, so
        // use the nested fixture with an unlimited output depth.
        let dir = create_nested_test_dirs();
        cmd()
            .args(["dir", "compare", "-m"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("\u{251c}")) // ├
            .stdout(predicate::str::contains("\u{2514}")) // └
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains("diff.txt"));
    }

    #[test]
    fn tree_output_with_nested_dirs() {
        let dir = create_nested_test_dirs();
        cmd()
            .args(["dir", "compare", "-m"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("sub/"))
            .stdout(predicate::str::contains("only_left.txt"));
    }

    #[test]
    fn color_always_produces_ansi_codes() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--color", "always"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            // Bright black (grey) for Equal status.
            .stdout(predicate::str::contains("\x1b[90m"))
            // Reset code.
            .stdout(predicate::str::contains("\x1b[0m"));
    }

    #[test]
    fn color_never_produces_no_ansi_codes() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--color", "never"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("\x1b[").not());
    }

    #[test]
    fn color_auto_without_tty_produces_no_ansi_codes() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare"]) // default --color auto
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("\x1b[").not());
    }

    #[test]
    fn tree_with_color_always_includes_ansi() {
        let dir = create_nested_test_dirs();
        cmd()
            .args(["dir", "compare", "--color", "always", "-m"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("\x1b[90m")) // grey for Equal
            .stdout(predicate::str::contains("\u{251c}")); // ├
    }

    #[test]
    fn csv_includes_is_dir_column() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--format", "csv"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("is_dir"));
    }

    #[test]
    fn no_summary_suppresses_summary_line() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--no-summary"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("Summary:").not());
    }

    #[test]
    fn no_summary_still_prints_entries() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--no-summary"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains("diff.txt"));
    }

    // -----------------------------------------------------------------------
    // Phase 3: Summary Enhancement + Sorting (Tier 1.3, 1.9)
    // -----------------------------------------------------------------------

    #[test]
    fn summary_brief_is_default() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("Summary:"))
            .stdout(predicate::str::contains("total"))
            .stdout(predicate::str::contains("Summary breakdown:").not());
    }

    #[test]
    fn summary_full_prints_breakdown() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--summary", "full"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("Summary breakdown:"))
            .stdout(predicate::str::contains("% of total"))
            .stdout(predicate::str::contains("Total"));
    }

    #[test]
    fn summary_full_shows_per_status_counts() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--summary", "full"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            // The test dirs have 1 equal, 1 differing, 2 orphan entries.
            .stdout(predicate::str::contains("equal"))
            .stdout(predicate::str::contains("left_orphan"));
    }

    #[test]
    fn sort_by_name_orders_entries() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--sort", "name"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains("diff.txt"));
    }

    #[test]
    fn sort_by_size_orders_entries() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--sort", "size"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains("diff.txt"));
    }

    #[test]
    fn sort_by_status_groups_entries() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--sort", "status"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains("diff.txt"));
    }

    #[test]
    fn sort_by_modified_orders_entries() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--sort", "modified"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("same.txt"));
    }

    #[test]
    fn sort_by_name_with_csv_format() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--format", "csv", "--sort", "name"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("status,name"));
    }

    #[test]
    fn sort_by_size_with_json_format() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--format", "json", "--sort", "size"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains(r#""entries"#));
    }

    // -----------------------------------------------------------------------
    // Phase 3: New filters (--excl-hidden, --dirs-only, --filter)
    // -----------------------------------------------------------------------

    #[test]
    fn excl_hidden_excludes_dotfiles() {
        let dir = create_test_dirs_with_hidden();
        cmd()
            .args(["dir", "compare", "--excl-hidden"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains(".hidden").not())
            .stdout(predicate::str::contains("same.txt"));
    }

    #[test]
    fn excl_hidden_with_tree_excludes_hidden_dirs() {
        let dir = create_test_dirs_with_hidden();
        cmd()
            .args(["dir", "compare", "--excl-hidden"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains(".hidden").not())
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains("sub/"));
    }

    #[test]
    fn dirs_only_shows_only_dirs_in_tree() {
        let dir = create_test_dirs_with_hidden();
        cmd()
            .args(["dir", "compare", "--dirs-only"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("sub/"))
            .stdout(predicate::str::contains(".hidden_dir/"))
            .stdout(predicate::str::contains("same.txt").not());
    }

    #[test]
    fn dirs_only_with_csv_shows_only_dir_rows() {
        let dir = create_test_dirs_with_hidden();
        let output = cmd()
            .args([
                "dir",
                "compare",
                "--dirs-only",
                "--format",
                "csv",
                "--no-summary",
            ])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(0)
            .get_output()
            .stdout
            .clone();

        let stdout_str = String::from_utf8(output).unwrap();
        // Every data row should have is_dir=true.  Skip header lines
        // and empty lines — data rows always contain commas.
        for line in stdout_str.lines() {
            if !line.contains(',') {
                continue;
            }
            if line.contains("is_dir") || line.contains("status") {
                continue;
            }
            assert!(
                line.contains("true"),
                "expected is_dir=true for all rows, got: {line}"
            );
        }
        // No file names should appear.
        assert!(!stdout_str.contains("same.txt"));
    }

    #[test]
    fn filter_glob_matches_txt() {
        let dir = create_test_dirs_with_hidden();
        cmd()
            .args(["dir", "compare", "--filter", "*.txt"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains("diff.txt"))
            .stdout(predicate::str::contains(".hidden").not());
    }

    #[test]
    fn filter_glob_excludes_unmatched() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--filter", "nonexistent*"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("No matching entries"));
    }

    #[test]
    fn filter_invalid_glob_is_a_usage_error() {
        // An uncompilable pattern must abort instead of silently disabling
        // the filter, which would report an unfiltered comparison as if it
        // had matched the user's intent.
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "compare", "--filter", "*.txt["])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("--filter"));
    }

    #[test]
    fn filter_with_json_shows_only_matching_names() {
        let dir = create_test_dirs();
        let output = cmd()
            .args(["dir", "compare", "--filter", "*.txt", "--format", "json"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();

        let stdout_str = String::from_utf8(output).unwrap();
        let json_end = stdout_str.rfind('}').unwrap() + 1;
        let json_str = &stdout_str[..json_end];
        let parsed: serde_json::Value =
            serde_json::from_str(json_str).unwrap();

        let entries = parsed["entries"].as_array().unwrap();
        for entry in entries {
            let name = entry["name"].as_str().unwrap();
            assert!(name.ends_with(".txt"), "expected .txt name, got: {name}");
        }
    }

    #[test]
    fn dirs_only_and_excl_hidden_combined() {
        let dir = create_test_dirs_with_hidden();
        cmd()
            .args(["dir", "compare", "--dirs-only", "--excl-hidden"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(0)
            .stdout(predicate::str::contains("sub/"))
            .stdout(predicate::str::contains(".hidden_dir").not())
            .stdout(predicate::str::contains("same.txt").not());
    }

    #[test]
    fn filter_and_excl_hidden_combined() {
        let dir = create_test_dirs_with_hidden();
        cmd()
            .args(["dir", "compare", "--filter", "*.txt", "--excl-hidden"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("same.txt"))
            .stdout(predicate::str::contains(".hidden").not());
    }
}

// ---------------------------------------------------------------------------
// Dir sync
// ---------------------------------------------------------------------------

mod dir_sync {
    use super::*;

    #[test]
    fn left_missing_fails() {
        cmd()
            .args(["dir", "sync", "/no/left", "/no/right"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn dry_run_exits_cleanly() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "sync", "--update-both", "--dry-run"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("DRY RUN"));
    }

    #[test]
    fn dry_run_with_mirror_right() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "sync", "--dry-run", "--mirror-right"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("mirror right"));
    }

    #[test]
    fn synced_dirs_report_no_actions() {
        let dir = create_test_dirs();
        // Compare a dir with itself — should be in sync.
        cmd()
            .args(["dir", "sync", "--mirror-left", "--dry-run"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("left").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("already in sync"));
    }

    #[test]
    fn copy_right_flag() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "sync", "--dry-run", "--copy-right"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("copy left \u{2192} right"));
    }

    #[test]
    fn delete_orphans_flag() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "sync", "--dry-run", "--delete-orphans"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("delete orphans"));
    }

    #[test]
    fn missing_operation_changes_nothing() {
        let dir = create_test_dirs();
        let right_entries =
            fs::read_dir(dir.path().join("right")).unwrap().count();
        cmd()
            .args(["dir", "sync"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stdout(predicate::str::contains("Planned").not());
        // The implicit MirrorLeft default used to mirror the left tree
        // over the right one; nothing may be written (issue #120).
        assert_eq!(
            fs::read_dir(dir.path().join("right")).unwrap().count(),
            right_entries
        );
    }

    #[test]
    fn conflicting_operations_fail() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "sync", "--mirror-left", "--update-both"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("cannot be used with"));
    }

    #[test]
    fn destructive_operation_without_yes_changes_nothing() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "sync", "--mirror-left"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("--yes"));
        // `only_right.txt` would be deleted by an unconfirmed mirror.
        assert!(dir.path().join("right").join("only_right.txt").exists());
    }

    #[test]
    fn overwrite_operation_without_yes_changes_nothing() {
        // Copy and update operations keep every entry but overwrite a
        // differing file, so they need the confirmation as well.
        for flag in [
            "--update-newer",
            "--update-both",
            "--copy-left",
            "--copy-right",
            "--copy-newer",
        ] {
            let dir = create_test_dirs();
            // Pin the differing file's mtimes apart: the kernel stamps
            // writes with a coarse clock, so the fixture's back-to-back
            // writes would otherwise share a timestamp and the `--*newer`
            // modes would find nothing to do.
            pin_modified(
                &dir.path().join("left").join("diff.txt"),
                std::time::Duration::from_secs(1_700_000_000),
            );
            pin_modified(
                &dir.path().join("right").join("diff.txt"),
                std::time::Duration::from_secs(1_700_003_600),
            );
            cmd()
                .args(["dir", "sync", flag])
                .args([
                    dir.path().join("left").to_str().unwrap(),
                    dir.path().join("right").to_str().unwrap(),
                ])
                .assert()
                .code(2)
                .stderr(predicate::str::contains("--yes"));
            assert_eq!(
                fs::read_to_string(dir.path().join("right").join("diff.txt"))
                    .unwrap(),
                "changed\n",
                "{flag} overwrote the target without --yes"
            );
        }
    }

    #[test]
    fn content_diff_ignored_without_compare_files() {
        // Same size and mtime, different content: a metadata-only
        // comparison sees the files as equal, so no transfer is planned
        // (issue #130).
        let dir = create_same_meta_diff_content_dirs();
        cmd()
            .args(["dir", "sync", "--copy-left", "--dry-run"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("already in sync"))
            .stdout(predicate::str::contains("Planned").not());
    }

    #[test]
    fn content_diff_detected_with_compare_files() {
        // The same trees as above, but with `-c` the differing content
        // is hashed and a copy is planned.
        let dir = create_same_meta_diff_content_dirs();
        cmd()
            .args(["dir", "sync", "--copy-left", "--dry-run", "-c"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("Planned 1 transfer"))
            .stdout(predicate::str::contains("pair.txt"));
    }

    #[test]
    fn destructive_operation_with_yes_executes() {
        let dir = create_test_dirs();
        cmd()
            .args(["dir", "sync", "--mirror-left", "--yes"])
            .args([
                dir.path().join("left").to_str().unwrap(),
                dir.path().join("right").to_str().unwrap(),
            ])
            .assert()
            .code(1);
        assert!(dir.path().join("right").join("only_left.txt").exists());
        assert!(!dir.path().join("right").join("only_right.txt").exists());
    }
}

// ---------------------------------------------------------------------------
// Text compare
// ---------------------------------------------------------------------------

mod text_compare {
    use super::*;

    #[test]
    fn left_missing_fails() {
        cmd()
            .args(["text", "compare", "/no/left.txt", "/no/right.txt"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn right_missing_fails() {
        let dir = create_diff_text_files();
        cmd()
            .args(["text", "compare"])
            .args([
                dir.path().join("left.txt").to_str().unwrap(),
                "/nonexistent.txt",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn identical_files_exit_zero() {
        let dir = create_same_text_files();
        cmd()
            .args(["text", "compare"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn different_files_exit_one() {
        let dir = create_diff_text_files();
        cmd()
            .args(["text", "compare"])
            .args([
                dir.path().join("left.txt").to_str().unwrap(),
                dir.path().join("right.txt").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("differences found"));
    }

    #[test]
    fn invalid_utf8_reports_error() {
        let dir = TempDir::with_prefix("cocomo_bin").unwrap();

        // Two distinct invalid byte sequences both decode lossily to a single
        // U+FFFD, so a lossy read would report the files as identical.
        fs::write(dir.path().join("a.txt"), b"ok\n\xff\n").unwrap();
        fs::write(dir.path().join("b.txt"), b"ok\n\xfe\n").unwrap();

        cmd()
            .args(["text", "compare"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("not valid UTF-8"));
    }

    #[test]
    fn oversized_file_reports_error() {
        let dir = TempDir::with_prefix("cocomo_big").unwrap();
        fs::write(dir.path().join("a.txt"), "aaaa\n").unwrap();
        fs::write(dir.path().join("b.txt"), "aaaa\n").unwrap();

        cmd()
            .args(["text", "compare", "--max-size", "4"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("exceeds the maximum text size"));
    }

    #[test]
    fn empty_files_exit_zero() {
        let dir = TempDir::with_prefix("cocomo_empty").unwrap();
        fs::write(dir.path().join("a.txt"), b"").unwrap();
        fs::write(dir.path().join("b.txt"), b"").unwrap();

        cmd()
            .args(["text", "compare"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn ignore_case_flag() {
        let dir = TempDir::with_prefix("cocomo_case").unwrap();
        fs::write(dir.path().join("a.txt"), "Hello\n").unwrap();
        fs::write(dir.path().join("b.txt"), "hello\n").unwrap();

        // Without ignore-case — should show a difference.
        cmd()
            .args(["text", "compare"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .code(1);

        // With ignore-case — should be identical.
        cmd()
            .args(["text", "compare", "--ignore-case"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn ignore_whitespace_trim() {
        let dir = TempDir::with_prefix("cocomo_ws").unwrap();
        fs::write(dir.path().join("a.txt"), "hello \n").unwrap();
        fs::write(dir.path().join("b.txt"), "hello\n").unwrap();

        // Without ignore-whitespace — should show a difference.
        cmd()
            .args(["text", "compare"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .code(1);

        // With trim mode — should be identical.
        cmd()
            .args(["text", "compare", "--ignore-whitespace", "trim"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn ignore_whitespace_insensitive() {
        let dir = TempDir::with_prefix("cocomo_ws2").unwrap();
        fs::write(dir.path().join("a.txt"), "hello world\n").unwrap();
        fs::write(dir.path().join("b.txt"), "hello  world\n").unwrap();

        cmd()
            .args(["text", "compare", "--ignore-whitespace", "insensitive"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn grammar_rust() {
        let dir = TempDir::with_prefix("cocomo_grammar").unwrap();
        fs::write(dir.path().join("a.rs"), "// comment\nfn main() {}\n")
            .unwrap();
        fs::write(
            dir.path().join("b.rs"),
            "// different comment\nfn main() {}\n",
        )
        .unwrap();

        cmd()
            .args(["text", "compare", "--grammar", "rust"])
            .args([
                dir.path().join("a.rs").to_str().unwrap(),
                dir.path().join("b.rs").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("differences found"));

        // With ignore-comments the comment line should be skipped.
        cmd()
            .args([
                "text",
                "compare",
                "--grammar",
                "rust",
                "--ignore-comments",
            ])
            .args([
                dir.path().join("a.rs").to_str().unwrap(),
                dir.path().join("b.rs").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn grammar_python() {
        let dir = TempDir::with_prefix("cocomo_py").unwrap();
        fs::write(dir.path().join("a.py"), "# comment\ndef foo(): pass\n")
            .unwrap();
        fs::write(dir.path().join("b.py"), "# different\ndef foo(): pass\n")
            .unwrap();

        cmd()
            .args([
                "text",
                "compare",
                "--grammar",
                "python",
                "--ignore-comments",
            ])
            .args([
                dir.path().join("a.py").to_str().unwrap(),
                dir.path().join("b.py").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn grammar_plain_text() {
        let dir = create_diff_text_files();
        cmd()
            .args(["text", "compare", "--grammar", "plain-text"])
            .args([
                dir.path().join("left.txt").to_str().unwrap(),
                dir.path().join("right.txt").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("differences found"));
    }

    #[test]
    fn ignore_blank_lines_flag() {
        let dir = TempDir::with_prefix("cocomo_blank").unwrap();
        fs::write(dir.path().join("a.txt"), "line\n\nend\n").unwrap();
        fs::write(dir.path().join("b.txt"), "line\nend\n").unwrap();

        cmd()
            .args(["text", "compare", "--ignore-blank-lines"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }
}

// ---------------------------------------------------------------------------
// Text diff (unified output)
// ---------------------------------------------------------------------------

mod text_diff {
    use super::*;

    #[test]
    fn left_missing_fails() {
        cmd()
            .args(["text", "diff", "/no/left.txt", "/no/right.txt"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn identical_files_exit_zero() {
        let dir = create_same_text_files();
        cmd()
            .args(["text", "diff"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .success();
    }

    #[test]
    fn different_files_produce_unified_diff() {
        let dir = create_diff_text_files();
        let output = cmd()
            .args(["text", "diff"])
            .args([
                dir.path().join("left.txt").to_str().unwrap(),
                dir.path().join("right.txt").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();

        let stdout = String::from_utf8(output).unwrap();
        assert!(stdout.contains("---"), "should have left header");
        assert!(stdout.contains("+++"), "should have right header");
        assert!(stdout.contains("@@"), "should have hunk header");
        assert!(stdout.contains("-"), "should have removed lines");
        assert!(stdout.contains("+"), "should have added lines");
    }

    #[test]
    fn unified_diff_hunk_headers_carry_both_line_counts() {
        // The hunk header must follow the unified diff syntax `@@ -l,c +r,c
        // @@`, so that the output can be fed to `patch`. The left file has
        // four lines, the right five, and the change touches all of them
        // within the context window, hence one hunk covering both files.
        let dir = create_diff_text_files();
        let output = cmd()
            .args(["text", "diff"])
            .args([
                dir.path().join("left.txt").to_str().unwrap(),
                dir.path().join("right.txt").to_str().unwrap(),
            ])
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();

        let stdout = String::from_utf8(output).unwrap();
        assert!(
            stdout.contains("@@ -1,4 +1,5 @@"),
            "expected a well-formed hunk header, got:\n{stdout}"
        );

        let removed = stdout
            .lines()
            .filter(|l| l.starts_with('-') && !l.starts_with("---"))
            .count();
        let added = stdout
            .lines()
            .filter(|l| l.starts_with('+') && !l.starts_with("+++"))
            .count();
        assert_eq!(
            (removed, added),
            (1, 2),
            "expected one removed and two added lines, got:\n{stdout}"
        );
    }

    #[test]
    fn ignore_case_skips_case_only_lines() {
        // Line 3 differs only in case, line 7 substantively. Under
        // `--ignore-case` the diff must agree with `text compare` and carry
        // only the real change.
        let dir = TempDir::with_prefix("cocomo_diff_ic").unwrap();
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        fs::write(&left, "one\ntwo\nTHREE\nfour\nfive\nsix\nOLD\n").unwrap();
        fs::write(&right, "one\ntwo\nthree\nfour\nfive\nsix\nNEW\n").unwrap();

        let output = cmd()
            .args(["text", "diff", "--ignore-case"])
            .args([left.to_str().unwrap(), right.to_str().unwrap()])
            .assert()
            .code(1)
            .get_output()
            .stdout
            .clone();

        let stdout = String::from_utf8(output).unwrap();
        assert!(
            stdout.contains("-OLD"),
            "expected the real change:\n{stdout}"
        );
        assert!(stdout.contains("+NEW"));
        assert!(
            !stdout.contains("THREE") && !stdout.contains("three"),
            "a case-only line must not show up as a change:\n{stdout}"
        );
    }

    #[test]
    fn invalid_utf8_reports_error() {
        let dir = TempDir::with_prefix("cocomo_diff_bin").unwrap();
        fs::write(dir.path().join("a.txt"), b"ok\n\xff\n").unwrap();
        fs::write(dir.path().join("b.txt"), b"ok\nok\n").unwrap();

        cmd()
            .args(["text", "diff"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("not valid UTF-8"));
    }

    #[test]
    fn multibyte_utf8_is_accepted() {
        let dir = TempDir::with_prefix("cocomo_diff_utf8").unwrap();
        fs::write(dir.path().join("a.txt"), "grüße ✅\n").unwrap();
        fs::write(dir.path().join("b.txt"), "grüße ❌\n").unwrap();

        cmd()
            .args(["text", "diff"])
            .args([
                dir.path().join("a.txt").to_str().unwrap(),
                dir.path().join("b.txt").to_str().unwrap(),
            ])
            .assert()
            .code(1);
    }
}

// ---------------------------------------------------------------------------
// Snapshot capture
// ---------------------------------------------------------------------------

mod snapshot_capture {
    use super::*;

    #[test]
    fn path_missing_fails() {
        cmd()
            .args(["snapshot", "capture", "/nonexistent/path"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn valid_capture_succeeds() {
        let dir = create_test_dirs();
        let snap_path = dir.path().join("test.snap");
        cmd()
            .args([
                "snapshot",
                "capture",
                dir.path().join("left").to_str().unwrap(),
                snap_path.to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("Snapshot captured"));

        assert!(snap_path.exists(), "snapshot file should exist");
    }

    #[test]
    fn default_output_name() {
        let dir = create_test_dirs();
        // Without explicit output path, the snapshot is created in the current
        // dir. We cannot easily test this without changing cwd, so we just
        // verify the explicit output path works.
        let snap_path = dir.path().join("left.snap");
        cmd()
            .args([
                "snapshot",
                "capture",
                dir.path().join("left").to_str().unwrap(),
                snap_path.to_str().unwrap(),
            ])
            .assert()
            .success();
    }

    #[test]
    fn empty_directory_snapshot() {
        let dir = TempDir::with_prefix("cocomo_snap").unwrap();
        let empty = dir.path().join("empty");
        fs::create_dir(&empty).unwrap();

        let snap_path = dir.path().join("empty.snap");
        cmd()
            .args([
                "snapshot",
                "capture",
                empty.to_str().unwrap(),
                snap_path.to_str().unwrap(),
            ])
            .assert()
            .success()
            .stdout(predicate::str::contains("Snapshot captured"));
    }
}

// ---------------------------------------------------------------------------
// Snapshot list
// ---------------------------------------------------------------------------

mod snapshot_list {
    use super::*;

    #[test]
    fn empty_directory_shows_none() {
        let dir = TempDir::with_prefix("cocomo_list").unwrap();
        cmd()
            .args(["snapshot", "list", dir.path().to_str().unwrap()])
            .assert()
            .success()
            .stdout(predicate::str::contains("No snapshots found"));
    }

    #[test]
    fn missing_directory_fails() {
        cmd()
            .args(["snapshot", "list", "/definitely/not/here"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn non_snapshot_files_are_ignored() {
        let dir = TempDir::with_prefix("cocomo_list").unwrap();
        // A file that is not a snapshot must not be reported as broken.
        fs::write(dir.path().join("notes.txt"), "not a snapshot").unwrap();

        cmd()
            .args(["snapshot", "list", dir.path().to_str().unwrap()])
            .assert()
            .success()
            .stdout(predicate::str::contains("No snapshots found"));
    }

    #[test]
    fn unloadable_snapshot_is_reported() {
        let dir = TempDir::with_prefix("cocomo_list").unwrap();
        fs::write(dir.path().join("broken.snap"), "not a snapshot").unwrap();

        // A `.snap` file that cannot be loaded used to be skipped silently,
        // which made a corrupt snapshot store look empty.
        cmd()
            .args(["snapshot", "list", dir.path().to_str().unwrap()])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("broken.snap"));
    }

    #[test]
    fn valid_snapshot_listed_beside_broken_one() {
        let dir = TempDir::with_prefix("cocomo_list").unwrap();
        let src = dir.path().join("src");
        fs::create_dir(&src).unwrap();
        fs::write(src.join("a.txt"), "a\n").unwrap();
        cmd()
            .args([
                "snapshot",
                "capture",
                src.to_str().unwrap(),
                dir.path().join("good.snap").to_str().unwrap(),
            ])
            .assert()
            .success();
        fs::write(dir.path().join("broken.snap"), "not a snapshot").unwrap();

        // The loadable snapshot is still listed, the broken one is reported.
        cmd()
            .args(["snapshot", "list", dir.path().to_str().unwrap()])
            .assert()
            .code(2)
            .stdout(predicate::str::contains("good.snap"))
            .stderr(predicate::str::contains("broken.snap"));
    }
}

// ---------------------------------------------------------------------------
// Snapshot diff
// ---------------------------------------------------------------------------

mod snapshot_diff {
    use super::*;

    #[test]
    fn left_missing_fails() {
        cmd()
            .args(["snapshot", "diff", "/no/a.snap", "/no/b.snap"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn identical_snapshots_exit_zero() {
        let dir = create_test_dirs();
        let snap_path = dir.path().join("test.snap");

        // Capture the same dir twice.
        cmd()
            .args([
                "snapshot",
                "capture",
                dir.path().join("left").to_str().unwrap(),
                snap_path.to_str().unwrap(),
            ])
            .assert()
            .success();

        // Copy the snapshot to another file for comparison.
        let snap_copy = dir.path().join("test_copy.snap");
        fs::copy(&snap_path, &snap_copy).unwrap();

        cmd()
            .args(["snapshot", "diff"])
            .args([snap_path.to_str().unwrap(), snap_copy.to_str().unwrap()])
            .assert()
            .success()
            .stdout(predicate::str::contains("identical"));
    }

    #[test]
    fn different_snapshots_exit_one() {
        let dir = create_test_dirs();
        let snap_left = dir.path().join("left.snap");
        let snap_right = dir.path().join("right.snap");

        cmd()
            .args([
                "snapshot",
                "capture",
                dir.path().join("left").to_str().unwrap(),
                snap_left.to_str().unwrap(),
            ])
            .assert()
            .success();

        cmd()
            .args([
                "snapshot",
                "capture",
                dir.path().join("right").to_str().unwrap(),
                snap_right.to_str().unwrap(),
            ])
            .assert()
            .success();

        cmd()
            .args(["snapshot", "diff"])
            .args([snap_left.to_str().unwrap(), snap_right.to_str().unwrap()])
            .assert()
            .code(1)
            .stdout(predicate::str::contains("Snapshot diff:"))
            .stdout(predicate::str::contains("modified"))
            .stdout(predicate::str::contains("added"))
            .stdout(predicate::str::contains("deleted"));
    }
}
