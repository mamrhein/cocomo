// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Command-line argument definitions and startup policy.
//!
//! [`Cli`] parses the arguments; [`Cli::pending_startup`] turns them into
//! a [`PendingStartup`] decision without resolving anything, so the first
//! window can open immediately. The window resolves the arguments through
//! [`resolve_startup`] — parse each side as a path or URL, resolve it to
//! an [`Endpoint`], and validate the pair — bounded by
//! [`DEFAULT_STARTUP_TIMEOUT`].
//!
//! Zero, one, or two paths are accepted: none opens the welcome screen,
//! one opens the view matching the node type with only the left side set,
//! and two open the pair in that view.
//!
//! Unlike the TUI, the GUI does not run the initial comparison eagerly:
//! the folder-compare view loads its comparison asynchronously and
//! surfaces failures in the UI (see [`crate::state::AppState`]), which
//! is the GUI equivalent of the TUI's startup comparison failures.
//! Argument-level problems (unresolvable endpoints, wrong types) are
//! reported inside the window that is already open — a log entry plus an
//! alert dialog — instead of ending the run before any window exists;
//! the window stays on its Home tab so the user can pick sessions from it.
//!
//! Remote endpoints resolve through the shared `cocomo-lib` resolver
//! (profile store, environment, then keychain). The startup resolution
//! runs with a [`NullPrompter`]: whatever the profile store, the
//! environment, and the keychain do not supply must come from a profile
//! given with `--profile`, because a GUI launch must never block on a
//! terminal prompt. Once the window is up, runtime opens use the
//! dialog-backed [`crate::credentials::DialogPrompter`].

use std::time::Duration;

use anyhow::Result;
use clap::Parser;
use cocomo_lib::{
    ConfigPaths, Endpoint, LocalEndpoints, Metadata, NodeFileSystem,
    NullPrompter, Url, resolve_provider_with_paths,
};

/// How long one startup side may take to resolve and answer its first
/// metadata request before the run gives up on it.
pub(crate) const DEFAULT_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// cocomo — COmpare, COpy & MOve directories and files.
#[derive(Parser, Debug)]
#[command(name = "cocomo-gui", version, about)]
pub(crate) struct Cli {
    /// Left directory or file path or URL (e.g. `ftp://host/pub/src`). A
    /// single path opens the matching view with an empty right side.
    pub left: Option<String>,

    /// Right directory or file path or URL (e.g. `ftp://host/pub/src`).
    pub right: Option<String>,

    /// Compare file content (using hashing).
    #[arg(short = 'c', long, default_value_t = false)]
    pub content: bool,

    /// Profile id to authenticate the addressed provider(s) with.
    #[arg(short = 'P', long)]
    pub profile: Option<String>,
}

/// The startup decision before any endpoint was resolved.
///
/// Splitting the decision from [`resolve_startup`] lets the window open
/// while the arguments are still raw: resolving a remote endpoint can
/// take arbitrarily long (or never return), and a GUI launch must not
/// hang before it shows anything.
pub(crate) enum PendingStartup {
    /// No paths were given: start with the Home tab, the start screen
    /// for launching new sessions and reopening saved ones.
    Welcome,

    /// Paths were given: open the window first, then resolve the
    /// endpoints inside it. Boxed to keep the enum small.
    Session(Box<PendingStartupSession>),
}

/// The startup arguments of a [`PendingStartup::Session`], still
/// unresolved.
///
/// Every field is owned and `Send`, so the resolution can move into a
/// background task without borrowing the parsed [`Cli`].
pub(crate) struct PendingStartupSession {
    /// Left path or URL exactly as it was given on the command line.
    pub left: String,
    /// Right path or URL exactly as it was given; `None` when only one
    /// path was given, leaving the right side of the view empty for the
    /// user to fill in.
    pub right: Option<String>,
    /// Profile id to authenticate the addressed provider(s) with.
    pub profile: Option<String>,
    /// Whether to compare file content (hashing) instead of using
    /// metadata only.
    pub content: bool,
}

/// The session a run starts with: the view's sides and compare mode.
///
/// The comparison itself runs asynchronously once the tab is rendered.
pub(crate) struct StartupSession {
    /// Left-side endpoint.
    pub left: Endpoint,
    /// Right-side endpoint; `None` when only one path was given, leaving
    /// the right side of the view empty for the user to fill in.
    pub right: Option<Endpoint>,
    /// Whether the given nodes are directories: `true` opens the
    /// folder-compare view, `false` the file view the left file's format
    /// maps to.
    pub is_dir: bool,
    /// Whether to compare file content (hashing) instead of using
    /// metadata only.
    pub content: bool,
}

