// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Controller: the single owner of all `APP_STATE` mutations.
//!
//! Components never write to the global atom directly; they call the
//! functions in this module. Async work goes through
//! [`process_session_action`], which turns [`SessionAction`] intents from
//! the key handlers into spawned tasks. Every task follows the same lock
//! discipline — extract inputs under a short-lived read lock, run the async
//! operation outside any lock, write the result back under a fresh write
//! lock (targeting the originating session by id) — implemented once in
//! [`spawn_task`].
//!
//! All `cocomo-lib` and filesystem access in this module returns the typed
//! [`TuiError`], whose variants carry path context; failures surface in the
//! `AlertModal` via [`report_error`]. File I/O uses `fs_err::tokio` so
//! every error names the path it operated on.

use std::{
    collections::HashSet,
    future::Future,
    path::{Path, PathBuf},
};

use cocomo_lib::{
    CompareConfig, ContentCache, CopyOptions, DirComparison, DirEntry,
    DirEntryStatus, Endpoint, FsError, FsPair, Grammar, LocalEndpoints,
    NodeFileSystem, NullPrompter, PatchResult, Prompter, Provider, ProviderId,
    SessionConfig, SessionType as LibSessionType, Snapshot, SnapshotManager,
    SyncOperation, SyncResult, SyncRules, TextContentEdit, apply_patch,
    capture_snapshot_node, compare_texts, default_session_dir,
    default_snapshot_dir, execute_transfers,
    filter::FilterSet,
    generate_unified_diff_with_settings, list_saved_sessions,
    report::generate_report,
    resolve_final_target, resolve_follow_links, sanitize_session_file_name,
    session_file_exists_in,
    workspace::{WindowWorkspace, Workspace},
    write_content,
};
use ratatui_kit::crossterm::event::{KeyCode, KeyEvent};

use crate::{
    cli::resolve_startup_side,
    error::{Result, TuiError},
    keys::{self, Cmd, dialog_choice, handle_session_key, navigate},
    menu::{self, MenuEntry, MenuState},
    profiles::ProfileManager,
    session_store::session_to_config,
    snapshot_model::{
        SnapshotDiffView, SnapshotListing, classify_entries, sort_listings,
    },
    state::{
        APP_STATE, AppState, DirView, FilterDef, NewSessionDraft,
        NewSessionFocus, ProfileEditorDraft, ProfileEditorFocus, ProfilesPage,
        ProfilesState, SessionAction, SessionContent, SessionMode,
        SessionView, SettingItem, StatusFilter, TextRules, TextSide,
        TextSource, TransferChoice, TransferMenuState,
    },
};

/// Compare two directories and return the raw result.
///
/// The scan runs to full depth so the dir view can expand directories in
/// place without re-comparing; sync planning is unaffected (it uses its own
/// [`SyncRules`]).
///
/// Takes explicit endpoints instead of a `&mut SessionView` so callers can
/// run it inside a spawned task without holding the `APP_STATE` lock across
/// an `await` — and without constructing a throwaway session just to satisfy
/// the signature. Use [`SessionView::set_comparison`] to put the result
/// into a session. Both sides on the same provider instance compare
/// through the single-filesystem path; a mixed pair compares across
/// providers.
pub(crate) async fn compare(
    left: &Endpoint,
    right: &Endpoint,
    compare_content: bool,
    follow_links: bool,
    preserve_links: bool,
) -> Result<DirComparison> {
    let cache = ContentCache::default_config();

    let mut config = if compare_content {
        CompareConfig::full()
    } else {
        CompareConfig::meta_data_only()
    };
    // The link policy is resolved per session: the session's "Follow
    // links" override against the global default, plus the effective
    // `preserve_links` copy option.
    config.follow_links = follow_links;
    config.preserve_links = preserve_links;

    if left.same_provider(right) {
        Ok(cocomo_lib::compare_directories_node(
            left.fs(),
            left.path(),
            right.path(),
            &config,
            Some(&cache),
            None,
        )
        .await?)
    } else {
        Ok(cocomo_lib::compare_directories_pair_node(
            left.fs(),
            right.fs(),
            left.path(),
            right.path(),
            &config,
            Some(&cache),
            None,
        )
        .await?)
    }
}

/// The final target of `endpoint` as a new endpoint, or `None` when it
/// isn't a symlink (callers keep the endpoint itself then). Resolving
/// through a broken or non-symlink path yields `None` as well.
async fn resolve_link_endpoint(endpoint: &Endpoint) -> Option<Endpoint> {
    let fs = endpoint.fs();
    let id = fs.resolve_path(endpoint.path()).await.ok()?;
    let node = fs.get_node(id).ok()?;
    if !node.kind().is_symlink() {
        return None;
    }
    let target = resolve_final_target(fs, id).await?;
    let node = fs.get_node(target).ok()?;
    Some(endpoint.with_path(node.path()))
}

/// The endpoints to open a comparison of `left` and `right` on: when both
/// sides are links the pair resolves to the links' final targets, so the
/// user compares what's behind the links rather than the links
/// themselves. With only one side a link the pair is kept as-is, since
/// the other side has no equivalent jump.
pub(crate) async fn resolve_open_pair(
    left: Endpoint,
    right: Endpoint,
) -> (Endpoint, Endpoint) {
    match (
        resolve_link_endpoint(&left).await,
        resolve_link_endpoint(&right).await,
    ) {
        (Some(left), Some(right)) => (left, right),
        _ => (left, right),
    }
}

/// Detect a suitable grammar for syntax classification based on file
/// extension.
fn detect_grammar(path: &Path) -> Grammar {
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

    match ext {
        "rs" => Grammar::rust(),
        "py" => Grammar::python(),
        "c" | "h" | "cpp" | "hpp" => Grammar::c(),
        _ => Grammar::plain_text(),
    }
}

/// Read a text file for comparison through its endpoint's provider.
///
/// A missing file yields empty content: one side of a comparison can
/// legitimately not exist (an orphan entry), and the diff then shows the
/// other side as entirely added. Any other failure is propagated with the
/// provider's structured error context instead of being swallowed.
async fn read_text_file(fs: &Provider, path: &Path) -> Result<String> {
    match fs.read_path(path, None).await {
        Ok(bytes) => Ok(String::from_utf8_lossy(&bytes).into_owned()),
        Err(FsError::NotFound { .. }) => Ok(String::new()),
        Err(e) => Err(TuiError::Lib(e)),
    }
}

/// Files larger than this are skipped by the content scan (issue #97,
/// phase 4): content filtering targets source-code-sized text files, and
/// the cap keeps huge or binary files from making the scan expensive.
const CONTENT_SCAN_SIZE_CAP: u64 = 1024 * 1024;

/// Insert `rel` and every ancestor directory path into `matches`.
///
/// The tree gate in [`crate::state::SessionView::entry_visible`] tests
/// directories by membership too, so a matching file must keep its whole
/// ancestor chain visible.
fn mark_content_match(matches: &mut HashSet<String>, rel: &str) {
    matches.insert(rel.to_owned());
    let mut prefix = rel;
    while let Some(pos) = prefix.rfind('/') {
        prefix = &prefix[..pos];
        matches.insert(prefix.to_owned());
    }
}

/// Walk the retained comparison tree and collect the paths whose file
/// content passes `filter`'s content regex.
///
/// Directories are not read — they pass through ancestor marking of their
/// matching descendants (a directory whose whole subtree misses the regex
/// stays hidden). Sides larger than [`CONTENT_SCAN_SIZE_CAP`] are skipped
/// and so never match.
///
/// `read` is handed the side (`0` = left, `1` = right) and the entry's
/// `/`-separated comparison-root-relative path, and answers with the
/// side's text content, or `None` when the side is missing or unreadable
/// — a per-file failure only makes that file miss, it does not abort the
/// scan. The injection keeps the walk testable without real providers.
async fn collect_content_matches<F, Fut>(
    entries: &[DirEntry],
    filter: &FilterSet,
    read: F,
) -> HashSet<String>
where
    F: Fn(usize, String) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    let mut matches = std::collections::HashSet::new();
    // Explicit stack instead of async recursion: borrowing `sub_entries`
    // out of the owned tree across an await would otherwise require
    // boxed futures.
    let mut stack: Vec<(&[DirEntry], String)> = vec![(entries, String::new())];
    while let Some((level, prefix)) = stack.pop() {
        for entry in level {
            let rel = if prefix.is_empty() {
                entry.name.clone()
            } else {
                format!("{prefix}/{}", entry.name)
            };
            let is_dir = entry.left.as_ref().is_some_and(|l| l.is_dir)
                || entry.right.as_ref().is_some_and(|r| r.is_dir);
            if is_dir {
                if let Some(sub) = entry.sub_entries.as_deref() {
                    stack.push((&sub.entries, rel));
                }
                continue;
            }
            // A file matches when the content on either side matches —
            // the user searches for content in the compared pair, not on
            // one particular side.
            for (side, info) in [(0usize, &entry.left), (1, &entry.right)] {
                let Some(info) = info else { continue };
                if info.size > CONTENT_SCAN_SIZE_CAP {
                    continue;
                }
                if let Some(content) = read(side, rel.clone()).await
                    && filter.passes_content(&content)
                {
                    mark_content_match(&mut matches, &rel);
                    break;
                }
            }
        }
    }
    matches
}

/// Open a text comparison session with the given rule toggles.
///
/// The file contents are retained on the session so the settings modal can
/// re-run the comparison synchronously when a rule toggle changes.
async fn open_text_session(
    left: Endpoint,
    right: Endpoint,
    rules: TextRules,
) -> Result<SessionView> {
    // Detect grammar from the left file (fall back to right if the left
    // file is known to be missing; a remote left side is assumed present
    // since probing it would cost a round trip).
    let grammar = if left.is_local() && !left.path().exists() {
        detect_grammar(right.path())
    } else {
        detect_grammar(left.path())
    };

    // Read each file exactly once.
    let left_content = read_text_file(left.fs(), left.path()).await?;
    let right_content = read_text_file(right.fs(), right.path()).await?;

    // Run the text comparison; the session derives the merged row model
    // from the diff.
    let settings = rules.compare_settings(&grammar);
    let text_diff = compare_texts(&left_content, &right_content, &settings);

    Ok(SessionView::new_text_compare(
        left,
        right,
        text_diff,
        grammar,
        TextSource {
            left: left_content,
            right: right_content,
            rules,
        },
    ))
}

/// Run a default text comparison and create a new [`SessionView`].
async fn run_text_comparison(
    left: Endpoint,
    right: Endpoint,
) -> Result<SessionView> {
    open_text_session(left, right, TextRules::default()).await
}

/// Resolve and validate the two endpoints typed into the new-comparison
/// prompt.
///
/// Each side goes through the same parsing and resolution as
/// [`Cli::startup`](crate::cli::Cli::startup) — local paths canonicalize,
/// remote URLs resolve through the shared resolver chain — backed by a
/// [`NullPrompter`]: once the UI is up, credentials must come
/// from a profile or the keychain, never from a terminal prompt. Each
/// side authenticates with its picked profile id (`None` keeps the
/// resolver's auto-matching; local and zip sides ignore the choice, as
/// they need no credentials). Both endpoints
/// must exist, and the pair must be two directories (opened as a folder
/// comparison, returned as `true`) or two files (opened as a text diff,
/// returned as `false`); a mixed pair fails.
async fn resolve_new_session_pair(
    left: &str,
    left_profile: Option<&str>,
    right: &str,
    right_profile: Option<&str>,
) -> Result<(Endpoint, Endpoint, bool)> {
    let local = LocalEndpoints::new();
    let left = resolve_startup_side(left, left_profile, &NullPrompter, &local)
        .await?;
    let right =
        resolve_startup_side(right, right_profile, &NullPrompter, &local)
            .await?;
    let left_meta = left.fs().metadata_path(left.path()).await?;
    let right_meta = right.fs().metadata_path(right.path()).await?;
    if left_meta.is_dir && right_meta.is_dir {
        return Ok((left, right, true));
    }
    if left_meta.is_file() && right_meta.is_file() {
        return Ok((left, right, false));
    }
    Err(TuiError::InvalidPair)
}

/// Plan a sync operation (dry-run) for the given endpoints.
///
/// Takes explicit endpoints instead of a `&mut SessionView` so callers can
/// run it inside a spawned task without holding the `APP_STATE` lock across
/// an `await`.
async fn plan_sync_session(
    left: &Endpoint,
    right: &Endpoint,
    operation: SyncOperation,
    compare_content: bool,
    follow_links: bool,
    copy_options: &CopyOptions,
) -> Result<SyncResult> {
    let rules = SyncRules {
        operation,
        dry_run: true,
        compare_content,
        follow_links,
        copy_options: *copy_options,
    };

    if left.same_provider(right) {
        Ok(
            cocomo_lib::plan_sync(
                left.fs(),
                left.path(),
                right.path(),
                &rules,
            )
            .await?,
        )
    } else {
        Ok(cocomo_lib::plan_sync_pair(
            cocomo_lib::FsPair::Separate(left.fs(), right.fs()),
            left.path(),
            right.path(),
            &rules,
        )
        .await?)
    }
}

/// Execute a sync operation for the given endpoints.
///
/// Like [`plan_sync_session`], takes explicit endpoints so it can run in a
/// spawned task without holding a lock across an `await`.
async fn execute_sync_session(
    left: &Endpoint,
    right: &Endpoint,
    operation: SyncOperation,
    compare_content: bool,
    follow_links: bool,
    copy_options: &CopyOptions,
) -> Result<SyncResult> {
    let rules = SyncRules {
        operation,
        dry_run: false,
        compare_content,
        follow_links,
        copy_options: *copy_options,
    };

    if left.same_provider(right) {
        Ok(cocomo_lib::sync_directories(
            left.fs(),
            left.path(),
            right.path(),
            &rules,
        )
        .await?)
    } else {
        Ok(cocomo_lib::sync_directories_pair(
            cocomo_lib::FsPair::Separate(left.fs(), right.fs()),
            left.path(),
            right.path(),
            &rules,
        )
        .await?)
    }
}

/// Rebuild an endpoint from a saved session's provider reference.
///
/// Local refs resolve without any I/O. Remote refs re-resolve their
/// credentials through `prompter`, authenticated with the saved `profile`
/// when the session recorded one; the running TUI must pass a
/// [`NullPrompter`] because a terminal prompt would corrupt the alternate
/// screen.
async fn resolve_endpoint_ref(
    provider: &str,
    profile: Option<&str>,
    path: PathBuf,
    prompter: &dyn Prompter,
    local: &LocalEndpoints,
) -> Result<Endpoint> {
    Ok(local.from_ref(provider, profile, path, prompter).await?)
}

/// Create a session from a saved config.
///
/// Text-compare configs open as text sessions with their saved rule
/// toggles; `TextPatch` configs (issue #94) reuse the same text-compare
/// view, since the patch commands live in the text session's menu.
/// Dir-compare configs restore their comparison, display filters and name
/// filter. Any other session type is GUI-only and reported as unsupported
/// instead of silently opening the wrong kind of session.
async fn create_session_from_config(
    config: &SessionConfig,
) -> Result<SessionView> {
    // Rebuild both endpoints from their provider refs. Remote endpoints
    // re-resolve without prompting: the UI owns the terminal while this
    // runs, so credentials must come from a profile, the environment, or
    // the keychain.
    let prompter = NullPrompter;
    let local = LocalEndpoints::new();
    let left = resolve_endpoint_ref(
        &config.left.provider,
        config.left.profile.as_deref(),
        config.left.path.clone(),
        &prompter,
        &local,
    )
    .await?;
    let right = resolve_endpoint_ref(
        &config.right.provider,
        config.right.profile.as_deref(),
        config.right.path.clone(),
        &prompter,
        &local,
    )
    .await?;

    match config.session_type {
        LibSessionType::TextCompare | LibSessionType::TextPatch => {
            let rules = TextRules::from_settings(&config.settings);
            open_text_session(left, right, rules).await
        }
        LibSessionType::DirCompare => {
            open_dir_session(config, left, right).await
        }
        other => Err(TuiError::UnsupportedSessionType(other)),
    }
}

/// Create a directory comparison session (with restored filters) from a
/// saved config whose endpoints are already resolved.
async fn open_dir_session(
    config: &SessionConfig,
    left: Endpoint,
    right: Endpoint,
) -> Result<SessionView> {
    let compare_files = config.settings.compare_files;
    // Resolve the saved link-handling overrides against the on-disk
    // defaults, so a session opens with the same toggle state it was saved
    // with (or the current global defaults where it never overrode them).
    let global_follow = cocomo_lib::compare_defaults().unwrap_or_default();
    let follow_links = resolve_follow_links(&config.settings, global_follow);
    let preserve_links =
        config.settings.copy_preserve_links.unwrap_or_else(|| {
            cocomo_lib::copy_defaults()
                .unwrap_or_default()
                .preserve_links
        });

    // Run the comparison; propagate failures so the caller can report them
    // instead of opening a session with a permanently empty view.
    let comparison =
        compare(&left, &right, compare_files, follow_links, preserve_links)
            .await?;

    let mut session = SessionView::new_dir_compare(left, right, compare_files);
    session.set_comparison(Some(comparison));

    // Restore the display filters; unknown bit names in a hand-edited
    // session file are skipped, leaving those groups hidden.
    if let Some(dir) = session.dir_mut() {
        let mut mask = DirEntryStatus::empty();
        for name in &config.settings.show_statuses {
            if let Some(bit) = DirEntryStatus::from_bit_name(name) {
                mask |= bit;
            }
        }
        dir.display.show_statuses = mask;
        dir.display.show_hidden = config.settings.show_hidden;
        // Restore the per-session copy overrides; `None` keeps following
        // the global copy defaults.
        dir.copy_preserve_links = config.settings.copy_preserve_links;
        dir.copy_preserve_mode = config.settings.copy_preserve_mode;
        dir.copy_preserve_timestamps =
            config.settings.copy_preserve_timestamps;
        // Same for the follow-links override.
        dir.follow_links = config.settings.follow_links;
    }
    // Restore the session filter from the quick pattern, the filter
    // editor rules, and the typed criteria; a saved token that no longer
    // compiles is skipped with a warning instead of failing the whole
    // load.
    let def = FilterDef::from_settings(&config.settings);
    if let Some(filter) = def.compile() {
        let errors = filter.set.compilation_errors();
        if errors.is_empty() {
            session.ui.name_filter = Some(filter);
        } else {
            report_error(format!(
                "Ignoring invalid saved filter `{}`: {}",
                def.tokens(),
                errors.join("; ")
            ));
        }
    }

    Ok(session)
}

/// Report a failure from a spawned async task via the global `AlertModal`.
fn report_error(msg: impl Into<String>) {
    APP_STATE.state().write().error_message = Some(msg.into());
}

/// Label naming both session endpoints, e.g. `[left: /a | right: ftp://h/b]`.
/// Sync failure messages carry it so the user sees which sides — and
/// therefore which nodes of which providers — the failure happened between.
pub(crate) fn endpoints_label(left: &Endpoint, right: &Endpoint) -> String {
    format!("[left: {} | right: {}]", left.url(), right.url())
}

/// The snapshot identity of an endpoint: its provider scheme plus the
/// profile its credentials resolved from, i.e. the `(scheme, profile)`
/// pair [`ProviderId`] uses to reference providers from a snapshot file.
fn snapshot_provider_id(endpoint: &Endpoint) -> ProviderId {
    let reference = endpoint.to_provider_ref();
    ProviderId::new(reference.provider, reference.profile)
}

/// Return the stable id of the active directory-comparison session, if any.
///
/// Spawned tasks capture this at spawn time so their results are written
/// back to the originating session even if the user switches tabs while the
/// task is running.
fn active_dir_session_id() -> Option<usize> {
    let state = APP_STATE.state();
    state
        .read()
        .active()
        .filter(|s| s.content.is_dir())
        .map(|s| s.core.id)
}

/// Return the stable id of the active session, whatever it compares.
///
/// A transfer can also target the two files of a text-diff session, so it
/// cannot go through [`active_dir_session_id`].
fn active_session_id() -> Option<usize> {
    let state = APP_STATE.state();
    state.read().active().map(|s| s.core.id)
}

/// The id of the active session when it is a text-comparison session.
fn active_text_session_id() -> Option<usize> {
    let state = APP_STATE.state();
    state
        .read()
        .active()
        .filter(|s| s.content.is_text())
        .map(|s| s.core.id)
}

/// The session inputs an async task needs, captured under a single read
/// lock so that no guard is ever held across an `await`.
struct SessionSnapshot {
    left: Endpoint,
    right: Endpoint,
    compare_content: bool,
    sync_operation: SyncOperation,
    /// Resolved per-session Follow links override, captured with the
    /// rest of the session inputs.
    follow_links: bool,
    /// Per-session copy overrides resolved against the global defaults,
    /// captured with the rest of the session inputs.
    copy_options: CopyOptions,
}

impl SessionSnapshot {
    /// Capture the snapshot from a directory session; `None` for a text
    /// session, which has no directory-scoped async work.
    fn from_session(
        session: &SessionView,
        global_copy: &CopyOptions,
        global_follow: bool,
    ) -> Option<Self> {
        let dir = session.dir()?;
        Some(Self {
            left: session.core.left.clone(),
            right: session.core.right.clone(),
            compare_content: dir.compare_content,
            sync_operation: dir.sync_operation,
            follow_links: dir.resolved_follow_links(global_follow),
            copy_options: dir.resolved_copy_options(global_copy),
        })
    }
}

/// The inputs a task that opens a *new* dir session (from Enter on a row
/// or from GoUp) needs, captured under a single read lock from the
/// originating session.
struct SpawnDirSnapshot {
    left: Endpoint,
    right: Endpoint,
    compare_content: bool,
    /// The parent session's Follow links *override*, inherited by the new
    /// session so it keeps following the same policy (`None` means the new
    /// session follows the global default).
    follow_override: Option<bool>,
    /// The resolved Follow links the new comparison runs with.
    follow_links: bool,
    /// The resolved `preserve_links` copy option the new comparison runs
    /// with.
    preserve_links: bool,
}

impl SpawnDirSnapshot {
    /// Capture from the originating dir session, with the endpoints the
    /// new session will compare.
    fn new(
        left: Endpoint,
        right: Endpoint,
        dir: &DirView,
        global_copy: &CopyOptions,
        global_follow: bool,
    ) -> Self {
        Self {
            left,
            right,
            compare_content: dir.compare_content,
            follow_override: dir.follow_links,
            follow_links: dir.resolved_follow_links(global_follow),
            preserve_links: dir
                .resolved_copy_options(global_copy)
                .preserve_links,
        }
    }
}

/// The inputs a text-reload task needs, captured under a single read
/// lock.
struct TextReloadSnapshot {
    left: Endpoint,
    right: Endpoint,
    /// Grammar and rules retained from the original comparison; a reload
    /// only re-reads the contents.
    grammar: Grammar,
    rules: TextRules,
}

impl TextReloadSnapshot {
    /// Capture the snapshot from a text session; `None` for a dir
    /// session, which reloads through [`SessionSnapshot`].
    fn from_session(session: &SessionView) -> Option<Self> {
        let text = session.text()?;
        Some(Self {
            left: session.core.left.clone(),
            right: session.core.right.clone(),
            grammar: text.grammar.clone(),
            rules: text.source.rules,
        })
    }
}

/// The inputs of a single transfer, captured under one read lock.
struct TransferSnapshot {
    left: Endpoint,
    right: Endpoint,
    /// Roots the executor joins the entry name onto: the compared
    /// directories for a dir session, the directories *containing* the
    /// compared files for a text session.
    left_root: PathBuf,
    right_root: PathBuf,
    is_dir: bool,
    compare_content: bool,
    /// Resolved per-session Follow links override.
    follow_links: bool,
    /// Per-session copy overrides resolved against the global defaults.
    copy_options: CopyOptions,
}

impl TransferSnapshot {
    fn from_session(
        session: &SessionView,
        global_copy: &CopyOptions,
        global_follow: bool,
    ) -> Self {
        // A text session's endpoints are the files themselves, while the
        // executor addresses an entry as `root.join(name)`.
        let root = |path: &Path, is_dir: bool| {
            if is_dir {
                path.to_path_buf()
            } else {
                path.parent().unwrap_or(path).to_path_buf()
            }
        };
        let is_dir = session.content.is_dir();
        Self {
            left: session.core.left.clone(),
            right: session.core.right.clone(),
            left_root: root(session.core.left.path(), is_dir),
            right_root: root(session.core.right.path(), is_dir),
            is_dir,
            compare_content: session
                .dir()
                .is_some_and(|dir| dir.compare_content),
            follow_links: session.dir().map_or(global_follow, |dir| {
                dir.resolved_follow_links(global_follow)
            }),
            copy_options: session.dir().map_or(*global_copy, |dir| {
                dir.resolved_copy_options(global_copy)
            }),
        }
    }
}

