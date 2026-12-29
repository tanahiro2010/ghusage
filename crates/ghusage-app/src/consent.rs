//! Consent to contact GitHub, stored per API host and authentication source.
//!
//! Consent lives in `consent.json` in the data directory, outside the cache
//! database, so it can be read before the cache is opened. Tokens are never
//! written to it.

use std::io::Write;
use std::path::{Path, PathBuf};

use ghusage_github::TokenSource;
use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::{AppError, Result};

/// Version of the consent policy. Raising it makes every stored consent
/// outdated, so the user is asked again.
pub const POLICY_VERSION: u32 = 1;

/// Environment variable that allows syncing for one run when set to `1`.
pub const ALLOW_SYNC_ENV: &str = "GHUSAGE_ALLOW_SYNC";

const FILE_NAME: &str = "consent.json";
const FILE_FORMAT: u32 = 1;

/// The API host and authentication source a consent applies to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentKey {
    /// REST API base URL without a trailing slash.
    pub api_base: String,
    /// Authentication source kind; for a token file, also its path.
    pub source: String,
}

impl ConsentKey {
    /// Builds the key for `api_base` and a credential source. A token file is
    /// identified by its canonical path, so different spellings of one file
    /// share a consent.
    #[must_use]
    pub fn new(api_base: &str, source: &TokenSource) -> Self {
        let source = match source {
            TokenSource::TokenFile(path) => {
                let path = std::fs::canonicalize(path).unwrap_or_else(|_| path.clone());
                format!("token-file:{}", path.display())
            }
            TokenSource::GhTokenEnv => "GH_TOKEN".into(),
            TokenSource::GithubTokenEnv => "GITHUB_TOKEN".into(),
            TokenSource::GhCli => "gh".into(),
        };
        Self {
            api_base: api_base.trim_end_matches('/').to_string(),
            source,
        }
    }
}

/// The GitHub account confirmed after consent was given.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Account {
    /// GitHub login.
    pub login: String,
    /// GitHub node ID.
    pub id: String,
}

/// A stored consent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConsentEntry {
    /// Host and source the consent applies to.
    #[serde(flatten)]
    pub key: ConsentKey,
    /// Consent policy version the user agreed to.
    pub policy_version: u32,
    /// When the user agreed.
    pub consented_at: Timestamp,
    /// Account confirmed by the first request after consent.
    pub account: Option<Account>,
}

/// Result of comparing the current account with the one stored with consent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AccountCheck {
    /// No consent, or no account recorded with it yet.
    Unrecorded,
    /// The account is the one recorded with the consent.
    Matches,
    /// Another account was recorded; ask again before syncing.
    Mismatch(Account),
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct ConsentFile {
    format: u32,
    entries: Vec<ConsentEntry>,
}

/// Consents stored in the data directory.
#[derive(Debug)]
pub struct ConsentStore {
    path: PathBuf,
    entries: Vec<ConsentEntry>,
    warning: Option<String>,
}

