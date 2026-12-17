// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Integration tests for the COCOMO CLI parameter handling and exit codes.

use assert_cmd::Command;
use predicates::prelude::*;

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn cmd() -> Command {
    Command::cargo_bin("cocomo-cli").unwrap()
}

// ---------------------------------------------------------------------------
// Top-level: no command, help, version
// ---------------------------------------------------------------------------

mod top_level {
    use super::*;

    #[test]
    fn no_command_shows_help() {
        #[cfg(windows)]
        let exe = ".exe";
        #[cfg(not(windows))]
        let exe = "";
        cmd()
            .assert()
            .failure()
            .stderr(predicate::str::contains(format!(
                "Usage: cocomo-cli{} <COMMAND>",
                exe
            )));
    }

    #[test]
    fn help_flag() {
        cmd()
            .arg("--help")
            .assert()
            .success()
            .stdout(predicate::str::contains("Commands:"))
            .stdout(predicate::str::contains("dir"))
            .stdout(predicate::str::contains("text"))
            .stdout(predicate::str::contains("snapshot"));
    }

    #[test]
    fn version_flag() {
        cmd()
            .arg("--version")
            .assert()
            .success()
            .stdout(predicate::str::contains("0.0.1"));
    }
}

// ---------------------------------------------------------------------------
// Dir compare
// ---------------------------------------------------------------------------

mod dir_compare {
    use super::*;

