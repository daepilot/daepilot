//! What the daemon does and for whom, as text for the user or as JSON for a program.

use super::NOT_RUNNING;
use super::link::Link;
use crate::extensions::log as ext_log;
use crate::overview::overview;
use crate::safe::{now_ms, visible};
use crate::server::files;
use serde_json::{Value, json};
use std::collections::BTreeMap;
use std::io::{IsTerminal, Write};
use std::path::Path;
use std::time::Duration;

const HOUR_MS: u64 = 60 * 60 * 1000;
/// Ended tasks that are listed; `--json` has all there are.
const ENDED_MAX: usize = 20;
/// Lines of an extension's log.
const LINES: usize = 200;
const WATCH: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum What {
    Status,
    Apps,
    Tasks,
    Usage,
    Extensions,
    Devices,
}

pub fn show(home: &Path, what: What, as_json: bool) -> Result<String, String> {
    if what == What::Status && as_json && !files::lock_held(home) {
        return Ok(json!({ "running": false }).to_string());
    }
    let mut link = Link::open(home)?;
    let mut all = overview(|m| link.call(m, json!({})))?;
    if what == What::Extensions {
        // not in the overview: what an extension writes as it fails is for the app and for who asks here
        all["extensions"] = link.call("extension.list", json!({}))?["extensions"].take();
    }
    if !as_json {
        return Ok(text(what, &all, now_ms()));
    }
    let part = |name: &str, all: &mut Value| json!({ name: all[name].take() });
    Ok(match what {
        What::Status => {
            all["running"] = json!(true);
            all
        }
        What::Apps => part("apps", &mut all),
        What::Tasks => part("tasks", &mut all),
        What::Usage => part("usage", &mut all),
        What::Extensions => part("extensions", &mut all),
        What::Devices => part("devices", &mut all),
    }
    .to_string())
}

/// The log of an extension, from its file: it is wanted most when the daemon doesn't run.
pub fn log(home: &Path, name: &str, as_json: bool) -> Result<String, String> {
    let lines = ext_log::of(home, name, LINES).ok_or_else(|| format!("no extension {name}"))?;
    if as_json {
        return Ok(json!({ "lines": lines }).to_string());
    }
    let now = now_ms();
    let rows = lines.into_iter().map(|l| {
        let text: Vec<String> = l.text.split('\t').map(visible).collect();
        let ago = format!("{} ago", long(now.saturating_sub(l.at)));
        vec![ago, visible(&l.from), text.join("\t")]
    });
    Ok(or("nothing yet", rows_of(rows.collect())))
}

/// Until Ctrl+C, or until nobody reads it any more.
pub fn watch(home: &Path, as_json: bool) -> Result<String, String> {
    let mut out = std::io::stdout();
    let clear = !as_json && out.is_terminal() && takes_codes();
    loop {
        let now = show(home, What::Status, as_json).unwrap_or_else(|e| e);
        let now = if clear {
            // from the top, over what was there, and nothing left below: no flicker
            format!("\x1b[H{}\x1b[K\x1b[J", now.replace('\n', "\x1b[K\n"))
        } else {
            now
        };
        if writeln!(out, "{now}").and_then(|()| out.flush()).is_err() {
            return Ok(String::new());
        }
        std::thread::sleep(WATCH);
    }
}

/// An older console on Windows takes them only when it's told to.
#[cfg(windows)]
fn takes_codes() -> bool {
    use windows_sys::Win32::System::Console::{
        ENABLE_VIRTUAL_TERMINAL_PROCESSING, GetConsoleMode, GetStdHandle, STD_OUTPUT_HANDLE,
        SetConsoleMode,
    };
    let mut mode = 0;
    // SAFETY: plain calls; `mode` is there for the one that writes it
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        GetConsoleMode(out, &mut mode) != 0
            && SetConsoleMode(out, mode | ENABLE_VIRTUAL_TERMINAL_PROCESSING) != 0
    }
}

#[cfg(not(windows))]
fn takes_codes() -> bool {
    true
}

/// The task a person means: its id, or how it begins when no other one does.
pub fn task_id(home: &Path, start: &str) -> Result<String, String> {
    let all = Link::open(home)?.call("task.all", json!({}))?;
    pick(&all["tasks"], start)
}

