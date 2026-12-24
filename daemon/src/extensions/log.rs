//! What an extension wrote, and what the daemon did with it: `extensions/<name>.log`.
//!
//! Protects against: a disk that fills up, whatever it writes; its token being kept where it stays.
//! Doesn't protect against: other secrets that it writes there itself.

use crate::safe;
use crate::server::{files, lock};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// A longer line is cut in pieces.
const LINE_MAX: usize = 8 * 1024;

/// Where it wrote it, or the daemon.
pub const OUT: &str = "stdout";
pub const ERR: &str = "stderr";
const DAEMON: &str = "daepilot";

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Line {
    pub at: u64,
    pub from: String,
    pub text: String,
}

pub struct Log {
    file: PathBuf,
    /// true once it was removed: what still comes isn't for the next one of that name
    over: Mutex<bool>,
}

impl Log {
    pub fn new(dir: &Path, name: &str) -> Log {
        Log {
            file: file(dir, name),
            over: Mutex::new(false),
        }
    }

    /// A line of the daemon's. What the extension answered may be in it: no longer than a line of its own.
    pub fn say(&self, text: &str) {
        let end = text.floor_char_boundary(LINE_MAX);
        self.add(DAEMON, &[text[..end].replace('\n', " ")]);
    }

    pub fn add(&self, from: &str, lines: &[String]) {
        let over = lock(&self.over);
        if *over || lines.is_empty() {
            return;
        }
        let at = safe::now_ms();
        let text: String = lines.iter().map(|l| format!("{at} {from} {l}\n")).collect();
        files::append(&self.file, &text);
    }

    pub fn remove(&self) {
        *lock(&self.over) = true;
        for file in [files::before(&self.file), self.file.clone()] {
            let _ = std::fs::remove_file(file);
        }
    }
}

fn file(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!("{name}.log"))
}

/// For the command line: the last lines of extension `name` in `home`. None: there is none.
pub fn of(home: &Path, name: &str, max: usize) -> Option<Vec<Line>> {
    let dir = home.join("extensions");
    let there = super::folder::name_ok(name) && dir.join(format!("{name}.json")).is_file();
    there.then(|| last(&dir, name, max))
}

/// The last lines of the log of `name`, at most `max`.
pub fn last(dir: &Path, name: &str, max: usize) -> Vec<Line> {
    let file = file(dir, name);
    let mut lines = vec![];
    for part in [files::before(&file), file] {
        let text = std::fs::read(part).unwrap_or_default();
        let text = String::from_utf8_lossy(&text);
        lines.extend(text.split('\n').filter_map(line));
    }
    lines.drain(..lines.len().saturating_sub(max));
    lines
}

fn line(text: &str) -> Option<Line> {
    let mut parts = text.splitn(3, ' ');
    let at = parts.next()?.parse().ok()?;
    let (from, text) = (parts.next()?.into(), parts.next()?.into());
    Some(Line { at, from, text })
}

/// Makes lines of what comes in pieces, with `secret` left out.
pub struct Lines {
    secret: String,
    rest: Vec<u8>,
}

impl Lines {
    pub fn new(secret: &str) -> Lines {
        Lines {
            secret: secret.into(),
            rest: vec![],
        }
    }

    /// The lines that are whole now.
    pub fn take(&mut self, more: &[u8]) -> Vec<String> {
        self.rest.extend_from_slice(more);
        let secret = self.secret.as_bytes();
        while let Some(i) = self.rest.windows(secret.len()).position(|w| w == secret) {
            self.rest.splice(i..i + secret.len(), *b"***");
        }
        let mut lines = vec![];
        let mut done = 0;
        loop {
            let rest = &self.rest[done..];
            let end = rest.iter().take(LINE_MAX + 1).position(|b| *b == b'\n');
            if let Some(end) = end {
                lines.push(text(&rest[..end]));
                done += end + 1;
            } else if rest.len() > LINE_MAX + secret.len() {
                // far enough from the end that no secret begins before the cut, and not inside a character
                let inside = |i: &usize| rest[*i] & 0xC0 == 0x80;
                let end = (LINE_MAX - 3..=LINE_MAX).rev().find(|i| !inside(i));
                let end = end.unwrap_or(LINE_MAX);
                lines.push(text(&rest[..end]));
                done += end;
            } else {
                break;
            }
        }
        self.rest.drain(..done);
        lines
    }

