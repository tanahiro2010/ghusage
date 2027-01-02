use std::collections::BTreeSet;
use std::path::PathBuf;

use ghusage_core::coverage::{self, CoverageSummary, DataKind};
use ghusage_core::time::Period;
use jiff::{SignedDuration, Timestamp};

use crate::commands::open_cache::{lock, open};
use crate::error::Result;
use crate::report::scrub_names;
use crate::session::SessionConfig;

/// Summary of the most recent synchronization run.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct LastSync {
    /// Time the run started.
    pub started_at: Timestamp,
    /// Time the run finished, when complete.
    pub finished_at: Option<Timestamp>,
    /// Run outcome.
    pub status: String,
    /// Run message, when present.
    pub message: Option<String>,
}

/// Cache counts, sync metadata, and recent data coverage.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct CacheStatus {
    /// Cache file path, when file-backed.
    pub path: Option<PathBuf>,
    /// Database and WAL size in bytes.
    pub file_size_bytes: u64,
    /// Current SQLite schema version.
    pub schema_version: u32,
    /// Account associated with the status, when known.
    pub account: Option<String>,
    /// Number of cached repositories.
    pub repositories: u64,
    /// Number of cached pull requests.
    pub pull_requests: u64,
    /// Number of cached issues.
    pub issues: u64,
    /// Number of cached activity events.
    pub events: u64,
    /// Most recent sync run for the account.
    pub last_sync: Option<LastSync>,
    /// Coverage summaries for the previous 30 days.
    pub coverage_last_30_days: Vec<CoverageSummary>,
}

/// Reads cache status and recent coverage for the selected account. With
/// `redact_private`, names of repositories not known to be public are
/// removed from the sync message and coverage reasons.
pub fn cache_status(
    cfg: &SessionConfig,
    user: Option<&str>,
    now: Timestamp,
    redact_private: bool,
) -> Result<CacheStatus> {
    let cache = open(cfg)?;
    let stats = cache.store.stats()?;
    let login = cache.store.meta(crate::sync::META_VIEWER_LOGIN)?;
    let account = user.map(str::to_owned).or(login);
    let mut last_sync = account
        .as_deref()
        .map(|account| cache.store.last_sync_run(account))
        .transpose()?
        .flatten()
        .map(|run| LastSync {
            started_at: run.started_at,
            finished_at: run.finished_at,
            status: run.status,
            message: run.message,
        });
    let period = Period::new(now - SignedDuration::from_secs(30 * 24 * 60 * 60), now)?;
    let mut coverage_last_30_days = account
        .as_deref()
        .map(|account| -> Result<Vec<CoverageSummary>> {
            let records = cache.store.coverage(account)?;
            Ok(DataKind::ALL
                .iter()
                .map(|kind| coverage::summarize(&records, *kind, period.start, period.end))
                .collect())
        })
        .transpose()?
        .unwrap_or_default();
    if let (true, Some(account)) = (redact_private, account.as_deref()) {
        let public: BTreeSet<String> = cache
            .store
            .account_repositories(account)?
            .iter()
            .filter(|r| r.visibility.is_public())
            .map(|r| r.full_name().to_ascii_lowercase())
            .collect();
        let messages = last_sync.iter_mut().filter_map(|s| s.message.as_mut());
        let reasons = coverage_last_30_days
            .iter_mut()
            .flat_map(|c| &mut c.segments)
            .filter_map(|s| s.reason.as_mut());
        for text in messages.chain(reasons) {
            *text = scrub_names(text, &public);
        }
    }
    Ok(CacheStatus {
        path: cache.data_dir.map(|dir| crate::paths::db_path(&dir)),
        file_size_bytes: stats.file_size_bytes,
        schema_version: stats.schema_version,
        account,
        repositories: stats.repositories,
        pull_requests: stats.pull_requests,
        issues: stats.issues,
        events: stats.events,
        last_sync,
        coverage_last_30_days,
    })
}

/// Deletes cached GitHub data while preserving credentials.
pub fn clear_cache(cfg: &SessionConfig) -> Result<()> {
    let mut cache = open(cfg)?;
    let _lock = lock(cache.data_dir.as_ref())?;
    cache.store.clear()?;
    Ok(())
}
