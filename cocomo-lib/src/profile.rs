// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Connection profiles for filesystem providers.
//!
//! A profile stores the settings and secrets needed to connect to a remote
//! filesystem (FTP, S3, WebDAV). Profiles are persisted to disk and can be
//! referenced by sessions, snapshots, and CLI commands.
//!
//! # Secrets encryption
//!
//! Secrets (passwords, access keys, etc.) are encrypted at rest using
//! ChaCha20-Poly1305. A per-profile key is derived from a master key using
//! HKDF-SHA256 (salt `cocomo-profile-v1`, info = profile ID), so compromising
//! one profile does not expose others. Legacy v1 ciphertexts encrypted with
//! the former HMAC-SHA256 derivation remain readable but are never written.
//!
//! Plaintext and ciphertext secrets are distinct types ([`PlainSecrets`] and
//! [`EncryptedSecrets`]) and so are the profiles carrying them
//! ([`PlainProfile`] and [`StoredProfile`]). Only the stored form is
//! serializable, which makes "serialize a decrypted profile and write the
//! password out" a type error rather than a documented don't. Decrypted
//! values are reachable only through the explicit
//! [`ProfileStore::get_decrypted`] and [`ProfileStore::list_decrypted`]
//! methods.
//!
//! # Storage layout
//!
//! Profiles are stored as TOML in `~/.config/cocomo/profiles.toml`. Each
//! profile has an `[[profile]]` table containing its `id`, `provider_type`,
//! and `settings`. Encrypted secrets are stored in the same file under the
//! `secrets` key of each profile table. The hex-encoded master key needed
//! to decrypt them is resolved from `COCOMO_MASTER_KEY` first, then the
//! system keychain where available, then a legacy `master_key` entry in
//! `cocomo/config.toml`; legacy config keys are migrated to the keychain
//! when possible and removed from the file only after the write succeeds.
//! [`ProfileStore::open_default`] loads both files from the default config
//! directory.
//!
//! Mutations of the store are serialized by an exclusive advisory lock on a
//! sidecar `profiles.toml.lock` next to it, which is created owner-read/write
//! only. The lock file is never renamed or replaced, so every process and
//! every window locks the same inode, and a writer re-reads the store inside
//! the lock before saving it atomically. Reads stay lock-free: the store is
//! always replaced in full, so a reader sees either the previous or the new
//! content, never a mixture of the two.

#[cfg(unix)]
use std::fs;
use std::{
    collections::BTreeMap,
    env, fmt, io,
    path::{Path, PathBuf},
    str,
};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use getrandom::{SysRng, rand_core::TryRng};
use hkdf::Hkdf;
use hmac::{Mac, SimpleHmac};
use serde::{
    Deserialize, Deserializer, Serialize, Serializer, de::Error as _,
};
use sha2::Sha256;
use thiserror::Error;
use zeroize::Zeroizing;

use crate::{
    CompareConfig,
    atomic::{self, FilePermissions, create_private_dir},
    config::{ConfigDirError, ConfigPaths},
    fs::CopyOptions,
    provider::{Provider, ProviderError},
    secrets::{
        KeyStorage, MASTER_KEY_ACCOUNT, MASTER_KEY_SERVICE, SystemKeyStorage,
    },
};

type HmacSha256 = SimpleHmac<Sha256>;

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

/// Errors that can occur during profile operations.
#[derive(Debug, Error)]
pub enum ProfileError {
    /// A profile with this ID already exists.
    #[error("profile \"{0}\" already exists")]
    AlreadyExists(String),

    /// The requested profile was not found.
    #[error("profile \"{0}\" not found")]
    NotFound(String),

    /// A profile ID uses characters that no provider id may contain.
    #[error(
        "profile ID \"{0}\" is invalid: it must not be empty or contain ':' \
         or path separators"
    )]
    InvalidId(String),

    /// The master key supplied to [`ProfileStore::new`] is too short.
    #[error("master key must be at least 32 bytes, got {len} bytes")]
    InvalidMasterKey { len: usize },

    /// I/O error reading or writing the profile store.
    #[error("profile store I/O error: {0}")]
    Io(#[from] io::Error),

    /// The configuration directory could not be resolved to a safe path.
    #[error(transparent)]
    ConfigDir(#[from] ConfigDirError),

    /// Failed to decrypt secrets (wrong master key or corrupted data).
    #[error("decryption failed for profile \"{profile_id}\": {reason}")]
    DecryptionFailed { profile_id: String, reason: String },

    /// Failed to encrypt secrets.
    #[error("encryption failed for profile \"{profile_id}\": {reason}")]
    EncryptionFailed { profile_id: String, reason: String },

    /// TOML serialization/deserialization error.
    #[error("TOML error: {0}")]
    Toml(String),

    /// Failed to generate a master key because the system entropy source
    /// is unavailable.
    #[error(
        "cannot generate master key: system entropy source unavailable: \
         {reason}"
    )]
    EntropyUnavailable { reason: String },
}

/// Result type alias for profile operations.
pub type ProfileResult<T> = Result<T, ProfileError>;

// ---------------------------------------------------------------------------
// Provider type
// ---------------------------------------------------------------------------

/// Identifies the kind of filesystem provider a profile configures.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderType {
    /// Local filesystem.
    Local,
    /// FTP / FTPS.
    Ftp,
    /// SFTP (SSH file transfer).
    Sftp,
    /// Amazon S3.
    S3,
    /// WebDAV.
    WebDav,
    /// Read-only ZIP archive.
    Zip,
}

impl ProviderType {
    /// Return the scheme string for this provider type.
    pub fn scheme(&self) -> &str {
        match self {
            Self::Local => "file",
            Self::Ftp => "ftp",
            Self::Sftp => "sftp",
            Self::S3 => "s3",
            Self::WebDav => "webdav",
            Self::Zip => "zip",
        }
    }
}

impl fmt::Display for ProviderType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Local => write!(f, "local"),
            Self::Ftp => write!(f, "ftp"),
            Self::Sftp => write!(f, "sftp"),
            Self::S3 => write!(f, "s3"),
            Self::WebDav => write!(f, "webdav"),
            Self::Zip => write!(f, "zip"),
        }
    }
}

// ---------------------------------------------------------------------------
// Secrets
// ---------------------------------------------------------------------------

mod private {
    /// Sealed supertrait of [`SecretState`](super::SecretState).
    ///
    /// Being private to this module, it cannot be implemented outside the
    /// crate, hence nobody can invent a third secrets state that dodges the
    /// serialization rules of the two existing ones.
    pub trait Sealed {}
}

/// Length of the nonce packed in front of every stored ciphertext.
const NONCE_LEN: usize = 12;

/// Length of the authentication tag ChaCha20-Poly1305 appends.
const TAG_LEN: usize = 16;

/// Prefix marking ciphertext produced with the v2 HKDF key derivation.
const V2_PREFIX: &str = "v2:";

/// Salt used for the HKDF-SHA256 profile key derivation.
const KEY_DERIVATION_SALT: &[u8] = b"cocomo-profile-v1";

/// The state of the secrets a [`Profile`] carries.
///
/// Sealed: [`PlainSecrets`] and [`EncryptedSecrets`] are the only states, so
/// "this profile might hold plaintext I forgot about" is not a state the type
/// system can express.
pub trait SecretState: private::Sealed {}

/// Secrets held in cleartext, in memory only.
///
/// This type implements neither `Serialize` nor `Deserialize`: plaintext can
/// be read out of it explicitly, but never written out, so a decrypted
/// profile cannot leak its values through a serializer by accident. Values
/// are stored in [`Zeroizing`] wrappers so they are wiped when dropped.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct PlainSecrets(BTreeMap<String, Zeroizing<String>>);

impl private::Sealed for PlainSecrets {}
impl SecretState for PlainSecrets {}

impl PlainSecrets {
    /// Create an empty secrets map.
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Create secrets from an existing map.
    pub fn from_map(map: BTreeMap<String, String>) -> Self {
        Self(
            map.into_iter()
                .map(|(k, v)| (k, Zeroizing::new(v)))
                .collect(),
        )
    }

    /// Get a secret by key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(|s| s.as_str())
    }

    /// Set a secret.
    pub fn set(&mut self, key: String, value: String) {
        self.0.insert(key, Zeroizing::new(value));
    }

    /// Remove a secret.
    pub fn remove(&mut self, key: &str) -> Option<Zeroizing<String>> {
        self.0.remove(key)
    }

    /// Check if a secret exists.
    pub fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
    }

    /// Return the secret names, without their values.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(|k| k.as_str())
    }

    /// Return the number of secrets.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Check if there are no secrets.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Convert into the inner map.
    pub fn into_inner(self) -> BTreeMap<String, Zeroizing<String>> {
        self.0
    }
}

impl fmt::Debug for PlainSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Show key names but never the secret values.
        write!(
            f,
            "PlainSecrets {{ {:?} }}",
            self.keys().collect::<Vec<_>>()
        )
    }
}

/// Secrets that are ciphertext, proven so by construction.
///
/// Every value in here is either a v2 envelope (`v2:` followed by the base64
/// of a nonce and a ChaCha20-Poly1305 ciphertext) or a legacy v1 value
/// (bare base64 using the former HMAC key derivation). The only ways in are
/// `PlainSecrets::encrypt`, an empty map, or deserialization, which rejects
/// values that cannot be ciphertext, so serializing this map again can never
/// emit a plaintext value.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct EncryptedSecrets(BTreeMap<String, String>);

impl private::Sealed for EncryptedSecrets {}
impl SecretState for EncryptedSecrets {}

impl EncryptedSecrets {
    /// Create an empty secrets map.
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Adopt a map of freshly produced ciphertext.
    ///
    /// Private to this module: values may only come from
    /// [`PlainSecrets::encrypt`], never from a caller who might hand in
    /// plaintext.
    fn from_map(map: BTreeMap<String, String>) -> Self {
        Self(map)
    }

    /// Check whether a stored value is well-formed ciphertext.
    ///
    /// This cannot prove authorship, but anything shorter than a nonce plus
    /// an authentication tag, or not base64 at all, is certainly not
    /// ciphertext produced by this crate.
    fn is_ciphertext(value: &str) -> bool {
        let encoded = value.strip_prefix(V2_PREFIX).unwrap_or(value);
        B64.decode(encoded)
            .is_ok_and(|packed| packed.len() >= NONCE_LEN + TAG_LEN)
    }

    /// Return the secret names, without their ciphertext.
    pub fn keys(&self) -> impl Iterator<Item = &str> {
        self.0.keys().map(|k| k.as_str())
    }

    /// Return the number of secrets.
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Check if there are no secrets.
    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// Decrypt the secrets with the cipher derived for one profile.
    pub(crate) fn decrypt(
        &self,
        profile_id: &str,
        cipher_v2: &ChaCha20Poly1305,
        cipher_v1: &ChaCha20Poly1305,
    ) -> ProfileResult<PlainSecrets> {
        if self.is_empty() {
            return Ok(PlainSecrets::new());
        }

        let mut decrypted = BTreeMap::new();
        for (k, v) in self.0.iter() {
            let (encoded, cipher) = match v.strip_prefix(V2_PREFIX) {
                Some(encoded) => (encoded, cipher_v2),
                None => (v.as_str(), cipher_v1),
            };
            let packed = B64.decode(encoded).map_err(|e| {
                ProfileError::DecryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: format!("base64 decode failed: {e}"),
                }
            })?;

            if packed.len() < NONCE_LEN {
                return Err(ProfileError::DecryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: "packed data too short".into(),
                });
            }

            let (nonce_bytes, ciphertext) = packed.split_at(NONCE_LEN);
            let nonce = Nonce::try_from(nonce_bytes)
                .expect("nonce is exactly 12 bytes");
            let payload = Payload {
                msg: ciphertext,
                aad: k.as_bytes(),
            };

            let plaintext =
                Zeroizing::new(cipher.decrypt(&nonce, payload).map_err(
                    |e| ProfileError::DecryptionFailed {
                        profile_id: profile_id.to_string(),
                        reason: e.to_string(),
                    },
                )?);

            let decoded = str::from_utf8(&plaintext).map_err(|_| {
                ProfileError::DecryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: "decrypted secret is not valid UTF-8".into(),
                }
            })?;
            decrypted.insert(k.clone(), Zeroizing::new(decoded.to_owned()));
        }

        Ok(PlainSecrets(decrypted))
    }
}

impl fmt::Debug for EncryptedSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Show key names but never the secret values.
        write!(
            f,
            "EncryptedSecrets {{ {:?} }}",
            self.keys().collect::<Vec<_>>()
        )
    }
}