    /// What was left. A line break is in it when it came just behind where a long line is cut.
    pub fn end(&mut self) -> Vec<String> {
        let rest = std::mem::take(&mut self.rest);
        if rest.is_empty() {
            return vec![];
        }
        let rest = rest.strip_suffix(b"\n").unwrap_or(&rest);
        rest.split(|b| *b == b'\n').map(text).collect()
    }
}

fn text(line: &[u8]) -> String {
    String::from_utf8_lossy(line).trim_end_matches('\r').into()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe::fakes::World;

    #[test]
    fn lines_come_whole_and_without_the_secret() {
        let mut l = Lines::new("SECRET");
        assert_eq!(l.take("a\r\n\nh\u{e9}".as_bytes()), ["a", ""]);
        assert_eq!(l.take(b"llo SEC"), Vec::<String>::new());
        assert_eq!(l.take(b"RET, SECRET\nrest"), ["h\u{e9}llo ***, ***"]);
        assert_eq!((l.end(), l.end()), (vec!["rest".to_string()], vec![]));
        // a break just behind where a long line is cut, and then the end
        let long = "x".repeat(LINE_MAX + 1);
        let mut got = l.take(format!("{long}\n1 a").as_bytes());
        got.extend(l.end());
        assert_eq!(got.last().unwrap(), "1 a");
        assert!(got.iter().all(|t| !t.contains('\n')));
        // wherever a long line is cut, and however it comes
        for before in LINE_MAX - 8..LINE_MAX + 3 {
            let whole = format!(
                "{}SECRET{}",
                "\u{e9}".repeat(before / 2),
                "x".repeat(LINE_MAX)
            );
            for piece in [1000, whole.len()] {
                let mut got = vec![];
                whole
                    .as_bytes()
                    .chunks(piece)
                    .for_each(|p| got.extend(l.take(p)));
                got.extend(l.end());
                assert!(got.iter().all(|t| t.len() <= LINE_MAX + 6));
                assert_eq!(got.concat(), whole.replace("SECRET", "***"));
            }
        }
    }

    #[test]
    fn it_keeps_the_last_of_it_and_no_more_than_that() {
        let w = World::new(None);
        let log = Log::new(&w.home, "a");
        assert_eq!(last(&w.home, "a", 9), []);
        log.say("one\ntwo");
        let line = &last(&w.home, "a", 9)[0];
        assert_eq!((&*line.from, &*line.text), ("daepilot", "one two"));
        assert!(safe::now_ms() - line.at < 60_000);
        log.say(&"\u{e9}".repeat(LINE_MAX));
        assert_eq!(last(&w.home, "a", 1)[0].text.len(), LINE_MAX);
        let many: Vec<String> = (0..100)
            .map(|i| format!("{i} {}", "x".repeat(8000)))
            .collect();
        for _ in 0..5 {
            log.add(OUT, &many);
        }
        let size = |f: &str| std::fs::metadata(w.home.join(f)).unwrap().len();
        assert!(size("a.log") + size("a.log.1") < 4 * 1024 * 1024);
        let two = last(&w.home, "a", 2);
        assert!(two[0].text.starts_with("98 ") && two[1].text.starts_with("99 "));
        // across both files
        assert!(last(&w.home, "a", 1000).len() > 100);
        log.remove();
        log.say("too late");
        assert_eq!(std::fs::read_dir(&w.home).unwrap().count(), 0);
    }
}
