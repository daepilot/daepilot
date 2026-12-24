//! Starting the daemon with the computer, for this user (`daepilot autostart`; remote access and extensions turn it on).
//!
//! What is started is the installed program, which stays where it is over an update. Each home has an entry of its own.

use crate::cli::{install, usual_home};
use crate::safe;
use std::io::Result;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use system::{Place, place};

#[cfg_attr(windows, path = "autostart/windows.rs")]
#[cfg_attr(unix, path = "autostart/unix.rs")]
mod system;

/// The home whose daemon it is about. None in a test or an automated run: this user's entries stay as they are.
static HOME: OnceLock<PathBuf> = OnceLock::new();

/// From now on `set` and `is_on` are about the daemon of `home`.
pub fn serves(home: &Path) {
    let _ = HOME.set(home.into());
}

/// Whether the daemon starts when the user logs in.
pub fn is_on() -> Result<bool> {
    HOME.get()
        .map_or(Ok(false), |home| Entry::new(home, place()?).is_on())
}

/// Turns it on or off. Asking for what already is does nothing.
pub fn set(on: bool) -> Result<()> {
    let home = HOME.get().ok_or(std::io::ErrorKind::Unsupported)?;
    let entry = Entry::new(home, place()?);
    if on { entry.on() } else { entry.off() }?;
    system::changed();
    Ok(())
}

/// Whether it is on, and turning it on or off.
pub type System = (fn() -> Result<bool>, fn(bool) -> Result<()>);

/// The parts of the daemon it was turned on for: their names, in the home. No file: it is off, or the user's own wish.
pub const PARTS: &str = "autostart.json";

pub fn parts(home: &Path) -> Vec<String> {
    safe::read(&home.join(PARTS)).unwrap_or_default()
}

/// What one part of the daemon says about it, once the person agreed. It is turned off again with the last part that
/// needed it, unless the user turned it on; and what the user turned off stays off until somebody is asked again.
pub struct Part {
    name: &'static str,
    home: PathBuf,
    /// something else in tests. None: it isn't this daemon's to say
    system: Option<System>,
}

impl Part {
    pub fn new(name: &'static str, home: &Path, system: Option<System>) -> Part {
        let home = home.into();
        Part { name, home, system }
    }

    /// The real one, if there is a home for it.
    pub fn system() -> Option<System> {
        HOME.get().map(|_| (is_on as _, set as _))
    }

    pub fn can(&self) -> bool {
        self.system.is_some()
    }

    pub fn is_on(&self) -> bool {
        self.system
            .is_some_and(|(is_on, _)| is_on().unwrap_or(false))
    }

    pub fn wants(&self) -> Result<()> {
        self.change(|mut parts, is_on, set| {
            let on = is_on().unwrap_or(false);
            if on && parts.is_empty() {
                return Ok(parts);
            }
            if !on {
                set(true)?;
            }
            if !parts.iter().any(|p| p == self.name) {
                parts.push(self.name.into());
            }
            Ok(parts)
        })
    }

    /// It was turned on for this part, by a daemon that kept that elsewhere.
    pub fn had(&self) -> Result<()> {
        self.change(|mut parts, is_on, _| {
            if is_on()? && !parts.iter().any(|p| p == self.name) {
                parts.push(self.name.into());
            }
            Ok(parts)
        })
    }

    pub fn leaves(&self) -> Result<()> {
        self.change(|mut parts, _, set| {
            let had = parts.len();
            parts.retain(|p| p != self.name);
            if parts.is_empty() && had > 0 {
                set(false)?;
            }
            Ok(parts)
        })
    }

    fn change(
        &self,
        f: impl FnOnce(Vec<String>, fn() -> Result<bool>, fn(bool) -> Result<()>) -> Result<Vec<String>>,
    ) -> Result<()> {
        let Some((is_on, set)) = self.system else {
            return Ok(());
        };
        static ONE: Mutex<()> = Mutex::new(());
        let _one = ONE.lock().unwrap_or_else(|e| e.into_inner());
        let had = parts(&self.home);
        let new = f(had.clone(), is_on, set)?;
        if new.is_empty() {
            forget(&self.home);
        } else if new != had {
            safe::write_bytes(&self.home.join(PARTS), &serde_json::to_vec(&new)?)?;
        }
        Ok(())
    }
}

