// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Shared endpoint resolution for the frontends.
//!
//! Every frontend (CLI, TUI, GUI) accepts path-like endpoint arguments —
//! bare paths, `file://` URLs, or remote URLs such as `ftp://host/pub` —
//! and must turn them into live [`Provider`] instances. This module owns
//! that production resolution: it parses the argument with [`Url::parse`],
//! consults the default profile store, the environment, and the
//! password-safe, and hands the remainder to [`Provider::resolve`].
//!
//! The interactive [`Prompter`] is supplied by the caller so that a
//! terminal frontend can pass [`TtyPrompter`](crate::TtyPrompter) while a
//! GUI passes [`NullPrompter`](crate::NullPrompter) (or, in the future, a
//! dialog-backed prompter).
//!
//! The profile store is only opened for remote endpoints, so local-only
//! runs neither read nor create the profile configuration files.
//!
//! Local endpoints resolve through an explicit [`LocalEndpoints`] scope.
//! Each scope owns one [`LocalFs`] instance and therefore one node cache,
//! path index, and tombstone table, so independent applications, windows,
//! and sessions never share local node state.

use std::{
    fmt,
    future::Future,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
};

use thiserror::Error;

use crate::{
    config::ConfigPaths,
    local::LocalFs,
    profile::{ProfileError, ProfileStore, ProviderType, master_key},
    provider::{Provider, ProviderError},
    secrets::{Prompter, Secrets},
    session::ProviderRef,
    url::{Url, UrlError, format_host},
    zip::canonical_archive_path,
};

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors that can occur while resolving an endpoint argument to a
/// [`Provider`].
#[derive(Debug, Error)]
pub enum ResolverError {
    /// The argument could not be parsed as a URL or path.
    #[error(transparent)]
    Url(#[from] UrlError),

    /// No provider could be resolved for the parsed URL.
    #[error(transparent)]
    Provider(#[from] ProviderError),

    /// The profile store could not be opened or the named profile could
    /// not be loaded.
    #[error(transparent)]
    Profile(#[from] ProfileError),
}

// ---------------------------------------------------------------------------
// Endpoint identity
// ---------------------------------------------------------------------------

/// The identity of the endpoint a [`Url`] addresses. Equal identities are
/// necessary but not sufficient for one filesystem instance to serve both
/// sides of a comparison: auto-matching selects a profile by the URL's
/// *explicit* port, so two URLs with equal transport identities can still
/// resolve to different credential sources. Pair resolution therefore
/// compares the identities of *resolved* endpoints (see
/// [`endpoint_pair_with`]), which carry the profile the credentials
/// actually came from.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct EndpointIdentity {
    /// URL scheme (`file`, `ftp`, `sftp`, …).
    pub scheme: String,
    /// Profile the credentials are resolved from, `None` for endpoints
    /// without one. Two endpoints on the same host but backed by
    /// different profiles authenticate differently, so they are serviced
    /// by different providers.
    pub profile: Option<String>,
    /// Authority host, `None` for local URLs.
    pub host: Option<String>,
    /// Effective port (explicit or scheme default), `None` for local URLs.
    pub port: Option<u16>,
    /// Canonical path of the backing archive for `zip` URLs, `None` for
    /// every other scheme.
    ///
    /// A ZIP URL has no host or port, so without the archive path every
    /// archive would share one identity and one side of a comparison would
    /// silently be served by the other archive's provider. The location
    /// *inside* the archive is deliberately not part of the identity: both
    /// sides of a comparison read the same archive through one provider.
    pub archive: Option<PathBuf>,
}

/// Return the identity of the endpoint `url` addresses, authenticated
/// with `profile_id` if given.
pub fn endpoint_identity(
    url: &Url,
    profile_id: Option<&str>,
) -> EndpointIdentity {
    EndpointIdentity {
        scheme: url.scheme.clone(),
        profile: profile_id.map(str::to_owned),
        host: url.host.clone(),
        port: url.effective_port(),
        archive: (url.scheme == Url::ZIP_SCHEME)
            .then(|| canonical_archive_path(&url.path)),
    }
}

// ---------------------------------------------------------------------------
// Provider resolution
// ---------------------------------------------------------------------------

/// Return the id of the profile `provider` takes its credentials from,
/// `None` for providers built without one.
///
/// Remote providers resolved from a profile carry the profile id as
/// their label (see [`Provider::provider_id`]), so the credential source
/// can be read back from any resolved provider, whether the profile was
/// given explicitly or auto-matched from the store.
fn resolved_profile(provider: &Provider) -> Option<String> {
    match provider.provider_type() {
        ProviderType::Ftp | ProviderType::Sftp => {
            provider.provider_id().profile
        }
        _ => None,
    }
}

/// A resolved endpoint: the filesystem instance servicing a [`Url`] and
/// the identity its resolution produced.
///
/// The identity carries the profile the credentials were *resolved*
/// from, which auto-matching can pick differently for two URLs with
/// equal transport identities (the profile port match depends on the
/// URL's explicit port). Comparing resolved identities instead of URL
/// identities keeps an endpoint from being served by a provider
/// authenticated with another profile's credentials.
pub struct ResolvedEndpoint<N> {
    /// The filesystem instance servicing the endpoint.
    pub fs: Arc<N>,
    /// The identity of the resolved endpoint.
    pub identity: EndpointIdentity,
}

/// The path `url` addresses *within* its provider.
///
/// A ZIP URL stores the archive file in [`Url::path`] and the location
/// inside the archive in [`Url::entry`], so the provider — which only knows
/// the archive contents — is addressed by the entry; the archive root
/// addresses `/`. Every other scheme addresses its provider by `Url::path`.
///
/// [`Endpoint::path`] is the same derivation for an endpoint handle; the
/// free function exists so resolvers that only hold a [`Url`] (the CLI, the
/// frontends) cannot diverge from it.
pub fn provider_path(url: &Url) -> &Path {
    if url.scheme == Url::ZIP_SCHEME {
        return url.entry.as_deref().unwrap_or(Path::new("/"));
    }
    &url.path
}

/// Resolve the provider that services `url`, letting [`Provider::resolve`]
/// consult the default profile store, the environment, and the
/// password-safe. `prompter` supplies interactive credential entry where
/// the frontend has a suitable input channel.
///
/// Local URLs resolve on the provider owned by `local`, so every local
/// endpoint sharing a scope shares one [`LocalFs`] cache. Remote and
/// archive URLs construct their provider directly.
///
/// The returned [`ResolvedEndpoint`] carries the identity of the resolved
/// endpoint, including the profile the credentials came from (explicitly
/// requested or auto-matched), so callers can tell two equal transport
/// identities backed by different profiles apart.
pub async fn resolve_provider(
    url: &Url,
    local: &LocalEndpoints,
    profile_id: Option<&str>,
    prompter: &dyn Prompter,
) -> Result<ResolvedEndpoint<Provider>, ResolverError> {
    if url.scheme == Url::LOCAL_SCHEME || url.scheme == Url::ZIP_SCHEME {
        // Local paths and archives need no credentials, so the profile
        // files (and the config directory) are never touched for them.
        return resolve_with_store(url, local, profile_id, prompter, None)
            .await;
    }
    let paths = ConfigPaths::platform_default().map_err(ProfileError::from)?;
    resolve_provider_with_paths(url, local, profile_id, prompter, &paths).await
}

/// Resolve the provider that services `url` against the explicit
/// configuration paths `paths`, opening the profile store from their
/// profile path and resolving its master key from their config path.
///
/// This is the injectable entry point behind [`resolve_provider`], which
/// delegates here with [`ConfigPaths::platform_default`].
pub async fn resolve_provider_with_paths(
    url: &Url,
    local: &LocalEndpoints,
    profile_id: Option<&str>,
    prompter: &dyn Prompter,
    paths: &ConfigPaths,
) -> Result<ResolvedEndpoint<Provider>, ResolverError> {
    if url.scheme == Url::LOCAL_SCHEME || url.scheme == Url::ZIP_SCHEME {
        return resolve_with_store(url, local, profile_id, prompter, None)
            .await;
    }
    let store = ProfileStore::new(
        paths.store_path(),
        master_key(&paths.config_path())?,
    )?;
    resolve_with_store(url, local, profile_id, prompter, Some(store)).await
}

/// Resolve `url` with an already-opened profile store, if one is needed.
async fn resolve_with_store(
    url: &Url,
    local: &LocalEndpoints,
    profile_id: Option<&str>,
    prompter: &dyn Prompter,
    store: Option<ProfileStore>,
) -> Result<ResolvedEndpoint<Provider>, ResolverError> {
    if url.scheme == Url::LOCAL_SCHEME {
        return Ok(ResolvedEndpoint {
            fs: local.provider(),
            identity: endpoint_identity(url, None),
        });
    }
    let secrets = Secrets::new();
    let provider =
        Provider::resolve(url, store.as_ref(), profile_id, &secrets, prompter)
            .await?;
    let identity =
        endpoint_identity(url, resolved_profile(&provider).as_deref());
    Ok(ResolvedEndpoint {
        fs: Arc::new(provider),
        identity,
    })
}

/// The filesystem(s) addressing the two sides of a pair command. Both
/// variants hold `Arc`s, so the size difference is a single pointer and no
/// padding is needed.
pub enum EndpointPair<N> {
    /// One instance addressing both sides: the endpoints share a resolved
    /// identity, so one connection services both and cross-boundary
    /// transfers keep the same-provider fast path.
    Shared(Arc<N>),
    /// Two distinct instances: the endpoints resolved to different
    /// identities, so each side resolves and connects on its own.
    Separate(Arc<N>, Arc<N>),
}

/// Resolve a pair of URLs into one or two filesystem instances, delegating
/// the actual instantiation to `resolve`.
///
/// Both sides are resolved and their *resolved* identities compared:
/// equal identities yield [`EndpointPair::Shared`] so a single connection
/// services both sides; different identities yield
/// [`EndpointPair::Separate`]. The resolved identity, not the transport
/// identity of the URLs, must decide the sharing: auto-matching selects a
/// profile by the URL's *explicit* port, so `ftp://host` and
/// `ftp://host:21` can authenticate with different profiles, and sharing
/// one provider across them would silently serve one side with the other
/// side's credentials. Resolving both sides is also what makes the
/// difference observable. Frontends with their own resolver (the CLI,
/// which injects a mock in tests) go through this function instead of
/// repeating the identity check, so the shared-or-separate decision cannot
/// diverge from [`resolve_endpoint_pair`].
pub async fn endpoint_pair_with<'a, N, E, F>(
    left_url: &'a Url,
    right_url: &'a Url,
    mut resolve: F,
) -> Result<EndpointPair<N>, E>
where
    F: FnMut(
        &'a Url,
    ) -> Pin<
        Box<dyn Future<Output = Result<ResolvedEndpoint<N>, E>> + 'a>,
    >,
{
    let left = resolve(left_url).await?;
    let right = resolve(right_url).await?;
    if left.identity == right.identity {
        return Ok(EndpointPair::Shared(left.fs));
    }
    Ok(EndpointPair::Separate(left.fs, right.fs))
}

/// Resolve one path-like argument into a filesystem instance and the path
/// within it.
///
/// Local arguments resolve on the provider owned by `local`, so the
/// returned instance shares the scope's cache with every other endpoint
/// created from it.
pub async fn resolve_endpoint(
    arg: &str,
    local: &LocalEndpoints,
    profile_id: Option<&str>,
    prompter: &dyn Prompter,
) -> Result<(Arc<Provider>, PathBuf), ResolverError> {
    let url = Url::parse(arg)?;
    let resolved = resolve_provider(&url, local, profile_id, prompter).await?;
    Ok((resolved.fs, provider_path(&url).to_path_buf()))
}

/// Resolve a pair of path-like arguments into the filesystem(s) that
/// service them plus the in-provider path of each side. Endpoints with
/// equal resolved identities share one instance (one connection); equal
/// identities resolved per side would give two providers with the same
/// label, aliasing the shared `ContentCache` keys. Different identities
/// resolve to one instance per side, so a mixed pair such as
/// `ftp://host/pub` vs. `./src` is accepted and each side runs against its
/// own backend. Local arguments resolve on the provider owned by `local`.
pub async fn resolve_endpoint_pair(
    left_arg: &str,
    right_arg: &str,
    local: &LocalEndpoints,
    profile_id: Option<&str>,
    prompter: &dyn Prompter,
) -> Result<(EndpointPair<Provider>, PathBuf, PathBuf), ResolverError> {
    let left_url = Url::parse(left_arg)?;
    let right_url = Url::parse(right_arg)?;
    let pair = endpoint_pair_with(&left_url, &right_url, |url| {
        Box::pin(resolve_provider(url, local, profile_id, prompter))
    })
    .await?;
    Ok((
        pair,
        provider_path(&left_url).to_path_buf(),
        provider_path(&right_url).to_path_buf(),
    ))
}

// ---------------------------------------------------------------------------
// Endpoint handle
// ---------------------------------------------------------------------------

/// One side of a comparison: the provider servicing it and the location
/// within that provider.
///
/// An endpoint is a cheap handle: the provider is shared (`Arc`), so
/// navigating into a subdirectory or up to the parent clones only the
/// parsed [`Url`]. Local endpoints are created through a
/// [`LocalEndpoints`] scope and share that scope's provider instance (and
/// therefore its [`LocalFs`] cache), so two local sides of a comparison
/// created from one scope keep the same-provider fast paths of compare and
/// sync while separate scopes stay isolated.
#[derive(Clone)]
pub struct Endpoint {
    fs: Arc<Provider>,
    url: Url,
    /// Profile the credentials were resolved from, `None` for endpoints
    /// that resolved without one. Recorded in the session provider ref
    /// so a restored session re-resolves with the same credentials.
    profile: Option<String>,
}

impl Endpoint {
    /// An endpoint on an already-resolved provider, located by `url`.
    ///
    /// Remote providers resolved from a profile carry the profile id as
    /// their label (see [`Provider::provider_id`]), so the credential
    /// source is recorded on the endpoint here, whether the profile was
    /// given explicitly or auto-matched from the store.
    pub fn new(fs: Arc<Provider>, url: Url) -> Self {
        Self {
            profile: resolved_profile(&fs),
            fs,
            url,
        }
    }

