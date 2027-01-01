// ---------------------------------------------------------------------------
// Copyright:   (c) 2026 ff. Michael Amrhein (michael@adrhinum.de)
// License:     This program is part of a larger application. For license
//              details please read the file LICENSE.TXT provided together
//              with the application.
// ---------------------------------------------------------------------------
// $Source$
// $Revision$

//! Credential lookup and interactive credential entry for remote providers.
//!
//! Remote providers (FTP/FTPS, S3, WebDAV) need credentials that must never
//! appear in URLs or on the command line (see the `url` module, OQ1). This
//! module provides the non-profile parts of the credential resolution chain
//! used by `Provider::resolve`:
//!
//! - [`Secrets`]: a read-only password-safe lookup. It checks a
//!   `COCOMO_{SCHEME}_{KEY}` environment variable first (e.g.
//!   `COCOMO_FTP_PASSWORD` for `Secrets::get("ftp", "password")`) and then, on
//!   macOS with the `keychain` feature enabled, the macOS keychain via the
//!   `/usr/bin/security` tool.
//! - [`KeyStorage`]: the read/write/delete key-storage abstraction used for
//!   the profile store master key. The system backend stores secrets in the
//!   macOS keychain when available and leaves writes invisible in process
//!   arguments by feeding them over stdin.
//! - [`Prompter`]: an abstraction over interactive, one-time credential entry.
//!   Secrets read through a prompter are used for the current process only and
//!   never persisted. [`NullPrompter`] never prompts (the default for
//!   non-interactive runs and for tests); [`TtyPrompter`] reads from the
//!   terminal when the `prompt` feature is enabled.

use std::env;
#[cfg(feature = "prompt")]
use std::io::{self, BufRead, IsTerminal};
#[cfg(any(
    feature = "prompt",
    all(feature = "keychain", target_os = "macos")
))]
use std::io::Write;
#[cfg(all(feature = "keychain", target_os = "macos"))]
use std::process::{Command, Stdio};

use thiserror::Error;
#[cfg(any(
    test,
    all(feature = "keychain", target_os = "macos")
))]
use zeroize::Zeroizing;

/// Keychain service name for the profile store master key.
pub(crate) const MASTER_KEY_SERVICE: &str = "cocomo";
/// Keychain account name for the profile store master key.
pub(crate) const MASTER_KEY_ACCOUNT: &str = "master_key";

/// Error returned by a [`KeyStorage`] backend.
#[derive(Debug, Error)]
#[error("{0}")]
pub(crate) struct KeyStorageError(pub(crate) String);

impl KeyStorageError {
    /// Create an error with the given reason.
    pub(crate) fn new(reason: impl Into<String>) -> Self {
        Self(reason.into())
    }
}

/// Storage for a key that can be read, written, and deleted.
pub(crate) trait KeyStorage {
    /// Read the secret stored under `account` for `service`.
    fn read(&self, service: &str, account: &str) -> Option<String>;

    /// Write `secret` under `account` for `service`, replacing any existing
    /// value.
    fn write(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), KeyStorageError>;

    /// Delete the entry stored under `account` for `service`.
    #[cfg_attr(
        not(test),
        expect(dead_code, reason = "part of the key-storage API")
    )]
    fn delete(
        &self,
        service: &str,
        account: &str,
    ) -> Result<(), KeyStorageError>;
}

/// System key storage backed by the macOS keychain where available.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct SystemKeyStorage;

impl SystemKeyStorage {
    /// Create a system key store.
    pub(crate) fn new() -> Self {
        Self
    }
}

impl KeyStorage for SystemKeyStorage {
    fn read(&self, service: &str, account: &str) -> Option<String> {
        #[cfg(all(feature = "keychain", target_os = "macos"))]
        {
            keychain_lookup(service, account)
        }
        #[cfg(not(all(feature = "keychain", target_os = "macos")))]
        {
            let _ = (service, account);
            None
        }
    }

    fn write(
        &self,
        service: &str,
        account: &str,
        secret: &str,
    ) -> Result<(), KeyStorageError> {
        #[cfg(all(feature = "keychain", target_os = "macos"))]
        {
            keychain_store(service, account, secret)
        }
        #[cfg(not(all(feature = "keychain", target_os = "macos")))]
        {
            let _ = (service, account, secret);
            Err(KeyStorageError::new(
                "the system keychain is not available on this platform",
            ))
        }
    }

