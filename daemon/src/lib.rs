//! The daepilot daemon.
pub mod approvals;
pub mod autostart;
pub mod browser;
pub mod cli;
pub mod consent;
pub mod env;
pub mod extensions;
pub mod module;
pub mod overview;
pub mod peer;
pub mod process;
pub mod remote;
pub mod safe;
pub mod server;
pub mod tasks;
#[cfg(unix)]
pub mod unix;
pub mod wiring;