    /// Rebuild a remote endpoint from the provider reference, profile,
    /// and path recorded in a saved session.
    ///
    /// Remote refs re-resolve their credentials through `prompter` for
    /// whatever the profile store, the environment, and the keychain do
    /// not supply. A saved `profile` is passed to the resolver, so the
    /// session reconnects with the same credentials it was saved with; a
    /// profile that no longer exists or no longer describes the endpoint
    /// fails instead of silently matching another profile. Session files
    /// written before profiles existed pass `None`, keeping the legacy
    /// auto-matching behavior.
    async fn from_remote_ref(
        provider: &str,
        profile: Option<&str>,
        path: PathBuf,
        prompter: &dyn Prompter,
        local: &LocalEndpoints,
    ) -> Result<Self, ResolverError> {
        let mut url = Url::parse(provider)?;
        if url.scheme == Url::ZIP_SCHEME {
            // The ref carries the archive path; the saved path is the
            // location inside the archive.
            url.entry = zip_entry(path);
        } else {
            url.path = path;
        }
        let resolved =
            resolve_provider(&url, local, profile, prompter).await?;
        Ok(Self::new(resolved.fs, url))
    }

    /// The provider servicing this side.
    pub fn fs(&self) -> &Provider {
        &self.fs
    }

    /// The URL addressing this side. Display-ready: local URLs render as
    /// bare paths, remote URLs as `scheme://host/path`.
    pub fn url(&self) -> &Url {
        &self.url
    }