/// The inputs of a pending content-level edit (issue #114), captured
/// under one read lock while the confirmation modal is approved.
struct TextOpSnapshot {
    left: Endpoint,
    right: Endpoint,
    edit: TextContentEdit,
}

/// What a transfer task must write back: a fresh comparison for a dir
/// session, fresh diff content for a text session.
enum PostTransfer {
    Dir(Box<DirComparison>),
    Text(Box<SessionContent>),
}

/// The inputs of a pending content-regex scan (issue #97, phase 4),
/// captured under one read lock: the endpoints address the two providers,
/// `entries` is the retained comparison tree (cloning the top level is
/// shallow — nested levels are shared through their `Arc`s).
struct ContentScanInput {
    left: Endpoint,
    right: Endpoint,
    entries: Vec<DirEntry>,
    filter: FilterSet,
}

/// Apply a synchronous mutation to the session with the given id under a
/// brief write lock.
///
/// For state updates that must happen between input extraction and the
/// async work (e.g. showing a loading state, recording the requested sync
/// operation). The closure must not await.
fn update_session(id: usize, f: impl FnOnce(&mut SessionView)) {
    if let Some(session) = APP_STATE.state().write().session_mut(id) {
        f(session);
    }
}

/// Spawn an async task that follows the controller's lock discipline:
///
/// 1. `extract` reads the task inputs from [`AppState`] under a short-lived
///    read lock; returning `None` silently aborts the task.
/// 2. `work` runs outside any lock.
/// 3. `apply` writes the result back under a fresh write lock.
///
/// An `Err` from `work` is reported via [`report_error`], prefixed with
/// `err_context`. This is the only place where the "never hold a guard
/// across an `await`" invariant needs to be satisfied.
///
/// Every task is registered under `busy_label` in
/// [`AppState::pending_tasks`] for as long as it runs, so the status bars
/// can show a busy indicator without each call site managing the bookkeeping
/// itself.
fn spawn_task<In, Out, Fut, Extract, Work, Apply>(
    extract: Extract,
    work: Work,
    apply: Apply,
    err_context: &'static str,
    busy_label: &'static str,
) where
    In: Send + 'static,
    Out: Send + 'static,
    Fut: Future<Output = Result<Out>> + Send + 'static,
    Extract: FnOnce(&AppState) -> Option<In> + Send + 'static,
    Work: FnOnce(In) -> Fut + Send + 'static,
    Apply: FnOnce(&mut AppState, Out) + Send + 'static,
{
    APP_STATE.state().write().pending_tasks.push(busy_label);
    tokio::spawn(async move {
        let input = {
            let state = APP_STATE.state();
            let app = state.read();
            match extract(&app) {
                Some(input) => input,
                None => {
                    drop(app);
                    task_finished(busy_label);
                    return;
                }
            }
        };

        match work(input).await {
            Ok(out) => {
                let state = APP_STATE.state();
                apply(&mut state.write(), out);
            }
            Err(e) => report_error(format!("{err_context}: {e}")),
        }
        task_finished(busy_label);
    });
}

/// Drop one registration of `label` from the pending-task list.
///
/// Labels are matched by value, not by task identity: two tasks sharing a
/// label are interchangeable for the busy indicator, so it does not matter
/// which instance a finishing task removes. An unknown label is a no-op.
fn task_finished(label: &'static str) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(index) = app
        .pending_tasks
        .iter()
        .position(|pending| *pending == label)
    {
        app.pending_tasks.remove(index);
    }
}

/// Process a [`SessionAction`] returned by the key handlers.
///
/// Every arm is a [`spawn_task`] call: inputs are extracted by session id,
/// the `cocomo-lib` call runs outside any lock, and the result is applied
/// to the originating session. Writes to the atom wake the subscribed
/// components, so the UI re-renders on completion.
pub(crate) fn process_session_action(action: SessionAction) {
    match action {
        SessionAction::OpenDir { left, right } => {
            spawn_task(
                move |app| {
                    let snapshot = match app.active().and_then(|s| s.dir()) {
                        Some(dir) => SpawnDirSnapshot::new(
                            left,
                            right,
                            dir,
                            &app.copy_options,
                            app.follow_links,
                        ),
                        None => SpawnDirSnapshot {
                            left,
                            right,
                            compare_content: false,
                            follow_override: None,
                            follow_links: app.follow_links,
                            preserve_links: app.copy_options.preserve_links,
                        },
                    };
                    Some(snapshot)
                },
                move |snapshot| async move {
                    // Opening a pair of links compares what's behind
                    // them.
                    let (left, right) =
                        resolve_open_pair(snapshot.left, snapshot.right).await;
                    let comparison = compare(
                        &left,
                        &right,
                        snapshot.compare_content,
                        snapshot.follow_links,
                        snapshot.preserve_links,
                    )
                    .await?;
                    let mut session = SessionView::new_dir_compare(
                        left,
                        right,
                        snapshot.compare_content,
                    );
                    if let Some(dir) = session.dir_mut() {
                        dir.follow_links = snapshot.follow_override;
                    }
                    session.set_comparison(Some(comparison));
                    Ok(session)
                },
                |app, session| app.add_session(session),
                "Comparison failed",
                "Comparing",
            );
        }
        SessionAction::OpenFile { left, right } => {
            spawn_task(
                |_| Some(()),
                move |_| async move {
                    // Opening a pair of links diffs what's behind them.
                    let (left, right) = resolve_open_pair(left, right).await;
                    run_text_comparison(left, right).await
                },
                |app, session| app.add_session(session),
                "Text comparison failed",
                "Comparing",
            );
        }
        SessionAction::GoUp => {
            spawn_task(
                |app| {
                    let session =
                        app.active().filter(|s| s.content.is_dir())?;
                    let left = session.core.left.parent()?;
                    let right = session.core.right.parent()?;
                    Some(SpawnDirSnapshot::new(
                        left,
                        right,
                        session.dir()?,
                        &app.copy_options,
                        app.follow_links,
                    ))
                },
                move |snapshot| async move {
                    let comparison = compare(
                        &snapshot.left,
                        &snapshot.right,
                        snapshot.compare_content,
                        snapshot.follow_links,
                        snapshot.preserve_links,
                    )
                    .await?;
                    let mut session = SessionView::new_dir_compare(
                        snapshot.left,
                        snapshot.right,
                        snapshot.compare_content,
                    );
                    if let Some(dir) = session.dir_mut() {
                        dir.follow_links = snapshot.follow_override;
                    }
                    session.set_comparison(Some(comparison));
                    Ok(session)
                },
                |app, session| app.add_session(session),
                "Comparison failed",
                "Comparing",
            );
        }
        SessionAction::Reload => {
            // A dir session re-runs the folder comparison, a text session
            // re-reads both files and recomputes the diff. Both write the
            // fresh result back into the originating tab.
            let Some(id) = active_session_id() else {
                return;
            };
            let is_dir = APP_STATE
                .state()
                .read()
                .session(id)
                .is_some_and(|s| s.content.is_dir());
            if is_dir {
                spawn_task(
                    move |app| {
                        app.session(id).and_then(|s| {
                            SessionSnapshot::from_session(
                                s,
                                &app.copy_options,
                                app.follow_links,
                            )
                        })
                    },
                    move |snapshot| async move {
                        // Clear the comparison so the view shows a
                        // loading state.
                        update_session(id, |s| s.set_comparison(None));

                        compare(
                            &snapshot.left,
                            &snapshot.right,
                            snapshot.compare_content,
                            snapshot.follow_links,
                            snapshot.copy_options.preserve_links,
                        )
                        .await
                    },
                    move |app, comparison| {
                        if let Some(s) = app.session_mut(id) {
                            s.set_comparison(Some(comparison));
                        }
                    },
                    "Comparison failed",
                    "Comparing",
                );
            } else {
                spawn_task(
                    move |app| {
                        app.session(id)
                            .and_then(TextReloadSnapshot::from_session)
                    },
                    move |snapshot| async move {
                        // Clear the diff so the view shows a loading
                        // state.
                        update_session(id, |s| {
                            if let Some(text) = s.text_mut() {
                                text.set_text_diff(None);
                            }
                        });

                        let left = read_text_file(
                            snapshot.left.fs(),
                            snapshot.left.path(),
                        )
                        .await?;
                        let right = read_text_file(
                            snapshot.right.fs(),
                            snapshot.right.path(),
                        )
                        .await?;
                        let settings =
                            snapshot.rules.compare_settings(&snapshot.grammar);
                        let text_diff =
                            compare_texts(&left, &right, &settings);
                        Ok((
                            TextSource {
                                left,
                                right,
                                rules: snapshot.rules,
                            },
                            text_diff,
                        ))
                    },
                    move |app, (source, text_diff)| {
                        if let Some(text) =
                            app.session_mut(id).and_then(|s| s.text_mut())
                        {
                            text.source = source;
                            text.set_text_diff(Some(text_diff));
                        }
                    },
                    "Text comparison failed",
                    "Comparing",
                );
            }
        }
        SessionAction::ScanContent => {
            let Some(id) = active_dir_session_id() else {
                return;
            };
            // The query doubles as the staleness guard: the result is
            // only written back while the session's content criterion
            // still matches the one the scan ran for.
            let Some(query) =
                APP_STATE.state().read().session(id).and_then(|s| {
                    s.ui.name_filter.as_ref()?.def.content.clone()
                })
            else {
                return;
            };
            let expected_query = query.clone();
            spawn_task(
                move |app| {
                    let session = app.session(id)?;
                    let dir = session.dir()?;
                    let filter = session.ui.name_filter.as_ref()?;
                    Some(ContentScanInput {
                        left: session.core.left.clone(),
                        right: session.core.right.clone(),
                        entries: dir.comparison.as_ref()?.entries.clone(),
                        filter: filter.set.clone(),
                    })
                },
                move |input| async move {
                    let read = |side, rel| {
                        let endpoint = if side == 0 {
                            input.left.clone()
                        } else {
                            input.right.clone()
                        };
                        async move {
                            let path = endpoint.path().join(&rel);
                            // Per-file tolerance: a missing or unreadable
                            // side just misses, it must not abort the
                            // whole scan.
                            endpoint
                                .fs()
                                .read_path(&path, None)
                                .await
                                .ok()
                                .map(|bytes| {
                                    String::from_utf8_lossy(&bytes)
                                        .into_owned()
                                })
                        }
                    };
                    Ok(collect_content_matches(
                        &input.entries,
                        &input.filter,
                        read,
                    )
                    .await)
                },
                move |app, matches| {
                    let Some(session) = app.session_mut(id) else {
                        return;
                    };
                    let current = session
                        .ui
                        .name_filter
                        .as_ref()
                        .and_then(|f| f.def.content.clone());
                    // Drop the result if the filter changed while the
                    // scan ran; the scan for the new query (if any) has
                    // already been dispatched by the key handler.
                    if current.as_deref() == Some(expected_query.as_str())
                        && let Some(dir) = session.dir_mut()
                    {
                        dir.set_content_matches(Some(matches));
                    }
                },
                "Content scan failed",
                "Scanning content",
            );
        }
        SessionAction::PlanSync { operation } => {
            let Some(id) = active_dir_session_id() else {
                return;
            };
            spawn_task(
                move |app| {
                    app.session(id).and_then(|s| {
                        SessionSnapshot::from_session(
                            s,
                            &app.copy_options,
                            app.follow_links,
                        )
                    })
                },
                move |snapshot| async move {
                    // Record the requested operation before planning.
                    update_session(id, |s| {
                        if let Some(dir) = s.dir_mut() {
                            dir.sync_operation = operation;
                        }
                    });

                    plan_sync_session(
                        &snapshot.left,
                        &snapshot.right,
                        operation,
                        snapshot.compare_content,
                        snapshot.follow_links,
                        &snapshot.copy_options,
                    )
                    .await
                    .map_err(|e| {
                        e.with_context(endpoints_label(
                            &snapshot.left,
                            &snapshot.right,
                        ))
                    })
                },
                move |app, result| {
                    if let Some(s) = app.session_mut(id) {
                        // A non-empty plan is executed only after the user
                        // approves it in the confirmation modal; an empty
                        // plan has nothing to approve, so nothing is
                        // recorded. The modal is not opened over another
                        // mode the user may have entered while the plan was
                        // running.
                        let confirm = result.planned_count() > 0;
                        if let Some(dir) = s.dir_mut() {
                            // Scan warnings from planning are non-fatal and
                            // surface on the status bar; duplicates of the
                            // displayed comparison's warnings are dropped.
                            dir.add_warnings(result.warnings.clone());
                            dir.pending_sync = confirm.then_some(result);
                        }
                        if confirm && matches!(s.ui.mode, SessionMode::Normal)
                        {
                            s.ui.mode = SessionMode::SyncConfirm;
                        }
                    }
                },
                "Sync planning failed",
                "Planning sync",
            );
        }
        SessionAction::ExecuteSync => {
            let Some(id) = active_dir_session_id() else {
                return;
            };
            spawn_task(
                move |app| {
                    app.session(id).and_then(|s| {
                        SessionSnapshot::from_session(
                            s,
                            &app.copy_options,
                            app.follow_links,
                        )
                    })
                },
                move |snapshot| async move {
                    let endpoints =
                        endpoints_label(&snapshot.left, &snapshot.right);
                    let result = execute_sync_session(
                        &snapshot.left,
                        &snapshot.right,
                        snapshot.sync_operation,
                        snapshot.compare_content,
                        snapshot.follow_links,
                        &snapshot.copy_options,
                    )
                    .await
                    .map_err(|e| e.with_context(endpoints.clone()))?;
                    // Non-fatal per-item failures are collected by the
                    // executor; surface them before re-comparing. Each
                    // failure already names the attempted action and the
                    // entry path; the endpoint label adds the sides.
                    if let Some(transfer) = &result.transfer
                        && transfer.failed > 0
                    {
                        let details: Vec<String> = transfer
                            .errors
                            .iter()
                            .map(|e| e.to_string())
                            .collect();
                        report_error(format!(
                            "Sync partially failed {endpoints}: {}",
                            details.join("; ")
                        ));
                    }
                    for error in &result.errors {
                        report_error(format!("Sync {endpoints}: {error}"));
                    }
                    // Entries left untouched because the target side
                    // alone is newer are not errors; they are reported
                    // on the session's status bar once the table has
                    // been refreshed.
                    let notice = if result.skipped_newer > 0 {
                        Some(format!(
                            "sync skipped: {} newer on target",
                            result.skipped_newer
                        ))
                    } else {
                        None
                    };
                    // Re-run the comparison so the table reflects the
                    // sync.
                    let comparison = compare(
                        &snapshot.left,
                        &snapshot.right,
                        snapshot.compare_content,
                        snapshot.follow_links,
                        snapshot.copy_options.preserve_links,
                    )
                    .await
                    .map_err(|e| e.with_context(endpoints))?;
                    Ok((comparison, notice, result.warnings))
                },
                move |app, (comparison, notice, warnings)| {
                    if let Some(s) = app.session_mut(id) {
                        // Keep the cursor on the synced entry instead of
                        // jumping to the first row (like a transfer).
                        // Replacing the comparison also drops the executed
                        // plan.
                        s.set_comparison_keeping_selection(comparison);
                        // Store the notices after the table swap: replacing
                        // the comparison clears the previous run's notice and
                        // replaces its warnings, so the sync run's warnings
                        // are merged back without duplicates.
                        if let Some(dir) = s.dir_mut() {
                            dir.add_warnings(warnings);
                            dir.operation_notice = notice;
                        }
                    }
                },
                "Sync execution failed",
                "Syncing",
            );
        }
        SessionAction::CaptureSnapshot => {
            let Some(id) = active_dir_session_id() else {
                return;
            };
            spawn_task(
                move |app| {
                    app.session(id).map(|s| {
                        (
                            s.core.name.clone(),
                            s.core.left.clone(),
                            s.core.right.clone(),
                        )
                    })
                },
                move |(name, left, right)| async move {
                    let endpoints = endpoints_label(&left, &right);
                    let manager = SnapshotManager::new(
                        default_snapshot_dir().map_err(FsError::from)?,
                    );
                    // One snapshot file per side; the file name is the
                    // snapshot UUID, so the session identity is recorded
                    // in the snapshot's labels instead.
                    let mut counts = Vec::with_capacity(2);
                    for (side, endpoint) in
                        [("left", &left), ("right", &right)]
                    {
                        let mut snapshot = capture_snapshot_node(
                            endpoint.fs(),
                            snapshot_provider_id(endpoint),
                            endpoint.path(),
                        )
                        .await
                        .map_err(|e| {
                            TuiError::from(e).with_context(endpoints.clone())
                        })?;
                        snapshot.labels = vec![format!("{name} ({side})")];
                        let entries = snapshot.entry_count();
                        manager.save_snapshot(&snapshot).await.map_err(
                            |e| {
                                TuiError::from(e)
                                    .with_context(endpoints.clone())
                            },
                        )?;
                        counts.push(entries);
                    }
                    Ok(format!(
                        "snapshot captured: {} + {} entries",
                        counts[0], counts[1],
                    ))
                },
                move |app, notice| {
                    if let Some(s) = app.session_mut(id)
                        && let Some(dir) = s.dir_mut()
                    {
                        dir.operation_notice = Some(notice);
                    }
                },
                "Snapshot capture failed",
                "Capturing snapshot",
            );
        }
        SessionAction::ExecuteTextOp => {
            let Some(id) = active_text_session_id() else {
                return;
            };
            spawn_task(
                move |app| {
                    let session = app.session(id)?;
                    let edit = session.text()?.pending_text_op.clone()?;
                    Some(TextOpSnapshot {
                        left: session.core.left.clone(),
                        right: session.core.right.clone(),
                        edit,
                    })
                },
                move |snapshot| async move {
                    // Write each rewritten side through its provider's
                    // write path; an orphan side (a missing file) is
                    // created on demand. The edit was computed from the
                    // view's retained contents, so the in-memory source
                    // and the file stay identical; no re-read is needed.
                    if let Some(content) = &snapshot.edit.left {
                        write_content(
                            snapshot.left.fs(),
                            snapshot.left.path(),
                            content,
                        )
                        .await?;
                    }
                    if let Some(content) = &snapshot.edit.right {
                        write_content(
                            snapshot.right.fs(),
                            snapshot.right.path(),
                            content,
                        )
                        .await?;
                    }
                    Ok(snapshot.edit)
                },
                move |app, edit| {
                    let Some(s) = app.session_mut(id) else {
                        return;
                    };
                    let Some(text) = s.text_mut() else {
                        return;
                    };
                    text.pending_text_op = None;
                    if let Some(content) = edit.left {
                        text.source.left = content;
                    }
                    if let Some(content) = edit.right {
                        text.source.right = content;
                    }
                    // Re-run the diff so the table shows the edited
                    // contents (issue #114, plan step 2).
                    text.recompare_with_rules();
                    // The edited side may have lost lines, so drop the
                    // drag anchor and keep the selection in range.
                    s.ui.selection_anchor = None;
                    let rows = s.row_count();
                    if s.ui.table_state.selected().is_some_and(|i| i >= rows) {
                        s.ui.table_state.select(rows.checked_sub(1));
                    }
                },
                "Content edit failed",
                "Applying content edit",
            );
        }
        SessionAction::SaveSession { name, overwrite } => {
            let Some(id) = active_session_id() else {
                return;
            };
            spawn_task(
                move |app| app.session(id).map(session_to_config),
                move |config| async move {
                    let session_dir =
                        default_session_dir().map_err(FsError::from)?;
                    fs_err::tokio::create_dir_all(&session_dir)
                        .await
                        .map_err(|e| TuiError::io(&session_dir, e))?;
                    // The file name is sanitized like in the GUI, so both
                    // frontends write the same file; the display name in
                    // the config stays raw.
                    let file_name = sanitize_session_file_name(&name);
                    // Without the user's approval from the overwrite
                    // prompt, an existing file is never replaced; the clash
                    // is reported back so the prompt can open.
                    if !overwrite
                        && session_file_exists_in(&session_dir, &file_name)
                            .await?
                    {
                        return Ok(SaveOutcome::Conflict { name });
                    }
                    let path = session_dir.join(format!("{file_name}.toml"));
                    config.save_to_file(&path).await?;
                    Ok(SaveOutcome::Saved)
                },
                move |app, outcome| apply_save_outcome(app, id, outcome),
                "Failed to save session",
                "Saving session",
            );
        }
        SessionAction::OpenSessionBrowser => {
            // The browser lives at app level and needs no comparison of
            // any kind, so it opens without an active session. Under one
            // write lock, drop any open session modal so the browser never
            // coexists with another session modal.
            {
                let state = APP_STATE.state();
                let mut app = state.write();
                if let Some(session) = app.active_mut()
                    && !matches!(session.ui.mode, SessionMode::Normal)
                {
                    session.ui.mode = SessionMode::Normal;
                }
                app.session_browser = Some(Vec::new());
            }
            spawn_task(
                |_| Some(()),
                |_| async move {
                    let sessions = list_saved_sessions().await?;
                    Ok(sessions
                        .iter()
                        .map(|p| {
                            p.file_stem()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .to_string()
                        })
                        .collect::<Vec<_>>())
                },
                |app, names| {
                    // Only apply the listing while the browser is still
                    // open; the list lives in the app-level state.
                    if let Some(list) = &mut app.session_browser {
                        *list = names;
                    }
                },
                "Failed to list saved sessions",
                "Listing sessions",
            );
        }
        SessionAction::LoadSession { path } => {
            spawn_task(
                |_| Some(()),
                move |_| async move {
                    let config = SessionConfig::load_from_file(&path).await?;
                    create_session_from_config(&config).await
                },
                |app, session| app.add_session(session),
                "Session load failed",
                "Loading session",
            );
        }
        SessionAction::OpenSnapshotBrowser => {
            // Same app-level open as the session browser: drop any open
            // session modal so the two browsers never coexist, then fill
            // the list asynchronously.
            {
                let state = APP_STATE.state();
                let mut app = state.write();
                if let Some(session) = app.active_mut()
                    && !matches!(session.ui.mode, SessionMode::Normal)
                {
                    session.ui.mode = SessionMode::Normal;
                }
                app.snapshot_browser = Some(Vec::new());
            }
            spawn_task(
                |_| Some(()),
                |_| async move {
                    let manager = SnapshotManager::new(
                        default_snapshot_dir().map_err(FsError::from)?,
                    );
                    let mut files = manager.list_snapshot_files().await?;
                    // read_dir order is unspecified; sorting by file name
                    // gives equal-timestamp listings a stable order before
                    // `sort_listings` sorts by time.
                    files.sort();
                    let mut listings = Vec::with_capacity(files.len());
                    let mut corrupt = Vec::new();
                    for path in files {
                        match Snapshot::load_from_file(&path).await {
                            Ok(snapshot) => listings
                                .push(SnapshotListing::new(path, &snapshot)),
                            Err(_) => corrupt.push(path),
                        }
                    }
                    sort_listings(&mut listings);
                    Ok((listings, corrupt))
                },
                |app, (listings, corrupt)| {
                    // Only apply the listing while the browser is still
                    // open; the list lives in the app-level state.
                    if let Some(list) = &mut app.snapshot_browser {
                        *list = listings;
                    }
                    // A snapshot file that fails to load is usually a
                    // hand-edited or half-written `.snap`; report it once
                    // so the user knows why a row is missing, without
                    // hiding the listings that did load.
                    if !corrupt.is_empty() {
                        let plural = if corrupt.len() == 1 { "" } else { "s" };
                        let names = corrupt
                            .iter()
                            .take(3)
                            .map(|p| {
                                p.file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned()
                            })
                            .collect::<Vec<_>>()
                            .join(", ");
                        let suffix = if corrupt.len() > 3 {
                            format!(", and {} more", corrupt.len() - 3)
                        } else {
                            String::new()
                        };
                        app.error_message = Some(format!(
                            "Skipped {} unreadable snapshot file{plural}: \
                             {names}{suffix}",
                            corrupt.len(),
                        ));
                    }
                },
                "Failed to list snapshots",
                "Listing snapshots",
            );
        }
        SessionAction::CompareSnapshot { path } => {
            // Re-capture the provider and root recorded in the snapshot
            // (not the active session's endpoints: the browser works on
            // the welcome screen too), then classify the old entries
            // against the fresh ones on the UI thread.
            spawn_task(
                |_| Some(()),
                move |_| async move {
                    let snapshot = Snapshot::load_from_file(&path).await?;
                    // Remote refs resolve without prompting: the UI owns
                    // the terminal, so credentials must come from a
                    // profile, the environment, or the keychain.
                    let endpoint = resolve_endpoint_ref(
                        snapshot.provider_id.scheme.as_str(),
                        snapshot.provider_id.profile.as_deref(),
                        snapshot.path.clone(),
                        &NullPrompter,
                        &LocalEndpoints::new(),
                    )
                    .await?;
                    let live = capture_snapshot_node(
                        endpoint.fs(),
                        snapshot_provider_id(&endpoint),
                        &snapshot.path,
                    )
                    .await?;
                    let listing = SnapshotListing::new(path, &snapshot);
                    let diff =
                        classify_entries(&snapshot.entries, &live.entries);
                    Ok(SnapshotDiffView::new(listing, diff))
                },
                |app, view| {
                    // A second comparison never lands on top of a
                    // result: the browser closes when this task starts,
                    // but a stale task finishing late is dropped.
                    if app.snapshot_diff.is_none() {
                        app.snapshot_diff = Some(view);
                    }
                },
                "Snapshot comparison failed",
                "Comparing snapshot",
            );
        }
        SessionAction::Transfer { items } => {
            let Some(id) = active_session_id() else {
                return;
            };
            spawn_task(
                move |app| {
                    app.session(id).map(|s| {
                        TransferSnapshot::from_session(
                            s,
                            &app.copy_options,
                            app.follow_links,
                        )
                    })
                },
                move |snapshot| async move {
                    let pair = if snapshot.left.same_provider(&snapshot.right)
                    {
                        FsPair::Shared(snapshot.left.fs())
                    } else {
                        FsPair::Separate(
                            snapshot.left.fs(),
                            snapshot.right.fs(),
                        )
                    };
                    let result = execute_transfers(
                        &items,
                        &snapshot.left_root,
                        &snapshot.right_root,
                        pair,
                        &snapshot.copy_options,
                    )
                    .await;
                    // Non-fatal per-item failures are collected by the
                    // executor; surface them before re-comparing.
                    if result.failed > 0 {
                        let details: Vec<String> = result
                            .errors
                            .iter()
                            .map(|e| e.to_string())
                            .collect();
                        report_error(format!(
                            "Transfer failed: {}",
                            details.join("; ")
                        ));
                    }
                    // Re-run the comparison so the view reflects the
                    // transfer.
                    if snapshot.is_dir {
                        let comparison = compare(
                            &snapshot.left,
                            &snapshot.right,
                            snapshot.compare_content,
                            snapshot.follow_links,
                            snapshot.copy_options.preserve_links,
                        )
                        .await?;
                        Ok(PostTransfer::Dir(Box::new(comparison)))
                    } else {
                        let session =
                            run_text_comparison(snapshot.left, snapshot.right)
                                .await?;
                        Ok(PostTransfer::Text(Box::new(session.content)))
                    }
                },
                move |app, post| {
                    let Some(session) = app.session_mut(id) else {
                        return;
                    };
                    match post {
                        PostTransfer::Dir(comparison) => {
                            // Keep the cursor on the transferred entry
                            // instead of jumping to the first row; it is
                            // usually still present after the re-compare,
                            // only with a new status.
                            session
                                .set_comparison_keeping_selection(*comparison);
                        }
                        PostTransfer::Text(content) => {
                            let SessionContent::Text(fresh) = *content else {
                                return;
                            };
                            // Apply the fresh diff field-wise through the
                            // funnel rather than replacing the whole
                            // content: `set_text_diff` bumps the revision
                            // the row memoization keys on, while a wholesale
                            // replacement would hand the session a fresh
                            // `TextDiffView` whose revision restarts at 0
                            // and could collide with the previous key.
                            let Some(text) = session.text_mut() else {
                                return;
                            };
                            text.grammar = fresh.grammar;
                            text.source = fresh.source;
                            text.set_text_diff(fresh.text_diff);
                            // The transferred file may have lost lines (or
                            // vanished), so drop the drag anchor and keep
                            // the selection in range.
                            session.ui.selection_anchor = None;
                            let rows = session.row_count();
                            if session
                                .ui
                                .table_state
                                .selected()
                                .is_some_and(|s| s >= rows)
                            {
                                session
                                    .ui
                                    .table_state
                                    .select(rows.checked_sub(1));
                            }
                        }
                    }
                },
                "Comparison after transfer failed",
                "Transferring",
            );
        }
        SessionAction::GenerateReport {
            format,
            config,
            destination,
        } => {
            let Some(id) = active_dir_session_id() else {
                return;
            };
            spawn_task(
                move |app| app.session(id)?.dir()?.comparison.clone(),
                move |comparison| async move {
                    let report =
                        generate_report(&comparison, format, &config.0);
                    fs_err::tokio::write(&destination, report)
                        .await
                        .map_err(|e| TuiError::io(&destination, e))?;
                    Ok(())
                },
                move |app, ()| {
                    // Close the modal only if it is still open; a failure
                    // never reaches here (it goes to the `AlertModal`
                    // instead, leaving the draft editable).
                    if let Some(s) = app.session_mut(id)
                        && matches!(s.ui.mode, SessionMode::Report { .. })
                    {
                        s.ui.mode = SessionMode::Normal;
                    }
                },
                "Report generation failed",
                "Generating report",
            );
        }
        SessionAction::ExportPatch { destination } => {
            let Some(id) = active_text_session_id() else {
                return;
            };
            spawn_task(
                move |app| {
                    let session = app.session(id)?;
                    let text = session.text()?;
                    // Snapshot the retained sources and rules rather than
                    // re-reading the files: the export must show exactly
                    // the comparison the view displays.
                    Some(PatchExportSnapshot {
                        left_path: session.core.left.display(),
                        right_path: session.core.right.display(),
                        source: text.source.clone(),
                        grammar: text.grammar.clone(),
                    })
                },
                move |snapshot| async move {
                    let settings = snapshot
                        .source
                        .rules
                        .compare_settings(&snapshot.grammar);
                    let diff = generate_unified_diff_with_settings(
                        &snapshot.left_path,
                        &snapshot.right_path,
                        &snapshot.source.left,
                        &snapshot.source.right,
                        &settings,
                    );
                    if diff.is_empty() {
                        return Ok(PatchExportOutcome::Identical);
                    }
                    fs_err::tokio::write(&destination, &diff)
                        .await
                        .map_err(|e| TuiError::io(&destination, e))?;
                    Ok(PatchExportOutcome::Written {
                        destination,
                        lines: diff.lines().count(),
                    })
                },
                move |app, outcome| {
                    // The modal closes only over `ExportPatch`; a failure
                    // never reaches here (it reports through the
                    // `AlertModal`, leaving the draft editable).
                    if let Some(s) = app.session_mut(id) {
                        if let Some(text) = s.text_mut() {
                            text.last_patch_result = Some(match &outcome {
                                PatchExportOutcome::Written {
                                    destination,
                                    lines,
                                } => format!(
                                    "Patch ({} lines) written to {}",
                                    lines,
                                    destination.display(),
                                ),
                                PatchExportOutcome::Identical => {
                                    "No differences to export.".to_string()
                                }
                            });
                        }
                        if matches!(s.ui.mode, SessionMode::ExportPatch { .. })
                        {
                            s.ui.mode = SessionMode::Normal;
                        }
                    }
                },
                "Patch export failed",
                "Exporting patch",
            );
        }
        SessionAction::ApplyPatch { side, patch_path } => {
            let Some(id) = active_text_session_id() else {
                return;
            };
            // A remote target is a precondition failure, not a task
            // failure: alert right away, before anything is read.
            let target = {
                let state = APP_STATE.state();
                let Some(target) =
                    state.read().session(id).map(|s| match side {
                        TextSide::Left => s.core.left.clone(),
                        TextSide::Right => s.core.right.clone(),
                    })
                else {
                    return;
                };
                target
            };
            if !target.is_local() {
                report_error(format!(
                    "Applying patches to the {} side ({}) is not supported: \
                     patching is only supported for local files",
                    side.label(),
                    target.display(),
                ));
                return;
            }
            let target_path = target.path().to_path_buf();
            spawn_task(
                move |app| {
                    app.session(id).and_then(TextReloadSnapshot::from_session)
                },
                move |snapshot| async move {
                    let patch_text =
                        fs_err::tokio::read_to_string(&patch_path)
                            .await
                            .map_err(|e| TuiError::io(&patch_path, e))?;
                    let result = apply_patch(&target_path, &patch_text)
                        .await
                        .map_err(|source| TuiError::Patch {
                            action: "apply",
                            path: patch_path.clone(),
                            source,
                        })?;
                    if let PatchResult::HunkFailed(_) = &result {
                        // A failed hunk leaves the file untouched; the
                        // per-hunk reasons are the message.
                        report_error(format!("Patch not applied: {result}"));
                        return Ok(None);
                    }
                    // Re-read both sides and recompute the diff so the
                    // view shows the patched file; this mirrors the
                    // text-reload path.
                    let left = read_text_file(
                        snapshot.left.fs(),
                        snapshot.left.path(),
                    )
                    .await?;
                    let right = read_text_file(
                        snapshot.right.fs(),
                        snapshot.right.path(),
                    )
                    .await?;
                    let settings =
                        snapshot.rules.compare_settings(&snapshot.grammar);
                    let text_diff = compare_texts(&left, &right, &settings);
                    Ok(Some((
                        result,
                        TextSource {
                            left,
                            right,
                            rules: snapshot.rules,
                        },
                        text_diff,
                    )))
                },
                move |app, outcome| {
                    let Some((result, source, text_diff)) = outcome else {
                        return;
                    };
                    let Some(s) = app.session_mut(id) else {
                        return;
                    };
                    if let Some(text) = s.text_mut() {
                        text.source = source;
                        text.set_text_diff(Some(text_diff));
                        // Set after the reload: `set_text_diff` clears
                        // the notice.
                        text.last_patch_result = Some(result.to_string());
                    }
                    // The modal closes only over `ApplyPatch`; a failure
                    // never reaches here (it reports through the
                    // `AlertModal`, leaving the draft editable).
                    if matches!(s.ui.mode, SessionMode::ApplyPatch { .. }) {
                        s.ui.mode = SessionMode::Normal;
                    }
                },
                "Patch apply failed",
                "Applying patch",
            );
        }
        SessionAction::None => {}
    }
}

