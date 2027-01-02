// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Connection-profile management for the profile modal.
//!
//! A thin wrapper over `cocomo_lib::profile::ProfileStore`: the modal
//! lists the profiles of the default store, edits them, and deletes
//! them. The store is opened fresh for every operation, so an override
//! of `COCOMO_MASTER_KEY` that the user set after startup takes effect
//! on the next list, save, or delete.
//!
//! Every function here is synchronous. The store is a local file
//! (millisecond operations), and `ProfileStore` is neither `Send` nor
//! `Sync`, so the controller's UI-thread handlers use it directly
//! instead of going through the command worker.

use std::path::{Path, PathBuf};

use zeroize::Zeroizing;

use cocomo_lib::{
    PlainProfile, ProfileError, ProfileStore, StoredProfile,
    default_master_key, default_store_path,
};

/// A handle to the profile store the modal manages.
///
/// Only the store path (and, in tests, a fixed master key) is cached;
/// the store itself is opened per operation (see the module docs).
#[derive(Clone, Debug)]
pub struct ProfileManager {
    path: PathBuf,
    /// Test seam: an explicit master key instead of the environment
    /// resolution, so unit tests never touch `COCOMO_MASTER_KEY`.
    key: Option<Zeroizing<Vec<u8>>>,
}

impl ProfileManager {
    /// Resolves the default store, as [`ProfileStore::open_default`]
    /// does: the default path plus a first master-key resolution.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileError::InvalidKey`] when no master key is
    /// available, so the modal can report a fixable configuration error
    /// instead of failing on the first list.
    pub fn open_default() -> Result<Self, ProfileError> {
        // Resolve the key now (and fail early on `InvalidKey`) even
        // though only the path is kept.
        ProfileStore::open_default()?;
        Ok(Self {
            path: default_store_path()?,
            key: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn new_with_key(path: PathBuf, key: Vec<u8>) -> Self {
        Self {
            path,
            key: Some(Zeroizing::new(key)),
        }
    }

    /// The path of the managed store file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Lists the profiles of the store, secrets encrypted at rest.
    ///
    /// # Errors
    ///
    /// Returns a [`ProfileError`] variant when the store cannot be read
    /// or decrypted, or no master key is available.
    pub fn list(&self) -> Result<Vec<StoredProfile>, ProfileError> {
        self.store()?.list()
    }

    /// Loads one profile with its secrets decrypted, for editing.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileError::NotFound`] for an unknown id, or another
    /// [`ProfileError`] variant when the store cannot be read or the
    /// secrets cannot be decrypted.
    pub fn get_decrypted(
        &self,
        id: &str,
    ) -> Result<PlainProfile, ProfileError> {
        let store = self.store()?;
        store
            .get_decrypted(id)?
            .ok_or_else(|| ProfileError::NotFound(id.to_string()))
    }

    /// Adds a new profile to the store.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileError::AlreadyExists`] when the id is taken,
    /// [`ProfileError::InvalidId`] for a malformed id, or another
    /// [`ProfileError`] variant on a store failure.
    pub fn add(&self, profile: PlainProfile) -> Result<(), ProfileError> {
        self.store()?.add(profile)?;
        Ok(())
    }

    /// Replaces the stored profile with the same id by `profile`.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileError::NotFound`] for an unknown id, or another
    /// [`ProfileError`] variant on a store failure.
    pub fn update(&self, profile: PlainProfile) -> Result<(), ProfileError> {
        self.store()?.update(profile)?;
        Ok(())
    }

    /// Removes the profile with `id` from the store.
    ///
    /// # Errors
    ///
    /// Returns [`ProfileError::NotFound`] for an unknown id, or another
    /// [`ProfileError`] variant on a store failure.
    pub fn remove(&self, id: &str) -> Result<(), ProfileError> {
        // The store reports a miss as `None`; the TUI wants the error.
        if self.store()?.remove(id)?.is_none() {
            return Err(ProfileError::NotFound(id.to_string()));
        }
        Ok(())
    }

    fn store(&self) -> Result<ProfileStore, ProfileError> {
        let key = match &self.key {
            Some(key) => key.clone(),
            None => default_master_key()?,
        };
        ProfileStore::new(self.path.clone(), key)
    }
}

#[cfg(test)]
mod tests {
    use cocomo_lib::{Profile, ProviderType};
    use tempfile::TempDir;

    use super::*;

    fn profile(id: &str, host: &str) -> PlainProfile {
        let mut p = Profile::new(id, ProviderType::Ftp);
        p.set_setting("host".to_string(), host.to_string());
        p.set_setting("port".to_string(), "21".to_string());
        p.secrets.set("password".to_string(), format!("pw-{id}"));
        p
    }

    /// A manager backed by a fresh temp file with a known master key.
    fn manager() -> (TempDir, ProfileManager) {
        let dir = tempfile::tempdir().unwrap();
        let mgr = ProfileManager::new_with_key(
            dir.path().join("profiles.toml"),
            vec![0xaau8; 32],
        );
        (dir, mgr)
    }

    fn store(dir: &TempDir) -> ProfileStore {
        ProfileStore::new(
            dir.path().join("profiles.toml"),
            Zeroizing::new(vec![0xaau8; 32]),
        )
        .unwrap()
    }

    #[test]
    fn list_is_empty_for_a_fresh_store() {
        let (_dir, mgr) = manager();
        assert!(mgr.list().unwrap().is_empty());
    }

    #[test]
    fn add_then_list_round_trips_without_plaintext_secrets() {
        let (dir, mgr) = manager();
        mgr.add(profile("dev", "dev.example.com")).unwrap();
        let listed = mgr.list().unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].id, "dev");
        assert_eq!(listed[0].provider_type, ProviderType::Ftp);
        // The list carries encrypted secrets only, never plaintext.
        assert_eq!(listed[0].secrets.len(), 1);
        let raw =
            fs_err::read_to_string(dir.path().join("profiles.toml")).unwrap();
        assert!(
            !raw.contains("pw-dev"),
            "plaintext secret in the store file"
        );
        let stored = store(&dir).get("dev").unwrap().unwrap();
        assert_eq!(stored.secrets.len(), 1);
    }

    #[test]
    fn add_rejects_a_duplicate_id() {
        let (_dir, mgr) = manager();
        mgr.add(profile("dev", "one")).unwrap();
        let err = mgr.add(profile("dev", "two")).unwrap_err();
        assert!(matches!(err, ProfileError::AlreadyExists(_)));
    }

    #[test]
    fn add_rejects_a_malformed_id() {
        let (_dir, mgr) = manager();
        let err = mgr.add(profile("bad:id", "one")).unwrap_err();
        assert!(matches!(err, ProfileError::InvalidId(_)));
    }

    #[test]
    fn get_decrypted_returns_the_plaintext_secrets() {
        let (_dir, mgr) = manager();
        mgr.add(profile("dev", "one")).unwrap();
        let loaded = mgr.get_decrypted("dev").unwrap();
        assert_eq!(loaded.setting("host").unwrap(), "one");
        assert_eq!(loaded.secrets.get("password").unwrap(), "pw-dev");
    }

    #[test]
    fn get_decrypted_reports_unknown_ids() {
        let (_dir, mgr) = manager();
        let err = mgr.get_decrypted("ghost").unwrap_err();
        assert!(matches!(err, ProfileError::NotFound(_)));
    }

    #[test]
    fn update_replaces_settings_and_secrets() {
        let (_dir, mgr) = manager();
        mgr.add(profile("dev", "one")).unwrap();
        let mut edited = mgr.get_decrypted("dev").unwrap();
        edited.set_setting("host".to_string(), "two".to_string());
        edited.secrets.remove("password");
        mgr.update(edited).unwrap();
        let loaded = mgr.get_decrypted("dev").unwrap();
        assert_eq!(loaded.setting("host").unwrap(), "two");
        assert!(!loaded.secrets.contains_key("password"));
    }

    #[test]
    fn multiple_named_secrets_round_trip_through_update() {
        let (dir, mgr) = manager();
        let mut stored = profile("dev", "one");
        stored
            .secrets
            .set("key_file".to_string(), "KEYDATA".to_string());
        stored.secrets.set("token".to_string(), "tok".to_string());
        mgr.add(stored).unwrap();
        let loaded = mgr.get_decrypted("dev").unwrap();
        assert_eq!(loaded.secrets.len(), 3);
        assert_eq!(loaded.secrets.get("key_file").unwrap(), "KEYDATA");
        assert_eq!(loaded.secrets.get("token").unwrap(), "tok");
        // An update updates one secret, drops another, and adds a
        // third: the store keeps exactly the new set.
        let mut edited = loaded;
        edited
            .secrets
            .set("password".to_string(), "pw2".to_string());
        edited.secrets.remove("key_file");
        edited
            .secrets
            .set("api".to_string(), "api-secret".to_string());
        mgr.update(edited).unwrap();
        let loaded = mgr.get_decrypted("dev").unwrap();
        assert_eq!(loaded.secrets.len(), 3);
        assert_eq!(loaded.secrets.get("password").unwrap(), "pw2");
        assert!(!loaded.secrets.contains_key("key_file"));
        assert_eq!(loaded.secrets.get("api").unwrap(), "api-secret");
        // None of the plaintexts hit the store file.
        let raw =
            fs_err::read_to_string(dir.path().join("profiles.toml")).unwrap();
        for secret in ["pw2", "api-secret", "KEYDATA"] {
            assert!(
                !raw.contains(secret),
                "plaintext secret {secret:?} in the store file"
            );
        }
    }

    #[test]
    fn update_reports_unknown_ids() {
        let (_dir, mgr) = manager();
        let err = mgr.update(profile("ghost", "one")).unwrap_err();
        assert!(matches!(err, ProfileError::NotFound(_)));
    }

    #[test]
    fn remove_deletes_the_profile() {
        let (_dir, mgr) = manager();
        mgr.add(profile("dev", "one")).unwrap();
        mgr.remove("dev").unwrap();
        assert!(mgr.list().unwrap().is_empty());
    }

    #[test]
    fn remove_reports_unknown_ids() {
        let (_dir, mgr) = manager();
        let err = mgr.remove("ghost").unwrap_err();
        assert!(matches!(err, ProfileError::NotFound(_)));
    }
}