fn pick(all: &Value, start: &str) -> Result<String, String> {
    let ids = list(all).filter_map(|t| t["id"].as_str());
    let fits: Vec<&str> = ids.filter(|id| id.starts_with(start)).collect();
    match fits.as_slice() {
        [one] => Ok(one.to_string()),
        [] => Err(format!("no task {start}")),
        _ => Err(format!("several tasks begin with {start}")),
    }
}

/// The same for a device: its id or its name.
pub fn device_id(home: &Path, which: &str) -> Result<String, String> {
    let all = Link::open(home)?.call("device.list", json!({}))?;
    let fits: Vec<&Value> = list(&all["devices"])
        .filter(|d| d["id"] == which || d["name"] == which)
        .collect();
    match fits.as_slice() {
        [one] => Ok(say(&one["id"])),
        [] => Err(format!("no device {which}")),
        _ => Err(format!("several devices are called {which}: use the id")),
    }
}

fn list(v: &Value) -> impl Iterator<Item = &Value> {
    v.as_array().into_iter().flatten()
}

fn say(v: &Value) -> String {
    visible(v.as_str().unwrap_or(""))
}

fn n(v: &Value) -> u64 {
    v.as_u64().unwrap_or(0)
}

fn text(what: What, all: &Value, now: u64) -> String {
    match what {
        What::Status => status(all, now),
        What::Apps => apps(all),
        What::Tasks => tasks(all, now),
        What::Usage => usage(all, now),
        What::Extensions => extensions(all, now),
        What::Devices => devices(all, now),
    }
}

fn status(all: &Value, now: u64) -> String {
    let d = &all["daemon"];
    let mut t = format!(
        "daepilot {}, running for {}{}",
        say(&d["version"]),
        long(now.saturating_sub(n(&d["startedAt"]))),
        if d["draining"] == true {
            ", stops when idle"
        } else {
            ""
        },
    );
    if let Some(why) = d["cannotAsk"].as_str() {
        t.push_str(&format!(
            "\nnobody can be asked, so every app is refused: {why}"
        ));
    }
    let open = list(&all["tasks"]).filter(|t| t["endedAt"].is_null());
    let open: Vec<_> = open.map(|t| task(t, now)).collect();
    t.push_str(&part("tasks", &table(open), "none is running"));
    let used = used(all, now, 24);
    let rows = list(&all["apps"]).map(|a| {
        let of = used.iter().filter(|((app, _), _)| *app == say(&a["app"]));
        let (tasks, ms) = of.fold((0, 0), |(t, m), (_, u)| (t + u.0, m + u.1));
        vec![
            say(&a["name"]),
            if a["connected"] == true {
                "connected".into()
            } else {
                String::new()
            },
            count(n(&a["programs"]), "program"),
            if tasks > 0 {
                format!("{}, {} in 24 h", count(tasks, "task"), long(ms))
            } else {
                String::new()
            },
        ]
    });
    t.push_str(&part("apps", &table(rows.collect()), "none"));
    t.push_str(&format!("\n\nremote access: {}", remote(&all["remote"])));
    let known = table(list(&all["devices"]).map(|d| device(d, now)).collect());
    for line in known.lines() {
        t.push_str(&format!("\n  {line}"));
    }
    t
}

fn remote(r: &Value) -> String {
    if r["enabled"] != true {
        return "off".into();
    }
    let mut ways = vec!["Tailscale".to_string()];
    if r["lan"] == true {
        ways.push("local network".into());
    }
    if let Some(url) = r["relay"]["url"].as_str() {
        let there = r["relay"]["connected"] == true;
        ways.push(format!(
            "relay {url}{}",
            if there { "" } else { " (not reached)" }
        ));
    }
    format!("on ({})", ways.join(", "))
}

fn part(title: &str, body: &str, none: &str) -> String {
    let body = if body.is_empty() { none } else { body };
    let lines: Vec<String> = body.lines().map(|l| format!("  {l}")).collect();
    format!("\n\n{title}\n{}", lines.join("\n"))
}

fn apps(all: &Value) -> String {
    let line = |a: &Value| {
        let grants: Vec<String> = list(&a["grants"]).map(say).collect();
        let mut more = vec![grants.join(", ")];
        if a["connected"] == true {
            more.push("connected".into());
        }
        more.push(count(n(&a["programs"]), "program"));
        more.retain(|m| !m.is_empty());
        format!(
            "{}  {} ({})\n    {}",
            say(&a["app"]),
            say(&a["name"]),
            more.join(", "),
            say(&a["exe"])
        )
    };
    or("no apps", list(&all["apps"]).map(line).collect())
}

