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
//! [`Cli`] parses the arguments; [`Cli::startup`] resolves them into a
//! [`Startup`] decision — parse each side as a path or URL, resolve it to
//! an [`Endpoint`], validate the pair, then run the initial comparison — so
//! [`crate::run`] only has to seed [`APP_STATE`](crate::state::APP_STATE)
//! and enter the loop.
//!
//! Remote endpoints resolve through the shared `cocomo-lib` resolver
//! (profile store, environment, keychain, then a terminal prompt). The
//! prompt is safe at startup because it runs before the alternate screen is
//! entered; once the UI is up, credential entry must come from a profile or
//! the keychain instead. The in-app new-comparison prompt reuses the same
//! resolution (see [`resolve_startup_side`]) with a `NullPrompter`, so it
//! never blocks on a terminal prompt.

use clap::Parser;
use cocomo_lib::{
    Endpoint, LocalEndpoints, NodeFileSystem, ProfileError, Prompter, Url,
    resolve_provider, secrets::TtyPrompter,
};

use crate::{
    controller::compare,
    error::{Result, TuiError},
    state::SessionView,
};

/// cocomo — COmpare, COpy & MOve directories and files.
#[derive(Parser, Debug)]
#[command(name = "cocomo-tui", version, about)]
pub(crate) struct Cli {
    /// Left directory path or URL (e.g. `ftp://host/pub/src`).
    pub left: String,

    /// Right directory path or URL (e.g. `ftp://host/pub/src`).
    pub right: String,

    /// Compare file content (using hashing).
    #[arg(short = 'c', long, default_value_t = false)]
    pub content: bool,

    /// Profile id to authenticate the addressed provider(s) with.
    #[arg(short = 'P', long)]
    pub profile: Option<String>,
}

/// The startup decision derived from the parsed [`Cli`] arguments.
///
/// A missing side never reaches this enum: both sides are required
/// positionals, so clap reports the usage error and exits before the UI is
/// set up.
pub(crate) enum Startup {
    /// The initial comparison succeeded: start with this session. Boxed to
    /// keep the enum small (`SessionView` is a large struct).
    Session(Box<SessionView>),

    /// The paths were valid but the initial comparison failed: start at
    /// the welcome screen and surface the typed error in the UI, instead
    /// of adding a session whose comparison failed.
    ComparisonFailed(TuiError),
}

/// Resolve one side argument into an [`Endpoint`].
///
/// Local paths are canonicalized so the session shows absolute paths and
/// symlinks are followed; remote URLs resolve their provider through the
/// shared resolver chain, authenticated with `profile_id` if given and
/// prompting through `prompter` for whatever the profile store, the
/// environment, and the keychain do not supply.
///
/// The startup path prompts on the terminal (`TtyPrompter`); the in-app
/// new-comparison prompt passes a `NullPrompter`, because once the UI is
/// up the credentials must come from a profile or the keychain. The
/// prompter is taken generically (rather than as `&dyn Prompter`) so its
/// reference stays `Send` across the canonicalize await, which the spawned
/// in-app resolution task requires.
pub(crate) async fn resolve_startup_side<P: Prompter + Sync>(
    arg: &str,
    profile_id: Option<&str>,
    prompter: &P,
    local: &LocalEndpoints,
) -> Result<Endpoint> {
    let url = Url::parse(arg).map_err(|e| TuiError::Resolve(e.into()))?;
    if url.scheme == Url::LOCAL_SCHEME {
        let path = fs_err::tokio::canonicalize(&url.path)
            .await
            .map_err(|e| TuiError::io(&url.path, e))?;
        return Ok(local.endpoint(path));
    }
    let resolved = resolve_provider(&url, local, profile_id, prompter)
        .await
        .map_err(TuiError::Resolve)?;
    Ok(Endpoint::new(resolved.fs, url))
}