/// From now on it is as the user said.
pub fn forget(home: &Path) {
    let _ = std::fs::remove_file(home.join(PARTS));
}

struct Entry<'a> {
    home: &'a Path,
    /// `daepilot`; another one for a home other than the usual
    name: String,
    /// where the system looks for it
    place: Place,
}

impl Entry<'_> {
    fn new(home: &Path, place: Place) -> Entry<'_> {
        let name = if usual_home().is_some_and(|u| u == home) {
            "daepilot".into()
        } else {
            let hash = safe::hash(&home.to_string_lossy());
            format!("daepilot-{}", &hash[..8])
        };
        Entry { home, name, place }
    }

    /// The program it starts, installed if need be.
    fn program(&self) -> Result<PathBuf> {
        let program = install::place(self.home);
        if program.is_file() {
            Ok(program)
        } else {
            install::put(self.home).map(|(program, _)| program)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::server::tests::Home;

    /// Whatever a test turns on: nothing of this computer's.
    #[test]
    fn a_daemon_in_a_test_changes_nothing() {
        assert!(!is_on().unwrap());
        assert_eq!(
            set(true).unwrap_err().kind(),
            std::io::ErrorKind::Unsupported
        );
    }

    #[cfg(windows)]
    pub fn place_in(dir: &Path) -> Place {
        Place::File(system::Key::file(&dir.join("registry")))
    }

    #[cfg(unix)]
    pub fn place_in(dir: &Path) -> Place {
        let mac = cfg!(target_os = "macos");
        Place {
            folder: dir.join("config"),
            kind: if mac {
                system::Kind::LaunchAgent
            } else {
                system::Kind::Unit(system::LOGIN)
            },
        }
    }

    #[test]
    fn it_is_on_for_as_long_as_a_part_needs_it() {
        static ON: Mutex<bool> = Mutex::new(false);
        let (is_on, set): System = (
            || Ok(*ON.lock().unwrap()),
            |on| {
                *ON.lock().unwrap() = on;
                Ok(())
            },
        );
        let home = Home::new();
        let part = |name| Part::new(name, &home.0, Some((is_on, set)));
        let (a, b) = (part("a"), part("b"));
        a.leaves().unwrap();
        for p in [&a, &b, &b] {
            p.wants().unwrap();
        }
        assert_eq!(parts(&home.0), ["a", "b"]);
        a.leaves().unwrap();
        assert!(b.is_on());
        b.leaves().unwrap();
        assert!(!b.is_on() && !home.0.join(PARTS).exists());
        // the user turned it off: no part turns it on by leaving
        a.wants().unwrap();
        b.wants().unwrap();
        set(false).unwrap();
        forget(&home.0);
        a.leaves().unwrap();
        assert!(!a.is_on());
        // the user turned it on: it stays
        set(true).unwrap();
        a.wants().unwrap();
        a.leaves().unwrap();
        assert!(a.is_on() && parts(&home.0).is_empty());
        // it can't be turned off now: it is still known why it is on
        forget(&home.0);
        set(false).unwrap();
        a.wants().unwrap();
        let stuck = Part::new(
            "a",
            &home.0,
            Some((is_on, |_| Err(std::io::ErrorKind::Other.into()))),
        );
        stuck.leaves().unwrap_err();
        assert_eq!(parts(&home.0), ["a"]);
        // a test home: nothing at all
        let none = Part::new("c", &home.0, None);
        none.wants().unwrap();
        assert!(!none.can() && !none.is_on() && parts(&home.0) == ["a"]);
    }

    #[test]
    fn on_and_off() {
        let (home, system) = (Home::new(), Home::new());
        let mut entry = Entry::new(&home.0, place_in(&system.0));
        assert!(entry.name.starts_with("daepilot-"));
        assert!(!entry.is_on().unwrap());
        entry.off().unwrap();
        for _ in 0..2 {
            entry.on().unwrap();
            assert!(entry.is_on().unwrap());
        }
        // what it starts is there
        assert!(install::place(&home.0).is_file());
        // another home has its own
        let other = Home::new();
        entry.home = &other.0;
        entry.name = "daepilot-other".into();
        assert!(!entry.is_on().unwrap());
        entry.off().unwrap();
        let entry = Entry::new(&home.0, entry.place);
        assert!(entry.is_on().unwrap());
        for _ in 0..2 {
            entry.off().unwrap();
            assert!(!entry.is_on().unwrap());
        }
    }
}