    /// A shared handle to the servicing provider.
    pub fn fs_arc(&self) -> Arc<Provider> {
        self.fs.clone()
    }

    /// The path within the provider.
    ///
    /// For zip endpoints this is the location inside the archive (the
    /// archive file itself lives in [`Url::path`]); the archive root
    /// addresses `/`.
    pub fn path(&self) -> &Path {
        provider_path(&self.url)
    }

    /// The profile the credentials were resolved from, `None` for
    /// endpoints that resolved without one.
    pub fn profile_id(&self) -> Option<&str> {
        self.profile.as_deref()
    }

    /// Whether this side is on the local filesystem.
    pub fn is_local(&self) -> bool {
        self.url.scheme == Url::LOCAL_SCHEME
    }

    /// Return `true` when both sides are serviced by the same provider
    /// instance, which enables the same-filesystem fast paths.
    pub fn same_provider(&self, other: &Endpoint) -> bool {
        Arc::ptr_eq(&self.fs, &other.fs)
    }

    /// Display form: the plain path for local endpoints, the full URL for
    /// remote ones.
    pub fn display(&self) -> String {
        self.url.to_string()
    }

    /// Short display title for this endpoint paired with `other`, used by
    /// the frontends as the session name and tab title.
    ///
    /// The title combines the two sides' entry names. When both sides
    /// share the same name the pair carries no extra information, so the
    /// title is shortened to the single name.
    pub fn pair_title(&self, other: &Endpoint) -> String {
        let entry_name = |endpoint: &Endpoint| {
            endpoint
                .path()
                .file_name()
                .map(|n| n.to_string_lossy().to_string())
                .unwrap_or_else(|| "…".to_string())
        };
        let left_name = entry_name(self);
        let right_name = entry_name(other);
        if left_name == right_name {
            left_name
        } else {
            format!("{left_name} vs {right_name}")
        }
    }

