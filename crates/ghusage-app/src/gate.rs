//! Decides, before any request, whether a run may contact GitHub, and asks
//! the user when it has to.

use std::fmt::Write as _;
use std::io::{BufRead, Write};
use std::path::PathBuf;

use ghusage_core::sanitize::sanitize_line;
use ghusage_github::{Credentials, Viewer};
use jiff::Timestamp;

use crate::consent::{
    self, Account, AccountCheck, ConsentKey, ConsentStore, Decision, Inputs, NoNetworkReason,
    POLICY_VERSION,
};
use crate::error::{AppError, Result};
use crate::paths;
use crate::session::SessionConfig;

/// Whether this run may contact GitHub.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    /// Requests may be sent.
    Granted,
    /// No request may be sent.
    Denied(NoNetworkReason),
}

/// A stored consent whose account the first `GET /user` confirms.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredConsent {
    /// Data directory holding the consent file.
    pub data_dir: PathBuf,
    /// Host and source of the consent.
    pub key: ConsentKey,
}

impl StoredConsent {
    /// The account recorded with the consent, if any.
    #[must_use]
    pub fn account(&self) -> Option<Account> {
        ConsentStore::load(&self.data_dir)
            .entry(&self.key)
            .and_then(|e| e.account.clone())
    }

    /// Records `viewer` as the consent's account when none is recorded yet.
    /// Fails with [`AppError::AccountChanged`] when another account is, and
    /// with [`AppError::NoConsent`] when the account cannot be recorded,
    /// because a later account change would then go unnoticed.
    pub fn confirm(&self, viewer: &Viewer) -> Result<()> {
        let mut store = ConsentStore::load(&self.data_dir);
        match store.account_matches(&self.key, &viewer.id) {
            AccountCheck::Matches => Ok(()),
            AccountCheck::Unrecorded => {
                let reason = match store.record_account(&self.key, &viewer.login, &viewer.id) {
                    Ok(true) => return Ok(()),
                    Ok(false) => "the consent was revoked".to_string(),
                    Err(e) => e.to_string(),
                };
                Err(AppError::NoConsent(format!(
                    "ghusage checked the GitHub account with one request and stopped before \
                    syncing, because it could not record the account of the consent: {}",
                    sanitize_line(&reason)
                )))
            }
            AccountCheck::Mismatch(previous) => Err(AppError::AccountChanged {
                consented: previous.login,
                current: viewer.login.clone(),
            }),
        }
    }
}

/// What the user is asked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    /// REST API base URL.
    pub api_base: String,
    /// Description of the credential source.
    pub source: String,
    /// Set when the token belongs to another account than the one consent
    /// was given for.
    pub account_change: Option<AccountChange>,
}

/// The account consent was given for, and the one the token belongs to now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountChange {
    /// Login recorded with the consent.
    pub consented: String,
    /// Login the token belongs to now.
    pub current: String,
}

impl Notice {
    /// The notice as shown on the terminal, ending with the question.
    #[must_use]
    pub fn text(&self) -> String {
        let mut text = match &self.account_change {
            None => "GitHub API usage notice\n\n\
                ghusage needs to fetch your GitHub activity to generate this report. The initial \
                sync may consume a significant portion of your GitHub API rate limit, depending \
                on your activity. This may temporarily affect other tools sharing your GitHub API \
                quota.\n"
                .to_string(),
            Some(change) => format!(
                "GitHub account changed\n\n\
                Consent to use the GitHub API was given for {}, but the token now belongs to {}.\n",
                sanitize_line(&change.consented),
                sanitize_line(&change.current)
            ),
        };
        let _ = write!(
            text,
            "\n  API: {}\n  Credentials: {}\n\n\
            Your answer is remembered for this API and credential source; \
            `ghusage consent revoke` withdraws it.\n\n\
            Allow automatic GitHub API synchronization? [y/N] ",
            sanitize_line(&self.api_base),
            sanitize_line(&self.source)
        );
        text
    }
}

