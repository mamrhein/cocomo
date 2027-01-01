// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

use std::path::{Path, PathBuf};

use cocomo_lib::{
    error::{FsError, FsOperation, wrap},
    snapshot::{
        Snapshot, SnapshotEntry, SnapshotEntryStatus, capture_snapshot_node,
    },
};

use crate::{
    cli::{
        SnapshotCaptureArgs, SnapshotCommand, SnapshotDiffArgs,
        SnapshotListArgs,
    },
    dir::{format_size, sanitize_name},
    error::{CliError, DiffResult, fs_error_to_cli},
    resolver::{EndpointResolver, resolve_endpoint},
};

// ---------------------------------------------------------------------------
// Snapshot commands
// ---------------------------------------------------------------------------

pub(crate) async fn run_snapshot<R: EndpointResolver>(
    cmd: &SnapshotCommand,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    match cmd {
        SnapshotCommand::Capture(args) => {
            snapshot_capture(args, resolver).await
        }
        SnapshotCommand::List(args) => snapshot_list(args).await,
        SnapshotCommand::Diff(args) => snapshot_diff(args).await,
    }
}

pub(crate) async fn snapshot_capture<R: EndpointResolver>(
    args: &SnapshotCaptureArgs,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    let (fs, in_path) =
        resolve_endpoint(resolver, &args.path, args.profile.as_deref())
            .await?;
    let snapshot =
        capture_snapshot_node(&*fs, resolver.provider_id(&*fs), &in_path)
            .await
            .map_err(fs_error_to_cli)?;

    let output_path = args.output.clone().unwrap_or_else(|| {
        let dir_name = in_path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        PathBuf::from(format!("{dir_name}.snap"))
    });

    snapshot.save_to_file(&output_path).await?;

    println!(
        "Snapshot captured: {} entries -> {}",
        snapshot.entry_count(),
        output_path.display(),
    );

    Ok(DiffResult::NoDiffs)
}

pub(crate) async fn snapshot_list(
    args: &SnapshotListArgs,
) -> Result<DiffResult, CliError> {
    let entries = tokio::fs::read_dir(&args.directory)
        .await
        .map_err(|e| wrap(e, FsOperation::ReadDir, args.directory.clone()))?;

    // Files that could not be listed or loaded are collected instead of
    // skipped: a snapshot store with a corrupt file must not look empty,
    // and an aborted walk must not look complete.
    let mut snapshots = Vec::new();
    let mut errors: Vec<FsError> = Vec::new();
    let mut reader = entries;
    loop {
        match reader.next_entry().await {
            Ok(Some(entry)) => {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) == Some("snap") {
                    match Snapshot::load_from_file(&path).await {
                        Ok(snap) => snapshots.push((path, snap)),
                        Err(e) => {
                            errors.push(snapshot_error(&e, &path));
                        }
                    }
                }
            }
            Ok(None) => break,
            Err(e) => {
                // A failed `next_entry` repeats, so record it once and stop
                // rather than spinning on the same error.
                errors.push(wrap(
                    e,
                    FsOperation::ReadDir,
                    args.directory.clone(),
                ));
                break;
            }
        }
    }

    if snapshots.is_empty() {
        println!("No snapshots found in {}.", args.directory.display());
    } else {
        snapshots.sort_by(|a, b| a.0.file_name().cmp(&b.0.file_name()));

        println!("{:<40} {:>12}  {:>20}", "File", "Entries", "Created");
        println!(
            "{:<40} {:>12}  {:>20}",
            "----------------------------------------",
            "------------",
            "--------------------",
        );

        for (path, snap) in &snapshots {
            let file_name =
                path.file_name().unwrap_or_default().to_string_lossy();
            let created = snap.created_at.format("%Y-%m-%d %H:%M:%S");
            println!(
                "{:<40} {:>12}  {}",
                // File names come from the file system and may carry
                // control sequences (issue #136).
                sanitize_name(&file_name),
                snap.entry_count(),
                created,
            );
        }
    }

    if errors.is_empty() {
        return Ok(DiffResult::NoDiffs);
    }

    // The list above is incomplete; report each failure and exit nonzero so
    // a script cannot read the partial listing as the whole store.
    for err in &errors {
        eprintln!("error: {err}");
    }
    Err(CliError::FsErrors(errors))
}

