// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Provider enum and registry that unify all filesystem backends.
//!
//! The [`Provider`] enum wraps every concrete filesystem implementation
//! ([`LocalFs`], [`FtpFs`], [`SftpFs`] and [`ZipFs`]) behind a single type.
//! This enables the [`ProviderRegistry`] to store heterogeneous providers
//! and resolve them from connection profiles.
//!
//! # Unimplemented schemes
//!
//! S3 and WebDAV have no working backend yet, so they are neither variants
//! of [`Provider`] nor reachable through [`Provider::resolve`] or
//! [`Provider::from_profile`]: both answer
//! [`ProviderError::Unimplemented`] instead of handing out an object whose
//! every I/O method would panic. Their [`ProviderType`]s stay available so
//! that existing profiles keep loading.
//!
//! # Unified ID types
//!
//! All built-in providers use `u64` for node identifiers and filesystem
//! identifiers. This allows [`Provider`] to implement [`NodeFileSystem`]
//! and [`WritableFileSystem`] with concrete associated types rather than
//! requiring type erasure.

use std::{
    collections::HashMap,
    ffi::OsStr,
    fmt,
    net::{TcpStream, ToSocketAddrs},
    ops::Range,
    path::{Path, PathBuf},
    pin::Pin,
    sync::Arc,
    time::Duration,
};

use async_trait::async_trait;
use bytes::Bytes;
use chrono::{DateTime, Utc};
use futures::Stream;
use thiserror::Error;

use crate::{
    error::{FsError, FsOperation, Result},
    file::FsFile,
    fs::{CopyOptions, NodeFileSystem, OpenMode, WritableFileSystem},
    ftp::{FtpConfig, FtpFs},
    identity::{DirId, FileId, FileSystemId, NodeId},
    local::LocalFs,
    meta::Metadata,
    node::Node,
    profile::{
        PlainProfile, Profile, ProfileError, ProfileStore, ProviderType,
        SecretState,
    },
    scan::ScanWarning,
    secrets::{Prompter, Secrets},
    sftp::{SftpConfig, SftpFs, key_auth_fallback_available},
    snapshot::ProviderId,
    url::Url,
    zip::ZipFs,
};

// ---------------------------------------------------------------------------
// Provider enum
// ---------------------------------------------------------------------------

/// Unified wrapper around all filesystem providers.
///
/// Every implemented provider is a variant of this enum. The enum
/// implements [`NodeFileSystem`] and [`WritableFileSystem`] by delegating
/// to the inner provider. Schemes whose backend is not implemented yet
/// (S3 and WebDAV) have no variant at all, so no code path can hand out a
/// provider that would panic on first use.
pub enum Provider {
    /// Local filesystem.
    Local(LocalFs),
    /// FTP / FTPS.
    Ftp(FtpFs),
    /// SFTP (SSH file transfer).
    Sftp(SftpFs),
    /// Read-only ZIP archive.
    Zip(ZipFs),
}

// ---------------------------------------------------------------------------
// Provider key
// ---------------------------------------------------------------------------

/// Structured identity of the source a provider was built from.
///
/// Every provider backend carries one alongside its display label, so the
/// [`ProviderId`] of an instance is derived from the construction site
/// instead of being recovered by parsing the label: labels follow naming
/// conventions (lookup keys, archive labels) that use `:` as a separator,
/// while profile ids are user-supplied text that may contain `:` (issue
/// #153), so the two namespaces must not be conflated by label syntax.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub enum ProviderKey {
    /// The default provider of a scheme: an endpoint reached without a
    /// profile (resolved from a URL or a bare path).
    Default {
        /// Provider scheme (e.g., `"file"`, `"ftp"`).
        scheme: String,
    },
    /// The provider described by a stored profile.
    Profile {
        /// Provider scheme (e.g., `"ftp"`, `"sftp"`).
        scheme: String,
        /// The profile id, verbatim.
        id: String,
    },
    /// The read-only provider of a local ZIP archive.
    Archive {
        /// Canonical path of the backing archive, so two spellings of one
        /// archive share one key.
        path: PathBuf,
    },
}

impl ProviderKey {
    /// The key of the default provider of `provider_type`'s scheme.
    pub fn default_provider(provider_type: ProviderType) -> Self {
        Self::Default {
            scheme: provider_type.scheme().to_owned(),
        }
    }

    /// The key of the provider described by the profile `id`.
    pub fn profile(
        provider_type: ProviderType,
        id: impl Into<String>,
    ) -> Self {
        Self::Profile {
            scheme: provider_type.scheme().to_owned(),
            id: id.into(),
        }
    }

    /// The key of the archive provider for the ZIP file at `path`.
    pub fn archive(path: impl AsRef<Path>) -> Self {
        Self::Archive {
            path: crate::zip::canonical_archive_path(path.as_ref()),
        }
    }

    /// The scheme this key identifies a provider of.
    pub fn scheme(&self) -> &str {
        match self {
            Self::Default { scheme } | Self::Profile { scheme, .. } => scheme,
            Self::Archive { .. } => ProviderType::Zip.scheme(),
        }
    }

    /// The profile id behind a profile key, `None` for the other keys.
    pub fn profile_id(&self) -> Option<&str> {
        match self {
            Self::Profile { id, .. } => Some(id),
            Self::Default { .. } | Self::Archive { .. } => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Credentials and resolution errors
// ---------------------------------------------------------------------------

/// Credentials for connecting to a remote endpoint.
///
/// Usernames and secrets are kept private and redacted in `Debug` output so
/// that they cannot leak through logging or error rendering by accident.
#[derive(Clone, Default)]
pub struct Credentials {
    user: Option<String>,
    secret: Option<String>,
}

impl Credentials {
    /// Create credentials from an optional user and an optional secret.
    pub fn new(user: Option<String>, secret: Option<String>) -> Self {
        Self { user, secret }
    }

    /// Return the username, if one was resolved.
    pub fn user(&self) -> Option<&str> {
        self.user.as_deref()
    }

    /// Return the secret (password or access key), if one was resolved.
    pub fn secret(&self) -> Option<&str> {
        self.secret.as_deref()
    }

    /// Return whether neither a user nor a secret was resolved.
    pub fn is_empty(&self) -> bool {
        self.user.is_none() && self.secret.is_none()
    }
}

impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never reveal the user name or the secret in debug output.
        f.debug_struct("Credentials")
            .field("user", &self.user.as_ref().map(|_| "[REDACTED]"))
            .field("secret", &self.secret.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

/// Errors that can occur while resolving an endpoint into a provider.
#[derive(Debug, Error)]
pub enum ProviderError {
    /// The backend for the URL's scheme is only scaffolding (every I/O
    /// method would panic), so the CLI must refuse such endpoints instead
    /// of constructing a provider that panics on first use.
    #[error("provider for scheme `{scheme}` is not implemented yet")]
    Unimplemented { scheme: String },

    /// A remote endpoint requires authentication but neither the profile
    /// store, nor the environment, nor the keychain, nor an interactive
    /// prompt could supply credentials (no implicit anonymous access).
    #[error(
        "authentication required for `{endpoint}`; use `--profile <ID>` to \
         supply credentials"
    )]
    AuthRequired { endpoint: String },

    /// The endpoint's host could not be reached at all (unresolvable,
    /// refused, or timed out), so prompting for credentials would be
    /// pointless.
    #[error("cannot reach `{endpoint}`: {reason}")]
    Unreachable { endpoint: String, reason: String },

    /// The explicitly selected profile does not describe the endpoint that
    /// was addressed. Mismatches are refused instead of silently resolving
    /// against a different server.
    #[error("profile `{profile}` does not match endpoint `{endpoint}`")]
    ProfileMismatch { profile: String, endpoint: String },

    /// More than one profile in the store describes the endpoint, so
    /// auto-matching cannot tell which credential source to use. The
    /// ambiguity is refused instead of silently resolving against the
    /// first match in store order.
    #[error(
        "more than one profile matches endpoint `{endpoint}`: {matching}; \
         use `--profile <ID>` to select one",
        matching = .profiles.join(", ")
    )]
    AmbiguousProfile {
        endpoint: String,
        profiles: Vec<String>,
    },