    fn delete(
        &self,
        service: &str,
        account: &str,
    ) -> Result<(), KeyStorageError> {
        #[cfg(all(feature = "keychain", target_os = "macos"))]
        {
            keychain_delete(service, account)
        }
        #[cfg(not(all(feature = "keychain", target_os = "macos")))]
        {
            let _ = (service, account);
            Err(KeyStorageError::new(
                "the system keychain is not available on this platform",
            ))
        }
    }
}

/// The command fed to `security -i` for writing a keychain entry.
#[cfg(any(
    test,
    all(feature = "keychain", target_os = "macos")
))]
struct KeychainWritePlan {
    args: Vec<String>,
    stdin: Zeroizing<String>,
}

#[cfg(any(
    test,
    all(feature = "keychain", target_os = "macos")
))]
fn quote_security_arg(arg: &str) -> String {
    let mut quoted = String::from("'");
    for ch in arg.chars() {
        if ch == '\'' {
            quoted.push_str("'\\''");
        } else {
            quoted.push(ch);
        }
    }
    quoted.push('\'');
    quoted
}

/// Build the `security -i` invocation that writes an entry.
///
/// The secret is hex-encoded and sent over stdin, so it never appears in
/// process arguments visible to other local users.
#[cfg(any(
    test,
    all(feature = "keychain", target_os = "macos")
))]
fn keychain_write_plan(
    service: &str,
    account: &str,
    secret: &str,
) -> KeychainWritePlan {
    let hex_secret = Zeroizing::new(hex::encode(secret));
    let command = Zeroizing::new(format!(
        "add-generic-password -U -a {} -s {} -X {}\n",
        quote_security_arg(account),
        quote_security_arg(service),
        &*hex_secret
    ));
    KeychainWritePlan {
        args: vec!["-i".to_string()],
        stdin: command,
    }
}

#[cfg(all(feature = "keychain", target_os = "macos"))]
fn keychain_store(
    service: &str,
    account: &str,
    secret: &str,
) -> Result<(), KeyStorageError> {
    let plan = keychain_write_plan(service, account, secret);
    let mut child = Command::new("/usr/bin/security")
        .args(&plan.args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| {
            KeyStorageError::new(format!(
                "failed to run the security tool: {e}"
            ))
        })?;
    if let Some(mut stdin) = child.stdin.take()
        && let Err(e) = stdin.write_all(plan.stdin.as_bytes())
    {
        let _ = child.kill();
        return Err(KeyStorageError::new(format!(
            "failed to send the secret to the security tool: {e}"
        )));
    }
    let output = child.wait_with_output().map_err(|e| {
        KeyStorageError::new(format!("failed to wait for security tool: {e}"))
    })?;
    if output.status.success() {
        Ok(())
    } else {
        let message = String::from_utf8_lossy(&output.stderr)
            .trim()
            .to_owned();
        Err(KeyStorageError::new(if message.is_empty() {
            "security tool failed to store the entry".to_string()
        } else {
            message
        }))
    }
}

#[cfg(all(feature = "keychain", target_os = "macos"))]
fn keychain_delete(
    service: &str,
    account: &str,
) -> Result<(), KeyStorageError> {
    let output = Command::new("/usr/bin/security")
        .args(["delete-generic-password", "-s", service, "-a", account])
        .output()
        .map_err(|e| {
            KeyStorageError::new(format!(
                "failed to run the security tool: {e}"
            ))
        })?;
    if output.status.success() {
        Ok(())
    } else {
        let message = String::from_utf8_lossy(&output.stderr)
            .trim()
            .to_owned();
        Err(KeyStorageError::new(if message.is_empty() {
            "security tool failed to delete the entry".to_string()
        } else {
            message
        }))
    }
}

/// A read-only password safe backed by environment variables and, on macOS
/// with the `keychain` feature, the macOS keychain.
#[derive(Clone, Debug)]
pub struct Secrets {
    /// Whether the platform keychain is consulted after the environment.
    #[cfg(all(feature = "keychain", target_os = "macos"))]
    use_keychain: bool,
}

impl Secrets {
    /// Create a password safe honoring the build's feature flags.
    pub fn new() -> Self {
        Self {
            // The keychain backend only exists on macOS and can be turned
            // off entirely via `default-features = false`.
            #[cfg(all(feature = "keychain", target_os = "macos"))]
            use_keychain: true,
        }
    }

    /// Create a password safe with the keychain lookup explicitly enabled or
    /// disabled (mainly useful for tests).
    pub fn with_keychain(_enabled: bool) -> Self {
        Self {
            #[cfg(all(feature = "keychain", target_os = "macos"))]
            use_keychain: _enabled,
        }
    }

