//! Integration tests that run on every operating system, built as one test
//! binary.

#[expect(
    dead_code,
    reason = "Shared fixtures are compiled separately for each integration test target, and this target uses only a subset."
)]
#[path = "../common/mod.rs"]
mod common;

mod properties;
mod time_calendar;
mod zone_transitions;