impl Serialize for EncryptedSecrets {
    fn serialize<S: Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        // Safe to emit verbatim: the map can only hold ciphertext.
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EncryptedSecrets {
    fn deserialize<D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let map = BTreeMap::<String, String>::deserialize(deserializer)?;
        // The safety of `Serialize` above rests on this check: a file that
        // carries a value too short to be nonce plus tag is not a store this
        // code wrote, and echoing it back out would leak it.
        if let Some(key) = map.keys().find(|k| !Self::is_ciphertext(&map[*k]))
        {
            return Err(D::Error::custom(format!(
                "secret \"{key}\" is not ciphertext; refusing to load a \
                 profile store that appears to hold plaintext secrets"
            )));
        }
        Ok(Self(map))
    }
}

impl PlainSecrets {
    /// Encrypt the secrets with the cipher derived for one profile.
    pub(crate) fn encrypt(
        &self,
        profile_id: &str,
        cipher: &ChaCha20Poly1305,
    ) -> ProfileResult<EncryptedSecrets> {
        if self.is_empty() {
            return Ok(EncryptedSecrets::new());
        }

        let mut encrypted = BTreeMap::new();
        for (k, v) in self.0.iter() {
            let mut nonce_bytes = [0u8; NONCE_LEN];
            SysRng.try_fill_bytes(&mut nonce_bytes).map_err(|e| {
                ProfileError::EncryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: format!("failed to generate nonce: {e}"),
                }
            })?;
            let nonce = Nonce::try_from(&nonce_bytes[..])
                .expect("nonce is exactly 12 bytes");
            let payload = Payload {
                msg: v.as_bytes(),
                aad: k.as_bytes(),
            };
            let ciphertext = cipher.encrypt(&nonce, payload).map_err(|e| {
                ProfileError::EncryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: e.to_string(),
                }
            })?;

            // Pack nonce + ciphertext into the v2 base64 envelope.
            let mut packed = Vec::with_capacity(NONCE_LEN + ciphertext.len());
            packed.extend_from_slice(&nonce);
            packed.extend_from_slice(&ciphertext);
            encrypted.insert(
                k.clone(),
                format!("{V2_PREFIX}{}", B64.encode(&packed)),
            );
        }

        Ok(EncryptedSecrets::from_map(encrypted))
    }
}

// ---------------------------------------------------------------------------
// Profile
// ---------------------------------------------------------------------------

/// A named connection profile for a filesystem provider.
///
/// Profiles store all the settings and secrets needed to connect to a remote
/// filesystem. They are referenced by ID in sessions, snapshots, and CLI
/// commands.
///
/// The `secrets` field is generic over the [`SecretState`] so that the two
/// shapes of a profile are distinct types:
///
/// - `Profile<EncryptedSecrets>` (a [`StoredProfile`]) is what the store reads
///   and writes; it is serializable, and its secrets are ciphertext.
/// - `Profile<PlainSecrets>` (a [`PlainProfile`]) is what
///   [`ProfileStore::get_decrypted`] hands out; it is *not* serializable, so
///   plaintext secrets cannot be written to disk by accident.
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct Profile<S: SecretState = EncryptedSecrets> {
    /// Unique profile identifier.
    pub id: String,
    /// The kind of provider this profile configures.
    pub provider_type: ProviderType,
    /// Non-sensitive settings (host, port, bucket name, etc.).
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// Secrets (password, access key, etc.) in the state `S`.
    #[serde(default)]
    pub secrets: S,
}

/// A profile as it lives in the store: its secrets are ciphertext.
pub type StoredProfile = Profile<EncryptedSecrets>;

/// A profile whose secrets are readable, held in memory only.
///
/// Not serializable: writing it out would emit plaintext secrets.
pub type PlainProfile = Profile<PlainSecrets>;

impl Profile<PlainSecrets> {
    /// Create a new profile.
    ///
    /// A profile under construction carries cleartext secrets (the user has
    /// just typed them); [`ProfileStore::add`] is what turns it into a
    /// [`StoredProfile`].
    pub fn new(id: impl Into<String>, provider_type: ProviderType) -> Self {
        Self {
            id: id.into(),
            provider_type,
            settings: BTreeMap::new(),
            secrets: PlainSecrets::new(),
        }
    }
}

impl<S: SecretState> Profile<S> {
    /// Get a setting by key.
    pub fn setting(&self, key: &str) -> Option<&str> {
        self.settings.get(key).map(|s| s.as_str())
    }

    /// Set a non-sensitive setting.
    pub fn set_setting(&mut self, key: String, value: String) {
        self.settings.insert(key, value);
    }

    /// Return the provider scheme for this profile.
    pub fn scheme(&self) -> &str {
        self.provider_type.scheme()
    }

    /// Replace the secrets, switching the profile's state.
    pub(crate) fn with_secrets<T: SecretState>(
        self,
        secrets: T,
    ) -> Profile<T> {
        Profile {
            id: self.id,
            provider_type: self.provider_type,
            settings: self.settings,
            secrets,
        }
    }
}

impl<S: SecretState> fmt::Display for Profile<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.id, self.provider_type)
    }
}

impl<S: SecretState> fmt::Debug for Profile<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Profile")
            .field("id", &self.id)
            .field("provider_type", &self.provider_type)
            .field("settings", &self.settings)
            .field("secrets", &"[REDACTED]")
            .finish()
    }
}

/// TOML wrapper for serializing/deserializing a collection of profiles.
///
/// The `toml` crate requires the top level to be a table, so a
/// `Vec<StoredProfile>` must be wrapped in a struct that produces a TOML
/// array of tables.
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
struct ProfileCollection {
    #[serde(rename = "profile")]
    items: Vec<StoredProfile>,
}

impl ProfileCollection {
    fn new(profiles: Vec<StoredProfile>) -> Self {
        Self { items: profiles }
    }

    fn into_profiles(self) -> Vec<StoredProfile> {
        self.items
    }
}

// ---------------------------------------------------------------------------
// Profile store
// ---------------------------------------------------------------------------

/// Check that `id` is usable as a profile id.
///
/// Profile ids double as provider labels and cache namespaces, and they
/// name profiles in URLs and session refs. A `:` would collide with the
/// endpoint lookup keys embedded in labels (e.g. `ftp:host:21`), and a
/// path separator would leak into filesystem paths, so ids containing
/// either are refused at the store boundary (issue #153).
fn validate_profile_id(id: &str) -> ProfileResult<()> {
    if id.is_empty()
        || id.contains(':')
        || id.contains('/')
        || id.contains('\\')
    {
        return Err(ProfileError::InvalidId(id.to_owned()));
    }
    Ok(())
}

/// Exclusive advisory lock on the sidecar lock file of a profile store.
///
/// The lock is held for the whole read-modify-write cycle of a mutation: it
/// is acquired before the store is re-read and released only when the guard
/// drops after the atomic save. It lives on a separate file that is never
/// renamed or removed, so every process and window locks the same inode; a
/// lock on the store itself would not survive its atomic replacement.
struct StoreLock {
    /// Handle whose closing releases the lock.
    _file: fs_err::File,
}

impl StoreLock {
    /// Take the exclusive lock on the lock file at `path`, blocking until a
    /// concurrent holder releases it.
    fn acquire(path: &Path) -> ProfileResult<Self> {
        let dir = path.parent().ok_or_else(|| {
            ProfileError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "lock path has no parent directory",
            ))
        })?;
        // The lock file sits in the state directory, which holds private
        // files only and may not exist yet before the first save.
        create_private_dir(dir).map_err(ProfileError::Io)?;

        let mut opts = fs_err::OpenOptions::new();
        opts.read(true).write(true).create(true);
        #[cfg(unix)]
        {
            use fs_err::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        let file = opts.open(path).map_err(ProfileError::Io)?;

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // `open` masks the mode with the umask, and a lock file left
            // behind by someone else could be more permissive, so set the
            // mode explicitly.
            fs_err::set_permissions(path, fs::Permissions::from_mode(0o600))
                .map_err(ProfileError::Io)?;
        }

        file.file().lock().map_err(ProfileError::Io)?;
        Ok(Self { _file: file })
    }
}

/// Persists profiles to disk with encrypted secrets.
///
/// Profiles are stored in a single TOML file. Secrets are encrypted with
/// ChaCha20-Poly1305 using a per-profile key derived from the master key.
///
/// # Thread safety
///
/// This type is neither `Send` nor `Sync` because it holds a raw master
/// key. It is designed for single-threaded use during profile management
/// (add, list, remove). The encrypted data can be read from any thread.
///
/// # Concurrency
///
/// Mutations ([`ProfileStore::add`], [`ProfileStore::update`], and
/// [`ProfileStore::remove`]) are serialized across processes and across
/// windows by an exclusive advisory lock on the `profiles.toml.lock` sidecar
/// file. Each mutation re-reads the store after taking the lock and holds it
/// through the atomic save, so concurrent writers cannot overwrite each
/// other's changes. The lock file is created owner-read/write only. The
/// read-only operations ([`ProfileStore::list`], [`ProfileStore::get`], and
/// their decrypted variants) take no lock and rely on the atomic replacement
/// for a consistent snapshot.
///
/// A mutation blocks until a concurrent writer releases the lock.
pub struct ProfileStore {
    /// Path to the profiles TOML file.
    pub(crate) store_path: PathBuf,
    /// Master key for encrypting/decrypting secrets.
    master_key: Zeroizing<Vec<u8>>,
}

impl ProfileStore {
    /// Create a new profile store.
    ///
    /// `master_key` must be at least 32 bytes of cryptographically random
    /// data. It is used to derive per-profile encryption keys.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileError::InvalidMasterKey`] if `master_key` is shorter
    /// than 32 bytes.
    pub fn new(
        store_path: PathBuf,
        master_key: Zeroizing<Vec<u8>>,
    ) -> ProfileResult<Self> {
        if master_key.len() < 32 {
            return Err(ProfileError::InvalidMasterKey {
                len: master_key.len(),
            });
        }
        Ok(Self {
            store_path,
            master_key,
        })
    }

    /// Open the profile store at the default location.
    ///
    /// The store lives at [`default_store_path`] and its master key is
    /// resolved via [`default_master_key`], so encrypted secrets written by
    /// one run can be decrypted by the next.
    pub fn open_default() -> ProfileResult<Self> {
        Self::new(default_store_path()?, default_master_key()?)
    }

    /// Load profiles from disk.
    fn load_profiles(&self) -> ProfileResult<Vec<StoredProfile>> {
        if !self.store_path.exists() {
            return Ok(Vec::new());
        }

        let content = fs_err::read_to_string(&self.store_path)
            .map_err(ProfileError::Io)?;

        toml::from_str::<ProfileCollection>(&content)
            .map(ProfileCollection::into_profiles)
            .map_err(|e| ProfileError::Toml(e.to_string()))
    }

    /// Save profiles to disk.
    fn save_profiles(&self, profiles: &[StoredProfile]) -> ProfileResult<()> {
        let dir = self.store_path.parent().ok_or_else(|| {
            ProfileError::Io(io::Error::new(
                io::ErrorKind::InvalidInput,
                "store path has no parent directory",
            ))
        })?;

        // The store holds encrypted secrets: create it and its files private
        // from the start, and replace them atomically.
        create_private_dir(dir).map_err(ProfileError::Io)?;

        let collection = ProfileCollection::new(profiles.to_vec());
        let content = toml::to_string_pretty(&collection)
            .map_err(|e| ProfileError::Toml(e.to_string()))?;

        write_private_file(&self.store_path, &content)
            .map_err(ProfileError::Io)
    }

    /// Path of the sidecar lock file guarding mutations of this store.
    ///
    /// `profiles.toml` becomes `profiles.toml.lock`. The lock file is never
    /// renamed or removed, so every writer locks the same inode.
    fn lock_path(&self) -> PathBuf {
        let mut path = self.store_path.clone().into_os_string();
        path.push(".lock");
        PathBuf::from(path)
    }

    /// Run `mutation` while holding the store's exclusive write lock.
    ///
    /// The lock is taken before the store is read back, so a mutation
    /// always starts from the state the previous writer left behind, and it
    /// is held until the closure has saved its own result.
    fn with_write_lock<T>(
        &self,
        mutation: impl FnOnce(&Self) -> ProfileResult<T>,
    ) -> ProfileResult<T> {
        let _lock = StoreLock::acquire(&self.lock_path())?;
        mutation(self)
    }

    // ── CRUD operations ──

    /// List all profiles (without decrypted secrets).
    pub fn list(&self) -> ProfileResult<Vec<StoredProfile>> {
        self.load_profiles()
    }

    /// Get a profile by ID.
    pub fn get(&self, id: &str) -> ProfileResult<Option<StoredProfile>> {
        let profiles = self.load_profiles()?;
        Ok(profiles.into_iter().find(|p| p.id == id))
    }

    /// Add a new profile.
    ///
    /// Secrets are encrypted before storage. Returns the stored profile,
    /// whose secrets are no longer readable. Returns an error if a profile
    /// with the same ID already exists or if the ID is invalid (see
    /// [`ProfileError::InvalidId`]).
    pub fn add(&self, profile: PlainProfile) -> ProfileResult<StoredProfile> {
        validate_profile_id(&profile.id)?;
        self.with_write_lock(|store| {
            // Check for duplicates.
            let existing = store.load_profiles()?;
            if existing.iter().any(|p| p.id == profile.id) {
                return Err(ProfileError::AlreadyExists(profile.id.clone()));
            }

            // Encrypt secrets before storage.
            let stored = store.encrypt_profile(&profile)?;

            let mut profiles = existing;
            profiles.push(stored.clone());
            store.save_profiles(&profiles)?;

            Ok(stored)
        })
    }

