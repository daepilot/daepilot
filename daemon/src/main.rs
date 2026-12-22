//! `daepilot`: the command line. The daemon will run from this same binary.

use std::process::ExitCode;

const HELP: &str = "daepilot: apps run on the agent their user already has\n\nUsage: daepilot [--version | --help]";

/// What to print for these arguments, or the error when they aren't known.
fn answer(args: &[String]) -> Result<String, String> {
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => Ok(format!("daepilot {}", env!("CARGO_PKG_VERSION"))),
        None | Some("--help" | "-h") => Ok(HELP.into()),
        Some(other) => Err(format!("unknown command: {other}\n\n{HELP}")),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match answer(&args) {
        Ok(text) => {
            println!("{text}");
            ExitCode::SUCCESS
        }
        Err(text) => {
            eprintln!("{text}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_names_the_binary() {
        assert!(answer(&["--version".into()]).unwrap().starts_with("daepilot "));
    }

    #[test]
    fn unknown_command_is_an_error() {
        assert!(answer(&["fly".into()]).unwrap_err().contains("unknown command: fly"));
    }
}