/// Resolve one startup argument into an [`Endpoint`].
///
/// Local paths are canonicalized so the session shows absolute paths and
/// symlinks are followed; remote URLs resolve their provider through the
/// shared resolver chain at the configured `paths`, authenticated with
/// `profile_id` if given. A [`NullPrompter`] backs the resolution: the
/// GUI must never block on a terminal prompt.
async fn resolve_startup_side(
    arg: &str,
    profile_id: Option<&str>,
    local: &LocalEndpoints,
    paths: &ConfigPaths,
) -> Result<Endpoint> {
    let url = Url::parse(arg)?;
    if url.scheme == Url::LOCAL_SCHEME {
        let path = fs_err::tokio::canonicalize(&url.path).await?;
        return Ok(local.endpoint(path));
    }
    let resolved = resolve_provider_with_paths(
        &url,
        local,
        profile_id,
        &NullPrompter,
        paths,
    )
    .await?;
    Ok(Endpoint::new(resolved.fs, url))
}

/// Resolve one startup argument and stat it, giving up after `timeout`.
///
/// Resolving and statting share a single budget: both are needed to pick
/// the view to open, and neither is useful without the other. An
/// unreachable endpoint is named in the error, because the launch reports
/// it in the UI instead of exiting.
async fn resolve_startup_side_bounded(
    arg: &str,
    profile_id: Option<&str>,
    timeout: Duration,
    local: &LocalEndpoints,
    paths: &ConfigPaths,
) -> Result<(Endpoint, Metadata)> {
    let resolve = async {
        let endpoint =
            resolve_startup_side(arg, profile_id, local, paths).await?;
        let meta = endpoint.fs().metadata_path(endpoint.path()).await?;
        Ok((endpoint, meta))
    };
    match tokio::time::timeout(timeout, resolve).await {
        Ok(result) => result,
        Err(_elapsed) => Err(anyhow::anyhow!(
            "Resolving {arg} timed out: the endpoint did not answer within \
             {timeout:?}."
        )),
    }
}

/// Resolve the arguments of a [`PendingStartup::Session`] into the session
/// the run starts with.
///
/// Must be called with a tokio runtime entered. Each side gets at most
/// `timeout` for its resolve-and-stat round trip, so an unreachable
/// endpoint fails the launch with a named timeout instead of hanging it.
/// Remote endpoints open the profile store and config from `paths`.
/// Argument-level problems (an unparsable URL, an endpoint that cannot be
/// resolved, a mixed directory/file pair) are returned as errors.
pub(crate) async fn resolve_startup(
    session: PendingStartupSession,
    timeout: Duration,
    paths: ConfigPaths,
) -> Result<StartupSession> {
    let PendingStartupSession {
        left,
        right,
        profile,
        content,
    } = session;
    let profile = profile.as_deref();
    let local = LocalEndpoints::new();

    let (left, left_meta) =
        resolve_startup_side_bounded(&left, profile, timeout, &local, &paths)
            .await?;

    // One path: the view opens with only the left side set.
    let Some(right) = right.as_deref() else {
        return Ok(StartupSession {
            left,
            right: None,
            is_dir: left_meta.is_dir,
            content,
        });
    };

    let (right, right_meta) =
        resolve_startup_side_bounded(right, profile, timeout, &local, &paths)
            .await?;

    // Validate that both endpoints exist and are of the same type.
    let same_kind = (left_meta.is_dir && right_meta.is_dir)
        || (left_meta.is_file() && right_meta.is_file());
    if !same_kind {
        return Err(anyhow::anyhow!(
            "Both paths must be directories, or both must be files."
        ));
    }

    Ok(StartupSession {
        left,
        right: Some(right),
        is_dir: left_meta.is_dir,
        content,
    })
}

