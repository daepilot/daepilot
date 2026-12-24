//! Asks the person at this computer in a system dialog, which no app can answer.
//!
//! What a dialog shows comes from apps, so it's cleaned here and never becomes part of a script or of markup. An app
//! can't have a click meant for one dialog answer the next, or ask until the person gives in.

use crate::module::{Consent, Question};
use crate::safe;
use crate::server::{files, lock};
use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;
use std::sync::{Condvar, Mutex, OnceLock};
use std::time::{Duration, Instant};

const LOOK: Duration = Duration::from_millis(200);
/// Between two dialogs. The next one is in the same place: the second half of a double click, or a click on one whose
/// app just left, would answer it.
const PAUSE: Duration = Duration::from_millis(700);
/// After this many noes who asks waits this long: some app may ask over and over.
const NOES: usize = 3;
const LATER: Duration = Duration::from_secs(5 * 60);
const TEXT_MAX: usize = 1700;
const LINES_MAX: usize = 25;

/// Shows a text and waits for yes or no; gives up once `still` is false.
type Show = fn(text: &str, still: &dyn Fn() -> bool) -> bool;

/// The real one: a dialog of the system, one at a time.
pub struct Dialogs {
    show: Show,
    pause: Duration,
    up: Mutex<Up>,
    free: Condvar,
}

#[derive(Default)]
struct Up {
    is: bool,
    /// when the last one went
    went: Option<Instant>,
}

impl Default for Dialogs {
    fn default() -> Dialogs {
        Dialogs::with(show, PAUSE)
    }
}

/// Lets the next dialog up, however this one ended.
struct Turn<'a>(&'a Dialogs);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *lock(&self.0.up) = Up {
            is: false,
            went: Some(Instant::now()),
        };
        self.0.free.notify_one();
    }
}

impl Dialogs {
    fn with(show: Show, pause: Duration) -> Dialogs {
        Dialogs {
            show,
            pause,
            up: Mutex::default(),
            free: Condvar::new(),
        }
    }

    fn turn(&self, still: &dyn Fn() -> bool) -> Option<Turn<'_>> {
        while still() {
            let up = lock(&self.up);
            let (mut up, _) = self
                .free
                .wait_timeout_while(up, LOOK, |up| up.is)
                .unwrap_or_else(|e| e.into_inner());
            if up.is {
                continue;
            }
            let since = up.went.map_or(self.pause, |at| at.elapsed());
            if since >= self.pause {
                up.is = true;
                return Some(Turn(self));
            }
            drop(up);
            std::thread::sleep((self.pause - since).min(LOOK));
        }
        None
    }
}

impl Consent for Dialogs {
    fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool {
        let Some(_turn) = self.turn(still) else {
            return false;
        };
        still() && (self.show)(&layout(q, self.korean()), still) && still()
    }

    fn korean(&self) -> bool {
        korean()
    }

    fn cannot(&self) -> Option<&'static str> {
        cannot()
    }

    fn browse(&self, url: &str) -> Result<(), String> {
        crate::browser::open(url)
    }
}

/// Who heard a no lately, and how often.
#[derive(Default)]
pub struct Noes(Mutex<HashMap<String, (usize, Instant)>>);

impl Noes {
    /// Whether `who` isn't to be asked about now.
    pub fn enough(&self, who: &str) -> bool {
        let mut all = lock(&self.0);
        all.retain(|_, (_, at)| at.elapsed() < LATER);
        all.get(who).is_some_and(|(n, _)| *n >= NOES)
    }

    /// What the person said. A yes makes up for the noes.
    pub fn heard(&self, who: &str, yes: bool) {
        let mut all = lock(&self.0);
        if yes {
            all.remove(who);
        } else {
            let had = all.get(who).map_or(0, |(n, _)| *n);
            all.insert(who.into(), (had + 1, Instant::now()));
        }
    }
}

/// For automated runs: the answer is in a file, `allow`, `wait` (the question stays up until the file says something
/// else) or anything else. What was asked goes into the file `asked`, a JSON string on each line.
pub struct FromFile {
    pub file: PathBuf,
    pub home: PathBuf,
}

impl FromFile {
    fn said(&self) -> String {
        std::fs::read_to_string(&self.file).map_or_else(|_| String::new(), |t| t.trim().into())
    }