fn or(none: &str, lines: Vec<String>) -> String {
    if lines.is_empty() {
        none.into()
    } else {
        lines.join("\n")
    }
}

fn extensions(all: &Value, now: u64) -> String {
    let first = |v: &Value| visible(v.as_str().unwrap_or("").lines().next().unwrap_or(""));
    let row = |e: &Value| {
        let why = match (&e["error"], &e["lastError"]) {
            (Value::String(_), _) => first(&e["error"]),
            (_, Value::Object(last)) => format!(
                "{} ago: {}",
                long(now.saturating_sub(n(&last["at"]))),
                first(&last["message"])
            ),
            _ => String::new(),
        };
        vec![
            say(&e["name"]),
            say(&e["version"]),
            say(&e["state"]),
            name_of(all, &e["app"]),
            why,
        ]
    };
    let rows = list(&all["extensions"]).map(row).collect();
    or("no extensions", rows_of(rows))
}

/// An app as the user knows it.
fn name_of(all: &Value, app: &Value) -> String {
    let known = list(&all["apps"]).find(|a| a["app"] == *app);
    known.map_or(say(app), |a| say(&a["name"]))
}

fn rows_of(rows: Vec<Vec<String>>) -> Vec<String> {
    table(rows).lines().map(String::from).collect()
}

fn task(t: &Value, now: u64) -> Vec<String> {
    let (began, ended) = (t["startedAt"].as_u64(), t["endedAt"].as_u64());
    let ran = began.map(|b| long(ended.unwrap_or(now).saturating_sub(b)));
    let state = match t["state"].as_str() {
        Some("queued") => "waiting".into(),
        Some("cancelled") => "stopped".into(),
        _ => say(&t["state"]),
    };
    let why = t["error"].as_str().map(|e| visible(&e.replace('_', " ")));
    vec![
        say(&t["id"]),
        why.map_or(state.clone(), |w| format!("{state}: {w}")),
        say(&t["name"]),
        say(&t["agent"]),
        ran.unwrap_or_default(),
        if ended.is_some() {
            format!("{} ago", long(now.saturating_sub(n(&t["createdAt"]))))
        } else {
            String::new()
        },
    ]
}

fn tasks(all: &Value, now: u64) -> String {
    let mut ended = 0;
    let shown = list(&all["tasks"]).filter(|t| {
        ended += usize::from(!t["endedAt"].is_null());
        t["endedAt"].is_null() || ended <= ENDED_MAX
    });
    let rows: Vec<_> = shown.map(|t| task(t, now)).collect();
    or("no tasks", rows_of(rows))
}

/// Tasks and how long they ran in the last `hours`, by app and agent.
fn used(all: &Value, now: u64, hours: u64) -> BTreeMap<(String, String), (u64, u64)> {
    let mut sum = BTreeMap::new();
    let since = now.saturating_sub(hours * HOUR_MS);
    for u in list(&all["usage"]).filter(|u| n(&u["at"]) > since) {
        let s: &mut (u64, u64) = sum.entry((say(&u["app"]), say(&u["agent"]))).or_default();
        *s = (s.0 + n(&u["tasks"]), s.1 + n(&u["ms"]));
    }
    sum
}

fn usage(all: &Value, now: u64) -> String {
    let times = [24, 7 * 24, 30 * 24].map(|h| used(all, now, h));
    let names: BTreeMap<String, String> = list(&all["usage"])
        .map(|u| (say(&u["app"]), say(&u["name"])))
        .collect();
    let mut rows: Vec<Vec<String>> = times[2]
        .keys()
        .map(|who| {
            let cell = |t: &BTreeMap<_, (u64, u64)>| match t.get(who) {
                Some((tasks, ms)) => format!("{}, {}", count(*tasks, "task"), long(*ms)),
                None => "-".into(),
            };
            let name = names.get(&who.0).cloned().unwrap_or_default();
            let mut row = vec![name, who.1.clone()];
            row.extend(times.iter().map(cell));
            row
        })
        .collect();
    if rows.is_empty() {
        return "no tasks in 30 days".into();
    }
    let head = ["app", "agent", "24 hours", "7 days", "30 days"];
    rows.insert(0, head.map(String::from).to_vec());
    table(rows)
}