    /// A profile tried to downgrade an endpoint that requires TLS
    /// (`ftps://` or `webdavs://`) to a plaintext connection. The downgrade
    /// is refused instead of silently sending credentials in cleartext.
    #[error(
        "profile `{profile}` sets `tls = false`, which would downgrade the \
         secure endpoint `{endpoint}` to plaintext"
    )]
    TlsDowngrade { profile: String, endpoint: String },

    /// A plaintext endpoint (`ftp://`) was addressed without an explicit
    /// opt-in. Plaintext FTP sends credentials unencrypted, so resolution
    /// fails unless the matching profile opts in via `allow_insecure =
    /// true`.
    #[error(
        "`{endpoint}` is a plaintext endpoint that sends credentials \
         unencrypted; add `allow_insecure = true` to a matching profile to \
         allow it"
    )]
    PlaintextRefused { endpoint: String },

    /// A profile-store operation failed.
    #[error(transparent)]
    Profile(#[from] ProfileError),

    /// The endpoint could not be opened (e.g., a ZIP archive that is
    /// missing or whose central directory cannot be read).
    #[error(transparent)]
    Io(#[from] FsError),
}

impl Provider {
    /// Return the writable inner provider for `operation`, or the read-only
    /// error when the active variant cannot accept writes.
    fn writable(
        &self,
        operation: FsOperation,
    ) -> Result<&dyn WritableFileSystem<FsId = u64, Nid = u64>> {
        match self {
            Self::Local(p) => Ok(p),
            Self::Ftp(p) => Ok(p),
            Self::Sftp(p) => Ok(p),
            Self::Zip(p) => {
                Err(FsError::read_only(operation, p.archive_path(), p.label()))
            }
        }
    }

    /// Return the provider type for this instance.
    pub fn provider_type(&self) -> ProviderType {
        match self {
            Self::Local(_) => ProviderType::Local,
            Self::Ftp(_) => ProviderType::Ftp,
            Self::Sftp(_) => ProviderType::Sftp,
            Self::Zip(_) => ProviderType::Zip,
        }
    }

    /// Return the raw names of entries this provider rejected while opening.
    ///
    /// Only ZIP archives can reject entries; every other provider returns an
    /// empty slice.
    pub fn rejected_entries(&self) -> &[String] {
        match self {
            Self::Zip(p) => p.rejected_entries(),
            Self::Local(_) | Self::Ftp(_) | Self::Sftp(_) => &[],
        }
    }

    /// Return the structured key naming the source this instance was
    /// built from.
    pub fn provider_key(&self) -> &ProviderKey {
        match self {
            Self::Local(p) => p.provider_key(),
            Self::Ftp(p) => p.provider_key(),
            Self::Sftp(p) => p.provider_key(),
            Self::Zip(p) => p.provider_key(),
        }
    }

    /// Return the provider identifier that references this instance.
    ///
    /// The identifier is derived from the instance's [`ProviderKey`],
    /// which every construction site sets explicitly. The display label
    /// is never parsed: label conventions (a lookup key such as
    /// `ftp:ftp.example.com:21`, a zip label such as `zip:/data/a.zip`)
    /// share their `:` separator with legal profile ids, so parsing a
    /// label cannot tell a default endpoint from a profile (issue #153).
    pub fn provider_id(&self) -> ProviderId {
        let key = self.provider_key();
        ProviderId::new(
            key.scheme().to_owned(),
            key.profile_id().map(str::to_owned),
        )
    }

    /// Construct a provider that addresses the endpoint given by `url`.
    ///
    /// `creds` are only consulted by the remote backends that need them
    /// (FTP/FTPS). The `s3` and `webdav`/`webdavs` schemes are only
    /// scaffolding backends right now, so they yield
    /// [`ProviderError::Unimplemented`] instead of a provider whose every
    /// I/O method would panic.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] if the scheme has no working backend yet.
    pub fn from_url(
        url: &Url,
        creds: &Credentials,
    ) -> std::result::Result<Self, ProviderError> {
        // A URL-resolved provider is a default endpoint: no profile is
        // involved, whatever the scheme.
        let key = provider_type_for_url(url)
            .map(ProviderKey::default_provider)
            .ok_or_else(|| ProviderError::Unimplemented {
                scheme: url.scheme.clone(),
            })?;
        Self::build(
            url,
            creds,
            url.uses_tls_by_default(),
            key,
            url.lookup_key(),
        )
    }

    /// Resolve the provider that services `url`, following the full
    /// credential resolution chain.
    ///
    /// For remote URLs the resolution order is:
    ///
    /// 1. `profile_id` given: load exactly that profile from `store` (an
    ///    unknown or endpoint-mismatching profile is an error, never a silent
    ///    fallback).
    /// 2. otherwise auto-match: the only profile in `store` whose provider
    ///    type and host (and explicit port) match the URL. More than one match
    ///    is refused with [`ProviderError::AmbiguousProfile`] instead of
    ///    silently resolving against the first match in store order. Only
    ///    profiles matching the settings are decrypted, so a corrupted profile
    ///    for a different endpoint cannot break the resolution.
    /// 3. otherwise `secrets` (environment, then keychain, keyed by the URL's
    ///    credential family, so `ftp` and `ftps` share one secret namespace)
    ///    and finally an interactive `prompter` prompt on a TTY, preceded by a
    ///    reachability probe so an unreachable host fails before any
    ///    credential is asked; on a non-TTY (or without a prompter) the
    ///    resolution fails with [`ProviderError::AuthRequired`], except for
    ///    `sftp`, which can still authenticate at connect time via an
    ///    ssh-agent or the default identity files in `~/.ssh`.
    ///
    /// A profile's `tls` key may only raise security, never lower it: a
    /// TLS scheme (`ftps`/`webdavs`) cannot be downgraded
    /// ([`ProviderError::TlsDowngrade`]) and a plaintext FTP endpoint is
    /// refused unless the matching profile sets `allow_insecure = true`
    /// ([`ProviderError::PlaintextRefused`]). A profile without any secret
    /// never triggers an implicit anonymous login.
    ///
    /// The `zip` scheme addresses a local archive file, so no credentials
    /// are resolved; the archive is opened eagerly and a missing or
    /// unreadable archive fails with [`ProviderError::Io`].
    ///
    /// The `local` scheme constructs a fresh, directly owned [`LocalFs`]
    /// instance with its own node cache. That is only appropriate for
    /// callers that own the provider in isolation; endpoints that must
    /// share local node state resolve through
    /// [`LocalEndpoints`](crate::LocalEndpoints) and
    /// [`resolve_provider`](crate::resolve_provider) instead.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] if no provider can be resolved for
    /// `url`.
    pub async fn resolve(
        url: &Url,
        store: Option<&ProfileStore>,
        profile_id: Option<&str>,
        secrets: &Secrets,
        prompter: &dyn Prompter,
    ) -> std::result::Result<Self, ProviderError> {
        match url.scheme.as_str() {
            Url::LOCAL_SCHEME => {
                // A directly owned LocalFs; scoped resolution reuses the
                // scope's provider instead.
                Self::build(
                    url,
                    &Credentials::default(),
                    false,
                    ProviderKey::default_provider(ProviderType::Local),
                    String::from(Url::LOCAL_SCHEME),
                )
            }
            // A zip provider keys by its archive (the label names the
            // archive too), so nothing about this URL needs to be passed
            // down beyond the archive path.
            Url::ZIP_SCHEME => Self::build(
                url,
                &Credentials::default(),
                false,
                ProviderKey::archive(&url.path),
                String::new(),
            ),
            "ftp" | "ftps" => {
                Self::resolve_ftp(url, store, profile_id, secrets, prompter)
                    .await
            }
            "sftp" => {
                Self::resolve_sftp(url, store, profile_id, secrets, prompter)
                    .await
            }
            scheme => Err(ProviderError::Unimplemented {
                scheme: scheme.to_owned(),
            }),
        }
    }

    /// Resolve an FTP/FTPS URL: profile store first, then secrets, then
    /// prompt (see [`Provider::resolve`]).
    async fn resolve_ftp(
        url: &Url,
        store: Option<&ProfileStore>,
        profile_id: Option<&str>,
        secrets: &Secrets,
        prompter: &dyn Prompter,
    ) -> std::result::Result<Self, ProviderError> {
        let endpoint = url.to_string();
        // Step 1: locate the profile that supplies the credentials. An
        // explicit profile that does not describe the endpoint is refused
        // outright instead of silently connecting elsewhere.
        let profile = match (store, profile_id) {
            (Some(store), Some(id)) => match store.get_decrypted(id)? {
                None => {
                    return Err(ProviderError::Profile(
                        ProfileError::NotFound(id.to_owned()),
                    ));
                }
                Some(profile) if profile_matches_endpoint(&profile, url) => {
                    Some(profile)
                }
                Some(_) => {
                    return Err(ProviderError::ProfileMismatch {
                        profile: id.to_owned(),
                        endpoint,
                    });
                }
            },
            (Some(store), None) => auto_match_profile(store, &endpoint, url)?,
            (None, _) => None,
        };
        // Step 2: collect credentials and resolve the TLS flag. A TLS
        // scheme (`ftps`) can never be downgraded by a profile; a plaintext
        // scheme (`ftp`) requires an explicit opt-in (`allow_insecure =
        // true`) because the password would otherwise cross the wire
        // unencrypted.
        let mut user = None;
        let mut secret = None;
        if let Some(profile) = &profile {
            user = profile.setting("username").map(str::to_owned);
            secret = profile.secrets.get("password").map(str::to_owned);
        }
        let tls = Self::ftp_transport_policy(
            profile.as_ref(),
            &url.scheme,
            &endpoint,
        )?;
        if profile.is_none() {
            // Step 3: environment/keychain fallback, then a one-time TTY
            // prompt. Without a secret there is no authentication to
            // attempt, and anonymous access would be implicit (OQ3). The
            // lookup uses the credential family, so `ftp` and `ftps` share
            // one secret namespace.
            user = secrets.get(url.credential_key(), "user");
            secret = secrets.get(url.credential_key(), "password");
            if secret.is_none() && prompter.is_tty(&endpoint) {
                // A prompt is pointless when the host cannot be reached at
                // all, so probe before asking for credentials.
                if let (Some(host), Some(port)) =
                    (&url.host, url.effective_port())
                {
                    probe_before_prompt(&endpoint, host, port, prompter)
                        .await?;
                }
                if user.is_none() {
                    user = prompter.prompt_user(&endpoint);
                }
                secret = prompter.prompt_secret(&endpoint);
            }
        }
        let Some(secret) = secret else {
            return Err(ProviderError::AuthRequired { endpoint });
        };
        let creds = Credentials::new(user, Some(secret));
        // The label names the credential source for display and cache
        // naming, the key records it structurally: a profile id may
        // contain `:`, so it must never be re-derived from the label.
        let (label, key) = match &profile {
            Some(p) => (
                p.id.clone(),
                ProviderKey::profile(ProviderType::Ftp, p.id.clone()),
            ),
            None => (
                url.lookup_key(),
                ProviderKey::default_provider(ProviderType::Ftp),
            ),
        };
        Self::build(url, &creds, tls, key, label)
    }

    /// Resolve an SFTP URL: profile store first, then secrets, then prompt
    /// (see [`Provider::resolve`]).
    ///
    /// Authentication is key-based when a `key_file` setting (profile) or
    /// secret resolves, with a password fallback. When neither is available
    /// the resolution still succeeds: at connect time `SftpFs` falls back
    /// to ssh-agent identities and the default identity files in `~/.ssh`.
    async fn resolve_sftp(
        url: &Url,
        store: Option<&ProfileStore>,
        profile_id: Option<&str>,
        secrets: &Secrets,
        prompter: &dyn Prompter,
    ) -> std::result::Result<Self, ProviderError> {
        let endpoint = url.to_string();
        // Step 1: locate the profile that supplies the credentials. An
        // explicit profile that does not describe the endpoint is refused
        // outright instead of silently connecting elsewhere.
        let profile = match (store, profile_id) {
            (Some(store), Some(id)) => match store.get_decrypted(id)? {
                None => {
                    return Err(ProviderError::Profile(
                        ProfileError::NotFound(id.to_owned()),
                    ));
                }
                Some(profile) if profile_matches_endpoint(&profile, url) => {
                    Some(profile)
                }
                Some(_) => {
                    return Err(ProviderError::ProfileMismatch {
                        profile: id.to_owned(),
                        endpoint,
                    });
                }
            },
            (Some(store), None) => auto_match_profile(store, &endpoint, url)?,
            (None, _) => None,
        };
        // Step 2: collect credentials and the key file. SSH encrypts its
        // own transport, so there is no TLS flag to resolve.
        let mut user = None;
        let mut secret = None;
        let mut key_file = None;
        if let Some(profile) = &profile {
            user = profile.setting("username").map(str::to_owned);
            secret = profile.secrets.get("password").map(str::to_owned);
            key_file = profile.setting("key_file").map(PathBuf::from);
        }
        if profile.is_none() {
            // Step 3: environment/keychain fallback, then a one-time TTY
            // prompt. Without a secret or key file the resolution still
            // succeeds: SftpFs falls back to ssh-agent identities and the
            // default identity files in ~/.ssh at connect time. The prompt
            // is skipped when that key-based fallback is available, so a
            // host reachable by key does not ask for a password.
            user = secrets.get(url.credential_key(), "user");
            secret = secrets.get(url.credential_key(), "password");
            if secret.is_none()
                && prompter.is_tty(&endpoint)
                && !key_auth_fallback_available()
            {
                // A prompt is pointless when the host cannot be reached at
                // all, so probe before asking for a password. Whether the
                // server accepts password authentication cannot be checked:
                // russh does not expose the auth methods a server
                // advertises. When a public key is available (the branch
                // skipped above), no probe runs either: the connection is
                // simply tried with the key at connect time.
                if let (Some(host), Some(port)) =
                    (&url.host, url.effective_port())
                {
                    probe_before_prompt(&endpoint, host, port, prompter)
                        .await?;
                }
                if user.is_none() {
                    user = prompter.prompt_user(&endpoint);
                }
                secret = prompter.prompt_secret(&endpoint);
            }
        }
        let (label, key) = match &profile {
            Some(p) => (
                p.id.clone(),
                ProviderKey::profile(ProviderType::Sftp, p.id.clone()),
            ),
            None => (
                url.lookup_key(),
                ProviderKey::default_provider(ProviderType::Sftp),
            ),
        };
        Ok(Self::Sftp(SftpFs::with_key(
            label,
            key,
            Self::sftp_config_from_url(url, user.as_deref(), secret, key_file),
        )))
    }

    /// Build an [`SftpConfig`] from a URL and resolved credentials.
    fn sftp_config_from_url(
        url: &Url,
        user: Option<&str>,
        secret: Option<String>,
        key_file: Option<PathBuf>,
    ) -> SftpConfig {
        SftpConfig {
            host: url.host.clone().unwrap_or_default(),
            port: url.effective_port().unwrap_or(22),
            username: user.unwrap_or_default().to_owned(),
            password: secret,
            key_file,
            // The URL's path selects the scan root, so it must not also
            // become the provider's root prefix.
            root_path: None,
        }
    }

    /// Resolve the TLS flag for an FTP endpoint from a profile's settings,
    /// applying the transport policy that keeps credentials off the wire.
    ///
    /// A profile may only raise security, never lower it: a TLS scheme
    /// (`ftps`) cannot be downgraded ([`ProviderError::TlsDowngrade`]) and a
    /// plaintext endpoint is refused unless the profile opts in with
    /// `allow_insecure = true` ([`ProviderError::PlaintextRefused`]).
    /// Booleans are compared case-insensitively, so `tls = "True"` enables
    /// TLS.
    ///
    /// `profile` is `None` when the endpoint is reached without a profile,
    /// `url_scheme` is the scheme the endpoint is addressed with, and
    /// `endpoint` only names the target in the resulting error.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError`] if the profile's settings would leave the
    /// connection unprotected.
    fn ftp_transport_policy(
        profile: Option<&PlainProfile>,
        url_scheme: &str,
        endpoint: &str,
    ) -> std::result::Result<bool, ProviderError> {
        let is_true = |value: &str| value.eq_ignore_ascii_case("true");
        // A TLS scheme brings protection that a profile may not remove.
        let mut tls = url_scheme == "ftps";
        if let Some(profile) = profile
            && let Some(tls_key) = profile.setting("tls")
        {
            if tls && !is_true(tls_key) {
                return Err(ProviderError::TlsDowngrade {
                    profile: profile.id.clone(),
                    endpoint: endpoint.to_owned(),
                });
            }
            tls = is_true(tls_key);
        }
        // Without TLS the credentials would cross the wire unencrypted, so
        // plaintext endpoints are refused unless a profile explicitly opts
        // in.
        if !tls
            && !profile.is_some_and(|p| {
                p.setting("allow_insecure").is_some_and(is_true)
            })
        {
            return Err(ProviderError::PlaintextRefused {
                endpoint: endpoint.to_owned(),
            });
        }
        Ok(tls)
    }

    /// Construct a provider for `url` with the given credentials and TLS
    /// flag; `key` identifies the provider instance structurally and
    /// `label` names it for display and cache naming.
    fn build(
        url: &Url,
        creds: &Credentials,
        tls: bool,
        key: ProviderKey,
        label: String,
    ) -> std::result::Result<Self, ProviderError> {
        match url.scheme.as_str() {
            Url::LOCAL_SCHEME => {
                Ok(Self::Local(LocalFs::with_key(label, key)))
            }
            "ftp" | "ftps" => {
                let host = url.host.clone().unwrap_or_default();
                let port = url.effective_port().unwrap_or(21);
                Ok(Self::Ftp(FtpFs::with_key(
                    label,
                    key,
                    FtpConfig {
                        host,
                        port,
                        username: creds.user().unwrap_or_default().to_owned(),
                        password: creds
                            .secret()
                            .unwrap_or_default()
                            .to_owned(),
                        tls,
                        // The URL's path selects the scan root, so it must
                        // not also become the provider's root prefix.
                        root_path: None,
                    },
                )))
            }
            "sftp" => Ok(Self::Sftp(SftpFs::with_key(
                label,
                key,
                Self::sftp_config_from_url(
                    url,
                    creds.user(),
                    creds.secret().map(str::to_owned),
                    None,
                ),
            ))),
            // The archive is a local file; opening it reads the central
            // directory eagerly. A zip endpoint *is* its archive, so the
            // provider keys and labels by the canonical archive path
            // rather than by the generic lookup key (the bare `zip`
            // scheme), which would alias the cache keys of every archive.
            Url::ZIP_SCHEME => Ok(Self::Zip(ZipFs::open(&url.path)?)),
            scheme => Err(ProviderError::Unimplemented {
                scheme: scheme.to_owned(),
            }),
        }
    }

    /// Create a new `Provider` from a profile.
    ///
    /// This is a factory method that reads the profile's settings and
    /// secrets to construct the appropriate provider. The profile must carry
    /// plaintext secrets: only a [`PlainProfile`] (see
    /// [`ProfileStore::get_decrypted`]) can supply a usable password.
    ///
    /// Profiles of an unimplemented provider type (S3 and WebDAV) are
    /// refused with [`ProviderError::Unimplemented`]; the profile types
    /// remain loadable and editable, only their backend does not exist
    /// yet.
    ///
    /// # Errors
    ///
    /// Returns an error if required settings are missing or invalid, if the
    /// transport policy refuses an FTP profile that would connect in
    /// plaintext, or if the profile's provider type has no implementation
    /// yet.
    pub fn from_profile(
        profile: &PlainProfile,
    ) -> std::result::Result<Self, ProviderError> {
        let label = profile.id.clone();
        // A provider built from a profile keys by that profile, whatever
        // the provider type: the id is recorded verbatim, never re-derived
        // from the label (issue #153).
        let key = ProviderKey::profile(profile.provider_type, &profile.id);
        match profile.provider_type {
            ProviderType::Local => {
                // Local providers don't need a profile; the root_path
                // setting can override the working directory.
                Ok(Self::Local(LocalFs::with_key(label, key)))
            }
            ProviderType::Ftp => {
                let host = profile
                    .setting("host")
                    .ok_or_else(|| ProfileError::NotFound(profile.id.clone()))?
                    .to_string();
                let port: u16 = profile
                    .setting("port")
                    .unwrap_or("21")
                    .parse::<u16>()
                    .map_err(|e| ProfileError::Toml(e.to_string()))?;
                let username =
                    profile.setting("username").unwrap_or("").to_string();
                let password =
                    profile.secrets.get("password").unwrap_or("").to_string();
                // A profile must not be able to bypass the transport policy
                // that `resolve` applies, so the TLS flag comes from the
                // shared helper rather than from a plain setting lookup.
                let endpoint = format!("ftp://{host}:{port}");
                let tls = Self::ftp_transport_policy(
                    Some(profile),
                    profile.provider_type.scheme(),
                    &endpoint,
                )?;
                let root_path =
                    profile.setting("root_path").map(PathBuf::from);

                Ok(Self::Ftp(FtpFs::with_key(
                    label,
                    key,
                    FtpConfig {
                        host,
                        port,
                        username,
                        password,
                        tls,
                        root_path,
                    },
                )))
            }
            ProviderType::Sftp => {
                let host = profile
                    .setting("host")
                    .ok_or_else(|| ProfileError::NotFound(profile.id.clone()))?
                    .to_string();
                let port: u16 = profile
                    .setting("port")
                    .unwrap_or("22")
                    .parse::<u16>()
                    .map_err(|e| ProfileError::Toml(e.to_string()))?;
                let username =
                    profile.setting("username").unwrap_or("").to_string();
                let password =
                    profile.secrets.get("password").map(String::from);
                let key_file = profile.setting("key_file").map(PathBuf::from);
                let root_path =
                    profile.setting("root_path").map(PathBuf::from);

                Ok(Self::Sftp(SftpFs::with_key(
                    label,
                    key,
                    SftpConfig {
                        host,
                        port,
                        username,
                        password,
                        key_file,
                        root_path,
                    },
                )))
            }
            // The S3 and WebDAV backends are scaffolding only: every I/O
            // method would panic, so a profile of these types is refused
            // instead of yielding a provider.
            ProviderType::S3 | ProviderType::WebDav => {
                Err(ProviderError::Unimplemented {
                    scheme: profile.provider_type.scheme().to_owned(),
                })
            }
            ProviderType::Zip => {
                // A zip profile points at a local archive file.
                let archive = profile.setting("archive").ok_or_else(|| {
                    ProfileError::NotFound(profile.id.clone())
                })?;
                let fs =
                    ZipFs::with_key(label, key, archive).map_err(|e| {
                        ProfileError::Io(std::io::Error::other(e.to_string()))
                    })?;
                Ok(Self::Zip(fs))
            }
        }
    }
}

impl std::fmt::Debug for Provider {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Local(_) => f.debug_tuple("Provider::Local").finish(),
            Self::Ftp(_) => f.debug_tuple("Provider::Ftp").finish(),
            Self::Sftp(_) => f.debug_tuple("Provider::Sftp").finish(),
            Self::Zip(_) => f.debug_tuple("Provider::Zip").finish(),
        }
    }
}