    /// The same endpoint located at `path`.
    ///
    /// For zip endpoints `path` is a location inside the archive; the
    /// archive file itself never changes.
    pub fn with_path(&self, path: impl Into<PathBuf>) -> Self {
        let mut url = self.url.clone();
        let path = path.into();
        if url.scheme == Url::ZIP_SCHEME {
            url.entry = zip_entry(path);
        } else {
            url.path = path;
        }
        Self {
            fs: self.fs.clone(),
            url,
            profile: self.profile.clone(),
        }
    }

    /// The same endpoint one directory up; `None` at the provider root.
    pub fn parent(&self) -> Option<Self> {
        if self.url.scheme == Url::ZIP_SCHEME {
            // The archive root has no parent: the archive file itself is
            // not part of the provider's namespace.
            return self
                .url
                .entry
                .as_deref()
                .and_then(|entry| entry.parent())
                .map(|parent| self.with_path(parent));
        }
        Some(self.with_path(self.url.path.parent()?))
    }

    /// The same endpoint with `name` appended to its path.
    ///
    /// Appends to [`Endpoint::path`], the location within the provider, so
    /// a zip endpoint grows its in-archive entry rather than the archive
    /// file path.
    pub fn join(&self, name: &str) -> Self {
        let mut path = self.path().to_path_buf();
        path.push(name);
        self.with_path(path)
    }

    /// The provider identity recorded in saved sessions: the bare `file`
    /// scheme for local endpoints, the scheme plus authority (without the
    /// path) for remote ones.
    ///
    /// The profile the credentials came from is not part of this string;
    /// session files carry it in [`ProviderRef::profile`], so new callers
    /// should prefer [`Endpoint::to_provider_ref`].
    pub fn provider_ref(&self) -> String {
        if self.is_local() {
            return Url::LOCAL_SCHEME.to_string();
        }
        if self.url.scheme == Url::ZIP_SCHEME {
            // The archive path is the provider identity; the in-archive
            // location is saved separately as the session path.
            let mut url = self.url.clone();
            url.entry = None;
            return url.to_string();
        }
        let host = self.url.host.clone().unwrap_or_default();
        // Bracket IPv6 literals so the authority re-parses as a host.
        let host = format_host(&host);
        match self.url.port {
            Some(port) => {
                format!("{}://{host}:{port}", self.url.scheme)
            }
            None => format!("{}://{host}", self.url.scheme),
        }
    }

    /// The provider reference recorded in saved sessions: the provider
    /// identity, the path within it, and the profile the credentials were
    /// resolved from. Rebuilt through [`LocalEndpoints::from_ref`], the
    /// endpoint reconnects with the same profile it was saved with.
    pub fn to_provider_ref(&self) -> ProviderRef {
        ProviderRef {
            provider: self.provider_ref(),
            path: self.path().to_path_buf(),
            profile: self.profile.clone(),
        }
    }
}

/// Normalize a saved or navigated path into a zip URL's in-archive
/// entry: relative to the archive root, with the archive root itself
/// stored as `None`.
fn zip_entry(path: PathBuf) -> Option<PathBuf> {
    let rel = path.strip_prefix("/").unwrap_or(&path);
    if rel.as_os_str().is_empty() {
        None
    } else {
        Some(rel.to_path_buf())
    }
}

// ---------------------------------------------------------------------------
// Local endpoint scope
// ---------------------------------------------------------------------------

/// An explicit local endpoint scope: the local provider instance shared
/// by every endpoint created through this handle.
///
/// Clones share one [`LocalFs`] instance and therefore one node cache,
/// path index, and tombstone table. Independent scopes own independent
/// state, so node IDs, cached hashes, and tombstones never leak between
/// applications, windows, or sessions.
#[derive(Clone)]
pub struct LocalEndpoints {
    fs: Arc<Provider>,
}

impl LocalEndpoints {
    /// Create a new local scope with its own provider instance.
    pub fn new() -> Self {
        Self {
            fs: Arc::new(Provider::Local(LocalFs::new("local"))),
        }
    }

    /// A shared handle to this scope's local provider.
    pub fn provider(&self) -> Arc<Provider> {
        self.fs.clone()
    }

    /// A local endpoint at `path` on this scope's provider.
    pub fn endpoint(&self, path: impl Into<PathBuf>) -> Endpoint {
        Endpoint {
            fs: self.fs.clone(),
            url: Url::from_path(path.into()),
            profile: None,
        }
    }

