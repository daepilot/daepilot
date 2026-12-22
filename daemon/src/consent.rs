//! Asks the person at this computer in a system dialog, which no app can answer.
//!
//! What a dialog shows comes from apps, so it's cleaned here and never becomes part of a script or of markup.

use crate::module::{Consent, Question};
use crate::safe;
use crate::server::{files, lock};
use std::path::PathBuf;
use std::sync::{Condvar, Mutex};
use std::time::Duration;

const LOOK: Duration = Duration::from_millis(200);
const TEXT_MAX: usize = 1700;
const LINES_MAX: usize = 25;

/// Shows a text and waits for yes or no; gives up once `still` is false.
type Show = fn(text: &str, still: &dyn Fn() -> bool) -> bool;

/// The real one: a dialog of the system, one at a time.
pub struct Dialogs {
    show: Show,
    up: Mutex<bool>,
    free: Condvar,
}

impl Default for Dialogs {
    fn default() -> Dialogs {
        Dialogs::with(show)
    }
}

/// Lets the next dialog up, however this one ended.
struct Turn<'a>(&'a Dialogs);

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *lock(&self.0.up) = false;
        self.0.free.notify_one();
    }
}

impl Dialogs {
    fn with(show: Show) -> Dialogs {
        Dialogs {
            show,
            up: Mutex::new(false),
            free: Condvar::new(),
        }
    }

    fn turn(&self, still: &dyn Fn() -> bool) -> Option<Turn<'_>> {
        while still() {
            let up = lock(&self.up);
            let (mut up, _) = self
                .free
                .wait_timeout_while(up, LOOK, |up| *up)
                .unwrap_or_else(|e| e.into_inner());
            if !*up {
                *up = true;
                return Some(Turn(self));
            }
        }
        None
    }
}

impl Consent for Dialogs {
    fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool {
        let Some(_turn) = self.turn(still) else {
            return false;
        };
        still() && (self.show)(&layout(q), still) && still()
    }
}

/// For automated runs: the answer is in a file, `allow` or anything else. Only `daemon run --consent` makes one.
pub struct FromFile {
    pub file: PathBuf,
    pub home: PathBuf,
}

impl Consent for FromFile {
    fn ask(&self, q: &Question, _: &dyn Fn() -> bool) -> bool {
        let yes = std::fs::read_to_string(&self.file).is_ok_and(|t| t.trim() == "allow");
        let answer = if yes { "ALLOWED" } else { "denied" };
        let line = format!("NOBODY WAS ASKED, {answer} by --consent: {}", layout(q));
        eprintln!("{line}");
        files::log(&self.home, &line);
        yes
    }
}

/// A long text loses its middle, and says so: its end may matter. A dialog higher than the screen has no buttons.
fn fit(s: &str) -> String {
    let lines: Vec<&str> = s.trim().lines().collect();
    let s = if lines.len() > LINES_MAX {
        let (start, end) = (&lines[..LINES_MAX - 5], &lines[lines.len() - 5..]);
        let left_out = format!("[\u{2026} {} more lines \u{2026}]", lines.len() - LINES_MAX);
        [start, &[&left_out], end].concat().join("\n")
    } else {
        lines.join("\n")
    };
    let s: Vec<char> = s.chars().collect();
    if s.len() <= TEXT_MAX {
        return s.into_iter().collect();
    }
    let (start, end) = (&s[..TEXT_MAX * 2 / 3], &s[s.len() - TEXT_MAX / 3..]);
    let left_out = s.len() - TEXT_MAX;
    format!(
        "{} [\u{2026} {left_out} more characters \u{2026}] {}",
        String::from_iter(start),
        String::from_iter(end)
    )
}

/// Only the detail has lines of its own: a module writes them, and cleans what it puts there.
fn layout(q: &Question) -> String {
    let (app, text) = (fit(&safe::visible(&q.app)), fit(&safe::visible(&q.text)));
    let detail = fit(&safe::visible_lines(&q.detail));
    let mut t = format!("\u{201c}{app}\u{201d} asks:\n\n{text}");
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
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        EnumThreadWindows, IDNO, IDYES, MB_DEFBUTTON2, MB_ICONWARNING, MB_TOPMOST, MB_YESNO,
        MessageBoxW, PostMessageW, WM_COMMAND,
    };
    /// Presses No.
    unsafe extern "system" fn say_no(window: HWND, _: LPARAM) -> i32 {
        // SAFETY: only posts a message; a window gone meanwhile is an error that's ignored
        unsafe { PostMessageW(window, WM_COMMAND, IDNO as usize, 0) };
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
            Err(RecvTimeoutError::Timeout) => {}
        }
    }
}

