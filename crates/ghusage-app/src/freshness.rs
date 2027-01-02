//! Why a result was shown without fetching its data from GitHub.

use ghusage_core::time::Zone;
use jiff::Timestamp;
use serde::Serialize;

/// Why nothing was fetched.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum NotFetchedReason {
    /// `--offline` was given.
    Offline,
    /// The cache was synced within `--max-age`.
    RecentlySynced,
    /// The period was already completely synced.
    AlreadySynced,
    /// The commit was already in the cache.
    AlreadyCached,
    /// There is no consent to use the GitHub API.
    NoConsent,
    /// The token's account changed and was not allowed.
    AccountRefused,
    /// A large sync was not allowed.
    LargeSyncRefused,
    /// GitHub could not be reached.
    Unreachable,
    /// The sync failed.
    SyncFailed,
    /// The background sync has not finished yet.
    SyncPending,
}

impl NotFetchedReason {
    /// The reason in words.
    #[must_use]
    pub const fn text(self) -> &'static str {
        match self {
            Self::Offline => "--offline",
            Self::RecentlySynced => "synced within --max-age",
            Self::AlreadySynced => "period already synced",
            Self::AlreadyCached => "commit already cached",
            Self::NoConsent => "no consent to use the GitHub API",
            Self::AccountRefused => "the changed GitHub account was not allowed",
            Self::LargeSyncRefused => "large sync not allowed",
            Self::Unreachable => "GitHub is not reachable",
            Self::SyncFailed => "sync failed",
            Self::SyncPending => "sync not finished",
        }
    }
}

/// Data shown from the cache only.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct NotFetched {
    /// Why nothing was fetched.
    pub reason: NotFetchedReason,
    /// When the shown data was last fetched, if ever.
    pub last_synced_at: Option<Timestamp>,
}

impl NotFetched {
    /// The line shown to people, with the time in `zone`.
    #[must_use]
    pub fn line(&self, zone: &Zone) -> String {
        format!(
            "Not fetched from GitHub! ({}; last sync: {})",
            self.reason.text(),
            self.last_synced_at
                .map_or_else(|| "never".into(), |t| zone.format(t, "%Y-%m-%d %H:%M"))
        )
    }
}
