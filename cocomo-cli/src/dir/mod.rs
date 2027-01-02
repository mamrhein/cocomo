// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Directory comparison and synchronization command logic.

mod display;
mod filter;
mod render;
mod sort;
mod summary;

#[cfg(test)]
mod test_helpers;

use std::{
    io::{IsTerminal, Write},
    path::Path,
};

use cocomo_lib::{
    CopyOptions, FilePermissions, ScanWarning, WritableFileSystem,
    compare::{
        CompareConfig, compare_directories_node, compare_directories_pair_node,
    },
    error::{FsOperation, wrap},
    report::{ReportConfig, ReportFormat, generate_report},
    sync::{
        SyncOperation, SyncResult, SyncRules, plan_sync, plan_sync_pair,
        sync_directories, sync_directories_pair,
    },
    transfer::FsPair,
    write_file_atomic,
};
pub(crate) use display::{format_size, sanitize_name};
use filter::ViewOptions;
use render::{
    print_comparison_csv, print_comparison_json, print_comparison_tree,
};
use sort::sort_entries;
use summary::{collect_and_count, print_summary};

use crate::{
    cli::{DirCommand, DirCompareArgs, DirSyncArgs, OutputFormat},
    error::{CliError, DiffResult, fs_error_to_cli},
    resolver::{EndpointPair, EndpointResolver, resolve_endpoint_pair},
};

// ---------------------------------------------------------------------------
// Command dispatch
// ---------------------------------------------------------------------------

/// Print one non-fatal scan warning to stderr, sanitizing untrusted names so
/// a crafted archive entry cannot drive the terminal.
fn print_scan_warning(warning: &ScanWarning) {
    eprintln!(
        "warning: provider `{}` skipped rejected entry `{}`",
        sanitize_name(&warning.provider),
        sanitize_name(&warning.entry)
    );
}

/// Print non-fatal scan warnings to stderr.
fn print_scan_warnings(warnings: &[ScanWarning]) {
    for warning in warnings {
        print_scan_warning(warning);
    }
}

pub(crate) async fn run_dir<R: EndpointResolver>(
    cmd: &DirCommand,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    match cmd {
        DirCommand::Compare(args) => dir_compare(args, resolver).await,
        DirCommand::Sync(args) => dir_sync(args, resolver).await,
    }
}

pub(crate) async fn dir_compare<R: EndpointResolver>(
    args: &DirCompareArgs,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    // Compile the filters before any I/O so an unusable `--filter` pattern
    // fails immediately instead of after a full scan.
    let view = ViewOptions::from_args(args)?;
    let (pair, left, right) = resolve_endpoint_pair(
        resolver,
        &args.left,
        &args.right,
        args.profile.as_deref(),
    )
    .await?;
    let config = if args.content {
        CompareConfig::full()
    } else {
        CompareConfig::meta_data_only()
    };

    let comparison = match pair {
        EndpointPair::Shared(fs) => {
            compare_directories_node(&*fs, &left, &right, &config, None, None)
                .await?
        }
        EndpointPair::Separate(left_fs, right_fs) => {
            compare_directories_pair_node(
                &*left_fs, &*right_fs, &left, &right, &config, None, None,
            )
            .await?
        }
    };

    print_scan_warnings(&comparison.warnings);

    // Flatten, filter, and count visible entries in one pass so that both
    // the output and the summary reflect the same set of entries. Text
    // output is rendered as a tree, so the tree-aware filter must match
    // what the renderer shows.
    let use_tree_filter = args.format == OutputFormat::Text;
    let (mut visible_entries, summary) =
        collect_and_count(&comparison.entries, &view, use_tree_filter);

    match args.format {
        OutputFormat::Text => {
            print_comparison_tree(&comparison, &view);
        }
        OutputFormat::Csv => {
            if let Some(sort) = args.sort {
                sort_entries(&mut visible_entries, sort);
            }
            print_comparison_csv(&visible_entries);
        }
        OutputFormat::Json => {
            print_comparison_json(&visible_entries, &summary);
        }
    }

    // Print summary unless suppressed via --no-summary.
    if !args.no_summary {
        print_summary(&summary, args.summary);
    }

    // Write report file if requested. An atomic write keeps a previous
    // report intact if the write fails and never follows a symlink planted
    // at the destination (issue #154).
    if let Some(ref report_path) = args.report {
        let report_format: ReportFormat = args.report_format.clone().into();
        let report_config = build_report_config(args);
        let report =
            generate_report(&comparison, report_format, &report_config)?;
        write_file_atomic(
            report_path,
            report.as_bytes(),
            FilePermissions::Preserve,
        )
        .await
        .map_err(|e| wrap(e, FsOperation::Write, report_path.clone()))?;
        println!("Report written to {}.", report_path.display());
    }

    // Surface non-fatal scan errors instead of reporting a possibly
    // incomplete comparison as authoritative.
    if !comparison.errors.is_empty() {
        for err in &comparison.errors {
            eprintln!("error: {err}");
        }
        return Err(CliError::FsErrors(comparison.errors));
    }

    if summary.different_count() > 0 || summary.orphan_count() > 0 {
        Ok(DiffResult::HasDiffs)
    } else {
        Ok(DiffResult::NoDiffs)
    }
}

