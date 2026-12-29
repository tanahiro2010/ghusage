use crate::commands::open_cache::open;
use crate::error::{AppError, Result};
use crate::gate::AccountChange;
use crate::session::{SessionConfig, session_credentials};
use ghusage_core::sanitize::sanitize_line;
use ghusage_core::time::Zone;
use ghusage_github::GitHubClient;

/// Outcome of one diagnostic check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
pub enum DoctorState {
    /// Check completed successfully.
    Passed,
    /// Check found a problem.
    Failed,
    /// Check was skipped by configuration.
    Skipped,
}

/// One diagnostic result and its display message.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DoctorCheck {
    /// Check outcome.
    pub state: DoctorState,
    /// Human-readable diagnostic result.
    pub message: String,
}

/// Full diagnostic result for the cache and GitHub connection.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct DoctorReport {
    /// Whether no diagnostic failed.
    pub ok: bool,
    /// Suggested process exit code.
    pub exit_code: i32,
    /// Individual diagnostic results.
    pub checks: Vec<DoctorCheck>,
    /// Set when the token belongs to another account than the stored
    /// consent.
    #[serde(skip)]
    pub account_change: Option<AccountChange>,
}

/// Runs [`doctor`] like other commands confirm an account: when the token
/// belongs to another account than the stored consent, `ask_again` decides
/// whether to run it again for the new account.
pub async fn doctor_reconfirming(
    cfg: &mut SessionConfig,
    zone: Zone,
    ask_again: &mut dyn FnMut(&mut SessionConfig, AccountChange) -> Result<bool>,
) -> Result<DoctorReport> {
    loop {
        let report = doctor(cfg, zone.clone()).await?;
        match &report.account_change {
            Some(change) if ask_again(cfg, change.clone())? => {}
            _ => return Ok(report),
        }
    }
}