impl ConsentStore {
    /// Reads the consents in `data_dir`. A missing file means no consent; an
    /// unreadable or corrupt file, or one of an unknown format, is treated as
    /// no consent with a warning.
    #[must_use]
    pub fn load(data_dir: &Path) -> Self {
        let path = data_dir.join(FILE_NAME);
        let (entries, warning) = match std::fs::read(&path) {
            Ok(bytes) => match serde_json::from_slice::<ConsentFile>(&bytes) {
                Ok(file) if file.format == FILE_FORMAT => (file.entries, None),
                Ok(file) => (
                    Vec::new(),
                    Some(format!(
                        "ignoring consent file {} of unknown format {}",
                        path.display(),
                        file.format
                    )),
                ),
                Err(e) => (
                    Vec::new(),
                    Some(format!(
                        "ignoring corrupt consent file {}: {e}",
                        path.display()
                    )),
                ),
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (Vec::new(), None),
            Err(e) => (
                Vec::new(),
                Some(format!("cannot read consent file {}: {e}", path.display())),
            ),
        };
        if let Some(w) = &warning {
            tracing::warn!("{w}");
        }
        Self {
            path,
            entries,
            warning,
        }
    }

    /// Path of the consent file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Why the stored consents were ignored, if the file could not be read.
    #[must_use]
    pub fn warning(&self) -> Option<&str> {
        self.warning.as_deref()
    }

    /// All stored consents.
    #[must_use]
    pub fn entries(&self) -> &[ConsentEntry] {
        &self.entries
    }

    /// The consent stored for `key`, of any policy version.
    #[must_use]
    pub fn entry(&self, key: &ConsentKey) -> Option<&ConsentEntry> {
        self.entries.iter().find(|e| &e.key == key)
    }

    /// Records consent for `key` under the current policy version and saves
    /// it. Any account recorded with an earlier consent is dropped.
    pub fn record_consent(&mut self, key: &ConsentKey, now: Timestamp) -> Result<()> {
        let entry = ConsentEntry {
            key: key.clone(),
            policy_version: POLICY_VERSION,
            consented_at: now,
            account: None,
        };
        match self.entries.iter_mut().find(|e| &e.key == key) {
            Some(existing) => *existing = entry,
            None => self.entries.push(entry),
        }
        self.save()
    }

    /// Records the account confirmed for the consent of `key` and saves it.
    /// Returns `false` without saving when there is no such consent.
    pub fn record_account(&mut self, key: &ConsentKey, login: &str, id: &str) -> Result<bool> {
        let Some(entry) = self.entries.iter_mut().find(|e| &e.key == key) else {
            return Ok(false);
        };
        entry.account = Some(Account {
            login: login.to_string(),
            id: id.to_string(),
        });
        self.save()?;
        Ok(true)
    }

    /// Compares the account `id` with the one recorded for `key`. Accounts
    /// are compared by node ID, so a renamed login still matches.
    #[must_use]
    pub fn account_matches(&self, key: &ConsentKey, id: &str) -> AccountCheck {
        match self.entry(key).and_then(|e| e.account.as_ref()) {
            None => AccountCheck::Unrecorded,
            Some(a) if a.id == id => AccountCheck::Matches,
            Some(a) => AccountCheck::Mismatch(a.clone()),
        }
    }

    /// Removes the consent for `key`. Returns whether one was stored.
    pub fn revoke(&mut self, key: &ConsentKey) -> Result<bool> {
        let before = self.entries.len();
        self.entries.retain(|e| &e.key != key);
        if self.entries.len() == before {
            return Ok(false);
        }
        self.save()?;
        Ok(true)
    }

    /// Removes every consent. Returns how many were stored.
    pub fn revoke_all(&mut self) -> Result<usize> {
        let removed = self.entries.len();
        self.entries.clear();
        if self.path.exists() {
            self.save()?;
        }
        Ok(removed)
    }

    /// Writes the file atomically with mode 0600 on Unix.
    fn save(&self) -> Result<()> {
        let file = ConsentFile {
            format: FILE_FORMAT,
            entries: self.entries.clone(),
        };
        let json = serde_json::to_vec_pretty(&file)
            .map_err(|e| AppError::Other(format!("cannot encode consent: {e}")))?;
        let write_error = |e: std::io::Error| {
            AppError::Other(format!("cannot write {}: {e}", self.path.display()))
        };
        if let Some(dir) = self.path.parent() {
            ghusage_storage::create_private_dir(dir)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        drop(std::fs::remove_file(&tmp));
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let mut out = options.open(&tmp).map_err(write_error)?;
        out.write_all(&json)
            .and_then(|()| out.sync_all())
            .map_err(write_error)?;
        drop(out);
        std::fs::rename(&tmp, &self.path).map_err(write_error)
    }
}

/// Why ghusage may contact GitHub for this run only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RunPermission {
    /// `--yes` was given.
    Yes,
    /// `GHUSAGE_ALLOW_SYNC=1` is set.
    AllowSyncEnv,
    /// ghusage runs in CI.
    Ci,
}

/// Why ghusage makes no request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NoNetworkReason {
    /// `--offline` was given.
    Offline,
    /// There is no current consent, no explicit permission and no terminal
    /// to ask on.
    NoConsent,
}

/// Whether ghusage may contact GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// Make no request.
    NoNetwork(NoNetworkReason),
    /// Allowed for this run only; nothing is stored.
    AllowedThisRun(RunPermission),
    /// Allowed by a consent stored under the current policy version.
    AllowedStored,
    /// Ask the user on the terminal.
    Ask,
}