/// Asks the user whether ghusage may contact GitHub.
pub trait Prompt {
    /// Shows `notice` and returns whether the user allowed it.
    fn confirm(&mut self, notice: &Notice) -> bool;
}

impl<F: FnMut(&Notice) -> bool> Prompt for F {
    fn confirm(&mut self, notice: &Notice) -> bool {
        self(notice)
    }
}

/// Writes the notice to `out` and reads one answer from `input`. Only `y`
/// and `yes` allow; Enter, end of input, a read error and anything else
/// refuse.
pub fn ask(notice: &Notice, out: &mut dyn Write, input: &mut dyn BufRead) -> bool {
    if out
        .write_all(notice.text().as_bytes())
        .and_then(|()| out.flush())
        .is_err()
    {
        return false;
    }
    let mut answer = String::new();
    let allowed = match input.read_line(&mut answer) {
        Ok(0) | Err(_) => false,
        Ok(_) => matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes"),
    };
    if !answer.ends_with('\n') {
        // End of input leaves the cursor after the question.
        drop(writeln!(out));
    }
    allowed
}

/// What the decision depends on besides the stored consent.
#[derive(Clone, Copy)]
pub struct RunContext<'a> {
    /// `--yes` was given.
    pub yes: bool,
    /// Both stdin and stderr are terminals.
    pub interactive: bool,
    /// Reads an environment variable.
    pub env: &'a dyn Fn(&str) -> Option<String>,
}

impl std::fmt::Debug for RunContext<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RunContext")
            .field("yes", &self.yes)
            .field("interactive", &self.interactive)
            .finish_non_exhaustive()
    }
}

/// Decides whether this run may contact GitHub, asking through `prompt`
/// when it has to.
///
/// Answering yes stores the consent. On [`Access::Granted`],
/// `cfg` is updated so its sessions may send requests. `--offline` is
/// decided before credentials are resolved, so `gh` is not run either.
pub fn authorize(
    cfg: &mut SessionConfig,
    ctx: &RunContext<'_>,
    prompt: &mut dyn Prompt,
    now: Timestamp,
) -> Result<Access> {
    cfg.client.allow_requests = false;
    cfg.consent = None;
    if cfg.offline {
        return Ok(Access::Denied(NoNetworkReason::Offline));
    }
    let creds = resolve_credentials(cfg, ctx.env)?;
    let key = ConsentKey::new(&cfg.client.api_base, &creds.source);
    let data_dir = consent_dir(cfg)?;
    let mut store = ConsentStore::load(&data_dir);
    let allow_sync = (ctx.env)(consent::ALLOW_SYNC_ENV);
    let ci = (ctx.env)("CI");
    let inputs = Inputs {
        offline: false,
        yes: ctx.yes,
        allow_sync_env: allow_sync.as_deref(),
        ci_env: ci.as_deref(),
        interactive: ctx.interactive,
        stored: store.entry(&key),
        policy_version: POLICY_VERSION,
    };
    let run_permission = matches!(
        consent::decide(&Inputs {
            stored: None,
            interactive: false,
            ..inputs
        }),
        Decision::AllowedThisRun(_)
    );
    let check_account = match consent::decide(&inputs) {
        Decision::NoNetwork(reason) => return Ok(Access::Denied(reason)),
        Decision::AllowedThisRun(_) => false,
        // An explicit permission also allows a run whose account changed.
        Decision::AllowedStored => !run_permission,
        Decision::Ask => {
            let notice = Notice {
                api_base: key.api_base.clone(),
                source: creds.source.describe(),
                account_change: None,
            };
            if !prompt.confirm(&notice) {
                return Ok(Access::Denied(NoNetworkReason::NoConsent));
            }
            store.record_consent(&key, now)?;
            true
        }
    };
    cfg.credentials = Some(creds);
    cfg.client.allow_requests = true;
    cfg.consent = check_account.then_some(StoredConsent { data_dir, key });
    Ok(Access::Granted)
}

