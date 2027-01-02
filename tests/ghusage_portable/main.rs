//! Integration tests whose results do not depend on the operating system,
//! built as one test binary. CI lists this target in
//! `.github/platform-independent-tests.txt`.

#[path = "../support/mod.rs"]
mod support;

mod e2e_conditional;
mod e2e_consent;
mod e2e_large_sync;
mod e2e_not_fetched;
mod e2e_reports;
mod e2e_sync;