pub(super) fn build_report_config(args: &DirCompareArgs) -> ReportConfig {
    // Derive report config from the CLI filter flags, mirroring the
    // display show-mask semantics: the flags select the status roles to
    // include; no flag includes everything, both flags include
    // differences and orphans but not equal entries.
    let include_same = !args.show_different && !args.show_orphans;
    let include_different = args.show_different || !args.show_orphans;
    let include_orphans = args.show_orphans || !args.show_different;

    ReportConfig {
        include_same,
        include_different,
        include_orphans,
        include_subdirectories: true,
        include_file_details: true,
        max_depth: args.max_depth,
    }
}

/// Resolve the sync operation from the CLI operation flags.
///
/// The flags are group members declared `required` and `multiple =
/// false`, so a parsed argument set selects exactly one operation. The
/// `None` case is unreachable through the CLI and reported as a usage
/// error instead of falling back to a default.
fn sync_operation(args: &DirSyncArgs) -> Result<SyncOperation, CliError> {
    let selected = [
        (args.mirror_left, SyncOperation::MirrorLeft),
        (args.mirror_right, SyncOperation::MirrorRight),
        (args.update_newer, SyncOperation::UpdateNewer),
        (args.update_both, SyncOperation::UpdateBoth),
        (args.copy_left, SyncOperation::CopyLeft),
        (args.copy_right, SyncOperation::CopyRight),
        (args.copy_newer, SyncOperation::CopyNewer),
        (args.delete_orphans, SyncOperation::DeleteOrphans),
    ];
    selected
        .into_iter()
        .find_map(|(is_set, operation)| is_set.then_some(operation))
        .ok_or_else(|| {
            CliError::Usage(
                "no sync operation given; pass one of --mirror-left, \
                 --mirror-right, --update-newer, --update-both, --copy-left, \
                 --copy-right, --copy-newer or --delete-orphans"
                    .into(),
            )
        })
}

/// Plan or execute a sync, depending on `rules.dry_run`.
async fn run_sync<N>(
    pair: &EndpointPair<N>,
    left: &Path,
    right: &Path,
    rules: &SyncRules,
) -> Result<SyncResult, CliError>
where
    N: WritableFileSystem<Nid = u64>,
{
    Ok(match pair {
        EndpointPair::Shared(fs) => {
            if rules.dry_run {
                plan_sync(&**fs, left, right, rules)
                    .await
                    .map_err(fs_error_to_cli)?
            } else {
                sync_directories(&**fs, left, right, rules)
                    .await
                    .map_err(fs_error_to_cli)?
            }
        }
        EndpointPair::Separate(left_fs, right_fs) => {
            let fs_pair = FsPair::Separate(&**left_fs, &**right_fs);
            if rules.dry_run {
                plan_sync_pair(fs_pair, left, right, rules)
                    .await
                    .map_err(fs_error_to_cli)?
            } else {
                sync_directories_pair(fs_pair, left, right, rules)
                    .await
                    .map_err(fs_error_to_cli)?
            }
        }
    })
}

/// Ask the user to confirm an executing sync on the terminal.
///
/// Scripts and piped runs have no terminal to answer on; they must opt
/// in with `--yes` instead of silently approving whatever is on stdin.
fn confirm(
    operation: SyncOperation,
    transfers: usize,
) -> Result<bool, CliError> {
    let stdin = std::io::stdin();
    if !stdin.is_terminal() {
        return Err(CliError::Usage(format!(
            "`{}` deletes or overwrites files; confirm with --yes or preview \
             with --dry-run (no terminal to ask on)",
            operation.label()
        )));
    }
    let plural = if transfers == 1 { "" } else { "s" };
    print!("Proceed with {transfers} transfer{plural}? [y/N] ");
    std::io::stdout().flush().map_err(|e| {
        CliError::Usage(format!("cannot write to the terminal: {e}"))
    })?;
    let mut answer = String::new();
    stdin.read_line(&mut answer).map_err(|e| {
        CliError::Usage(format!("cannot read from the terminal: {e}"))
    })?;
    Ok(matches!(
        answer.trim().to_ascii_lowercase().as_str(),
        "y" | "yes"
    ))
}

