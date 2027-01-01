// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

mod diff;

use std::path::Path;

use cocomo_lib::{
    NodeFileSystem, generate_unified_diff_with_settings,
    text::{TextCompareSettings, compare_texts},
};
use diff::print_text_diff_table;

use crate::{
    cli::{
        GrammarArg, TextCommand, TextCompareArgs, TextDiffArgs, WhitespaceArg,
    },
    dir::sanitize_name,
    error::{CliError, DiffResult},
    resolver::{EndpointPair, EndpointResolver, resolve_endpoint_pair},
};

// ---------------------------------------------------------------------------
// Text commands
// ---------------------------------------------------------------------------

/// Default bound on the size of a single text input, in bytes. The text
/// commands hold both inputs in memory to diff them, so an unbounded read
/// of a huge file would exhaust memory; `--max-size` overrides it.
pub(crate) const DEFAULT_MAX_TEXT_SIZE: u64 = 4 * 1024 * 1024;

pub(crate) async fn run_text<R: EndpointResolver>(
    cmd: &TextCommand,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    match cmd {
        TextCommand::Compare(args) => text_compare(args, resolver).await,
        TextCommand::Diff(args) => text_diff(args, resolver).await,
    }
}

pub(super) fn build_text_settings(
    ignore_case: bool,
    whitespace: WhitespaceArg,
    ignore_blank_lines: bool,
    ignore_comments: bool,
    grammar: Option<GrammarArg>,
) -> TextCompareSettings {
    let mut settings = TextCompareSettings::new();
    settings.ignore_case = ignore_case;
    settings.whitespace_mode = whitespace.clone().into();
    settings.ignore_blank_lines = ignore_blank_lines;
    settings.ignore_comments = ignore_comments;
    if let Some(g) = grammar {
        settings.grammar = Some(g.into());
    }
    settings
}

/// Read `path` through `fs` as text, rejecting input that is larger than
/// `max_size` bytes or not valid UTF-8.
///
/// A lossy decode would turn distinct invalid byte sequences into the same
/// replacement character, so two different binary files could compare equal
/// and a diff of them would be misleading. `endpoint` is the argument as
/// typed by the user, used in error messages.
async fn read_text<F: NodeFileSystem + ?Sized>(
    fs: &F,
    path: &Path,
    endpoint: &str,
    max_size: u64,
) -> Result<String, CliError> {
    // The metadata check avoids transferring a file that is certainly too
    // large. It is best effort: providers may report no usable size, which
    // is why the bounded read below remains the actual guarantee.
    if let Some(meta) = fs.metadata_path(path).await.ok()
        && meta.size > max_size
    {
        return Err(CliError::FileTooLarge {
            path: endpoint.to_string(),
            size: meta.size,
            max: max_size,
        });
    }

    // Read one byte more than allowed, so a file whose metadata understated
    // its size is still rejected without loading it whole.
    let bytes = fs
        .read_path(path, Some(0..max_size.saturating_add(1)))
        .await?;
    if bytes.len() as u64 > max_size {
        return Err(CliError::FileTooLarge {
            path: endpoint.to_string(),
            size: bytes.len() as u64,
            max: max_size,
        });
    }

    std::str::from_utf8(&bytes)
        .map(str::to_string)
        .map_err(|e| CliError::NotUtf8 {
            path: endpoint.to_string(),
            offset: e.valid_up_to(),
        })
}

/// Borrow the two filesystem instances that service an endpoint pair.
///
/// Endpoints with equal resolved identities share one instance, so one
/// connection services both sides — the same rule `dir compare` gets from
/// [`resolve_endpoint_pair`].
fn pair_sides<N>(pair: &EndpointPair<N>) -> (&N, &N) {
    match pair {
        EndpointPair::Shared(fs) => (&**fs, &**fs),
        EndpointPair::Separate(left_fs, right_fs) => (&**left_fs, &**right_fs),
    }
}