/// Asks again after [`AppError::AccountChanged`].
///
/// Answering yes replaces
/// the stored consent, and the next `GET /user` records the new account.
/// Without a terminal, or when the user refuses, nothing more is sent.
pub fn reconfirm(
    cfg: &mut SessionConfig,
    change: AccountChange,
    interactive: bool,
    prompt: &mut dyn Prompt,
    now: Timestamp,
) -> Result<Access> {
    let Some(stored) = cfg.consent.clone() else {
        return Ok(Access::Granted);
    };
    let notice = Notice {
        api_base: stored.key.api_base.clone(),
        source: cfg
            .credentials
            .as_ref()
            .map_or_else(|| stored.key.source.clone(), |c| c.source.describe()),
        account_change: Some(change),
    };
    if !interactive || !prompt.confirm(&notice) {
        cfg.client.allow_requests = false;
        cfg.consent = None;
        return Ok(Access::Denied(NoNetworkReason::NoConsent));
    }
    ConsentStore::load(&stored.data_dir).record_consent(&stored.key, now)?;
    Ok(Access::Granted)
}

/// The consents stored in the data directory of `cfg`.
pub fn consent_store(cfg: &SessionConfig) -> Result<ConsentStore> {
    Ok(ConsentStore::load(&consent_dir(cfg)?))
}

/// The consent key of the API host and credential source `cfg` uses.
pub fn current_key(cfg: &SessionConfig) -> Result<ConsentKey> {
    let creds = resolve_credentials(cfg, &|k| std::env::var(k).ok())?;
    Ok(ConsentKey::new(&cfg.client.api_base, &creds.source))
}

/// Explains that GitHub was not contacted and how to allow it; `what`
/// follows the explanation, e.g. "; showing cached data".
#[must_use]
pub fn not_contacted(what: &str) -> String {
    Withheld::NoConsent.message(what)
}

/// Why a run shows the cache instead of syncing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Withheld {
    /// There is no consent to use the GitHub API.
    NoConsent,
    /// `GET /user` showed another account, and the user did not allow it.
    AccountRefused(AccountChange),
}

impl Withheld {
    /// Explains what happened and how to allow syncing; `what` follows the
    /// explanation, e.g. "; showing cached data".
    #[must_use]
    pub fn message(&self, what: &str) -> String {
        let allow = format!(
            "run ghusage once in a terminal and answer the prompt, pass --yes, or set {}=1",
            consent::ALLOW_SYNC_ENV
        );
        match self {
            Self::NoConsent => format!(
                "GitHub was not contacted because ghusage has no consent to use the GitHub API\
                {what}. To allow it, {allow}"
            ),
            Self::AccountRefused(change) => format!(
                "ghusage checked the GitHub account with one request and stopped before syncing: \
                the token now belongs to {}, but consent to use the GitHub API was given for {}\
                {what}. To allow this account, {allow}",
                sanitize_line(&change.current),
                sanitize_line(&change.consented)
            ),
        }
    }
}

fn resolve_credentials(
    cfg: &SessionConfig,
    env: &dyn Fn(&str) -> Option<String>,
) -> Result<Credentials> {
    if let Some(creds) = &cfg.credentials {
        return Ok(creds.clone());
    }
    Ok(ghusage_github::resolve_credentials(
        cfg.token_file.as_deref(),
        env,
        &ghusage_github::gh_cli_token,
    )?)
}