/// Everything the consent decision depends on.
#[derive(Debug, Clone, Copy)]
pub struct Inputs<'a> {
    /// `--offline` was given.
    pub offline: bool,
    /// `--yes` was given.
    pub yes: bool,
    /// Value of `GHUSAGE_ALLOW_SYNC`.
    pub allow_sync_env: Option<&'a str>,
    /// Value of `CI`.
    pub ci_env: Option<&'a str>,
    /// Both stdin and stderr are terminals.
    pub interactive: bool,
    /// Consent stored for the current host and source.
    pub stored: Option<&'a ConsentEntry>,
    /// Current consent policy version.
    pub policy_version: u32,
}

/// Decides whether ghusage may contact GitHub. `--offline` wins over every
/// other input.
#[must_use]
pub fn decide(inputs: &Inputs<'_>) -> Decision {
    if inputs.offline {
        return Decision::NoNetwork(NoNetworkReason::Offline);
    }
    if inputs
        .stored
        .is_some_and(|e| e.policy_version == inputs.policy_version)
    {
        return Decision::AllowedStored;
    }
    if inputs.yes {
        return Decision::AllowedThisRun(RunPermission::Yes);
    }
    if inputs.allow_sync_env == Some("1") {
        return Decision::AllowedThisRun(RunPermission::AllowSyncEnv);
    }
    if ci_value_enabled(inputs.ci_env) {
        return Decision::AllowedThisRun(RunPermission::Ci);
    }
    if inputs.interactive {
        Decision::Ask
    } else {
        Decision::NoNetwork(NoNetworkReason::NoConsent)
    }
}

/// Whether ghusage runs in CI: `CI` is set to anything but empty, `false`
/// or `0` (GitHub Actions and most CI services set `CI=true`).
#[must_use]
pub fn in_ci() -> bool {
    ci_value_enabled(std::env::var("CI").ok().as_deref())
}