/// The inputs of a pending patch export (Phase 1 of issue #94), captured
/// under one read lock when the export-patch modal is submitted.
struct PatchExportSnapshot {
    left_path: String,
    right_path: String,
    source: TextSource,
    grammar: Grammar,
}

/// How a patch export ended: written to disk, or nothing to write because
/// the comparison reports no differences.
enum PatchExportOutcome {
    Written { destination: PathBuf, lines: usize },
    Identical,
}

/// Outcome of a save task: the file was written, or the name clashed with
/// an already saved session (`name` is the requested file name).
enum SaveOutcome {
    Saved,
    Conflict { name: String },
}

/// Apply the result of a save task to the session that requested it.
///
/// A name clash opens the overwrite prompt — but only over `Normal`, so a
/// mode the user entered while the task was running is never replaced
/// (mirroring the sync-plan guard).
fn apply_save_outcome(app: &mut AppState, id: usize, outcome: SaveOutcome) {
    let SaveOutcome::Conflict { name } = outcome else {
        return;
    };
    if let Some(s) = app.session_mut(id)
        && matches!(s.ui.mode, SessionMode::Normal)
    {
        s.ui.mode = SessionMode::SaveOverwrite { name };
    }
}

// ---------------------------------------------------------------------------
// Synchronous mutations
// ---------------------------------------------------------------------------

/// Handle a key press for the active directory-comparison session.
///
/// Locks `APP_STATE` briefly so [`handle_session_key`] can mutate the
/// session, releases the lock, then dispatches the resulting intent via
/// [`process_session_action`]. Returns `true` only when the active session
/// has the expected content and the key is bound in its current scope;
/// unbound keys are reported as not consumed so sibling handlers in the
/// same input layer still get a chance.
pub(crate) fn dispatch_dir_key(key: KeyEvent) -> bool {
    dispatch_key(|s| s.content.is_dir(), key)
}

/// Handle a key press for the active text-diff session.
///
/// Like [`dispatch_dir_key`], scoped to text-diff sessions.
pub(crate) fn dispatch_text_key(key: KeyEvent) -> bool {
    dispatch_key(|s| s.content.is_text(), key)
}

/// Handle a key press for the open transfer dialog.
///
/// Like [`dispatch_dir_key`], but scoped to a session whose dialog is open.
/// The dialog is a pure key interface, so `l`/`r`/`b`/`Esc` are its only
/// owned keys; every other key is swallowed by its exclusive input layer.
pub(crate) fn dispatch_dialog_key(key: KeyEvent) -> bool {
    dispatch_key(|s| matches!(s.ui.mode, SessionMode::Transfer { .. }), key)
}

/// Confirm the transfer-dialog option the cursor highlights.
///
/// Dispatched by the dialog's `OptionList` on `Enter` or a click. The
/// choice resolves through the same [`dialog_choice`] path as the
/// accelerator keys, so an option the selection does not activate is
/// absorbed and the dialog stays open.
pub(crate) fn pick_transfer_choice(choice: TransferChoice) {
    let action = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(session) = app
            .active_mut()
            .filter(|s| matches!(s.ui.mode, SessionMode::Transfer { .. }))
        else {
            return;
        };
        dialog_choice(session, choice)
    };
    process_session_action(action);
}

/// Handle a key press for the open filter panel modal.
///
/// Like [`dispatch_dir_key`], scoped to a session whose filter panel is
/// open; the panel's exclusive input layer keeps lower handlers from
/// seeing keys.
pub(crate) fn dispatch_filter_panel_key(key: KeyEvent) -> bool {
    dispatch_key(
        |s| matches!(s.ui.mode, SessionMode::FilterPanel { .. }),
        key,
    )
}

/// Handle a key press for the open session browser modal.
///
/// The browser is app-level, so it works without an active session. Like
/// [`dispatch_key`], it claims only the keys its scope owns: `Esc` closes
/// it, and `n` hands over to the save-name prompt — which needs a session
/// to carry the prompt, so `n` is a no-op on the welcome screen.
pub(crate) fn dispatch_browser_key(key: KeyEvent) -> bool {
    let state = APP_STATE.state();
    let mut app = state.write();
    if app.session_browser.is_none() {
        return false;
    }
    let Some(cmd) = keys::lookup(keys::KeyScope::SessionBrowser, key) else {
        return false;
    };
    match cmd {
        Cmd::PanelClose => {
            app.session_browser = None;
            true
        }
        Cmd::SessionNew => {
            let Some(session) = app.active_mut() else {
                return false;
            };
            // The browser hands over to the save-name prompt, with the name
            // pre-filled from the tab title (same preset as
            // `Cmd::StartSaveSession`).
            let title = session.tab_title().to_owned();
            session.ui.mode = SessionMode::SaveSession {
                name: title.clone(),
                cursor: title.chars().count(),
            };
            app.session_browser = None;
            true
        }
        _ => false,
    }
}

/// Handle a key press for the open snapshot browser modal.
///
/// App-level, like [`dispatch_browser_key`]: the browser owns only `Esc`,
/// which closes it; `j`/`k`/`Enter` belong to its `OptionList` child.
pub(crate) fn dispatch_snapshot_browser_key(key: KeyEvent) -> bool {
    let state = APP_STATE.state();
    let mut app = state.write();
    if app.snapshot_browser.is_none() {
        return false;
    }
    let Some(cmd) = keys::lookup(keys::KeyScope::SnapshotBrowser, key) else {
        return false;
    };
    match cmd {
        Cmd::PanelClose => {
            app.snapshot_browser = None;
            true
        }
        _ => false,
    }
}

/// Handle a key press for the open snapshot diff modal.
///
/// App-level, like [`dispatch_snapshot_browser_key`]: it works without an
/// active session and claims only the keys of
/// [`keys::KeyScope::SnapshotDiff`] — close (`Esc`/`q`) and the row and
/// page moves over the change rows.
pub(crate) fn dispatch_snapshot_diff_key(key: KeyEvent) -> bool {
    if APP_STATE.state().read().snapshot_diff.is_none() {
        return false;
    }
    let Some(cmd) = keys::lookup(keys::KeyScope::SnapshotDiff, key) else {
        return false;
    };
    // The mutation helpers take the lock themselves, so the lookup above
    // must not hold a guard while they run.
    match cmd {
        Cmd::PanelClose => close_snapshot_diff(),
        Cmd::NextRow => move_snapshot_diff_selection(1),
        Cmd::PrevRow => move_snapshot_diff_selection(-1),
        Cmd::NextPage => move_snapshot_diff_page(true),
        Cmd::PrevPage => move_snapshot_diff_page(false),
        Cmd::FirstRow => move_snapshot_diff_edge(false),
        Cmd::LastRow => move_snapshot_diff_edge(true),
        _ => return false,
    }
    true
}

/// Page the snapshot diff modal's selection (`forward`) by a fixed step.
fn move_snapshot_diff_page(forward: bool) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(view) = &mut app.snapshot_diff {
        view.move_page(forward);
    }
}

/// Jump the snapshot diff modal's selection to the last row (`last`) or
/// the first.
fn move_snapshot_diff_edge(last: bool) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(view) = &mut app.snapshot_diff {
        if last {
            view.select_last();
        } else {
            view.select_first();
        }
    }
}

/// Open the connection-profile manager modal.
///
/// App-level, like the session browser: profiles are global, not tied
/// to an open session. The store is listed up front so an unreadable
/// store (or a missing master key) is reported instead of opening an
/// empty modal that would fail on the first save.
pub(crate) fn open_profiles() {
    if APP_STATE.state().read().profiles.is_some() {
        return;
    }
    // Store access is synchronous and takes no lock, so it runs before
    // the state is touched at all.
    let manager = match ProfileManager::open_default() {
        Ok(manager) => manager,
        Err(e) => {
            report_error(format!("Cannot open the profile store: {e}"));
            return;
        }
    };
    let state = match ProfilesState::new(manager) {
        Ok(state) => state,
        Err(e) => {
            report_error(format!("Cannot read the profile store: {e}"));
            return;
        }
    };
    let guard = APP_STATE.state();
    let mut app = guard.write();
    // The modal could have opened while the store was being read (a
    // double-fired menu item); the first listing wins.
    if app.profiles.is_none() {
        app.profiles = Some(state);
    }
}

/// Handle a key press for the open profile manager modal.
///
/// App-level, like [`dispatch_browser_key`]. The page decides what a
/// looked-up command means: the list selects and opens, the editor
/// edits, and the delete confirmation answers. Text editing keys go to
/// the focused editor row before the keymap is consulted, so `j` and
/// `Left` are a character and a cursor move there, not row moves.
pub(crate) fn dispatch_profiles_key(key: KeyEvent) -> bool {
    let guard = APP_STATE.state();
    let mut app = guard.write();
    let Some(profiles) = app.profiles.as_mut() else {
        return false;
    };
    // `Esc` is the one command whose meaning spans pages: it backs out
    // of the editor and the confirmation and closes the modal from the
    // list, so it is resolved here, where the modal itself is reachable.
    if keys::lookup(keys::KeyScope::Profiles, key) == Some(Cmd::PanelClose) {
        match profiles.page {
            ProfilesPage::List => {
                app.profiles = None;
                return true;
            }
            ProfilesPage::Editor => {
                profiles.editor = None;
                profiles.error = None;
                profiles.page = ProfilesPage::List;
                return true;
            }
            ProfilesPage::ConfirmDelete => {
                profiles.pending_delete = None;
                profiles.page = ProfilesPage::List;
                return true;
            }
        }
    }
    match profiles.page {
        ProfilesPage::List => dispatch_profiles_list(profiles, key),
        ProfilesPage::Editor => dispatch_profiles_editor(profiles, key),
        ProfilesPage::ConfirmDelete => {
            // The confirmation claims every key so no lower handler
            // fires while it waits for an answer.
            match key.code {
                KeyCode::Char('y') | KeyCode::Char('Y') | KeyCode::Enter => {
                    delete_pending_profile(profiles);
                }
                KeyCode::Char('n') | KeyCode::Char('N') => {
                    profiles.pending_delete = None;
                    profiles.page = ProfilesPage::List;
                }
                _ => {}
            }
            true
        }
    }
}

fn dispatch_profiles_list(
    profiles: &mut ProfilesState,
    key: KeyEvent,
) -> bool {
    let Some(cmd) = keys::lookup(keys::KeyScope::Profiles, key) else {
        return false;
    };
    match cmd {
        Cmd::NextRow => {
            if !profiles.profiles.is_empty() {
                profiles.selected =
                    (profiles.selected + 1).min(profiles.profiles.len() - 1);
            }
            true
        }
        Cmd::PrevRow => {
            profiles.selected = profiles.selected.saturating_sub(1);
            true
        }
        Cmd::PanelApply => {
            let Some(id) = profiles.selected_id().map(str::to_string) else {
                return true;
            };
            match profiles.manager.get_decrypted(&id) {
                Ok(profile) => {
                    profiles.editor =
                        Some(ProfileEditorDraft::from_profile(profile));
                    profiles.error = None;
                    profiles.page = ProfilesPage::Editor;
                }
                Err(e) => {
                    profiles.error =
                        Some(format!("Cannot open profile `{id}`: {e}"));
                }
            }
            true
        }
        Cmd::NewProfile => {
            profiles.editor =
                Some(ProfileEditorDraft::new(cocomo_lib::profile::KINDS[0]));
            profiles.error = None;
            profiles.page = ProfilesPage::Editor;
            true
        }
        Cmd::DeleteProfile => {
            let Some(id) = profiles.selected_id().map(str::to_string) else {
                return true;
            };
            profiles.pending_delete = Some(id);
            profiles.error = None;
            profiles.page = ProfilesPage::ConfirmDelete;
            true
        }
        _ => false,
    }
}

fn dispatch_profiles_editor(
    profiles: &mut ProfilesState,
    key: KeyEvent,
) -> bool {
    let Some(draft) = profiles.editor.as_mut() else {
        profiles.page = ProfilesPage::List;
        return true;
    };
    // The focused text row claims editing keys before the keymap, so
    // characters, the cursor keys, and `Backspace` edit instead of
    // moving rows or cycling providers.
    if let Some((value, cursor)) = draft.focused_text_mut()
        && keys::edit_text(value, cursor, key)
    {
        return true;
    }
    let Some(cmd) = keys::lookup(keys::KeyScope::Profiles, key) else {
        return false;
    };
    match cmd {
        Cmd::PanelFocusNext | Cmd::NextRow => {
            draft.move_focus(1);
            true
        }
        Cmd::PrevRow => {
            draft.move_focus(-1);
            true
        }
        Cmd::ProviderPrev | Cmd::ProviderNext => {
            let delta = if cmd == Cmd::ProviderPrev { -1 } else { 1 };
            if draft.focus == ProfileEditorFocus::Provider {
                draft.provider_type = draft.provider_cycled(delta);
                draft.rebuild_fields();
            } else if draft.focused_is_bool() {
                draft.set_focused_bool(delta > 0);
            } else {
                // Rows the arrows do not own (the read-only id) still
                // move the focus, so the keys are never dead.
                draft.move_focus(delta);
            }
            true
        }
        Cmd::SaveProfile | Cmd::PanelApply => save_profile_draft(profiles),
        Cmd::AddSecret => {
            draft.add_secret();
            true
        }
        Cmd::RemoveSecret => {
            draft.remove_secret();
            true
        }
        _ => false,
    }
}

/// Write the editor draft to the store and return to the list.
///
/// A rejected secret row (blank or duplicate name) or a store failure
/// keeps the editor open with the problem shown in place, so the draft
/// stays editable for a correction. The messages name secrets but
/// never carry their values.
fn save_profile_draft(profiles: &mut ProfilesState) -> bool {
    let Some(draft) = profiles.editor.as_ref() else {
        profiles.page = ProfilesPage::List;
        return true;
    };
    if let Some(problem) = draft.validate_secrets() {
        profiles.error = Some(problem);
        return true;
    }
    let profile = draft.to_profile();
    let id = profile.id.clone();
    let existing = draft.existing;
    // The draft borrow ends here; the write goes through the manager.
    let result = if existing {
        profiles.manager.update(profile)
    } else {
        profiles.manager.add(profile)
    };
    match result {
        Ok(()) => {
            profiles.editor = None;
            profiles.error = None;
            profiles.page = ProfilesPage::List;
            if let Err(e) = profiles.reload() {
                profiles.error =
                    Some(format!("Cannot re-read the profile store: {e}"));
            }
        }
        Err(e) => {
            profiles.error = Some(format!("Cannot save profile `{id}`: {e}"));
        }
    }
    true
}

/// Delete the profile the confirmation was opened for and reload the
/// list; a failure is shown on the list page.
fn delete_pending_profile(profiles: &mut ProfilesState) {
    let Some(id) = profiles.pending_delete.take() else {
        profiles.page = ProfilesPage::List;
        return;
    };
    profiles.page = ProfilesPage::List;
    match profiles.manager.remove(&id) {
        Ok(()) => {
            if let Err(e) = profiles.reload() {
                profiles.error =
                    Some(format!("Cannot re-read the profile store: {e}"));
            }
        }
        Err(e) => {
            profiles.error =
                Some(format!("Cannot delete profile `{id}`: {e}"));
        }
    }
}

