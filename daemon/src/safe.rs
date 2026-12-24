//! Small things approvals, extensions and remote devices share: tokens, private files, text that can be shown.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use daepilot_protocol::Failure;
pub use daepilot_protocol::{proof, same};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::fs::File;
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

/// `N` bytes nobody can guess. No random source, no secret: that's the end, never a weaker one.
pub fn random<const N: usize>() -> [u8; N] {
    let mut b = [0; N];
    getrandom::fill(&mut b).expect("the system gives random numbers");
    b
}

/// A new token: 256 bits.
pub fn token() -> String {
    URL_SAFE_NO_PAD.encode(random::<32>())
}

/// A new id: unique, not a secret.
pub fn id() -> String {
    hex(&random::<8>())
}

/// What is kept of a token. No salt and no slow hash: a token is random, not a password.
pub fn hash(token: &str) -> String {
    hex(&Sha256::digest(token.as_bytes()))
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `s` with nothing in it that changes how the rest is read: line breaks, control characters, invisible ones and
/// those that turn the direction of the text are written out.
pub fn visible(s: &str) -> String {
    s.chars().fold(String::new(), |mut out, c| {
        let hidden = c.is_control()
            || matches!(c, '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{17b4}' | '\u{17b5}' | '\u{180b}'..='\u{180f}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{2800}' | '\u{3164}' | '\u{fe00}'..='\u{fe0d}' | '\u{feff}' | '\u{ffa0}' | '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}' | '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e0fff}');
        if hidden { out.extend(c.escape_unicode()) } else { out.push(c) }
        out
    })
}

/// `visible`, but its line breaks stay.
pub fn visible_lines(s: &str) -> String {
    s.split('\n').map(visible).collect::<Vec<_>>().join("\n")
}

/// What a program wrote for people. A line that isn't UTF-8 is taken as text in the code page of this Windows' consoles:
/// `cmd.exe` writes so, among lines of others that don't.
pub fn said(bytes: &[u8]) -> String {
    let lines = bytes.split(|b| *b == b'\n').map(|line| {
        #[cfg(windows)]
        // (one that only stops in the middle of a character is UTF-8)
        if std::str::from_utf8(line).is_err_and(|e| e.error_len().is_some())
            && let Some(text) = of_console(line)
        {
            return text;
        }
        String::from_utf8_lossy(line).into_owned()
    });
    lines.collect::<Vec<_>>().join("\n")
}

/// None: it isn't text in that code page either.
#[cfg(windows)]
fn of_console(line: &[u8]) -> Option<String> {
    use windows_sys::Win32::Globalization::{CP_OEMCP, MB_ERR_INVALID_CHARS, MultiByteToWideChar};
    // no code page has characters with more units than bytes
    let mut wide = vec![0u16; line.len()];
    let len = i32::try_from(line.len()).ok()?;
    let (from, to) = (line.as_ptr(), wide.as_mut_ptr());
    // SAFETY: both are ours, and `len` long
    let n = unsafe { MultiByteToWideChar(CP_OEMCP, MB_ERR_INVALID_CHARS, from, len, to, len) };
    (n > 0).then(|| String::from_utf16_lossy(&wide[..n as usize]))
}

/// Writes `value` as JSON, whole or not at all, readable by this user only.
pub fn write(path: &Path, value: &impl Serialize) -> Result<(), Failure> {
    serde_json::to_vec_pretty(value)
        .map_err(std::io::Error::from)
        .and_then(|b| write_bytes(path, &b))
        .map_err(|e| Failure::internal(format!("{} can't be written: {e}", path.display())))
}

/// `write`, as it is.
pub fn write_bytes(path: &Path, data: &[u8]) -> std::io::Result<()> {
    let new = path.with_extension(format!("{}.tmp", id()));
    let done = (|| {
        let mut f = private::file(&new)?;
        std::io::Write::write_all(&mut f, data)?;
        f.sync_all()?;
        drop(f);
        // Windows refuses while a reader or a virus scanner has the old one open
        let mut tries = 0;
        loop {
            match std::fs::rename(&new, path) {
                Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied && tries < 20 => {
                    tries += 1;
                    std::thread::sleep(std::time::Duration::from_millis(10));
                }
                r => return r,
            }
        }
    })();
    if done.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    done
}

/// A new file for this user only. There already: an error.
pub fn create(path: &Path) -> std::io::Result<File> {
    private::file(path)
}

/// A folder for this user only, what is made in it too. One that is there stays as it is: it may be the user's own.
pub fn create_dir(path: &Path) -> std::io::Result<()> {
    if path.is_dir() {
        return Ok(());
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    match private::dir(path) {
        Err(_) if path.is_dir() => Ok(()),
        r => r,
    }
}

#[cfg(unix)]
mod private {
    use std::fs::{DirBuilder, File, OpenOptions};
    use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
    use std::path::Path;

    pub fn file(path: &Path) -> std::io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }

    pub fn dir(path: &Path) -> std::io::Result<()> {
        DirBuilder::new().mode(0o700).create(path)
    }
}

/// Access is given at creation, to this user, SYSTEM and administrators, and nothing is inherited: folders of the
/// user can be open to other local accounts.
#[cfg(windows)]
mod private {
    use std::ffi::c_void;
    use std::fs::File;
    use std::io::{Error, Result};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::{
        GetTokenInformation, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    /// Memory the system gave, freed with it.
    pub struct Local(pub *mut c_void);

    impl Drop for Local {
        fn drop(&mut self) {
            // SAFETY: from a call that says to free it with LocalFree; once
            unsafe { LocalFree(self.0) };
        }
    }

    pub fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain([0]).collect()
    }

    /// # Safety
    /// `s` points to UTF-16 that ends in 0.
    pub unsafe fn text(s: *const u16) -> String {
        // SAFETY: as the caller says
        unsafe {
            let len = (0..).take_while(|i| *s.add(*i) != 0).count();
            String::from_utf16_lossy(std::slice::from_raw_parts(s, len))
        }
    }

    fn ok(r: i32) -> Result<()> {
        if r == 0 {
            Err(Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// The SID of the user this process runs as.
    pub fn user() -> Result<String> {
        // SAFETY: each pointer is to a local of the right type; the buffer is aligned for TOKEN_USER and as long as said
        unsafe {
            let mut token = null_mut();
            ok(OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_QUERY,
                &mut token,
            ))?;
            let token = OwnedHandle::from_raw_handle(token);
            let mut buf = [0u64; 32];
            let mut len = 0;
            let size = size_of_val(&buf) as u32;
            ok(GetTokenInformation(
                token.as_raw_handle(),
                TokenUser,
                buf.as_mut_ptr().cast(),
                size,
                &mut len,
            ))?;
            let sid = (*buf.as_ptr().cast::<TOKEN_USER>()).User.Sid;
            let mut s = null_mut();
            ok(ConvertSidToStringSidW(sid, &mut s))?;
            let s = Local(s.cast());
            Ok(text(s.0.cast()))
        }
    }

    /// Calls `f` with the access for something new. `flags`: whether what is made in it gets the same.
    fn with<T>(flags: &str, f: impl FnOnce(&SECURITY_ATTRIBUTES) -> Result<T>) -> Result<T> {
        let user = user()?;
        let sddl = format!("D:P(A;{flags};FA;;;SY)(A;{flags};FA;;;BA)(A;{flags};FA;;;{user})");
        let mut d = null_mut();
        // SAFETY: the string ends in 0; `d` is a local
        ok(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(sddl.as_ref()).as_ptr(),
                SDDL_REVISION_1,
                &mut d,
                null_mut(),
            )
        })?;
        let d = Local(d);
        f(&SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: d.0,
            bInheritHandle: 0,
        })
    }

    pub fn file(path: &Path) -> Result<File> {
        with("", |access| {
            let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
            let path = wide(path.as_os_str());
            // SAFETY: the path ends in 0, `access` outlives the call, and the handle is ours alone
            unsafe {
                let h = CreateFileW(
                    path.as_ptr(),
                    GENERIC_WRITE,
                    share,
                    access,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_NORMAL,
                    null_mut(),
                );
                if h == INVALID_HANDLE_VALUE {
                    return Err(Error::last_os_error());
                }
                Ok(File::from_raw_handle(h))
            }
        })
    }

    pub fn dir(path: &Path) -> Result<()> {
        // SAFETY: the path ends in 0 and `access` outlives the call
        with("OICI", |access| {
            ok(unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), access) })
        })
    }

    /// Who may do what with a file or folder, as SDDL.
    #[cfg(test)]
    pub fn access(path: &Path) -> String {
        use windows_sys::Win32::Security::Authorization::{
            ConvertSecurityDescriptorToStringSecurityDescriptorW, GetNamedSecurityInfoW,
            SE_FILE_OBJECT,
        };
        use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
        let (mut d, mut s) = (null_mut(), null_mut());
        // SAFETY: the path ends in 0; what isn't wanted is null; both results are freed
        unsafe {
            let what = DACL_SECURITY_INFORMATION;
            let path = wide(path.as_os_str());
            let none = null_mut();
            let r = GetNamedSecurityInfoW(
                path.as_ptr(),
                SE_FILE_OBJECT,
                what,
                none,
                none,
                null_mut(),
                null_mut(),
                &mut d,
            );
            assert_eq!(r, 0);
            let d = Local(d);
            let r = ConvertSecurityDescriptorToStringSecurityDescriptorW(
                d.0,
                SDDL_REVISION_1,
                what,
                &mut s,
                null_mut(),
            );
            assert_ne!(r, 0);
            let s = Local(s.cast());
            text(s.0.cast())
        }
    }
}

