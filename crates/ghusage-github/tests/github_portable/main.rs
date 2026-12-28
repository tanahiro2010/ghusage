//! Integration tests whose results do not depend on the operating system,
//! built as one test binary. CI lists this target in
//! `.github/platform-independent-tests.txt`.

#[path = "../common/mod.rs"]
mod common;

mod commit;
mod debug_log;
mod detail_batch;
mod http;
mod live;
mod pagination_properties;
mod pull_request;
mod repos;
mod search;