/// Handle a key press on the welcome screen.
///
/// The welcome screen owns only `n` (open the new-comparison prompt); any
/// other key stays unclaimed, so the shell's global bindings (`q`, the
/// menu accelerators) keep working. Like [`dispatch_browser_key`] this is
/// app-level, because the welcome screen has no session to carry a mode.
pub(crate) fn dispatch_welcome_key(key: KeyEvent) -> bool {
    let Some(cmd) = keys::lookup(keys::KeyScope::Welcome, key) else {
        return false;
    };
    match cmd {
        Cmd::StartNewSession => {
            open_new_session();
            true
        }
        _ => false,
    }
}

/// Open the new-comparison prompt.
///
/// App-level, like the session browser: the prompt works on the welcome
/// screen, where no session could carry it. Any open session modal is
/// dropped first, so the prompt never coexists with another modal.
///
/// The profile pickers are seeded with the ids of the default store; an
/// unreadable store yields no choices, leaving `Auto` (the pre-picker
/// behavior) as the only option on both sides.
pub(crate) fn open_new_session() {
    let available = ProfileManager::open_default()
        .map(|manager| profile_ids_for(&manager))
        .unwrap_or_default();
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(session) = app.active_mut()
        && !matches!(session.ui.mode, SessionMode::Normal)
    {
        session.ui.mode = SessionMode::Normal;
    }
    app.new_session = Some(NewSessionDraft {
        available_profiles: available,
        ..Default::default()
    });
}

/// The stored profile ids in the order the new-comparison pickers cycle
/// them (sorted, `Auto` added by the picker itself). A store that cannot
/// be read lists no ids instead of failing the prompt.
fn profile_ids_for(manager: &ProfileManager) -> Vec<String> {
    let mut ids: Vec<String> = match manager.list() {
        Ok(profiles) => profiles.into_iter().map(|p| p.id).collect(),
        Err(_) => return Vec::new(),
    };
    ids.sort();
    ids
}

/// Route a key to the open new-comparison prompt.
///
/// The prompt's exclusive input layer dispatches every key here while it
/// is open (mirroring [`dispatch_save_key`]): `Esc` closes, `Tab` cycles
/// the focused row, `Enter` submits, the arrow keys cycle the focused
/// profile picker, and every other key edits the focused buffer. Returns
/// `true` when the prompt consumed the key; `false` lets the key fall
/// through to lower layers.
pub(crate) fn dispatch_new_session_key(key: KeyEvent) -> bool {
    let submit = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(draft) = app.new_session.as_mut() else {
            return false;
        };
        match key.code {
            KeyCode::Esc => {
                app.new_session = None;
                None
            }
            KeyCode::Tab => {
                draft.focus = draft.focus.next();
                None
            }
            KeyCode::Left | KeyCode::Right
                if draft.focus.is_profile_picker() =>
            {
                draft.cycle_profile(key.code == KeyCode::Right);
                None
            }
            KeyCode::Enter => Some(()),
            _ => {
                // Editing keys go to the focused buffer; anything the
                // editor does not claim stays unclaimed.
                return keys::edit_new_session(draft, key);
            }
        }
    };
    // `submit_new_session` takes the state lock itself, so run it after the
    // guard above is dropped.
    match submit {
        Some(()) => {
            submit_new_session();
            true
        }
        None => true,
    }
}

/// Submit the new-comparison prompt: resolve and validate both endpoints,
/// then open the session through the same [`SessionAction::OpenDir`] /
/// [`SessionAction::OpenFile`] actions the session views dispatch.
///
/// The prompt stays open while the endpoints resolve, so a failure (an
/// unparsable URL, a missing path, a mixed pair) is reported through the
/// global error surface and leaves the typed buffers ready for a
/// correction. `Enter` while a resolution is still in flight is ignored, so
/// a double press cannot open two sessions.
pub(crate) fn submit_new_session() {
    // Snapshot the typed buffers and picked profiles and mark the draft
    // as resolving under a single write lock.
    let (left, left_profile, right, right_profile) = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(draft) = app.new_session.as_mut() else {
            return;
        };
        if draft.resolving {
            return;
        }
        let left = draft.left.trim().to_string();
        let right = draft.right.trim().to_string();
        if left.is_empty() || right.is_empty() {
            // Both sides are required, exactly as the CLI positionals are.
            drop(app);
            report_error("A comparison needs a path or URL on both sides.");
            return;
        }
        draft.resolving = true;
        (
            left,
            draft.left_profile.clone(),
            right,
            draft.right_profile.clone(),
        )
    };
    // Resolution and validation run outside any lock; only once the pair
    // validated does the prompt close and the comparison open.
    tokio::spawn(async move {
        let action = match resolve_new_session_pair(
            &left,
            left_profile.as_deref(),
            &right,
            right_profile.as_deref(),
        )
        .await
        {
            Ok((left, right, true)) => SessionAction::OpenDir { left, right },
            Ok((left, right, false)) => {
                SessionAction::OpenFile { left, right }
            }
            Err(e) => {
                // The prompt stays open for a correction: clear the
                // resolving flag and surface the failure. An `Esc` during
                // the resolution may have closed it already.
                let state = APP_STATE.state();
                let mut app = state.write();
                if let Some(draft) = app.new_session.as_mut() {
                    draft.resolving = false;
                }
                drop(app);
                report_error(format!("Cannot open comparison: {e}"));
                return;
            }
        };
        // Close the prompt unless an `Esc` during the resolution cancelled
        // the request; the write guard is dropped before
        // `process_session_action` takes the lock again.
        let cancelled = {
            let state = APP_STATE.state();
            let mut app = state.write();
            app.new_session.take().is_none()
        };
        if !cancelled {
            process_session_action(action);
        }
    });
}

/// Handle a key press for the open settings modal.
pub(crate) fn dispatch_settings_key(key: KeyEvent) -> bool {
    dispatch_key(|s| matches!(s.ui.mode, SessionMode::Settings), key)
}

/// Handle a key press for the open session info modal.
pub(crate) fn dispatch_info_key(key: KeyEvent) -> bool {
    dispatch_key(|s| matches!(s.ui.mode, SessionMode::Info), key)
}

/// Handle a key press for the open report modal.
pub(crate) fn dispatch_report_key(key: KeyEvent) -> bool {
    dispatch_key(|s| matches!(s.ui.mode, SessionMode::Report { .. }), key)
}

/// Handle a key press for the open export-patch modal (Phase 1 of
/// issue #94).
pub(crate) fn dispatch_export_patch_key(key: KeyEvent) -> bool {
    dispatch_key(
        |s| matches!(s.ui.mode, SessionMode::ExportPatch { .. }),
        key,
    )
}

/// Handle a key press for the open apply-patch modal (Phase 2 of
/// issue #94).
pub(crate) fn dispatch_apply_patch_key(key: KeyEvent) -> bool {
    dispatch_key(|s| matches!(s.ui.mode, SessionMode::ApplyPatch { .. }), key)
}

/// Record the side chosen in the open apply-patch modal draft; the
/// selector's `on_select` handler dispatches this on a mouse click, while
/// the keyboard flip lives in the key handler.
pub(crate) fn select_patch_side(side: TextSide) {
    if let Some(session) = APP_STATE.state().write().active_mut()
        && let SessionMode::ApplyPatch { draft } = &mut session.ui.mode
    {
        draft.side = side;
    }
}

/// Handle a key press for the open sync approval modal.
pub(crate) fn dispatch_sync_confirm_key(key: KeyEvent) -> bool {
    dispatch_key(|s| matches!(s.ui.mode, SessionMode::SyncConfirm), key)
}

/// Handle a key press for the open content-edit confirmation modal
/// (issue #114).
pub(crate) fn dispatch_text_confirm_key(key: KeyEvent) -> bool {
    dispatch_key(|s| matches!(s.ui.mode, SessionMode::TextConfirm), key)
}

/// Handle a key press for the open save-overwrite prompt.
pub(crate) fn dispatch_save_overwrite_key(key: KeyEvent) -> bool {
    dispatch_key(
        |s| matches!(s.ui.mode, SessionMode::SaveOverwrite { .. }),
        key,
    )
}

/// Approve the save-overwrite prompt: close it and re-run the save with
/// the name-clash check disabled, replacing the saved session file.
///
/// Dispatched by the prompt's `Overwrite` option (`y`/`Enter`).
pub(crate) fn confirm_overwrite() {
    let action = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(session) = app.active_mut().filter(|s| {
            matches!(s.ui.mode, SessionMode::SaveOverwrite { .. })
        }) else {
            return;
        };
        let name = match &session.ui.mode {
            SessionMode::SaveOverwrite { name } => name.clone(),
            _ => return,
        };
        session.ui.mode = SessionMode::Normal;
        SessionAction::SaveSession {
            name,
            overwrite: true,
        }
    };
    process_session_action(action);
}

/// Leave the save-overwrite prompt back into the focused name input,
/// keeping the clashed name ready to edit.
///
/// Dispatched by the prompt's `Change name` option (`n`/`Esc`).
pub(crate) fn change_save_name() {
    if let Some(session) = APP_STATE.state().write().active_mut() {
        let name = match &session.ui.mode {
            SessionMode::SaveOverwrite { name } => name.clone(),
            _ => return,
        };
        let cursor = name.chars().count();
        session.ui.mode = SessionMode::SaveSession { name, cursor };
    }
}

fn dispatch_key(
    is_expected: impl Fn(&SessionView) -> bool,
    key: KeyEvent,
) -> bool {
    let action = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(session) = app.active_mut().filter(|s| is_expected(s)) else {
            return false;
        };

        handle_session_key(session, key)
    };

    match action {
        Some(action) => {
            process_session_action(action);
            true
        }
        None => false,
    }
}

/// Update the input buffer of the active session's text-entry mode.
pub(crate) fn set_mode_buffer(value: String) {
    if let Some(session) = APP_STATE.state().write().active_mut() {
        match &mut session.ui.mode {
            SessionMode::SaveSession { name, cursor } => {
                // The whole buffer is replaced, so the caret lands at the
                // end of the new text.
                *cursor = value.chars().count();
                *name = value;
            }
            SessionMode::Search { query: buf }
            | SessionMode::Command { input: buf } => {
                *buf = value;
            }
            _ => {}
        }
    }
}

/// Submit the typed name for saving the active session.
///
/// An empty name falls back to the session's tab title. Returns `true`
/// when the save was dispatched, `false` when the session was not in
/// save mode.
pub(crate) fn submit_save_name(name: String) -> bool {
    let name = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(session) = app.active_mut() else {
            return false;
        };
        if !matches!(session.ui.mode, SessionMode::SaveSession { .. }) {
            return false;
        }
        let name = if name.is_empty() {
            session.core.name.clone()
        } else {
            name
        };
        session.ui.mode = SessionMode::Normal;
        name
    };
    process_session_action(SessionAction::SaveSession {
        name,
        overwrite: false,
    });
    true
}

/// Route a key to the save-session name prompt.
///
/// [`SaveInput`](crate::ui) calls this from its layer handler while the
/// prompt is active, so the prompt owns the keys from its first frame
/// (the `Editing` keymap scope stays as a fallback for other shells).
/// Returns `true` when the prompt consumed the key; `false` lets the key
/// fall through to lower layers.
pub(crate) fn dispatch_save_key(key: KeyEvent) -> bool {
    let submit = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(session) = app
            .active_mut()
            .filter(|s| matches!(s.ui.mode, SessionMode::SaveSession { .. }))
        else {
            return false;
        };
        match key.code {
            KeyCode::Esc => {
                session.ui.mode = SessionMode::Normal;
                None
            }
            KeyCode::Enter => {
                let SessionMode::SaveSession { name, .. } = &session.ui.mode
                else {
                    return false;
                };
                Some(name.clone())
            }
            _ if keys::edit_save_name(session, key) => None,
            _ => return false,
        }
    };
    // `submit_save_name` takes the state lock itself, so run it after the
    // guard above is dropped.
    match submit {
        Some(name) => submit_save_name(name),
        None => true,
    }
}

/// Load the saved session `name` from the session directory and close the
/// browser modal.
///
/// Dispatched by the browser's `Select` on `Enter`.
pub(crate) fn load_saved_session(name: String) {
    {
        let state = APP_STATE.state();
        let mut app = state.write();
        if app.session_browser.is_none() {
            return;
        }
        app.session_browser = None;
    }
    let path = match default_session_dir() {
        Ok(dir) => dir.join(format!("{name}.toml")),
        Err(err) => {
            report_error(format!(
                "Cannot determine the session directory: {err}"
            ));
            return;
        }
    };
    process_session_action(SessionAction::LoadSession { path });
}

/// Start a comparison of the snapshot `listing` against its live tree
/// and close the browser.
///
/// Dispatched by the snapshot browser's `Select` on `Enter` (issue #171):
/// the browser closes so the modal — and later the busy indicator — own
/// the screen while the live capture runs.
pub(crate) fn compare_snapshot(listing: SnapshotListing) {
    {
        let state = APP_STATE.state();
        let mut app = state.write();
        if app.snapshot_browser.is_none() {
            return;
        }
        app.snapshot_browser = None;
    }
    process_session_action(SessionAction::CompareSnapshot {
        path: listing.path,
    });
}

/// Close the snapshot diff modal.
pub(crate) fn close_snapshot_diff() {
    APP_STATE.state().write().snapshot_diff = None;
}

/// Move the snapshot diff modal's selection by `delta` rows, clamped.
pub(crate) fn move_snapshot_diff_selection(delta: isize) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(view) = &mut app.snapshot_diff {
        view.move_selection(delta);
    }
}

/// Select the given change row in the snapshot diff modal, clamped.
///
/// Dispatched by the diff modal's table on a mouse click; clicking the
/// already-selected row moves nothing.
pub(crate) fn select_snapshot_diff_row(index: usize) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(view) = &mut app.snapshot_diff {
        let count = view.row_count();
        if count > 0 {
            view.selected = index.min(count - 1);
        }
    }
}

/// Toggle or cycle the settings modal entry `item`.
///
/// Dispatched by the settings modal's `Select` on `Enter`; the modal stays
/// open so several settings can be changed in a row. The modal only shows
/// the entries that apply to the active session kind, so a dir-only item
/// on a text session (or vice versa) is a no-op by construction.
pub(crate) fn toggle_setting(item: SettingItem) {
    let state = APP_STATE.state();
    let mut app = state.write();
    // Resolve the active dir session's effective copy options up front:
    // the copy rows toggle against the *resolved* value, and the global
    // defaults cannot be read while the session is mutably borrowed below.
    let resolved_copy = app
        .active()
        .and_then(|s| s.dir())
        .map(|dir| dir.resolved_copy_options(&app.copy_options));
    // Same for the Follow links row: it toggles against the resolved
    // value, which needs the app-level default before the mutable borrow.
    let resolved_follow = app
        .active()
        .and_then(|s| s.dir())
        .map(|dir| dir.resolved_follow_links(app.follow_links));
    let Some(session) = app.active_mut() else {
        return;
    };
    if !matches!(session.ui.mode, SessionMode::Settings) {
        return;
    }
    match item {
        SettingItem::CompareContent => {
            if let Some(dir) = session.dir_mut() {
                dir.compare_content = !dir.compare_content;
            }
        }
        SettingItem::FollowLinks => {
            if let Some(dir) = session.dir_mut() {
                // The row shows the effective value; toggling records the
                // opposite as this session's explicit override, so the
                // session stops following the global follow-links default.
                dir.follow_links = Some(!resolved_follow.unwrap_or(false));
            }
        }
        SettingItem::HideSame => {
            if let Some(dir) = session.dir_mut() {
                dir.display.show_statuses =
                    StatusFilter::Equal.toggle(dir.display.show_statuses);
                session.ui.table_state.select(Some(0));
            }
        }
        SettingItem::CopyPreserveLinks
        | SettingItem::CopyPreserveMode
        | SettingItem::CopyPreserveTimestamps => {
            if let Some(dir) = session.dir_mut() {
                // The copy rows show the effective value; toggling records
                // the opposite as this session's explicit override, so the
                // session stops following the global copy default.
                let resolved = resolved_copy.unwrap_or_default();
                match item {
                    SettingItem::CopyPreserveLinks => {
                        dir.copy_preserve_links =
                            Some(!resolved.preserve_links);
                    }
                    SettingItem::CopyPreserveMode => {
                        dir.copy_preserve_mode = Some(!resolved.preserve_mode);
                    }
                    _ => {
                        dir.copy_preserve_timestamps =
                            Some(!resolved.preserve_timestamps);
                    }
                }
            }
        }
        SettingItem::IgnoreWhitespace
        | SettingItem::SkipBlankLines
        | SettingItem::SkipComments => {
            if let Some(text) = session.text_mut() {
                match item {
                    SettingItem::IgnoreWhitespace => {
                        text.source.rules.ignore_whitespace =
                            !text.source.rules.ignore_whitespace;
                    }
                    SettingItem::SkipBlankLines => {
                        text.source.rules.skip_blank_lines =
                            !text.source.rules.skip_blank_lines;
                    }
                    _ => {
                        text.source.rules.skip_comments =
                            !text.source.rules.skip_comments;
                    }
                }
                // Re-run the comparison from the retained contents so the
                // diff reflects the rule immediately.
                text.recompare_with_rules();
                // The row model may have shrunk; reset the cursor so it
                // (and any stale drag anchor) cannot point past the end.
                session.set_cursor(Some(0));
            }
        }
    }
}

/// Record the format chosen in the open report modal draft.
pub(crate) fn set_report_format(format: cocomo_lib::report::ReportFormat) {
    if let Some(session) = APP_STATE.state().write().active_mut()
        && let SessionMode::Report { draft } = &mut session.ui.mode
    {
        draft.format = format;
    }
}

/// Record the inclusion checkboxes of the open report modal draft.
pub(crate) fn set_report_options(
    include_same: bool,
    include_different: bool,
    include_orphans: bool,
    include_subdirectories: bool,
    include_file_details: bool,
) {
    if let Some(session) = APP_STATE.state().write().active_mut()
        && let SessionMode::Report { draft } = &mut session.ui.mode
    {
        draft.include_same = include_same;
        draft.include_different = include_different;
        draft.include_orphans = include_orphans;
        draft.include_subdirectories = include_subdirectories;
        draft.include_file_details = include_file_details;
    }
}

/// Apply the submitted search query: jump to the next matching row (from
/// just after the current selection, wrapping) and return to normal mode.
///
/// Returns `true` when the session was in search mode (so the input
/// component may close its editing layer), `false` otherwise.
pub(crate) fn submit_search(query: String) -> bool {
    let state = APP_STATE.state();
    let mut app = state.write();
    let Some(session) = app.active_mut() else {
        return false;
    };
    if !matches!(session.ui.mode, SessionMode::Search { .. }) {
        return false;
    }
    let from = session.ui.table_state.selected().unwrap_or(0);
    if let Some(row) = session.find_row_matching(&query, from) {
        session.set_cursor(Some(row));
    }
    session.ui.mode = SessionMode::Normal;
    true
}

/// Run the submitted command-line command and return to normal mode.
///
/// The BCS script engine is deferred to v2 (requirements §16), so command
/// mode executes a small set of built-in commands that map onto existing
/// session actions. Unknown commands surface in the `AlertModal`.
///
/// Returns `true` when the session was in command mode, `false` otherwise.
pub(crate) fn submit_command(input: String) -> bool {
    let (line, sync_operation) = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(session) = app.active_mut() else {
            return false;
        };
        if !matches!(session.ui.mode, SessionMode::Command { .. }) {
            return false;
        }
        let operation = session.dir().map(|d| d.sync_operation);
        session.ui.mode = SessionMode::Normal;
        (input.trim().to_string(), operation)
    };
    if line.is_empty() {
        return true;
    }
    let (name, arg) = line
        .split_once(char::is_whitespace)
        .unwrap_or((line.as_str(), ""));
    match name.to_lowercase().as_str() {
        "reload" => process_session_action(SessionAction::Reload),
        "sync" => {
            if let Some(operation) = sync_operation {
                process_session_action(SessionAction::PlanSync { operation });
            }
        }
        "filter" => {
            // The argument is the full filter token list (see the
            // library's `compile_filters`); an empty argument clears the
            // filter.
            let tokens = arg.trim();
            let def = FilterDef {
                pattern: tokens.to_string(),
                ..Default::default()
            };
            let filter = if def.tokens().is_empty() {
                None
            } else {
                match def.compile() {
                    Some(filter) => {
                        let errors = filter.set.compilation_errors();
                        if errors.is_empty() {
                            Some(filter)
                        } else {
                            report_error(format!(
                                "Invalid filter `{tokens}`: {}",
                                errors.join("; ")
                            ));
                            return true;
                        }
                    }
                    None => None,
                }
            };
            if let Some(session) = APP_STATE.state().write().active_mut() {
                session.ui.name_filter = filter;
                session.set_cursor(Some(0));
            }
        }
        "help" => toggle_help(),
        _ => report_error(format!(
            "Unknown command `{name}`. Available: reload, sync, filter \
             <tokens>, help"
        )),
    }
    true
}

/// Switch the active session into `mode`.
pub(crate) fn set_active_mode(mode: SessionMode) {
    if let Some(session) = APP_STATE.state().write().active_mut() {
        session.ui.mode = mode;
    }
}

/// Select the table row under the mouse as a single-row selection.
///
/// The clicked row becomes both the cursor and the drag anchor, so a
/// subsequent drag extends from it (see [`extend_selection`]).
pub(crate) fn select_row(index: usize) {
    if let Some(session) = APP_STATE.state().write().active_mut() {
        session.ui.table_state.select(Some(index));
        session.ui.selection_anchor = Some(index);
    }
}

/// Extend a drag selection to `index`, keeping the anchor in place.
///
/// When no anchor exists yet (the drag started on a keyboard-selected row),
/// the current cursor becomes the anchor.
pub(crate) fn extend_selection(index: usize) {
    if let Some(session) = APP_STATE.state().write().active_mut() {
        if session.ui.selection_anchor.is_none() {
            session.ui.selection_anchor = session.ui.table_state.selected();
        }
        session.ui.table_state.select(Some(index));
    }
}

/// Scroll the active session's selection by `delta` rows (mouse wheel).
///
/// A wheel notch is a navigation move, not a drag: the selection moves
/// exactly like repeated j/k presses (see [`navigate`]), so the anchor is
/// cleared and the windowing in the views follows the cursor.
pub(crate) fn scroll_active(delta: isize) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(session) = app.active_mut() {
        navigate(session, delta);
    }
}

/// Close the active tab.
///
/// Returns `true` when no sessions remain, meaning the caller should exit.
pub(crate) fn close_active_tab() -> bool {
    let state = APP_STATE.state();
    let mut app = state.write();
    if app.sessions.is_empty() {
        // Nothing to close (the welcome screen): a no-op, never a quit.
        return false;
    }
    app.close_active();
    app.sessions.is_empty()
}

/// Switch to the next or previous tab (positive `delta` moves forward).
pub(crate) fn switch_tab(delta: isize) {
    APP_STATE.state().write().switch_tab(delta);
}

/// Activate the session tab at `index` (tab bar click).
pub(crate) fn set_active_tab(index: usize) {
    APP_STATE.state().write().set_active_tab(index);
}

/// What the caller must do after a menu item was confirmed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MenuOutcome {
    /// The item ran (or was skipped); nothing further to do.
    Handled,
    /// The item requested closing the active tab.
    CloseTab,
    /// The item requested quitting the app.
    Quit,
}

/// Toggle the menu dropdown at `bar_index` (menu bar click, `Alt+<accel>`).
///
/// Clicking the open title closes the dropdown; clicking another title
/// switches to its dropdown.
pub(crate) fn toggle_menu(bar_index: usize) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if app.menu.is_some_and(|m| m.bar_index == bar_index) {
        app.menu = None;
    } else {
        app.menu = MenuState::open(bar_index);
    }
}

/// [`switch_menu_locked`] for the open menu, or open the first (forward)
/// or last (backward) menu of the active view's bar when none is open yet,
/// so the bar stays reachable before any dropdown is shown.
fn switch_menu_locked(app: &mut AppState, delta: isize) {
    let bar = menu::bar_indices(app.menu_view());
    match &mut app.menu {
        Some(menu) => menu.switch_menu(delta, &bar),
        None => {
            let index = if delta > 0 { bar.first() } else { bar.last() };
            app.menu = index.and_then(|&i| MenuState::open(i));
        }
    }
}

/// Move one step left in the menu bar (`←`).
///
/// While a submenu flyout is open, the key closes the flyout instead of
/// leaving the menu.
pub(crate) fn menu_prev() {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(menu) = app.menu.as_mut()
        && menu.leave_submenu()
    {
        return;
    }
    switch_menu_locked(&mut app, -1);
}