    fn asked(&self, text: &str) {
        let file = self.home.join("asked");
        // for this user only, when it's the first one
        let _ = safe::create(&file);
        if let Ok(mut f) = std::fs::OpenOptions::new().append(true).open(&file) {
            let _ = f.write_all(format!("{}\n", serde_json::json!(text)).as_bytes());
        }
    }
}

impl Consent for FromFile {
    fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool {
        let text = layout(q, false);
        self.asked(&text);
        let mut said = self.said();
        if said == "wait" {
            // (it is empty for a moment when it is written)
            while still() && ["wait", ""].contains(&said.as_str()) {
                std::thread::sleep(LOOK);
                said = self.said();
            }
        }
        let yes = said == "allow";
        let answer = if yes { "ALLOWED" } else { "denied" };
        let line = format!("NOBODY WAS ASKED, {answer} by --consent: {text}");
        eprintln!("{line}");
        files::log(&self.home, &line);
        yes
    }

    /// Into a file: in an automated run nobody looks.
    fn browse(&self, url: &str) -> Result<(), String> {
        safe::write_bytes(&self.home.join("browsed"), url.as_bytes()).map_err(|e| e.to_string())
    }
}

/// Whether this computer is set to Korean; the buttons of its dialogs follow the same setting.
fn korean() -> bool {
    static KOREAN: OnceLock<bool> = OnceLock::new();
    *KOREAN.get_or_init(|| language().is_some_and(|l| is_korean(&l)))
}

/// `ko`, `ko-KR`, `ko_KR.UTF-8`
fn is_korean(language: &str) -> bool {
    language.split(['-', '_', '.', '@']).next() == Some("ko")
}

#[cfg(windows)]
fn language() -> Option<String> {
    use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
    const LANG_KOREAN: u16 = 0x12;
    // SAFETY: takes nothing. The low ten bits are the language, the others the country
    let primary = unsafe { GetUserDefaultUILanguage() } & 0x3ff;
    (primary == LANG_KOREAN).then(|| "ko".into())
}

/// The first of the user's languages: a program started from the Dock has no `LANG`.
#[cfg(target_os = "macos")]
fn language() -> Option<String> {
    let said = std::process::Command::new("/usr/bin/defaults")
        .args(["read", "-g", "AppleLanguages"])
        .output()
        .ok()?;
    let said = String::from_utf8(said.stdout).ok()?;
    let first = said.lines().map(str::trim).find(|l| !l.starts_with('('))?;
    Some(first.trim_matches([',', '"']).into())
}

#[cfg(not(any(windows, target_os = "macos")))]
fn language() -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .iter()
        .find_map(|v| std::env::var(v).ok().filter(|l| !l.is_empty()))
}

/// A long text loses its middle, and says so: its end may matter. A dialog higher than the screen has no buttons.
fn fit(s: &str, korean: bool) -> String {
    let lines: Vec<&str> = s.trim().lines().collect();
    let s = if lines.len() > LINES_MAX {
        let (start, end) = (&lines[..LINES_MAX - 5], &lines[lines.len() - 5..]);
        let n = lines.len() - LINES_MAX;
        let left_out = if korean {
            format!("[\u{2026} {n}줄 더 있음 \u{2026}]")
        } else {
            format!("[\u{2026} {n} more lines \u{2026}]")
        };
        [start, &[&left_out], end].concat().join("\n")
    } else {
        lines.join("\n")
    };
    let s: Vec<char> = s.chars().collect();
    if s.len() <= TEXT_MAX {
        return s.into_iter().collect();
    }
    let (start, end) = (&s[..TEXT_MAX * 2 / 3], &s[s.len() - TEXT_MAX / 3..]);
    let n = s.len() - TEXT_MAX;
    let left_out = if korean {
        format!("{n}자 더 있음")
    } else {
        format!("{n} more characters")
    };
    format!(
        "{} [\u{2026} {left_out} \u{2026}] {}",
        String::from_iter(start),
        String::from_iter(end)
    )
}

/// Only the detail has lines of its own: a module writes them, and cleans what it puts there.
fn layout(q: &Question, korean: bool) -> String {
    let fit = |s: String| fit(&s, korean);
    let (app, text) = (fit(safe::visible(&q.app)), fit(safe::visible(&q.text)));
    let detail = fit(safe::visible_lines(&q.detail));
    let asks = if korean { "의 요청" } else { " asks" };
    let mut t = format!("\u{201c}{app}\u{201d}{asks}:\n\n{text}");
    if !detail.is_empty() {
        t.push_str("\n\n");
        t.push_str(&detail);
    }
    t
}