/// None: not there, or not readable as a `T`.
pub fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// What a method is given. The error names the part that is wrong.
pub fn params<T: DeserializeOwned>(params: Value) -> Result<T, Failure> {
    serde_path_to_error::deserialize(params).map_err(|e| {
        let at = e.path().to_string();
        let why = e.into_inner();
        Failure::invalid(match at.as_str() {
            "." => why.to_string(),
            _ => format!("{at}: {why}"),
        })
    })
}

/// JSON as others write it. JavaScript cuts text between the halves of a character, and writes the half that is left as
/// it is; that isn't text, so it is read as U+FFFD, as everywhere where text becomes bytes.
pub fn json(bytes: &[u8]) -> serde_json::Result<Value> {
    serde_json::from_slice(bytes).or_else(|e| serde_json::from_slice(&whole(bytes)).map_err(|_| e))
}

/// `json` with each half of a surrogate pair that stands alone replaced.
fn whole(json: &[u8]) -> Vec<u8> {
    let unit = |at: usize| {
        let hex = json.get(at..at + 6)?.strip_prefix(b"\\u")?;
        u16::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok()
    };
    let mut out = Vec::with_capacity(json.len());
    let mut at = 0;
    while let Some(&b) = json.get(at) {
        let long = match (b, unit(at)) {
            (b'\\', Some(0xd800..=0xdbff)) if matches!(unit(at + 6), Some(0xdc00..=0xdfff)) => 12,
            (b'\\', Some(0xd800..=0xdfff)) => {
                out.extend(b"\\ufffd");
                at += 6;
                continue;
            }
            // an escaped backslash isn't the start of what follows it
            (b'\\', _) => 2,
            _ => 1,
        };
        out.extend(json.iter().skip(at).take(long));
        at += long;
    }
    String::from_utf8_lossy(&out).into_owned().into_bytes()
}