    /// Rebuild an endpoint from the provider reference, profile, and path
    /// recorded in a saved session.
    ///
    /// Local references resolve on this scope's provider; remote
    /// references resolve credentials through `prompter` for whatever the
    /// profile store, the environment, and the keychain do not supply.
    pub async fn from_ref(
        &self,
        provider: &str,
        profile: Option<&str>,
        path: PathBuf,
        prompter: &dyn Prompter,
    ) -> Result<Endpoint, ResolverError> {
        if provider == Url::LOCAL_SCHEME || provider == "local" {
            return Ok(self.endpoint(path));
        }
        Endpoint::from_remote_ref(provider, profile, path, prompter, self)
            .await
    }
}

impl Default for LocalEndpoints {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for Endpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Endpoint")
            .field("url", &self.url)
            .finish_non_exhaustive()
    }
}

impl PartialEq for Endpoint {
    /// Two endpoints are equal when they address the same provider
    /// instance at the same location.
    fn eq(&self, other: &Self) -> bool {
        self.same_provider(other) && self.url == other.url
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{cell::Cell, convert::Infallible};

    use super::*;
    use crate::{
        NullPrompter,
        error::FsError,
        fs::{NodeFileSystem, WritableFileSystem},
    };

    #[test]
    fn pair_title_joins_the_entry_names() {
        let local = LocalEndpoints::new();
        let left = local.endpoint("/a/b");
        let right = local.endpoint("/x/y");
        assert_eq!(left.pair_title(&right), "b vs y");
    }

    #[test]
    fn pair_title_shortens_when_names_are_equal() {
        let local = LocalEndpoints::new();
        let left = local.endpoint("/a/b");
        let right = local.endpoint("/x/b");
        assert_eq!(left.pair_title(&right), "b");
    }

    #[test]
    fn pair_title_falls_back_for_paths_without_a_file_name() {
        let local = LocalEndpoints::new();
        let left = local.endpoint("/");
        let right = local.endpoint("/x/y");
        assert_eq!(left.pair_title(&right), "… vs y");
    }

    #[test]
    fn bare_paths_share_the_local_identity() {
        let left = Url::parse("./src").unwrap();
        let right = Url::parse("/tmp/other").unwrap();
        assert_eq!(
            endpoint_identity(&left, None),
            endpoint_identity(&right, None)
        );
    }

    #[test]
    fn default_port_matches_the_explicit_default() {
        // The *transport* identities are equal; whether one provider can
        // serve both spellings additionally requires equal *resolved*
        // profiles (see the pair tests below).
        let implicit = Url::parse("ftp://host.example/pub").unwrap();
        let explicit = Url::parse("ftp://host.example:21/pub").unwrap();
        assert_eq!(
            endpoint_identity(&implicit, None),
            endpoint_identity(&explicit, None)
        );
    }

    #[test]
    fn a_non_default_port_is_a_different_identity() {
        let standard = Url::parse("ftp://host.example/pub").unwrap();
        let custom = Url::parse("ftp://host.example:2121/pub").unwrap();
        assert_ne!(
            endpoint_identity(&standard, None),
            endpoint_identity(&custom, None)
        );
    }

    #[test]
    fn different_hosts_are_different_identities() {
        let a = Url::parse("sftp://host-a.example/data").unwrap();
        let b = Url::parse("sftp://host-b.example/data").unwrap();
        assert_ne!(endpoint_identity(&a, None), endpoint_identity(&b, None));
    }

    /// An FTP provider built the way `Provider::resolve` builds one from
    /// a profile: the profile id becomes its label and its structural
    /// profile key.
    fn ftp_provider_from_profile(profile: &str) -> Arc<Provider> {
        use crate::{
            ftp::FtpConfig, profile::ProviderType, provider::ProviderKey,
        };
        Arc::new(Provider::Ftp(crate::ftp::FtpFs::with_key(
            profile,
            ProviderKey::profile(ProviderType::Ftp, profile),
            FtpConfig {
                host: "host.example".to_string(),
                port: 21,
                username: "user".to_string(),
                password: "secret".to_string(),
                tls: false,
                root_path: None,
            },
        )))
    }

    /// An FTP provider built the way `Provider::resolve` builds one
    /// without a profile: the label is the URL's lookup key and the key
    /// marks it as the scheme's default endpoint.
    fn ftp_default_provider() -> Arc<Provider> {
        use crate::ftp::FtpConfig;
        Arc::new(Provider::Ftp(crate::ftp::FtpFs::new(
            "ftp:host.example:21",
            FtpConfig {
                host: "host.example".to_string(),
                port: 21,
                username: "user".to_string(),
                password: "secret".to_string(),
                tls: false,
                root_path: None,
            },
        )))
    }

    #[test]
    fn a_profiled_endpoint_survives_the_session_ref() {
        // Issue #146: an endpoint resolved with an explicit profile must
        // record the profile id so a restored session re-resolves with
        // the same credentials instead of auto-matching a different
        // profile.
        let endpoint = Endpoint::new(
            ftp_provider_from_profile("work-ftp"),
            Url::parse("ftp://host.example:21/pub").unwrap(),
        );
        assert_eq!(endpoint.profile_id(), Some("work-ftp"));
        let saved = endpoint.to_provider_ref();
        assert_eq!(saved.provider, "ftp://host.example:21");
        assert_eq!(saved.profile.as_deref(), Some("work-ftp"));
    }

    #[test]
    fn a_provider_without_a_profile_records_none() {
        // A default-endpoint provider (lookup-key label, no profile key)
        // records no profile id.
        let endpoint = Endpoint::new(
            ftp_default_provider(),
            Url::parse("ftp://host.example:21/pub").unwrap(),
        );
        assert_eq!(endpoint.profile_id(), None);
        assert_eq!(endpoint.to_provider_ref().profile, None);
    }

    #[test]
    fn the_same_host_behind_different_profiles_is_a_different_identity() {
        let url = Url::parse("ftp://host.example/pub").unwrap();
        let work = endpoint_identity(&url, Some("work-ftp"));
        let private = endpoint_identity(&url, Some("private-ftp"));
        let unprofiled = endpoint_identity(&url, None);
        assert_ne!(work, private);
        assert_ne!(work, unprofiled);
    }

    #[tokio::test]
    async fn equal_transport_identities_with_different_profiles_not_shared() {
        // Issue #147: auto-matching depends on the URL's *explicit*
        // port, so `ftp://host.example` and `ftp://host.example:21` can
        // resolve to different profiles even though their transport
        // identities are equal. The right side must not be served by the
        // left side's provider, and both sides must be resolved so the
        // differing credential sources are observed.
        let left = Url::parse("ftp://host.example/pub").unwrap();
        let right = Url::parse("ftp://host.example:21/pub").unwrap();
        assert_eq!(
            endpoint_identity(&left, None),
            endpoint_identity(&right, None)
        );
        let resolutions = Cell::new(0usize);
        let mut resolve = |url: &Url| -> Pin<
            Box<dyn Future<Output = Result<_, Infallible>> + '_>,
        > {
            // Stand in for a profile store whose auto-match selects a
            // profile by the URL's explicit port.
            let profile = match url.port {
                Some(_) => "port-21-ftp",
                None => "default-port-ftp",
            };
            resolutions.set(resolutions.get() + 1);
            Box::pin(std::future::ready(Ok::<_, Infallible>(
                ResolvedEndpoint {
                    fs: ftp_provider_from_profile(profile),
                    identity: endpoint_identity(url, Some(profile)),
                },
            )))
        };
        let pair = endpoint_pair_with(&left, &right, &mut resolve)
            .await
            .unwrap();
        match pair {
            EndpointPair::Separate(l, r) => {
                assert_eq!(l.label(), "default-port-ftp");
                assert_eq!(r.label(), "port-21-ftp");
            }
            EndpointPair::Shared(_) => {
                panic!("endpoints with different profiles shared a provider")
            }
        }
        assert_eq!(resolutions.get(), 2);
    }

    #[tokio::test]
    async fn equal_resolved_identities_share_one_provider() {
        // The sharing decision follows the *resolved* identity: when both
        // spellings resolve to the same profile, one provider serves the
        // pair.
        let left = Url::parse("ftp://host.example/pub").unwrap();
        let right = Url::parse("ftp://host.example:21/pub").unwrap();
        let mut resolve = |url: &Url| -> Pin<
            Box<dyn Future<Output = Result<_, Infallible>> + '_>,
        > {
            Box::pin(std::future::ready(Ok::<_, Infallible>(
                ResolvedEndpoint {
                    fs: ftp_provider_from_profile("work-ftp"),
                    identity: endpoint_identity(url, Some("work-ftp")),
                },
            )))
        };
        let pair = endpoint_pair_with(&left, &right, &mut resolve)
            .await
            .unwrap();
        match pair {
            EndpointPair::Shared(fs) => assert_eq!(fs.label(), "work-ftp"),
            EndpointPair::Separate(..) => {
                panic!("one profile was split across two providers")
            }
        }
    }

    /// Write a minimal archive named `name` holding `entry`, and return
    /// its path.
    fn write_zip(
        dir: &Path,
        name: &str,
        entry: &str,
        content: &[u8],
    ) -> PathBuf {
        use std::io::Write;

        let path = dir.join(name);
        let mut zw = zip::ZipWriter::new(fs_err::File::create(&path).unwrap());
        let opts = zip::write::SimpleFileOptions::default();
        zw.start_file(entry, opts).unwrap();
        zw.write_all(content).unwrap();
        zw.finish().unwrap();
        path
    }

    #[test]
    fn two_archives_are_distinct_identities() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_zip(dir.path(), "a.zip", "hello.txt", b"one");
        let b = write_zip(dir.path(), "b.zip", "hello.txt", b"two");
        let url_a = Url::parse(&format!("zip://{}", a.display())).unwrap();
        let url_b = Url::parse(&format!("zip://{}", b.display())).unwrap();
        assert_ne!(
            endpoint_identity(&url_a, None),
            endpoint_identity(&url_b, None)
        );
    }

