//! `daepilot-relay`: its command line.

use daepilot_relay::{Options, serve, tell, tls};
use std::path::PathBuf;
use std::process::ExitCode;
use std::time::Duration;

const HELP: &str = "daepilot-relay: lets devices reach a daepilot daemon from anywhere

Usage: daepilot-relay [options]

  --listen <address:port>   where to listen (127.0.0.1:8787)
  --cert <file>             its certificate, PEM. Without one it speaks plain
  --key <file>              HTTP and belongs behind a proxy that has one
  --proxy                   callers' addresses are in X-Forwarded-For
  --token <text>            only daemons that know this may use it
  --hosts <n>               daemons at a time (5000)
  --devices <n>             devices at a time, for one daemon (64)
  --share <n>               of those, from one address (16)
  --address <n>             connections at a time, from one address (256)
  --waiting <n>             connections that are still being made (1000)
  --rate <bytes>            per second, for one device (4194304)
  --idle <seconds>          a device that is silent for so long is let go (120)
  --version, --help

Each may be given in the environment too: --token as DAEPILOT_RELAY_TOKEN.";

#[derive(Debug, PartialEq)]
struct Command {
    listen: String,
    cert: Option<PathBuf>,
    key: Option<PathBuf>,
    options: Options,
}

const NAMES: [&str; 12] = [
    "listen", "cert", "key", "proxy", "token", "hosts", "devices", "share", "address", "waiting",
    "rate", "idle",
];

/// The command line's word comes before the environment's.
fn parse(args: &[String], env: impl Fn(&str) -> Option<String>) -> Result<Command, String> {
    let mut c = Command {
        listen: "127.0.0.1:8787".into(),
        cert: None,
        key: None,
        options: Options::default(),
    };
    for name in NAMES {
        let var = format!("DAEPILOT_RELAY_{}", name.to_uppercase());
        if let Some(value) = env(&var).filter(|v| !v.is_empty()) {
            set(&mut c, name, &value).map_err(|e| format!("{var} {e}"))?;
        }
    }
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let (name, value) = match arg.split_once('=') {
            Some((name, value)) => (name, Some(value.to_string())),
            None => (arg.as_str(), None),
        };
        let name = name.strip_prefix("--").filter(|n| NAMES.contains(n));
        let name = name.ok_or_else(|| format!("unknown option: {arg}\n\n{HELP}"))?;
        let value = match (name, value) {
            (_, Some(v)) => v,
            ("proxy", None) => "true".into(),
            (_, None) => args
                .next()
                .cloned()
                .ok_or(format!("--{name} needs a value"))?,
        };
        set(&mut c, name, &value).map_err(|e| format!("--{name} {e}"))?;
    }
    if c.cert.is_some() != c.key.is_some() {
        return Err("a certificate needs its key, and the other way round".into());
    }
    Ok(c)
}

fn set(c: &mut Command, name: &str, value: &str) -> Result<(), String> {
    let n = || match value.parse::<usize>() {
        Ok(n) if n > 0 => Ok(n),
        _ => Err("is a number, 1 or more".to_string()),
    };
    let o = &mut c.options;
    match name {
        "listen" => c.listen = value.into(),
        "cert" => c.cert = Some(value.into()),
        "key" => c.key = Some(value.into()),
        "proxy" => o.proxy = value.parse().map_err(|_| "is true or false".to_string())?,
        "token" if value.is_empty() => return Err("is empty".into()),
        "token" => o.token = Some(value.into()),
        "hosts" => o.hosts = n()?,
        "devices" => o.devices = n()?,
        "share" => o.share = n()?,
        "address" => o.address = n()?,
        "waiting" => o.waiting = n()?,
        "rate" => o.rate = n()? as u64,
        _ => o.idle = Duration::from_secs(n()? as u64),
    }
    Ok(())
}

