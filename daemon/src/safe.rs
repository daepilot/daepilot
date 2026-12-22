//! Small things approvals, extensions and remote devices share: tokens, private files, text that can be shown.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use daepilot_protocol::Failure;
use serde::{Serialize, de::DeserializeOwned};
use sha2::{Digest, Sha256};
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

fn hex(b: &[u8]) -> String {
    b.iter().map(|b| format!("{b:02x}")).collect()
}

/// Equal, in time that doesn't tell how much of it matched.
pub fn same(a: &str, b: &str) -> bool {
    let differ = a
        .bytes()
        .zip(b.bytes())
        .fold(0, |all, (x, y)| all | (x ^ y));
    a.len() == b.len() && std::hint::black_box(differ) == 0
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
            || matches!(c, '\u{ad}' | '\u{61c}' | '\u{115f}' | '\u{1160}' | '\u{180e}' | '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' | '\u{3164}' | '\u{feff}' | '\u{ffa0}' | '\u{e0000}'..='\u{e0fff}');
        if hidden { out.extend(c.escape_unicode()) } else { out.push(c) }
        out
    })
}

/// `visible`, but its line breaks stay.
pub fn visible_lines(s: &str) -> String {
    s.split('\n').map(visible).collect::<Vec<_>>().join("\n")
}

/// Writes `value` as JSON, whole or not at all, readable by this user only (on Windows: as the folder is).
pub fn write(path: &Path, value: &impl Serialize) -> Result<(), Failure> {
    let new = path.with_extension(format!("{}.tmp", id()));
    let done = (|| {
        let mut o = std::fs::OpenOptions::new();
        o.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut o, 0o600);
        let mut f = o.open(&new)?;
        std::io::Write::write_all(&mut f, &serde_json::to_vec_pretty(value)?)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&new, path)
    })();
    done.map_err(|e| {
        let _ = std::fs::remove_file(&new);
        Failure::internal(format!("{} can't be written: {e}", path.display()))
    })
}

/// None: not there, or not readable as a `T`.
pub fn read<T: DeserializeOwned>(path: &Path) -> Option<T> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

/// Stand-ins for the server, for the tests of approvals, extensions and remote.
#[cfg(test)]
pub mod fakes {
    use crate::module::*;
    use daepilot_protocol::{Failure, Grant};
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
        pub forgotten: Mutex<Vec<String>>,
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
            Ok(json!({ "answered": conn }))
        }
        fn close(&self, conn: u64) {
            self.closed.lock().unwrap().push(conn);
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
            grants: vec![],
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
}
