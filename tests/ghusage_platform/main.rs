//! Integration tests that run on every operating system, built as one test
//! binary.

#[path = "../support/mod.rs"]
mod support;

mod cli;
mod commit_cli;
mod failure_injection;
