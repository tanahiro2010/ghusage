//! Integration tests that run on every operating system, built as one test
//! binary.

#[expect(
    dead_code,
    reason = "Shared fixtures are compiled separately for each integration test target, and this target uses only a subset."
)]
#[path = "../common/mod.rs"]
mod common;

mod background_sync;
mod cache_session;
mod run_errors;
mod worker;
