// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

use std::{path::PathBuf, sync::Arc};

use async_trait::async_trait;
pub use cocomo_lib::resolver::EndpointPair;
use cocomo_lib::{
    LocalEndpoints, ProviderId, ResolvedEndpoint, WritableFileSystem,
    provider::Provider,
    resolver::{endpoint_pair_with, provider_path, resolve_provider},
    secrets::TtyPrompter,
    url::Url,
};

use crate::error::CliError;
// ---------------------------------------------------------------------------
// Endpoint resolution
// ---------------------------------------------------------------------------

/// Maps CLI endpoint arguments (paths or URLs) to filesystem instances.
///
/// The production binary resolves endpoints to live [`Provider`] instances
/// via [`ProductionResolver`]; tests inject a resolver backed by
/// `cocomo_lib::MockFs` to exercise the command logic against an in-memory
/// tree with injected errors.
#[async_trait]
pub trait EndpointResolver: Send + Sync {
    /// The filesystem type this resolver produces. It must support the
    /// node-based scan, compare, and sync pipelines and the path
    /// conveniences of the text commands.
    type Fs: WritableFileSystem<Nid = u64>;

    /// Resolve the provider that services `url`, authenticated with
    /// `profile_id` if given, together with the identity of the resolved
    /// endpoint. Both sides of a pair command that resolve to the same
    /// identity receive the same instance, so one connection services
    /// both; sides backed by different profiles never share a provider.
    async fn resolve(
        &self,
        url: &Url,
        profile_id: Option<&str>,
    ) -> Result<ResolvedEndpoint<Self::Fs>, CliError>;

    /// Return the identity of the endpoint `fs` addresses, as recorded in
    /// snapshots.
    fn provider_id(&self, fs: &Self::Fs) -> ProviderId;
}

/// The production [`EndpointResolver`]: resolves endpoints to live
/// [`Provider`] instances, prompting on the terminal for credentials that
/// the profile store, the environment, and the keychain do not supply.
///
/// One resolver owns one [`LocalEndpoints`] scope, so all local endpoints
/// resolved during a CLI invocation share one local provider and cache.
pub struct ProductionResolver {
    local: LocalEndpoints,
}

impl ProductionResolver {
    /// Create a production resolver with a fresh local endpoint scope.
    pub fn new() -> Self {
        Self {
            local: LocalEndpoints::new(),
        }
    }
}

impl Default for ProductionResolver {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl EndpointResolver for ProductionResolver {
    type Fs = Provider;

    async fn resolve(
        &self,
        url: &Url,
        profile_id: Option<&str>,
    ) -> Result<ResolvedEndpoint<Provider>, CliError> {
        Ok(
            resolve_provider(
                url,
                &self.local,
                profile_id,
                &TtyPrompter::new(),
            )
            .await?,
        )
    }

    fn provider_id(&self, fs: &Provider) -> ProviderId {
        fs.provider_id()
    }
}

/// Resolve one path-like CLI argument into a filesystem instance and the
/// path within it.
///
/// The in-provider path comes from the library's [`provider_path`], so a
/// ZIP argument yields its location inside the archive rather than the
/// archive file.
pub(crate) async fn resolve_endpoint<R: EndpointResolver>(
    resolver: &R,
    arg: &str,
    profile_id: Option<&str>,
) -> Result<(Arc<R::Fs>, PathBuf), CliError> {
    let url = Url::parse(arg)?;
    let resolved = resolver.resolve(&url, profile_id).await?;
    Ok((resolved.fs, provider_path(&url).to_path_buf()))
}

/// Resolve a pair of path-like CLI arguments into the filesystem(s) that
/// service them plus the in-provider path of each side. Endpoints with
/// equal resolved identities share one instance (one connection); equal
/// identities resolved per side would give two providers with the same
/// label, aliasing the shared `ContentCache` keys. Different identities
/// resolve to one instance per side, so a mixed pair such as
/// `ftp://host/pub` vs. `./src` is accepted and each side runs against its
/// own backend.
///
/// Both the shared-or-separate decision and the in-provider paths come
/// from the library (`endpoint_pair_with` and [`provider_path`]), so the
/// CLI cannot drift from the behaviour of `Endpoint`.
pub(crate) async fn resolve_endpoint_pair<R: EndpointResolver>(
    resolver: &R,
    left_arg: &str,
    right_arg: &str,
    profile_id: Option<&str>,
) -> Result<(EndpointPair<R::Fs>, PathBuf, PathBuf), CliError> {
    let left_url = Url::parse(left_arg)?;
    let right_url = Url::parse(right_arg)?;
    let pair = endpoint_pair_with(&left_url, &right_url, |url| {
        resolver.resolve(url, profile_id)
    })
    .await?;
    Ok((
        pair,
        provider_path(&left_url).to_path_buf(),
        provider_path(&right_url).to_path_buf(),
    ))
}
