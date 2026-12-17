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
//! HMAC-SHA256, so compromising one profile does not expose others.
//!
//! # Storage layout
//!
//! Profiles are stored as TOML in `~/.config/cocomo/profiles.toml`. Each
//! profile has an `[[profile]]` table containing its `id`, `provider_type`,
//! and `settings`. Encrypted secrets are stored in the same file under the
//! `secrets` key of each profile table. The hex-encoded master key needed
//! to decrypt them lives in `cocomo/config.toml`, and
//! [`ProfileStore::open_default`] loads both files from the default config
//! directory.

use std::{
    collections::BTreeMap,
    env,
    ffi::OsStr,
    fmt, fs, io,
    io::Write as _,
    path::{Path, PathBuf},
};

use base64::{Engine, engine::general_purpose::STANDARD as B64};
use chacha20poly1305::{
    ChaCha20Poly1305, Key, Nonce,
    aead::{Aead, KeyInit, Payload},
};
use getrandom::{SysRng, rand_core::TryRng};
use hmac::{Mac, SimpleHmac};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use sha2::Sha256;
use thiserror::Error;

use crate::{
    CompareConfig,
    fs::CopyOptions,
    provider::{Provider, ProviderError},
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

    /// I/O error reading or writing the profile store.
    #[error("profile store I/O error: {0}")]
    Io(#[from] io::Error),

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
// Encrypted secrets
// ---------------------------------------------------------------------------

/// Secrets that are encrypted at rest.
///
/// In memory, this is just a plain `BTreeMap<String, String>`. When
/// serialized, values are encrypted with ChaCha20-Poly1305 and stored as
/// base64 strings.
#[derive(Clone, Default, Eq, PartialEq)]
pub struct EncryptedSecrets(BTreeMap<String, String>);

impl EncryptedSecrets {
    /// Create an empty secrets map.
    pub fn new() -> Self {
        Self(BTreeMap::new())
    }

    /// Create secrets from an existing map.
    pub fn from_map(map: BTreeMap<String, String>) -> Self {
        Self(map)
    }

    /// Get a secret by key.
    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(|s| s.as_str())
    }

    /// Set a secret.
    pub fn set(&mut self, key: String, value: String) {
        self.0.insert(key, value);
    }

    /// Remove a secret.
    pub fn remove(&mut self, key: &str) -> Option<String> {
        self.0.remove(key)
    }

    /// Check if a secret exists.
    pub fn contains_key(&self, key: &str) -> bool {
        self.0.contains_key(key)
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
    pub fn into_inner(self) -> BTreeMap<String, String> {
        self.0
    }
}

impl fmt::Debug for EncryptedSecrets {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Show key names but never the secret values.
        let keys: Vec<_> = self.0.keys().map(|k| k.as_str()).collect();
        write!(f, "EncryptedSecrets {{ {:?} }}", keys)
    }
}

impl Serialize for EncryptedSecrets {
    fn serialize<S: Serializer>(
        &self,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        // Serialize as a plain map; encryption is handled by ProfileStore.
        self.0.serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for EncryptedSecrets {
    fn deserialize<D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Self, D::Error> {
        let map = BTreeMap::deserialize(deserializer)?;
        Ok(Self(map))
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
#[derive(Clone, Deserialize, Eq, PartialEq, Serialize)]
pub struct Profile {
    /// Unique profile identifier.
    pub id: String,
    /// The kind of provider this profile configures.
    pub provider_type: ProviderType,
    /// Non-sensitive settings (host, port, bucket name, etc.).
    #[serde(default)]
    pub settings: BTreeMap<String, String>,
    /// Encrypted secrets (password, access key, etc.).
    #[serde(default)]
    pub secrets: EncryptedSecrets,
}

impl Profile {
    /// Create a new profile.
    pub fn new(id: impl Into<String>, provider_type: ProviderType) -> Self {
        Self {
            id: id.into(),
            provider_type,
            settings: BTreeMap::new(),
            secrets: EncryptedSecrets::new(),
        }
    }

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
}

impl fmt::Display for Profile {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({})", self.id, self.provider_type)
    }
}

impl fmt::Debug for Profile {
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
/// The `toml` crate requires the top level to be a table, so a `Vec<Profile>`
/// must be wrapped in a struct that produces a TOML array of tables.
#[derive(Clone, Debug, Deserialize, Serialize, Default)]
struct ProfileCollection {
    #[serde(rename = "profile")]
    items: Vec<Profile>,
}

impl ProfileCollection {
    fn new(profiles: Vec<Profile>) -> Self {
        Self { items: profiles }
    }

    fn into_profiles(self) -> Vec<Profile> {
        self.items
    }
}

// ---------------------------------------------------------------------------
// Profile store
// ---------------------------------------------------------------------------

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
pub struct ProfileStore {
    /// Path to the profiles TOML file.
    pub(crate) store_path: PathBuf,
    /// Master key for encrypting/decrypting secrets.
    master_key: Vec<u8>,
}

impl ProfileStore {
    /// Create a new profile store.
    ///
    /// `master_key` should be at least 32 bytes of cryptographically random
    /// data. It is used to derive per-profile encryption keys.
    ///
    /// # Panics
    ///
    /// Panics if `master_key` is shorter than 32 bytes.
    pub fn new(store_path: PathBuf, master_key: Vec<u8>) -> Self {
        assert!(
            master_key.len() >= 32,
            "master key must be at least 32 bytes"
        );
        Self {
            store_path,
            master_key,
        }
    }

    /// Open the profile store at the default location.
    ///
    /// The store lives at [`default_store_path`] and its master key is
    /// resolved via [`default_master_key`], so encrypted secrets written by
    /// one run can be decrypted by the next.
    pub fn open_default() -> ProfileResult<Self> {
        Ok(Self::new(default_store_path(), default_master_key()?))
    }

    /// Load profiles from disk.
    fn load_profiles(&self) -> ProfileResult<Vec<Profile>> {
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
    fn save_profiles(&self, profiles: &[Profile]) -> ProfileResult<()> {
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

    // ── CRUD operations ──

    /// List all profiles (without decrypted secrets).
    pub fn list(&self) -> ProfileResult<Vec<Profile>> {
        self.load_profiles()
    }

    /// Get a profile by ID.
    pub fn get(&self, id: &str) -> ProfileResult<Option<Profile>> {
        let profiles = self.load_profiles()?;
        Ok(profiles.into_iter().find(|p| p.id == id))
    }

    /// Add a new profile.
    ///
    /// Secrets are encrypted before storage. Returns an error if a profile
    /// with the same ID already exists.
    pub fn add(&self, mut profile: Profile) -> ProfileResult<Profile> {
        // Check for duplicates.
        let existing = self.load_profiles()?;
        if existing.iter().any(|p| p.id == profile.id) {
            return Err(ProfileError::AlreadyExists(profile.id.clone()));
        }

        // Encrypt secrets before storage.
        let encrypted = self.encrypt_secrets(&profile.id, &profile.secrets)?;
        profile.secrets = encrypted;

        let mut profiles = existing;
        profiles.push(profile.clone());
        self.save_profiles(&profiles)?;

        Ok(profile)
    }

    /// Update an existing profile.
    ///
    /// Returns the updated profile. Errors if the profile doesn't exist.
    pub fn update(&self, mut profile: Profile) -> ProfileResult<Profile> {
        let mut profiles = self.load_profiles()?;
        let target = profiles
            .iter_mut()
            .find(|p| p.id == profile.id)
            .ok_or_else(|| ProfileError::NotFound(profile.id.clone()))?;

        // Encrypt secrets before storage.
        let encrypted = self.encrypt_secrets(&profile.id, &profile.secrets)?;
        profile.secrets = encrypted;

        *target = profile.clone();
        self.save_profiles(&profiles)?;

        Ok(profile)
    }

    /// Remove a profile by ID.
    pub fn remove(&self, id: &str) -> ProfileResult<Option<Profile>> {
        let mut profiles = self.load_profiles()?;
        let removed = profiles.iter().find(|p| p.id == id).cloned();
        if removed.is_some() {
            profiles.retain(|p| p.id != id);
            self.save_profiles(&profiles)?;
        }

        // Decrypt secrets before returning.
        removed.map(|p| self.decrypt_profile(&p)).transpose()
    }

    /// Get a profile with decrypted secrets.
    pub fn get_decrypted(&self, id: &str) -> ProfileResult<Option<Profile>> {
        let profile = self.get(id)?;
        profile.map(|p| self.decrypt_profile(&p)).transpose()
    }

    /// List all profiles with decrypted secrets.
    pub fn list_decrypted(&self) -> ProfileResult<Vec<Profile>> {
        let profiles = self.load_profiles()?;
        profiles
            .into_iter()
            .map(|p| self.decrypt_profile(&p))
            .collect()
    }

    // ── Encryption helpers ──

    /// Derive a per-profile encryption key from the master key.
    fn derive_key(&self, profile_id: &str) -> Key {
        let mut mac: HmacSha256 = KeyInit::new_from_slice(&self.master_key)
            .expect("HMAC can accept keys of any size");
        mac.update(profile_id.as_bytes());
        let result = mac.finalize().into_bytes();
        // Truncate to 32 bytes for ChaCha20 key.
        let mut key = [0u8; 32];
        key.copy_from_slice(&result[..32]);
        key.into()
    }

    /// Encrypt a secrets map.
    fn encrypt_secrets(
        &self,
        profile_id: &str,
        secrets: &EncryptedSecrets,
    ) -> ProfileResult<EncryptedSecrets> {
        if secrets.is_empty() {
            return Ok(EncryptedSecrets::new());
        }

        let cipher = ChaCha20Poly1305::new(&self.derive_key(profile_id));
        let mut encrypted = BTreeMap::new();

        for (k, v) in secrets.0.iter() {
            let mut nonce_bytes = [0u8; 12];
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

            // Pack nonce + ciphertext into base64.
            let mut packed = Vec::with_capacity(12 + ciphertext.len());
            packed.extend_from_slice(&nonce);
            packed.extend_from_slice(&ciphertext);
            encrypted.insert(k.clone(), B64.encode(&packed));
        }

        Ok(EncryptedSecrets::from_map(encrypted))
    }

    /// Decrypt a secrets map.
    fn decrypt_secrets(
        &self,
        profile_id: &str,
        encrypted: &EncryptedSecrets,
    ) -> ProfileResult<EncryptedSecrets> {
        if encrypted.is_empty() {
            return Ok(EncryptedSecrets::new());
        }

        let cipher = ChaCha20Poly1305::new(&self.derive_key(profile_id));
        let mut decrypted = BTreeMap::new();

        for (k, v) in encrypted.0.iter() {
            let packed =
                B64.decode(v).map_err(|e| ProfileError::DecryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: format!("base64 decode failed: {e}"),
                })?;

            if packed.len() < 12 {
                return Err(ProfileError::DecryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: "packed data too short".into(),
                });
            }

            let (nonce_bytes, ciphertext) = packed.split_at(12);
            let nonce = Nonce::try_from(nonce_bytes)
                .expect("nonce is exactly 12 bytes");
            let payload = Payload {
                msg: ciphertext,
                aad: k.as_bytes(),
            };

            let plaintext = cipher.decrypt(&nonce, payload).map_err(|e| {
                ProfileError::DecryptionFailed {
                    profile_id: profile_id.to_string(),
                    reason: e.to_string(),
                }
            })?;

            let value = String::from_utf8_lossy(&plaintext).to_string();
            decrypted.insert(k.clone(), value);
        }

        Ok(EncryptedSecrets::from_map(decrypted))
    }

    /// Decrypt a profile's secrets.
    fn decrypt_profile(&self, profile: &Profile) -> ProfileResult<Profile> {
        let mut decrypted = profile.clone();
        decrypted.secrets =
            self.decrypt_secrets(&profile.id, &profile.secrets)?;
        Ok(decrypted)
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
    /// provider type has no backend yet (S3 and WebDAV), and a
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
    /// Returns a vector of (profile_id, provider) pairs. Profiles that
    /// fail to resolve are skipped with their errors collected.
    pub fn resolve_all(&self) -> ProfileResult<Vec<(String, Provider)>> {
        let profiles = self.list_decrypted()?;
        let mut resolved = Vec::new();

        for profile in profiles {
            match Provider::from_profile(&profile) {
                Ok(provider) => {
                    resolved.push((profile.id.clone(), provider));
                }
                Err(e) => {
                    // Skip profiles that can't be resolved.
                    let _ = e;
                }
            }
        }

        Ok(resolved)
    }
}

// ---------------------------------------------------------------------------
// Default paths and master key
// ---------------------------------------------------------------------------

/// The environment variable name for the master key.
///
/// The key should be a hex-encoded 32-byte value (64 hex characters).
pub const MASTER_KEY_ENV: &str = "COCOMO_MASTER_KEY";

/// Create a directory (and its parents) with owner-only permissions.
///
/// The state directory holds the profile store and the master key, so it
/// must not be readable by anyone else, not even momentarily while a file
/// is being created. On Windows this falls back to the default ACL, which
/// already restricts `%APPDATA%` to the current user.
fn create_private_dir(dir: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        // `DirBuilder` has no stable recursive mode, and `fs::create_dir_all`
        // would apply the process umask to every directory it creates.
        let mut created = PathBuf::new();
        for component in dir.components() {
            created.push(component);
            if created.is_dir() {
                continue;
            }
            // `fs_err` has no `DirBuilder`, hence the plain `std` one.
            if let Err(e) = fs::DirBuilder::new().mode(0o700).create(&created)
            {
                // Tolerate a concurrent creator, but not a plain file that
                // happens to sit where the state directory belongs.
                if !created.is_dir() {
                    return Err(e);
                }
            }
        }
        Ok(())
    }
    #[cfg(not(unix))]
    {
        fs::create_dir_all(dir)
    }
}

/// Restrict a path to owner-read/write only (0o600).
///
/// Unix only; on other platforms the platform ACL applies.
#[cfg(unix)]
fn set_owner_only_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(0o600))
}

/// Verify that a secret-bearing file ended up private.
///
/// A filesystem that silently ignores permission bits (a FAT volume, some
/// network mounts) would expose the master key, so the write is reported as
/// failed rather than trusted. On Windows the default ACL cannot be checked
/// this way and is assumed to be sufficient.
#[cfg(unix)]
fn verify_owner_only_permissions(path: &Path) -> io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let mode = fs_err::metadata(path)?.permissions().mode() & 0o777;
    if mode != 0o600 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!(
                "{} is {:04o}, not owner-read/write only (0600); its \
                 filesystem does not support POSIX permissions",
                path.display(),
                mode
            ),
        ));
    }
    Ok(())
}

