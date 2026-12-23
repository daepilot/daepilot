//! `daepilot`: the command line, and the daemon itself (`daepilot daemon run`).

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    ExitCode::from(daepilot::cli::run(&args))
}