/// Move one step right in the menu bar (`→`).
///
/// While the highlighted row is a submenu parent, the key opens its
/// flyout instead of leaving the menu.
pub(crate) fn menu_next() {
    let state = APP_STATE.state();
    let mut app = state.write();
    if app.menu.as_mut().is_some_and(MenuState::enter_submenu) {
        return;
    }
    switch_menu_locked(&mut app, 1);
}

/// Move the highlighted dropdown item by `delta`.
pub(crate) fn move_menu_item(delta: isize) {
    let state = APP_STATE.state();
    let mut app = state.write();
    if let Some(menu) = &mut app.menu {
        menu.move_item(delta);
    }
}

/// Dismiss the open dropdown without executing an item.
pub(crate) fn close_menu() {
    APP_STATE.state().write().menu = None;
}

/// Move the highlight to the dropdown row `item` and confirm it (a click on
/// a dropdown row).
///
/// A row the open menu does not have is reported as handled without
/// touching the state, so a stale click cannot move the highlight. Clicks
/// on a separator are inert; clicking a submenu parent opens its flyout
/// instead of confirming.
pub(crate) fn pick_menu_item(item: usize) -> MenuOutcome {
    {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(menu) = app.menu.as_mut() else {
            return MenuOutcome::Handled;
        };
        let Some(entry) = menu.menu().and_then(|def| def.entries.get(item))
        else {
            return MenuOutcome::Handled;
        };
        match entry {
            MenuEntry::Separator => return MenuOutcome::Handled,
            MenuEntry::SubMenu { .. } => {
                menu.item = item;
                menu.enter_submenu();
                return MenuOutcome::Handled;
            }
            MenuEntry::Item(_) => menu.item = item,
        }
        menu.sub = None;
    }
    confirm_menu_item()
}

/// Move the submenu highlight to the flyout row `item` and confirm it (a
/// click on a flyout row).
pub(crate) fn pick_submenu_item(item: usize) -> MenuOutcome {
    {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(menu) = app.menu.as_mut() else {
            return MenuOutcome::Handled;
        };
        let clickable = menu.sub.is_some()
            && menu.sub_entries().is_some_and(|children| {
                matches!(children.get(item), Some(MenuEntry::Item(_)))
            });
        if !clickable {
            return MenuOutcome::Handled;
        }
        menu.sub = Some(item);
    }
    confirm_menu_item()
}

/// Execute the highlighted dropdown item and close the dropdown.
///
/// Confirming a submenu parent opens its flyout and leaves the dropdown
/// open. Quit and close-tab are reported to the caller as
/// [`MenuOutcome`]; help and the shortcut overlay need no session, and
/// items unavailable in the active view are skipped. Everything else runs
/// through the shared [`keys::run_menu_command`] dispatch, so menu and
/// keyboard cannot drift apart.
pub(crate) fn confirm_menu_item() -> MenuOutcome {
    let action = {
        let state = APP_STATE.state();
        let mut app = state.write();
        let Some(mut menu) = app.menu else {
            return MenuOutcome::Handled;
        };
        // Enter a submenu parent instead of running anything.
        if menu.sub.is_none()
            && matches!(menu.current_entry(), Some(MenuEntry::SubMenu { .. }))
        {
            menu.enter_submenu();
            app.menu = Some(menu);
            return MenuOutcome::Handled;
        }
        app.menu = None;
        let Some(item) = menu.current() else {
            return MenuOutcome::Handled;
        };
        // Resolve the view before `active_mut` reborrows the app.
        let view = app.menu_view();
        match item.cmd {
            Cmd::Quit => return MenuOutcome::Quit,
            Cmd::CloseTab => return MenuOutcome::CloseTab,
            Cmd::ToggleHelp => {
                app.show_help = !app.show_help;
                return MenuOutcome::Handled;
            }
            Cmd::ToggleShortcuts => {
                app.show_shortcuts = !app.show_shortcuts;
                return MenuOutcome::Handled;
            }
            Cmd::ToggleFollowLinks => {
                // App-level command: flip the global follow-links default
                // (shared with the GUI) and persist it.
                app.follow_links = !app.follow_links;
                let follow_links = app.follow_links;
                // `report_error` takes the state lock itself, so persist
                // and report only after the guard above is dropped.
                drop(app);
                if let Err(e) = cocomo_lib::set_compare_defaults(follow_links)
                {
                    report_error(format!(
                        "Failed to save compare defaults: {e}"
                    ));
                }
                return MenuOutcome::Handled;
            }
            Cmd::ToggleCopyPreserveLinks
            | Cmd::ToggleCopyPreserveMode
            | Cmd::ToggleCopyPreserveTimestamps => {
                // App-level command: flip the global copy default (the
                // `[copy]` section shared with the GUI) and persist it.
                let field = match item.cmd {
                    Cmd::ToggleCopyPreserveLinks => {
                        &mut app.copy_options.preserve_links
                    }
                    Cmd::ToggleCopyPreserveMode => {
                        &mut app.copy_options.preserve_mode
                    }
                    _ => &mut app.copy_options.preserve_timestamps,
                };
                *field = !*field;
                let copy = app.copy_options;
                // `report_error` takes the state lock itself, so persist
                // and report only after the guard above is dropped.
                drop(app);
                if let Err(e) = cocomo_lib::set_copy_defaults(&copy) {
                    report_error(format!("Failed to save copy defaults: {e}"));
                }
                return MenuOutcome::Handled;
            }
            cmd => {
                // Confirming a row the dropdown renders dimmed stays a
                // no-op: either its view does not offer the command, or
                // (for a per-entry transfer) the current selection cannot
                // run it.
                let transfers = app
                    .active()
                    .map(|s| {
                        TransferMenuState::from_targets(&s.transfer_targets())
                    })
                    .unwrap_or_default();
                if !item.available(view, &transfers) {
                    return MenuOutcome::Handled;
                }
                if cmd == Cmd::OpenSessionBrowser {
                    // App-level command: the browser works without an
                    // active session, so it runs on the welcome screen
                    // too.
                    SessionAction::OpenSessionBrowser
                } else if cmd == Cmd::StartNewSession {
                    // App-level command: the prompt works without an
                    // active session, so it runs on the welcome screen
                    // too. Drop the guard first; the opener takes the
                    // state lock itself.
                    drop(app);
                    open_new_session();
                    return MenuOutcome::Handled;
                } else if cmd == Cmd::OpenProfiles {
                    // App-level command: profiles are global, so the
                    // manager works on the welcome screen too. Drop the
                    // guard first; the opener takes the state lock
                    // itself.
                    drop(app);
                    open_profiles();
                    return MenuOutcome::Handled;
                } else if cmd == Cmd::CloseAllSessions {
                    // App-level command: close every tab and land on the
                    // welcome screen. Deliberately not a quit and not
                    // `CloseTab`: the app keeps running no matter how many
                    // tabs were open (unlike closing the last tab, which
                    // exits).
                    app.sessions.clear();
                    app.active_tab = 0;
                    return MenuOutcome::Handled;
                } else if cmd == Cmd::SaveWorkspace {
                    // App-level command: persist every open session. Drop
                    // the guard first; the spawned task takes the state
                    // lock itself.
                    drop(app);
                    save_workspace();
                    return MenuOutcome::Handled;
                } else if cmd == Cmd::RestoreWorkspace {
                    drop(app);
                    restore_workspace();
                    return MenuOutcome::Handled;
                } else {
                    let Some(session) = app.active_mut() else {
                        return MenuOutcome::Handled;
                    };
                    keys::run_menu_command(session, cmd)
                }
            }
        }
    };
    process_session_action(action);
    MenuOutcome::Handled
}

/// Insert pasted clipboard text into the active session's text-entry mode.
///
/// The `SearchInput` fields are controlled components without an exposed
/// cursor position, so a paste replaces the current buffer (the common
/// flow is entering the mode, then pasting a path). Returns `true` when a
/// mode buffer received the text.
pub(crate) fn paste_into_mode(text: &str) -> bool {
    let Some(value) = sanitize_paste(text) else {
        return false;
    };
    let state = APP_STATE.state();
    let mut app = state.write();
    // The new-comparison prompt is app-level (it works on the welcome
    // screen, where no session exists); paste into its focused buffer.
    if let Some(draft) = app.new_session.as_mut() {
        let (buf, cursor) = match draft.focus {
            NewSessionFocus::Left => (&mut draft.left, &mut draft.left_cursor),
            NewSessionFocus::Right => {
                (&mut draft.right, &mut draft.right_cursor)
            }
            // A paste cannot choose a profile; the pickers only cycle.
            NewSessionFocus::LeftProfile | NewSessionFocus::RightProfile => {
                return false;
            }
        };
        // The whole buffer is replaced, so the caret lands at the end of
        // the new text (same rule as the session save name).
        *cursor = value.chars().count();
        *buf = value;
        return true;
    }
    let Some(session) = app.active_mut() else {
        return false;
    };
    match &mut session.ui.mode {
        SessionMode::SaveSession { name, cursor } => {
            *cursor = value.chars().count();
            *name = value;
            true
        }
        SessionMode::Search { query: name }
        | SessionMode::Command { input: name } => {
            *name = value;
            true
        }
        _ => false,
    }
}

/// Reduce pasted clipboard text to a single usable line.
///
/// Session names, search patterns, and commands are single-line values,
/// so only the first non-empty line survives; control characters (a
/// stray BEL, carriage returns, ANSI remnants from OSC 52) are dropped.
/// `None` when nothing usable remains.
fn sanitize_paste(text: &str) -> Option<String> {
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| {
            line.chars()
                .filter(|c| !c.is_control())
                .collect::<String>()
                .trim()
                .to_string()
        })
        .filter(|line| !line.is_empty())
}

/// Persist every open session as the saved workspace file.
///
/// All open tabs are written as a single window (the TUI keeps its
/// sessions in one window); a welcome screen with no tabs writes nothing,
/// leaving any previously saved workspace in place.
pub(crate) fn save_workspace() {
    match cocomo_lib::workspace::workspace_path() {
        Ok(path) => save_workspace_to(path),
        Err(err) => report_error(format!("Failed to save workspace: {err}")),
    }
}

/// Save the open tabs of [`AppState`] as one window at `path`.
fn save_workspace_to(path: PathBuf) {
    spawn_task(
        |app| {
            let tabs: Vec<SessionConfig> =
                app.sessions.iter().map(session_to_config).collect();
            (!tabs.is_empty())
                .then(|| WindowWorkspace::new(tabs, app.active_index()))
        },
        move |tabs| async move {
            let mut workspace = Workspace::new();
            workspace.windows.push(tabs);
            cocomo_lib::workspace::save_workspace_to(&workspace, &path)?;
            Ok(())
        },
        |_, ()| {},
        "Failed to save workspace",
        "Saving workspace",
    );
}

/// Replace the open tabs with the saved workspace file.
///
/// The last window's active tab is restored; a missing or stale file is
/// reported and leaves the current tabs untouched.
pub(crate) fn restore_workspace() {
    match cocomo_lib::workspace::workspace_path() {
        Ok(path) => restore_workspace_from(path),
        Err(err) => {
            report_error(format!("Failed to restore workspace: {err}"))
        }
    }
}

/// Load the workspace at `path` and replace the tabs with its sessions.
fn restore_workspace_from(path: PathBuf) {
    spawn_task(
        move |_| Some(path),
        move |path| async move {
            let Some(workspace) =
                cocomo_lib::workspace::load_workspace_from(&path)
            else {
                report_error("No saved workspace to restore");
                return Ok((Vec::new(), 0));
            };
            let active_index =
                workspace.windows.first().map_or(0, |w| w.active_index);
            let mut restored = Vec::new();
            for window in &workspace.windows {
                for config in &window.tabs {
                    // A tab that no longer opens (missing directory,
                    // unreachable provider) is reported and skipped: the
                    // rest of the workspace is still worth restoring.
                    match create_session_from_config(config).await {
                        Ok(session) => restored.push(session),
                        Err(e) => report_error(format!(
                            "Failed to restore session `{}`: {e}",
                            config.name
                        )),
                    }
                }
            }
            Ok((restored, active_index))
        },
        |app, (sessions, active_index)| {
            if sessions.is_empty() {
                // Nothing restored (empty file, or every tab failed to
                // open): keep the current tabs.
                return;
            }
            app.active_tab = active_index.min(sessions.len() - 1);
            app.sessions = sessions;
        },
        "Failed to restore workspace",
        "Restoring workspace",
    );
}

/// Toggle the bottom help bar.
pub(crate) fn toggle_help() {
    let state = APP_STATE.state();
    let mut app = state.write();
    app.show_help = !app.show_help;
}

/// Toggle the shortcut overlay (`F1`).
///
/// Opening the overlay dismisses an open menu dropdown so the two
/// blocking overlays never compete for input or paint over each other.
pub(crate) fn toggle_shortcuts() {
    let state = APP_STATE.state();
    let mut app = state.write();
    app.show_shortcuts = !app.show_shortcuts;
    if app.show_shortcuts {
        app.menu = None;
    }
}

/// Dismiss the shortcut overlay (its `Esc`/`F1` close keys or a click).
pub(crate) fn close_shortcuts() {
    APP_STATE.state().write().show_shortcuts = false;
}

/// Dismiss the pending top-level error message.
pub(crate) fn dismiss_error() {
    APP_STATE.state().write().error_message = None;
}

/// Handle a `Ctrl+C` press: arm on the first one, quit on the second.
///
/// Returns `true` when the caller must exit the app (the confirming
/// press); the first press only sets [`AppState::quit_armed`], which makes
/// the shell render its confirmation prompt. The flag is cleared either
/// way, so a dismissed prompt starts the next `Ctrl+C` from scratch.
pub(crate) fn request_quit() -> bool {
    let state = APP_STATE.state();
    let mut app = state.write();
    let quit = app.quit_armed;
    app.quit_armed = !quit;
    quit
}

