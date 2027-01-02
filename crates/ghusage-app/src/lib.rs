//! Application services shared by the ghusage CLI and TUI: synchronization,
//! reports and export formats.

pub mod commands;
pub mod commit;
pub mod consent;
pub mod csv_out;
pub mod error;
pub mod freshness;
pub mod gate;
pub mod large_sync;
pub mod paths;
pub mod report;
pub mod session;
pub mod sync;

pub use error::{AppError, Result, exit};