fn consent_dir(cfg: &SessionConfig) -> Result<PathBuf> {
    paths::data_dir(cfg.data_dir.clone())
        .ok_or_else(|| AppError::Other("cannot determine a data directory; use --data-dir".into()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ghusage_github::{Secret, TokenSource};

    const NOW: Timestamp = Timestamp::UNIX_EPOCH;

    fn config(dir: &std::path::Path) -> SessionConfig {
        SessionConfig {
            data_dir: Some(dir.to_path_buf()),
            ..SessionConfig::default()
        }
    }

    fn env(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<String> {
        move |k| {
            vars.iter()
                .find(|(name, _)| *name == k)
                .map(|(_, v)| (*v).to_string())
        }
    }

    fn context(
        env: &dyn Fn(&str) -> Option<String>,
        yes: bool,
        interactive: bool,
    ) -> RunContext<'_> {
        RunContext {
            yes,
            interactive,
            env,
        }
    }

    fn refuse(_: &Notice) -> bool {
        panic!("must not ask")
    }

    fn viewer(login: &str, id: &str) -> Viewer {
        Viewer {
            id: id.into(),
            login: login.into(),
            scopes: None,
        }
    }

    #[test]
    fn answers_allow_only_yes() {
        let notice = Notice {
            api_base: "https://api.github.com".into(),
            source: "GH_TOKEN".into(),
            account_change: None,
        };
        for (input, allowed) in [
            ("y\n", true),
            ("YES\n", true),
            (" yes \r\n", true),
            ("n\n", false),
            ("\n", false),
            ("", false),
            ("yep\n", false),
        ] {
            let mut out = Vec::new();
            let got = ask(&notice, &mut out, &mut input.as_bytes());
            assert_eq!(got, allowed, "{input:?}");
            let shown = String::from_utf8(out).unwrap();
            assert!(shown.contains("GitHub API usage notice"), "{shown}");
            assert!(shown.contains("https://api.github.com"), "{shown}");
            assert!(shown.contains("GH_TOKEN"), "{shown}");
            assert!(shown.contains("[y/N]"), "{shown}");
        }
    }

    #[test]
    fn notice_sanitizes_logins() {
        let notice = Notice {
            api_base: "https://api.github.com".into(),
            source: "gh auth token".into(),
            account_change: Some(AccountChange {
                consented: "me".into(),
                current: "evil\u{1b}[2J".into(),
            }),
        };
        let text = notice.text();
        assert!(text.contains("given for me"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");
    }

    #[test]
    fn a_refused_account_says_that_github_was_asked_once() {
        let refused = Withheld::AccountRefused(AccountChange {
            consented: "me".into(),
            current: "evil\u{1b}[2J".into(),
        });
        let text = refused.message("; showing cached data");
        assert!(text.contains("one request"), "{text}");
        assert!(text.contains("stopped before syncing"), "{text}");
        assert!(
            text.contains("given for me; showing cached data."),
            "{text}"
        );
        assert!(!text.contains("not contacted"), "{text}");
        assert!(!text.contains('\u{1b}'), "{text}");

        let text = Withheld::NoConsent.message("; showing cached data");
        assert!(text.contains("GitHub was not contacted"), "{text}");
        assert!(text.contains("GitHub API; showing cached data."), "{text}");
    }

    #[test]
    fn offline_decides_before_credentials() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = SessionConfig {
            offline: true,
            token_file: Some(dir.path().join("missing")),
            ..config(dir.path())
        };
        let env = env(&[("GHUSAGE_ALLOW_SYNC", "1")]);
        let access = authorize(&mut cfg, &context(&env, true, true), &mut refuse, NOW).unwrap();
        assert_eq!(access, Access::Denied(NoNetworkReason::Offline));
        assert!(!cfg.client.allow_requests);
    }

    #[test]
    fn without_a_terminal_or_permission_nothing_is_allowed() {
        let dir = tempfile::tempdir().unwrap();
        let mut cfg = config(dir.path());
        let env = env(&[("GH_TOKEN", "t"), ("CI", "false")]);
        let access = authorize(&mut cfg, &context(&env, false, false), &mut refuse, NOW).unwrap();
        assert_eq!(access, Access::Denied(NoNetworkReason::NoConsent));
        assert!(!cfg.client.allow_requests);
    }

    #[test]
    fn explicit_permissions_allow_without_storing() {
        let dir = tempfile::tempdir().unwrap();
        for (vars, yes) in [
            (&[("GH_TOKEN", "t")][..], true),
            (&[("GH_TOKEN", "t"), ("GHUSAGE_ALLOW_SYNC", "1")][..], false),
            (&[("GH_TOKEN", "t"), ("CI", "true")][..], false),
        ] {
            let mut cfg = config(dir.path());
            let env = |k: &str| {
                vars.iter()
                    .find(|(name, _)| *name == k)
                    .map(|(_, v)| (*v).to_string())
            };
            let access = authorize(&mut cfg, &context(&env, yes, false), &mut refuse, NOW).unwrap();
            assert_eq!(access, Access::Granted);
            assert!(cfg.client.allow_requests);
            assert!(cfg.consent.is_none());
        }
        assert_eq!(ConsentStore::load(dir.path()).entries(), &[]);
    }

    #[test]
    fn answering_yes_stores_consent_that_is_reused() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(&[("GH_TOKEN", "t")]);
        let mut asked = Vec::new();
        let mut cfg = config(dir.path());
        let access = authorize(
            &mut cfg,
            &context(&env, false, true),
            &mut |n: &Notice| {
                asked.push(n.clone());
                true
            },
            NOW,
        )
        .unwrap();
        assert_eq!(access, Access::Granted);
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].source, "GH_TOKEN");
        assert!(cfg.consent.is_some());

        // Stored consent is used without asking, also without a terminal.
        let mut cfg = config(dir.path());
        let access = authorize(&mut cfg, &context(&env, false, false), &mut refuse, NOW).unwrap();
        assert_eq!(access, Access::Granted);
        assert!(cfg.consent.is_some());
    }

    #[test]
    fn refusing_stores_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(&[("GH_TOKEN", "t")]);
        let mut cfg = config(dir.path());
        let access = authorize(
            &mut cfg,
            &context(&env, false, true),
            &mut |_: &Notice| false,
            NOW,
        )
        .unwrap();
        assert_eq!(access, Access::Denied(NoNetworkReason::NoConsent));
        assert_eq!(ConsentStore::load(dir.path()).entries(), &[]);
    }

    #[test]
    fn consent_does_not_carry_over_to_another_source_or_host() {
        let dir = tempfile::tempdir().unwrap();
        let mut store = ConsentStore::load(dir.path());
        store
            .record_consent(
                &ConsentKey::new("https://api.github.com", &TokenSource::GhTokenEnv),
                NOW,
            )
            .unwrap();
        let env = env(&[("GITHUB_TOKEN", "t")]);
        let mut cfg = config(dir.path());
        let access = authorize(&mut cfg, &context(&env, false, false), &mut refuse, NOW).unwrap();
        assert_eq!(access, Access::Denied(NoNetworkReason::NoConsent));

        let env = |k: &str| (k == "GH_TOKEN").then(|| "t".to_string());
        let mut cfg = config(dir.path());
        cfg.client.api_base = "https://ghe.example.com/api/v3".into();
        let access = authorize(&mut cfg, &context(&env, false, false), &mut refuse, NOW).unwrap();
        assert_eq!(access, Access::Denied(NoNetworkReason::NoConsent));
    }

    #[test]
    fn an_account_that_cannot_be_recorded_stops_the_run() {
        let dir = tempfile::tempdir().unwrap();
        let key = ConsentKey::new("https://api.github.com", &TokenSource::GhTokenEnv);
        ConsentStore::load(dir.path())
            .record_consent(&key, NOW)
            .unwrap();
        let stored = StoredConsent {
            data_dir: dir.path().to_path_buf(),
            key,
        };
        // A directory where the file is written first makes saving fail.
        let blocker = dir.path().join("consent.json.tmp");
        std::fs::create_dir(&blocker).unwrap();
        std::fs::write(blocker.join("keep"), b"").unwrap();
        let err = stored.confirm(&viewer("me", "U_me")).unwrap_err();
        assert!(matches!(&err, AppError::NoConsent(m) if m.contains("could not record")));
        assert_eq!(err.exit_code(), crate::exit::NO_CONSENT);
        assert!(stored.account().is_none());

        std::fs::remove_dir_all(&blocker).unwrap();
        ConsentStore::load(dir.path()).revoke(&stored.key).unwrap();
        let err = stored.confirm(&viewer("me", "U_me")).unwrap_err();
        assert!(matches!(&err, AppError::NoConsent(m) if m.contains("revoked")));
    }

    #[test]
    fn accounts_are_recorded_and_a_change_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let key = ConsentKey::new("https://api.github.com", &TokenSource::GhTokenEnv);
        ConsentStore::load(dir.path())
            .record_consent(&key, NOW)
            .unwrap();
        let stored = StoredConsent {
            data_dir: dir.path().to_path_buf(),
            key,
        };
        stored.confirm(&viewer("me", "U_me")).unwrap();
        assert_eq!(stored.account().unwrap().login, "me");
        stored.confirm(&viewer("me-renamed", "U_me")).unwrap();
        let err = stored.confirm(&viewer("other", "U_other")).unwrap_err();
        assert!(
            matches!(&err, AppError::AccountChanged { consented, current }
            if consented == "me" && current == "other")
        );

        let change = AccountChange {
            consented: "me".into(),
            current: "other".into(),
        };
        let mut cfg = SessionConfig {
            credentials: Some(Credentials {
                token: Secret::new("t"),
                source: TokenSource::GhTokenEnv,
            }),
            consent: Some(stored.clone()),
            ..config(dir.path())
        };
        cfg.client.allow_requests = true;
        let access = reconfirm(&mut cfg, change.clone(), false, &mut refuse, NOW).unwrap();
        assert_eq!(access, Access::Denied(NoNetworkReason::NoConsent));
        assert!(!cfg.client.allow_requests);
        assert_eq!(stored.account().unwrap().login, "me");

        cfg.consent = Some(stored.clone());
        cfg.client.allow_requests = true;
        let access = reconfirm(
            &mut cfg,
            change.clone(),
            true,
            &mut |n: &Notice| {
                assert_eq!(n.account_change.as_ref(), Some(&change));
                true
            },
            NOW,
        )
        .unwrap();
        assert_eq!(access, Access::Granted);
        assert_eq!(stored.account(), None);
        stored.confirm(&viewer("other", "U_other")).unwrap();
        assert_eq!(stored.account().unwrap().login, "other");
    }

    #[test]
    fn explicit_permission_skips_the_account_check() {
        let dir = tempfile::tempdir().unwrap();
        let key = ConsentKey::new("https://api.github.com", &TokenSource::GhTokenEnv);
        let mut store = ConsentStore::load(dir.path());
        store.record_consent(&key, NOW).unwrap();
        store.record_account(&key, "me", "U_me").unwrap();
        let env = env(&[("GH_TOKEN", "t")]);
        let mut cfg = config(dir.path());
        let access = authorize(&mut cfg, &context(&env, true, false), &mut refuse, NOW).unwrap();
        assert_eq!(access, Access::Granted);
        assert!(cfg.consent.is_none());
    }

    #[test]
    fn revoked_consent_asks_again() {
        let dir = tempfile::tempdir().unwrap();
        let env = env(&[("GH_TOKEN", "t")]);
        let mut cfg = config(dir.path());
        authorize(
            &mut cfg,
            &context(&env, false, true),
            &mut |_: &Notice| true,
            NOW,
        )
        .unwrap();
        let key = ConsentKey::new("https://api.github.com", &TokenSource::GhTokenEnv);
        assert!(ConsentStore::load(dir.path()).revoke(&key).unwrap());
        let mut asked = 0;
        let mut cfg = config(dir.path());
        authorize(
            &mut cfg,
            &context(&env, false, true),
            &mut |_: &Notice| {
                asked += 1;
                false
            },
            NOW,
        )
        .unwrap();
        assert_eq!(asked, 1);
    }
}