/// Dismiss the quit confirmation prompt without quitting.
pub(crate) fn cancel_quit() {
    APP_STATE.state().write().quit_armed = false;
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        sync::{Arc, Mutex},
    };

    use cocomo_lib::{
        EntryInfo, LocalEndpoints,
        filter::{OtherFilters, compile_filters},
    };
    use ratatui_kit::crossterm::event::{KeyCode, KeyModifiers};

    use super::*;
    use crate::{diff_model::rows_memo_key, state::TransferOp};

    #[tokio::test]
    async fn read_text_file_returns_content() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.txt");
        fs_err::tokio::write(&path, "hello\nworld\n").await.unwrap();
        let content = read_text_file(local.endpoint("/").fs(), &path)
            .await
            .unwrap();
        assert_eq!(content, "hello\nworld\n");
    }

    #[tokio::test]
    async fn read_text_file_treats_missing_file_as_empty() {
        let local = LocalEndpoints::new();
        // One side of a comparison may legitimately not exist (orphan
        // entry); that must not fail the comparison.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("missing.txt");
        let content = read_text_file(local.endpoint("/").fs(), &path)
            .await
            .unwrap();
        assert!(content.is_empty());
    }

    #[tokio::test]
    async fn read_text_file_propagates_other_io_errors() {
        let local = LocalEndpoints::new();
        // Reading a directory is not a NotFound failure, so the error must
        // be propagated instead of swallowed.
        let dir = tempfile::tempdir().unwrap();
        let err = read_text_file(local.endpoint("/").fs(), dir.path())
            .await
            .unwrap_err();
        assert!(matches!(err, TuiError::Lib(_)));
    }

    /// A compiled [`FilterSet`] whose only criterion is a content regex.
    fn content_set(regex: &str) -> FilterSet {
        compile_filters(
            "",
            &[],
            OtherFilters {
                regular_expression: Some(regex.to_owned()),
                ..Default::default()
            },
        )
        .expect("content regex compiles")
    }

    /// A file entry with an optional side; `None` content marks the side
    /// as absent, otherwise the recorded size (for cap tests) is 1.
    fn scan_file(
        name: &str,
        left: Option<&str>,
        right: Option<&str>,
    ) -> DirEntry {
        let info = |content: Option<&str>| {
            content.map(|_| EntryInfo {
                name: name.to_string(),
                path: name.to_string(),
                size: 1,
                ..Default::default()
            })
        };
        DirEntry {
            name: name.to_string(),
            status: DirEntryStatus::Equal,
            left: info(left),
            right: info(right),
            center: None,
            sub_entries: None,
            name_conflict: false,
        }
    }

    /// A directory entry whose children are `sub`.
    fn scan_dir(name: &str, sub: Vec<DirEntry>) -> DirEntry {
        DirEntry {
            name: name.to_string(),
            status: DirEntryStatus::Equal,
            left: Some(EntryInfo {
                name: name.to_string(),
                path: name.to_string(),
                is_dir: true,
                ..Default::default()
            }),
            right: Some(EntryInfo {
                name: name.to_string(),
                path: name.to_string(),
                is_dir: true,
                ..Default::default()
            }),
            center: None,
            sub_entries: Some(std::sync::Arc::new(DirComparison {
                entries: sub,
                ..Default::default()
            })),
            name_conflict: false,
        }
    }

    /// The reader half of [`fake_reader`]: an injected side-content map,
    /// paired with the log of `(side, path)` reads it recorded.
    type FakeReader = (
        Box<dyn Fn(usize, String) -> std::future::Ready<Option<String>>>,
        Arc<Mutex<Vec<(usize, String)>>>,
    );

    /// An injected reader over a fixed side-content map, recording every
    /// `(side, path)` it was asked to read.
    fn fake_reader(contents: &[(&str, &[Option<&str>])]) -> FakeReader {
        let map: HashMap<(usize, String), Option<String>> = contents
            .iter()
            .flat_map(|(path, sides)| {
                sides.iter().enumerate().filter_map(move |(side, c)| {
                    c.map(|c| ((side, (*path).to_owned()), Some(c.to_owned())))
                })
            })
            .collect();
        let reads = Arc::new(Mutex::new(Vec::new()));
        let reads_in = Arc::clone(&reads);
        let reader = move |side: usize, rel: String| {
            reads_in.lock().unwrap().push((side, rel.clone()));
            std::future::ready(map.get(&(side, rel)).cloned().flatten())
        };
        (Box::new(reader), reads)
    }

    #[tokio::test]
    async fn content_scan_matches_either_side() {
        let entries = vec![
            scan_file("left.txt", Some("a TODO here"), Some("clean")),
            scan_file("both.txt", Some("clean"), Some("clean")),
            scan_file("right.txt", None, Some("TODO on the right")),
        ];
        let (reader, _reads) = fake_reader(&[
            ("left.txt", &[Some("a TODO here"), Some("clean")]),
            ("both.txt", &[Some("clean"), Some("clean")]),
            ("right.txt", &[None, Some("TODO on the right")]),
        ]);
        let matches =
            collect_content_matches(&entries, &content_set("TODO"), reader)
                .await;
        assert_eq!(
            matches,
            ["left.txt", "right.txt"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }

    #[tokio::test]
    async fn content_scan_marks_ancestor_directories() {
        let entries = vec![scan_dir(
            "sub",
            vec![
                scan_dir(
                    "dir",
                    vec![scan_file("deep.txt", Some("TODO"), None)],
                ),
                scan_file("miss.txt", Some("nope"), None),
            ],
        )];
        let (reader, _reads) = fake_reader(&[
            ("sub/dir/deep.txt", &[Some("TODO"), None]),
            ("sub/miss.txt", &[Some("nope"), None]),
        ]);
        let matches =
            collect_content_matches(&entries, &content_set("TODO"), reader)
                .await;
        // The hit plus its whole ancestor chain; the sibling file and
        // every unmarked directory stay out.
        assert_eq!(
            matches,
            ["sub", "sub/dir", "sub/dir/deep.txt"]
                .into_iter()
                .map(String::from)
                .collect()
        );
    }

    #[tokio::test]
    async fn content_scan_skips_dirs_and_oversized_files() {
        let mut huge = scan_file("huge.txt", Some("TODO"), None);
        huge.left.as_mut().unwrap().size = CONTENT_SCAN_SIZE_CAP + 1;
        let entries = vec![
            scan_dir("sub", vec![huge]),
            scan_file("ok.txt", Some("TODO"), None),
        ];
        let (reader, reads) = fake_reader(&[
            ("sub/huge.txt", &[Some("TODO"), None]),
            ("ok.txt", &[Some("TODO"), None]),
        ]);
        let matches =
            collect_content_matches(&entries, &content_set("TODO"), reader)
                .await;
        // The oversized file is never read and never matches; the
        // directory itself is never read either.
        let read_paths = reads.lock().unwrap();
        assert!(!read_paths.iter().any(|(_, p)| p.contains("huge")));
        assert!(!read_paths.iter().any(|(_, p)| p == "sub"));
        drop(read_paths);
        assert_eq!(
            matches,
            ["ok.txt"].into_iter().map(String::from).collect()
        );
    }

    #[tokio::test]
    async fn content_scan_survives_unreadable_sides() {
        // A `None` from the reader models a missing or unreadable side:
        // that file misses (when no side yields content) but the scan
        // keeps going.
        let entries = vec![
            scan_file("gone.txt", Some("x"), Some("x")),
            scan_file("right-hit.txt", Some("x"), Some("TODO")),
        ];
        let (reader, _reads) =
            fake_reader(&[("right-hit.txt", &[None, Some("TODO")])]);
        let matches =
            collect_content_matches(&entries, &content_set("TODO"), reader)
                .await;
        assert_eq!(
            matches,
            ["right-hit.txt"].into_iter().map(String::from).collect()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_open_pair_follows_link_pairs_to_their_targets() {
        let local = LocalEndpoints::new();
        // Two sides that are both links open on the links' final
        // targets, so the new view compares what's behind them.
        let dir = tempfile::tempdir().unwrap();
        for side in ["left", "right"] {
            let root = dir.path().join(side);
            fs_err::tokio::create_dir_all(root.join("target"))
                .await
                .unwrap();
            fs_err::tokio::write(root.join("target/f.txt"), "x")
                .await
                .unwrap();
            std::os::unix::fs::symlink("target", root.join("link")).unwrap();
        }
        let left = local.endpoint(dir.path().join("left/link"));
        let right = local.endpoint(dir.path().join("right/link"));
        let (l, r) = resolve_open_pair(left, right).await;
        assert!(l.path().ends_with("left/target"), "{}", l.path().display());
        assert!(r.path().ends_with("right/target"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn resolve_open_pair_keeps_half_and_broken_pairs_untouched() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs_err::tokio::create_dir_all(left.join("target"))
            .await
            .unwrap();
        fs_err::tokio::create_dir_all(&right).await.unwrap();
        std::os::unix::fs::symlink("target", left.join("link")).unwrap();
        std::os::unix::fs::symlink("nowhere", right.join("broken")).unwrap();

        // Only one side is a link: the other side has no equivalent
        // jump, so the pair stays as given.
        let l = local.endpoint(left.join("link"));
        let r = local.endpoint(right.clone());
        let (l_out, r_out) = resolve_open_pair(l.clone(), r.clone()).await;
        assert_eq!(l_out.path(), l.path());
        assert_eq!(r_out.path(), r.path());

        // Both sides link, but one target is unreachable: resolving
        // through a broken link must not hijack the pair either.
        let rb = local.endpoint(right.join("broken"));
        let (l_out, r_out) = resolve_open_pair(l.clone(), rb.clone()).await;
        assert_eq!(l_out.path(), l.path());
        assert_eq!(r_out.path(), rb.path());
    }

    #[tokio::test]
    async fn run_text_comparison_reads_missing_left_as_empty() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left = local.endpoint(dir.path().join("gone.rs"));
        let right = local.endpoint(dir.path().join("here.rs"));
        fs_err::tokio::write(right.path(), "fn a() {}\n")
            .await
            .unwrap();
        let session = run_text_comparison(left, right).await.unwrap();
        let text = session.text().expect("a text session was created");
        // The missing left file yields a single inserted row whose left
        // cell is blank.
        assert_eq!(text.merged_rows.len(), 1);
        assert!(text.merged_rows[0].left.is_none());
        assert_eq!(
            text.merged_rows[0].right.as_ref().unwrap().content,
            "fn a() {}"
        );
        assert!(text.text_diff.is_some());
    }

    /// App state with a single dir session, for the mouse/paste/menu tests.
    fn dir_app_state() -> AppState {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        app.add_session(SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            false,
        ));
        app
    }

    #[test]
    fn task_finished_drops_one_label_instance() {
        APP_STATE.set(dir_app_state());
        APP_STATE.state().write().pending_tasks.extend_from_slice(&[
            "Comparing",
            "Syncing",
            "Comparing",
        ]);
        // Only the first matching registration is dropped; tasks sharing a
        // label are interchangeable for the busy indicator.
        task_finished("Comparing");
        assert_eq!(
            APP_STATE.state().read().pending_tasks,
            vec!["Syncing", "Comparing"]
        );
        // A label no task registered is a no-op.
        task_finished("Unknown");
        assert_eq!(APP_STATE.state().read().pending_tasks.len(), 2);
    }

    #[test]
    fn select_row_sets_cursor_and_anchor() {
        APP_STATE.set(dir_app_state());
        select_row(3);
        let state = APP_STATE.state();
        let app = state.read();
        let session = app.active().unwrap();
        assert_eq!(session.ui.table_state.selected(), Some(3));
        assert_eq!(session.ui.selection_anchor, Some(3));
    }

    #[test]
    fn extend_selection_keeps_the_anchor() {
        APP_STATE.set(dir_app_state());
        select_row(1);
        extend_selection(4);
        let state = APP_STATE.state();
        let app = state.read();
        let session = app.active().unwrap();
        assert_eq!(session.ui.table_state.selected(), Some(4));
        assert_eq!(session.selection_range(), Some((1, 4)));
    }

    #[test]
    fn extend_selection_anchors_a_keyboard_selection() {
        // A drag that starts on a keyboard-selected row (no anchor yet)
        // anchors at that row.
        APP_STATE.set(dir_app_state());
        {
            let state = APP_STATE.state();
            let mut app = state.write();
            app.active_mut().unwrap().set_cursor(Some(2));
        }
        extend_selection(5);
        let state = APP_STATE.state();
        let app = state.read();
        let session = app.active().unwrap();
        assert_eq!(session.ui.selection_anchor, Some(2));
        assert_eq!(session.ui.table_state.selected(), Some(5));
    }

    #[test]
    fn paste_into_mode_replaces_the_editing_buffer() {
        let mut app = dir_app_state();
        app.active_mut().unwrap().ui.mode = SessionMode::Search {
            query: "old".into(),
        };
        APP_STATE.set(app);
        assert!(paste_into_mode("/some/path\r\njunk"));
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(
            app.active().unwrap().ui.mode,
            SessionMode::Search {
                query: "/some/path".into()
            }
        );
    }

    #[test]
    fn paste_outside_editing_modes_is_ignored() {
        APP_STATE.set(dir_app_state());
        // Normal mode owns no buffer, and whitespace-only clipboard text
        // is no value to any mode either.
        assert!(!paste_into_mode("  \n\t\n"));
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.active().unwrap().ui.mode, SessionMode::Normal);
    }

    #[test]
    fn sanitize_paste_keeps_the_first_usable_line() {
        assert_eq!(sanitize_paste("a\r\nb").as_deref(), Some("a"));
        assert_eq!(
            sanitize_paste("\n\n spaced \n").as_deref(),
            Some("spaced")
        );
        // Control characters (BEL, ESC remnants) are dropped.
        assert_eq!(sanitize_paste("a\u{7}b\u{1b}"), Some("ab".into()));
        assert_eq!(sanitize_paste("   "), None);
        assert_eq!(sanitize_paste("\u{7}\u{1b}"), None);
    }

    /// Bar index of the menu with the given title.
    fn menu_index(title: &str) -> usize {
        menu::MENUS.iter().position(|m| m.title == title).unwrap()
    }

    /// Open a dropdown through `toggle_menu`, the only entry point the bar
    /// and the Alt accelerators use.
    fn open_menu(bar_index: usize) {
        toggle_menu(bar_index);
    }

    #[test]
    fn toggle_menu_opens_the_dropdown_under_its_index() {
        APP_STATE.set(AppState::new());
        toggle_menu(1);
        assert_eq!(
            APP_STATE.state().read().menu,
            Some(MenuState {
                bar_index: 1,
                item: 0,
                sub: None,
            })
        );
        // An unknown index closes the menu instead of panicking.
        toggle_menu(menu::count());
        assert_eq!(APP_STATE.state().read().menu, None);
    }

    #[test]
    fn toggle_menu_closes_the_open_title() {
        APP_STATE.set(AppState::new());
        toggle_menu(2);
        assert_eq!(
            APP_STATE.state().read().menu.map(|m| m.bar_index),
            Some(2)
        );
        // A different title switches to its dropdown...
        toggle_menu(3);
        assert_eq!(
            APP_STATE.state().read().menu.map(|m| m.bar_index),
            Some(3)
        );
        // ...while a click on the open title closes it.
        toggle_menu(3);
        assert_eq!(APP_STATE.state().read().menu, None);
    }

    #[test]
    fn menu_navigation_opens_from_a_closed_bar() {
        APP_STATE.set(AppState::new());
        menu_next();
        assert_eq!(
            APP_STATE.state().read().menu,
            Some(MenuState {
                bar_index: 0,
                item: 0,
                sub: None,
            })
        );
        // With a menu open, the keys wrap around the bar.
        menu_prev();
        assert_eq!(
            APP_STATE.state().read().menu.map(|m| m.bar_index),
            Some(menu::count() - 1)
        );
        menu_next();
        assert_eq!(
            APP_STATE.state().read().menu.map(|m| m.bar_index),
            Some(0)
        );
    }

    #[test]
    fn menu_navigation_is_inert_without_an_open_menu() {
        APP_STATE.set(AppState::new());
        move_menu_item(1);
        close_menu();
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        assert_eq!(APP_STATE.state().read().menu, None);
    }

    #[test]
    fn move_menu_item_moves_the_highlight_and_close_dismisses() {
        APP_STATE.set(AppState::new());
        open_menu(0);
        move_menu_item(1);
        assert_eq!(APP_STATE.state().read().menu.unwrap().item, 1);
        close_menu();
        assert_eq!(APP_STATE.state().read().menu, None);
    }

    #[test]
    fn confirm_menu_item_runs_the_dir_command_and_closes_the_dropdown() {
        APP_STATE.set(dir_app_state());
        open_menu(menu_index("View"));
        // The equal-group toggle sits behind the View menu's first
        // separator, so move by the count of selectable items that
        // precede it.
        let view = menu::menu_at(menu_index("View")).unwrap();
        let target = view
            .entries
            .iter()
            .position(|e| {
                e.cmd() == Some(Cmd::ToggleStatusFilter(StatusFilter::Equal))
            })
            .unwrap();
        let steps = (0..=target)
            .filter(|&i| view.entries[i].selectable())
            .count()
            - 1;
        move_menu_item(steps as isize);
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.menu, None);
        assert!(!app.active().unwrap().dir().unwrap().shows_equal());
    }

    /// Dir session whose single entry exists on the left only, selected.
    fn left_orphan_app_state() -> AppState {
        use cocomo_lib::{DirEntry, EntryInfo};
        let mut app = dir_app_state();
        let session = app.active_mut().unwrap();
        session.set_comparison(Some(DirComparison {
            entries: vec![DirEntry {
                name: "left.txt".into(),
                status: DirEntryStatus::LeftOrphan,
                left: Some(EntryInfo {
                    name: "left.txt".into(),
                    path: "/left/left.txt".into(),
                    ..Default::default()
                }),
                right: None,
                center: None,
                sub_entries: None,
                name_conflict: false,
            }],
            ..Default::default()
        }));
        session.set_cursor(Some(0));
        app
    }

    /// Dropdown row of the `File ▸ <parent>` submenu.
    fn file_submenu_row(parent: &str) -> usize {
        menu::menu_at(menu_index("File"))
            .unwrap()
            .entries
            .iter()
            .position(|entry| {
                matches!(entry, MenuEntry::SubMenu { label, .. }
                    if *label == parent)
            })
            .unwrap()
    }

    #[test]
    fn confirm_menu_item_absorbs_a_transfer_the_selection_denies() {
        // A left-only orphan holds no right side, so `Delete ▸ Right`
        // renders dimmed. Confirming that row closes the dropdown and
        // dispatches nothing, so no transfer task is ever started.
        APP_STATE.set(left_orphan_app_state());
        APP_STATE.state().write().menu = Some(MenuState {
            bar_index: menu_index("File"),
            item: file_submenu_row("Delete"),
            sub: Some(1),
        });
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.menu, None);
        assert!(
            app.pending_tasks.is_empty(),
            "a denied transfer was dispatched: {:?}",
            app.pending_tasks
        );
        assert!(
            matches!(app.active().unwrap().ui.mode, SessionMode::Normal),
            "the denied transfer left the session in a dialog mode"
        );
    }

    #[test]
    fn confirm_menu_item_toggles_help_without_a_session() {
        APP_STATE.set(AppState::new());
        open_menu(menu_index("Help"));
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert!(app.show_help);
        assert_eq!(app.menu, None);
    }

    #[test]
    fn confirm_menu_item_opens_shortcuts_without_a_session() {
        APP_STATE.set(AppState::new());
        open_menu(menu_index("Help"));
        // The second Help item opens the shortcut overlay.
        move_menu_item(1);
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert!(app.show_shortcuts);
        assert_eq!(app.menu, None);
    }

    #[test]
    fn toggle_shortcuts_dismisses_the_open_dropdown() {
        APP_STATE.set(AppState::new());
        open_menu(menu_index("Help"));
        toggle_shortcuts();
        {
            let state = APP_STATE.state();
            let app = state.read();
            assert!(app.show_shortcuts);
            // The dropdown makes room for the overlay's exclusive layer.
            assert_eq!(app.menu, None);
        }
        // `F1` again closes the overlay; the in-modal close key routes
        // through `close_shortcuts`, which is idempotent.
        toggle_shortcuts();
        assert!(!APP_STATE.state().read().show_shortcuts);
        toggle_shortcuts();
        close_shortcuts();
        assert!(!APP_STATE.state().read().show_shortcuts);
    }

    #[test]
    fn request_quit_arms_on_the_first_press_and_quits_on_the_second() {
        APP_STATE.set(AppState::new());
        // The first press only arms the confirmation prompt.
        assert!(!request_quit());
        assert!(APP_STATE.state().read().quit_armed);
        // The confirming press reports the quit and clears the flag.
        assert!(request_quit());
        assert!(!APP_STATE.state().read().quit_armed);
    }

    #[test]
    fn cancel_quit_disarms_a_pending_press() {
        APP_STATE.set(AppState::new());
        assert!(!request_quit());
        cancel_quit();
        assert!(!APP_STATE.state().read().quit_armed);
        // After a cancel, `Ctrl+C` starts over: it arms again instead of
        // quitting.
        assert!(!request_quit());
        cancel_quit();
    }

    #[test]
    fn confirm_menu_item_skips_dir_items_on_a_text_session() {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        app.add_session(SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/b.txt"),
            cocomo_lib::TextDiff::default(),
            Grammar::plain_text(),
            TextSource::default(),
        ));
        APP_STATE.set(app);
        open_menu(menu_index("View"));
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        // The dropdown closed, but the dir-only command did not run.
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.menu, None);
        assert!(app.active().unwrap().ui.mode == SessionMode::Normal);
    }

    fn text_config(left: &Path, right: &Path) -> SessionConfig {
        SessionConfig {
            name: "text".to_string(),
            session_type: LibSessionType::TextCompare,
            left: cocomo_lib::ProviderRef {
                provider: "local".to_string(),
                path: left.to_path_buf(),
                profile: None,
            },
            right: cocomo_lib::ProviderRef {
                provider: "local".to_string(),
                path: right.to_path_buf(),
                profile: None,
            },
            center: None,
            settings: cocomo_lib::SessionSettings {
                ignore_whitespace: true,
                ..Default::default()
            },
        }
    }

    #[tokio::test]
    async fn create_session_from_config_opens_text_compare_with_rules() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\n  beta\n").unwrap();
        fs_err::write(&right, "alpha\nbeta\n").unwrap();

        let session = create_session_from_config(&text_config(&left, &right))
            .await
            .unwrap();
        assert!(session.content.is_text());
        let text = session.text().unwrap();
        // The saved rule is restored and was applied to the diff: the two
        // files differ only in whitespace, so there are no differences.
        assert!(text.source.rules.ignore_whitespace);
        assert!(text.text_diff.as_ref().unwrap().is_empty());
    }

    #[tokio::test]
    async fn create_session_from_config_opens_text_patch_as_text() {
        // A saved `TextPatch` config reuses the text-compare view, so the
        // patch commands are reachable from the session's menu (issue #94).
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\n").unwrap();
        fs_err::write(&right, "beta\n").unwrap();

        let mut config = text_config(&left, &right);
        config.session_type = LibSessionType::TextPatch;
        let session = create_session_from_config(&config).await.unwrap();
        assert!(session.content.is_text());
        let text = session.text().unwrap();
        assert!(!text.text_diff.as_ref().unwrap().is_empty());
    }

    #[tokio::test]
    async fn restored_sessions_do_not_share_a_local_provider() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        let config = dir_config(&left, &right);

        let first = create_session_from_config(&config).await.unwrap();
        let second = create_session_from_config(&config).await.unwrap();
        assert!(first.core.left.same_provider(&first.core.right));
        assert!(second.core.left.same_provider(&second.core.right));
        assert!(!first.core.left.same_provider(&second.core.left));
        assert!(!first.core.right.same_provider(&second.core.right));
        assert!(!first.core.left.same_provider(&second.core.right));
    }

    #[tokio::test]
    async fn create_session_from_config_rejects_unsupported_types() {
        let mut config = text_config(Path::new("/a"), Path::new("/b"));
        config.session_type = LibSessionType::DirMerge;
        let result = create_session_from_config(&config).await;
        match result {
            Ok(_) => panic!("an unsupported type must not open a session"),
            Err(err) => assert!(matches!(
                err,
                TuiError::UnsupportedSessionType(LibSessionType::DirMerge)
            )),
        }
    }

    /// Dir-compare config over `left`/`right` with the given filter
    /// settings; the GUI keeps the filter history in `name_filter`
    /// (newest entry current) and the editor tokens in `filter_rules`.
    fn dir_config_with_filter(
        left: &Path,
        right: &Path,
        name_filter: &[&str],
        filter_rules: &[&str],
    ) -> SessionConfig {
        let mut config = dir_config(left, right);
        config.settings.name_filter =
            name_filter.iter().map(|t| (*t).to_string()).collect();
        config.settings.filter_rules =
            filter_rules.iter().map(|t| (*t).to_string()).collect();
        config
    }

    /// Two temp dirs with `keep.rs` on both sides and `skip.txt` as a
    /// left orphan.
    fn write_filter_fixture(dir: &Path) {
        fs_err::create_dir_all(dir.join("left")).unwrap();
        fs_err::create_dir_all(dir.join("right")).unwrap();
        fs_err::write(dir.join("left/keep.rs"), "a\n").unwrap();
        fs_err::write(dir.join("right/keep.rs"), "a\n").unwrap();
        fs_err::write(dir.join("left/skip.txt"), "b\n").unwrap();
    }

    #[tokio::test]
    async fn saved_dir_session_restores_filter_tokens() {
        let dir = tempfile::tempdir().unwrap();
        write_filter_fixture(dir.path());
        let config = dir_config_with_filter(
            &dir.path().join("left"),
            &dir.path().join("right"),
            &["*.rs"],
            &["!skip.txt"],
        );

        let session = create_session_from_config(&config).await.unwrap();
        let filter = session.ui.name_filter.as_ref().unwrap();
        assert_eq!(filter.def.pattern, "*.rs");
        assert_eq!(filter.def.rules, ["!skip.txt"]);
        assert!(filter.set.compilation_errors().is_empty());

        // The restored tokens are effective: the exclude drops the txt
        // orphan, the include drops nothing else among the .rs entries.
        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["keep.rs"]);
        assert!(
            APP_STATE.state().read().error_message.is_none(),
            "a valid saved filter must not report an error"
        );
    }

    #[tokio::test]
    async fn saved_dir_session_skips_a_broken_token_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        write_filter_fixture(dir.path());
        // The GUI keeps the current quick pattern as the newest
        // `name_filter` entry; when it no longer compiles (an invalid
        // regex behind `re:`), the session still opens, only without the
        // filter and with a warning.
        let mut config = dir_config_with_filter(
            &dir.path().join("left"),
            &dir.path().join("right"),
            &["*.rs", "re:("],
            &[],
        );
        config.settings.file_type = "files".into();

        let session = create_session_from_config(&config).await.unwrap();
        assert!(
            session.ui.name_filter.is_none(),
            "a broken saved filter must not be applied"
        );
        let error = APP_STATE.state().read().error_message.clone();
        assert!(
            error
                .as_ref()
                .is_some_and(|e| e.contains("Ignoring invalid saved filter")),
            "{error:?}"
        );
    }

    #[tokio::test]
    async fn saved_dir_session_applies_gui_written_tokens() {
        // GUI token compatibility: patterns saved by the GUI's filter
        // editor — bare case-sensitive globs with `!` excludes and an
        // explicit `re:` pattern — load identically in the TUI.
        let dir = tempfile::tempdir().unwrap();
        write_filter_fixture(dir.path());
        let config = dir_config_with_filter(
            &dir.path().join("left"),
            &dir.path().join("right"),
            &["re:keep"],
            &["!*.txt"],
        );

        let session = create_session_from_config(&config).await.unwrap();
        let filter = session.ui.name_filter.as_ref().unwrap();
        assert!(filter.set.compilation_errors().is_empty());
        let names: Vec<&str> = session
            .visible_rows()
            .iter()
            .map(|r| r.entry.name.as_str())
            .collect();
        assert_eq!(names, ["keep.rs"]);
    }

    #[test]
    fn toggle_setting_flips_text_rules_and_recompares() {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        app.add_session(SessionView::new_text_compare(
            local.endpoint("/left/a.txt"),
            local.endpoint("/right/b.txt"),
            compare_texts(
                "alpha\n  beta\n",
                "alpha\nbeta\n",
                &TextRules::default().compare_settings(&Grammar::plain_text()),
            ),
            Grammar::plain_text(),
            TextSource {
                left: "alpha\n  beta\n".to_string(),
                right: "alpha\nbeta\n".to_string(),
                rules: TextRules::default(),
            },
        ));
        let session = app.active_mut().unwrap();
        session.ui.mode = SessionMode::Settings;
        assert!(
            !session
                .text()
                .unwrap()
                .text_diff
                .as_ref()
                .unwrap()
                .is_empty()
        );
        APP_STATE.set(app);

        toggle_setting(SettingItem::IgnoreWhitespace);

        let state = APP_STATE.state();
        let app = state.read();
        let session = app.active().unwrap();
        let text = session.text().unwrap();
        assert!(text.source.rules.ignore_whitespace);
        // The diff was re-run from the retained contents: with whitespace
        // ignored the two files are equal and no differences remain.
        assert!(text.text_diff.as_ref().unwrap().is_empty());
    }

    #[tokio::test]
    async fn reload_text_session_rereads_files_and_keeps_the_tab() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\n").unwrap();
        fs_err::write(&right, "beta\n").unwrap();
        let session = run_text_comparison(
            local.endpoint(left.clone()),
            local.endpoint(right.clone()),
        )
        .await
        .unwrap();
        let id = session.core.id;
        let mut app = AppState::new();
        app.add_session(session);
        APP_STATE.set(app);

        // Both files gained the same content on disk; the reload must
        // pick that up and converge the diff.
        fs_err::write(&left, "gamma\n").unwrap();
        fs_err::write(&right, "gamma\n").unwrap();
        process_session_action(SessionAction::Reload);

        // The task writes its result back asynchronously; wait for its
        // busy registration to clear.
        for _ in 0..500 {
            if APP_STATE.state().read().pending_tasks.is_empty() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.sessions.len(), 1, "reload must keep the same tab");
        let session = app
            .session(id)
            .expect("the reloaded tab must keep its session");
        let text = session.text().unwrap();
        assert_eq!(text.source.left, "gamma\n");
        assert_eq!(text.source.right, "gamma\n");
        // With equal contents the fresh diff holds no differences.
        assert!(text.text_diff.as_ref().unwrap().is_empty());
    }

    /// Wait for the spawned tasks to write their results back.
    async fn wait_for_tasks() {
        for _ in 0..500 {
            if APP_STATE.state().read().pending_tasks.is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("pending tasks did not finish");
    }

    #[tokio::test]
    async fn export_patch_writes_a_unified_diff() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\nbeta\ngamma\n").unwrap();
        fs_err::write(&right, "alpha\nBETA\ngamma\n").unwrap();
        let session =
            run_text_comparison(local.endpoint(left), local.endpoint(right))
                .await
                .unwrap();
        let id = session.core.id;
        let mut app = AppState::new();
        app.add_session(session);
        APP_STATE.set(app);

        let destination = dir.path().join("out.patch");
        process_session_action(SessionAction::ExportPatch {
            destination: destination.clone(),
        });
        wait_for_tasks().await;

        let patch = fs_err::read_to_string(&destination).unwrap();
        assert!(patch.contains("---"), "missing the left header");
        assert!(patch.contains("+++"), "missing the right header");
        assert!(patch.contains("@@"), "missing a hunk header");
        assert!(patch.contains("-beta\n"), "missing the removed line");
        assert!(patch.contains("+BETA\n"), "missing the added line");
        let state = APP_STATE.state();
        let app = state.read();
        let text = app.session(id).unwrap().text().unwrap();
        let notice = text.last_patch_result.clone().unwrap();
        assert!(
            notice.starts_with("Patch ("),
            "unexpected notice {notice:?}"
        );
        // The modal closes once the patch is written.
        assert_eq!(app.session(id).unwrap().ui.mode, SessionMode::Normal);
    }

    #[tokio::test]
    async fn export_patch_reports_identical_files_without_writing() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\n").unwrap();
        fs_err::write(&right, "alpha\n").unwrap();
        let session =
            run_text_comparison(local.endpoint(left), local.endpoint(right))
                .await
                .unwrap();
        let id = session.core.id;
        let mut app = AppState::new();
        app.add_session(session);
        APP_STATE.set(app);

        let destination = dir.path().join("out.patch");
        process_session_action(SessionAction::ExportPatch {
            destination: destination.clone(),
        });
        wait_for_tasks().await;

        assert!(
            !destination.exists(),
            "an equal comparison must not write a patch"
        );
        let state = APP_STATE.state();
        let app = state.read();
        let text = app.session(id).unwrap().text().unwrap();
        assert_eq!(
            text.last_patch_result.as_deref(),
            Some("No differences to export.")
        );
    }

    /// A one-hunk patch taking `left`'s content to `right`'s.
    const CLEAN_PATCH: &str = "\
--- a/a.txt
+++ b/a.txt
@@ -1,3 +1,3 @@
 alpha
-beta
+BETA
 gamma