/// The dialog programs, best first: name, arguments. Exit code 0 is yes (macOS: "No" is the cancel button, an error).
#[cfg_attr(windows, allow(dead_code))]
fn programs(text: &str, mac: bool) -> Vec<(&'static str, Vec<String>)> {
    let own = |a: &[&str]| a.iter().map(|a| a.to_string()).collect::<Vec<_>>();
    if mac {
        let show = "display dialog (item 1 of argv) with title \"daepilot\" buttons {\"No\", \"Yes\"} \
                    default button \"No\" cancel button \"No\" with icon caution";
        return vec![(
            "/usr/bin/osascript",
            own(&["-e", "on run argv", "-e", show, "-e", "end run", text]),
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
                "--ok-label=Yes",
                "--cancel-label=No",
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
    use std::process::{Command, Stdio};
    for (program, args) in programs(text, cfg!(target_os = "macos")) {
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
    fn hidden_characters_and_forged_lines_show() {
        let t = layout(&q("a\u{202e}b", "one\u{7}\ntwo", "rm\u{200b} x\nls\r"));
        assert_eq!(
            t,
            "“a\\u{202e}b” asks:\n\none\\u{7}\\u{a}two\n\nrm\\u{200b} x\nls\\u{d}"
        );
    }

    #[test]
    fn a_long_command_keeps_its_end_and_the_buttons() {
        let t = fit(&format!("{} && rm -rf /", "a".repeat(5000)));
        assert!(
            t.chars().count() < TEXT_MAX + 50
                && t.ends_with("&& rm -rf /")
                && t.contains("more characters"),
            "{t}"
        );
        let t = fit(&format!("{}last", "a\n".repeat(500)));
        assert!(
            t.lines().count() == LINES_MAX + 1
                && t.ends_with("last")
                && t.contains("476 more lines"),
            "{t}"
        );
    }

    #[test]
    fn a_text_is_only_ever_an_argument() {
        let evil = layout(&q(
            "-e",
            "\" & (do shell script \"id\") & \"",
            "<b>a</b> \\n",
        ));
        let mac = &programs(&evil, true)[0].1;
        assert_eq!(mac.last(), Some(&evil));
        assert!(!evil.starts_with('-') && !mac[..mac.len() - 1].concat().contains("shell"));
        let linux = programs(&evil, false);
        assert!(linux[0].1.last().unwrap().ends_with("<b>a</b> \\\\n"));
        assert!(
            linux[1]
                .1
                .last()
                .unwrap()
                .ends_with("&lt;b&gt;a&lt;/b&gt; &#92;n</qt>")
        );
    }

    static UP: AtomicUsize = AtomicUsize::new(0);
    static MOST: AtomicUsize = AtomicUsize::new(0);

    #[test]
    fn one_dialog_at_a_time() {
        let d = Arc::new(Dialogs::with(|_, _| {
            MOST.fetch_max(UP.fetch_add(1, Ordering::SeqCst) + 1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(10));
            UP.fetch_sub(1, Ordering::SeqCst);
            true
        }));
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
    fn nobody_waiting_is_a_no() {
        let d = Dialogs::with(|_, _| true);
        assert!(!d.ask(&q("a", "b", ""), &|| false));
        *lock(&d.up) = true;
        let left = AtomicUsize::new(2);
        let still = || left.fetch_sub(1, Ordering::SeqCst) > 0;
        assert!(!d.ask(&q("a", "b", ""), &still));
        // a dialog that breaks lets the next one up
        let d = Dialogs::with(|_, _| panic!("as expected in this test"));
        assert!(
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(
                || d.ask(&q("a", "b", ""), &|| true)
            ))
            .is_err()
        );
        assert!(!*lock(&d.up));
    }
}