    /// Update an existing profile.
    ///
    /// Returns the stored profile. Errors if the profile's ID is invalid
    /// (see [`ProfileError::InvalidId`]) or if the profile doesn't exist.
    pub fn update(
        &self,
        profile: PlainProfile,
    ) -> ProfileResult<StoredProfile> {
        validate_profile_id(&profile.id)?;
        self.with_write_lock(|store| {
            let mut profiles = store.load_profiles()?;
            let target = profiles
                .iter_mut()
                .find(|p| p.id == profile.id)
                .ok_or_else(|| ProfileError::NotFound(profile.id.clone()))?;

            // Encrypt secrets before storage.
            let stored = store.encrypt_profile(&profile)?;

            *target = stored.clone();
            store.save_profiles(&profiles)?;

            Ok(stored)
        })
    }

    /// Remove a profile by ID.
    pub fn remove(&self, id: &str) -> ProfileResult<Option<PlainProfile>> {
        let removed = self.with_write_lock(|store| {
            let mut profiles = store.load_profiles()?;
            let Some(removed) = profiles.iter().find(|p| p.id == id).cloned()
            else {
                return Ok(None);
            };
            profiles.retain(|p| p.id != id);
            store.save_profiles(&profiles)?;
            Ok(Some(removed))
        })?;

        // Decrypt secrets before returning, after the lock is released.
        removed.map(|p| self.decrypt_profile(&p)).transpose()
    }

    /// Get a profile with decrypted secrets.
    pub fn get_decrypted(
        &self,
        id: &str,
    ) -> ProfileResult<Option<PlainProfile>> {
        let profile = self.get(id)?;
        profile.map(|p| self.decrypt_profile(&p)).transpose()
    }

    /// List all profiles with decrypted secrets.
    pub fn list_decrypted(&self) -> ProfileResult<Vec<PlainProfile>> {
        let profiles = self.load_profiles()?;
        profiles
            .into_iter()
            .map(|p| self.decrypt_profile(&p))
            .collect()
    }

    // ── Encryption helpers ──

    /// Derive a per-profile encryption key using HKDF-SHA256.
    fn derive_key(&self, profile_id: &str) -> Zeroizing<[u8; 32]> {
        let hkdf =
            Hkdf::<Sha256>::new(Some(KEY_DERIVATION_SALT), &self.master_key);
        let mut key = Zeroizing::new([0u8; 32]);
        hkdf.expand(profile_id.as_bytes(), &mut *key)
            .expect("32 bytes is a valid HKDF output length");
        key
    }

    /// Derive a per-profile key with the legacy HMAC-SHA256 scheme.
    ///
    /// Only used to read v1 ciphertexts; new encryptions always use
    /// [`Self::derive_key`].
    fn legacy_derive_key(&self, profile_id: &str) -> Zeroizing<[u8; 32]> {
        let mut mac: HmacSha256 = KeyInit::new_from_slice(&self.master_key)
            .expect("HMAC can accept keys of any size");
        mac.update(profile_id.as_bytes());
        let result = mac.finalize().into_bytes();
        // Truncate to 32 bytes for the ChaCha20 key.
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&result[..32]);
        key
    }

    /// Cipher for one profile, derived from the master key.
    fn cipher(&self, profile_id: &str) -> ChaCha20Poly1305 {
        let key = self.derive_key(profile_id);
        ChaCha20Poly1305::new(&Key::from(*key))
    }

    /// Cipher for decrypting legacy v1 ciphertext of one profile.
    fn legacy_cipher(&self, profile_id: &str) -> ChaCha20Poly1305 {
        let key = self.legacy_derive_key(profile_id);
        ChaCha20Poly1305::new(&Key::from(*key))
    }

    /// Turn a profile with plaintext secrets into one that can be stored.
    fn encrypt_profile(
        &self,
        profile: &PlainProfile,
    ) -> ProfileResult<StoredProfile> {
        let secrets = profile
            .secrets
            .encrypt(&profile.id, &self.cipher(&profile.id))?;
        Ok(profile.clone().with_secrets(secrets))
    }

    /// Turn a stored profile into one with readable secrets.
    fn decrypt_profile(
        &self,
        profile: &StoredProfile,
    ) -> ProfileResult<PlainProfile> {
        let secrets = profile.secrets.decrypt(
            &profile.id,
            &self.cipher(&profile.id),
            &self.legacy_cipher(&profile.id),
        )?;
        Ok(profile.clone().with_secrets(secrets))
    }

    /// Resolve a profile by ID into a filesystem provider.
    ///
    /// This method loads the profile, decrypts its secrets, and constructs
    /// a [`Provider`] from the profile's settings. The returned provider
    /// is ready for I/O operations.
    ///
    /// # Errors
    ///
    /// Returns a [`ProviderError::Unimplemented`] for a profile whose
    /// provider type has no backend yet (S3 and WebDAV), a
    /// [`ProviderError::PlaintextRefused`] for an FTP profile that would
    /// connect without TLS and without `allow_insecure = true`, and a
    /// [`ProviderError::Profile`] if the profile is missing or incomplete.
    pub fn resolve(
        &self,
        id: &str,
    ) -> std::result::Result<Provider, ProviderError> {
        let profile = self
            .get_decrypted(id)?
            .ok_or_else(|| ProfileError::NotFound(id.to_string()))?;

        Provider::from_profile(&profile)
    }

    /// Resolve all profiles into filesystem providers.
    ///
    /// Profiles that fail to resolve are not silently dropped: their errors
    /// are returned alongside the resolved providers, so a frontend can
    /// report which profiles were skipped and why.
    ///
    /// # Errors
    ///
    /// Returns a [`ProfileError`] if the store itself cannot be read or a
    /// stored secret cannot be decrypted.
    pub fn resolve_all(&self) -> ProfileResult<ResolvedProfiles> {
        let profiles = self.list_decrypted()?;
        let mut resolved = Vec::new();
        let mut errors = Vec::new();

        for profile in profiles {
            match Provider::from_profile(&profile) {
                Ok(provider) => {
                    resolved.push((profile.id.clone(), provider));
                }
                Err(e) => {
                    errors.push((profile.id.clone(), e));
                }
            }
        }

        Ok(ResolvedProfiles {
            providers: resolved,
            errors,
        })
    }
}

/// The outcome of [`ProfileStore::resolve_all`].
///
/// Partial success is the normal case: a store may legitimately hold
/// profiles whose backend is not implemented yet. Splitting providers from
/// errors keeps the skipped ones visible to the user instead of letting
/// them disappear from a listing.
#[derive(Debug)]
pub struct ResolvedProfiles {
    /// The profiles that resolved, as (profile_id, provider) pairs.
    pub providers: Vec<(String, Provider)>,
    /// The profiles that were skipped, with the reason for each.
    pub errors: Vec<(String, ProviderError)>,
}

// ---------------------------------------------------------------------------
// Default paths and master key
// ---------------------------------------------------------------------------

/// The environment variable name for the master key.
///
/// The key should be a hex-encoded 32-byte value (64 hex characters).
pub const MASTER_KEY_ENV: &str = "COCOMO_MASTER_KEY";

/// Write `content` to `path` atomically, restricting it to the owner.
///
/// The store and the config file hold encrypted secrets and the master key,
/// so they are created owner-read/write only and replaced atomically: a
/// crash or a full disk leaves either the previous or the new content,
/// never a truncated file.
fn write_private_file(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        // The state directory must not be readable by anyone else, not
        // even momentarily while the file is being created.
        create_private_dir(parent)?;
    }
    atomic::write_atomic(path, content.as_bytes(), FilePermissions::Private)
}

/// Return the default profile store path, `profiles.toml` inside
/// [`ConfigPaths::config_dir`].
pub fn default_store_path() -> Result<PathBuf, ConfigDirError> {
    Ok(ConfigPaths::platform_default()?.store_path())
}

/// Return the default config file path (`cocomo/config.toml` next to
/// `profiles.toml`).
pub fn default_config_path() -> Result<PathBuf, ConfigDirError> {
    Ok(ConfigPaths::platform_default()?.config_path())
}

/// Serialized form of `config.toml`.
#[derive(Debug, Default, Deserialize, Serialize)]
struct ConfigFile {
    /// Hex-encoded master key for the profile store.
    ///
    /// The key is stored as plaintext hex protected only by owner-only
    /// file permissions; keeping it in the OS keychain instead would
    /// require a second secret to encrypt it, which solves nothing.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    master_key: Option<String>,
    /// The `[copy]` section: global `cp`-like copy options shared by the
    /// TUI and the GUI. `None` when the section is absent, i.e. the
    /// built-in [`CopyOptions::default`] apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    copy: Option<CopyFile>,
    /// The `[compare]` section: global comparison defaults shared by the
    /// TUI and the GUI. `None` when the section is absent, i.e. the
    /// built-in [`CompareConfig::default`] apply.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    compare: Option<CompareFile>,
}

/// Serialized form of the `[copy]` section in `config.toml`.
///
/// Every field is optional so a partially written section keeps working:
/// entries the file omits fall back to the built-in defaults when the
/// section is resolved into [`CopyOptions`].
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
struct CopyFile {
    /// Copy symbolic links as symbolic links and preserve hard links.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preserve_links: Option<bool>,
    /// Preserve mode bits, ACLs, and extended attributes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preserve_mode: Option<bool>,
    /// Preserve all available timestamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    preserve_timestamps: Option<bool>,
    /// Maximum size in bytes of a single transferred file. An absent
    /// entry resolves to the built-in bounded default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    max_transfer_size: Option<u64>,
}

impl CopyFile {
    /// Resolve the section into complete copy options: entries the file
    /// omits fall back to [`CopyOptions::default`].
    fn to_options(&self) -> CopyOptions {
        let defaults = CopyOptions::default();
        CopyOptions {
            preserve_links: self
                .preserve_links
                .unwrap_or(defaults.preserve_links),
            preserve_mode: self
                .preserve_mode
                .unwrap_or(defaults.preserve_mode),
            preserve_timestamps: self
                .preserve_timestamps
                .unwrap_or(defaults.preserve_timestamps),
            max_transfer_size: self
                .max_transfer_size
                .unwrap_or(defaults.max_transfer_size),
        }
    }

    /// Render complete copy options as an explicit section: every entry is
    /// written, so the file fully documents the current defaults.
    fn from_options(options: &CopyOptions) -> Self {
        Self {
            preserve_links: Some(options.preserve_links),
            preserve_mode: Some(options.preserve_mode),
            preserve_timestamps: Some(options.preserve_timestamps),
            max_transfer_size: Some(options.max_transfer_size),
        }
    }
}

/// Serialized form of the `[compare]` section in `config.toml`.
///
/// Every field is optional so a partially written section keeps working:
/// entries the file omits fall back to the built-in defaults of
/// [`CompareConfig`] when the section is resolved.
#[derive(Clone, Debug, Default, Eq, PartialEq, Deserialize, Serialize)]
struct CompareFile {
    /// Resolve links to their final target before comparing them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    follow_links: Option<bool>,
}

impl CompareFile {
    /// Resolve the section into the effective "Follow links" setting: an
    /// entry the file omits falls back to [`CompareConfig::default`].
    fn to_follow_links(&self) -> bool {
        self.follow_links
            .unwrap_or_else(|| CompareConfig::default().follow_links)
    }

    /// Render the setting as an explicit section: the entry is always
    /// written, so the file fully documents the current default.
    fn from_follow_links(follow_links: bool) -> Self {
        Self {
            follow_links: Some(follow_links),
        }
    }
}

/// Resolve the master key for the default profile store.
///
/// Checks the `COCOMO_MASTER_KEY` environment variable first, then a legacy
/// `master_key` entry in `config.toml` (migrating it to the keychain when
/// possible), then the keychain, and finally generates a fresh random key
/// stored in the keychain or, when that is unavailable, in `config.toml`
/// (with owner-only permissions) so encrypted secrets stay decryptable on
/// the next run.
pub fn default_master_key() -> ProfileResult<Zeroizing<Vec<u8>>> {
    master_key(&default_config_path()?)
}

/// Read the master key for a profile store from the explicit config
/// file `config_path`, using the system keychain backend.
pub fn master_key(config_path: &Path) -> ProfileResult<Zeroizing<Vec<u8>>> {
    read_master_key_with(config_path, &SystemKeyStorage::new())
}