/// Stand-ins for the server, for the tests of approvals, extensions and remote.
#[cfg(test)]
pub mod fakes {
    use crate::module::*;
    use daepilot_protocol::{ErrorKind, Failure, Grant};
    use serde_json::{Value, json};
    use std::collections::HashMap;
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    /// (app, needs, event, params)
    type Event = (String, Option<Grant>, String, Value);

    #[derive(Default)]
    pub struct Out {
        pub apps: Mutex<HashMap<String, Vec<Grant>>>,
        pub events: Mutex<Vec<Event>>,
        /// (conn, method, params, max)
        pub requests: Mutex<Vec<(u64, String, Value, Duration)>>,
        pub closed: Mutex<Vec<u64>>,
        /// what each of `closed` was closed with
        pub codes: Mutex<Vec<u16>>,
        pub forgotten: Mutex<Vec<String>>,
        /// extensions whose grants were told
        pub changed: Mutex<Vec<(String, Vec<Grant>)>>,
        /// pings each connection didn't answer
        pub unanswered: Mutex<HashMap<u64, u32>>,
        /// connections that refuse every request with this, or never answer
        pub refuse: Mutex<HashMap<u64, Option<Failure>>>,
    }

    impl Out {
        pub fn grant(&self, app: &str, grants: &[Grant]) {
            self.apps
                .lock()
                .unwrap()
                .insert(app.into(), grants.to_vec());
        }
        pub fn seen(&self, event: &str) -> Vec<Value> {
            self.events
                .lock()
                .unwrap()
                .iter()
                .filter(|e| e.2 == event)
                .map(|e| e.3.clone())
                .collect()
        }
    }

