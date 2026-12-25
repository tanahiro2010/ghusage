//! Integration tests whose results do not depend on the operating system,
//! built as one test binary. CI lists this target in
//! `.github/platform-independent-tests.txt`.

#[path = "../common/mod.rs"]
mod common;

mod aggregation_scenarios;
mod dataset_events;
mod detail_rows;
mod diff_stats;
mod pr_commits;
mod thread_replies;