    /// Look up the secret stored under `key` for `scheme`.
    ///
    /// Checks the environment variable `COCOMO_{SCHEME}_{KEY}` (both parts
    /// uppercased, e.g. `COCOMO_FTP_PASSWORD` for `("ftp", "password")` and
    /// `COCOMO_S3_ACCESS_KEY` for `("s3", "access_key")`) first, then the
    /// macOS keychain (service `cocomo.{scheme}`, account `key`). Returns
    /// `None` if neither source provides the secret.
    pub fn get(&self, scheme: &str, key: &str) -> Option<String> {
        let env_name = format!(
            "COCOMO_{}_{}",
            scheme.to_ascii_uppercase(),
            key.to_ascii_uppercase()
        );
        if let Ok(value) = env::var(&env_name)
            && !value.is_empty()
        {
            return Some(value);
        }
        self.keychain_get(scheme, key)
    }

    /// Keychain lookup is only available on macOS with the `keychain`
    /// feature; everywhere else this always yields `None`.
    fn keychain_get(&self, service: &str, account: &str) -> Option<String> {
        #[cfg(all(feature = "keychain", target_os = "macos"))]
        {
            if self.use_keychain {
                return keychain_lookup(&format!("cocomo.{service}"), account);
            }
            None
        }
        #[cfg(not(all(feature = "keychain", target_os = "macos")))]
        {
            let _ = (service, account);
            None
        }
    }
}

impl Default for Secrets {
    fn default() -> Self {
        Self::new()
    }
}