fn device(d: &Value, now: u64) -> Vec<String> {
    vec![
        say(&d["name"]),
        if d["connected"] == true {
            "connected".into()
        } else {
            d["seenAt"].as_u64().map_or("never connected".into(), |at| {
                format!("seen {} ago", long(now.saturating_sub(at)))
            })
        },
    ]
}

fn devices(all: &Value, now: u64) -> String {
    let row = |d: &Value| {
        let mut row = vec![say(&d["id"])];
        row.extend(device(d, now));
        row.insert(2, name_of(all, &d["app"]));
        row
    };
    let rows: Vec<_> = list(&all["devices"]).map(row).collect();
    or("no devices", rows_of(rows))
}

/// None is nothing to say.
fn count(n: u64, what: &str) -> String {
    match n {
        0 => String::new(),
        1 => format!("1 {what}"),
        n => format!("{n} {what}s"),
    }
}

/// The two largest units: `3 h 12 min`.
fn long(ms: u64) -> String {
    let s = ms / 1000;
    let parts = [
        (s / 86400, "d"),
        (s / 3600 % 24, "h"),
        (s / 60 % 60, "min"),
        (s % 60, "s"),
    ];
    let Some(first) = parts.iter().position(|(n, _)| *n > 0) else {
        return "0 s".into();
    };
    let said: Vec<String> = parts[first..]
        .iter()
        .take(2)
        .filter(|(n, _)| *n > 0)
        .map(|(n, unit)| format!("{n} {unit}"))
        .collect();
    said.join(" ")
}

/// Cells a text takes in a terminal: Korean, Chinese and Japanese letters take two each.
fn width(s: &str) -> usize {
    let wide = |c: char| matches!(u32::from(c), 0x1100..=0x115F | 0x2E80..=0xA4CF | 0xAC00..=0xD7A3 | 0xF900..=0xFAFF | 0xFE30..=0xFE6F | 0xFF00..=0xFF60 | 0xFFE0..=0xFFE6 | 0x1F300..=0x1FAFF | 0x20000..=0x3FFFD);
    s.chars().map(|c| if wide(c) { 2 } else { 1 }).sum()
}

/// Columns of the same width, those that are empty left out.
fn table(rows: Vec<Vec<String>>) -> String {
    let n = rows.iter().map(Vec::len).max().unwrap_or(0);
    let wide = |i: usize| rows.iter().filter_map(|r| r.get(i)).map(|c| width(c)).max();
    let widths: Vec<usize> = (0..n).map(|i| wide(i).unwrap_or(0)).collect();
    let line = |r: &Vec<String>| {
        let cells = r.iter().zip(&widths).filter(|(_, w)| **w > 0);
        let cells: Vec<String> = cells
            .map(|(c, w)| format!("{c}{}", " ".repeat(w - width(c))))
            .collect();
        cells.join("  ").trim_end().to_string()
    };
    rows.iter().map(line).collect::<Vec<_>>().join("\n")
}