    impl Outbox for Out {
        fn to_conn(&self, _: u64, _: &str, _: Value) -> bool {
            true
        }
        fn to_app(&self, app: &str, needs: Option<Grant>, event: &str, params: Value) -> usize {
            self.events
                .lock()
                .unwrap()
                .push((app.into(), needs, event.into(), params));
            1
        }
        fn request(
            &self,
            conn: u64,
            method: &str,
            params: Value,
            max: Duration,
        ) -> Result<Value, Failure> {
            self.requests
                .lock()
                .unwrap()
                .push((conn, method.into(), params, max));
            let refuses = self.refuse.lock().unwrap().get(&conn).cloned();
            match refuses {
                Some(Some(failure)) => Err(failure),
                Some(None) => {
                    std::thread::sleep(max);
                    Err(Failure::new(ErrorKind::Timeout, "no answer"))
                }
                None => Ok(json!({ "answered": conn })),
            }
        }
        fn close(&self, conn: u64) {
            self.close_with(conn, 1000);
        }
        fn close_with(&self, conn: u64, code: u16) {
            self.closed.lock().unwrap().push(conn);
            self.codes.lock().unwrap().push(code);
        }
        fn is_open(&self, conn: u64) -> bool {
            !self.closed.lock().unwrap().contains(&conn)
        }
        fn unanswered(&self, conn: u64) -> u32 {
            let all = self.unanswered.lock().unwrap();
            all.get(&conn).copied().unwrap_or(0)
        }
        fn connections(&self, _: &str) -> usize {
            0
        }
        fn app(&self, app: &str) -> Option<(String, Vec<Grant>)> {
            self.apps
                .lock()
                .unwrap()
                .get(app)
                .map(|g| (format!("The {app} app"), g.clone()))
        }
        fn forget(&self, app: &str) {
            self.forgotten.lock().unwrap().push(app.into());
        }
        fn changed(&self, app: &str, now: &[Grant]) {
            self.changed.lock().unwrap().push((app.into(), now.into()));
        }
    }

    /// The person: says `yes`, or thinks for as long as somebody waits (None).
    pub struct Person {
        pub yes: Mutex<Option<bool>>,
        /// (app, text, detail)
        pub asked: Mutex<Vec<(String, String, String)>>,
    }