/// Read one secret from the macOS keychain via the `security` tool.
///
/// Spawning `/usr/bin/security` keeps the keychain helper free of extra
/// crate dependencies; a miss (or an unavailable tool) yields `None`.
#[cfg(all(feature = "keychain", target_os = "macos"))]
fn keychain_lookup(service: &str, account: &str) -> Option<String> {
    let output = Command::new("/usr/bin/security")
        .args(["find-generic-password", "-s", service, "-a", account, "-w"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let secret = String::from_utf8_lossy(&output.stdout)
        .trim_end()
        .to_owned();
    if secret.is_empty() {
        None
    } else {
        Some(secret)
    }
}

/// Interactive, one-time credential entry for a remote endpoint.
pub trait Prompter: Send + Sync {
    /// Return whether interactive credential entry is possible for
    /// `endpoint` (a terminal prompt attached to a TTY, or a GUI dialog
    /// that already has credentials ready for that endpoint).
    fn is_tty(&self, endpoint: &str) -> bool;

    /// Return whether prompting blocks the calling thread, as a terminal
    /// prompt does. Non-blocking prompters such as the GUI dialog answer
    /// from already-entered credentials and must use the async reachability
    /// probe.
    fn is_terminal_prompt(&self) -> bool {
        false
    }

    /// Prompt for the username to log in at `endpoint`.
    fn prompt_user(&self, endpoint: &str) -> Option<String>;

    /// Prompt for the secret (password or access key) for `endpoint`.
    fn prompt_secret(&self, endpoint: &str) -> Option<String>;
}

/// A prompter that never prompts: the default for non-interactive runs.
#[derive(Clone, Copy, Debug, Default)]
pub struct NullPrompter;

impl Prompter for NullPrompter {
    fn is_tty(&self, _endpoint: &str) -> bool {
        false
    }

    fn prompt_user(&self, _endpoint: &str) -> Option<String> {
        None
    }

    fn prompt_secret(&self, _endpoint: &str) -> Option<String> {
        None
    }
}

/// A prompter that reads from the terminal when the `prompt` feature is
/// enabled; without that feature it behaves like [`NullPrompter`].
#[derive(Clone, Copy, Debug, Default)]
pub struct TtyPrompter;

impl TtyPrompter {
    /// Create a new terminal prompter.
    pub fn new() -> Self {
        Self
    }
}

impl Prompter for TtyPrompter {
    #[cfg(feature = "prompt")]
    fn is_tty(&self, _endpoint: &str) -> bool {
        io::stdin().is_terminal() && io::stderr().is_terminal()
    }

    fn is_terminal_prompt(&self) -> bool {
        true
    }

    #[cfg(not(feature = "prompt"))]
    fn is_tty(&self, _endpoint: &str) -> bool {
        false
    }

    #[cfg(feature = "prompt")]
    fn prompt_user(&self, endpoint: &str) -> Option<String> {
        prompt_visible(&format!("Username for {endpoint}: "))
    }

    #[cfg(not(feature = "prompt"))]
    fn prompt_user(&self, _endpoint: &str) -> Option<String> {
        None
    }

    #[cfg(feature = "prompt")]
    fn prompt_secret(&self, endpoint: &str) -> Option<String> {
        prompt_secret(&format!("Password for {endpoint}: "))
    }

    #[cfg(not(feature = "prompt"))]
    fn prompt_secret(&self, _endpoint: &str) -> Option<String> {
        None
    }
}

/// Print `prompt` on stderr and read one visible line from stdin.
///
/// Prompts go to stderr so that piped stdout output of the CLI stays
/// machine-readable.
#[cfg(feature = "prompt")]
fn prompt_visible(prompt: &str) -> Option<String> {
    let mut err = io::stderr();
    write!(err, "{prompt}").ok()?;
    err.flush().ok()?;
    let mut line = Vec::new();
    io::stdin().lock().read_until(b'\n', &mut line).ok()?;
    let line = String::from_utf8_lossy(&line).trim_end().to_owned();
    if line.is_empty() { None } else { Some(line) }
}

/// Read one hidden line from the terminal (never echoed, never persisted).
#[cfg(feature = "prompt")]
fn prompt_secret(prompt: &str) -> Option<String> {
    let secret = rpassword::prompt_password(prompt).ok()?;
    // A bare Enter means "no secret", mirroring `prompt_visible`: an empty
    // password would only be rejected by the server, while `None` lets the
    // key-based fallbacks in `SftpFs::authenticate` run.
    if secret.is_empty() {
        None
    } else {
        Some(secret)
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_from_env_var() {
        // `with_keychain(false)` keeps this test independent of whatever
        // the developer's keychain happens to contain.
        let secrets = Secrets::with_keychain(false);
        temp_env::with_var("COCOMO_FTP_PASSWORD", Some("envpass"), || {
            assert_eq!(
                secrets.get("ftp", "password").as_deref(),
                Some("envpass")
            );
        });
    }

    #[test]
    fn empty_env_var_is_not_a_secret() {
        let secrets = Secrets::with_keychain(false);
        temp_env::with_var("COCOMO_FTP_PASSWORD", Some(""), || {
            assert_eq!(secrets.get("ftp", "password"), None);
        });
    }

    #[derive(Default)]
    struct FakeKeyStorage {
        entries: std::cell::RefCell<
            std::collections::BTreeMap<(String, String), String>,
        >,
    }

    impl KeyStorage for FakeKeyStorage {
        fn read(&self, service: &str, account: &str) -> Option<String> {
            self.entries
                .borrow()
                .get(&(service.to_string(), account.to_string()))
                .cloned()
        }

        fn write(
            &self,
            service: &str,
            account: &str,
            secret: &str,
        ) -> Result<(), KeyStorageError> {
            self.entries.borrow_mut().insert(
                (service.to_string(), account.to_string()),
                secret.to_string(),
            );
            Ok(())
        }

        fn delete(
            &self,
            service: &str,
            account: &str,
        ) -> Result<(), KeyStorageError> {
            self.entries
                .borrow_mut()
                .remove(&(service.to_string(), account.to_string()));
            Ok(())
        }
    }

    #[test]
    fn key_storage_round_trips_with_injected_backend() {
        let storage = FakeKeyStorage::default();
        assert_eq!(storage.read("svc", "acct"), None);

        storage.write("svc", "acct", "secret").unwrap();
        assert_eq!(storage.read("svc", "acct").as_deref(), Some("secret"));

        storage.delete("svc", "acct").unwrap();
        assert_eq!(storage.read("svc", "acct"), None);
    }

    #[test]
    fn keychain_write_keeps_secret_out_of_arguments() {
        let secret = "top-secret-master-key";
        let plan = keychain_write_plan("cocomo", "master_key", secret);
        assert_eq!(plan.args, ["-i"]);
        assert!(
            !plan.args.iter().any(|arg| arg.contains(secret)),
            "secret leaked into process args: {:?}",
            plan.args
        );
        assert!(
            plan.stdin.contains(&hex::encode(secret)),
            "secret must travel over stdin"
        );
    }

    #[test]
    fn missing_secret_stays_none() {
        let secrets = Secrets::new();
        // Neither the (disabled or unsupported) keychain nor the
        // environment provides an entry for this made-up service.
        assert_eq!(secrets.get("cocomotest", "cocomotest-secret"), None);
    }
}