/// Every connection is an open file. Most systems let a program have many, but start it with 1024 for the sake of old
/// ones.
#[cfg(unix)]
fn more_files() {
    // SAFETY: a limit of this process, raised no further than it may
    unsafe {
        let mut files: libc::rlimit = std::mem::zeroed();
        if libc::getrlimit(libc::RLIMIT_NOFILE, &mut files) == 0 {
            // macOS says "no limit" and takes no more than the second
            let now = files.rlim_cur;
            for most in [files.rlim_max, files.rlim_max.min(10240)] {
                files.rlim_cur = most.max(now);
                if libc::setrlimit(libc::RLIMIT_NOFILE, &files) == 0 {
                    break;
                }
            }
        }
    }
}

/// Ctrl+C, or whatever the system says when it wants a program to stop.
async fn asked_to_stop() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{SignalKind, signal};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
    }
    #[cfg(windows)]
    if let Ok(mut stop) = tokio::signal::windows::ctrl_break() {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = stop.recv() => {}
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[tokio::main]
async fn run(c: Command) -> Result<(), String> {
    #[cfg(unix)]
    more_files();
    let tls = match (&c.cert, &c.key) {
        (Some(cert), Some(key)) => Some(tls(cert, key).map_err(|e| e.to_string())?),
        _ => None,
    };
    let listener = tokio::net::TcpListener::bind(&c.listen)
        .await
        .map_err(|e| format!("can't listen on {}: {e}", c.listen))?;
    let at = listener.local_addr().map_err(|e| e.to_string())?;
    tell(&format!("listening on {at}"));
    serve(listener, c.options, tls, asked_to_stop()).await;
    tell("stopped");
    Ok(())
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args.first().map(String::as_str) {
        Some("--help" | "-h") => {
            println!("{HELP}");
            return ExitCode::SUCCESS;
        }
        Some("--version" | "-V") => {
            println!("daepilot-relay {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::SUCCESS;
        }
        _ => {}
    }
    match parse(&args, |name| std::env::var(name).ok()).and_then(run) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("{e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(line: &str, env: &[(&str, &str)]) -> Result<Command, String> {
        let args: Vec<String> = line.split_whitespace().map(String::from).collect();
        parse(&args, |name| {
            let var = env.iter().find(|(k, _)| *k == name);
            var.map(|(_, v)| v.to_string())
        })
    }

    #[test]
    fn options_from_both_places() {
        let c = p("", &[]).unwrap();
        assert_eq!(
            (&c.listen[..], &c.options),
            ("127.0.0.1:8787", &Options::default())
        );
        let env = [
            ("DAEPILOT_RELAY_TOKEN", "t"),
            ("DAEPILOT_RELAY_HOSTS", "7"),
            ("DAEPILOT_RELAY_PROXY", "true"),
        ];
        let c = p("--hosts 8 --idle=9 --listen [::]:1", &env).unwrap();
        assert_eq!(
            (c.options.hosts, c.options.idle.as_secs(), &c.listen[..]),
            (8, 9, "[::]:1")
        );
        assert!(c.options.proxy && c.options.token.as_deref() == Some("t"));
        assert!(!p("--proxy=false", &env).unwrap().options.proxy);
        for bad in [
            "x",
            "--x",
            "--hosts",
            "--hosts 0",
            "--hosts -1",
            "--rate a",
            "--proxy=1",
            "--cert a",
            "--token=",
        ] {
            assert!(p(bad, &[]).is_err(), "{bad}");
        }
        assert!(
            p("", &[("DAEPILOT_RELAY_IDLE", "x")])
                .unwrap_err()
                .contains("DAEPILOT_RELAY_IDLE")
        );
        // the help says what the defaults are
        let o = Options::default();
        for n in [
            o.hosts as u64,
            o.devices as u64,
            o.share as u64,
            o.address as u64,
            o.waiting as u64,
            o.rate,
            o.idle.as_secs(),
        ] {
            assert!(HELP.contains(&format!("({n})")), "{n}");
        }
        assert!(NAMES.iter().all(|n| HELP.contains(&format!("--{n}"))));
    }
}