fn ci_value_enabled(value: Option<&str>) -> bool {
    value.is_some_and(|v| !(v.is_empty() || v == "0" || v.eq_ignore_ascii_case("false")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(api: &str, source: &TokenSource) -> ConsentKey {
        ConsentKey::new(api, source)
    }

    fn entry(policy_version: u32) -> ConsentEntry {
        ConsentEntry {
            key: key("https://api.github.com", &TokenSource::GhCli),
            policy_version,
            consented_at: Timestamp::UNIX_EPOCH,
            account: None,
        }
    }

    fn inputs(stored: Option<&ConsentEntry>) -> Inputs<'_> {
        Inputs {
            offline: false,
            yes: false,
            allow_sync_env: None,
            ci_env: None,
            interactive: false,
            stored,
            policy_version: POLICY_VERSION,
        }
    }

    #[test]
    fn offline_wins_over_everything() {
        let current = entry(POLICY_VERSION);
        let i = Inputs {
            offline: true,
            yes: true,
            allow_sync_env: Some("1"),
            ci_env: Some("true"),
            interactive: true,
            ..inputs(Some(&current))
        };
        assert_eq!(decide(&i), Decision::NoNetwork(NoNetworkReason::Offline));
        let i = Inputs {
            offline: true,
            yes: true,
            ..inputs(None)
        };
        assert_eq!(decide(&i), Decision::NoNetwork(NoNetworkReason::Offline));
    }

    #[test]
    fn current_stored_consent_allows() {
        let current = entry(POLICY_VERSION);
        assert_eq!(decide(&inputs(Some(&current))), Decision::AllowedStored);
        let i = Inputs {
            interactive: true,
            yes: true,
            ..inputs(Some(&current))
        };
        assert_eq!(decide(&i), Decision::AllowedStored);
    }

    #[test]
    fn explicit_permissions_allow_this_run() {
        let i = Inputs {
            yes: true,
            ..inputs(None)
        };
        assert_eq!(decide(&i), Decision::AllowedThisRun(RunPermission::Yes));
        let i = Inputs {
            allow_sync_env: Some("1"),
            ..inputs(None)
        };
        assert_eq!(
            decide(&i),
            Decision::AllowedThisRun(RunPermission::AllowSyncEnv)
        );
        let i = Inputs {
            ci_env: Some("true"),
            interactive: true,
            ..inputs(None)
        };
        assert_eq!(decide(&i), Decision::AllowedThisRun(RunPermission::Ci));
    }

    #[test]
    fn other_allow_sync_values_do_not_allow() {
        for value in ["", "0", "yes", "true", "2"] {
            let i = Inputs {
                allow_sync_env: Some(value),
                ..inputs(None)
            };
            assert_eq!(
                decide(&i),
                Decision::NoNetwork(NoNetworkReason::NoConsent),
                "{value:?}"
            );
        }
    }

    #[test]
    fn ci_values_follow_in_ci_parsing() {
        for value in ["true", "1", "yes", "TRUE"] {
            assert!(ci_value_enabled(Some(value)), "{value:?}");
        }
        for value in ["", "0", "false", "False"] {
            assert!(!ci_value_enabled(Some(value)), "{value:?}");
            let i = Inputs {
                ci_env: Some(value),
                ..inputs(None)
            };
            assert_eq!(decide(&i), Decision::NoNetwork(NoNetworkReason::NoConsent));
        }
        assert!(!ci_value_enabled(None));
    }

    #[test]
    fn without_consent_asks_only_on_a_terminal() {
        let i = Inputs {
            interactive: true,
            ..inputs(None)
        };
        assert_eq!(decide(&i), Decision::Ask);
        assert_eq!(
            decide(&inputs(None)),
            Decision::NoNetwork(NoNetworkReason::NoConsent)
        );
    }

    #[test]
    fn policy_version_bump_outdates_stored_consent() {
        let old = entry(POLICY_VERSION);
        let bumped = Inputs {
            policy_version: POLICY_VERSION + 1,
            ..inputs(Some(&old))
        };
        let i = Inputs {
            interactive: true,
            ..bumped
        };
        assert_eq!(decide(&i), Decision::Ask);
        assert_eq!(
            decide(&bumped),
            Decision::NoNetwork(NoNetworkReason::NoConsent)
        );
        let i = Inputs {
            yes: true,
            ..bumped
        };
        assert_eq!(decide(&i), Decision::AllowedThisRun(RunPermission::Yes));
    }

    #[test]
    fn consent_is_kept_per_host_and_source() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ConsentStore::load(dir.path());
        let gh = key("https://api.github.com/", &TokenSource::GhCli);
        store.record_consent(&gh, Timestamp::UNIX_EPOCH).unwrap();

        let store = ConsentStore::load(dir.path());
        assert!(store.warning().is_none());
        let found = store.entry(&key("https://api.github.com", &TokenSource::GhCli));
        assert_eq!(found.map(|e| e.policy_version), Some(POLICY_VERSION));
        for other in [
            key("https://api.github.com", &TokenSource::GhTokenEnv),
            key("https://api.github.com", &TokenSource::GithubTokenEnv),
            key(
                "https://api.github.com",
                &TokenSource::TokenFile(dir.path().join("token")),
            ),
            key("https://ghe.example.com/api/v3", &TokenSource::GhCli),
        ] {
            assert!(store.entry(&other).is_none(), "{other:?}");
        }
    }

    #[test]
    fn token_files_are_keyed_by_canonical_path() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("a"), "x").unwrap();
        std::fs::write(dir.path().join("b"), "x").unwrap();
        std::fs::create_dir(dir.path().join("sub")).unwrap();
        let api = "https://api.github.com";
        let a = key(api, &TokenSource::TokenFile(dir.path().join("a")));
        let a_again = key(
            api,
            &TokenSource::TokenFile(dir.path().join("sub").join("..").join("a")),
        );
        let b = key(api, &TokenSource::TokenFile(dir.path().join("b")));
        assert_eq!(a, a_again);
        assert_ne!(a, b);
    }

    #[test]
    fn accounts_are_recorded_and_compared_by_id() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ConsentStore::load(dir.path());
        let k = key("https://api.github.com", &TokenSource::GhCli);
        assert!(!store.record_account(&k, "octocat", "U_1").unwrap());
        assert_eq!(store.account_matches(&k, "U_1"), AccountCheck::Unrecorded);

        store.record_consent(&k, Timestamp::UNIX_EPOCH).unwrap();
        assert_eq!(store.account_matches(&k, "U_1"), AccountCheck::Unrecorded);
        assert!(store.record_account(&k, "octocat", "U_1").unwrap());

        let mut store = ConsentStore::load(dir.path());
        assert_eq!(store.account_matches(&k, "U_1"), AccountCheck::Matches);
        assert_eq!(
            store.account_matches(&k, "U_2"),
            AccountCheck::Mismatch(Account {
                login: "octocat".into(),
                id: "U_1".into(),
            })
        );

        store.record_consent(&k, Timestamp::UNIX_EPOCH).unwrap();
        assert_eq!(store.account_matches(&k, "U_2"), AccountCheck::Unrecorded);
    }

    #[test]
    fn revoke_removes_one_or_all() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ConsentStore::load(dir.path());
        assert_eq!(store.revoke_all().unwrap(), 0);
        assert!(!store.path().exists());

        let gh = key("https://api.github.com", &TokenSource::GhCli);
        let env = key("https://api.github.com", &TokenSource::GhTokenEnv);
        store.record_consent(&gh, Timestamp::UNIX_EPOCH).unwrap();
        store.record_consent(&env, Timestamp::UNIX_EPOCH).unwrap();

        assert!(store.revoke(&gh).unwrap());
        assert!(!store.revoke(&gh).unwrap());
        let reloaded = ConsentStore::load(dir.path());
        assert!(reloaded.entry(&gh).is_none());
        assert!(reloaded.entry(&env).is_some());

        assert_eq!(store.revoke_all().unwrap(), 1);
        assert_eq!(ConsentStore::load(dir.path()).entries(), &[]);
    }

    #[test]
    fn corrupt_file_is_no_consent_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(FILE_NAME), "{not json").unwrap();
        let mut store = ConsentStore::load(dir.path());
        assert_eq!(store.entries(), &[]);
        assert!(store.warning().is_some_and(|w| w.contains("corrupt")));

        let k = key("https://api.github.com", &TokenSource::GhCli);
        store.record_consent(&k, Timestamp::UNIX_EPOCH).unwrap();
        let store = ConsentStore::load(dir.path());
        assert!(store.warning().is_none());
        assert!(store.entry(&k).is_some());
    }

    #[test]
    fn unknown_or_missing_format_is_no_consent_with_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let entries = r#"[{"api_base":"https://api.github.com","source":"gh","policy_version":1,"consented_at":"2024-01-01T00:00:00Z","account":null}]"#;
        let k = key("https://api.github.com", &TokenSource::GhCli);
        for (text, warning) in [
            (format!(r#"{{"format":2,"entries":{entries}}}"#), "format 2"),
            (format!(r#"{{"entries":{entries}}}"#), "corrupt"),
        ] {
            std::fs::write(dir.path().join(FILE_NAME), text).unwrap();
            let store = ConsentStore::load(dir.path());
            assert!(store.entry(&k).is_none());
            assert!(store.warning().is_some_and(|w| w.contains(warning)));
        }
        std::fs::write(
            dir.path().join(FILE_NAME),
            format!(r#"{{"format":1,"entries":{entries}}}"#),
        )
        .unwrap();
        let store = ConsentStore::load(dir.path());
        assert!(store.warning().is_none());
        assert!(store.entry(&k).is_some());
    }

    #[test]
    fn missing_file_is_no_consent_without_a_warning() {
        let dir = tempfile::tempdir().unwrap();
        let store = ConsentStore::load(&dir.path().join("missing"));
        assert_eq!(store.entries(), &[]);
        assert!(store.warning().is_none());
    }

    #[test]
    fn file_holds_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let token_file = dir.path().join("token");
        std::fs::write(&token_file, "ghp_secretvalue").unwrap();
        let mut store = ConsentStore::load(dir.path());
        for source in [
            TokenSource::TokenFile(token_file),
            TokenSource::GhTokenEnv,
            TokenSource::GithubTokenEnv,
            TokenSource::GhCli,
        ] {
            let k = key("https://api.github.com", &source);
            store.record_consent(&k, Timestamp::UNIX_EPOCH).unwrap();
            store.record_account(&k, "octocat", "U_1").unwrap();
        }
        let text = std::fs::read_to_string(store.path()).unwrap();
        assert!(!text.contains("ghp_secretvalue"));
        assert!(!text.to_lowercase().contains("\"token\""));
    }

    #[cfg(unix)]
    #[test]
    fn file_is_readable_only_by_the_user() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(FILE_NAME);
        std::fs::write(&path, "{}").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let mut store = ConsentStore::load(dir.path());
        let k = key("https://api.github.com", &TokenSource::GhCli);
        store.record_consent(&k, Timestamp::UNIX_EPOCH).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
}
