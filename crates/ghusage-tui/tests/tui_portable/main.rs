//! Integration tests whose results do not depend on the operating system,
//! built as one test binary. CI lists this target in
//! `.github/platform-independent-tests.txt`.

#[path = "../common/mod.rs"]
mod common;

mod commits;
mod details;
mod navigation;
mod not_fetched;
mod screens;