/// The dashboard, in the browser of who asks. Starts the daemon when none runs.
pub fn open(home: &Path, only_url: bool) -> Result<String, String> {
    if !files::lock_held(home) {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        super::start::start(home, &exe)?;
    }
    let answer = Link::open(home)?.call("dashboard.open", json!({}))?;
    let url = answer["url"].as_str().ok_or(NOT_RUNNING)?;
    // in an automated run nobody looks
    if only_url || super::answers_from().is_some() {
        return Ok(url.into());
    }
    Ok(match crate::browser::open(url) {
        Ok(()) => "the dashboard is open in your browser".into(),
        Err(e) => format!("{e}. Open this within a minute, it works once:\n{url}"),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 24 * HOUR_MS;
    const NOW: u64 = 1000 * DAY;

    fn all() -> Value {
        json!({
            "daemon": { "version": "1.2.3", "startedAt": NOW - 3 * HOUR_MS - 60_000, "draining": false, "cannotAsk": null },
            "apps": [
                { "app": "quiz", "name": "단어장", "exe": "/x\u{1b}[2J\u{202e}y", "grants": ["run"], "connected": false, "programs": 0 },
                { "app": "m", "name": "Maestro", "exe": "/m", "grants": ["run", "process"], "connected": true, "programs": 2 }
            ],
            "tasks": [
                { "id": "t1", "app": "quiz", "name": "단어장", "agent": "Codex", "state": "queued", "createdAt": NOW, "startedAt": null, "endedAt": null, "error": null },
                { "id": "t2", "app": "m", "name": "Maestro", "agent": "Claude Code", "state": "running", "createdAt": NOW - 5000, "startedAt": NOW - 5000, "endedAt": null, "error": null },
                { "id": "t33", "app": "m", "name": "Maestro", "agent": "Claude Code", "state": "failed", "createdAt": NOW - HOUR_MS, "startedAt": NOW - HOUR_MS, "endedAt": NOW - HOUR_MS + 2000, "error": "agent_limit" }
            ],
            "usage": [
                { "at": NOW - 2 * HOUR_MS, "app": "m", "name": "Maestro", "agent": "Claude Code", "tasks": 1, "ms": 65_000 },
                { "at": NOW - 3 * DAY, "app": "m", "name": "Maestro", "agent": "Claude Code", "tasks": 2, "ms": HOUR_MS },
                { "at": NOW - 9 * DAY, "app": "quiz", "name": "단어장", "agent": "Codex", "tasks": 1, "ms": 0 }
            ],
            "extensions": [
                { "name": "digest", "version": "1.0.0", "app": "m", "state": "running", "error": null, "lastError": { "at": NOW - 5000, "message": "it ended (exit code: 1): boom\n  at x" } },
                { "name": "tidy", "version": "2", "app": "quiz", "state": "failed", "error": "it can't be started\u{1b}[2J", "lastError": null }
            ],
            "devices": [{ "id": "d1", "app": "m", "name": "Pixel", "seenAt": NOW - DAY, "connected": false }],
            "remote": { "enabled": true, "lan": false, "relay": { "url": "wss://r.example", "connected": false } }
        })
    }

    #[test]
    fn a_person_reads_it() {
        let t = |w| text(w, &all(), NOW);
        assert_eq!(
            t(What::Status),
            "daepilot 1.2.3, running for 3 h 1 min\n\n\
             tasks\n  t1  waiting  단어장   Codex\n  t2  running  Maestro  Claude Code  5 s\n\n\
             apps\n  단어장\n  Maestro  connected  2 programs  1 task, 1 min 5 s in 24 h\n\n\
             remote access: on (Tailscale, relay wss://r.example (not reached))\n  Pixel  seen 1 d ago"
        );
        assert_eq!(
            t(What::Usage),
            "app      agent        24 hours           7 days              30 days\n\
             Maestro  Claude Code  1 task, 1 min 5 s  3 tasks, 1 h 1 min  3 tasks, 1 h 1 min\n\
             단어장   Codex        -                  -                   1 task, 0 s"
        );
        assert!(
            t(What::Tasks)
                .ends_with("t33  failed: agent limit  Maestro  Claude Code  2 s  1 h ago")
        );
        assert_eq!(
            t(What::Extensions),
            "digest  1.0.0  running  Maestro  5 s ago: it ended (exit code: 1): boom\n\
             tidy    2      failed   단어장   it can't be started\\u{1b}[2J"
        );
        assert_eq!(t(What::Devices), "d1  Pixel  Maestro  seen 1 d ago");
        // a path can't change what is around it
        assert!(t(What::Apps).contains(r"/x\u{1b}[2J\u{202e}y"));
        assert!(t(What::Apps).contains("m  Maestro (run, process, connected, 2 programs)"));
    }

    #[test]
    fn nothing_yet() {
        let none = json!({ "daemon": {}, "apps": [], "tasks": [], "usage": [], "devices": [], "remote": {} });
        let t = |w| text(w, &none, NOW);
        assert!(t(What::Status).ends_with("remote access: off"));
        assert_eq!(
            [
                What::Apps,
                What::Tasks,
                What::Usage,
                What::Extensions,
                What::Devices
            ]
            .map(t),
            [
                "no apps",
                "no tasks",
                "no tasks in 30 days",
                "no extensions",
                "no devices"
            ]
        );
    }

    #[test]
    fn a_task_by_its_start() {
        let all = all();
        assert_eq!(pick(&all["tasks"], "t3"), Ok("t33".into()));
        assert!(pick(&all["tasks"], "t").unwrap_err().contains("several"));
        assert_eq!(pick(&all["tasks"], "x"), Err("no task x".into()));
    }
}