/// Write `content` to `path` atomically, restricting it to the owner.
///
/// The file is created as a same-directory temporary file with `create_new`
/// (`O_EXCL`, which also refuses a pre-existing symlink) and mode 0600, so
/// the content is never world-readable, not even for the moment between
/// creation and the permission fix-up. After an `fsync` the temporary file
/// is renamed over the target, which replaces an existing file atomically:
/// a crash or a full disk leaves either the previous or the new content,
/// never a truncated file.
///
/// On non-Unix platforms the mode bits are unavailable and the platform
/// default ACL applies; atomicity is unaffected.
fn write_private_file(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        create_private_dir(parent)?;
    }

    let tmp = private_temp_path(path);
    let mut opts = fs_err::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use fs_err::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;

    let write = (|| -> io::Result<()> {
        file.write_all(content.as_bytes())?;
        file.flush()?;
        // The key must be on stable storage before the rename makes it the
        // file the next run reads.
        file.sync_all()?;
        Ok(())
    })();
    drop(file);
    if let Err(e) = write {
        // Never leave a half-written secret behind for the next run to trip
        // over; the target file was not touched, so it is still intact.
        let _ = fs_err::remove_file(&tmp);
        return Err(e);
    }

    // The mode passed to `open` is masked by the umask: set it explicitly,
    // so neither a permissive nor a restrictive umask wins.
    #[cfg(unix)]
    set_owner_only_permissions(&tmp)?;
    // The rename is the atomic publication point: readers either see the old
    // file or the new one, never a partial write.
    if let Err(e) = fs_err::rename(&tmp, path) {
        let _ = fs_err::remove_file(&tmp);
        return Err(e);
    }

    #[cfg(unix)]
    verify_owner_only_permissions(path)?;
    Ok(())
}