/// Read the master key with an injectable key-storage backend.
///
/// Resolution order is `COCOMO_MASTER_KEY`, a valid legacy key in the
/// config file, the keychain, and finally a freshly generated key.
fn read_master_key_with(
    config_path: &Path,
    keychain: &dyn KeyStorage,
) -> ProfileResult<Zeroizing<Vec<u8>>> {
    if let Ok(hex_key) = env::var(MASTER_KEY_ENV) {
        let hex_key = Zeroizing::new(hex_key);
        if let Ok(bytes) = hex::decode(&*hex_key) {
            let bytes = Zeroizing::new(bytes);
            if bytes.len() >= 32 {
                return Ok(bytes);
            }
        }
    }

    let config = read_config(config_path)?;
    if let Some(hex_key) = config.master_key {
        let hex_key = Zeroizing::new(hex_key);
        if let Ok(bytes) = hex::decode(&*hex_key) {
            let bytes = Zeroizing::new(bytes);
            if bytes.len() >= 32 {
                let encoded = Zeroizing::new(hex::encode(&*bytes));
                if keychain
                    .write(MASTER_KEY_SERVICE, MASTER_KEY_ACCOUNT, &encoded)
                    .is_ok()
                {
                    remove_master_key(config_path)?;
                }
                return Ok(bytes);
            }
        }
    }

    if let Some(hex_key) =
        keychain.read(MASTER_KEY_SERVICE, MASTER_KEY_ACCOUNT)
    {
        let hex_key = Zeroizing::new(hex_key);
        if let Ok(bytes) = hex::decode(&*hex_key) {
            let bytes = Zeroizing::new(bytes);
            if bytes.len() >= 32 {
                return Ok(bytes);
            }
        }
    }

    let mut key = Zeroizing::new(vec![0u8; 32]);
    SysRng.try_fill_bytes(key.as_mut_slice()).map_err(|e| {
        ProfileError::EntropyUnavailable {
            reason: e.to_string(),
        }
    })?;
    let encoded = Zeroizing::new(hex::encode(&*key));
    if keychain
        .write(MASTER_KEY_SERVICE, MASTER_KEY_ACCOUNT, &encoded)
        .is_ok()
    {
        return Ok(key);
    }
    // Propagate: silently swallowing this would encrypt the next secrets
    // with a key that dies with the process.
    write_master_key(config_path, &key)?;
    Ok(key)
}

/// Parse `config.toml`, treating a missing file as an empty config.
///
/// A file that exists but does not parse is an error: writers merge into
/// the parsed config, so silently dropping its entries is not an option.
fn read_config(config_path: &Path) -> ProfileResult<ConfigFile> {
    if !config_path.exists() {
        return Ok(ConfigFile::default());
    }
    let content =
        fs_err::read_to_string(config_path).map_err(ProfileError::Io)?;
    toml::from_str(&content).map_err(|e| ProfileError::Toml(e.to_string()))
}

/// Persist `config` to `config.toml`, preserving all other entries.
///
/// The file may hold the master key, so it is written with owner-only
/// permissions.
fn write_config(config_path: &Path, config: &ConfigFile) -> ProfileResult<()> {
    let content = toml::to_string_pretty(config)
        .map_err(|e| ProfileError::Toml(e.to_string()))?;

    // The master key protects the encrypted secrets: keep it owner-only and
    // never leave a partially written config behind.
    write_private_file(config_path, &content).map_err(ProfileError::Io)
}

/// Persist a freshly generated master key to `config.toml`.
///
/// Entries the file already holds (e.g. the `[copy]` section) are
/// preserved.
fn write_master_key(config_path: &Path, key: &[u8]) -> ProfileResult<()> {
    let mut config = read_config(config_path)?;
    let hex_key = Zeroizing::new(hex::encode(key));
    config.master_key = Some(hex_key.to_string());
    write_config(config_path, &config)
}

/// Remove the legacy master-key entry from `config.toml`.
///
/// Every other section, notably `[copy]` and `[compare]`, is preserved.
fn remove_master_key(config_path: &Path) -> ProfileResult<()> {
    let mut config = read_config(config_path)?;
    if config.master_key.take().is_some() {
        write_config(config_path, &config)?;
    }
    Ok(())
}

/// Read the global copy defaults from `config.toml`.
///
/// The `[copy]` section is the cross-app home of the copy options, shared
/// by the TUI and the GUI. A missing file or section yields
/// [`CopyOptions::default`]; a partially written section resolves its
/// absent entries to the built-in defaults.
pub fn copy_defaults() -> ProfileResult<CopyOptions> {
    copy_defaults_at(&default_config_path()?)
}

/// Read the global copy defaults from the explicit config file
/// `config_path`.
///
/// This is the path-taking variant of [`copy_defaults`].
pub fn copy_defaults_at(config_path: &Path) -> ProfileResult<CopyOptions> {
    let config = read_config(config_path)?;
    Ok(match config.copy {
        Some(copy) => copy.to_options(),
        None => CopyOptions::default(),
    })
}

/// Persist the global copy defaults to `config.toml`.
///
/// Writes an explicit `[copy]` section with all four options, preserving
/// the other entries of the file (notably the master key).
pub fn set_copy_defaults(options: &CopyOptions) -> ProfileResult<()> {
    set_copy_defaults_at(&default_config_path()?, options)
}

/// Write the global copy defaults to the explicit config file
/// `config_path`.
///
/// This is the path-taking variant of [`set_copy_defaults`].
pub fn set_copy_defaults_at(
    config_path: &Path,
    options: &CopyOptions,
) -> ProfileResult<()> {
    let mut config = read_config(config_path)?;
    config.copy = Some(CopyFile::from_options(options));
    write_config(config_path, &config)
}

/// Read the global "Follow links" comparison default from `config.toml`.
///
/// The `[compare]` section is the cross-app home of the comparison
/// defaults, shared by the TUI and the GUI. A missing file or section
/// yields [`CompareConfig::default`]'s `follow_links`; a partially
/// written section resolves its absent entries to the built-in defaults.
pub fn compare_defaults() -> ProfileResult<bool> {
    compare_defaults_at(&default_config_path()?)
}

/// Read the global "Follow links" comparison default from the explicit
/// config file `config_path`.
///
/// This is the path-taking variant of [`compare_defaults`].
pub fn compare_defaults_at(config_path: &Path) -> ProfileResult<bool> {
    let config = read_config(config_path)?;
    Ok(match config.compare {
        Some(compare) => compare.to_follow_links(),
        None => CompareConfig::default().follow_links,
    })
}

/// Persist the global "Follow links" comparison default to
/// `config.toml`.
///
/// Writes an explicit `[compare]` section, preserving the other entries
/// of the file (notably the master key and the `[copy]` section).
pub fn set_compare_defaults(follow_links: bool) -> ProfileResult<()> {
    set_compare_defaults_at(&default_config_path()?, follow_links)
}

/// Write the global "Follow links" comparison default to the explicit
/// config file `config_path`.
///
/// This is the path-taking variant of [`set_compare_defaults`].
pub fn set_compare_defaults_at(
    config_path: &Path,
    follow_links: bool,
) -> ProfileResult<()> {
    let mut config = read_config(config_path)?;
    config.compare = Some(CompareFile::from_follow_links(follow_links));
    write_config(config_path, &config)
}

// ---------------------------------------------------------------------------
// Profile editing schema
// ---------------------------------------------------------------------------

/// The provider kinds a profile can configure, in display order. Local
/// endpoints need no profile, so they are not offered.
pub const KINDS: [ProviderType; 5] = [
    ProviderType::Ftp,
    ProviderType::Sftp,
    ProviderType::S3,
    ProviderType::WebDav,
    ProviderType::Zip,
];

/// The kind of control a settings field is rendered with.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FieldKind {
    /// A free-text value.
    Text,
    /// An independent true/false choice. The `default` is the value the
    /// resolver chain uses when the profile carries no such setting, so
    /// that the switch shows what saving would resolve to.
    Bool { default: bool },
}

/// One settings field of a provider kind.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct FieldSpec {
    /// The profile settings key the field writes.
    pub key: &'static str,
    /// The form label.
    pub label: &'static str,
    /// How the field is rendered and stored.
    pub kind: FieldKind,
}