    impl Consent for Person {
        fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool {
            self.asked
                .lock()
                .unwrap()
                .push((q.app.clone(), q.text.clone(), q.detail.clone()));
            while still() {
                if let Some(yes) = *self.yes.lock().unwrap() {
                    return yes;
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            false
        }
    }

    /// Lets everybody read a folder and what is made in it, as one of the user's may.
    #[cfg(windows)]
    pub fn open_to_all(dir: &std::path::Path) {
        let icacls = std::process::Command::new("icacls")
            .arg(dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .output();
        assert!(icacls.unwrap().status.success());
        assert!(is_open_to_all(dir));
    }

    #[cfg(windows)]
    pub fn is_open_to_all(path: &std::path::Path) -> bool {
        super::private::access(path).contains(";;;WD)")
    }

    /// A temporary `DAEPILOT_HOME`, gone with the test.
    pub struct World {
        pub out: Arc<Out>,
        pub person: Arc<Person>,
        pub home: PathBuf,
    }

    impl World {
        pub fn new(yes: Option<bool>) -> World {
            let home = std::env::temp_dir().join(format!("daepilot-test-{}", super::id()));
            std::fs::create_dir_all(&home).unwrap();
            World {
                out: Arc::default(),
                person: Arc::new(Person {
                    yes: Mutex::new(yes),
                    asked: Mutex::default(),
                }),
                home,
            }
        }
        pub fn ctx(&self) -> Ctx {
            Ctx {
                home: self.home.clone(),
                out: self.out.clone(),
                consent: self.person.clone(),
            }
        }
        pub fn asked(&self) -> usize {
            self.person.asked.lock().unwrap().len()
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.home);
        }
    }

    pub fn caller(conn: u64, app: &str, grants: &[Grant]) -> Caller {
        Caller {
            conn,
            app: app.into(),
            kind: Kind::App,
            grants: grants.to_vec(),
        }
    }

    pub fn cli(conn: u64) -> Caller {
        Caller {
            conn,
            app: String::new(),
            kind: Kind::Cli,
            grants: vec![Grant::Extension, Grant::Remote],
        }
    }

    /// Waits until `is`, or fails the test.
    #[track_caller]
    pub fn until(what: &str, is: impl Fn() -> bool) {
        let started = Instant::now();
        while !is() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "never happened: {what}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn what_a_program_said() {
        let whole = "한 줄\r\n\u{1f600}\n";
        assert_eq!(said(whole.as_bytes()), whole);
        assert_eq!(said(&"한글".as_bytes()[..5]), "한\u{fffd}");
        // a line of another kind changes nothing about those around it
        let mixed = said(&["가\n".as_bytes(), b"a\xff\xff", "\n나".as_bytes()].concat());
        assert!(
            mixed.starts_with("가\na") && mixed.ends_with("\n나"),
            "{mixed}"
        );
    }

    #[test]
    fn half_a_character_is_read_as_a_mark() {
        for (json, text) in [
            (
                r#""\ud83d\ude00 \u00e9 \\ud83d""#,
                "\u{1f600} \u{e9} \\ud83d",
            ),
            (r#""a\ud83d""#, "a\u{fffd}"),
            (r#""\ude00\ud83d\ud83d\ude00""#, "\u{fffd}\u{fffd}\u{1f600}"),
            (r#""\uD83Dx\n\\\udc00\"""#, "\u{fffd}x\n\\\u{fffd}\""),
        ] {
            assert_eq!(super::json(json.as_bytes()).unwrap(), text, "{json}");
        }
        assert_eq!(super::json(b"\"a\xff\"").unwrap(), "a\u{fffd}");
        for broken in ["", "{", r#""\ud83d"#, r#""\ud8"#, r#""\x""#] {
            assert!(super::json(broken.as_bytes()).is_err(), "{broken}");
        }
    }

    #[test]
    fn tokens_differ_and_compare() {
        let (a, b) = (token(), token());
        assert!(a != b && a.len() == 43);
        assert!(same(&a, &a.clone()) && !same(&a, &b) && !same(&a, &a[1..]) && !same("", &a));
        assert_eq!(
            hash("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }

    #[test]
    fn hidden_characters_are_written_out() {
        assert_eq!(
            visible("rm\u{202e}\n x\u{200b}é한"),
            "rm\\u{202e}\\u{a} x\\u{200b}é한"
        );
        for c in "\u{34f}\u{17b4}\u{180b}\u{180f}\u{2800}\u{fe00}\u{fff9}\u{1bca0}\u{1d173}".chars()
        {
            assert_ne!(visible(&c.to_string()), c.to_string(), "{c:?}");
        }
        // (what makes a heart red says nothing)
        assert_eq!(visible("❤\u{fe0f}"), "❤\u{fe0f}");
    }

    #[test]
    fn a_file_is_replaced_whole() {
        let w = fakes::World::new(None);
        let p = w.home.join("a.json");
        write(&p, &vec![1, 2]).unwrap();
        write(&p, &vec![3]).unwrap();
        assert_eq!(read::<Vec<u8>>(&p), Some(vec![3]));
        assert_eq!(std::fs::read_dir(&w.home).unwrap().count(), 1);
        assert_eq!(read::<Vec<u8>>(&w.home.join("none")), None);
    }

    /// Only the user, SYSTEM and administrators, whatever the folder around it allows.
    #[cfg(windows)]
    #[test]
    fn files_are_for_this_user_only() {
        let w = fakes::World::new(None);
        let mut me = private::user().unwrap();
        if me.starts_with("S-1-5-21-") && me.ends_with("-500") {
            // how Windows writes the built-in administrator, whom GitHub's machines run this as
            me = "LA".into();
        }
        let check = |p: &Path, flags: &str, whole: bool| {
            let is = private::access(p);
            let aces: Vec<&str> = is
                .split('(')
                .skip(1)
                .map(|a| a.trim_end_matches(')'))
                .collect();
            assert!(!whole || is.starts_with("D:P"), "{is}");
            assert_eq!(aces.len(), 3, "{is}");
            for (ace, who) in aces.iter().zip(["SY", "BA", &me]) {
                assert_eq!(*ace, format!("A;{flags};FA;;;{who}"), "{is}");
            }
        };
        // a folder open to everybody, as one of the user's may be
        let open = w.home.join("open");
        std::fs::create_dir(&open).unwrap();
        fakes::open_to_all(&open);
        std::fs::write(open.join("plain"), "").unwrap();
        assert!(fakes::is_open_to_all(&open.join("plain")));

        let before = private::access(&open);
        create_dir(&open).unwrap();
        assert_eq!(
            private::access(&open),
            before,
            "what is there is left alone"
        );
        write(&open.join("a.json"), &1).unwrap();
        write(&open.join("a.json"), &2).unwrap();
        check(&open.join("a.json"), "", true);
        // over a file that was there, readable by all
        write_bytes(&open.join("plain"), b"x").unwrap();
        check(&open.join("plain"), "", true);
        create_dir(&open.join("b/home")).unwrap();
        check(&open.join("b/home"), "OICI", true);
        // what others make in it has it from the folder
        std::fs::write(open.join("b/home/c"), "").unwrap();
        check(&open.join("b/home/c"), "ID", false);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_for_this_user_only() {
        use std::os::unix::fs::PermissionsExt;
        let w = fakes::World::new(None);
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        create_dir(&w.home.join("a/b")).unwrap();
        write(&w.home.join("a/b/c"), &1).unwrap();
        assert_eq!(
            (mode(&w.home.join("a/b")), mode(&w.home.join("a/b/c"))),
            (0o700, 0o600)
        );
    }
}