    #[test]
    fn help_flag() {
        cmd()
            .args(["dir", "compare", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("<LEFT>"))
            .stdout(predicate::str::contains("<RIGHT>"))
            .stdout(predicate::str::contains("--max-depth"))
            .stdout(predicate::str::contains("--content"));
    }

    #[test]
    fn missing_arguments_fails() {
        cmd()
            .args(["dir", "compare"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn format_invalid_fails() {
        let left = "/tmp/left";
        let right = "/tmp/right";
        cmd()
            .args(["dir", "compare", "--format", "xml"])
            .args([left, right])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn max_depth_invalid_fails() {
        let left = "/tmp/left";
        let right = "/tmp/right";
        cmd()
            .args(["dir", "compare", "--max-depth=abc"])
            .args([left, right])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn report_invalid_format_fails() {
        let left = "/tmp/left";
        let right = "/tmp/right";
        let report_path = "/tmp/report.txt";
        cmd()
            .args(["dir", "compare", "--report-format", "invalid"])
            .arg("--report")
            .arg(report_path)
            .args([left, right])
            .assert()
            .failure();
    }
}

// ---------------------------------------------------------------------------
// Dir sync
// ---------------------------------------------------------------------------

mod dir_sync {
    use super::*;

    #[test]
    fn help_flag() {
        cmd()
            .args(["dir", "sync", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("--mirror-left"))
            .stdout(predicate::str::contains("--dry-run"));
    }

    #[test]
    fn missing_arguments_fails() {
        cmd()
            .args(["dir", "sync"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn missing_operation_fails() {
        // Without an operation flag the command must not silently fall
        // back to a destructive default (issue #120).
        cmd()
            .args(["dir", "sync", "/tmp/left", "/tmp/right"])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"))
            .stderr(predicate::str::contains("--mirror-left"));
    }

    #[test]
    fn conflicting_operations_fail() {
        cmd()
            .args([
                "dir",
                "sync",
                "--mirror-left",
                "--copy-left",
                "/tmp/left",
                "/tmp/right",
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"))
            .stderr(predicate::str::contains("cannot be used with"));
    }

    #[test]
    fn operation_without_yes_needs_a_terminal() {
        // Without a terminal to ask on, an executing sync is refused
        // rather than silently destructive.
        let dir = tempfile::TempDir::with_prefix("cocomo_iface").unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        std::fs::create_dir(&left).unwrap();
        std::fs::create_dir(&right).unwrap();
        std::fs::write(left.join("a.txt"), "a\n").unwrap();
        cmd()
            .args([
                "dir",
                "sync",
                "--mirror-left",
                left.to_str().unwrap(),
                right.to_str().unwrap(),
            ])
            .assert()
            .code(2)
            .stderr(predicate::str::contains("error:"))
            .stderr(predicate::str::contains("--yes"));
    }

    #[test]
    fn operation_in_dry_run_needs_no_yes() {
        cmd()
            .args([
                "dir",
                "sync",
                "--mirror-left",
                "--dry-run",
                "/no/such/left",
                "/no/such/right",
            ])
            .assert()
            .code(2)
            // The confirmation gate must not trigger; the failure comes
            // from the missing directories instead.
            .stderr(predicate::str::contains("--yes").not());
    }
}

// ---------------------------------------------------------------------------
// Text compare
// ---------------------------------------------------------------------------

mod text_compare {
    use super::*;

    #[test]
    fn help_flag() {
        cmd()
            .args(["text", "compare", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("--ignore-case"))
            .stdout(predicate::str::contains("--ignore-whitespace"));
    }

    #[test]
    fn missing_arguments_fails() {
        cmd()
            .args(["text", "compare"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn grammar_invalid_fails() {
        let left = "/tmp/left";
        let right = "/tmp/right";
        cmd()
            .args(["text", "compare", "--grammar", "invalid"])
            .args([left, right])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn ignore_whitespace_invalid_fails() {
        let left = "/tmp/left";
        let right = "/tmp/right";
        cmd()
            .args(["text", "compare", "--ignore-whitespace", "invalid"])
            .args([left, right])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }
}

// ---------------------------------------------------------------------------
// Text diff (unified output)
// ---------------------------------------------------------------------------

mod text_diff {
    use super::*;

    #[test]
    fn help_flag() {
        cmd()
            .args(["text", "diff", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("<LEFT>"))
            .stdout(predicate::str::contains("<RIGHT>"));
    }

    #[test]
    fn missing_arguments_fails() {
        cmd()
            .args(["text", "diff"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }
}

// ---------------------------------------------------------------------------
// Snapshot capture
// ---------------------------------------------------------------------------

mod snapshot_capture {
    use super::*;

    #[test]
    fn help_flag() {
        cmd()
            .args(["snapshot", "capture", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("<PATH>"));
    }

    #[test]
    fn missing_arguments_fails() {
        cmd()
            .args(["snapshot", "capture"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }
}

// ---------------------------------------------------------------------------
// Snapshot list
// ---------------------------------------------------------------------------

mod snapshot_list {
    use super::*;

    #[test]
    fn help_flag() {
        cmd()
            .args(["snapshot", "list", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("[DIRECTORY]"));
    }
}

// ---------------------------------------------------------------------------
// Snapshot diff
// ---------------------------------------------------------------------------

mod snapshot_diff {
    use super::*;

    #[test]
    fn help_flag() {
        cmd()
            .args(["snapshot", "diff", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("<LEFT>"))
            .stdout(predicate::str::contains("<RIGHT>"));
    }

    #[test]
    fn missing_arguments_fails() {
        cmd()
            .args(["snapshot", "diff"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }
}

// ---------------------------------------------------------------------------
// Subcommand routing
// ---------------------------------------------------------------------------

mod routing {
    use super::*;

    #[test]
    fn dir_help() {
        cmd()
            .args(["dir", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("compare"))
            .stdout(predicate::str::contains("sync"));
    }

    #[test]
    fn text_help() {
        cmd()
            .args(["text", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("compare"))
            .stdout(predicate::str::contains("diff"));
    }

    #[test]
    fn snapshot_help() {
        cmd()
            .args(["snapshot", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("capture"))
            .stdout(predicate::str::contains("list"))
            .stdout(predicate::str::contains("diff"));
    }

    #[test]
    fn unknown_subcommand_fails() {
        cmd()
            .arg("foobar")
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn unknown_dir_subcommand_fails() {
        cmd()
            .args(["dir", "merge"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn unknown_text_subcommand_fails() {
        cmd()
            .args(["text", "merge"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }

    #[test]
    fn unknown_snapshot_subcommand_fails() {
        cmd()
            .args(["snapshot", "merge"])
            .assert()
            .failure()
            .stderr(predicate::str::contains("error:"));
    }
}

// ---------------------------------------------------------------------------
// Abbreviations: command aliases and short flags
// ---------------------------------------------------------------------------

mod abbreviations {
    use super::*;

    // -- top-level command single-char aliases --

    #[test]
    fn single_char_alias_dir_works() {
        cmd()
            .args(["d", "compare", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Compare two directory trees"));
    }

    #[test]
    fn single_char_alias_text_works() {
        cmd()
            .args(["t", "compare", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Compare two text files"));
    }

    #[test]
    fn single_char_alias_snapshot_works() {
        cmd()
            .args(["s", "list", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("List saved snapshots"));
    }

    // -- subcommand multi-char aliases --

    #[test]
    fn multi_char_alias_compare_works() {
        cmd()
            .args(["dir", "cmp", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Compare two directory trees"));
    }

    #[test]
    fn multi_char_alias_sync_works() {
        cmd()
            .args(["dir", "syn", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "Synchronize two directory trees",
            ));
    }

    #[test]
    fn multi_char_alias_capture_works() {
        cmd()
            .args(["snapshot", "cap", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Capture a snapshot"));
    }

    #[test]
    fn multi_char_alias_list_works() {
        cmd()
            .args(["snapshot", "ls", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("List saved snapshots"));
    }

    #[test]
    fn multi_char_alias_diff_works() {
        cmd()
            .args(["snapshot", "df", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Compare two snapshot files"));
    }

    // -- short flags on options --

    #[test]
    fn short_flag_content_works() {
        let left = "/etc/hostname";
        let right = "/etc/hostname";
        cmd()
            .args(["dir", "compare", "-c", left, right])
            .assert()
            .success();
    }

    #[test]
    fn short_flag_format_works() {
        let left = "/etc/hostname";
        let right = "/etc/hostname";
        cmd()
            .args(["dir", "compare", "-f", "csv", left, right])
            .assert()
            .success()
            .stdout(predicate::str::contains("status,name"));
    }

    #[test]
    fn short_flag_dry_run_works() {
        let left = "/etc/hostname";
        let right = "/etc/hostname";
        cmd()
            .args(["dir", "sync", "--copy-right", "-n", left, right])
            .assert()
            .success();
    }

    #[test]
    fn short_flag_ignore_case_works() {
        let left = "/etc/hostname";
        let right = "/etc/hostname";
        cmd()
            .args(["text", "compare", "-i", left, right])
            .assert()
            .success();
    }

    #[test]
    fn short_flag_grammar_works() {
        let left = "/etc/hostname";
        let right = "/etc/hostname";
        cmd()
            .args(["text", "compare", "-g", "plain-text", left, right])
            .assert()
            .success();
    }

    // -- help shows aliases --

    #[test]
    fn help_shows_top_level_aliases() {
        cmd()
            .args(["--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("[alias: d]"))
            .stdout(predicate::str::contains("[alias: t]"))
            .stdout(predicate::str::contains("[alias: s]"));
    }

    #[test]
    fn help_shows_subcommand_aliases() {
        cmd()
            .args(["dir", "--help"])
            .assert()
            .success()
            .stdout(predicate::str::contains("[aliases: c, cmp]"))
            .stdout(predicate::str::contains("[aliases: s, syn]"));
    }
}
