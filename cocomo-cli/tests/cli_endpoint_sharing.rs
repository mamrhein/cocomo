// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Integration tests for provider sharing in the text commands.
//!
//! Endpoints with an equal resolved identity must be serviced by one
//! filesystem instance, as they are in `dir compare`: resolving each side
//! on its own opens two connections to the same host and prompts for the
//! credentials twice. The injected resolver hands out a distinct [`MockFs`]
//! per resolve call, so a command that reads a shared endpoint through the
//! first instance succeeds while one that resolves per side hits the empty
//! second instance and reports the file as missing.

use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use clap::Parser;
use cocomo_cli::{Cli, CliError, DiffResult, EndpointResolver, run};
use cocomo_lib::{
    MockFs, ProviderId, ResolvedEndpoint, Url, endpoint_identity,
};

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// A resolver that records every URL it is asked to resolve and hands out
/// the given instances in order, one per resolve call, so each instance is
/// observable exactly once through the command's reads.
struct RecordingResolver {
    calls: Mutex<Vec<String>>,
    instances: Mutex<Vec<Arc<MockFs>>>,
}

impl RecordingResolver {
    fn new(instances: Vec<MockFs>) -> Self {
        Self {
            calls: Mutex::new(Vec::new()),
            instances: Mutex::new(
                instances.into_iter().map(Arc::new).collect(),
            ),
        }
    }

    /// The URLs passed to `resolve`, in call order.
    fn calls(&self) -> Vec<String> {
        self.calls.lock().unwrap().clone()
    }
}

#[async_trait]
impl EndpointResolver for RecordingResolver {
    type Fs = MockFs;

    async fn resolve(
        &self,
        url: &Url,
        _profile_id: Option<&str>,
    ) -> Result<ResolvedEndpoint<MockFs>, CliError> {
        self.calls.lock().unwrap().push(url.to_string());
        // Distinct instances per call simulate two providers resolved for
        // one endpoint; a command that shares one instance must never read
        // from the second.
        let mut instances = self.instances.lock().unwrap();
        assert!(
            !instances.is_empty(),
            "resolver asked more often than instances were provided"
        );
        let fs = instances.remove(0);
        Ok(ResolvedEndpoint {
            fs,
            // No profile is involved, so the transport identity is all the
            // mock can report.
            identity: endpoint_identity(url, None),
        })
    }

    fn provider_id(&self, _fs: &MockFs) -> ProviderId {
        ProviderId::local()
    }
}

/// Parse `args` and run the command against `resolver`.
async fn run_with_resolver(
    resolver: &RecordingResolver,
    args: &[&str],
) -> Result<DiffResult, CliError> {
    let cli = Cli::try_parse_from(args).unwrap();
    run(&cli.command, resolver).await
}

// ---------------------------------------------------------------------------
// Equal identities share one instance
// ---------------------------------------------------------------------------

#[tokio::test]
async fn text_compare_equal_endpoints_share_one_provider() {
    // Both paths are local, so their resolved identities are equal and one
    // provider must service both sides. It holds both files; the second
    // instance stays empty, so reading the right side through a separately
    // resolved provider fails with NotFound instead.
    let shared = MockFs::new("shared")
        .with_file("/left.txt", "same\n")
        .with_file("/right.txt", "same\n");
    let resolver = RecordingResolver::new(vec![shared, MockFs::new("extra")]);

    let result = run_with_resolver(
        &resolver,
        &["cocomo", "text", "compare", "/left.txt", "/right.txt"],
    )
    .await;

    match result {
        Ok(DiffResult::NoDiffs) => {}
        other => panic!("expected Ok(NoDiffs), got {other:?}"),
    }
    // Each side resolves exactly once; no re-resolution happens per read.
    let calls = resolver.calls();
    assert_eq!(calls.len(), 2, "expected one resolve per side: {calls:?}");
}

#[tokio::test]
async fn text_diff_equal_endpoints_share_one_provider() {
    let shared = MockFs::new("shared")
        .with_file("/left.txt", "before\n")
        .with_file("/right.txt", "after\n");
    let resolver = RecordingResolver::new(vec![shared, MockFs::new("extra")]);

    let result = run_with_resolver(
        &resolver,
        &["cocomo", "text", "diff", "/left.txt", "/right.txt"],
    )
    .await;

    match result {
        Ok(DiffResult::HasDiffs) => {}
        other => panic!("expected Ok(HasDiffs), got {other:?}"),
    }
    let calls = resolver.calls();
    assert_eq!(calls.len(), 2, "expected one resolve per side: {calls:?}");
}

// ---------------------------------------------------------------------------
// Different identities resolve per side
// ---------------------------------------------------------------------------

#[tokio::test]
async fn text_compare_mixed_endpoints_read_their_own_provider() {
    // The FTP URL only differs in scheme, so the mock resolves it without
    // any network access; the distinct identity must give each side its
    // own instance, and a command that wrongly shared the first instance
    // would fail to find the right file in it.
    // The FTP URL addresses `right.txt` relative to the server root, so
    // the mock holds the entry under the same in-provider path.
    let left_fs = MockFs::new("local").with_file("/left.txt", "alpha\n");
    let right_fs = MockFs::new("remote").with_file("right.txt", "beta\n");
    let resolver = RecordingResolver::new(vec![left_fs, right_fs]);

    let result = run_with_resolver(
        &resolver,
        &[
            "cocomo",
            "text",
            "compare",
            "/left.txt",
            "ftp://host.invalid/right.txt",
        ],
    )
    .await;

    match result {
        Ok(DiffResult::HasDiffs) => {}
        other => panic!("expected Ok(HasDiffs), got {other:?}"),
    }
    let calls = resolver.calls();
    assert_eq!(calls.len(), 2, "expected one resolve per side: {calls:?}");
}