impl Cli {
    /// Take the startup decision without resolving anything yet: the raw
    /// arguments become a [`PendingStartup`] that can be carried into the
    /// window and resolved there.
    pub(crate) fn pending_startup(&self) -> PendingStartup {
        // clap fills the positionals in order, so a missing left means no
        // paths were given at all.
        let Some(left) = self.left.as_deref() else {
            return PendingStartup::Welcome;
        };
        PendingStartup::Session(Box::new(PendingStartupSession {
            left: left.to_owned(),
            right: self.right.clone(),
            profile: self.profile.clone(),
            content: self.content,
        }))
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use cocomo_lib::{Profile, ProfileStore, ProviderType};

    use super::*;

    /// Resolution budget for the tests: long enough for the local
    /// round trips they perform, short enough that a genuinely stalled
    /// endpoint fails fast.
    const TEST_TIMEOUT: Duration = Duration::from_secs(5);

    /// Resolve a parsed CLI into the session its arguments describe,
    /// bypassing the production timeout, against temporary config paths
    /// so local-only tests never touch the user's configuration.
    async fn startup_of(cli: &Cli) -> Result<StartupSession> {
        let PendingStartup::Session(session) = cli.pending_startup() else {
            panic!("a CLI without paths must not be resolved");
        };
        let dir = tempfile::tempdir().unwrap();
        let paths = ConfigPaths::from_dir(dir.path());
        resolve_startup(*session, TEST_TIMEOUT, paths).await
    }

    /// Seed a temporary profile store and config with an FTP profile named
    /// `stalled`, so endpoint resolution draws its credentials from the
    /// profile instead of the environment.
    fn seed_stalled_profile(paths: &ConfigPaths, host: &str) {
        fs_err::write(
            paths.config_path(),
            format!("master_key = \"{}\"", "aa".repeat(32)),
        )
        .expect("seed the master key config");
        let key = zeroize::Zeroizing::new(vec![0xaau8; 32]);
        let store = ProfileStore::new(paths.store_path(), key)
            .expect("valid master key");
        let mut profile = Profile::new("stalled", ProviderType::Ftp);
        profile.set_setting("host".into(), host.into());
        profile.set_setting("username".into(), "tester".into());
        profile.secrets.set("password".into(), "secret".into());
        store.add(profile).expect("seed the profile store");
    }

    #[test]
    fn single_path_parses() {
        let cli = Cli::try_parse_from(["cocomo-gui", "/a"]).unwrap();
        assert_eq!(cli.left.as_deref(), Some("/a"));
        assert!(cli.right.is_none());
    }

    #[test]
    fn no_paths_parses() {
        let cli = Cli::try_parse_from(["cocomo-gui"]).unwrap();
        assert!(cli.left.is_none());
        assert!(cli.right.is_none());
        assert!(!cli.content);
        assert!(cli.profile.is_none());
    }

    #[test]
    fn full_pair_parses() {
        let cli =
            Cli::try_parse_from(["cocomo-gui", "/a", "/b", "-c"]).unwrap();
        assert_eq!(cli.left.as_deref(), Some("/a"));
        assert_eq!(cli.right.as_deref(), Some("/b"));
        assert!(cli.content);
    }

    #[test]
    fn url_pair_and_profile_parse() {
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            "ftp://host.example/pub",
            "./mirror",
            "--profile",
            "prod",
        ])
        .unwrap();
        assert_eq!(cli.left.as_deref(), Some("ftp://host.example/pub"));
        assert_eq!(cli.right.as_deref(), Some("./mirror"));
        assert_eq!(cli.profile.as_deref(), Some("prod"));
    }

    #[test]
    fn pending_startup_keeps_the_raw_arguments() {
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            "ftp://host.example/pub",
            "./mirror",
            "-c",
            "--profile",
            "prod",
        ])
        .unwrap();
        let PendingStartup::Session(session) = cli.pending_startup() else {
            panic!("paths must start a session");
        };
        assert_eq!(session.left, "ftp://host.example/pub");
        assert_eq!(session.right.as_deref(), Some("./mirror"));
        assert_eq!(session.profile.as_deref(), Some("prod"));
        assert!(session.content);
    }

    #[test]
    fn pending_startup_without_paths_is_a_welcome() {
        let cli = Cli::try_parse_from(["cocomo-gui"]).unwrap();
        assert!(matches!(cli.pending_startup(), PendingStartup::Welcome));
    }

    /// The pending decision must be able to cross into a background task:
    /// the window resolves it while its own executor keeps running.
    #[test]
    fn pending_startup_is_send() {
        fn assert_send_and_static<T: Send + 'static>() {}
        assert_send_and_static::<PendingStartup>();
        assert_send_and_static::<PendingStartupSession>();
    }

    #[tokio::test]
    async fn two_directories_start_with_a_session() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            left.path().to_str().unwrap(),
            right.path().to_str().unwrap(),
        ])
        .unwrap();
        let session = startup_of(&cli)
            .await
            .expect("a directory pair must start a session");
        assert!(session.is_dir);
        assert!(session.right.is_some());
    }

    #[tokio::test]
    async fn one_directory_leaves_the_right_side_empty() {
        let left = tempfile::tempdir().unwrap();
        let cli =
            Cli::try_parse_from(["cocomo-gui", left.path().to_str().unwrap()])
                .unwrap();
        let session = startup_of(&cli)
            .await
            .expect("a single directory must start a session");
        assert!(session.is_dir);
        assert!(session.right.is_none());
    }

    #[tokio::test]
    async fn one_file_leaves_the_right_side_empty() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("left.txt");
        fs_err::tokio::write(&file, b"a").await.unwrap();
        let cli = Cli::try_parse_from(["cocomo-gui", file.to_str().unwrap()])
            .unwrap();
        let session = startup_of(&cli)
            .await
            .expect("a single file must start a session");
        assert!(!session.is_dir);
        assert!(session.right.is_none());
    }

    #[tokio::test]
    async fn file_url_pair_starts_a_session() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            &format!("file://{}", left.path().display()),
            &format!("file://{}", right.path().display()),
        ])
        .unwrap();
        let session = startup_of(&cli)
            .await
            .expect("a file URL pair must start a session");
        assert!(session.right.is_some());
    }

    #[tokio::test]
    async fn missing_single_path_is_a_startup_error() {
        let cli = Cli::try_parse_from(["cocomo-gui", "/definitely-not-here"])
            .unwrap();
        let Err(err) = startup_of(&cli).await else {
            panic!("a missing path must fail startup");
        };
        assert!(
            err.to_string().contains("definitely-not-here"),
            "error should name the offending path: {err}"
        );
    }

    #[tokio::test]
    async fn missing_path_is_a_startup_error() {
        let right = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            "/definitely-not-here",
            right.path().to_str().unwrap(),
        ])
        .unwrap();
        let Err(err) = startup_of(&cli).await else {
            panic!("a missing path must fail startup");
        };
        assert!(
            err.to_string().contains("definitely-not-here"),
            "error should name the offending path: {err}"
        );
    }

    #[tokio::test]
    async fn unsupported_scheme_is_a_startup_error() {
        let right = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            "gopher://host.example/pub",
            right.path().to_str().unwrap(),
        ])
        .unwrap();
        let Err(err) = startup_of(&cli).await else {
            panic!("an unsupported scheme must fail startup");
        };
        assert!(
            err.to_string().contains("unsupported URL scheme"),
            "error should name the offending scheme: {err}"
        );
    }

    #[tokio::test]
    async fn two_files_start_a_file_session() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        fs_err::tokio::write(&left, b"a").await.unwrap();
        fs_err::tokio::write(&right, b"b").await.unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            left.to_str().unwrap(),
            right.to_str().unwrap(),
        ])
        .unwrap();
        let session = startup_of(&cli)
            .await
            .expect("a file pair must start a session");
        assert!(!session.is_dir);
        assert!(session.right.is_some());
    }

    #[tokio::test]
    async fn mixed_dir_and_file_pair_is_a_startup_error() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("left.txt");
        fs_err::tokio::write(&file, b"a").await.unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            dir.path().to_str().unwrap(),
            file.to_str().unwrap(),
        ])
        .unwrap();
        let Err(err) = startup_of(&cli).await else {
            panic!("a mixed pair must fail startup");
        };
        assert!(
            err.to_string().contains("both must be files"),
            "error should explain the expected types: {err}"
        );
    }

    #[tokio::test]
    async fn stalled_endpoint_times_out() {
        // FTP resolution needs credentials to reach the network stage:
        // without them startup fails on authentication before any I/O,
        // so the unbounded metadata await is never exercised.
        let dir = tempfile::tempdir().unwrap();
        let paths = ConfigPaths::from_dir(dir.path());
        seed_stalled_profile(&paths, "127.0.0.1");

        // A listener that never accepts: the kernel completes the TCP
        // handshake from the backlog, but the server never sends its
        // greeting, so the metadata await stalls.
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let cli = Cli::try_parse_from([
            "cocomo-gui",
            &format!("ftps://127.0.0.1:{port}/pub"),
        ])
        .unwrap();
        let PendingStartup::Session(mut pending) = cli.pending_startup()
        else {
            panic!("an endpoint argument must start a session");
        };
        // The credentials come from the seeded profile, not the env.
        pending.profile = Some("stalled".to_owned());

        // The budget is the one the launch would pass, made small so the
        // test does not wait it out.
        let budget = Duration::from_millis(200);
        // The guard turns a resolution that ignores its budget into a
        // visible test failure: the timeout error must arrive before the
        // guard elapses.
        let guard = Duration::from_secs(5);
        let resolved = tokio::time::timeout(
            guard,
            resolve_startup(*pending, budget, paths),
        )
        .await;
        match resolved {
            Ok(Ok(_)) => {
                panic!("a stalled endpoint must not resolve");
            }
            Ok(Err(err)) => {
                let message = err.to_string();
                assert!(
                    message.contains("timed out"),
                    "error should report the timeout: {message}"
                );
                assert!(
                    message.contains(&format!("127.0.0.1:{port}")),
                    "error should name the stalled endpoint: {message}"
                );
            }
            Err(_elapsed) => {
                panic!("resolution is unbounded: the guard elapsed");
            }
        }
    }
}