/// Map a URL scheme to the provider type that would service it, `None`
/// for schemes with no backend at all.
///
/// Used to derive the [`ProviderKey`] of a URL-resolved provider; the
/// unimplemented schemes (S3, WebDAV) map to their types and are refused
/// later by [`Provider::build`].
fn provider_type_for_url(url: &Url) -> Option<ProviderType> {
    match url.scheme.as_str() {
        Url::LOCAL_SCHEME => Some(ProviderType::Local),
        "ftp" | "ftps" => Some(ProviderType::Ftp),
        "sftp" => Some(ProviderType::Sftp),
        "s3" => Some(ProviderType::S3),
        "webdav" | "webdavs" => Some(ProviderType::WebDav),
        Url::ZIP_SCHEME => Some(ProviderType::Zip),
        _ => None,
    }
}

/// How long the pre-prompt reachability probe waits for a TCP connection.
const REACHABILITY_TIMEOUT: Duration = Duration::from_secs(5);

/// Probe reachability using the path appropriate to `prompter`.
///
/// Terminal prompts already block the calling thread while reading input,
/// so they may use the blocking probe. Non-blocking prompters such as the
/// GUI dialog must use the async probe so resolution yields while waiting.
async fn probe_before_prompt(
    endpoint: &str,
    host: &str,
    port: u16,
    prompter: &dyn Prompter,
) -> std::result::Result<(), ProviderError> {
    if prompter.is_terminal_prompt() {
        probe_reachable_blocking(endpoint, host, port)
    } else {
        probe_reachable(endpoint, host, port).await
    }
}

/// Async probe whether `host` accepts TCP connections on `port`.
///
/// Prompting for credentials is pointless when the endpoint cannot be
/// reached at all, so this runs right before any interactive prompt. The
/// probe is a plain TCP connect: it verifies reachability only, not that
/// the service on `port` speaks the expected protocol. DNS resolution and
/// the connection share one timeout budget.
async fn probe_reachable(
    endpoint: &str,
    host: &str,
    port: u16,
) -> std::result::Result<(), ProviderError> {
    let unreachable = |reason: String| ProviderError::Unreachable {
        endpoint: endpoint.to_owned(),
        reason,
    };
    let probe = async {
        let mut addrs = tokio::net::lookup_host((host, port))
            .await
            .map_err(|e| unreachable(e.to_string()))?;
        let addr = addrs
            .next()
            .ok_or_else(|| unreachable("no addresses found".to_owned()))?;
        tokio::net::TcpStream::connect(addr)
            .await
            .map(|_| ())
            .map_err(|e| unreachable(e.to_string()))
    };
    tokio::time::timeout(REACHABILITY_TIMEOUT, probe)
        .await
        .map_err(|_| unreachable("timed out".to_owned()))?
}

/// Blocking probe whether `host` accepts TCP connections on `port`.
///
/// Only the terminal-prompt path uses this, because the prompt itself
/// already blocks the calling thread.
fn probe_reachable_blocking(
    endpoint: &str,
    host: &str,
    port: u16,
) -> std::result::Result<(), ProviderError> {
    let unreachable = |reason: String| ProviderError::Unreachable {
        endpoint: endpoint.to_owned(),
        reason,
    };
    // `connect_timeout` takes a single resolved address, so resolve the
    // host (DNS included) first and probe the first address.
    let addr = (host, port)
        .to_socket_addrs()
        .map_err(|e| unreachable(e.to_string()))?
        .next()
        .ok_or_else(|| unreachable("no addresses found".to_owned()))?;
    TcpStream::connect_timeout(&addr, REACHABILITY_TIMEOUT)
        .map(|_| ())
        .map_err(|e| unreachable(e.to_string()))
}

/// Auto-match: find the profile in `store` that supplies the credentials
/// for `url`, `None` when no profile matches.
///
/// Matching is two-stage so that unrelated profiles are never decrypted:
/// first the candidates whose settings (provider type, host, port)
/// describe the endpoint are selected from the encrypted listing, then
/// only those candidates are decrypted. A candidate that fails to decrypt
/// is skipped in favor of the next one; if every candidate fails, the
/// first failure is returned so a broken profile surfaces as an error
/// instead of an unexplained fallback to the secret lookup and prompting.
///
/// An auto-match that matches more than one profile is refused with
/// [`ProviderError::AmbiguousProfile`] instead of silently taking the
/// first match in store order: the order of the store file is not a
/// credential decision, and picking by order lets two URL spellings of
/// the same endpoint (e.g. `ftp://host` and `ftp://host:21`, which match
/// profile ports differently) resolve against different accounts.
fn auto_match_profile(
    store: &ProfileStore,
    endpoint: &str,
    url: &Url,
) -> std::result::Result<Option<PlainProfile>, ProviderError> {
    let mut matching = Vec::new();
    let mut failure = None;
    for candidate in store
        .list()?
        .into_iter()
        .filter(|p| profile_matches_endpoint(p, url))
    {
        match store.get_decrypted(&candidate.id) {
            Ok(Some(profile)) => matching.push(profile),
            // The profile vanished between listing and decrypting (the
            // store is re-read per lookup), so there is nothing to use.
            Ok(None) => {}
            Err(error) => {
                failure.get_or_insert(error);
            }
        }
    }
    if matching.len() > 1 {
        return Err(ProviderError::AmbiguousProfile {
            endpoint: endpoint.to_owned(),
            profiles: matching.iter().map(|p| p.id.clone()).collect(),
        });
    }
    if let Some(profile) = matching.pop() {
        return Ok(Some(profile));
    }
    failure.map_or(Ok(None), |error| Err(ProviderError::Profile(error)))
}