impl Cli {
    /// Resolve the parsed arguments into a [`Startup`] decision: resolve
    /// both sides to endpoints, validate them, then run the initial
    /// comparison.
    ///
    /// Argument-level problems (an unparsable URL, a path that cannot be
    /// resolved, a missing directory) are returned as errors so the binary
    /// exits with a message; a comparison that fails on otherwise valid
    /// endpoints is reported as [`Startup::ComparisonFailed`] so the UI can
    /// show it.
    pub(crate) async fn startup(
        &self,
        local: &LocalEndpoints,
    ) -> anyhow::Result<Startup> {
        let left = resolve_startup_side(
            &self.left,
            self.profile.as_deref(),
            &TtyPrompter::new(),
            local,
        )
        .await?;
        let right = resolve_startup_side(
            &self.right,
            self.profile.as_deref(),
            &TtyPrompter::new(),
            local,
        )
        .await?;

        // Validate that both endpoints exist and are of the same type.
        let left_meta = left.fs().metadata_path(left.path()).await?;
        let right_meta = right.fs().metadata_path(right.path()).await?;

        if left_meta.is_file() && right_meta.is_file() {
            return Err(anyhow::anyhow!(
                "Comparing individual files is not yet implemented. Please \
                 provide directories."
            ));
        }

        if !left_meta.is_dir || !right_meta.is_dir {
            return Err(anyhow::anyhow!(
                "Both paths must be directories, or both must be files."
            ));
        }

        // A fresh startup session has no overrides yet, so it follows the
        // on-disk global link-handling defaults. An unreadable config
        // falls back to the built-in defaults, but a configuration
        // directory that cannot be resolved is fatal.
        let follow_links = match cocomo_lib::compare_defaults() {
            Ok(follow_links) => follow_links,
            Err(ProfileError::ConfigDir(err)) => return Err(err.into()),
            Err(_) => false,
        };
        let preserve_links = match cocomo_lib::copy_defaults() {
            Ok(options) => options.preserve_links,
            Err(ProfileError::ConfigDir(err)) => return Err(err.into()),
            Err(_) => true,
        };
        match compare(
            &left,
            &right,
            self.content,
            follow_links,
            preserve_links,
        )
        .await
        {
            Ok(comparison) => {
                let mut session =
                    SessionView::new_dir_compare(left, right, self.content);
                session.set_comparison(Some(comparison));
                Ok(Startup::Session(Box::new(session)))
            }
            Err(err) => Ok(Startup::ComparisonFailed(err)),
        }
    }
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{
        LocalEndpoints, NullPrompter, PlainProfile, ProviderType,
        profile::MASTER_KEY_ENV,
    };

    use super::*;
    use crate::profiles::ProfileManager;

    #[test]
    fn no_paths_is_a_parse_error() {
        assert!(Cli::try_parse_from(["cocomo-tui"]).is_err());
    }

    #[test]
    fn half_specified_pair_is_a_parse_error() {
        assert!(Cli::try_parse_from(["cocomo-tui", "/a"]).is_err());
    }

    #[test]
    fn full_pair_parses() {
        let cli =
            Cli::try_parse_from(["cocomo-tui", "/a", "/b", "-c"]).unwrap();
        assert_eq!(cli.left, "/a");
        assert_eq!(cli.right, "/b");
        assert!(cli.content);
        assert!(cli.profile.is_none());
    }

    #[test]
    fn url_pair_and_profile_parse() {
        let cli = Cli::try_parse_from([
            "cocomo-tui",
            "ftp://host.example/pub",
            "./mirror",
            "--profile",
            "prod",
        ])
        .unwrap();
        assert_eq!(cli.left, "ftp://host.example/pub");
        assert_eq!(cli.right, "./mirror");
        assert_eq!(cli.profile.as_deref(), Some("prod"));
    }