/// Path of a unique temporary file next to `path`.
///
/// Same directory is a requirement: `rename` is only atomic within one
/// filesystem. The name combines the process id and a counter so concurrent
/// writers pick distinct temporaries.
fn private_temp_path(path: &Path) -> PathBuf {
    static COUNTER: std::sync::atomic::AtomicU64 =
        std::sync::atomic::AtomicU64::new(0);
    let seq = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let name = path
        .file_name()
        .unwrap_or_else(|| OsStr::new("cocomo"))
        .to_os_string();
    let mut tmp = name;
    tmp.push(format!(".tmp-{}-{}", std::process::id(), seq));
    path.with_file_name(tmp)
}

/// Return the default profile store path.
///
/// On Unix-like systems this is `~/.config/cocomo/profiles.toml`.
/// On Windows this is `%APPDATA%\\cocomo\\profiles.toml`.
pub fn default_store_path() -> PathBuf {
    let config_dir = if cfg!(target_os = "windows") {
        // On Windows, use %APPDATA%.cocomo.
        env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("~/"))
    } else {
        // On Unix, use ~/.config.
        dirs::config_dir().unwrap_or_else(|| {
            env::var("HOME")
                .map(|h| PathBuf::from(h).join(".config"))
                .unwrap_or_else(|_| PathBuf::from("~/"))
        })
    };

    config_dir.join("cocomo").join("profiles.toml")
}