/// Check whether `profile` describes the endpoint addressed by `url`.
///
/// The provider type and host must match; an explicit port in the URL must
/// equal an explicit `port` setting of the profile (a profile without a
/// `port` setting matches any port, since the port only distinguishes
/// endpoints on the same host).
fn profile_matches_endpoint<S: SecretState>(
    profile: &Profile<S>,
    url: &Url,
) -> bool {
    let type_ok = match url.scheme.as_str() {
        "ftp" | "ftps" => matches!(profile.provider_type, ProviderType::Ftp),
        "sftp" => matches!(profile.provider_type, ProviderType::Sftp),
        "s3" => matches!(profile.provider_type, ProviderType::S3),
        "webdav" | "webdavs" => {
            matches!(profile.provider_type, ProviderType::WebDav)
        }
        _ => false,
    };
    if !type_ok {
        return false;
    }
    if profile.setting("host") != url.host.as_deref() {
        return false;
    }
    match (
        url.port,
        profile.setting("port").and_then(|p| p.parse::<u16>().ok()),
    ) {
        (Some(url_port), Some(profile_port)) => url_port == profile_port,
        _ => true,
    }
}

// ---------------------------------------------------------------------------
// NodeFileSystem implementation
// ---------------------------------------------------------------------------

/// Dispatch a [`NodeFileSystem`] method to every [`Provider`] variant.
macro_rules! dispatch_provider {
    (async $self:ident, $method:ident($($arg:expr),*)) => {
        match $self {
            Self::Local(p) => p.$method($($arg),*).await,
            Self::Ftp(p) => p.$method($($arg),*).await,
            Self::Sftp(p) => p.$method($($arg),*).await,
            Self::Zip(p) => p.$method($($arg),*).await,
        }
    };
    ($self:ident, $method:ident($($arg:expr),*)) => {
        match $self {
            Self::Local(p) => p.$method($($arg),*),
            Self::Ftp(p) => p.$method($($arg),*),
            Self::Sftp(p) => p.$method($($arg),*),
            Self::Zip(p) => p.$method($($arg),*),
        }
    };
}

#[async_trait]
impl NodeFileSystem for Provider {
    type FsId = u64;
    type Nid = u64;

    fn id(&self) -> FileSystemId<Self::FsId> {
        dispatch_provider!(self, id())
    }

    fn label(&self) -> &str {
        dispatch_provider!(self, label())
    }

    fn is_local(&self) -> bool {
        dispatch_provider!(self, is_local())
    }

    fn scan_warnings(&self) -> Vec<ScanWarning> {
        self.rejected_entries()
            .iter()
            .map(|entry| ScanWarning {
                provider: self.label().to_owned(),
                entry: entry.clone(),
            })
            .collect()
    }

    async fn resolve_path(&self, path: &Path) -> Result<NodeId<Self::Nid>> {
        dispatch_provider!(async self, resolve_path(path))
    }

    async fn resolve_symlink(
        &self,
        id: NodeId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>> {
        dispatch_provider!(async self, resolve_symlink(id))
    }

    fn get_node(&self, id: NodeId<Self::Nid>) -> Result<Arc<Node>> {
        dispatch_provider!(self, get_node(id))
    }

    fn node_metadata(&self, id: NodeId<Self::Nid>) -> Result<Metadata> {
        dispatch_provider!(self, node_metadata(id))
    }

    fn set_node_hash(
        &self,
        id: NodeId<Self::Nid>,
        hash: String,
    ) -> Result<()> {
        dispatch_provider!(self, set_node_hash(id, hash))
    }

    async fn read_dir_node(&self, id: DirId<Self::Nid>) -> Result<()> {
        dispatch_provider!(async self, read_dir_node(id))
    }

    async fn open_node(
        &self,
        id: FileId<Self::Nid>,
        mode: OpenMode,
    ) -> Result<Box<dyn FsFile>> {
        dispatch_provider!(async self, open_node(id, mode))
    }

    async fn read_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Bytes> {
        dispatch_provider!(async self, read_node(id, range))
    }

    async fn read_stream_node(
        &self,
        id: FileId<Self::Nid>,
        range: Option<Range<u64>>,
    ) -> Result<Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>> {
        dispatch_provider!(async self, read_stream_node(id, range))
    }
}

// ---------------------------------------------------------------------------
// WritableFileSystem implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl WritableFileSystem for Provider {
    fn check_writable(&self, operation: FsOperation) -> Result<()> {
        self.writable(operation).map(|_| ())
    }

    async fn create_file(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<FileId<Self::Nid>> {
        self.writable(FsOperation::CreateFile)?
            .create_file(parent, name)
            .await
    }

    async fn create_dir_node(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
    ) -> Result<DirId<Self::Nid>> {
        self.writable(FsOperation::CreateDir)?
            .create_dir_node(parent, name)
            .await
    }

    async fn create_symlink(
        &self,
        parent: DirId<Self::Nid>,
        name: &OsStr,
        target: &Path,
    ) -> Result<NodeId<Self::Nid>> {
        self.writable(FsOperation::CreateSymlink)?
            .create_symlink(parent, name, target)
            .await
    }

    async fn write_node(
        &self,
        id: FileId<Self::Nid>,
        data: Bytes,
    ) -> Result<()> {
        self.writable(FsOperation::Write)?
            .write_node(id, data)
            .await
    }

    async fn write_stream_node(
        &self,
        id: FileId<Self::Nid>,
        chunks: Pin<Box<dyn Stream<Item = Result<Bytes>> + Send>>,
    ) -> Result<()> {
        self.writable(FsOperation::Write)?
            .write_stream_node(id, chunks)
            .await
    }

    async fn flush_node(&self, id: FileId<Self::Nid>) -> Result<()> {
        self.writable(FsOperation::Flush)?.flush_node(id).await
    }

    async fn remove_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        self.writable(FsOperation::Remove)?.remove_node(id).await
    }

    async fn remove_all_node(&self, id: NodeId<Self::Nid>) -> Result<()> {
        self.writable(FsOperation::Remove)?
            .remove_all_node(id)
            .await
    }

    async fn rename_node(
        &self,
        id: NodeId<Self::Nid>,
        new_name: &OsStr,
    ) -> Result<()> {
        self.writable(FsOperation::Rename)?
            .rename_node(id, new_name)
            .await
    }

    async fn set_mtime(
        &self,
        id: NodeId<Self::Nid>,
        modified: DateTime<Utc>,
    ) -> Result<()> {
        self.writable(FsOperation::SetMtime)?
            .set_mtime(id, modified)
            .await
    }

    async fn exchange_node(
        &self,
        a: NodeId<Self::Nid>,
        b: NodeId<Self::Nid>,
    ) -> Result<()> {
        self.writable(FsOperation::Exchange)?
            .exchange_node(a, b)
            .await
    }

    async fn copy_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
        options: &CopyOptions,
    ) -> Result<NodeId<Self::Nid>> {
        self.writable(FsOperation::Copy)?
            .copy_node(src, dst, options)
            .await
    }

    async fn move_node(
        &self,
        src: NodeId<Self::Nid>,
        dst: DirId<Self::Nid>,
    ) -> Result<NodeId<Self::Nid>> {
        self.writable(FsOperation::Move)?.move_node(src, dst).await
    }
}

// ---------------------------------------------------------------------------
// Provider registry
// ---------------------------------------------------------------------------

/// Stores and manages filesystem provider instances.
///
/// Providers are stored as [`Arc<Provider>`] and can be looked up by their
/// filesystem ID. The registry also supports creating new providers from
/// connection profiles.
///
/// # Thread safety
///
/// This type is `Send + Sync` and can be shared across threads.
pub struct ProviderRegistry {
    /// Map from filesystem ID to provider instance.
    providers: parking_lot::RwLock<HashMap<u64, Arc<Provider>>>,
}

impl ProviderRegistry {
    /// Create a new empty registry.
    pub fn new() -> Self {
        Self {
            providers: parking_lot::RwLock::new(HashMap::new()),
        }
    }

    /// Register a provider instance.
    ///
    /// If a provider with the same filesystem ID is already registered, it
    /// will be replaced.
    pub fn register(&self, provider: Arc<Provider>) {
        let id = *provider.id().get();
        self.providers.write().insert(id, provider);
    }

    /// Look up a provider by filesystem ID.
    ///
    /// Returns `None` if no provider with the given ID is registered.
    pub fn get(&self, id: &FileSystemId<u64>) -> Option<Arc<Provider>> {
        self.providers.read().get(id.get()).cloned()
    }

    /// Look up a provider by filesystem ID, creating one from the given
    /// profile if it doesn't exist yet.
    ///
    /// The created provider is cached in the registry so subsequent lookups
    /// return the same instance.
    pub async fn get_or_create(
        &self,
        id: &FileSystemId<u64>,
        profile: &PlainProfile,
    ) -> std::result::Result<Arc<Provider>, ProviderError> {
        // Check cache first.
        if let Some(provider) = self.get(id) {
            return Ok(provider);
        }

        // Create from profile.
        let provider = Arc::new(Provider::from_profile(profile)?);
        let provider_id = *provider.id().get();

        // Only cache if the ID matches (it should, since providers derive
        // their ID from their config, not from the profile ID).
        self.providers.write().insert(provider_id, provider.clone());

        // If the requested ID doesn't match the created provider's ID,
        // also cache under the requested ID so lookups by profile-derived
        // ID still work.
        if provider_id != *id.get() {
            self.providers.write().insert(*id.get(), provider.clone());
        }

        Ok(provider)
    }

    /// Remove a provider from the registry by filesystem ID.
    pub fn unregister(&self, id: &FileSystemId<u64>) {
        self.providers.write().remove(id.get());
    }

    /// List all registered providers.
    pub fn list(&self) -> Vec<Arc<Provider>> {
        self.providers.read().values().cloned().collect()
    }

    /// Check if a provider is registered.
    pub fn contains(&self, id: &FileSystemId<u64>) -> bool {
        self.providers.read().contains_key(id.get())
    }
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use tempfile::tempdir;
    use zeroize::Zeroizing;

    use super::*;
    use crate::{
        hash::{ContentCache, ContentId},
        profile::{PlainProfile, Profile, ProfileStore},
        secrets::{NullPrompter, Prompter, Secrets},
        url::Url,
    };

    fn block_on<F: std::future::Future>(future: F) -> F::Output {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("tokio runtime")
            .block_on(future)
    }

    fn local_profile() -> PlainProfile {
        Profile::new("test-local", ProviderType::Local)
    }