/// Checks cache integrity, credentials, authentication, and rate limits.
pub async fn doctor(cfg: &SessionConfig, zone: Zone) -> Result<DoctorReport> {
    let mut checks = Vec::new();
    let mut account_change = None;
    match open(cfg) {
        Ok(cache) => {
            let path = cache.data_dir.as_ref().map_or_else(
                || "(in memory)".into(),
                |dir| crate::paths::db_path(dir).display().to_string(),
            );
            checks.push(DoctorCheck {
                state: DoctorState::Passed,
                message: format!("cache opened: {path}"),
            });
            match cache.store.integrity_check() {
                Ok(problems) if problems.is_empty() => checks.push(DoctorCheck {
                    state: DoctorState::Passed,
                    message: "cache integrity: ok".into(),
                }),
                Ok(problems) => checks.push(DoctorCheck {
                    state: DoctorState::Failed,
                    message: format!("cache integrity problems: {}", problems.join("; ")),
                }),
                Err(error) => checks.push(DoctorCheck {
                    state: DoctorState::Failed,
                    message: format!("cache integrity check failed: {error}"),
                }),
            }
            if let Ok(Some(login)) = cache.store.meta(crate::sync::META_VIEWER_LOGIN)
                && let Ok(Some(run)) = cache.store.last_sync_run(&login)
            {
                checks.push(DoctorCheck {
                    state: if run.status == "failed" {
                        DoctorState::Failed
                    } else {
                        DoctorState::Passed
                    },
                    message: format!(
                        "last sync: {} ({})",
                        run.finished_at.map_or_else(
                            || "not finished".into(),
                            |time| zone.format(time, "%Y-%m-%d %H:%M")
                        ),
                        run.status
                    ),
                });
            }
        }
        Err(error) => checks.push(DoctorCheck {
            state: DoctorState::Failed,
            message: format!("cache: {error}"),
        }),
    }
    if cfg.offline {
        checks.push(DoctorCheck {
            state: DoctorState::Skipped,
            message: "offline: GitHub checks skipped".into(),
        });
    } else {
        match session_credentials(cfg) {
            Ok(credentials) if !cfg.client.allow_requests => {
                checks.push(DoctorCheck {
                    state: DoctorState::Passed,
                    message: format!("credentials found: {}", credentials.source.describe()),
                });
                checks.push(DoctorCheck {
                    state: DoctorState::Skipped,
                    message: format!("GitHub checks skipped: {}", crate::gate::not_contacted("")),
                });
            }
            Ok(credentials) => {
                checks.push(DoctorCheck {
                    state: DoctorState::Passed,
                    message: format!("credentials found: {}", credentials.source.describe()),
                });
                match GitHubClient::new(Some(credentials), cfg.client.clone()) {
                    Ok(client) => {
                        let confirmed = match client.viewer().await {
                            Ok(viewer) => {
                                match cfg.consent.as_ref().map_or(Ok(()), |c| c.confirm(&viewer)) {
                                    Ok(()) => {
                                        checks.push(DoctorCheck {
                                            state: DoctorState::Passed,
                                            message: format!(
                                                "authenticated as {}",
                                                sanitize_line(&viewer.login)
                                            ),
                                        });
                                        true
                                    }
                                    Err(error) => {
                                        if let AppError::AccountChanged { consented, current } =
                                            &error
                                        {
                                            account_change = Some(AccountChange {
                                                consented: consented.clone(),
                                                current: current.clone(),
                                            });
                                        }
                                        checks.push(DoctorCheck {
                                        state: DoctorState::Failed,
                                        message: format!(
                                            "{}; run ghusage in a terminal to confirm the account",
                                            sanitize_line(&error.to_string())
                                        ),
                                    });
                                        false
                                    }
                                }
                            }
                            Err(error) => {
                                checks.push(DoctorCheck {
                                    state: DoctorState::Failed,
                                    message: format!("authentication: {error}"),
                                });
                                true
                            }
                        };
                        // Nothing more is sent for an account without consent.
                        let rate = if confirmed {
                            Some(client.rate_limit().await)
                        } else {
                            None
                        };
                        match rate {
                            None => {}
                            Some(Ok(rate)) => checks.push(DoctorCheck {
                                state: if rate.core_remaining > 0 {
                                    DoctorState::Passed
                                } else {
                                    DoctorState::Failed
                                },
                                message: format!(
                                    "rate limit: core {}/{}, search {}/{}, graphql {}/{} ({})",
                                    rate.core_remaining,
                                    rate.core_limit,
                                    rate.search_remaining,
                                    rate.search_limit,
                                    rate.graphql_remaining,
                                    rate.graphql_limit,
                                    rate.graphql_source.describe()
                                ),
                            }),
                            Some(Err(error)) => checks.push(DoctorCheck {
                                state: DoctorState::Failed,
                                message: format!("rate limit: {error}"),
                            }),
                        }
                    }
                    Err(error) => checks.push(DoctorCheck {
                        state: DoctorState::Failed,
                        message: format!("client: {error}"),
                    }),
                }
            }
            Err(error) => checks.push(DoctorCheck {
                state: DoctorState::Failed,
                message: format!("credentials: {error}"),
            }),
        }
    }
    let ok = checks
        .iter()
        .all(|check| check.state != DoctorState::Failed);
    Ok(DoctorReport {
        ok,
        exit_code: i32::from(!ok),
        checks,
        account_change,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consent::{ConsentKey, ConsentStore};
    use crate::gate::{self, Notice, StoredConsent};
    use ghusage_github::{Credentials, Secret, TokenSource};
    use jiff::Timestamp;
    use wiremock::matchers::path;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    const NOW: Timestamp = Timestamp::constant(1_735_689_600, 0);

    async fn setup(dir: &std::path::Path) -> (MockServer, SessionConfig, StoredConsent) {
        let server = MockServer::start().await;
        Mock::given(path("/user"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(serde_json::json!({ "login": "other", "node_id": "U_other" })),
            )
            .mount(&server)
            .await;
        let mut cfg = SessionConfig {
            data_dir: Some(dir.to_path_buf()),
            credentials: Some(Credentials {
                token: Secret::new("t"),
                source: TokenSource::GhTokenEnv,
            }),
            ..SessionConfig::default()
        };
        cfg.client.api_base = server.uri();
        cfg.client.allow_requests = true;
        cfg.client.max_attempts = 1;
        let key = ConsentKey::new(&cfg.client.api_base, &TokenSource::GhTokenEnv);
        let mut store = ConsentStore::load(dir);
        store.record_consent(&key, NOW).unwrap();
        store.record_account(&key, "me", "U_me").unwrap();
        let stored = StoredConsent {
            data_dir: dir.to_path_buf(),
            key,
        };
        cfg.consent = Some(stored.clone());
        (server, cfg, stored)
    }

    async fn rate_limit_requests(server: &MockServer) -> usize {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .filter(|r| r.url.path() == "/rate_limit")
            .count()
    }

    #[tokio::test]
    async fn another_account_asks_again_like_other_commands() {
        let dir = tempfile::tempdir().unwrap();
        let (server, mut cfg, stored) = setup(dir.path()).await;
        let mut asked = Vec::new();
        let mut ask_again = |cfg: &mut SessionConfig, change: AccountChange| {
            asked.push(change.clone());
            let mut allow = |_: &Notice| true;
            let access = gate::reconfirm(cfg, change, true, &mut allow, NOW)?;
            Ok(access == gate::Access::Granted)
        };
        let report = doctor_reconfirming(&mut cfg, Zone::utc(), &mut ask_again)
            .await
            .unwrap();
        assert_eq!(asked.len(), 1);
        assert_eq!(asked[0].consented, "me");
        assert_eq!(asked[0].current, "other");
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.state == DoctorState::Passed && c.message == "authenticated as other"),
            "{:?}",
            report.checks
        );
        assert_eq!(report.account_change, None);
        assert_eq!(stored.account().unwrap().login, "other");
        assert_eq!(rate_limit_requests(&server).await, 1);
    }

    #[tokio::test]
    async fn another_account_without_an_answer_stays_failed() {
        let dir = tempfile::tempdir().unwrap();
        let (server, mut cfg, stored) = setup(dir.path()).await;
        let mut ask_again = |cfg: &mut SessionConfig, change: AccountChange| {
            let mut refuse = |_: &Notice| panic!("not asked without a terminal");
            let access = gate::reconfirm(cfg, change, false, &mut refuse, NOW)?;
            Ok(access == gate::Access::Granted)
        };
        let report = doctor_reconfirming(&mut cfg, Zone::utc(), &mut ask_again)
            .await
            .unwrap();
        assert!(!report.ok);
        assert!(
            report
                .checks
                .iter()
                .any(|c| c.state == DoctorState::Failed && c.message.contains("given for me")),
            "{:?}",
            report.checks
        );
        assert_eq!(stored.account().unwrap().login, "me");
        assert_eq!(rate_limit_requests(&server).await, 0);
    }
}