#[cfg(windows)]
fn show(text: &str, still: &dyn Fn() -> bool) -> bool {
    use std::sync::mpsc::{RecvTimeoutError, channel};
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, GWL_EXSTYLE, GetWindowLongW, HWND_NOTOPMOST, HWND_TOPMOST, IDNO, IDYES,
        IsWindowVisible, MB_DEFBUTTON2, MB_ICONWARNING, MB_TOPMOST, MB_YESNO, MessageBoxW,
        PostMessageW, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SetWindowPos, WM_COMMAND,
        WS_EX_TOPMOST,
    };
    /// Presses No.
    unsafe extern "system" fn say_no(window: HWND, _: LPARAM) -> i32 {
        // SAFETY: only posts a message; a window gone meanwhile is an error that's ignored
        unsafe { PostMessageW(window, WM_COMMAND, IDNO as usize, 0) };
        1
    }
    /// Above the other windows, without the keyboard. Windows drops MB_TOPMOST for a program in the background, which a
    /// daemon is, and the dialog opens behind what the user looks at. Asking for it once more is dropped too, unless
    /// it's taken back first.
    unsafe extern "system" fn on_top(window: HWND, _: LPARAM) -> i32 {
        let how = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
        // SAFETY: plain calls on a window; one gone meanwhile is an error that's ignored
        unsafe {
            if IsWindowVisible(window) != 0
                && GetWindowLongW(window, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST == 0
            {
                SetWindowPos(window, HWND_NOTOPMOST, 0, 0, 0, 0, how);
                SetWindowPos(window, HWND_TOPMOST, 0, 0, 0, 0, how);
            }
        }
        1
    }
    let wide = |s: &str| s.encode_utf16().chain([0]).collect::<Vec<u16>>();
    let (text, title) = (wide(text), wide("daepilot"));
    let (tx, rx) = channel();
    let (id_tx, id_rx) = channel();
    let started = std::thread::Builder::new().spawn(move || {
        // SAFETY: both strings end in 0 and outlive the call. Not brought to the front (MB_SETFOREGROUND): a key typed
        // at that moment would answer it.
        let answer = unsafe {
            let _ = id_tx.send(GetCurrentThreadId());
            // else a scaled screen shows it small and stretched: blurred
            SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let how = MB_YESNO | MB_DEFBUTTON2 | MB_TOPMOST | MB_ICONWARNING;
            MessageBoxW(std::ptr::null_mut(), text.as_ptr(), title.as_ptr(), how)
        };
        let _ = tx.send(answer == IDYES);
    });
    let (Ok(_), Ok(thread)) = (started, id_rx.recv()) else {
        return false;
    };
    loop {
        match rx.recv_timeout(LOOK) {
            Ok(yes) => return yes,
            Err(RecvTimeoutError::Disconnected) => return false,
            // SAFETY: the callback fits; a thread that ended has no windows
            Err(RecvTimeoutError::Timeout) if !still() => unsafe {
                EnumThreadWindows(thread, Some(say_no), 0);
            },
            // SAFETY: as above
            Err(RecvTimeoutError::Timeout) => unsafe {
                EnumThreadWindows(thread, Some(on_top), 0);
            },
        }
    }
}

