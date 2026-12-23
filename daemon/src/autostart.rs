//! Starting the daemon with the computer, for this user (`daepilot autostart`; remote access turns it on).
//!
//! What is started is the installed program, which stays where it is over an update. Each home has an entry of its own.

use crate::cli::{install, usual_home};
use crate::safe;
use std::io::Result;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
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

/// Whether there is a home for `set` and `is_on`.
pub fn known() -> bool {
    HOME.get().is_some()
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