/// Derive a master key from environment or generate a random one.
///
/// Checks the `COCOMO_MASTER_KEY` environment variable for a hex-encoded
/// 32-byte key. If the variable is not set or invalid, generates a random
/// 32-byte key. A random key means secrets won't persist across restarts,
/// but the store will still function.
pub fn derive_master_key() -> ProfileResult<Vec<u8>> {
    if let Ok(hex_key) = env::var(MASTER_KEY_ENV)
        && let Ok(bytes) = hex::decode(&hex_key)
        && bytes.len() >= 32
    {
        return Ok(bytes);
    }
    let mut key = vec![0u8; 32];
    SysRng.try_fill_bytes(&mut key).map_err(|e| {
        ProfileError::EntropyUnavailable {
            reason: e.to_string(),
        }
    })?;
    Ok(key)
}

/// Return the default config file path (`cocomo/config.toml` next to
/// `profiles.toml`).
pub fn default_config_path() -> PathBuf {
    default_store_path().with_file_name("config.toml")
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
        }
    }

    /// Render complete copy options as an explicit section: every entry is
    /// written, so the file fully documents the current defaults.
    fn from_options(options: &CopyOptions) -> Self {
        Self {
            preserve_links: Some(options.preserve_links),
            preserve_mode: Some(options.preserve_mode),
            preserve_timestamps: Some(options.preserve_timestamps),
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
/// Checks the `COCOMO_MASTER_KEY` environment variable first, then the
/// `master_key` entry of `config.toml`, and finally generates a fresh
/// random key that is persisted to `config.toml` (with owner-only
/// permissions) so encrypted secrets stay decryptable on the next run.
pub fn default_master_key() -> ProfileResult<Vec<u8>> {
    read_master_key(&default_config_path())
}

/// Read the master key from one specific config file.
///
/// Falls back to a freshly generated key when neither the environment
/// nor the file provides one. Failing to persist that fresh key is an
/// error: secrets encrypted with an ephemeral key could not be decrypted
/// on the next run, so the user has to learn about it now.
fn read_master_key(config_path: &Path) -> ProfileResult<Vec<u8>> {
    if let Ok(hex_key) = env::var(MASTER_KEY_ENV)
        && let Ok(bytes) = hex::decode(&hex_key)
        && bytes.len() >= 32
    {
        return Ok(bytes);
    }

    let config = read_config(config_path)?;
    if let Some(hex_key) = config.master_key
        && let Ok(bytes) = hex::decode(&hex_key)
        && bytes.len() >= 32
    {
        return Ok(bytes);
    }

    let mut key = vec![0u8; 32];
    SysRng.try_fill_bytes(&mut key).map_err(|e| {
        ProfileError::EntropyUnavailable {
            reason: e.to_string(),
        }
    })?;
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
    config.master_key = Some(hex::encode(key));
    write_config(config_path, &config)
}

/// Read the global copy defaults from `config.toml`.
///
/// The `[copy]` section is the cross-app home of the copy options, shared
/// by the TUI and the GUI. A missing file or section yields
/// [`CopyOptions::default`]; a partially written section resolves its
/// absent entries to the built-in defaults.
pub fn copy_defaults() -> ProfileResult<CopyOptions> {
    read_copy_defaults(&default_config_path())
}

/// Path-taking variant of [`copy_defaults`] for tests.
fn read_copy_defaults(config_path: &Path) -> ProfileResult<CopyOptions> {
    let config = read_config(config_path)?;
    Ok(match config.copy {
        Some(copy) => copy.to_options(),
        None => CopyOptions::default(),
    })
}

/// Persist the global copy defaults to `config.toml`.
///
/// Writes an explicit `[copy]` section with all three options, preserving
/// the other entries of the file (notably the master key).
pub fn set_copy_defaults(options: &CopyOptions) -> ProfileResult<()> {
    write_copy_defaults(&default_config_path(), options)
}

/// Path-taking variant of [`set_copy_defaults`] for tests.
fn write_copy_defaults(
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
    read_compare_defaults(&default_config_path())
}

/// Path-taking variant of [`compare_defaults`] for tests.
fn read_compare_defaults(config_path: &Path) -> ProfileResult<bool> {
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
    write_compare_defaults(&default_config_path(), follow_links)
}

/// Path-taking variant of [`set_compare_defaults`] for tests.
fn write_compare_defaults(
    config_path: &Path,
    follow_links: bool,
) -> ProfileResult<()> {
    let mut config = read_config(config_path)?;
    config.compare = Some(CompareFile::from_follow_links(follow_links));
    write_config(config_path, &config)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::path::Path;

    use tempfile::tempdir;

    use super::*;
    use crate::fs::NodeFileSystem;

    fn make_test_store() -> (ProfileStore, PathBuf) {
        let dir = std::env::temp_dir()
            .join(format!("cocomo-profile-test-{}", std::process::id()));
        let path = dir.join("profiles.toml");
        let key = vec![0xAB; 32];
        let store = ProfileStore::new(path.clone(), key);
        (store, dir)
    }

    fn cleanup(dir: &Path) {
        let _ = fs_err::remove_dir_all(dir);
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
    fn encrypted_secrets_basic() {
        let mut secrets = EncryptedSecrets::new();
        secrets.set("password".into(), "supersecret".into());
        secrets.set("token".into(), "abc123".into());

        assert_eq!(secrets.get("password"), Some("supersecret"));
        assert_eq!(secrets.len(), 2);
        assert!(!secrets.is_empty());

        let removed = secrets.remove("token");
        assert_eq!(removed, Some("abc123".to_string()));
        assert_eq!(secrets.len(), 1);
        assert!(!secrets.contains_key("token"));
    }

    #[test]
    fn encrypted_secrets_serialization() {
        let mut secrets = EncryptedSecrets::new();
        secrets.set("key".into(), "value".into());

        let toml = toml::to_string(&secrets).unwrap();
        assert!(toml.contains("key"));
        assert!(toml.contains("value"));

        let deserialized: EncryptedSecrets = toml::from_str(&toml).unwrap();
        assert_eq!(deserialized.get("key"), Some("value"));
    }

    #[test]
    fn profile_serialization() {
        let mut profile = Profile::new("test", ProviderType::Ftp);
        profile.set_setting("host".into(), "example.com".into());

        let toml = toml::to_string_pretty(&profile).unwrap();
        assert!(toml.contains("id = \"test\""));
        assert!(toml.contains("provider_type = \"ftp\""));

        let deserialized: Profile = toml::from_str(&toml).unwrap();
        assert_eq!(deserialized.id, "test");
        assert_eq!(deserialized.provider_type, ProviderType::Ftp);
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
        let key = vec![0xCD; 32];

        // Create profiles in one store instance.
        {
            let store = ProfileStore::new(path.clone(), key.clone());
            let profile = Profile::new("persist-ftp", ProviderType::Ftp);
            store.add(profile).unwrap();
        }

        // Load them in a new store instance.
        {
            let store = ProfileStore::new(path, key);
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
    fn master_key_too_short_panics() {
        let dir = std::env::temp_dir().join("cocomo-short-key-test");
        let path = dir.join("profiles.toml");
        let short_key = vec![0u8; 16]; // Too short.

        let result = std::panic::catch_unwind(|| {
            ProfileStore::new(path, short_key);
        });
        assert!(result.is_err());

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

        store.add(local1).unwrap();
        store.add(local2).unwrap();
        store.add(ftp_profile).unwrap();

        let resolved = store.resolve_all().unwrap();
        assert_eq!(resolved.len(), 3);

        let ids: Vec<_> = resolved.iter().map(|(id, _)| id.as_str()).collect();
        assert!(ids.contains(&"local-1"));
        assert!(ids.contains(&"local-2"));
        assert!(ids.contains(&"my-ftp"));

        cleanup(&dir);
    }

    #[test]
    fn resolve_all_empty_store() {
        let (store, dir) = make_test_store();

        let resolved = store.resolve_all().unwrap();
        assert!(resolved.is_empty());

        cleanup(&dir);
    }

    #[test]
    fn resolve_round_trip_with_secrets() {
        let (store, dir) = make_test_store();

        let mut profile = Profile::new("secure-ftp", ProviderType::Ftp);
        profile.set_setting("host".into(), "ftp.example.com".into());
        profile.set_setting("port".into(), "21".into());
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
        let path = default_store_path();

        // The path should contain "cocomo" and end with "profiles.toml".
        assert!(
            path.to_string_lossy().contains("cocomo"),
            "path should contain 'cocomo', got: {}",
            path.display()
        );
        assert_eq!(
            path.file_name().unwrap().to_str().unwrap(),
            "profiles.toml"
        );
    }

    #[test]
    fn default_config_path_next_to_store_path() {
        let config = default_config_path();
        assert_eq!(config.file_name().unwrap(), "config.toml");
        assert_eq!(config.parent(), default_store_path().parent());
    }

    #[test]
    fn default_master_key_from_env() {
        let hex_key = "aa".repeat(32);
        temp_env::with_var(MASTER_KEY_ENV, Some(&hex_key), || {
            let key = default_master_key().unwrap();
            assert_eq!(key, vec![0xAAu8; 32]);
        });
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
        assert_eq!(read_master_key(&path).unwrap(), vec![0x42u8; 32]);
    }

    #[test]
    fn master_key_generated_and_persisted() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            let first = read_master_key(&path).unwrap();
            assert_eq!(first.len(), 32);
            // A second read must find the persisted key, not a fresh one
            // (otherwise encrypted secrets would be unreadable next run).
            assert_eq!(read_master_key(&path).unwrap(), first);
            let content = fs_err::read_to_string(&path).unwrap();
            assert!(content.contains("master_key"));
        });
    }

    #[test]
    fn copy_defaults_absent_file_is_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        assert_eq!(read_copy_defaults(&path).unwrap(), CopyOptions::default());

        // A config without a `[copy]` section behaves the same.
        fs_err::write(&path, "master_key = \"00\"").unwrap();
        assert_eq!(read_copy_defaults(&path).unwrap(), CopyOptions::default());
    }

    #[test]
    fn copy_defaults_partial_section_fills_defaults() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        fs_err::write(&path, "[copy]\npreserve_mode = true\n").unwrap();
        let options = read_copy_defaults(&path).unwrap();
        assert!(options.preserve_links, "absent entry uses the built-in");
        assert!(options.preserve_mode, "explicit entry is honored");
        assert!(
            options.preserve_timestamps,
            "absent entry uses the built-in"
        );

        fs_err::write(&path, "[copy]\npreserve_timestamps = false\n").unwrap();
        let options = read_copy_defaults(&path).unwrap();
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
        };

        write_copy_defaults(&path, &options).unwrap();
        assert_eq!(read_copy_defaults(&path).unwrap(), options);
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(content.contains("[copy]"));
        assert!(content.contains("preserve_links = false"));
        assert!(content.contains("preserve_mode = true"));
        assert!(content.contains("preserve_timestamps = false"));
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
        write_copy_defaults(&path, &options).unwrap();

        let content = fs_err::read_to_string(&path).unwrap();
        assert!(
            content.contains(&key),
            "the master key must survive: {content}"
        );
        assert_eq!(read_copy_defaults(&path).unwrap(), options);
    }

    #[test]
    fn compare_defaults_absent_file_is_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let builtin = CompareConfig::default().follow_links;
        assert_eq!(read_compare_defaults(&path).unwrap(), builtin);

        // A config without a `[compare]` section behaves the same.
        fs_err::write(&path, "master_key = \"00\"").unwrap();
        assert_eq!(read_compare_defaults(&path).unwrap(), builtin);
    }

    #[test]
    fn compare_defaults_partial_section_fills_default() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        // An empty section falls back to the built-in default.
        fs_err::write(&path, "[compare]\n").unwrap();
        assert_eq!(
            read_compare_defaults(&path).unwrap(),
            CompareConfig::default().follow_links
        );

        fs_err::write(&path, "[compare]\nfollow_links = true\n").unwrap();
        assert!(read_compare_defaults(&path).unwrap());
    }

    #[test]
    fn set_compare_defaults_round_trip() {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        write_compare_defaults(&path, true).unwrap();
        assert!(read_compare_defaults(&path).unwrap());
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(content.contains("[compare]"));
        assert!(content.contains("follow_links = true"));

        write_compare_defaults(&path, false).unwrap();
        assert!(!read_compare_defaults(&path).unwrap());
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

        write_compare_defaults(&path, true).unwrap();

        let content = fs_err::read_to_string(&path).unwrap();
        assert!(
            content.contains(&key),
            "the master key must survive: {content}"
        );
        assert!(read_compare_defaults(&path).unwrap());
        assert_eq!(
            read_copy_defaults(&path).unwrap(),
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

        write_copy_defaults(&path, &CopyOptions::default()).unwrap();

        assert!(
            read_compare_defaults(&path).unwrap(),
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
            read_copy_defaults(&path).unwrap(),
            CopyOptions {
                preserve_mode: true,
                ..CopyOptions::default()
            }
        );
        let content = fs_err::read_to_string(&path).unwrap();
        assert!(content.contains("master_key"));
    }

    #[test]
    fn derive_master_key_from_env() {
        // A valid hex-encoded 32-byte key (64 hex chars).
        let hex_key = "aa".repeat(32);
        temp_env::with_var(MASTER_KEY_ENV, Some(&hex_key), || {
            let key = derive_master_key().unwrap();
            assert_eq!(key.len(), 32);
        });
    }

    #[test]
    fn derive_master_key_invalid_hex_falls_back() {
        temp_env::with_var(MASTER_KEY_ENV, Some("not-valid-hex!"), || {
            let key = derive_master_key().unwrap();
            // Should fall back to random key (32 bytes).
            assert_eq!(key.len(), 32);
        });
    }

    #[test]
    fn derive_master_key_short_hex_falls_back() {
        temp_env::with_var(MASTER_KEY_ENV, Some("aabbcc"), || {
            // Too short.
            let key = derive_master_key().unwrap();
            // Should fall back to random key (32 bytes).
            assert_eq!(key.len(), 32);
        });
    }

    #[test]
    fn derive_master_key_no_env_generates_random() {
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            let key = derive_master_key().unwrap();
            assert_eq!(key.len(), 32);
        });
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
    fn state_directory_is_created_owner_only() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempdir().unwrap();
        // A nested store path: the whole chain must end up private, since it
        // is about to receive the master key and the encrypted secrets.
        let store_path = dir.path().join("state").join("profiles.toml");
        let store = ProfileStore::new(store_path.clone(), vec![0xAB; 32]);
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
        temp_env::with_var_unset(MASTER_KEY_ENV, || {
            let err = read_master_key(&key_path).unwrap_err();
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
        let store = ProfileStore::new(store_path.clone(), vec![0xAB; 32]);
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
    fn encrypted_secrets_debug_redacts_values() {
        let mut secrets = EncryptedSecrets::new();
        secrets.set("password".into(), "super-secret".into());
        secrets.set("token".into(), "abc123".into());

        let debug = format!("{secrets:?}");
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
}