/// The settings fields of each offered provider kind, in display order.
pub fn fields_for(kind: ProviderType) -> &'static [FieldSpec] {
    match kind {
        ProviderType::Ftp => &[
            FieldSpec {
                key: "host",
                label: "Host",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "port",
                label: "Port",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "username",
                label: "Username",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "tls",
                label: "TLS",
                // `Provider::ftp_transport_policy` resolves an absent `tls`
                // to false for FTP, which the same policy then refuses as a
                // plaintext endpoint unless the profile opts in with
                // `allow_insecure = true`.
                kind: FieldKind::Bool { default: false },
            },
            FieldSpec {
                key: "root_path",
                label: "Root path",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::Sftp => &[
            FieldSpec {
                key: "host",
                label: "Host",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "port",
                label: "Port",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "username",
                label: "Username",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "key_file",
                label: "Private key file",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "root_path",
                label: "Root path",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::S3 => &[
            FieldSpec {
                key: "region",
                label: "Region",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "bucket",
                label: "Bucket",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "prefix",
                label: "Prefix",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::WebDav => &[
            FieldSpec {
                key: "base_url",
                label: "Base URL",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "username",
                label: "Username",
                kind: FieldKind::Text,
            },
            FieldSpec {
                key: "tls",
                label: "TLS",
                // `from_profile` resolves an absent `tls` to true for WebDAV.
                kind: FieldKind::Bool { default: true },
            },
            FieldSpec {
                key: "root_path",
                label: "Root path",
                kind: FieldKind::Text,
            },
        ],
        ProviderType::Zip => &[FieldSpec {
            key: "archive",
            label: "Archive file",
            kind: FieldKind::Text,
        }],
        ProviderType::Local => &[],
    }
}

/// Whether the kind authenticates with a password secret.
pub fn has_secret(kind: ProviderType) -> bool {
    matches!(
        kind,
        ProviderType::Ftp | ProviderType::Sftp | ProviderType::WebDav
    )
}

/// A short one-line summary of a profile for the list rows.
///
/// Generic over the secrets state: the summary reads settings only, so it
/// works both for the stored profiles the list shows and for the decrypted
/// profile the editor is filled from.
pub fn profile_summary<S: SecretState>(profile: &Profile<S>) -> String {
    let endpoint = ["host", "base_url", "bucket", "archive"]
        .iter()
        .find_map(|key| profile.setting(key))
        .unwrap_or("");
    if endpoint.is_empty() {
        profile.provider_type.to_string()
    } else {
        format!("{} · {}", profile.provider_type, endpoint)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::{
        fs,
        path::Path,
        sync::{Barrier, mpsc},
        thread,
        time::Duration,
    };

    use tempfile::tempdir;

    use super::*;
    use crate::{fs::NodeFileSystem, secrets::KeyStorageError};

    fn make_test_store() -> (ProfileStore, PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("cocomo-profile-test-{}", std::process::id()));
        let path = dir.join("profiles.toml");
        let key = Zeroizing::new(vec![0xAB; 32]);
        let store = ProfileStore::new(path.clone(), key).unwrap();
        (store, dir)
    }

    fn cleanup(dir: &Path) {
        let _ = fs_err::remove_dir_all(dir);
    }

    /// Path of the sidecar file the store must lock for its mutations.
    ///
    /// Derived here rather than through the store so the test pins the path
    /// the store has to use instead of agreeing with whatever it picks.
    fn sidecar_lock_path(store_path: &Path) -> PathBuf {
        let mut path = store_path.as_os_str().to_os_string();
        path.push(".lock");
        PathBuf::from(path)
    }

    /// Open an independent [`ProfileStore`] at `store_path`.
    fn store_at(path: &Path, key: &Zeroizing<Vec<u8>>) -> ProfileStore {
        ProfileStore::new(path.to_path_buf(), key.clone()).unwrap()
    }

    /// Run `mutate` while a competing writer holds the store's write lock.
    ///
    /// Asserts that the mutation blocks until the lock is released, then
    /// returns its result.
    fn mutate_while_lock_held(
        store_path: &Path,
        mutate: impl FnOnce() -> ProfileResult<()> + Send,
    ) -> ProfileResult<()> {
        // A competing writer: a separate handle on the sidecar lock file,
        // whose lock conflicts with the one the store has to take.
        let held = fs_err::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .open(sidecar_lock_path(store_path))
            .unwrap();
        held.file().lock().unwrap();

        let (done_tx, done_rx) = mpsc::channel();
        thread::scope(|scope| {
            let worker = scope.spawn(move || {
                let result = mutate();
                done_tx.send(()).unwrap();
                result
            });

            // Nothing may come back while we hold the lock: a mutation that
            // gets past it ignores the lock the store is supposed to take.
            match done_rx.recv_timeout(Duration::from_millis(300)) {
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Ok(()) => {
                    panic!("the mutation ran while the write lock was held")
                }
                Err(e) => panic!("unexpected channel failure: {e}"),
            }

            // Closing our handle releases the lock, so the mutation the
            // wait above held back can now finish.
            drop(held);
            worker.join().unwrap()
        })
    }

    struct FakeKeyStorage {
        entries: std::cell::RefCell<BTreeMap<(String, String), String>>,
        fail_writes: bool,
    }

    impl FakeKeyStorage {
        fn new() -> Self {
            Self {
                entries: std::cell::RefCell::new(BTreeMap::new()),
                fail_writes: false,
            }
        }

        fn failing() -> Self {
            Self {
                entries: std::cell::RefCell::new(BTreeMap::new()),
                fail_writes: true,
            }
        }

        fn with_entry(service: &str, account: &str, secret: &str) -> Self {
            let storage = Self::new();
            storage
                .entries
                .borrow_mut()
                .insert((service.into(), account.into()), secret.into());
            storage
        }

        fn entry(&self, service: &str, account: &str) -> Option<String> {
            self.entries
                .borrow()
                .get(&(service.into(), account.into()))
                .cloned()
        }
    }

    impl KeyStorage for FakeKeyStorage {
        fn read(&self, service: &str, account: &str) -> Option<String> {
            self.entry(service, account)
        }

        fn write(
            &self,
            service: &str,
            account: &str,
            secret: &str,
        ) -> Result<(), KeyStorageError> {
            if self.fail_writes {
                return Err(KeyStorageError::new("injected keychain failure"));
            }
            self.entries
                .borrow_mut()
                .insert((service.into(), account.into()), secret.into());
            Ok(())
        }

        fn delete(
            &self,
            service: &str,
            account: &str,
        ) -> Result<(), KeyStorageError> {
            self.entries
                .borrow_mut()
                .remove(&(service.into(), account.into()));
            Ok(())
        }
    }

    #[test]
    fn provider_type_scheme() {
        assert_eq!(ProviderType::Local.scheme(), "file");
        assert_eq!(ProviderType::Ftp.scheme(), "ftp");
        assert_eq!(ProviderType::Sftp.scheme(), "sftp");
        assert_eq!(ProviderType::S3.scheme(), "s3");
        assert_eq!(ProviderType::WebDav.scheme(), "webdav");
        assert_eq!(ProviderType::Zip.scheme(), "zip");
    }

    #[test]
    fn provider_type_display() {
        assert_eq!(format!("{}", ProviderType::Local), "local");
        assert_eq!(format!("{}", ProviderType::Ftp), "ftp");
        assert_eq!(format!("{}", ProviderType::Sftp), "sftp");
        assert_eq!(format!("{}", ProviderType::S3), "s3");
        assert_eq!(format!("{}", ProviderType::WebDav), "webdav");
        assert_eq!(format!("{}", ProviderType::Zip), "zip");
    }

    #[test]
    fn profile_new_and_setting() {
        let mut profile = Profile::new("my-ftp", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("port".into(), "21".into());

        assert_eq!(profile.id, "my-ftp");
        assert_eq!(profile.provider_type, ProviderType::Ftp);
        assert_eq!(profile.setting("host"), Some("ftp.example.com"));
        assert_eq!(profile.setting("missing"), None);
        assert_eq!(profile.scheme(), "ftp");
    }

    #[test]
    fn profile_display() {
        let profile = Profile::new("test-s3", ProviderType::S3);
        assert_eq!(format!("{profile}"), "test-s3 (s3)");
    }

    #[test]
    fn plain_secrets_basic() {
        let mut secrets = PlainSecrets::new();
        secrets.set("password".into(), "supersecret".into());
        secrets.set("token".into(), "abc123".into());

        assert_eq!(secrets.get("password"), Some("supersecret"));
        assert_eq!(secrets.len(), 2);
        assert!(!secrets.is_empty());

        let removed = secrets.remove("token");
        assert_eq!(removed.as_deref().map(String::as_str), Some("abc123"));
        assert_eq!(secrets.len(), 1);
        assert!(!secrets.contains_key("token"));
    }

    #[test]
    fn plain_secrets_release_zeroizing_values() {
        let map = BTreeMap::from([
            ("a".to_string(), "one".to_string()),
            ("b".to_string(), "two".to_string()),
        ]);
        let mut secrets = PlainSecrets::from_map(map);
        let removed: Option<Zeroizing<String>> = secrets.remove("a");
        assert_eq!(removed.as_deref().map(String::as_str), Some("one"));
        secrets.set("c".into(), "three".into());

        let inner: BTreeMap<String, Zeroizing<String>> = secrets.into_inner();
        assert_eq!(inner["b"].as_str(), "two");
        assert_eq!(inner["c"].as_str(), "three");
    }

    #[test]
    fn plain_secrets_are_not_serializable() {
        let mut secrets = PlainSecrets::new();
        secrets.set("key".into(), "value".into());

        assert!(
            !SerializeProbe(&secrets).is_serializable(),
            "plaintext secrets must never implement Serialize"
        );
    }

    #[test]
    fn encrypted_secrets_round_trip() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("round-trip", ProviderType::Ftp);
        profile.secrets.set("key".into(), "value".into());
        let stored = store.add(profile).unwrap();

        let content = toml::to_string(&stored.secrets).unwrap();
        // The key survives, the value only as base64 ciphertext.
        assert!(content.contains("key"));
        assert!(!content.contains("\"value\""));

        let deserialized: EncryptedSecrets = toml::from_str(&content).unwrap();
        assert_eq!(deserialized.len(), 1);
        assert!(deserialized.keys().eq(["key"]));

        cleanup(&dir);
    }

    #[test]
    fn profile_serialization() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("test", ProviderType::Ftp);
        profile.set_setting("host".into(), "example.com".into());
        let stored = store.add(profile).unwrap();

        let toml = toml::to_string_pretty(&stored).unwrap();
        assert!(toml.contains("id = \"test\""));
        assert!(toml.contains("provider_type = \"ftp\""));

        let deserialized: StoredProfile = toml::from_str(&toml).unwrap();
        assert_eq!(deserialized.id, "test");
        assert_eq!(deserialized.provider_type, ProviderType::Ftp);

        cleanup(&dir);
    }

    #[test]
    fn secrets_round_trip_through_the_store() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("rt", ProviderType::Sftp);
        profile.secrets.set("password".into(), "pässwörd".into());
        profile.secrets.set("username".into(), "user".into());
        store.add(profile).unwrap();

        let decrypted = store
            .get_decrypted("rt")
            .unwrap()
            .expect("profile should exist");
        assert_eq!(decrypted.secrets.get("password"), Some("pässwörd"));
        assert_eq!(decrypted.secrets.get("username"), Some("user"));

        // Updating a profile re-encrypts, so the ciphertext must stay
        // decryptable with the same per-profile key.
        let mut updated = decrypted.clone();
        updated.secrets.set("password".into(), "second".into());
        store.update(updated).unwrap();

        let decrypted = store
            .get_decrypted("rt")
            .unwrap()
            .expect("profile should exist");
        assert_eq!(decrypted.secrets.get("password"), Some("second"));
        assert_eq!(decrypted.secrets.get("username"), Some("user"));

        cleanup(&dir);
    }

    #[test]
    fn profile_store_add_and_get() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("my-ftp", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("port".into(), "21".into());

        let added = store.add(profile).unwrap();
        assert_eq!(added.id, "my-ftp");

        let found =
            store.get("my-ftp").unwrap().expect("profile should exist");
        assert_eq!(found.id, "my-ftp");
        assert_eq!(found.setting("host"), Some("ftp.example.com"));

        cleanup(&dir);
    }

    #[test]
    fn profile_store_add_duplicate() {
        let (store, dir) = make_test_store();

        let profile1 = Profile::new("dup", ProviderType::S3);
        store.add(profile1).unwrap();

        let profile2 = Profile::new("dup", ProviderType::Ftp);
        let result = store.add(profile2);
        assert!(result.is_err());

        let ProfileError::AlreadyExists(id) = result.unwrap_err() else {
            panic!("expected AlreadyExists error");
        };
        assert_eq!(id, "dup");

        cleanup(&dir);
    }

    #[test]
    fn profile_store_add_rejects_invalid_ids() {
        // Issue #153: ids containing `:` or path separators collide with
        // endpoint lookup keys and cache namespaces and are refused.
        let (store, dir) = make_test_store();

        for id in ["", "work:ftp", "a/b", "a\\b"] {
            let profile = Profile::new(id, ProviderType::Local);
            let result = store.add(profile);
            assert!(
                matches!(result, Err(ProfileError::InvalidId(_))),
                "add accepted invalid id {id:?}"
            );
        }

        cleanup(&dir);
    }

    #[test]
    fn profile_store_update_rejects_invalid_ids() {
        let (store, dir) = make_test_store();

        let profile = Profile::new("work:ftp", ProviderType::Local);
        let result = store.update(profile);
        assert!(matches!(result, Err(ProfileError::InvalidId(_))));

        cleanup(&dir);
    }

    #[test]
    fn profile_store_remove() {
        let (store, dir) = make_test_store();

        let profile = Profile::new("removable", ProviderType::S3);
        store.add(profile).unwrap();

        let removed = store.remove("removable").unwrap();
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().id, "removable");

        let gone = store.get("removable").unwrap();
        assert!(gone.is_none());

        cleanup(&dir);
    }

    #[test]
    fn profile_store_remove_nonexistent() {
        let (store, dir) = make_test_store();

        let removed = store.remove("nonexistent").unwrap();
        assert!(removed.is_none());

        cleanup(&dir);
    }

    #[test]
    fn profile_store_mutations_wait_for_the_write_lock() {
        // Issue #201: the read-modify-write cycle must be serialized by an
        // advisory lock on the sidecar file beside the store, so no other
        // process or window can save over the changes made under it.
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("profiles.toml");
        let store = store_at(&store_path, &Zeroizing::new(vec![0xAB; 32]));
        store.add(Profile::new("seed", ProviderType::S3)).unwrap();

        mutate_while_lock_held(&store_path, || {
            store
                .add(Profile::new("added", ProviderType::Local))
                .map(|_| ())
        })
        .unwrap();

        mutate_while_lock_held(&store_path, || {
            store
                .update(Profile::new("seed", ProviderType::Local))
                .map(|_| ())
        })
        .unwrap();

        mutate_while_lock_held(&store_path, || {
            store.remove("seed").map(|_| ())
        })
        .unwrap();
    }

    #[test]
    fn concurrent_adds_do_not_lose_updates() {
        // Issue #201: two writers that both read the store before either
        // has saved overwrite each other's profile. Enough aligned rounds
        // make that overlap certain unless the mutations are serialized.
        const WRITERS: usize = 8;
        const ROUNDS: usize = 16;

        for round in 0..ROUNDS {
            let dir = tempdir().unwrap();
            let store_path = dir.path().join("profiles.toml");
            let key = Zeroizing::new(vec![0xAB; 32]);
            store_at(&store_path, &key)
                .add(Profile::new("seed", ProviderType::Local))
                .unwrap();

            let barrier = Barrier::new(WRITERS);
            thread::scope(|scope| {
                for n in 0..WRITERS {
                    let store = store_at(&store_path, &key);
                    let barrier = &barrier;
                    scope.spawn(move || {
                        // Release all writers at once so their
                        // read-modify-write cycles overlap.
                        barrier.wait();
                        store
                            .add(Profile::new(
                                format!("writer-{n}"),
                                ProviderType::Local,
                            ))
                            .unwrap();
                    });
                }
            });

            let store = store_at(&store_path, &key);
            let ids: Vec<String> =
                store.list().unwrap().into_iter().map(|p| p.id).collect();
            assert_eq!(
                ids.len(),
                WRITERS + 1,
                "round {round} lost a profile: {ids:?}"
            );
            for n in 0..WRITERS {
                let id = format!("writer-{n}");
                assert!(
                    ids.contains(&id),
                    "round {round} lost profile {id}: {ids:?}"
                );
            }
        }
    }

    #[test]
    fn profile_store_list() {
        let (store, dir) = make_test_store();

        let ftp = Profile::new("ftp1", ProviderType::Ftp);
        let s3 = Profile::new("s3-1", ProviderType::S3);
        store.add(ftp).unwrap();
        store.add(s3).unwrap();

        let list = store.list().unwrap();
        assert_eq!(list.len(), 2);
        assert!(list.iter().any(|p| p.id == "ftp1"));
        assert!(list.iter().any(|p| p.id == "s3-1"));

        cleanup(&dir);
    }

    #[test]
    fn profile_store_secrets_encryption_roundtrip() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("secure-ftp", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.secrets.set("password".into(), "hunter2".into());
        profile.secrets.set("access_key".into(), "AKIA1234".into());

        store.add(profile).unwrap();

        // Read the raw file and verify secrets are encrypted (base64, not
        // plaintext).
        let content = fs_err::read_to_string(&store.store_path).unwrap();
        assert!(!content.contains("hunter2"));
        assert!(!content.contains("AKIA1234"));

        // Decrypt and verify.
        let decrypted = store
            .get_decrypted("secure-ftp")
            .unwrap()
            .expect("should exist");
        assert_eq!(decrypted.secrets.get("password"), Some("hunter2"));
        assert_eq!(decrypted.secrets.get("access_key"), Some("AKIA1234"));

        cleanup(&dir);
    }

    #[test]
    fn profile_store_update() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("updatable", ProviderType::Ftp);
        profile.set_setting("host".into(), "old.example.com".into());
        store.add(profile).unwrap();

        let mut updated = Profile::new("updatable", ProviderType::Ftp);
        updated.set_setting("host".into(), "new.example.com".into());
        updated.secrets.set("password".into(), "newpass".into());

        let result = store.update(updated).unwrap();
        assert_eq!(result.setting("host"), Some("new.example.com"));

        let decrypted = store
            .get_decrypted("updatable")
            .unwrap()
            .expect("should exist");
        assert_eq!(decrypted.setting("host"), Some("new.example.com"));
        assert_eq!(decrypted.secrets.get("password"), Some("newpass"));

        cleanup(&dir);
    }

    #[test]
    fn profile_store_update_nonexistent() {
        let (store, dir) = make_test_store();

        let profile = Profile::new("no-such-profile", ProviderType::S3);
        let result = store.update(profile);
        assert!(result.is_err());

        let ProfileError::NotFound(id) = result.unwrap_err() else {
            panic!("expected NotFound error");
        };
        assert_eq!(id, "no-such-profile");

        cleanup(&dir);
    }

    #[test]
    fn profile_store_list_decrypted() {
        let (store, dir) = make_test_store();

        let mut p1 = Profile::new("a", ProviderType::Ftp);
        p1.secrets.set("password".into(), "pass-a".into());

        let mut p2 = Profile::new("b", ProviderType::S3);
        p2.secrets.set("access_key".into(), "key-b".into());

        store.add(p1).unwrap();
        store.add(p2).unwrap();

        let list = store.list_decrypted().unwrap();
        assert_eq!(list.len(), 2);

        let a = list.iter().find(|p| p.id == "a").expect("profile a");
        assert_eq!(a.secrets.get("password"), Some("pass-a"));

        let b = list.iter().find(|p| p.id == "b").expect("profile b");
        assert_eq!(b.secrets.get("access_key"), Some("key-b"));

        cleanup(&dir);
    }

    #[test]
    fn profile_store_persists_across_instances() {
        let dir = std::env::temp_dir()
            .join(format!("cocomo-persist-test-{}", std::process::id()));
        let path = dir.join("profiles.toml");
        let key = Zeroizing::new(vec![0xCD; 32]);

        // Create profiles in one store instance.
        {
            let store = ProfileStore::new(path.clone(), key.clone()).unwrap();
            let profile = Profile::new("persist-ftp", ProviderType::Ftp);
            store.add(profile).unwrap();
        }

        // Load them in a new store instance.
        {
            let store = ProfileStore::new(path, key).unwrap();
            let found = store.get("persist-ftp").unwrap();
            assert!(found.is_some());
            assert_eq!(found.unwrap().id, "persist-ftp");
        }

        cleanup(&dir);
    }

    #[test]
    fn profile_store_empty_secrets() {
        let (store, dir) = make_test_store();

        let profile = Profile::new("no-secrets", ProviderType::Local);
        store.add(profile).unwrap();

        let decrypted = store
            .get_decrypted("no-secrets")
            .unwrap()
            .expect("should exist");
        assert!(decrypted.secrets.is_empty());

        cleanup(&dir);
    }

    #[test]
    fn profile_error_messages() {
        let err = ProfileError::AlreadyExists("test".to_string());
        assert_eq!(format!("{err}"), "profile \"test\" already exists");

        let err = ProfileError::NotFound("test".to_string());
        assert_eq!(format!("{err}"), "profile \"test\" not found");
    }

    #[test]
    fn profile_store_new_rejects_short_master_key() {
        let dir = std::env::temp_dir().join("cocomo-short-key-test");
        let path = dir.join("profiles.toml");

        for len in [16usize, 31] {
            let key = Zeroizing::new(vec![0u8; len]);
            let Err(err) = ProfileStore::new(path.clone(), key) else {
                panic!("expected InvalidMasterKey for a {len}-byte key");
            };
            assert!(
                matches!(
                    err,
                    ProfileError::InvalidMasterKey { len: got } if got == len
                ),
                "expected InvalidMasterKey for a {len}-byte key, got: {err:?}"
            );
        }

        let key = Zeroizing::new(vec![0u8; 32]);
        assert!(ProfileStore::new(path, key).is_ok());

        let _ = fs_err::remove_dir_all(&dir);
    }

    #[test]
    fn resolve_local_profile() {
        let (store, dir) = make_test_store();

        let profile = Profile::new("my-local", ProviderType::Local);
        store.add(profile).unwrap();

        let provider = store.resolve("my-local").unwrap();
        assert_eq!(provider.label(), "my-local");
        assert!(matches!(provider, Provider::Local(_)));

        cleanup(&dir);
    }

    #[test]
    fn resolve_missing_profile_returns_not_found() {
        let (store, dir) = make_test_store();

        let result = store.resolve("nonexistent");
        assert!(result.is_err());
        match result.unwrap_err() {
            ProviderError::Profile(ProfileError::NotFound(id)) => {
                assert_eq!(id, "nonexistent");
            }
            other => panic!("expected NotFound, got: {other}"),
        }

        cleanup(&dir);
    }

    #[test]
    fn resolve_unimplemented_profile_fails() {
        // A stored S3 profile stays loadable, but resolving it must refuse
        // instead of handing out a provider that panics on first I/O.
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("my-s3", ProviderType::S3);
        profile.set_setting("region".into(), "us-east-1".into());
        profile.set_setting("bucket".into(), "my-bucket".into());
        store.add(profile).unwrap();

        let error = store.resolve("my-s3").unwrap_err();
        assert!(
            matches!(&error, ProviderError::Unimplemented { scheme } if scheme
                == "s3"),
            "unexpected error for an S3 profile: {error}"
        );
        // The profile itself remains available for inspection and editing.
        assert!(store.get("my-s3").unwrap().is_some());

        cleanup(&dir);
    }

    #[test]
    fn resolve_ftp_profile() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("my-ftp", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("port".into(), "21".into());
        // A plaintext FTP profile is refused by the transport policy.
        profile.set_setting("tls".into(), "true".into());
        store.add(profile).unwrap();

        let provider = store.resolve("my-ftp").unwrap();
        assert_eq!(provider.label(), "my-ftp");
        assert!(matches!(provider, Provider::Ftp(_)));

        cleanup(&dir);
    }

    #[test]
    fn resolve_all_returns_resolvable_profiles() {
        let (store, dir) = make_test_store();

        let local1 = Profile::new("local-1", ProviderType::Local);
        let local2 = Profile::new("local-2", ProviderType::Local);
        let mut ftp_profile = Profile::new("my-ftp", ProviderType::Ftp);
        ftp_profile.set_setting("host".into(), "ftp.example.com".into());
        ftp_profile.set_setting("tls".into(), "true".into());

        store.add(local1).unwrap();
        store.add(local2).unwrap();
        store.add(ftp_profile).unwrap();

        let all = store.resolve_all().unwrap();
        assert!(all.errors.is_empty());

        let resolved = all.providers;
        assert_eq!(resolved.len(), 3);

        let ids: Vec<_> = resolved.iter().map(|(id, _)| id.as_str()).collect();
        assert!(ids.contains(&"local-1"));
        assert!(ids.contains(&"local-2"));
        assert!(ids.contains(&"my-ftp"));

        cleanup(&dir);
    }

    #[test]
    fn resolve_all_reports_unresolvable_profiles() {
        let (store, dir) = make_test_store();

        store
            .add(Profile::new("local-1", ProviderType::Local))
            .unwrap();
        // S3 has no backend yet, so the profile cannot resolve; it must be
        // reported rather than dropped from the listing.
        let mut s3 = Profile::new("my-s3", ProviderType::S3);
        s3.set_setting("bucket".into(), "images".into());
        store.add(s3).unwrap();

        let all = store.resolve_all().unwrap();
        let ids: Vec<_> =
            all.providers.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["local-1"]);

        assert_eq!(all.errors.len(), 1);
        let (failed_id, error) = &all.errors[0];
        assert_eq!(failed_id, "my-s3");
        assert!(
            matches!(error, ProviderError::Unimplemented { scheme } if scheme
                == "s3"),
            "unexpected error for a skipped profile: {error}"
        );

        cleanup(&dir);
    }

    #[test]
    fn resolve_all_empty_store() {
        let (store, dir) = make_test_store();

        let all = store.resolve_all().unwrap();
        assert!(all.providers.is_empty());
        assert!(all.errors.is_empty());

        cleanup(&dir);
    }

    #[test]
    fn resolve_round_trip_with_secrets() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("secure-ftp", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("port".into(), "21".into());
        profile.set_setting("tls".into(), "true".into());
        profile.secrets.set("password".into(), "s3cret".into());
        profile.secrets.set("username".into(), "user1".into());

        store.add(profile).unwrap();

        // Resolve the profile and verify the provider carries the settings.
        let provider = store.resolve("secure-ftp").unwrap();
        assert_eq!(provider.label(), "secure-ftp");

        // Verify it's an FTP provider with the correct host.
        if let Provider::Ftp(fs) = provider {
            assert_eq!(fs.config().host, "ftp.example.com");
            assert_eq!(fs.config().port, 21);
        } else {
            panic!("expected FTP provider");
        }

        cleanup(&dir);
    }

    #[test]
    fn default_store_path_is_valid() {
        let dir = tempdir().unwrap();
        let base = dir.path().display().to_string();
        temp_env::with_vars(
            [
                ("HOME", Some(base.as_str())),
                ("XDG_CONFIG_HOME", Some(base.as_str())),
                ("APPDATA", Some(base.as_str())),
            ],
            || {
                let path = default_store_path().unwrap();
                assert!(
                    path.starts_with(dir.path().join("cocomo")),
                    "unexpected path: {}",
                    path.display()
                );

                // The path should contain "cocomo" and end with
                // "profiles.toml".
                assert!(
                    path.to_string_lossy().contains("cocomo"),
                    "path should contain 'cocomo', got: {}",
                    path.display()
                );
                assert_eq!(
                    path.file_name().unwrap().to_str().unwrap(),
                    "profiles.toml"
                );
            },
        );
    }

    #[test]
    fn default_config_path_next_to_store_path() {
        let dir = tempdir().unwrap();
        let base = dir.path().display().to_string();
        temp_env::with_vars(
            [
                ("HOME", Some(base.as_str())),
                ("XDG_CONFIG_HOME", Some(base.as_str())),
                ("APPDATA", Some(base.as_str())),
            ],
            || {
                let config = default_config_path().unwrap();
                assert_eq!(config.file_name().unwrap(), "config.toml");
                assert_eq!(
                    config.parent(),
                    default_store_path().unwrap().parent()
                );
            },
        );
    }

    #[test]
    fn default_master_key_from_env() {
        let hex_key = "aa".repeat(32);
        temp_env::with_var(MASTER_KEY_ENV, Some(&hex_key), || {
            let key: Zeroizing<Vec<u8>> = default_master_key().unwrap();
            assert_eq!(key.as_slice(), &[0xAAu8; 32]);
        });
    }

    #[test]
    fn default_master_key_persisted_across_calls() {
        // Redirect the default config dir into a temporary dir (Unix uses
        // `XDG_CONFIG_HOME` or `HOME`, Windows uses `APPDATA`) so the test
        // never touches the user's real config.
        let dir = tempdir().unwrap();
        let config_dir = dir.path().join("config");
        let config_dir = config_dir.display().to_string();
        let home = dir.path().display().to_string();
        temp_env::with_vars(
            [
                (MASTER_KEY_ENV, None),
                ("HOME", Some(home.as_str())),
                ("XDG_CONFIG_HOME", Some(config_dir.as_str())),
                ("APPDATA", Some(config_dir.as_str())),
            ],
            || {
                let keychain = FakeKeyStorage::failing();
                let path = default_config_path().unwrap();
                let first = read_master_key_with(&path, &keychain).unwrap();
                assert_eq!(first.len(), 32);
                // A second lookup must return the persisted key, not a
                // fresh random one, otherwise secrets encrypted in the
                // first run would be unreadable in the second.
                assert_eq!(
                    read_master_key_with(&path, &keychain).unwrap(),
                    first
                );
                let content = fs_err::read_to_string(&path).unwrap();
                assert!(content.contains("master_key"));
                // The environment variable takes precedence over the
                // stored key.
                let hex_key = "bb".repeat(32);
                temp_env::with_var(MASTER_KEY_ENV, Some(&hex_key), || {
                    assert_eq!(
                        read_master_key_with(&path, &keychain)
                            .unwrap()
                            .as_slice(),
                        &[0xBBu8; 32]
                    );
                });
            },
        );
    }

    #[test]
    fn master_key_loaded_from_config_file() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs_err::write(
            &path,
            format!("master_key = \"{}\"", hex::encode([0x42u8; 32])),
        )
        .unwrap();
        let keychain = FakeKeyStorage::failing();
        assert_eq!(
            read_master_key_with(&path, &keychain).unwrap().as_slice(),
            &[0x42u8; 32]
        );
    }

    #[test]
    fn master_key_generated_and_persisted() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let keychain = FakeKeyStorage::failing();
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            let first = read_master_key_with(&path, &keychain).unwrap();
            assert_eq!(first.len(), 32);
            // A second read must find the persisted key, not a fresh one
            // (otherwise encrypted secrets would be unreadable next run).
            assert_eq!(read_master_key_with(&path, &keychain).unwrap(), first);
            let content = fs_err::read_to_string(&path).unwrap();
            assert!(content.contains("master_key"));
        });
    }

    #[test]
    fn master_key_lookup_order_prefers_env_then_config_then_keychain() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let config_key = [0x42u8; 32];
        let keychain_key = [0x43u8; 32];
        let env_key = [0x44u8; 32];
        fs_err::write(
            &path,
            format!(
                "master_key = \"{}\"\n[copy]\npreserve_mode = true\n",
                hex::encode(config_key)
            ),
        )
        .unwrap();
        let keychain = FakeKeyStorage::with_entry(
            MASTER_KEY_SERVICE,
            MASTER_KEY_ACCOUNT,
            &hex::encode(keychain_key),
        );

        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            assert_eq!(
                read_master_key_with(&path, &keychain).unwrap().as_slice(),
                &config_key
            );
        });
        // Config key is authoritative over a conflicting keychain entry
        // and migrates there.
        assert_eq!(
            keychain
                .entry(MASTER_KEY_SERVICE, MASTER_KEY_ACCOUNT)
                .unwrap(),
            hex::encode(config_key)
        );

        // With no config key left, the keychain provides the key.
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            assert_eq!(
                read_master_key_with(&path, &keychain).unwrap().as_slice(),
                &config_key
            );
        });

        temp_env::with_var(
            MASTER_KEY_ENV,
            Some(&hex::encode(env_key)),
            || {
                assert_eq!(
                    read_master_key_with(&path, &keychain).unwrap().as_slice(),
                    &env_key
                );
            },
        );
    }

    #[test]
    fn legacy_config_key_migrates_to_keychain_and_preserves_sections() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let key = [0x42u8; 32];
        fs_err::write(
            &path,
            format!(
                "master_key = \"{}\"\n[copy]\npreserve_mode = \
                 true\n[compare]\nfollow_links = true\n",
                hex::encode(key)
            ),
        )
        .unwrap();
        let keychain = FakeKeyStorage::new();

        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            assert_eq!(
                read_master_key_with(&path, &keychain).unwrap().as_slice(),
                &key
            );
        });

        assert_eq!(
            keychain
                .entry(MASTER_KEY_SERVICE, MASTER_KEY_ACCOUNT)
                .unwrap(),
            hex::encode(key)
        );
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(!content.contains("master_key"), "{content}");
        assert_eq!(
            copy_defaults_at(&path).unwrap(),
            CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            }
        );
        assert!(compare_defaults_at(&path).unwrap());
    }

    #[test]
    fn legacy_config_key_migration_failure_keeps_config_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let key = [0x42u8; 32];
        fs_err::write(
            &path,
            format!(
                "master_key = \"{}\"\n[copy]\npreserve_mode = \
                 true\n[compare]\nfollow_links = true\n",
                hex::encode(key)
            ),
        )
        .unwrap();
        let keychain = FakeKeyStorage::failing();

        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            assert_eq!(
                read_master_key_with(&path, &keychain).unwrap().as_slice(),
                &key
            );
        });

        let content = fs_err::read_to_string(&path).unwrap();
        assert!(
            content.contains(&hex::encode(key)),
            "config key must remain after migration failure: {content}"
        );
        assert_eq!(
            copy_defaults_at(&path).unwrap(),
            CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            }
        );
        assert!(compare_defaults_at(&path).unwrap());
    }

    #[test]
    fn master_key_prefers_keychain_when_no_config_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let key = [0x42u8; 32];
        let keychain = FakeKeyStorage::with_entry(
            MASTER_KEY_SERVICE,
            MASTER_KEY_ACCOUNT,
            &hex::encode(key),
        );
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            assert_eq!(
                read_master_key_with(&path, &keychain).unwrap().as_slice(),
                &key
            );
        });
        assert!(!path.exists(), "keychain hit must not create config");
    }

    #[test]
    fn master_key_generated_into_keychain_when_available() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let keychain = FakeKeyStorage::new();
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            let key = read_master_key_with(&path, &keychain).unwrap();
            assert_eq!(key.len(), 32);
            assert_eq!(
                keychain
                    .entry(MASTER_KEY_SERVICE, MASTER_KEY_ACCOUNT)
                    .unwrap(),
                hex::encode(&*key)
            );
        });
        assert!(!path.exists(), "keychain write must not create config");
    }

    #[test]
    fn keychain_unavailable_falls_back_to_config() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs_err::write(
            &path,
            "[copy]\npreserve_mode = true\n[compare]\nfollow_links = true\n",
        )
        .unwrap();
        let keychain = FakeKeyStorage::failing();
        let key = temp_env::with_var_unset(MASTER_KEY_ENV, || {
            read_master_key_with(&path, &keychain).unwrap()
        });
        assert_eq!(key.len(), 32);
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(content.contains("master_key"), "{content}");
        assert_eq!(
            copy_defaults_at(&path).unwrap(),
            CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            }
        );
        assert!(compare_defaults_at(&path).unwrap());
    }

    #[test]
    fn copy_defaults_absent_file_is_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(copy_defaults_at(&path).unwrap(), CopyOptions::default());

        // A config without a `[copy]` section behaves the same.
        fs_err::write(&path, "master_key = \"00\"").unwrap();
        assert_eq!(copy_defaults_at(&path).unwrap(), CopyOptions::default());
    }

    #[test]
    fn copy_defaults_partial_section_fills_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        fs_err::write(&path, "[copy]\npreserve_mode = true\n").unwrap();
        let options = copy_defaults_at(&path).unwrap();
        assert!(options.preserve_links, "absent entry uses the built-in");
        assert!(options.preserve_mode, "explicit entry is honored");
        assert!(
            options.preserve_timestamps,
            "absent entry uses the built-in"
        );

        fs_err::write(&path, "[copy]\npreserve_timestamps = false\n").unwrap();
        let options = copy_defaults_at(&path).unwrap();
        assert!(options.preserve_links);
        assert!(!options.preserve_mode);
        assert!(!options.preserve_timestamps);
    }

    #[test]
    fn set_copy_defaults_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let options = CopyOptions {
            preserve_links: false,
            preserve_mode: true,
            preserve_timestamps: false,
            // A non-default value proves the entry serializes and reads
            // back rather than silently falling back to the default.
            max_transfer_size: 4096,
        };

        set_copy_defaults_at(&path, &options).unwrap();
        assert_eq!(copy_defaults_at(&path).unwrap(), options);
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(content.contains("[copy]"));
        assert!(content.contains("preserve_links = false"));
        assert!(content.contains("preserve_mode = true"));
        assert!(content.contains("preserve_timestamps = false"));
        assert!(content.contains("max_transfer_size = 4096"));
    }

    #[test]
    fn set_copy_defaults_preserves_master_key() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let key = hex::encode([0x42u8; 32]);
        fs_err::write(&path, format!("master_key = \"{key}\"")).unwrap();

        let options = CopyOptions {
            preserve_mode: true,
            ..CopyOptions::default()
        };
        set_copy_defaults_at(&path, &options).unwrap();

        let content = fs_err::read_to_string(&path).unwrap();
        assert!(
            content.contains(&key),
            "the master key must survive: {content}"
        );
        assert_eq!(copy_defaults_at(&path).unwrap(), options);
    }

    #[test]
    fn compare_defaults_absent_file_is_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let builtin = CompareConfig::default().follow_links;
        assert_eq!(compare_defaults_at(&path).unwrap(), builtin);

        // A config without a `[compare]` section behaves the same.
        fs_err::write(&path, "master_key = \"00\"").unwrap();
        assert_eq!(compare_defaults_at(&path).unwrap(), builtin);
    }

    #[test]
    fn compare_defaults_partial_section_fills_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // An empty section falls back to the built-in default.
        fs_err::write(&path, "[compare]\n").unwrap();
        assert_eq!(
            compare_defaults_at(&path).unwrap(),
            CompareConfig::default().follow_links
        );

        fs_err::write(&path, "[compare]\nfollow_links = true\n").unwrap();
        assert!(compare_defaults_at(&path).unwrap());
    }

    #[test]
    fn set_compare_defaults_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        set_compare_defaults_at(&path, true).unwrap();
        assert!(compare_defaults_at(&path).unwrap());
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(content.contains("[compare]"));
        assert!(content.contains("follow_links = true"));

        set_compare_defaults_at(&path, false).unwrap();
        assert!(!compare_defaults_at(&path).unwrap());
    }

    #[test]
    fn set_compare_defaults_preserves_other_entries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let key = hex::encode([0x42u8; 32]);
        fs_err::write(
            &path,
            format!("master_key = \"{key}\"\n[copy]\npreserve_mode = true\n"),
        )
        .unwrap();

        set_compare_defaults_at(&path, true).unwrap();

        let content = fs_err::read_to_string(&path).unwrap();
        assert!(
            content.contains(&key),
            "the master key must survive: {content}"
        );
        assert!(compare_defaults_at(&path).unwrap());
        assert_eq!(
            copy_defaults_at(&path).unwrap(),
            CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            },
            "the `[copy]` section must survive: {content}"
        );
    }

    #[test]
    fn set_copy_defaults_preserves_compare_section() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs_err::write(&path, "[compare]\nfollow_links = true\n").unwrap();

        set_copy_defaults_at(&path, &CopyOptions::default()).unwrap();

        assert!(
            compare_defaults_at(&path).unwrap(),
            "the `[compare]` section must survive"
        );
    }

    #[test]
    fn write_master_key_preserves_copy_section() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs_err::write(&path, "[copy]\npreserve_mode = true\n").unwrap();

        write_master_key(&path, &[0xAB; 32]).unwrap();

        assert_eq!(
            copy_defaults_at(&path).unwrap(),
            CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            }
        );
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(content.contains("master_key"));
    }

    #[test]
    fn entropy_unavailable_error_display() {
        let err = ProfileError::EntropyUnavailable {
            reason: "no entropy".into(),
        };
        let msg = format!("{err}");
        assert!(msg.contains("entropy"));
        assert!(msg.contains("no entropy"));
    }

    #[cfg(unix)]
    #[test]
    fn profile_store_sets_owner_only_permissions() {
        let (store, dir) = make_test_store();
        let profile = Profile::new("perm-test", ProviderType::Local);
        store.add(profile).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let meta = fs_err::metadata(&store.store_path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "profile store should be owner-read/write only"
        );
        cleanup(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn profile_store_maintains_permissions_on_update() {
        let (store, dir) = make_test_store();
        let profile1 = Profile::new("perm-update-1", ProviderType::Local);
        store.add(profile1).unwrap();
        let profile2 = Profile::new("perm-update-2", ProviderType::Local);
        store.add(profile2).unwrap();
        use std::os::unix::fs::PermissionsExt;
        let meta = fs_err::metadata(&store.store_path).unwrap();
        let mode = meta.permissions().mode() & 0o777;
        assert_eq!(
            mode, 0o600,
            "permissions should remain owner-read/write only after update"
        );
        cleanup(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn profile_store_lock_file_is_owner_only() {
        let dir = tempdir().unwrap();
        let store_path = dir.path().join("profiles.toml");
        let store = store_at(&store_path, &Zeroizing::new(vec![0xAB; 32]));
        store
            .add(Profile::new("lock-perm", ProviderType::Local))
            .unwrap();

        use std::os::unix::fs::PermissionsExt;
        let mode = fs_err::metadata(sidecar_lock_path(&store_path))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o600, "lock file should be owner-read/write only");
    }

    #[cfg(unix)]
    #[test]
    fn state_directory_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        // A nested store path: the whole chain must end up private, since it
        // is about to receive the master key and the encrypted secrets.
        let store_path = dir.path().join("state").join("profiles.toml");
        let store = ProfileStore::new(
            store_path.clone(),
            Zeroizing::new(vec![0xAB; 32]),
        )
        .unwrap();
        store
            .add(Profile::new("dir-perm", ProviderType::Local))
            .unwrap();

        let mode = fs_err::metadata(store_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700, "state directory should be owner-only");
    }

    #[cfg(unix)]
    #[test]
    fn config_file_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_master_key(&path, &[0x42u8; 32]).unwrap();

        let mode =
            fs_err::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "config file should be owner-read/write only");
    }

    #[cfg(unix)]
    #[test]
    fn master_key_persistence_failure_is_reported() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        // A read-only directory makes it impossible to persist a fresh key;
        // the caller must learn about it, otherwise secrets written with the
        // ephemeral key would be undecryptable on the next run.
        let locked = dir.path().join("locked");
        fs_err::create_dir(&locked).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500))
            .unwrap();
        let key_path = locked.join("config.toml");
        let keychain = FakeKeyStorage::failing();
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            let err = read_master_key_with(&key_path, &keychain).unwrap_err();
            assert!(
                matches!(err, ProfileError::Io(_)),
                "expected an I/O error, got {err:?}"
            );
        });
        // Restore write access so the temp directory can be removed.
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o700))
            .unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn failed_store_write_keeps_previous_content() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        let store_path = dir.path().join("profiles.toml");
        let store = ProfileStore::new(
            store_path.clone(),
            Zeroizing::new(vec![0xAB; 32]),
        )
        .unwrap();
        store
            .add(Profile::new("keep-me", ProviderType::Local))
            .unwrap();
        let before = fs_err::read_to_string(&store_path).unwrap();

        // Make the directory read-only: the atomic write must fail before it
        // touches the existing file, not halfway through replacing it.
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o500))
            .unwrap();
        let err = store.add(Profile::new("lost", ProviderType::Local));
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700))
            .unwrap();
        assert!(err.is_err(), "write into a read-only directory should fail");

        assert_eq!(fs_err::read_to_string(&store_path).unwrap(), before);
        assert_eq!(
            store.get("keep-me").unwrap().map(|p| p.id),
            Some("keep-me".into())
        );
    }

    #[test]
    fn write_private_file_replaces_content_without_temporaries() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        write_private_file(&path, "master_key = \"old\"\n").unwrap();
        write_private_file(&path, "master_key = \"new\"\n").unwrap();

        assert_eq!(
            fs_err::read_to_string(&path).unwrap(),
            "master_key = \"new\"\n"
        );
        // A crashed or interrupted write must not leave stray files behind.
        let leftovers: Vec<_> = fs_err::read_dir(dir.path())
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy() != "config.toml")
            .collect();
        assert!(leftovers.is_empty(), "unexpected files: {leftovers:?}");
    }

    #[test]
    fn write_private_file_creates_missing_parent() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("nested").join("deeper").join("store.toml");
        write_private_file(&path, "[profile]\n").unwrap();
        assert!(path.exists());
    }

    #[test]
    fn secrets_debug_redacts_values_in_both_states() {
        let mut plain = PlainSecrets::new();
        plain.set("password".into(), "super-secret".into());
        plain.set("token".into(), "abc123".into());

        let debug = format!("{plain:?}");
        assert!(debug.contains("password"));
        assert!(debug.contains("token"));
        assert!(
            !debug.contains("super-secret"),
            "secret value should not appear in debug output"
        );
        assert!(
            !debug.contains("abc123"),
            "secret value should not appear in debug output"
        );

        let (store, dir) = make_test_store();
        let mut profile = Profile::new("debug-secrets", ProviderType::Ftp);
        profile.secrets = plain;
        let stored = store.add(profile).unwrap();

        let debug = format!("{:?}", stored.secrets);
        assert!(debug.contains("password"));
        assert!(debug.contains("token"));
        // Even the ciphertext is not worth a line of log output.
        assert!(!debug.contains("super-secret"));
        assert!(!debug.contains("abc123"));

        cleanup(&dir);
    }

    #[test]
    fn profile_debug_redacts_secrets() {
        let mut profile = Profile::new("debug-test", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.secrets.set("password".into(), "my-password".into());

        let debug = format!("{profile:?}");
        assert!(debug.contains("debug-test"));
        assert!(debug.contains("ftp.example.com"));
        assert!(debug.contains("REDACTED"));
        assert!(
            !debug.contains("my-password"),
            "secret should not appear in debug output"
        );
    }

    /// Probe that answers whether its argument's type implements
    /// [`Serialize`].
    ///
    /// Method resolution prefers inherent methods over trait methods, so the
    /// inherent implementation answers for serializable types and the blanket
    /// trait implementation for every other type.
    struct SerializeProbe<T>(T);

    /// Blanket fallback for types that are *not* serializable.
    trait NotSerializable {
        fn is_serializable(&self) -> bool;
    }

    impl<T> NotSerializable for SerializeProbe<T> {
        fn is_serializable(&self) -> bool {
            false
        }
    }

    impl<T: Serialize> SerializeProbe<T> {
        fn is_serializable(&self) -> bool {
            true
        }
    }

    #[test]
    fn decrypted_profile_is_not_serializable() {
        // Regression for issue #124: a profile handed out by `get_decrypted`
        // holds plaintext secrets, so serializing it must be impossible to
        // even type-check, not merely discouraged by documentation.
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("leaky", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.secrets.set("password".into(), "hunter2".into());
        store.add(profile).unwrap();

        let decrypted = store
            .get_decrypted("leaky")
            .unwrap()
            .expect("profile should exist");
        assert_eq!(decrypted.secrets.get("password"), Some("hunter2"));
        assert!(
            !SerializeProbe(&decrypted).is_serializable(),
            "a decrypted profile must not implement Serialize"
        );

        cleanup(&dir);
    }

    #[test]
    fn stored_profile_serializes_to_ciphertext_only() {
        // The one profile type that stays serializable has to prove it: what
        // lands in the TOML file is base64 ciphertext, never the value.
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("safe", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.secrets.set("password".into(), "hunter2".into());
        store.add(profile).unwrap();

        let stored = store.get("safe").unwrap().expect("profile should exist");
        assert!(SerializeProbe(&stored).is_serializable());

        let content = toml::to_string_pretty(&stored).unwrap();
        assert!(
            !content.contains("hunter2"),
            "plaintext leaked into the serialized profile: {content}"
        );
        assert!(content.contains("password"));

        cleanup(&dir);
    }

    fn encrypt_raw(
        cipher: &ChaCha20Poly1305,
        aad: &str,
        plaintext: &[u8],
    ) -> String {
        let nonce_bytes = [0x11u8; NONCE_LEN];
        let nonce = Nonce::try_from(&nonce_bytes[..]).unwrap();
        let ciphertext = cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .unwrap();
        let mut packed = Vec::with_capacity(NONCE_LEN + ciphertext.len());
        packed.extend_from_slice(&nonce_bytes);
        packed.extend_from_slice(&ciphertext);
        B64.encode(packed)
    }

    #[test]
    fn decrypt_rejects_non_utf8_plaintext() {
        let (store, dir) = make_test_store();
        let cipher = store.cipher("non-utf8");
        let legacy = store.legacy_cipher("non-utf8");
        let raw = encrypt_raw(&cipher, "password", &[0xFF, 0xFE]);
        let secrets = EncryptedSecrets::from_map(BTreeMap::from([(
            "password".to_string(),
            format!("{V2_PREFIX}{raw}"),
        )]));

        let err = secrets.decrypt("non-utf8", &cipher, &legacy).unwrap_err();
        assert!(
            matches!(err, ProfileError::DecryptionFailed { .. }),
            "non-UTF-8 plaintext must fail decryption, got {err:?}"
        );

        cleanup(&dir);
    }

    #[test]
    fn derive_key_uses_hkdf_sha256() {
        let (store, dir) = make_test_store();
        let hkdf =
            Hkdf::<Sha256>::new(Some(b"cocomo-profile-v1"), &store.master_key);
        let mut expected = [0u8; 32];
        hkdf.expand(b"my-profile", &mut expected).unwrap();
        assert_eq!(*store.derive_key("my-profile"), expected);

        cleanup(&dir);
    }

    #[test]
    fn new_encryptions_use_v2_envelope() {
        let (store, dir) = make_test_store();
        let mut profile = Profile::new("v2-profile", ProviderType::Ftp);
        profile.secrets.set("password".into(), "hunter2".into());
        let stored = store.add(profile).unwrap();

        let ciphertext = stored.secrets.0.get("password").unwrap();
        assert!(
            ciphertext.starts_with(V2_PREFIX),
            "new ciphertext must carry the v2 prefix, got: {ciphertext}"
        );
        assert_eq!(
            store
                .get_decrypted("v2-profile")
                .unwrap()
                .unwrap()
                .secrets
                .get("password"),
            Some("hunter2")
        );

        cleanup(&dir);
    }

    #[test]
    fn legacy_v1_ciphertext_remains_readable() {
        let (store, dir) = make_test_store();
        let profile = Profile::new("legacy-profile", ProviderType::Ftp);
        let legacy = store.legacy_cipher(&profile.id);
        let legacy_value = encrypt_raw(&legacy, "password", b"old-secret");
        assert!(!legacy_value.starts_with(V2_PREFIX));

        let stored = StoredProfile {
            id: profile.id.clone(),
            provider_type: profile.provider_type,
            settings: profile.settings.clone(),
            secrets: EncryptedSecrets::from_map(BTreeMap::from([(
                "password".to_string(),
                legacy_value,
            )])),
        };
        let collection = ProfileCollection::new(vec![stored]);
        let content = toml::to_string_pretty(&collection).unwrap();
        fs_err::create_dir_all(&dir).unwrap();
        fs_err::write(&store.store_path, content).unwrap();

        let decrypted = store
            .get_decrypted("legacy-profile")
            .unwrap()
            .expect("legacy profile should exist");
        assert_eq!(decrypted.secrets.get("password"), Some("old-secret"));

        cleanup(&dir);
    }

    #[test]
    fn encrypted_secrets_rejects_plaintext_values() {
        // Regression for issue #124: an `EncryptedSecrets` value is only ever
        // safe to serialize because it is proven ciphertext, so a map that
        // carries a value too short to be a nonce plus an authentication tag
        // has to be refused instead of silently accepted.
        let err = toml::from_str::<EncryptedSecrets>("password = \"hunter2\"")
            .expect_err("plaintext must not deserialize as ciphertext");
        assert!(
            format!("{err}").contains("password"),
            "the error should name the offending key, got: {err}"
        );

        // A well-formed nonce plus ciphertext does deserialize.
        let packed = [0x5Au8; 12 + 16];
        let valid = format!("password = \"{}\"\n", B64.encode(packed));
        let secrets = toml::from_str::<EncryptedSecrets>(&valid).unwrap();
        assert_eq!(secrets.len(), 1);
    }

    #[test]
    fn every_offered_kind_has_fields() {
        for kind in KINDS {
            assert!(
                !fields_for(kind).is_empty(),
                "{kind} must offer at least one settings field"
            );
        }
        assert!(fields_for(ProviderType::Local).is_empty());
    }

    /// The `tls` setting is an independent true/false choice, so it must be
    /// offered as a switch rather than as free text that asks the user to
    /// type `true` or `false` (issue #73).
    #[test]
    fn tls_is_a_switch_and_never_free_text() {
        for kind in [ProviderType::Ftp, ProviderType::WebDav] {
            let tls = fields_for(kind)
                .iter()
                .find(|spec| spec.key == "tls")
                .unwrap_or_else(|| panic!("{kind} must offer a tls field"));
            assert_eq!(
                tls.label, "TLS",
                "{kind} must not hint at true/false in the label"
            );
            assert!(
                matches!(tls.kind, FieldKind::Bool { .. }),
                "{kind} tls must be a boolean field"
            );
        }
        // Everything else is still a free-text value.
        for kind in KINDS {
            for spec in fields_for(kind) {
                if spec.key == "tls" {
                    continue;
                }
                assert_eq!(
                    spec.kind,
                    FieldKind::Text,
                    "{kind} {} must be free text",
                    spec.key
                );
            }
        }
    }

    /// The switch's fallback for a profile without a `tls` key must be the
    /// value `from_profile` resolves, otherwise saving would silently flip
    /// WebDAV from TLS on to TLS off (issue #73).
    #[test]
    fn tls_defaults_match_the_resolver() {
        let default_of = |kind: ProviderType| match fields_for(kind)
            .iter()
            .find(|spec| spec.key == "tls")
            .expect("tls field")
            .kind
        {
            FieldKind::Bool { default } => default,
            FieldKind::Text => panic!("{kind} tls must be boolean"),
        };
        assert!(!default_of(ProviderType::Ftp));
        assert!(default_of(ProviderType::WebDav));
    }

    #[test]
    fn password_kinds_match_the_resolver_chain() {
        assert!(has_secret(ProviderType::Ftp));
        assert!(has_secret(ProviderType::Sftp));
        assert!(has_secret(ProviderType::WebDav));
        assert!(!has_secret(ProviderType::S3));
        assert!(!has_secret(ProviderType::Zip));
    }

    #[test]
    fn summary_prefers_an_endpoint_setting() {
        let mut profile = Profile::new("p", ProviderType::Ftp);
        assert_eq!(profile_summary(&profile), "ftp");
        profile.set_setting("host".into(), "ftp.example.com".into());
        assert_eq!(profile_summary(&profile), "ftp · ftp.example.com");
    }
}