pub(super) async fn text_compare<R: EndpointResolver>(
    args: &TextCompareArgs,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    let (pair, left_path, right_path) = resolve_endpoint_pair(
        resolver,
        &args.left,
        &args.right,
        args.profile.as_deref(),
    )
    .await?;
    let (left_fs, right_fs) = pair_sides(&pair);
    let left_content =
        read_text(left_fs, &left_path, &args.left, args.max_size).await?;
    let right_content =
        read_text(right_fs, &right_path, &args.right, args.max_size).await?;

    let settings = build_text_settings(
        args.ignore_case,
        args.ignore_whitespace.clone(),
        args.ignore_blank_lines,
        args.ignore_comments,
        args.grammar.clone(),
    );

    let diff = compare_texts(&left_content, &right_content, &settings);

    if diff.is_empty() {
        println!("Files are identical.");
        return Ok(DiffResult::NoDiffs);
    }

    let left_name = left_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| args.left.clone());
    let right_name = right_path
        .file_name()
        .map(|n| n.to_string_lossy().to_string())
        .unwrap_or_else(|| args.right.clone());

    // File names from untrusted endpoints must not drive the terminal
    // (issue #136).
    print_text_diff_table(
        &diff,
        &sanitize_name(&left_name),
        &sanitize_name(&right_name),
    );

    println!(
        "\n{} differences found ({} lines left, {} lines right)",
        diff.differences.len(),
        diff.left_line_count,
        diff.right_line_count,
    );

    Ok(DiffResult::HasDiffs)
}

pub(super) fn truncate(s: &str, max: usize) -> String {
    if s.len() <= max {
        return s.to_string();
    }
    // The cut point may fall inside a multi-byte character, so snap down to
    // the nearest char boundary before slicing.
    let end = s.floor_char_boundary(max.saturating_sub(3));
    format!("{}...", &s[..end])
}

pub(super) async fn text_diff<R: EndpointResolver>(
    args: &TextDiffArgs,
    resolver: &R,
) -> Result<DiffResult, CliError> {
    let (pair, left_path, right_path) = resolve_endpoint_pair(
        resolver,
        &args.left,
        &args.right,
        args.profile.as_deref(),
    )
    .await?;
    let (left_fs, right_fs) = pair_sides(&pair);
    let left_content =
        read_text(left_fs, &left_path, &args.left, args.max_size).await?;
    let right_content =
        read_text(right_fs, &right_path, &args.right, args.max_size).await?;

    let settings = build_text_settings(
        args.ignore_case,
        args.ignore_whitespace.clone(),
        args.ignore_blank_lines,
        args.ignore_comments,
        args.grammar.clone(),
    );

    let diff = compare_texts(&left_content, &right_content, &settings);

    if diff.is_empty() {
        return Ok(DiffResult::NoDiffs);
    }

    // The hunk layout comes from the shared patch renderer, so `text diff`
    // output is a valid unified diff that `patch` can consume, and honours
    // the same comparison settings as `text compare`.
    let unified = generate_unified_diff_with_settings(
        &args.left,
        &args.right,
        &left_content,
        &right_content,
        &settings,
    );

    print!("{unified}");

    Ok(DiffResult::HasDiffs)
}

#[cfg(test)]
mod tests {
    use super::truncate;

    #[test]
    fn short_string_is_unchanged() {
        assert_eq!(truncate("hello", 10), "hello");
    }

    #[test]
    fn long_string_is_truncated_with_ellipsis() {
        assert_eq!(truncate("abcdefghij", 8), "abcde...");
    }

    #[test]
    fn cut_point_inside_multibyte_char_does_not_panic() {
        // '✅' occupies bytes 56..59, so a naive cut at byte 57 would panic.
        let line = format!("{}✅tail", "x".repeat(56));
        assert_eq!(truncate(&line, 60), format!("{}...", "x".repeat(56)));
    }

    #[test]
    fn max_smaller_than_ellipsis_returns_only_ellipsis() {
        assert_eq!(truncate("abcdef", 2), "...");
    }
}