    fn ftp_profile() -> PlainProfile {
        let mut profile = Profile::new("test-ftp", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("port".into(), "21".into());
        profile.set_setting("username".into(), "user".into());
        profile.secrets.set("password".into(), "pass".into());
        profile
    }

    /// An FTP profile that satisfies the transport policy, for tests about
    /// something other than the transport itself.
    fn secure_ftp_profile() -> PlainProfile {
        let mut profile = ftp_profile();
        profile.set_setting("tls".into(), "true".into());
        profile
    }

    fn sftp_profile() -> PlainProfile {
        let mut profile = Profile::new("test-sftp", ProviderType::Sftp);
        profile.set_setting("host".into(), "sftp.example.com".into());
        profile.set_setting("port".into(), "22".into());
        profile.set_setting("username".into(), "user".into());
        profile.secrets.set("password".into(), "pass".into());
        profile
    }

    fn s3_profile() -> PlainProfile {
        let mut profile = Profile::new("test-s3", ProviderType::S3);
        profile.set_setting("region".into(), "us-east-1".into());
        profile.set_setting("bucket".into(), "my-bucket".into());
        profile
    }

    fn webdav_profile() -> PlainProfile {
        let mut profile = Profile::new("test-webdav", ProviderType::WebDav);
        profile
            .set_setting("base_url".into(), "https://dav.example.com/".into());
        profile.set_setting("tls".into(), "true".into());
        profile
    }

    #[test]
    fn provider_type_from_variant() {
        let local = Provider::Local(LocalFs::new("test"));
        assert_eq!(local.provider_type(), ProviderType::Local);

        let ftp = Provider::Ftp(FtpFs::new(
            "test",
            FtpConfig {
                host: "host".into(),
                port: 21,
                username: "u".into(),
                password: "p".into(),
                tls: false,
                root_path: None,
            },
        ));
        assert_eq!(ftp.provider_type(), ProviderType::Ftp);

        let sftp = Provider::Sftp(SftpFs::new(
            "test",
            SftpConfig {
                host: "host".into(),
                port: 22,
                username: "u".into(),
                password: Some("p".into()),
                key_file: None,
                root_path: None,
            },
        ));
        assert_eq!(sftp.provider_type(), ProviderType::Sftp);

        let dir = tempdir().unwrap();
        let zip =
            Provider::Zip(ZipFs::open(write_test_zip(dir.path())).unwrap());
        assert_eq!(zip.provider_type(), ProviderType::Zip);
    }

    #[test]
    fn provider_id_from_bare_path() {
        let url = Url::from_path(Path::new("./src"));
        let provider =
            Provider::from_url(&url, &Credentials::default()).unwrap();
        // A bare-path provider carries the bare scheme as its label, so
        // it identifies as the default local provider.
        assert_eq!(provider.provider_id(), ProviderId::local());
    }

    #[test]
    fn provider_id_from_url_without_profile() {
        let url = Url::parse("ftp://ftp.example.com:21/pub").unwrap();
        let creds =
            Credentials::new(Some("user".to_owned()), Some("pass".to_owned()));
        let provider = Provider::from_url(&url, &creds).unwrap();
        // The label is the URL's lookup key, which names the endpoint but
        // no profile, so the provider identifies as the default ftp one.
        assert_eq!(provider.provider_id(), ProviderId::new("ftp", None));
    }

    #[test]
    fn provider_id_from_profile_carries_profile_id() {
        let ftp = Provider::from_profile(&secure_ftp_profile()).unwrap();
        assert_eq!(
            ftp.provider_id(),
            ProviderId::new("ftp", Some("test-ftp".to_owned()))
        );

        let sftp = Provider::from_profile(&sftp_profile()).unwrap();
        assert_eq!(
            sftp.provider_id(),
            ProviderId::new("sftp", Some("test-sftp".to_owned()))
        );
    }

    #[test]
    fn a_profile_id_with_a_colon_is_still_recognised_as_a_profile() {
        // Regression test for issue #153: a profile id containing a `:`
        // (e.g. `work:ftp`) used to be misread as an endpoint lookup
        // key, making the provider look like the default endpoint of
        // its scheme.
        let mut profile = secure_ftp_profile();
        profile.id = "work:ftp".into();
        let provider = Provider::from_profile(&profile).unwrap();
        assert_eq!(provider.label(), "work:ftp");
        assert_eq!(
            provider.provider_id(),
            ProviderId::new("ftp", Some("work:ftp".to_owned()))
        );

        let mut profile = sftp_profile();
        profile.id = "home:22".into();
        let provider = Provider::from_profile(&profile).unwrap();
        assert_eq!(
            provider.provider_id(),
            ProviderId::new("sftp", Some("home:22".to_owned()))
        );
    }

    #[test]
    fn a_zip_provider_label_is_not_mistaken_for_a_profile_id() {
        // Regression test for issue #153: the archive label of a
        // URL-resolved zip provider (`zip:/path/a.zip`) contains a `:`
        // but names no profile, while a zip profile keeps its id even
        // when the id contains a `:`.
        let dir = tempfile::tempdir().unwrap();
        let zip_path = write_test_zip(dir.path());

        let provider = Provider::Zip(ZipFs::open(&zip_path).unwrap());
        let id = provider.provider_id();
        assert_eq!(id.scheme, "zip");
        assert_eq!(id.profile, None);

        let mut profile = Profile::new("books:2024.zip", ProviderType::Zip);
        profile.set_setting("archive".into(), zip_path.display().to_string());
        let provider = Provider::from_profile(&profile).unwrap();
        assert_eq!(
            provider.provider_id(),
            ProviderId::new("zip", Some("books:2024.zip".to_owned()))
        );
    }

    #[tokio::test]
    async fn zip_provider_writes_are_refused() {
        let dir = tempdir().unwrap();
        let provider =
            Provider::Zip(ZipFs::open(write_test_zip(dir.path())).unwrap());
        let root = provider.resolve_path(Path::new("/")).await.unwrap();
        let root_dir = DirId::new(*root.get());

        let err = provider
            .create_file(root_dir, OsStr::new("new.txt"))
            .await
            .unwrap_err();
        match err {
            FsError::Io {
                operation, message, ..
            } => {
                assert_eq!(operation, FsOperation::CreateFile);
                assert!(message.contains("read-only"));
            }
            other => panic!("expected an Io read-only error, got {other:?}"),
        }
        let err = provider.remove_node(root).await.unwrap_err();
        assert!(matches!(err, FsError::Io { .. }));
        let hello = provider
            .resolve_path(Path::new("/hello.txt"))
            .await
            .unwrap();
        let err = provider
            .rename_node(hello, OsStr::new("x.txt"))
            .await
            .unwrap_err();
        assert!(matches!(err, FsError::Io { .. }));
        let err = provider.set_mtime(hello, Utc::now()).await.unwrap_err();
        match err {
            FsError::Io {
                operation, message, ..
            } => {
                assert_eq!(operation, FsOperation::SetMtime);
                assert!(message.contains("read-only"));
            }
            other => panic!("expected an Io read-only error, got {other:?}"),
        }
        let err = provider.exchange_node(hello, root).await.unwrap_err();
        match err {
            FsError::Io {
                operation, message, ..
            } => {
                assert_eq!(operation, FsOperation::Exchange);
                assert!(message.contains("read-only"));
            }
            other => panic!("expected an Io read-only error, got {other:?}"),
        }

        // The capability hook reports the same centralized read-only error.
        let err = provider.check_writable(FsOperation::Write).unwrap_err();
        match err {
            FsError::Io {
                operation, message, ..
            } => {
                assert_eq!(operation, FsOperation::Write);
                assert!(message.contains("read-only"));
            }
            other => panic!("expected an Io read-only error, got {other:?}"),
        }
    }

    #[test]
    fn from_profile_local() {
        let profile = local_profile();
        let provider = Provider::from_profile(&profile).unwrap();
        assert_eq!(provider.provider_type(), ProviderType::Local);
        assert_eq!(provider.label(), "test-local");
    }

    #[test]
    fn from_profile_ftp() {
        let profile = secure_ftp_profile();
        let provider = Provider::from_profile(&profile).unwrap();
        assert_eq!(provider.provider_type(), ProviderType::Ftp);
        assert_eq!(provider.label(), "test-ftp");
    }

    /// A profile without any transport opt-in must not yield a plaintext FTP
    /// provider through `from_profile` either: the credentials would cross
    /// the wire unencrypted (same policy as `resolve_ftp`).
    #[test]
    fn from_profile_ftp_refuses_plaintext_without_opt_in() {
        let error = Provider::from_profile(&ftp_profile()).unwrap_err();
        assert!(
            matches!(error, ProviderError::PlaintextRefused { .. }),
            "expected a plaintext refusal, got {error}"
        );
    }

    /// An explicit `tls = false` is a plaintext connection, so it needs the
    /// opt-in just like an absent `tls` key.
    #[test]
    fn from_profile_ftp_refuses_tls_false_without_opt_in() {
        let mut profile = ftp_profile();
        profile.set_setting("tls".into(), "false".into());
        let error = Provider::from_profile(&profile).unwrap_err();
        assert!(
            matches!(error, ProviderError::PlaintextRefused { .. }),
            "expected a plaintext refusal, got {error}"
        );
    }

    /// The `tls` key is parsed case-insensitively, so `"True"` enables TLS
    /// instead of silently falling back to plaintext.
    #[test]
    fn from_profile_ftp_parses_tls_case_insensitively() {
        let mut profile = ftp_profile();
        profile.set_setting("tls".into(), "True".into());
        let provider = Provider::from_profile(&profile).unwrap();
        assert!(
            ftp_config(&provider).tls,
            "`tls = \"True\"` must enable TLS"
        );
    }

    /// An explicit opt-in keeps the plaintext profile usable, mirroring
    /// `resolve_ftp`.
    #[test]
    fn from_profile_ftp_allows_plaintext_with_opt_in() {
        let mut profile = ftp_profile();
        profile.set_setting("allow_insecure".into(), "true".into());
        let provider = Provider::from_profile(&profile).unwrap();
        assert!(!ftp_config(&provider).tls);
    }

    #[test]
    fn from_profile_sftp() {
        let profile = sftp_profile();
        let provider = Provider::from_profile(&profile).unwrap();
        assert_eq!(provider.provider_type(), ProviderType::Sftp);
        assert_eq!(provider.label(), "test-sftp");
    }

    #[test]
    fn from_profile_s3_is_unimplemented() {
        // The S3 backend is only scaffolding, so a complete profile must
        // not yield a provider whose every I/O method would panic.
        let error = Provider::from_profile(&s3_profile()).unwrap_err();
        assert!(
            matches!(&error, ProviderError::Unimplemented { scheme } if scheme
                == "s3"),
            "unexpected error for an S3 profile: {error}"
        );
    }

    #[test]
    fn from_profile_webdav_is_unimplemented() {
        let error = Provider::from_profile(&webdav_profile()).unwrap_err();
        assert!(
            matches!(&error, ProviderError::Unimplemented { scheme } if scheme
                == "webdav"),
            "unexpected error for a WebDAV profile: {error}"
        );
    }

    #[test]
    fn from_profile_ftp_missing_host_fails() {
        let profile = Profile::new("bad-ftp", ProviderType::Ftp);
        let result = Provider::from_profile(&profile);
        assert!(result.is_err());
    }

    #[test]
    fn from_profile_sftp_missing_host_fails() {
        let profile = Profile::new("bad-sftp", ProviderType::Sftp);
        let result = Provider::from_profile(&profile);
        assert!(result.is_err());
    }

    /// A prompter that records how often it was asked for credentials.
    #[derive(Default)]
    struct RecordingPrompter {
        user_prompts: AtomicUsize,
        secret_prompts: AtomicUsize,
    }

    impl Prompter for RecordingPrompter {
        fn is_tty(&self, _endpoint: &str) -> bool {
            true
        }

        fn is_terminal_prompt(&self) -> bool {
            true
        }

        fn prompt_user(&self, _endpoint: &str) -> Option<String> {
            self.user_prompts.fetch_add(1, Ordering::SeqCst);
            None
        }

        fn prompt_secret(&self, _endpoint: &str) -> Option<String> {
            self.secret_prompts.fetch_add(1, Ordering::SeqCst);
            None
        }
    }

    /// A prompter that answers immediately from fixed credentials, like
    /// the GUI's dialog-backed prompter after the user has confirmed.
    struct NonBlockingPrompter;

    impl Prompter for NonBlockingPrompter {
        fn is_tty(&self, _endpoint: &str) -> bool {
            true
        }

        fn prompt_user(&self, _endpoint: &str) -> Option<String> {
            Some("user".to_owned())
        }

        fn prompt_secret(&self, _endpoint: &str) -> Option<String> {
            Some("secret".to_owned())
        }
    }

    /// Resolve an SFTP URL with a recording prompter under a controlled
    /// `HOME`, `SSH_AUTH_SOCK`, and credential environment, keeping the test
    /// independent of the developer's own ssh setup. A live local listener
    /// stands in for the SSH server so the pre-prompt reachability probe
    /// succeeds.
    fn resolve_sftp_controlled(
        home: &Path,
        agent_sock: Option<&Path>,
        prompter: &RecordingPrompter,
    ) -> Provider {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = Url::parse(&format!("sftp://127.0.0.1:{port}/pub")).unwrap();
        let secrets = Secrets::with_keychain(false);
        temp_env::with_vars(
            [
                ("HOME", Some(home)),
                ("SSH_AUTH_SOCK", agent_sock),
                // Keep a developer's own credentials out of the lookup.
                ("COCOMO_SFTP_USER", None),
                ("COCOMO_SFTP_PASSWORD", None),
            ],
            || {
                block_on(Provider::resolve_sftp(
                    &url, None, None, &secrets, prompter,
                ))
                .unwrap()
            },
        )
    }

    #[test]
    fn sftp_resolve_skips_prompt_when_default_identity_exists() {
        let home = tempdir().unwrap();
        fs_err::create_dir_all(home.path().join(".ssh")).unwrap();
        fs_err::write(home.path().join(".ssh/id_ed25519"), "key").unwrap();
        let prompter = RecordingPrompter::default();
        let provider = resolve_sftp_controlled(home.path(), None, &prompter);
        assert!(matches!(provider, Provider::Sftp(_)));
        assert_eq!(prompter.user_prompts.load(Ordering::SeqCst), 0);
        assert_eq!(prompter.secret_prompts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn sftp_resolve_skips_prompt_when_agent_available() {
        let home = tempdir().unwrap();
        let prompter = RecordingPrompter::default();
        let provider = resolve_sftp_controlled(
            home.path(),
            Some(Path::new("/tmp/agent.sock")),
            &prompter,
        );
        assert!(matches!(provider, Provider::Sftp(_)));
        assert_eq!(prompter.user_prompts.load(Ordering::SeqCst), 0);
        assert_eq!(prompter.secret_prompts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn sftp_resolve_prompts_when_no_key_fallback() {
        let home = tempdir().unwrap();
        let prompter = RecordingPrompter::default();
        let provider = resolve_sftp_controlled(home.path(), None, &prompter);
        assert!(matches!(provider, Provider::Sftp(_)));
        assert_eq!(prompter.user_prompts.load(Ordering::SeqCst), 1);
        assert_eq!(prompter.secret_prompts.load(Ordering::SeqCst), 1);
    }

    /// Bind a loopback listener and return its port, keeping the listener
    /// alive for the duration of the test so the reachability probe
    /// succeeds.
    fn reachable_loopback_port() -> (std::net::TcpListener, u16) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// A just-released loopback port is refused immediately, so the probe
    /// fails fast instead of waiting out its timeout.
    fn refused_loopback_port() -> u16 {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        port
    }

    #[test]
    fn sftp_resolve_unreachable_host_fails_before_prompt() {
        let home = tempdir().unwrap();
        let port = refused_loopback_port();
        let url = Url::parse(&format!("sftp://127.0.0.1:{port}/pub")).unwrap();
        let prompter = RecordingPrompter::default();
        let error = temp_env::with_vars(
            [
                ("HOME", Some(home.path())),
                ("SSH_AUTH_SOCK", None),
                ("COCOMO_SFTP_USER", None),
                ("COCOMO_SFTP_PASSWORD", None),
            ],
            || {
                block_on(Provider::resolve_sftp(
                    &url,
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &prompter,
                ))
                .unwrap_err()
            },
        );
        assert!(matches!(error, ProviderError::Unreachable { .. }));
        // The probe must fail before any credential is asked.
        assert_eq!(prompter.user_prompts.load(Ordering::SeqCst), 0);
        assert_eq!(prompter.secret_prompts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ftp_resolve_unreachable_host_fails_before_prompt() {
        let port = refused_loopback_port();
        let url = Url::parse(&format!("ftps://127.0.0.1:{port}/pub")).unwrap();
        let prompter = RecordingPrompter::default();
        let error = temp_env::with_vars(
            vec![
                ("COCOMO_FTP_USER", None::<&str>),
                ("COCOMO_FTP_PASSWORD", None::<&str>),
            ],
            || {
                block_on(Provider::resolve_ftp(
                    &url,
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &prompter,
                ))
                .unwrap_err()
            },
        );
        assert!(matches!(error, ProviderError::Unreachable { .. }));
        // The probe must fail before any credential is asked.
        assert_eq!(prompter.user_prompts.load(Ordering::SeqCst), 0);
        assert_eq!(prompter.secret_prompts.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn ftp_resolve_prompts_when_reachable() {
        let (_listener, port) = reachable_loopback_port();
        let url = Url::parse(&format!("ftps://127.0.0.1:{port}/pub")).unwrap();
        let prompter = RecordingPrompter::default();
        // The recording prompter answers nothing, so the run still fails
        // with AuthRequired - but only after both prompts were asked.
        let error = temp_env::with_vars(
            vec![
                ("COCOMO_FTP_USER", None::<&str>),
                ("COCOMO_FTP_PASSWORD", None::<&str>),
            ],
            || {
                block_on(Provider::resolve_ftp(
                    &url,
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &prompter,
                ))
                .unwrap_err()
            },
        );
        assert!(matches!(error, ProviderError::AuthRequired { .. }));
        assert_eq!(prompter.user_prompts.load(Ordering::SeqCst), 1);
        assert_eq!(prompter.secret_prompts.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn resolution_yields_while_probing_reachability() {
        let listener = std::net::TcpListener::bind("localhost:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = Url::parse(&format!("ftps://localhost:{port}/pub")).unwrap();
        let prompter = NonBlockingPrompter;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .max_blocking_threads(1)
            .build()
            .expect("tokio runtime");
        temp_env::with_vars(
            [
                ("COCOMO_FTP_USER", None::<&str>),
                ("COCOMO_FTP_PASSWORD", None::<&str>),
            ],
            || {
                rt.block_on(async {
                    // Occupy the sole blocking thread until another task
                    // has been polled, so the probe's DNS lookup must queue
                    // behind it and yield to the runtime.
                    let (started_tx, started_rx) =
                        tokio::sync::oneshot::channel();
                    let (release_tx, release_rx) = std::sync::mpsc::channel();
                    let blocker = tokio::task::spawn_blocking(move || {
                        let _ = started_tx.send(());
                        let _ = release_rx
                            .recv_timeout(Duration::from_millis(500));
                    });
                    started_rx.await.unwrap();

                    // A tight task queued before resolution must get
                    // polled while the async probe awaits DNS and TCP.
                    let ticks = Arc::new(AtomicUsize::new(0));
                    let ticks_task = Arc::clone(&ticks);
                    let ticker = tokio::spawn(async move {
                        let mut release = Some(release_tx);
                        loop {
                            ticks_task.fetch_add(1, Ordering::SeqCst);
                            if let Some(tx) = release.take() {
                                let _ = tx.send(());
                            }
                            tokio::task::yield_now().await;
                        }
                    });

                    let provider = Provider::resolve_ftp(
                        &url,
                        None,
                        None,
                        &Secrets::with_keychain(false),
                        &prompter,
                    )
                    .await
                    .unwrap();
                    let observed = ticks.load(Ordering::SeqCst);
                    ticker.abort();
                    blocker.await.unwrap();
                    assert!(matches!(provider, Provider::Ftp(_)));
                    assert!(
                        observed > 0,
                        "other task made no progress while probing \
                         reachability"
                    );
                });
            },
        );
    }

    #[test]
    fn registry_register_and_get() {
        let registry = ProviderRegistry::new();
        let provider = Arc::new(Provider::Local(LocalFs::new("test")));
        let id = provider.id();
        registry.register(provider);

        assert!(registry.contains(&id));
        let found = registry.get(&id);
        assert!(found.is_some());
        assert_eq!(found.unwrap().label(), "test");
    }

    #[test]
    fn registry_unregister() {
        let registry = ProviderRegistry::new();
        let provider = Arc::new(Provider::Local(LocalFs::new("test")));
        let id = provider.id();
        registry.register(provider);
        registry.unregister(&id);

        assert!(!registry.contains(&id));
        assert!(registry.get(&id).is_none());
    }

    #[test]
    fn registry_list() {
        let registry = ProviderRegistry::new();
        // Use different provider types so they have different filesystem IDs.
        registry.register(Arc::new(Provider::Local(LocalFs::new("a"))));
        let sftp = Provider::from_profile(&sftp_profile()).unwrap();
        registry.register(Arc::new(sftp));

        let list = registry.list();
        assert_eq!(list.len(), 2);
    }

    #[test]
    fn registry_replaces_existing() {
        let registry = ProviderRegistry::new();
        let provider1 = Arc::new(Provider::Local(LocalFs::new("old")));
        let id = provider1.id();
        registry.register(provider1);

        let provider2 = Arc::new(Provider::Local(LocalFs::new("new")));
        // Force the same ID for testing by using the same underlying fs.
        // LocalFs always returns the same ID, so this works.
        registry.register(provider2);

        let found = registry.get(&id).unwrap();
        assert_eq!(found.label(), "new");
    }

    #[test]
    fn provider_from_profile_ftp_id_deterministic() {
        let p1 = Provider::from_profile(&secure_ftp_profile()).unwrap();
        let p2 = Provider::from_profile(&secure_ftp_profile()).unwrap();
        assert_eq!(p1.id(), p2.id());
    }

    #[test]
    fn provider_from_profile_sftp_id_deterministic() {
        let p1 = Provider::from_profile(&sftp_profile()).unwrap();
        let p2 = Provider::from_profile(&sftp_profile()).unwrap();
        assert_eq!(p1.id(), p2.id());
    }

    #[tokio::test]
    async fn registry_get_or_create_caches_provider() {
        let registry = ProviderRegistry::new();
        let profile = sftp_profile();

        // Create a fake filesystem ID that matches the SFTP provider's
        // deterministic ID.
        let provider = Provider::from_profile(&profile).unwrap();
        let id = provider.id();

        let result = registry.get_or_create(&id, &profile).await;
        assert!(result.is_ok());

        // Second call should return the cached provider.
        let cached = registry.get(&id);
        assert!(cached.is_some());
    }

    #[tokio::test]
    async fn registry_get_or_create_missing_profile_fails() {
        let registry = ProviderRegistry::new();
        // The FTP profile is missing all required fields.
        let bad_profile = Profile::new("bad-ftp", ProviderType::Ftp);
        let fake_id = FileSystemId::new(999u64);

        let result = registry.get_or_create(&fake_id, &bad_profile).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn registry_get_or_create_refuses_unimplemented_profile() {
        // An S3 profile must fail with the same clean error as
        // `from_profile`, never by handing out a panicking provider.
        let registry = ProviderRegistry::new();
        let error = registry
            .get_or_create(&FileSystemId::new(998u64), &s3_profile())
            .await
            .unwrap_err();
        assert!(
            matches!(&error, ProviderError::Unimplemented { scheme } if scheme
                == "s3"),
            "unexpected error for an S3 profile: {error}"
        );
    }

    #[test]
    fn provider_delegates_label() {
        let provider = Provider::Local(LocalFs::new("my-local"));
        assert_eq!(provider.label(), "my-local");
    }

    #[test]
    fn provider_delegates_id() {
        let local = Provider::Local(LocalFs::new("test"));
        let id = local.id();
        assert!(*id.get() > 0);
    }

    #[test]
    fn provider_default_registry() {
        let registry = ProviderRegistry::default();
        assert!(registry.list().is_empty());
    }

    // ── URL-based provider resolution ──

    fn ftp_url(input: &str) -> Url {
        Url::parse(input).expect("valid test URL")
    }

    fn temp_store(dir: &std::path::Path) -> ProfileStore {
        ProfileStore::new(
            dir.join("profiles.toml"),
            Zeroizing::new(vec![0xA5u8; 32]),
        )
    }

    fn ftp_config(provider: &Provider) -> &FtpConfig {
        match provider {
            Provider::Ftp(fs) => fs.config(),
            other => panic!("expected an FTP provider, got {other:?}"),
        }
    }

    fn sftp_config(provider: &Provider) -> &SftpConfig {
        match provider {
            Provider::Sftp(fs) => fs.config(),
            other => panic!("expected an SFTP provider, got {other:?}"),
        }
    }

    #[test]
    fn from_url_local() {
        let provider =
            Provider::from_url(&ftp_url("./src"), &Credentials::default())
                .unwrap();
        assert_eq!(provider.provider_type(), ProviderType::Local);
    }

    #[test]
    fn from_url_ftp_keeps_url_details() {
        let provider = Provider::from_url(
            &ftp_url("ftp://ftp.example.com/pub/src"),
            &Credentials::new(Some("alice".into()), Some("s3cret".into())),
        )
        .unwrap();
        let config = ftp_config(&provider);
        assert_eq!(config.host, "ftp.example.com");
        assert_eq!(config.port, 21);
        assert_eq!(config.username, "alice");
        assert_eq!(config.password, "s3cret");
        assert!(!config.tls);
        // The URL path selects the scan root, so it must not also
        // prefix every resolved path a second time.
        assert!(config.root_path.is_none());
    }

    #[test]
    fn from_url_ftps_defaults_to_tls() {
        let provider = Provider::from_url(
            &ftp_url("ftps://secure.example.com:990/data"),
            &Credentials::default(),
        )
        .unwrap();
        let config = ftp_config(&provider);
        assert_eq!(config.port, 990);
        assert!(config.tls);
    }

    #[test]
    fn from_url_sftp_keeps_url_details() {
        let provider = Provider::from_url(
            &ftp_url("sftp://files.example.com:2222/pub/src"),
            &Credentials::new(Some("alice".into()), Some("s3cret".into())),
        )
        .unwrap();
        let config = sftp_config(&provider);
        assert_eq!(config.host, "files.example.com");
        assert_eq!(config.port, 2222);
        assert_eq!(config.username, "alice");
        assert_eq!(config.password.as_deref(), Some("s3cret"));
        assert!(config.key_file.is_none());
        // The URL path selects the scan root, so it must not also
        // prefix every resolved path a second time.
        assert!(config.root_path.is_none());
    }

    #[test]
    fn from_url_sftp_defaults_port() {
        let provider = Provider::from_url(
            &ftp_url("sftp://files.example.com/pub"),
            &Credentials::default(),
        )
        .unwrap();
        assert_eq!(sftp_config(&provider).port, 22);
    }

    #[test]
    fn from_url_gates_scaffolding_backends() {
        // S3 and WebDAV would panic on first I/O, so resolution must
        // fail with a clean error instead of constructing them.
        for input in [
            "s3://my-bucket/prefix",
            "webdav://dav.example.com/share",
            "webdavs://dav.example.com/share",
        ] {
            let error =
                Provider::from_url(&ftp_url(input), &Credentials::default())
                    .unwrap_err();
            assert!(
                matches!(error, ProviderError::Unimplemented { .. }),
                "unexpected error for {input}: {error}"
            );
        }
    }

    #[test]
    fn no_provider_backend_is_a_panic_stub() {
        // A public trait method that panics turns a supported entry point
        // into a crash, so no provider source may contain a stub. The
        // needles are assembled at runtime so this test does not flag its
        // own source text.
        let needles = [concat!("unimplemented", "!"), concat!("todo", "!")];
        let src_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut offenders = Vec::new();
        for entry in std::fs::read_dir(src_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "rs") {
                continue;
            }
            let text = std::fs::read_to_string(&path).unwrap();
            for needle in needles {
                if text.contains(needle) {
                    offenders.push(format!(
                        "{}: {needle}",
                        path.file_name().unwrap().to_string_lossy()
                    ));
                }
            }
        }
        assert!(
            offenders.is_empty(),
            "unimplemented stubs found in {}",
            offenders.join(", ")
        );
    }

    /// Write a minimal valid archive and return its path.
    fn write_test_zip(dir: &std::path::Path) -> PathBuf {
        use std::io::Write;

        let path = dir.join("sample.zip");
        let mut zw =
            ::zip::ZipWriter::new(fs_err::File::create(&path).unwrap());
        let opts = ::zip::write::SimpleFileOptions::default();
        zw.start_file("hello.txt", opts).unwrap();
        zw.write_all(b"hello").unwrap();
        zw.finish().unwrap();
        path
    }

    #[test]
    fn resolve_zip_needs_no_credentials() {
        let dir = tempdir().unwrap();
        let archive = write_test_zip(dir.path());
        let url = Url::parse(&format!("zip://{}", archive.display())).unwrap();
        let provider = block_on(Provider::resolve(
            &url,
            None,
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        assert!(matches!(provider, Provider::Zip(_)));
        assert_eq!(provider.provider_type(), ProviderType::Zip);
    }

    /// Write an archive named `name` holding `entry` with `content`.
    fn write_zip_with(
        dir: &std::path::Path,
        name: &str,
        entry: &str,
        content: &[u8],
    ) -> PathBuf {
        use std::io::Write;

        let path = dir.join(name);
        let mut zw =
            ::zip::ZipWriter::new(fs_err::File::create(&path).unwrap());
        let opts = ::zip::write::SimpleFileOptions::default();
        zw.start_file(entry, opts).unwrap();
        zw.write_all(content).unwrap();
        zw.finish().unwrap();
        path
    }

    /// Resolve `archive` as a zip provider.
    fn resolve_zip(archive: &std::path::Path) -> Provider {
        let url = Url::parse(&format!("zip://{}", archive.display())).unwrap();
        block_on(Provider::resolve(
            &url,
            None,
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap()
    }

    #[test]
    fn zip_providers_of_two_archives_have_distinct_labels() {
        let dir = tempdir().unwrap();
        // Same entry name, same content: only the archive differs.
        let a = write_zip_with(dir.path(), "a.zip", "hello.txt", b"one");
        let b = write_zip_with(dir.path(), "b.zip", "hello.txt", b"one");
        let left = resolve_zip(&a);
        let right = resolve_zip(&b);
        assert_ne!(left.label(), right.label());
        // Distinct labels keep the shared ContentCache namespaces apart.
        let cache = ContentCache::default_config();
        let now = chrono::Utc::now();
        let id = ContentId::new(3, now, "hash".to_owned());
        cache.insert(left.label(), Path::new("hello.txt"), id.clone());
        assert_eq!(cache.get(left.label(), Path::new("hello.txt")), Some(id));
        assert_eq!(cache.get(right.label(), Path::new("hello.txt")), None);
    }

    #[test]
    fn one_archive_two_spellings_share_one_zip_label() {
        let dir = tempdir().unwrap();
        let a = write_zip_with(dir.path(), "a.zip", "hello.txt", b"one");
        let sub = dir.path().join("sub");
        fs_err::create_dir(&sub).unwrap();
        let left = resolve_zip(&a);
        let right = resolve_zip(&sub.join("..").join("a.zip"));
        assert_eq!(left.label(), right.label());
    }

    #[test]
    fn resolve_zip_missing_archive_fails() {
        let url = Url::parse("zip:///nonexistent/archive.zip").unwrap();
        let err = block_on(Provider::resolve(
            &url,
            None,
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(matches!(err, ProviderError::Io(_)));
    }

    #[test]
    fn resolve_local_needs_no_credentials() {
        let provider = block_on(Provider::resolve(
            &ftp_url("file:///tmp/data"),
            None,
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        assert_eq!(provider.provider_type(), ProviderType::Local);
    }

    #[test]
    fn resolve_explicit_profile_supplies_credentials() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        store.add(ftp_profile()).unwrap();
        let provider = block_on(Provider::resolve(
            &ftp_url("ftps://ftp.example.com/pub/src"),
            Some(&store),
            Some("test-ftp"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        let config = ftp_config(&provider);
        assert_eq!(config.username, "user");
        assert_eq!(config.password, "pass");
        assert_eq!(provider.label(), "test-ftp");
    }

    #[test]
    fn resolve_auto_matches_profile() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        store.add(ftp_profile()).unwrap();
        let provider = block_on(Provider::resolve(
            &ftp_url("ftps://ftp.example.com/pub/src"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        let config = ftp_config(&provider);
        assert_eq!(config.username, "user");
        assert_eq!(config.password, "pass");
    }

    /// A profile whose secrets cannot be decrypted must not poison the
    /// resolution of an endpoint it does not describe: auto-matching
    /// selects the candidates by their settings first and decrypts only
    /// those.
    #[test]
    fn resolve_auto_match_skips_corrupt_unrelated_profile() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("profiles.toml");
        let store =
            ProfileStore::new(path.clone(), Zeroizing::new(vec![0xA5u8; 32]));
        store.add(ftp_profile()).unwrap();
        // A store with a foreign master key writes a profile whose secrets
        // `store` cannot decrypt. Its host differs from the resolved
        // endpoint, so it is never even a candidate.
        let foreign =
            ProfileStore::new(path, Zeroizing::new(vec![0x5Au8; 32]));
        let mut corrupt = Profile::new("corrupt-other", ProviderType::Ftp);
        corrupt.set_setting("host".into(), "other.example.com".into());
        corrupt.secrets.set("password".into(), "unrelated".into());
        foreign.add(corrupt).unwrap();
        let provider = block_on(Provider::resolve(
            &ftp_url("ftps://ftp.example.com/pub/src"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        let config = ftp_config(&provider);
        assert_eq!(config.username, "user");
        assert_eq!(config.password, "pass");
    }

    /// When every candidate that matches the endpoint fails to decrypt,
    /// the failure surfaces as an error instead of a silent fallback to
    /// the secret lookup and prompting.
    #[test]
    fn resolve_auto_match_reports_corrupt_matching_profile() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("profiles.toml");
        // Write the profile with a foreign master key so that the store
        // used for resolution cannot decrypt its secrets.
        let foreign =
            ProfileStore::new(path.clone(), Zeroizing::new(vec![0x5Au8; 32]));
        foreign.add(ftp_profile()).unwrap();
        let store = ProfileStore::new(path, Zeroizing::new(vec![0xA5u8; 32]));
        let error = block_on(Provider::resolve(
            &ftp_url("ftps://ftp.example.com/pub/src"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(
            matches!(
                error,
                ProviderError::Profile(ProfileError::DecryptionFailed { .. })
            ),
            "expected a decryption failure, got {error}"
        );
    }

    /// An FTP profile with its own id and explicit port, so a store can
    /// hold several profiles that match one host.
    fn ftp_profile_with(id: &str, port: &str) -> PlainProfile {
        let mut profile = Profile::new(id, ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("port".into(), port.into());
        profile.set_setting("username".into(), "user".into());
        profile.secrets.set("password".into(), "pass".into());
        profile
    }

    /// Issue #147: a profile's `port` setting is matched against the URL's
    /// *explicit* port, so `ftp://host` and `ftp://host:21` can select
    /// different first-matching profiles and silently run one endpoint
    /// under two accounts. An auto-match that matches more than one
    /// profile is refused instead of resolved by store order.
    #[test]
    fn resolve_ftp_ambiguous_auto_match_fails() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        // `porty-ftp` (port 2121) matches URLs without an explicit port
        // (any profile port is accepted for them) but not `:21` URLs;
        // `test-ftp` (port 21) matches both spellings. So the URL below
        // matches both profiles.
        store.add(ftp_profile_with("porty-ftp", "2121")).unwrap();
        store.add(ftp_profile()).unwrap();
        let error = block_on(Provider::resolve(
            &ftp_url("ftps://ftp.example.com/pub/src"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        match &error {
            ProviderError::AmbiguousProfile { profiles, .. } => {
                assert!(profiles.contains(&"porty-ftp".to_owned()));
                assert!(profiles.contains(&"test-ftp".to_owned()));
            }
            other => panic!("expected an ambiguous auto-match, got {other}"),
        }
        let message = error.to_string();
        assert!(
            message.contains("porty-ftp") && message.contains("test-ftp"),
            "the error must name the matching profiles: {message}"
        );
    }

    /// With the port spelled out only `test-ftp` matches the store above,
    /// so the auto-match is unambiguous and selects it.
    #[test]
    fn resolve_ftp_explicit_port_disambiguates_the_auto_match() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        store.add(ftp_profile_with("porty-ftp", "2121")).unwrap();
        store.add(ftp_profile()).unwrap();
        let provider = block_on(Provider::resolve(
            &ftp_url("ftps://ftp.example.com:21/pub/src"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        assert_eq!(provider.label(), "test-ftp");
    }

    /// The SFTP auto-match goes through the same ambiguity refusal.
    #[test]
    fn resolve_sftp_ambiguous_auto_match_fails() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        let mut porty = Profile::new("porty-sftp", ProviderType::Sftp);
        porty.set_setting("host".into(), "sftp.example.com".into());
        porty.set_setting("port".into(), "2222".into());
        porty.set_setting("username".into(), "user".into());
        porty.secrets.set("password".into(), "pass".into());
        store.add(porty).unwrap();
        store.add(sftp_profile()).unwrap();
        let error = block_on(Provider::resolve(
            &ftp_url("sftp://sftp.example.com/pub/src"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(
            matches!(error, ProviderError::AmbiguousProfile { .. }),
            "expected an ambiguous auto-match, got {error}"
        );
    }
    #[test]
    fn resolve_missing_profile_fails() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        let error = block_on(Provider::resolve(
            &ftp_url("ftp://ftp.example.com/pub/src"),
            Some(&store),
            Some("nope"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(matches!(
            error,
            ProviderError::Profile(ProfileError::NotFound(_))
        ));
    }

    #[test]
    fn resolve_profile_endpoint_mismatch_fails() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        // `test-ftp` addresses ftp.example.com, not other.example.com.
        store.add(ftp_profile()).unwrap();
        let error = block_on(Provider::resolve(
            &ftp_url("ftp://other.example.com/pub/src"),
            Some(&store),
            Some("test-ftp"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(matches!(error, ProviderError::ProfileMismatch { .. }));
    }

    /// A profile whose `tls` key would downgrade an `ftps://` endpoint to
    /// plaintext is refused instead of silently connecting unencrypted.
    #[test]
    fn resolve_ftps_refuses_profile_downgrade() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        let mut profile = ftp_profile();
        profile.set_setting("tls".into(), "false".into());
        store.add(profile).unwrap();
        let error = block_on(Provider::resolve(
            &ftp_url("ftps://ftp.example.com/pub/src"),
            Some(&store),
            Some("test-ftp"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(
            matches!(error, ProviderError::TlsDowngrade { .. }),
            "expected a downgrade refusal, got {error}"
        );
    }

    /// A profile with `tls = false` on an `ftp://` endpoint is still a
    /// plaintext connection, so it needs the explicit opt-in as well.
    #[test]
    fn resolve_ftp_refuses_plaintext_without_opt_in() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        let mut profile = ftp_profile();
        profile.set_setting("tls".into(), "false".into());
        store.add(profile).unwrap();
        let error = block_on(Provider::resolve(
            &ftp_url("ftp://ftp.example.com/pub/src"),
            Some(&store),
            Some("test-ftp"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(
            matches!(error, ProviderError::PlaintextRefused { .. }),
            "expected a plaintext refusal, got {error}"
        );
    }

    /// An `ftp://` endpoint resolves once the matching profile opts in to
    /// the insecure connection explicitly.
    #[test]
    fn resolve_ftp_allows_plaintext_with_opt_in() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        let mut profile = ftp_profile();
        profile.set_setting("allow_insecure".into(), "true".into());
        store.add(profile).unwrap();
        let provider = block_on(Provider::resolve(
            &ftp_url("ftp://ftp.example.com/pub/src"),
            Some(&store),
            Some("test-ftp"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        let config = ftp_config(&provider);
        assert!(!config.tls);
        assert_eq!(config.username, "user");
    }

    /// A profile without an explicit opt-in cannot resolve a plaintext
    /// endpoint through the credential fallback chain either.
    #[test]
    fn resolve_ftp_refuses_plaintext_without_profile() {
        temp_env::with_vars(
            vec![
                ("COCOMO_FTP_USER", Some("bob")),
                ("COCOMO_FTP_PASSWORD", Some("envpass")),
            ],
            || {
                let error = block_on(Provider::resolve(
                    &ftp_url("ftp://ftp.example.com/pub/src"),
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &NullPrompter,
                ))
                .unwrap_err();
                assert!(
                    matches!(error, ProviderError::PlaintextRefused { .. }),
                    "expected a plaintext refusal, got {error}"
                );
            },
        );
    }

    #[test]
    fn resolve_without_credentials_fails_on_non_tty() {
        // `with_vars` also guarantees the fallback variables are unset
        // for this assertion (the mutex serializes env mutations).
        temp_env::with_vars(
            vec![
                ("COCOMO_FTP_USER", None::<&str>),
                ("COCOMO_FTP_PASSWORD", None::<&str>),
            ],
            || {
                let error = block_on(Provider::resolve(
                    &ftp_url("ftps://ftp.example.com/pub/src"),
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &NullPrompter,
                ))
                .unwrap_err();
                assert!(matches!(error, ProviderError::AuthRequired { .. }));
                assert!(error.to_string().contains("authentication required"));
            },
        );
    }

    #[test]
    fn resolve_falls_back_to_environment_credentials() {
        // The credential family key means one pair of variables serves
        // both `ftp` and `ftps` endpoints.
        temp_env::with_vars(
            vec![
                ("COCOMO_FTP_USER", Some("bob")),
                ("COCOMO_FTP_PASSWORD", Some("envpass")),
            ],
            || {
                let provider = block_on(Provider::resolve(
                    &ftp_url("ftps://ftp.example.com/pub/src"),
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &NullPrompter,
                ))
                .unwrap();
                let config = ftp_config(&provider);
                assert_eq!(config.username, "bob");
                assert_eq!(config.password, "envpass");
            },
        );
    }

    #[test]
    fn resolve_sftp_explicit_profile_supplies_credentials() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        store.add(sftp_profile()).unwrap();
        let provider = block_on(Provider::resolve(
            &ftp_url("sftp://sftp.example.com/pub/src"),
            Some(&store),
            Some("test-sftp"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        let config = sftp_config(&provider);
        assert_eq!(config.username, "user");
        assert_eq!(config.password.as_deref(), Some("pass"));
        assert_eq!(provider.label(), "test-sftp");
    }

    #[test]
    fn resolve_sftp_profile_key_file_is_used() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        let mut profile = Profile::new("key-sftp", ProviderType::Sftp);
        profile.set_setting("host".into(), "sftp.example.com".into());
        profile.set_setting("username".into(), "user".into());
        profile.set_setting(
            "key_file".into(),
            "/home/user/.ssh/id_ed25519".to_string(),
        );
        store.add(profile).unwrap();
        // A key file alone satisfies the authentication requirement; no
        // password is needed.
        let provider = block_on(Provider::resolve(
            &ftp_url("sftp://sftp.example.com/pub/src"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        let config = sftp_config(&provider);
        assert_eq!(
            config.key_file.as_deref(),
            Some(Path::new("/home/user/.ssh/id_ed25519")),
        );
        assert!(config.password.is_none());
    }

    #[test]
    fn resolve_sftp_without_credentials_resolves_on_non_tty() {
        // `with_vars` also guarantees the fallback variables are unset
        // for this assertion (the mutex serializes env mutations).
        temp_env::with_vars(
            vec![
                ("COCOMO_SFTP_USER", None::<&str>),
                ("COCOMO_SFTP_PASSWORD", None::<&str>),
            ],
            || {
                // Without credentials the resolution still succeeds: the
                // connection may authenticate at connect time via an
                // ssh-agent or the default identity files in ~/.ssh.
                let provider = block_on(Provider::resolve(
                    &ftp_url("sftp://sftp.example.com/pub/src"),
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &NullPrompter,
                ))
                .unwrap();
                let config = sftp_config(&provider);
                assert_eq!(config.username, "");
                assert!(config.password.is_none());
                assert!(config.key_file.is_none());
            },
        );
    }

    #[test]
    fn resolve_sftp_falls_back_to_environment_credentials() {
        temp_env::with_vars(
            vec![
                ("COCOMO_SFTP_USER", Some("bob")),
                ("COCOMO_SFTP_PASSWORD", Some("envpass")),
            ],
            || {
                let provider = block_on(Provider::resolve(
                    &ftp_url("sftp://sftp.example.com/pub/src"),
                    None,
                    None,
                    &Secrets::with_keychain(false),
                    &NullPrompter,
                ))
                .unwrap();
                let config = sftp_config(&provider);
                assert_eq!(config.username, "bob");
                assert_eq!(config.password.as_deref(), Some("envpass"));
            },
        );
    }

    #[test]
    fn resolve_sftp_profile_endpoint_mismatch_fails() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        // `test-sftp` addresses sftp.example.com, not other.example.com.
        store.add(sftp_profile()).unwrap();
        let error = block_on(Provider::resolve(
            &ftp_url("sftp://other.example.com/pub/src"),
            Some(&store),
            Some("test-sftp"),
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap_err();
        assert!(matches!(error, ProviderError::ProfileMismatch { .. }));
    }

    #[test]
    fn resolve_profile_tls_key_overrides_scheme_default() {
        let dir = tempdir().unwrap();
        let store = temp_store(dir.path());
        let mut profile =
            Profile::new("ftp-secure-override", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("username".into(), "user".into());
        profile.set_setting("tls".into(), "true".into());
        profile.secrets.set("password".into(), "pass".into());
        store.add(profile).unwrap();
        // An ftp URL defaults to plaintext, but a profile can raise it to
        // TLS without an insecure opt-in (overrides may only add security).
        let provider = block_on(Provider::resolve(
            &ftp_url("ftp://ftp.example.com/data"),
            Some(&store),
            None,
            &Secrets::with_keychain(false),
            &NullPrompter,
        ))
        .unwrap();
        assert!(ftp_config(&provider).tls);
    }

    #[test]
    fn credentials_debug_redacts_values() {
        let creds =
            Credentials::new(Some("alice".into()), Some("s3cret".into()));
        let text = format!("{creds:?}");
        assert!(!text.contains("alice"));
        assert!(!text.contains("s3cret"));
    }

    fn write_traversal_zip(dir: &std::path::Path) -> PathBuf {
        use std::io::Write as _;

        let path = dir.join("evil.zip");
        let mut writer =
            ::zip::ZipWriter::new(fs_err::File::create(&path).unwrap());
        let opts = ::zip::write::SimpleFileOptions::default();
        for name in ["../evil.txt", "/etc/passwd"] {
            writer.start_file(name, opts).unwrap();
            writer.write_all(b"escape").unwrap();
        }
        writer.start_file("good.txt", opts).unwrap();
        writer.write_all(b"ok").unwrap();
        writer.finish().unwrap();
        path
    }

    #[test]
    fn provider_exposes_rejected_zip_entries_as_warnings() {
        let dir = tempdir().unwrap();
        let provider = Provider::Zip(
            ZipFs::open(write_traversal_zip(dir.path())).unwrap(),
        );

        assert_eq!(
            provider.rejected_entries(),
            ["../evil.txt", "/etc/passwd"]
        );
        let warnings = provider.scan_warnings();
        assert_eq!(warnings.len(), 2);
        assert_eq!(warnings[0].provider, provider.label());
        assert_eq!(warnings[0].entry, "../evil.txt");
        assert_eq!(warnings[1].entry, "/etc/passwd");

        let local = Provider::Local(LocalFs::new("test-local"));
        assert!(local.rejected_entries().is_empty());
        assert!(local.scan_warnings().is_empty());
    }
}