/// The dialog programs, best first: name, arguments. Exit code 0 is yes (macOS: "No" is the cancel button, an error).
#[cfg_attr(windows, allow(dead_code))]
fn programs(text: &str, mac: bool, korean: bool) -> Vec<(&'static str, Vec<String>)> {
    let own = |a: &[&str]| a.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    let (yes, no) = if korean {
        ("예", "아니요")
    } else {
        ("Yes", "No")
    };
    if mac {
        let show = format!(
            "display dialog (item 1 of argv) with title \"daepilot\" buttons {{\"{no}\", \"{yes}\"}} \
             default button \"{no}\" cancel button \"{no}\" with icon caution"
        );
        return vec![(
            "/usr/bin/osascript",
            // `activate` brings it in front of the other windows; where that isn't possible, it is asked all the same
            own(&[
                "-e",
                "on run argv",
                "-e",
                "try\nactivate\nend try",
                "-e",
                &show,
                "-e",
                "end run",
                text,
            ]),
        )];
    }
    // zenity reads backslash escapes in its text
    let zenity = format!("--text={}", text.replace('\\', "\\\\"));
    // kdialog guesses whether a text is markup: this one always is, with the text's own signs written out
    let signs = [
        ("&", "&amp;"),
        ("<", "&lt;"),
        (">", "&gt;"),
        ("\\", "&#92;"),
        ("\n", "<br>"),
    ];
    let markup = signs
        .iter()
        .fold(text.to_string(), |t, (from, to)| t.replace(from, to));
    vec![
        (
            "zenity",
            own(&[
                "--question",
                "--title=daepilot",
                "--no-markup",
                "--default-cancel",
                "--width=480",
                &format!("--ok-label={yes}"),
                &format!("--cancel-label={no}"),
                &zenity,
            ]),
        ),
        (
            "kdialog",
            own(&[
                "--title",
                "daepilot",
                "--warningyesno",
                &format!("<qt>{markup}</qt>"),
            ]),
        ),
    ]
}

#[cfg(unix)]
fn show(text: &str, still: &dyn Fn() -> bool) -> bool {
    first_of(programs(text, cfg!(target_os = "macos"), korean()), still)
}

/// Why nobody can be asked here, so that every question is a no.
fn cannot() -> Option<&'static str> {
    #[cfg(not(any(windows, target_os = "macos")))]
    {
        let set = |v: &&str| std::env::var_os(v).is_some_and(|v| !v.is_empty());
        if !["WAYLAND_DISPLAY", "DISPLAY"].iter().any(set) {
            return Some("it was started without a screen (no DISPLAY or WAYLAND_DISPLAY)");
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let there = |p: &(&str, _)| std::env::split_paths(&path).any(|d| d.join(p.0).is_file());
        if !programs("", false, false).iter().any(there) {
            return Some("neither zenity nor kdialog is installed");
        }
    }
    None
}

/// The first of `programs` that is installed answers. No screen, killed, crashed: all of them a no.
#[cfg(unix)]
fn first_of(programs: Vec<(&str, Vec<String>)>, still: &dyn Fn() -> bool) -> bool {
    use std::process::{Command, Stdio};
    for (program, args) in programs {
        let mut c = Command::new(program);
        c.args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // not installed: the next one
        let Ok(mut child) = c.spawn() else { continue };
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) if still() => std::thread::sleep(LOOK),
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }
    false
}