pub(crate) async fn dir_sync<R: EndpointResolver>(
    args: &DirSyncArgs,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    // Validate the operation before touching any endpoint: a missing or
    // ambiguous operation is a usage error and must not even resolve the
    // endpoints (issue #120).
    let operation = sync_operation(args)?;

    let (pair, left, right) = resolve_endpoint_pair(
        resolver,
        &args.left,
        &args.right,
        args.profile.as_deref(),
    )
    .await?;

    // Every operation destroys data on one side: the mirroring operations
    // and `--delete-orphans` remove entries, the copy and update
    // operations overwrite a differing or older file. Without `--yes` the
    // plan is therefore computed first and shown for confirmation.
    let needs_confirmation = !args.dry_run && !args.yes;
    let mut rules = SyncRules {
        operation,
        dry_run: args.dry_run || needs_confirmation,
        compare_content: args.compare_files,
        // A CLI Follow links flag is out of scope; plan with links
        // preserved as before.
        follow_links: false,
        copy_options: CopyOptions::default(),
    };

    let mut result = run_sync(&pair, &left, &right, &rules).await?;

    // Warnings are printed once from the initial plan; the post-confirmation
    // rescan below reuses the same providers and prints only new warnings.
    print_scan_warnings(&result.warnings);

    // Surface non-fatal scan errors before reporting the plan, which may
    // be incomplete.
    if !result.errors.is_empty() {
        for err in &result.errors {
            eprintln!("error: {err}");
        }
        return Err(CliError::FsErrors(result.errors));
    }

    // Report entries that were excluded from the plan because a file
    // collides with a directory of the same name.
    for conflict in &result.conflicts {
        // Conflict text embeds untrusted entry names; keep control
        // sequences out of the terminal (issue #136).
        println!("skipped: {}", sanitize_name(&conflict.to_string()));
    }

    // Report two-sided entries the directional copy operations left
    // untouched because the target side alone is newer.
    if result.skipped_newer > 0 {
        println!("skipped: {} newer on target", result.skipped_newer);
    }

    // Print planned items.
    if result.planned.is_empty() {
        if result.conflicts.is_empty() && result.skipped_newer == 0 {
            println!("Directories are already in sync. No actions needed.");
            return Ok(DiffResult::NoDiffs);
        }
        // Only clashes or newer-on-target skips were found: something
        // was reported even though no transfer was possible.
        return Ok(DiffResult::HasDiffs);
    }

    let mode = if args.dry_run { "[DRY RUN] " } else { "" };

    println!(
        "{}Planned {} transfers ({}):",
        mode,
        result.planned.len(),
        operation.label(),
    );

    for item in &result.planned {
        // Planned paths may contain names from untrusted endpoints.
        println!(
            "  {} {}",
            item.action.label(),
            sanitize_name(&item.rel_path)
        );
    }

    if needs_confirmation {
        if !confirm(operation, result.planned.len())? {
            println!("Aborted. Nothing was changed.");
            return Ok(DiffResult::HasDiffs);
        }
        // The plan above was only computed; execute it now that the user
        // agreed. Re-scan so the transfer reflects the current trees.
        let planned_warnings = result.warnings.clone();
        rules.dry_run = false;
        result = run_sync(&pair, &left, &right, &rules).await?;
        for warning in &result.warnings {
            if !planned_warnings.contains(warning) {
                print_scan_warning(warning);
            }
        }
        if !result.errors.is_empty() {
            for err in &result.errors {
                eprintln!("error: {err}");
            }
            return Err(CliError::FsErrors(result.errors));
        }
    }

    // Print transfer results if executed.
    if let Some(ref transfer) = result.transfer {
        println!(
            "\nTransfer complete: {} succeeded, {} failed",
            transfer.succeeded, transfer.failed,
        );
        // A failed transfer aborts the operation: print each error and
        // surface them as a hard failure (exit code 2).
        if transfer.failed > 0 {
            for err in &transfer.errors {
                eprintln!("error: {err}");
            }
            return Err(CliError::TransferErrors(transfer.errors.clone()));
        }
    }

    Ok(DiffResult::HasDiffs)
}