    #[tokio::test]
    async fn two_directories_start_with_a_session() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-tui",
            left.path().to_str().unwrap(),
            right.path().to_str().unwrap(),
        ])
        .unwrap();
        assert!(matches!(
            cli.startup(&LocalEndpoints::new()).await.unwrap(),
            Startup::Session(_)
        ));
    }

    #[tokio::test]
    async fn file_url_pair_starts_a_session() {
        let left = tempfile::tempdir().unwrap();
        let right = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-tui",
            &format!("file://{}", left.path().display()),
            &format!("file://{}", right.path().display()),
        ])
        .unwrap();
        assert!(matches!(
            cli.startup(&LocalEndpoints::new()).await.unwrap(),
            Startup::Session(_)
        ));
    }

    #[tokio::test]
    async fn missing_path_is_a_startup_error() {
        let right = tempfile::tempdir().unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-tui",
            "/definitely-not-here",
            right.path().to_str().unwrap(),
        ])
        .unwrap();
        let Err(err) = cli.startup(&LocalEndpoints::new()).await else {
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
            "cocomo-tui",
            "gopher://host.example/pub",
            right.path().to_str().unwrap(),
        ])
        .unwrap();
        let Err(err) = cli.startup(&LocalEndpoints::new()).await else {
            panic!("an unsupported scheme must fail startup");
        };
        assert!(
            err.to_string().contains("unsupported URL scheme"),
            "error should name the offending scheme: {err}"
        );
    }

    #[tokio::test]
    async fn two_files_are_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let left = dir.path().join("left.txt");
        let right = dir.path().join("right.txt");
        fs_err::tokio::write(&left, b"a").await.unwrap();
        fs_err::tokio::write(&right, b"b").await.unwrap();
        let cli = Cli::try_parse_from([
            "cocomo-tui",
            left.to_str().unwrap(),
            right.to_str().unwrap(),
        ])
        .unwrap();
        let Err(err) = cli.startup(&LocalEndpoints::new()).await else {
            panic!("a file pair must fail startup");
        };
        assert!(
            err.to_string().contains("not yet implemented"),
            "error should explain that files are unsupported: {err}"
        );
    }

    /// An FTP profile for `host`, satisfying the transport policy.
    fn ftp_profile(id: &str, host: &str) -> PlainProfile {
        let mut profile = PlainProfile::new(id, ProviderType::Ftp);
        profile.set_setting("host".into(), host.into());
        profile.set_setting("port".into(), "21".into());
        profile.set_setting("username".into(), "user".into());
        profile.set_setting("tls".into(), "true".into());
        profile.secrets.set("password".into(), "pass".into());
        profile
    }

    #[test]
    fn resolve_startup_side_records_the_picked_profile_per_side() {
        // The seam the new-comparison prompt relies on (issue #177):
        // each side authenticates with its own picked profile. The
        // resolver never connects, so the URLs need no live server.
        // The store is redirected into a temp dir (the lib's pattern:
        // `HOME`/`XDG_CONFIG_HOME`/`APPDATA` plus a fixed
        // `COCOMO_MASTER_KEY`), so the user's real store stays untouched.
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().display().to_string();
        let config = dir.path().join("config").display().to_string();
        let key_hex = "aa".repeat(32);
        temp_env::with_vars(
            [
                (MASTER_KEY_ENV, Some(key_hex.as_str())),
                ("HOME", Some(home.as_str())),
                ("XDG_CONFIG_HOME", Some(config.as_str())),
                ("APPDATA", Some(config.as_str())),
            ],
            || {
                let manager = ProfileManager::open_default().unwrap();
                manager
                    .add(ftp_profile("alpha", "ftp-alpha.example.com"))
                    .unwrap();
                manager
                    .add(ftp_profile("beta", "ftp-beta.example.com"))
                    .unwrap();
                // The remote resolution is fully synchronous, so a
                // current-thread runtime inside the env-redirected
                // closure suffices.
                let rt = tokio::runtime::Builder::new_current_thread()
                    .build()
                    .unwrap();
                rt.block_on(async {
                    // Each side carries its own explicit profile.
                    let local = LocalEndpoints::new();
                    let left = resolve_startup_side(
                        "ftps://ftp-alpha.example.com/pub",
                        Some("alpha"),
                        &NullPrompter,
                        &local,
                    )
                    .await
                    .unwrap();
                    let right = resolve_startup_side(
                        "ftps://ftp-beta.example.com/pub",
                        Some("beta"),
                        &NullPrompter,
                        &local,
                    )
                    .await
                    .unwrap();
                    assert_eq!(left.profile_id(), Some("alpha"));
                    assert_eq!(right.profile_id(), Some("beta"));
                    assert_eq!(
                        left.to_provider_ref().profile.as_deref(),
                        Some("alpha"),
                        "the saved session must record the left profile"
                    );
                    assert_eq!(
                        right.to_provider_ref().profile.as_deref(),
                        Some("beta"),
                        "the saved session must record the right profile"
                    );
                    // `Auto` (no explicit profile) keeps auto-matching:
                    // the store's single profile for that host is used.
                    let auto = resolve_startup_side(
                        "ftps://ftp-alpha.example.com/pub",
                        None,
                        &NullPrompter,
                        &local,
                    )
                    .await
                    .unwrap();
                    assert_eq!(auto.profile_id(), Some("alpha"));
                });
            },
        );
    }

    #[tokio::test]
    async fn resolve_startup_side_ignores_the_profile_for_local_paths() {
        // Local paths need no credentials: the picker choice is dropped
        // without ever opening the profile store.
        let dir = tempfile::tempdir().unwrap();
        let endpoint = resolve_startup_side(
            dir.path().to_str().unwrap(),
            Some("alpha"),
            &NullPrompter,
            &LocalEndpoints::new(),
        )
        .await
        .unwrap();
        assert!(endpoint.is_local());
        assert_eq!(endpoint.profile_id(), None);
    }
}