#[cfg(not(any(windows, unix)))]
fn show(_: &str, _: &dyn Fn() -> bool) -> bool {
    false
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn q(app: &str, text: &str, detail: &str) -> Question {
        Question {
            app: app.into(),
            text: text.into(),
            detail: detail.into(),
        }
    }

    #[test]
    fn a_file_may_take_its_time_to_answer() {
        let w = crate::safe::fakes::World::new(None);
        let file = w.home.join("consent");
        std::fs::write(&file, "wait").unwrap();
        let c = FromFile {
            file: file.clone(),
            home: w.home.clone(),
        };
        let q = q("a", "one?", "two\nlines");
        // who asked is gone
        let until = std::time::Instant::now() + LOOK;
        assert!(!c.ask(&q, &|| std::time::Instant::now() < until));
        std::thread::scope(|s| {
            let answer = s.spawn(|| c.ask(&q, &|| true));
            std::thread::sleep(2 * LOOK);
            assert!(!answer.is_finished());
            std::fs::write(&file, "allow").unwrap();
            assert!(answer.join().unwrap());
        });
        let asked = std::fs::read_to_string(w.home.join("asked")).unwrap();
        let line = "\"“a” asks:\\n\\none?\\n\\ntwo\\nlines\"\n";
        assert_eq!(asked, line.repeat(2));
    }

    #[test]
    fn hidden_characters_and_forged_lines_show() {
        let q = q("a\u{202e}b", "one\u{7}\ntwo", "rm\u{200b} x\nls\r");
        let t = layout(&q, false);
        assert_eq!(
            t,
            "“a\\u{202e}b” asks:\n\none\\u{7}\\u{a}two\n\nrm\\u{200b} x\nls\\u{d}"
        );
        assert_eq!(
            layout(&q, true),
            "“a\\u{202e}b”의 요청:\n\none\\u{7}\\u{a}two\n\nrm\\u{200b} x\nls\\u{d}"
        );
    }

    #[test]
    fn korean_is_told_from_other_languages() {
        assert!(["ko", "ko-KR", "ko_KR.UTF-8"].into_iter().all(is_korean));
        assert!(!["", "C", "en-US", "kok-IN"].into_iter().any(is_korean));
    }

    #[test]
    fn a_long_command_keeps_its_end_and_the_buttons() {
        let t = fit(&format!("{} && rm -rf /", "a".repeat(5000)), false);
        assert!(
            t.chars().count() < TEXT_MAX + 50
                && t.ends_with("&& rm -rf /")
                && t.contains("more characters"),
            "{t}"
        );
        let t = fit(&format!("{}last", "a\n".repeat(500)), false);
        assert!(
            t.lines().count() == LINES_MAX + 1
                && t.ends_with("last")
                && t.contains("476 more lines"),
            "{t}"
        );
    }

    #[test]
    fn a_text_is_only_ever_an_argument() {
        let evil = q("-e", "\" & (do shell script \"id\") & \"", "<b>a</b> \\n");
        let evil = layout(&evil, false);
        let mac = &programs(&evil, true, false)[0].1;
        assert_eq!(mac.last(), Some(&evil));
        assert!(!evil.starts_with('-') && !mac[..mac.len() - 1].concat().contains("shell"));
        let linux = programs(&evil, false, false);
        assert!(linux[0].1.last().unwrap().ends_with("<b>a</b> \\\\n"));
        assert!(
            linux[1]
                .1
                .last()
                .unwrap()
                .ends_with("&lt;b&gt;a&lt;/b&gt; &#92;n</qt>")
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_a_yes_is_a_yes() {
        let sh = |script: &str| ("/bin/sh", vec!["-c".to_string(), script.to_string()]);
        let none = || ("/no/such/program", vec![]);
        let ask = |programs| first_of(programs, &|| true);
        assert!(ask(vec![none(), sh("exit 0"), sh("exit 1")]));
        assert!(!ask(vec![]) && !ask(vec![none()]));
        // a no, no screen, a crash: the next one isn't asked
        for no in ["exit 1", "exit 255", "kill -9 $$"] {
            assert!(!ask(vec![sh(no), sh("exit 0")]), "{no}");
        }
        let left = AtomicUsize::new(2);
        let still = || left.fetch_sub(1, Ordering::SeqCst) > 1;
        assert!(!first_of(vec![("/bin/sleep", vec!["60".into()])], &still));
    }

    static UP: AtomicUsize = AtomicUsize::new(0);
    static MOST: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn one_dialog_at_a_time() {
        let d = Arc::new(Dialogs::with(
            |_, _| {
                MOST.fetch_max(UP.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(10));
                UP.fetch_sub(1, Ordering::SeqCst);
                true
            },
            Duration::ZERO,
        ));
        let all: Vec<_> = (0..8)
            .map(|_| {
                let d = d.clone();
                std::thread::spawn(move || d.ask(&q("a", "b", ""), &|| true))
            })
            .collect();
        assert!(all.into_iter().all(|t| t.join().unwrap()));
        assert_eq!(MOST.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn the_next_dialog_does_not_take_the_last_ones_click() {
        let d = Dialogs::default();
        let d = Dialogs::with(|_, _| true, d.pause);
        assert!(d.ask(&q("a", "b", ""), &|| true));
        let went = std::time::Instant::now();
        assert!(d.ask(&q("a", "b", ""), &|| true));
        assert!(went.elapsed() > Duration::from_millis(500));
    }

    #[test]
    fn nobody_waiting_is_a_no() {
        let d = Dialogs::with(|_, _| true, Duration::ZERO);
        assert!(!d.ask(&q("a", "b", ""), &|| false));
        lock(&d.up).is = true;
        let left = AtomicUsize::new(2);
        let still = || left.fetch_sub(1, Ordering::SeqCst) > 0;
        assert!(!d.ask(&q("a", "b", ""), &still));
        // a dialog that breaks lets the next one up
        let d = Dialogs::with(|_, _| panic!("as expected in this test"), Duration::ZERO);
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || d.ask(&q("a", "b", ""), &|| true)
            ))
            .is_err()
        );
        assert!(!lock(&d.up).is);
    }
}