";

    #[tokio::test]
    async fn apply_patch_applies_a_clean_patch_and_reloads() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\nbeta\ngamma\n").unwrap();
        fs_err::write(&right, "alpha\nBETA\ngamma\n").unwrap();
        let session = run_text_comparison(
            local.endpoint(left.clone()),
            local.endpoint(right),
        )
        .await
        .unwrap();
        let id = session.core.id;
        let mut app = AppState::new();
        app.add_session(session);
        APP_STATE.set(app);

        let patch_path = dir.path().join("fix.patch");
        fs_err::write(&patch_path, CLEAN_PATCH).unwrap();
        process_session_action(SessionAction::ApplyPatch {
            side: TextSide::Left,
            patch_path,
        });
        wait_for_tasks().await;

        // The file on disk holds the patched content.
        assert_eq!(
            fs_err::read_to_string(&left).unwrap(),
            "alpha\nBETA\ngamma\n"
        );
        let state = APP_STATE.state();
        let app = state.read();
        let text = app.session(id).unwrap().text().unwrap();
        // The view re-read both sides: the diff is now empty and the
        // success notice survived the reload (`set_text_diff` clears it,
        // so the controller sets it afterwards).
        assert_eq!(text.source.left, "alpha\nBETA\ngamma\n");
        assert!(
            text.text_diff.as_ref().unwrap().is_empty(),
            "the diff must be recomputed after patching"
        );
        assert_eq!(
            text.last_patch_result.as_deref(),
            Some("patch applied cleanly")
        );
        // The modal closes once the patch is applied.
        assert_eq!(app.session(id).unwrap().ui.mode, SessionMode::Normal);
        assert!(app.error_message.is_none());
    }

    #[tokio::test]
    async fn apply_patch_reports_a_mismatched_hunk_without_touching_the_file()
    {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\nbeta\ngamma\n").unwrap();
        fs_err::write(&right, "alpha\nBETA\ngamma\n").unwrap();
        let session = run_text_comparison(
            local.endpoint(left.clone()),
            local.endpoint(right),
        )
        .await
        .unwrap();
        let id = session.core.id;
        let mut app = AppState::new();
        app.add_session(session);
        APP_STATE.set(app);

        // The context lines name a file shape the target does not have.
        let patch_path = dir.path().join("bad.patch");
        fs_err::write(
            &patch_path,
            "--- a/a.txt\n+++ b/a.txt\n@@ -1,3 +1,3 @@\n \
             zeta\n-beta\n+BETA\n eta\n",
        )
        .unwrap();
        process_session_action(SessionAction::ApplyPatch {
            side: TextSide::Left,
            patch_path,
        });
        wait_for_tasks().await;

        // The target file is untouched and the alert names the failure.
        assert_eq!(
            fs_err::read_to_string(&left).unwrap(),
            "alpha\nbeta\ngamma\n"
        );
        let state = APP_STATE.state();
        let app = state.read();
        assert!(
            app.error_message
                .as_deref()
                .is_some_and(|m| m.starts_with("Patch not applied:")),
            "{:?}",
            app.error_message
        );
        let text = app.session(id).unwrap().text().unwrap();
        assert_eq!(text.source.left, "alpha\nbeta\ngamma\n");
        assert!(text.last_patch_result.is_none());
    }

    #[tokio::test]
    async fn text_session_has_no_transfers() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let left_dir = dir.path().join("left");
        let right_dir = dir.path().join("right");
        fs_err::create_dir_all(&left_dir).unwrap();
        fs_err::create_dir_all(&right_dir).unwrap();
        // The two sides share an entry name, the shape a whole-file
        // transfer used to resolve.
        let left = left_dir.join("a.txt");
        let right = right_dir.join("a.txt");
        fs_err::write(&left, "alpha\nbeta\n").unwrap();
        fs_err::write(&right, "alpha\nBETA\n").unwrap();
        let mut session = run_text_comparison(
            local.endpoint(left.clone()),
            local.endpoint(right.clone()),
        )
        .await
        .unwrap();
        let key_before = rows_memo_key(&session);
        // Per the design the File-menu transfers belong to the folder view
        // only: a text session resolves no targets, so the command is a
        // silent no-op and the dialog never opens.
        let action = keys::run_menu_command(
            &mut session,
            Cmd::TransferExecute(TransferOp::Copy, TransferChoice::Right),
        );
        assert_eq!(action, SessionAction::None);
        assert!(session.transfer_targets().is_empty());
        assert_eq!(session.ui.mode, SessionMode::Normal);
        assert_eq!(fs_err::read_to_string(&left).unwrap(), "alpha\nbeta\n");
        assert_eq!(rows_memo_key(&session), key_before);
    }

    /// Wait for spawned tasks to drain their busy registrations.
    async fn wait_for_pending_tasks() {
        for _ in 0..500 {
            if APP_STATE.state().read().pending_tasks.is_empty() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the spawned task did not finish in time");
    }

    fn dir_config(left: &Path, right: &Path) -> SessionConfig {
        SessionConfig {
            name: "dir".to_string(),
            session_type: LibSessionType::DirCompare,
            left: cocomo_lib::ProviderRef {
                provider: "local".to_string(),
                path: left.to_path_buf(),
                profile: None,
            },
            right: cocomo_lib::ProviderRef {
                provider: "local".to_string(),
                path: right.to_path_buf(),
                profile: None,
            },
            center: None,
            settings: Default::default(),
        }
    }

    #[tokio::test]
    async fn save_workspace_writes_all_open_tabs() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.json");
        let mut app = dir_app_state();
        app.add_session(SessionView::new_dir_compare(
            local.endpoint("/left2"),
            local.endpoint("/right2"),
            false,
        ));
        APP_STATE.set(app);

        save_workspace_to(path.clone());
        wait_for_pending_tasks().await;

        let workspace = cocomo_lib::workspace::load_workspace_from(&path)
            .expect("the saved workspace must be readable");
        assert_eq!(workspace.windows.len(), 1, "the TUI saves one window");
        assert_eq!(workspace.windows[0].tabs.len(), 2);
        assert_eq!(
            workspace.windows[0].active_index, 1,
            "the active tab was the second one"
        );
        assert!(
            APP_STATE.state().read().error_message.is_none(),
            "saving must not report an error"
        );
    }

    #[tokio::test]
    async fn restore_workspace_replaces_the_open_tabs() {
        let local = LocalEndpoints::new();
        let dir = tempfile::tempdir().unwrap();
        // Restored tabs really open (and compare), so their directories
        // must exist on disk.
        let old_left = dir.path().join("old-left");
        let old_right = dir.path().join("old-right");
        let new_left = dir.path().join("new-left");
        let new_right = dir.path().join("new-right");
        for d in [&old_left, &old_right, &new_left, &new_right] {
            fs_err::create_dir(d).unwrap();
        }
        let path = dir.path().join("workspace.json");
        let mut workspace = Workspace::new();
        workspace.windows.push(WindowWorkspace::new(
            vec![dir_config(&new_left, &new_right)],
            0,
        ));
        cocomo_lib::workspace::save_workspace_to(&workspace, &path).unwrap();

        let mut app = AppState::new();
        app.add_session(SessionView::new_dir_compare(
            local.endpoint(old_left),
            local.endpoint(old_right),
            false,
        ));
        APP_STATE.set(app);

        restore_workspace_from(path);
        wait_for_pending_tasks().await;

        let state = APP_STATE.state();
        let app = state.read();
        assert!(
            app.error_message.is_none(),
            "restoring must not report an error: {:?}",
            app.error_message
        );
        assert_eq!(app.sessions.len(), 1);
        assert_eq!(
            app.sessions[0].core.left.url(),
            local.endpoint(new_left).url(),
            "the stale tab must be replaced by the restored one"
        );
    }

    #[tokio::test]
    async fn restoring_a_missing_workspace_keeps_the_tabs() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("does-not-exist.json");
        APP_STATE.set(dir_app_state());

        restore_workspace_from(path);
        wait_for_pending_tasks().await;

        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(
            app.error_message.as_deref(),
            Some("No saved workspace to restore"),
            "a missing workspace file must be reported explicitly"
        );
        assert_eq!(
            app.sessions.len(),
            1,
            "the current tabs must survive a failed restore"
        );
    }

    #[test]
    fn toggle_setting_records_explicit_copy_override() {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        // A global default of "don't preserve mode"; the session follows
        // it while its override is unset.
        app.copy_options.preserve_mode = false;
        app.add_session(SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            true,
        ));
        app.active_mut().unwrap().ui.mode = SessionMode::Settings;
        APP_STATE.set(app);

        // The row shows the resolved global value, so toggling records
        // its negation as an explicit override; the other copy settings
        // stay unset and keep following the global defaults.
        toggle_setting(SettingItem::CopyPreserveMode);
        {
            let state = APP_STATE.state();
            let app = state.read();
            let dir = app.active().unwrap().dir().unwrap();
            assert_eq!(dir.copy_preserve_mode, Some(true));
            assert_eq!(dir.copy_preserve_links, None);
        }

        // Toggling again flips the explicit override; the global default
        // is untouched (that is the Options menu's job).
        toggle_setting(SettingItem::CopyPreserveMode);
        let state = APP_STATE.state();
        let app = state.read();
        let dir = app.active().unwrap().dir().unwrap();
        assert_eq!(dir.copy_preserve_mode, Some(false));
        assert!(!app.copy_options.preserve_mode);
    }

    #[test]
    fn toggle_setting_records_explicit_follow_links_override() {
        let local = LocalEndpoints::new();
        let mut app = AppState::new();
        // A global default of "don't follow links"; the session follows
        // it while its override is unset.
        app.follow_links = false;
        app.add_session(SessionView::new_dir_compare(
            local.endpoint("/left"),
            local.endpoint("/right"),
            true,
        ));
        app.active_mut().unwrap().ui.mode = SessionMode::Settings;
        APP_STATE.set(app);

        // The row shows the resolved global value, so toggling records
        // its negation as an explicit override; the copy overrides stay
        // unset and keep following the global defaults.
        toggle_setting(SettingItem::FollowLinks);
        {
            let state = APP_STATE.state();
            let app = state.read();
            let dir = app.active().unwrap().dir().unwrap();
            assert_eq!(dir.follow_links, Some(true));
            assert_eq!(dir.copy_preserve_links, None);
        }

        // Toggling again flips the explicit override; the global default
        // is untouched (that is the Options menu's job).
        toggle_setting(SettingItem::FollowLinks);
        let state = APP_STATE.state();
        let app = state.read();
        let dir = app.active().unwrap().dir().unwrap();
        assert_eq!(dir.follow_links, Some(false));
        assert!(!app.follow_links);
    }

    #[test]
    fn confirm_menu_item_reports_quit_and_close_tab() {
        APP_STATE.set(dir_app_state());
        let sessions = menu::menu_at(menu_index("Session")).unwrap();
        let quit = sessions
            .entries
            .iter()
            .position(|e| e.cmd() == Some(Cmd::Quit))
            .unwrap();
        let close = sessions
            .entries
            .iter()
            .position(|e| e.cmd() == Some(Cmd::CloseTab))
            .unwrap();
        APP_STATE.state().write().menu = Some(MenuState {
            bar_index: menu_index("Session"),
            item: quit,
            sub: None,
        });
        assert_eq!(confirm_menu_item(), MenuOutcome::Quit);
        assert_eq!(APP_STATE.state().read().menu, None);
        APP_STATE.state().write().menu = Some(MenuState {
            bar_index: menu_index("Session"),
            item: close,
            sub: None,
        });
        assert_eq!(confirm_menu_item(), MenuOutcome::CloseTab);
        assert_eq!(APP_STATE.state().read().menu, None);
    }

    /// Open the Session dropdown with the highlight resting on the leaf
    /// running `cmd` (the menu-state shape a click on that row produces).
    fn open_sessions_item(cmd: Cmd) {
        let sessions = menu::menu_at(menu_index("Session")).unwrap();
        let item = sessions
            .entries
            .iter()
            .position(|e| e.cmd() == Some(cmd))
            .unwrap();
        APP_STATE.state().write().menu = Some(MenuState {
            bar_index: menu_index("Session"),
            item,
            sub: None,
        });
    }

    #[test]
    fn confirm_menu_item_close_all_sessions_shows_the_welcome_screen() {
        let local = LocalEndpoints::new();
        // Two open tabs; close-all drops every one of them instead of
        // quitting.
        let mut app = dir_app_state();
        app.add_session(SessionView::new_dir_compare(
            local.endpoint("/left2"),
            local.endpoint("/right2"),
            false,
        ));
        APP_STATE.set(app);
        open_sessions_item(Cmd::CloseAllSessions);
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert!(
            app.sessions.is_empty(),
            "close-all must drop every open tab"
        );
        assert_eq!(app.active_tab, 0);
        assert_eq!(app.menu, None);
    }

    #[test]
    fn confirm_menu_item_close_all_on_the_last_tab_does_not_quit() {
        APP_STATE.set(dir_app_state());
        open_sessions_item(Cmd::CloseAllSessions);
        // `Handled` (not `Quit` or `CloseTab`): with the last tab closed
        // the app stays alive and the welcome screen takes over.
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert!(app.sessions.is_empty());
        assert_eq!(app.menu, None);
    }

    #[test]
    fn confirm_menu_item_close_all_is_a_noop_on_the_welcome_screen() {
        APP_STATE.set(AppState::new());
        open_sessions_item(Cmd::CloseAllSessions);
        // The item is dimmed on the welcome screen; confirming it stays a
        // no-op.
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert!(app.sessions.is_empty());
        assert_eq!(app.menu, None);
    }

    #[tokio::test]
    async fn confirm_menu_item_opens_the_browser_without_a_session() {
        APP_STATE.set(AppState::new());
        open_menu(menu_index("Session"));
        // "New comparison…" is the first Session item; "Open…" follows,
        // so move the fresh highlight down by one.
        move_menu_item(1);
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.menu, None);
        // The browser opened at app level, still empty while the listing
        // task is in flight.
        assert_eq!(app.session_browser, Some(Vec::new()));
    }

    #[tokio::test]
    async fn confirm_menu_item_opens_the_new_session_prompt_without_a_session()
    {
        APP_STATE.set(AppState::new());
        open_menu(menu_index("Session"));
        // "New comparison…" is the first Session item, so the fresh
        // highlight already sits on it.
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.menu, None);
        // The prompt opened at app level with empty buffers.
        let draft = app
            .new_session
            .as_ref()
            .expect("the prompt must open from the welcome screen");
        assert!(draft.left.is_empty());
        assert!(draft.right.is_empty());
        assert!(!draft.resolving);
    }

    #[tokio::test]
    async fn confirm_menu_item_opens_the_snapshot_browser() {
        APP_STATE.set(dir_app_state());
        open_menu(menu_index("Session"));
        let sessions = menu::menu_at(menu_index("Session")).unwrap();
        let snapshots = sessions
            .entries
            .iter()
            .position(|e| e.cmd() == Some(Cmd::OpenSnapshotBrowser))
            .unwrap();
        let steps = (0..=snapshots)
            .filter(|&i| sessions.entries[i].selectable())
            .count()
            - 1;
        move_menu_item(steps as isize);
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.menu, None);
        // The browser opened at app level; the listing task may already
        // have filled it, so only the open slot is asserted.
        assert!(app.snapshot_browser.is_some());
    }

    #[test]
    fn confirm_menu_item_skips_report_without_a_session() {
        APP_STATE.set(AppState::new());
        open_menu(menu_index("Session"));
        let sessions = menu::menu_at(menu_index("Session")).unwrap();
        let report = sessions
            .entries
            .iter()
            .position(|e| e.cmd() == Some(Cmd::OpenReport))
            .unwrap();
        let steps = (0..=report)
            .filter(|&i| sessions.entries[i].selectable())
            .count()
            - 1;
        move_menu_item(steps as isize);
        // Report… is dir-only: on the welcome screen it stays dimmed and
        // confirming it changes nothing.
        assert_eq!(confirm_menu_item(), MenuOutcome::Handled);
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.menu, None);
        assert_eq!(app.session_browser, None);
    }

    /// A press with no modifiers, for the browser's own key scope.
    fn browser_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn dispatch_browser_key_closes_on_esc_without_a_session() {
        let mut app = AppState::new();
        app.session_browser = Some(Vec::new());
        APP_STATE.set(app);
        // `Esc` closes the browser even on the welcome screen.
        assert!(dispatch_browser_key(browser_key(KeyCode::Esc)));
        assert_eq!(APP_STATE.state().read().session_browser, None);
        // With the browser closed, no key is claimed.
        assert!(!dispatch_browser_key(browser_key(KeyCode::Esc)));
    }

    #[test]
    fn dispatch_browser_key_new_needs_a_session() {
        let mut app = AppState::new();
        app.session_browser = Some(Vec::new());
        APP_STATE.set(app);
        // On the welcome screen no session could carry the save-name
        // prompt, so `n` is inert and the browser stays open.
        assert!(!dispatch_browser_key(browser_key(KeyCode::Char('n'))));
        assert!(APP_STATE.state().read().session_browser.is_some());

        let mut app = dir_app_state();
        app.session_browser = Some(vec!["saved".into()]);
        APP_STATE.set(app);
        // With a session, `n` hands over to the save-name prompt and
        // closes the browser.
        assert!(dispatch_browser_key(browser_key(KeyCode::Char('n'))));
        let state = APP_STATE.state();
        let app = state.read();
        assert_eq!(app.session_browser, None);
        assert!(matches!(
            &app.active().unwrap().ui.mode,
            SessionMode::SaveSession { name, cursor }
                if name == "left vs right" && *cursor == 13
        ));
    }

    #[test]
    fn dispatch_snapshot_browser_key_closes_on_esc_without_a_session() {
        let mut app = AppState::new();
        app.snapshot_browser = Some(Vec::new());
        APP_STATE.set(app);
        // `Esc` closes the browser even on the welcome screen.
        assert!(dispatch_snapshot_browser_key(browser_key(KeyCode::Esc)));
        assert_eq!(APP_STATE.state().read().snapshot_browser, None);
        // With the browser closed, no key is claimed.
        assert!(!dispatch_snapshot_browser_key(browser_key(KeyCode::Esc)));
    }

    #[test]
    fn dispatch_snapshot_browser_key_leaves_navigation_to_the_list() {
        let mut app = AppState::new();
        app.snapshot_browser = Some(Vec::new());
        APP_STATE.set(app);
        // `j`/`k`/`Enter` belong to the browser's `OptionList` child, so
        // the dispatch must not claim them and the browser stays open.
        for code in [KeyCode::Char('j'), KeyCode::Char('k'), KeyCode::Enter] {
            assert!(!dispatch_snapshot_browser_key(browser_key(code)));
        }
        assert!(APP_STATE.state().read().snapshot_browser.is_some());
    }

    #[tokio::test]
    async fn compare_snapshot_closes_the_browser_and_reports_failures() {
        use crate::snapshot_model::SnapshotListing;
        let mut app = AppState::new();
        app.snapshot_browser = Some(Vec::new());
        APP_STATE.set(app);
        compare_snapshot(SnapshotListing {
            path: "/snaps/missing.snap".into(),
            id: "11111111-2222-4333-8444-555555555555".into(),
            created_at: chrono::Local::now(),
            provider: "file".into(),
            root: "/srv/data".into(),
            labels: Vec::new(),
            entry_count: 0,
        });
        // The browser closes right away; the comparison task loads the
        // file in the background.
        assert_eq!(APP_STATE.state().read().snapshot_browser, None);
        // The load of the missing file fails; its error must not be
        // mistaken for a comparison result.
        wait_for_tasks().await;
        let state = APP_STATE.state();
        let app = state.read();
        assert!(app.snapshot_diff.is_none());
        assert!(app.error_message.is_some());
    }

    #[test]
    fn close_snapshot_diff_clears_the_view() {
        let mut app = AppState::new();
        app.snapshot_diff = Some(diff_view(3));
        APP_STATE.set(app);
        close_snapshot_diff();
        assert!(APP_STATE.state().read().snapshot_diff.is_none());
    }

    #[test]
    fn dispatch_snapshot_diff_key_navigates_and_closes() {
        let mut app = AppState::new();
        app.snapshot_diff = Some(diff_view(15));
        APP_STATE.set(app);
        // Unbound keys fall through to whatever is behind the modal.
        assert!(!dispatch_snapshot_diff_key(browser_key(KeyCode::Char('x'))));
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::Char('j'))));
        assert_eq!(selected_diff_row(), 1);
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::Down)));
        assert_eq!(selected_diff_row(), 2);
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::Char('k'))));
        assert_eq!(selected_diff_row(), 1);
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::PageDown)));
        assert_eq!(
            selected_diff_row(),
            1 + crate::snapshot_model::DIFF_PAGE_STEP
        );
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::PageUp)));
        assert_eq!(selected_diff_row(), 1);
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::End)));
        assert_eq!(selected_diff_row(), 14);
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::Home)));
        assert_eq!(selected_diff_row(), 0);
        // `Esc` closes the modal; afterwards no key is claimed.
        assert!(dispatch_snapshot_diff_key(browser_key(KeyCode::Esc)));
        assert!(APP_STATE.state().read().snapshot_diff.is_none());
        assert!(!dispatch_snapshot_diff_key(browser_key(KeyCode::Char('j'))));
    }

    /// A diff view with `rows` added-entry change rows for key tests.
    fn diff_view(rows: usize) -> crate::snapshot_model::SnapshotDiffView {
        use cocomo_lib::SnapshotEntryStatus;

        use crate::snapshot_model::{
            SnapshotDiff, SnapshotDiffRow, SnapshotDiffView, SnapshotListing,
        };
        SnapshotDiffView::new(
            SnapshotListing {
                path: "/snaps/example.snap".into(),
                id: "11111111-2222-4333-8444-555555555555".into(),
                created_at: chrono::Local::now(),
                provider: "file".into(),
                root: "/srv/data".into(),
                labels: Vec::new(),
                entry_count: rows,
            },
            SnapshotDiff {
                rows: (0..rows)
                    .map(|i| SnapshotDiffRow {
                        status: SnapshotEntryStatus::Added,
                        path: format!("{i}.txt"),
                        snapshot_size: None,
                        live_size: Some(i as u64),
                    })
                    .collect(),
                counts: crate::snapshot_model::SnapshotDiffCounts {
                    added: rows,
                    ..Default::default()
                },
            },
        )
    }

    fn selected_diff_row() -> usize {
        APP_STATE
            .state()
            .read()
            .snapshot_diff
            .as_ref()
            .unwrap()
            .selected
    }

    /// A press with no modifiers, for the save-name prompt's layer.
    fn save_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    #[test]
    fn dispatch_save_key_edits_the_preset_buffer() {
        let mut app = dir_app_state();
        let title = app.active().unwrap().tab_title().to_owned();
        app.active_mut().unwrap().ui.mode = SessionMode::SaveSession {
            name: title.clone(),
            cursor: title.chars().count(),
        };
        APP_STATE.set(app);
        // The prompt owns editing keys from its very first frame; no
        // activation re-press is needed (the issue #2 focus fix).
        assert!(dispatch_save_key(save_key(KeyCode::Char('2'))));
        assert!(dispatch_save_key(save_key(KeyCode::Backspace)));
        assert!(dispatch_save_key(save_key(KeyCode::Left)));
        // Non-editing keys are not claimed; they fall through.
        assert!(!dispatch_save_key(save_key(KeyCode::PageUp)));
        let state = APP_STATE.state();
        let app = state.read();
        let SessionMode::SaveSession { name, cursor } =
            &app.active().unwrap().ui.mode
        else {
            panic!("a non-editing key must not close the prompt");
        };
        // The typed char was inserted, then deleted again; `Left` moved
        // the caret inside the pre-filled title.
        assert_eq!(name, &title);
        assert_eq!(*cursor, title.chars().count() - 1);
    }

    #[test]
    fn dispatch_save_key_esc_cancels_the_prompt() {
        let mut app = dir_app_state();
        app.active_mut().unwrap().ui.mode = SessionMode::SaveSession {
            name: "left vs right".into(),
            cursor: 13,
        };
        APP_STATE.set(app);
        assert!(dispatch_save_key(save_key(KeyCode::Esc)));
        assert!(matches!(
            APP_STATE.state().read().active().unwrap().ui.mode,
            SessionMode::Normal
        ));
        // With the prompt closed, keys fall through to lower layers.
        assert!(!dispatch_save_key(save_key(KeyCode::Char('x'))));
    }

    /// A press with no modifiers, for the welcome screen and the
    /// new-comparison prompt.
    fn new_session_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    /// Wait until the new-session task settled: either a session was
    /// added or an error was reported.
    async fn wait_for_new_session_outcome() {
        for _ in 0..500 {
            let state = APP_STATE.state();
            let app = state.read();
            if !app.sessions.is_empty() || app.error_message.is_some() {
                return;
            }
            drop(app);
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        panic!("the new-session task did not finish in time");
    }

    #[test]
    fn dispatch_welcome_key_opens_the_prompt_on_n_only() {
        APP_STATE.set(AppState::new());
        // Any other key stays unclaimed, so the shell's global bindings
        // keep working.
        assert!(!dispatch_welcome_key(new_session_key(KeyCode::Char('q'))));
        assert!(APP_STATE.state().read().new_session.is_none());
        // `n` opens the app-level prompt.
        assert!(dispatch_welcome_key(new_session_key(KeyCode::Char('n'))));
        assert!(APP_STATE.state().read().new_session.is_some());
    }

    #[test]
    fn open_new_session_drops_an_open_session_modal() {
        // The prompt never coexists with a session modal (mirroring the
        // session browser's open path).
        let mut app = dir_app_state();
        app.active_mut().unwrap().ui.mode = SessionMode::Settings;
        APP_STATE.set(app);
        open_new_session();
        let state = APP_STATE.state();
        let app = state.read();
        assert!(matches!(app.active().unwrap().ui.mode, SessionMode::Normal));
        assert!(app.new_session.is_some());
    }

    #[test]
    fn dispatch_new_session_key_edits_switches_focus_and_cancels() {
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft::default());
        APP_STATE.set(app);
        // Editing keys land in the focused (left) buffer.
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Char(
            'a'
        ))));
        // Two Tabs cross the left picker to the right buffer; the left
        // buffer is kept.
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Tab)));
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Tab)));
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Char(
            'b'
        ))));
        {
            let state = APP_STATE.state();
            let app = state.read();
            let draft = app.new_session.as_ref().unwrap();
            assert_eq!(draft.left, "a");
            assert_eq!(draft.right, "b");
            assert_eq!(draft.focus, NewSessionFocus::Right);
        }
        // Esc closes the prompt.
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Esc)));
        assert!(APP_STATE.state().read().new_session.is_none());
        // With the prompt closed, keys are unclaimed.
        assert!(!dispatch_new_session_key(new_session_key(KeyCode::Char(
            'x'
        ))));
    }

    #[test]
    fn dispatch_new_session_key_cycles_the_focused_picker() {
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            available_profiles: vec!["alpha".into(), "beta".into()],
            focus: NewSessionFocus::LeftProfile,
            ..Default::default()
        });
        APP_STATE.set(app);
        // On a picker row the arrows cycle the choice instead of moving
        // the cursor, and they claim the key.
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Right)));
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Right)));
        {
            let state = APP_STATE.state();
            let app = state.read();
            let draft = app.new_session.as_ref().unwrap();
            assert_eq!(draft.left_profile.as_deref(), Some("beta"));
            assert!(draft.left.is_empty(), "a cycle must not edit a buffer");
        }
        // Backward cycles back; Tab leaves the picker alone.
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Left)));
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Tab)));
        let state = APP_STATE.state();
        let app = state.read();
        let draft = app.new_session.as_ref().unwrap();
        assert_eq!(draft.left_profile.as_deref(), Some("alpha"));
        assert_eq!(draft.focus, NewSessionFocus::Right);
    }

    #[test]
    fn arrows_edit_the_buffers_while_a_buffer_is_focused() {
        // The arrows only belong to the pickers: on a text row a focused
        // buffer keeps its cursor-movement keys.
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: "abc".into(),
            left_cursor: 3,
            available_profiles: vec!["alpha".into()],
            ..Default::default()
        });
        APP_STATE.set(app);
        assert!(dispatch_new_session_key(new_session_key(KeyCode::Left)));
        let state = APP_STATE.state();
        let app = state.read();
        let draft = app.new_session.as_ref().unwrap();
        assert_eq!(draft.left_cursor, 2, "the cursor should have moved");
        assert_eq!(draft.left_profile, None, "the picker must stay Auto");
    }

    #[test]
    fn submit_new_session_rejects_empty_sides() {
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft::default());
        APP_STATE.set(app);
        submit_new_session();
        let state = APP_STATE.state();
        let app = state.read();
        // The error surfaces and the prompt stays open for a correction.
        assert_eq!(
            app.error_message.as_deref(),
            Some("A comparison needs a path or URL on both sides.")
        );
        assert!(app.new_session.is_some());
        assert!(!app.new_session.as_ref().unwrap().resolving);
    }

    #[tokio::test]
    async fn submit_new_session_opens_a_dir_session_for_two_directories() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: left.to_str().unwrap().to_string(),
            right: right.to_str().unwrap().to_string(),
            ..Default::default()
        });
        APP_STATE.set(app);
        submit_new_session();
        wait_for_new_session_outcome().await;
        let state = APP_STATE.state();
        let app = state.read();
        // On success the prompt closes and a dir session is added, with
        // canonicalized local paths just like the startup path.
        assert!(app.error_message.is_none(), "{:?}", app.error_message);
        assert!(app.new_session.is_none());
        assert_eq!(app.sessions.len(), 1);
        let session = &app.sessions[0];
        assert!(session.content.is_dir());
        assert_eq!(
            session.core.left.path(),
            left.canonicalize().unwrap().as_path()
        );
        assert_eq!(
            session.core.right.path(),
            right.canonicalize().unwrap().as_path()
        );
    }

    #[tokio::test]
    async fn submit_new_session_opens_local_sides_with_a_stale_profile() {
        // A picked profile never blocks local sides: resolution ignores
        // the choice (and the store) for paths, so the session opens.
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: left.to_str().unwrap().to_string(),
            right: right.to_str().unwrap().to_string(),
            left_profile: Some("alpha".into()),
            right_profile: Some("beta".into()),
            available_profiles: vec!["alpha".into(), "beta".into()],
            ..Default::default()
        });
        APP_STATE.set(app);
        submit_new_session();
        wait_for_new_session_outcome().await;
        let state = APP_STATE.state();
        let app = state.read();
        assert!(app.error_message.is_none(), "{:?}", app.error_message);
        assert!(app.new_session.is_none());
        assert_eq!(app.sessions.len(), 1);
        let session = &app.sessions[0];
        // The endpoints stayed local and carry no profile.
        assert!(session.core.left.is_local());
        assert!(session.core.right.is_local());
        assert_eq!(session.core.left.profile_id(), None);
        assert_eq!(session.core.right.profile_id(), None);
    }

    #[tokio::test]
    async fn submit_new_session_opens_a_text_session_for_two_files() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("a.txt");
        let right = dir.path().join("b.txt");
        fs_err::write(&left, "alpha\n").unwrap();
        fs_err::write(&right, "beta\n").unwrap();
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: left.to_str().unwrap().to_string(),
            right: right.to_str().unwrap().to_string(),
            ..Default::default()
        });
        APP_STATE.set(app);
        submit_new_session();
        wait_for_new_session_outcome().await;
        let state = APP_STATE.state();
        let app = state.read();
        assert!(app.error_message.is_none(), "{:?}", app.error_message);
        assert!(app.new_session.is_none());
        assert_eq!(app.sessions.len(), 1);
        // A file pair opens the text-diff view, as Enter on a file row
        // does.
        assert!(app.sessions[0].content.is_text());
    }

    #[tokio::test]
    async fn submit_new_session_reports_a_mixed_pair_and_keeps_the_prompt() {
        let dir = tempfile::tempdir().unwrap();
        let subdir = dir.path().join("sub");
        let file = dir.path().join("file.txt");
        fs_err::create_dir_all(&subdir).unwrap();
        fs_err::write(&file, "x").unwrap();
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: subdir.to_str().unwrap().to_string(),
            right: file.to_str().unwrap().to_string(),
            ..Default::default()
        });
        APP_STATE.set(app);
        submit_new_session();
        wait_for_new_session_outcome().await;
        let state = APP_STATE.state();
        let app = state.read();
        let err = app
            .error_message
            .as_ref()
            .expect("a mixed pair must report");
        assert!(err.contains("Cannot open comparison"), "{err}");
        assert!(err.contains("Both paths must be directories"), "{err}");
        assert!(app.sessions.is_empty());
        // The prompt stays open for a correction, ready for a retry.
        let draft = app.new_session.as_ref().expect("the prompt must stay");
        assert!(!draft.resolving);
    }

    #[tokio::test]
    async fn submit_new_session_reports_a_missing_path() {
        let dir = tempfile::tempdir().unwrap();
        let right = dir.path().join("right");
        fs_err::create_dir_all(&right).unwrap();
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: "/definitely-not-here".to_string(),
            right: right.to_str().unwrap().to_string(),
            ..Default::default()
        });
        APP_STATE.set(app);
        submit_new_session();
        wait_for_new_session_outcome().await;
        let state = APP_STATE.state();
        let app = state.read();
        let err = app
            .error_message
            .as_ref()
            .expect("a missing path must report");
        assert!(
            err.contains("definitely-not-here"),
            "the error must name the offending path: {err}"
        );
        assert!(app.sessions.is_empty());
        assert!(app.new_session.is_some());
    }

    #[tokio::test]
    async fn submit_new_session_ignores_a_press_while_resolving() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft {
            left: left.to_str().unwrap().to_string(),
            right: right.to_str().unwrap().to_string(),
            // A resolution is already in flight.
            resolving: true,
            ..Default::default()
        });
        APP_STATE.set(app);
        submit_new_session();
        // The second press must not spawn anything: give a buggy spawn
        // time to finish and assert no session nor error appeared.
        for _ in 0..20 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            let state = APP_STATE.state();
            let app = state.read();
            assert!(app.sessions.is_empty());
            assert!(app.error_message.is_none());
            assert!(app.new_session.as_ref().unwrap().resolving);
        }
    }

    #[tokio::test]
    async fn resolve_new_session_pair_validates_the_pair_kind() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left");
        let right = dir.path().join("right");
        fs_err::create_dir_all(&left).unwrap();
        fs_err::create_dir_all(&right).unwrap();
        // Two directories: a dir session, with canonicalized paths. The
        // `None` profiles keep the resolver's auto-matching.
        let (l, r, is_dir) = resolve_new_session_pair(
            left.to_str().unwrap(),
            None,
            right.to_str().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert!(is_dir);
        assert_eq!(l.path(), left.canonicalize().unwrap().as_path());
        assert_eq!(r.path(), right.canonicalize().unwrap().as_path());

        // Two files: a text session.
        let a = dir.path().join("a.txt");
        let b = dir.path().join("b.txt");
        fs_err::write(&a, "a").unwrap();
        fs_err::write(&b, "b").unwrap();
        let (_, _, is_dir) = resolve_new_session_pair(
            a.to_str().unwrap(),
            None,
            b.to_str().unwrap(),
            None,
        )
        .await
        .unwrap();
        assert!(!is_dir);

        // A mixed pair is rejected.
        let err = resolve_new_session_pair(
            left.to_str().unwrap(),
            None,
            a.to_str().unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert!(matches!(err, TuiError::InvalidPair));
    }

    #[tokio::test]
    async fn resolve_new_session_pair_rejects_bad_arguments() {
        let dir = tempfile::tempdir().unwrap();
        let right = dir.path().join("right");
        fs_err::create_dir_all(&right).unwrap();

        // A missing path is named in the error.
        let err = resolve_new_session_pair(
            "/definitely-not-here",
            None,
            right.to_str().unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("definitely-not-here"),
            "the error must name the offending path: {err}"
        );

        // An unsupported scheme is named in the error.
        let err = resolve_new_session_pair(
            "gopher://host.example/pub",
            None,
            right.to_str().unwrap(),
            None,
        )
        .await
        .unwrap_err();
        assert!(
            err.to_string().contains("unsupported URL scheme"),
            "the error must name the offending scheme: {err}"
        );
    }

    #[test]
    fn paste_fills_the_new_session_prompt_focused_buffer() {
        let mut app = AppState::new();
        app.new_session = Some(NewSessionDraft::default());
        APP_STATE.set(app);
        // The prompt is app-level, so a paste reaches it on the welcome
        // screen where no session exists.
        assert!(paste_into_mode("/pasted/path"));
        {
            let state = APP_STATE.state();
            let app = state.read();
            let draft = app.new_session.as_ref().unwrap();
            assert_eq!(draft.left, "/pasted/path");
            assert_eq!(draft.left_cursor, "/pasted/path".chars().count());
        }
        // Tabbing across the left picker to the right buffer moves the
        // next paste there; on the picker row itself a paste is refused
        // (the choice cycles with the arrows, it is not typed).
        dispatch_new_session_key(new_session_key(KeyCode::Tab));
        assert!(
            !paste_into_mode("ftp://host/pub"),
            "a paste cannot choose a profile"
        );
        {
            let state = APP_STATE.state();
            let app = state.read();
            let draft = app.new_session.as_ref().unwrap();
            assert_eq!(draft.left, "/pasted/path", "the paste must not land");
        }
        dispatch_new_session_key(new_session_key(KeyCode::Tab));
        assert!(paste_into_mode("ftp://host/pub"));
        let state = APP_STATE.state();
        let app = state.read();
        let draft = app.new_session.as_ref().unwrap();
        assert_eq!(draft.left, "/pasted/path");
        assert_eq!(draft.right, "ftp://host/pub");
    }

    #[test]
    fn save_conflict_opens_the_overwrite_prompt() {
        let mut app = dir_app_state();
        let id = app.active().unwrap().core.id;
        apply_save_outcome(
            &mut app,
            id,
            SaveOutcome::Conflict {
                name: "demo".into(),
            },
        );
        assert!(
            matches!(&app.active().unwrap().ui.mode,
                SessionMode::SaveOverwrite { name } if name == "demo"),
            "a clash must open the prompt",
        );
        // A successful save of another task never closes the prompt.
        apply_save_outcome(&mut app, id, SaveOutcome::Saved);
        assert!(matches!(
            app.active().unwrap().ui.mode,
            SessionMode::SaveOverwrite { .. }
        ));
        // A successful save leaves `Normal` untouched.
        let mut fresh = dir_app_state();
        let fresh_id = fresh.active().unwrap().core.id;
        apply_save_outcome(&mut fresh, fresh_id, SaveOutcome::Saved);
        assert!(matches!(
            fresh.active().unwrap().ui.mode,
            SessionMode::Normal
        ));
    }

    #[test]
    fn save_conflict_does_not_stomp_another_mode() {
        // A mode the user entered while the save task was running must
        // survive the clash (mirroring the sync-plan guard).
        let mut app = dir_app_state();
        let id = app.active().unwrap().core.id;
        app.active_mut().unwrap().ui.mode = SessionMode::Settings;
        apply_save_outcome(
            &mut app,
            id,
            SaveOutcome::Conflict {
                name: "demo".into(),
            },
        );
        assert!(matches!(
            app.active().unwrap().ui.mode,
            SessionMode::Settings
        ));
    }

    #[test]
    fn change_save_name_returns_to_the_focused_input() {
        let mut app = dir_app_state();
        app.active_mut().unwrap().ui.mode = SessionMode::SaveOverwrite {
            name: "left vs right".into(),
        };
        APP_STATE.set(app);
        change_save_name();
        let state = APP_STATE.state();
        let app = state.read();
        // The clashed name is back in the editable buffer, caret at the
        // end, ready for a distinguishing suffix.
        assert!(
            matches!(&app.active().unwrap().ui.mode,
                SessionMode::SaveSession { name, cursor }
                    if name == "left vs right" && *cursor == 13),
            "got {:?}",
            app.active().unwrap().ui.mode,
        );
    }

    #[test]
    fn overwrite_prompt_guards_are_inert_without_the_mode() {
        // `confirm_overwrite` must not dispatch a save when no prompt is
        // open (a stray dispatch here would also panic spawning its
        // task), and the overwrite key dispatcher must not claim keys.
        APP_STATE.set(dir_app_state());
        confirm_overwrite();
        assert!(!dispatch_save_overwrite_key(save_key(KeyCode::Char('y'))));
        assert!(matches!(
            APP_STATE.state().read().active().unwrap().ui.mode,
            SessionMode::Normal
        ));
    }

    #[test]
    fn close_active_tab_is_inert_without_a_session() {
        APP_STATE.set(AppState::new());
        // The welcome screen has nothing to close; the shell must not
        // interpret the no-op as "the last tab closed" and quit.
        assert!(!close_active_tab());
        assert!(APP_STATE.state().read().sessions.is_empty());
    }

    #[tokio::test]
    async fn load_saved_session_closes_the_browser() {
        let mut app = AppState::new();
        app.session_browser = Some(vec!["gone".into()]);
        APP_STATE.set(app);
        // The name has no backing file, so the spawned load task fails on
        // its own; the browser still closes synchronously.
        load_saved_session("phase4-missing-session".into());
        assert_eq!(APP_STATE.state().read().session_browser, None);
        // With the browser closed, a stray select is inert.
        load_saved_session("phase4-missing-session".into());
        assert_eq!(APP_STATE.state().read().session_browser, None);
    }

    #[test]
    fn pick_menu_item_confirms_the_clicked_row() {
        APP_STATE.set(dir_app_state());
        open_menu(menu_index("Session"));
        // A row the dropdown does not have changes neither the highlight
        // nor the open state.
        let rows = menu::menu_at(menu_index("Session")).unwrap().entries.len();
        assert_eq!(pick_menu_item(rows), MenuOutcome::Handled);
        assert_eq!(APP_STATE.state().read().menu.unwrap().item, 0);
        // The quit row is reported to the caller, and the dropdown closes.
        let quit = menu::menu_at(menu_index("Session"))
            .unwrap()
            .entries
            .iter()
            .position(|e| e.cmd() == Some(Cmd::Quit))
            .unwrap();
        assert_eq!(pick_menu_item(quit), MenuOutcome::Quit);
        assert_eq!(APP_STATE.state().read().menu, None);
        // Without an open menu the click is inert.
        assert_eq!(pick_menu_item(0), MenuOutcome::Handled);
    }

    /// A profile state backed by a temp-file store with a known master
    /// key; the temp dir must outlive the state's renders and saves.
    fn profiles_state() -> (tempfile::TempDir, ProfilesState) {
        let dir = tempfile::tempdir().unwrap();
        let manager = ProfileManager::new_with_key(
            dir.path().join("profiles.toml"),
            vec![0xaau8; 32],
        );
        let state = ProfilesState::new(manager).unwrap();
        (dir, state)
    }

    /// A stored profile with the given id and FTP host.
    fn ftp_profile(id: &str, host: &str) -> cocomo_lib::PlainProfile {
        let mut profile =
            cocomo_lib::Profile::new(id, cocomo_lib::ProviderType::Ftp);
        profile.set_setting("host".to_string(), host.to_string());
        profile
    }

    fn profiles_key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn profiles_key_ctrl(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::CONTROL)
    }

    #[test]
    fn dispatch_profiles_key_closes_the_modal_on_esc() {
        let (_dir, state) = profiles_state();
        let mut app = AppState::new();
        app.profiles = Some(state);
        APP_STATE.set(app);
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Esc)));
        assert!(APP_STATE.state().read().profiles.is_none());
        // With the modal closed, no key is claimed.
        assert!(!dispatch_profiles_key(profiles_key(KeyCode::Esc)));
    }

    #[test]
    fn dispatch_profiles_list_moves_and_opens_the_editor() {
        let (dir, manager_seed) = {
            let dir = tempfile::tempdir().unwrap();
            let manager = ProfileManager::new_with_key(
                dir.path().join("profiles.toml"),
                vec![0xaau8; 32],
            );
            manager.add(ftp_profile("dev", "dev.example.com")).unwrap();
            manager
                .add(ftp_profile("prod", "prod.example.com"))
                .unwrap();
            (dir, manager)
        };
        let mut app = AppState::new();
        app.profiles = Some(ProfilesState::new(manager_seed).unwrap());
        APP_STATE.set(app);
        // `j` moves the selection down and `k` back up.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('j'))));
        let guard = APP_STATE.state();
        assert_eq!(guard.read().profiles.as_ref().unwrap().selected, 1);
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('k'))));
        let guard = APP_STATE.state();
        assert_eq!(guard.read().profiles.as_ref().unwrap().selected, 0);
        // `Enter` opens the editor over the stored profile: the id is
        // known and immutable, and the host came along decrypted.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Enter)));
        let guard = APP_STATE.state();
        let app = guard.read();
        let profiles = app.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::Editor);
        let draft = profiles.editor.as_ref().unwrap();
        assert_eq!(draft.id, "dev");
        assert!(draft.existing);
        let host = draft.fields.iter().find(|f| f.key == "host").unwrap();
        assert_eq!(host.value, "dev.example.com");
        drop(app);
        // `Esc` backs out to the list; the modal itself stays open.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Esc)));
        let guard = APP_STATE.state();
        let read = guard.read();
        let profiles = read.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::List);
        assert!(profiles.editor.is_none());
        drop(read);
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Esc)));
        assert!(APP_STATE.state().read().profiles.is_none());
        drop(dir);
    }

    #[test]
    fn dispatch_profiles_editor_types_cycles_and_saves() {
        let (dir, state) = profiles_state();
        let mut app = AppState::new();
        app.profiles = Some(state);
        APP_STATE.set(app);
        // `n` opens a blank editor on the first provider kind.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('n'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let draft = read.profiles.as_ref().unwrap().editor.as_ref().unwrap();
        assert!(!draft.existing);
        assert_eq!(draft.provider_type, cocomo_lib::profile::KINDS[0]);
        drop(read);
        // Characters edit the focused id buffer; on the editor page they
        // win over the list's keymap.
        for c in "dev".chars() {
            assert!(dispatch_profiles_key(profiles_key(KeyCode::Char(c))));
        }
        // `Tab` focuses the provider row, where the arrows cycle the
        // kind and rebuild the field rows.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Tab)));
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Right)));
        let guard = APP_STATE.state();
        let read = guard.read();
        let draft = read.profiles.as_ref().unwrap().editor.as_ref().unwrap();
        assert_eq!(draft.provider_type, cocomo_lib::profile::KINDS[1]);
        assert!(!draft.fields.is_empty());
        drop(read);
        // `Ctrl+s` writes the new profile and returns to the list.
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('s'))));
        let guard = APP_STATE.state();
        let profiles = guard.read().profiles.clone().unwrap();
        assert_eq!(profiles.page, ProfilesPage::List);
        assert!(profiles.editor.is_none());
        assert_eq!(profiles.profiles.len(), 1);
        assert_eq!(profiles.profiles[0].id, "dev");
        drop(dir);
    }

    #[test]
    fn dispatch_profiles_editor_keeps_the_draft_when_saving_fails() {
        let (_dir, state) = profiles_state();
        let mut app = AppState::new();
        app.profiles = Some(state);
        APP_STATE.set(app);
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('n'))));
        // A new profile without an id cannot be stored: the editor
        // stays open and the draft stays editable.
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('s'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let profiles = read.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::Editor);
        assert!(profiles.editor.is_some());
        assert!(profiles.error.is_some());
    }

    #[test]
    fn dispatch_profiles_editor_adds_and_removes_secret_rows() {
        let (_dir, state) = profiles_state();
        let mut app = AppState::new();
        app.profiles = Some(state);
        APP_STATE.set(app);
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('n'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let draft = read.profiles.as_ref().unwrap().editor.as_ref().unwrap();
        // The first kind (FTP) seeds its suggested `password` row.
        assert_eq!(draft.secrets.len(), 1);
        assert_eq!(draft.secrets[0].name, "password");
        drop(read);
        // `Ctrl+a` appends a blank row with its name focused ...
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('a'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let draft = read.profiles.as_ref().unwrap().editor.as_ref().unwrap();
        assert_eq!(draft.secrets.len(), 2);
        assert_eq!(draft.secrets[1].name, "");
        assert_eq!(draft.focus, ProfileEditorFocus::SecretName(1));
        drop(read);
        // ... and `Ctrl+x` removes the focused row again.
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('x'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let draft = read.profiles.as_ref().unwrap().editor.as_ref().unwrap();
        assert_eq!(draft.secrets.len(), 1);
        assert_eq!(draft.secrets[0].name, "password");
    }

    #[test]
    fn dispatch_profiles_editor_saves_named_secrets() {
        let (_dir, state) = profiles_state();
        let mut app = AppState::new();
        app.profiles = Some(state);
        APP_STATE.set(app);
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('n'))));
        for c in "dev".chars() {
            assert!(dispatch_profiles_key(profiles_key(KeyCode::Char(c))));
        }
        // `Ctrl+a` focuses the new row's name; type a name, `Tab` to
        // its value row, type the secret, and save.
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('a'))));
        for c in "token".chars() {
            assert!(dispatch_profiles_key(profiles_key(KeyCode::Char(c))));
        }
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Tab)));
        for c in "tok3n".chars() {
            assert!(dispatch_profiles_key(profiles_key(KeyCode::Char(c))));
        }
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('s'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let profiles = read.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::List);
        let stored = profiles.manager.get_decrypted("dev").unwrap();
        assert_eq!(stored.secrets.get("token").unwrap(), "tok3n");
        // The untouched, empty seeded row is not stored.
        assert!(!stored.secrets.contains_key("password"));
        assert_eq!(stored.secrets.len(), 1);
    }

    #[test]
    fn dispatch_profiles_editor_rejects_duplicate_secret_names() {
        let (_dir, state) = profiles_state();
        let mut app = AppState::new();
        app.profiles = Some(state);
        APP_STATE.set(app);
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('n'))));
        for c in "dev".chars() {
            assert!(dispatch_profiles_key(profiles_key(KeyCode::Char(c))));
        }
        // A second row typed to the seeded name duplicates it: the
        // save is refused, the editor stays open, and the error names
        // the secret without echoing a value.
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('a'))));
        for c in "password".chars() {
            assert!(dispatch_profiles_key(profiles_key(KeyCode::Char(c))));
        }
        assert!(dispatch_profiles_key(profiles_key_ctrl(KeyCode::Char('s'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let profiles = read.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::Editor);
        assert!(profiles.editor.is_some());
        assert_eq!(
            profiles.error.as_deref(),
            Some("Duplicate secret name `password`.")
        );
        assert!(profiles.manager.list().unwrap().is_empty());
    }

    #[test]
    fn dispatch_profiles_delete_confirms_and_removes() {
        let dir = tempfile::tempdir().unwrap();
        let manager = ProfileManager::new_with_key(
            dir.path().join("profiles.toml"),
            vec![0xaau8; 32],
        );
        manager.add(ftp_profile("dev", "dev.example.com")).unwrap();
        let mut app = AppState::new();
        app.profiles = Some(ProfilesState::new(manager).unwrap());
        APP_STATE.set(app);
        // `x` arms the confirmation naming the selected profile.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('x'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let profiles = read.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::ConfirmDelete);
        assert_eq!(profiles.pending_delete.as_deref(), Some("dev"));
        drop(read);
        // A foreign key claims itself without answering.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('j'))));
        assert!(
            APP_STATE
                .state()
                .read()
                .profiles
                .as_ref()
                .unwrap()
                .pending_delete
                .is_some()
        );
        // `n` cancels and returns to the list.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('n'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let profiles = read.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::List);
        assert!(profiles.pending_delete.is_none());
        assert_eq!(profiles.profiles.len(), 1);
        drop(read);
        // `y` deletes and reloads the list.
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('x'))));
        assert!(dispatch_profiles_key(profiles_key(KeyCode::Char('y'))));
        let guard = APP_STATE.state();
        let read = guard.read();
        let profiles = read.profiles.as_ref().unwrap();
        assert_eq!(profiles.page, ProfilesPage::List);
        assert!(profiles.profiles.is_empty());
        drop(read);
        assert!(
            APP_STATE
                .state()
                .read()
                .profiles
                .as_ref()
                .unwrap()
                .manager
                .list()
                .unwrap()
                .is_empty()
        );
    }
}