    #[tokio::test]
    async fn two_archives_resolve_to_separate_providers() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_zip(dir.path(), "a.zip", "hello.txt", b"one");
        let b = write_zip(dir.path(), "b.zip", "hello.txt", b"two");
        let (pair, ..) = resolve_endpoint_pair(
            &format!("zip://{}", a.display()),
            &format!("zip://{}", b.display()),
            &LocalEndpoints::new(),
            None,
            &NullPrompter,
        )
        .await
        .unwrap();
        let (left_fs, right_fs) = match pair {
            EndpointPair::Separate(l, r) => (l, r),
            EndpointPair::Shared(_) => panic!("archives shared a provider"),
        };
        assert!(!left_fs.label().is_empty());
        assert_ne!(left_fs.label(), right_fs.label());
    }

    #[test]
    fn one_archive_addressed_two_ways_shares_one_identity() {
        let dir = tempfile::tempdir().unwrap();
        let a = write_zip(dir.path(), "a.zip", "hello.txt", b"one");
        let direct = Url::parse(&format!("zip://{}", a.display())).unwrap();
        // The same archive addressed through a `.`/`..` detour.
        let sub = dir.path().join("sub");
        fs_err::create_dir(&sub).unwrap();
        let roundabout = sub.join("..").join("a.zip");
        let indirect =
            Url::parse(&format!("zip://{}", roundabout.display())).unwrap();
        assert_eq!(
            endpoint_identity(&direct, None),
            endpoint_identity(&indirect, None)
        );
    }

    #[tokio::test]
    async fn a_local_path_resolves_to_the_local_provider() {
        let local = LocalEndpoints::new();
        let (fs, path) =
            resolve_endpoint("./some/dir", &local, None, &NullPrompter)
                .await
                .unwrap();
        assert!(matches!(*fs, Provider::Local(_)));
        assert!(Arc::ptr_eq(&fs, &local.provider()));
        assert_eq!(path, PathBuf::from("./some/dir"));
    }

    #[tokio::test]
    async fn a_local_pair_shares_one_provider_instance() {
        let (pair, left, right) = resolve_endpoint_pair(
            "./a",
            "./b",
            &LocalEndpoints::new(),
            None,
            &NullPrompter,
        )
        .await
        .unwrap();
        assert!(matches!(pair, EndpointPair::Shared(_)));
        assert_eq!(left, PathBuf::from("./a"));
        assert_eq!(right, PathBuf::from("./b"));
    }

    #[tokio::test]
    async fn a_zip_endpoint_resolves_to_its_entry() {
        let dir = tempfile::tempdir().unwrap();
        let archive = write_zip(dir.path(), "a.zip", "docs/file.txt", b"one");
        let (fs, path) = resolve_endpoint(
            &format!("zip://{}!/docs/file.txt", archive.display()),
            &LocalEndpoints::new(),
            None,
            &NullPrompter,
        )
        .await
        .unwrap();
        assert!(matches!(*fs, Provider::Zip(_)));
        // The provider addresses the archive, so the returned path is the
        // location inside it, never the archive file itself.
        assert_eq!(path, PathBuf::from("docs/file.txt"));
    }

    #[tokio::test]
    async fn a_zip_archive_root_resolves_to_the_provider_root() {
        let dir = tempfile::tempdir().unwrap();
        let archive = write_zip(dir.path(), "a.zip", "docs/file.txt", b"one");
        let (fs, path) = resolve_endpoint(
            &format!("zip://{}", archive.display()),
            &LocalEndpoints::new(),
            None,
            &NullPrompter,
        )
        .await
        .unwrap();
        assert!(matches!(*fs, Provider::Zip(_)));
        assert_eq!(path, PathBuf::from("/"));
    }

    #[tokio::test]
    async fn a_zip_pair_resolves_to_the_entries_of_both_sides() {
        let dir = tempfile::tempdir().unwrap();
        let archive = write_zip(dir.path(), "a.zip", "docs/file.txt", b"one");
        let (pair, left, right) = resolve_endpoint_pair(
            &format!("zip://{}!/docs/file.txt", archive.display()),
            &format!("zip://{}!/docs", archive.display()),
            &LocalEndpoints::new(),
            None,
            &NullPrompter,
        )
        .await
        .unwrap();
        assert!(matches!(pair, EndpointPair::Shared(_)));
        assert_eq!(left, PathBuf::from("docs/file.txt"));
        assert_eq!(right, PathBuf::from("docs"));
    }

    #[tokio::test]
    async fn credentials_in_a_url_are_refused() {
        let err = resolve_endpoint(
            "ftp://user:pw@host.example/p",
            &LocalEndpoints::new(),
            None,
            &NullPrompter,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ResolverError::Url(UrlError::CredentialsInUrl { .. })
        ));
    }

    #[tokio::test]
    async fn an_unsupported_scheme_is_refused() {
        let err = resolve_endpoint(
            "gopher://host.example/p",
            &LocalEndpoints::new(),
            None,
            &NullPrompter,
        )
        .await
        .unwrap_err();
        assert!(matches!(
            err,
            ResolverError::Url(UrlError::UnsupportedScheme { .. })
        ));
    }

    #[test]
    fn local_endpoints_share_one_provider_instance() {
        let local = LocalEndpoints::new();
        let left = local.endpoint("/a");
        let right = local.endpoint("/b");
        assert!(left.same_provider(&right));
        assert!(left.is_local());
        assert_eq!(left.provider_ref(), Url::LOCAL_SCHEME);
    }

    #[test]
    fn a_remote_ref_brackets_ipv6_hosts() {
        let local = LocalEndpoints::new();
        let endpoint = Endpoint::new(
            local.provider(),
            Url::parse("ftp://[fe80::1]:2121/pub").unwrap(),
        );
        assert_eq!(endpoint.provider_ref(), "ftp://[fe80::1]:2121");
        let no_port = Endpoint::new(
            local.provider(),
            Url::parse("sftp://[fe80::1]/pub").unwrap(),
        );
        assert_eq!(no_port.provider_ref(), "sftp://[fe80::1]");
    }

    #[tokio::test]
    async fn a_saved_local_ref_rebuilds_a_local_endpoint() {
        for provider in ["local", "file"] {
            let local = LocalEndpoints::new();
            let endpoint = local
                .from_ref(provider, None, "/x/y".into(), &NullPrompter)
                .await
                .unwrap();
            assert!(endpoint.is_local());
            assert_eq!(endpoint.path(), Path::new("/x/y"));
        }
    }

    #[test]
    fn a_remote_ref_records_scheme_host_and_port() {
        let endpoint = Endpoint::new(
            LocalEndpoints::new().provider(),
            Url::parse("ftp://host.example:2121/pub").unwrap(),
        );
        assert_eq!(endpoint.provider_ref(), "ftp://host.example:2121");
        assert_eq!(endpoint.path(), Path::new("pub"));
    }

    #[test]
    fn a_zip_endpoint_addresses_the_archive_and_its_entries() {
        let url = Url::parse("zip:///a/b.zip!/docs/readme.md").unwrap();
        let endpoint = Endpoint::new(LocalEndpoints::new().provider(), url);
        assert_eq!(endpoint.path(), Path::new("docs/readme.md"));
        assert_eq!(endpoint.provider_ref(), "zip:///a/b.zip");
        assert_eq!(endpoint.parent().unwrap().path(), Path::new("docs"));
        assert_eq!(
            endpoint.parent().unwrap().provider_ref(),
            "zip:///a/b.zip"
        );
        assert_eq!(endpoint.with_path("/").path(), Path::new("/"));
        assert!(endpoint.with_path("/").parent().is_none());
    }

    #[tokio::test]
    async fn a_saved_zip_ref_rebuilds_a_zip_endpoint() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("a.zip");
        {
            let file = fs_err::File::create(&archive).unwrap();
            let mut writer = zip::ZipWriter::new(file);
            let options = zip::write::FileOptions::<()>::default();
            writer.add_directory("docs/", options).unwrap();
            writer.start_file("docs/readme.md", options).unwrap();
            std::io::Write::write_all(&mut writer, b"hi").unwrap();
            writer.finish().unwrap();
        }
        let provider = format!("zip://{}", archive.display());
        let local = LocalEndpoints::new();
        let endpoint = local
            .from_ref(&provider, None, "docs/readme.md".into(), &NullPrompter)
            .await
            .unwrap();
        assert_eq!(endpoint.path(), Path::new("docs/readme.md"));
        assert_eq!(endpoint.provider_ref(), provider);
    }

    #[test]
    fn joining_a_zip_entry_appends_to_the_entry_not_the_archive() {
        let url = Url::parse("zip:///a/b.zip!/docs").unwrap();
        let endpoint = Endpoint::new(LocalEndpoints::new().provider(), url);
        let child = endpoint.join("readme.md");
        assert!(endpoint.same_provider(&child));
        assert_eq!(child.path(), Path::new("docs/readme.md"));
        // The archive file must stay untouched by navigation.
        assert_eq!(child.url().path, PathBuf::from("/a/b.zip"));
        assert_eq!(child.provider_ref(), "zip:///a/b.zip");
        assert_eq!(child.parent().unwrap(), endpoint);
    }

    #[test]
    fn joining_a_zip_archive_root_yields_a_top_level_entry() {
        let url = Url::parse("zip:///a/b.zip").unwrap();
        let root = Endpoint::new(LocalEndpoints::new().provider(), url);
        assert_eq!(root.path(), Path::new("/"));
        let child = root.join("docs");
        assert_eq!(child.path(), Path::new("docs"));
        assert_eq!(
            child.join("readme.md").path(),
            Path::new("docs/readme.md")
        );
        assert_eq!(child.parent().unwrap(), root);
    }

    #[test]
    fn navigation_keeps_the_provider_and_updates_the_path() {
        let root = LocalEndpoints::new().endpoint("/a/b");
        let child = root.join("c");
        assert!(root.same_provider(&child));
        assert_eq!(child.path(), Path::new("/a/b/c"));
        assert_eq!(child.parent().unwrap(), root);
    }

    #[test]
    fn endpoints_from_one_scope_share_one_provider() {
        let scope = LocalEndpoints::new();
        let left = scope.endpoint("/a");
        let right = scope.endpoint("/b");
        assert!(left.same_provider(&right));
        assert!(left.is_local());
        assert!(left.same_provider(&scope.clone().endpoint("/c")));
    }

    #[test]
    fn separate_scopes_do_not_share_a_provider() {
        let first = LocalEndpoints::new();
        let second = LocalEndpoints::default();
        assert!(!first.endpoint("/a").same_provider(&second.endpoint("/b")));
    }

    #[tokio::test]
    async fn scopes_do_not_share_node_ids_hashes_or_tombstones() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("file.txt");
        fs_err::write(&file, "content").unwrap();

        let first_scope = LocalEndpoints::new();
        let second_scope = LocalEndpoints::new();
        let fresh_scope = LocalEndpoints::new();

        let first = first_scope.endpoint(&file);
        let second = second_scope.endpoint(&file);
        let first_id = first.fs().resolve_path(&file).await.unwrap();
        let second_id = second.fs().resolve_path(&file).await.unwrap();

        // A node ID allocated in one scope's cache is unknown to another.
        assert!(matches!(
            fresh_scope.endpoint(&file).fs().get_node(first_id),
            Err(FsError::NotFound { .. })
        ));

        // Cached hashes stay local to the scope that set them.
        first
            .fs()
            .set_node_hash(first_id, "hash-first".into())
            .unwrap();
        assert_eq!(
            first.fs().get_node(first_id).unwrap().cached_hash(),
            Some("hash-first")
        );
        assert_eq!(
            second.fs().get_node(second_id).unwrap().cached_hash(),
            None
        );

        // Tombstoning in one scope leaves the other scope's cache intact.
        first.fs().remove_node(first_id).await.unwrap();
        assert!(matches!(
            first.fs().get_node(first_id),
            Err(FsError::StaleNode)
        ));
        let second_node = second.fs().get_node(second_id).unwrap();
        assert!(!second_node.is_deleted());
        assert_eq!(second_node.cached_hash(), None);
    }

    #[tokio::test]
    async fn local_from_ref_uses_the_calling_scope() {
        for provider in ["local", "file"] {
            let scope = LocalEndpoints::new();
            let other = LocalEndpoints::new();
            let endpoint = scope
                .from_ref(provider, None, "/x/y".into(), &NullPrompter)
                .await
                .unwrap();
            assert!(endpoint.is_local());
            assert_eq!(endpoint.path(), Path::new("/x/y"));
            assert!(endpoint.same_provider(&scope.endpoint("/other")));
            assert!(!endpoint.same_provider(&other.endpoint("/other")));
        }
    }
}