/// Attach `path` to a snapshot load error whose variant carries none, so
/// the report names the file the user has to look at.
///
/// A parse failure or a size/entry-limit rejection is reported by the
/// loader without a path; the file name is only known here, where the
/// directory entry is being inspected.
fn snapshot_error(err: &FsError, path: &Path) -> FsError {
    match err {
        FsError::Io {
            operation,
            path: err_path,
            message,
        } if err_path.as_os_str().is_empty() => FsError::Io {
            operation: *operation,
            path: path.to_path_buf(),
            message: message.clone(),
        },
        FsError::InvalidArgument {
            operation,
            path: err_path,
            message,
        } if err_path.as_os_str().is_empty() => FsError::InvalidArgument {
            operation: *operation,
            path: path.to_path_buf(),
            message: message.clone(),
        },
        other => other.clone(),
    }
}

pub(crate) async fn snapshot_diff(
    args: &SnapshotDiffArgs,
) -> Result<DiffResult, CliError> {
    // Attach the offending file to loader errors (parse failures and
    // over-limit rejections carry no path of their own).
    let left_snap = Snapshot::load_from_file(&args.left)
        .await
        .map_err(|e| snapshot_error(&e, &args.left))?;
    let right_snap = Snapshot::load_from_file(&args.right)
        .await
        .map_err(|e| snapshot_error(&e, &args.right))?;

    // Build path-indexed maps for both snapshots.
    let left_map: std::collections::HashMap<&PathBuf, &SnapshotEntry> =
        left_snap.entries.iter().map(|e| (&e.path, e)).collect();
    let right_map: std::collections::HashMap<&PathBuf, &SnapshotEntry> =
        right_snap.entries.iter().map(|e| (&e.path, e)).collect();

    let mut all_paths: std::collections::BTreeSet<&PathBuf> =
        std::collections::BTreeSet::new();
    for path in left_map.keys() {
        all_paths.insert(path);
    }
    for path in right_map.keys() {
        all_paths.insert(path);
    }

    let mut modified = 0;
    let mut added = 0;
    let mut deleted = 0;

    println!(
        "{:<6} {:<40} {:>12} {:>12}",
        "Stat", "Path", "Left Size", "Right Size"
    );
    println!(
        "{:<6} {:<40} {:>12} {:>12}",
        "----",
        "----------------------------------------",
        "------------",
        "------------"
    );

    for path in &all_paths {
        let (left_entry, right_entry) =
            (left_map.get(path), right_map.get(path));

        let (status, _status_str) = match (left_entry, right_entry) {
            (Some(l), Some(r)) => {
                if l.size != r.size || l.modified != r.modified {
                    modified += 1;
                    ("M", SnapshotEntryStatus::Modified)
                } else {
                    continue; // unchanged
                }
            }
            (None, Some(_)) => {
                added += 1;
                ("A", SnapshotEntryStatus::Added)
            }
            (Some(_), None) => {
                deleted += 1;
                ("D", SnapshotEntryStatus::Deleted)
            }
            _ => unreachable!(),
        };

        let left_size = left_entry
            .map(|e| format_size(e.size))
            .unwrap_or("-".to_string());
        let right_size = right_entry
            .map(|e| format_size(e.size))
            .unwrap_or("-".to_string());

        println!(
            "{:<6} {:<40} {:>12} {:>12}",
            status,
            // Paths loaded from snapshot files are untrusted (issue #136).
            sanitize_name(&path.display().to_string()),
            left_size,
            right_size
        );
    }

    let total_changes = modified + added + deleted;
    if total_changes == 0 {
        println!("\nSnapshots are identical.");
        return Ok(DiffResult::NoDiffs);
    }

    println!(
        "\nSnapshot diff: {} modified, {} added, {} deleted ({} total)",
        modified, added, deleted, total_changes,
    );

    Ok(DiffResult::HasDiffs)
}
