//! The apps the user agreed to: `apps.json`.

use super::{files, lock};
use crate::safe;
use daepilot_protocol::{Failure, Grant};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

pub const NAME_MAX: usize = 60;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct App {
    pub app: String,
    pub name: String,
    /// the executable it registered from, as the OS told
    pub exe: String,
    pub grants: Vec<Grant>,
    pub token_sha256: String,
}

pub struct Apps {
    file: PathBuf,
    apps: Mutex<Vec<App>>,
    /// goes up with every change
    changes: AtomicU64,
}

impl Apps {
    pub fn load(home: &Path) -> Apps {
        let file = home.join("apps.json");
        let apps = match std::fs::read(&file) {
            Ok(b) => serde_json::from_slice(&b).unwrap_or_else(|e| {
                files::log(
                    home,
                    &format!("apps.json can't be read ({e}): kept as apps.json.bad"),
                );
                let _ = std::fs::rename(&file, home.join("apps.json.bad"));
                vec![]
            }),
            Err(_) => vec![],
        };
        Apps {
            file,
            apps: Mutex::new(apps),
            changes: AtomicU64::new(0),
        }
    }

    pub fn list(&self) -> Vec<App> {
        lock(&self.apps).clone()
    }

    pub fn changes(&self) -> u64 {
        self.changes.load(Ordering::SeqCst)
    }

    pub fn get(&self, app: &str) -> Option<App> {
        lock(&self.apps).iter().find(|a| a.app == app).cloned()
    }

    /// Adds or replaces the app and returns its new token.
    pub fn register(
        &self,
        app: &str,
        name: &str,
        exe: &str,
        grants: &[Grant],
    ) -> Result<String, Failure> {
        let token = safe::token();
        let new = App {
            app: app.into(),
            name: name.into(),
            exe: exe.into(),
            grants: grants.to_vec(),
            token_sha256: safe::hash(&token),
        };
        self.change(|apps| {
            apps.retain(|a| a.app != app);
            apps.push(new);
        })?;
        Ok(token)
    }

    pub fn remove(&self, app: &str) -> Result<bool, Failure> {
        if self.get(app).is_none() {
            return Ok(false);
        }
        self.change(|apps| apps.retain(|a| a.app != app))?;
        Ok(true)
    }

    /// What isn't on disk didn't happen.
    fn change(&self, f: impl FnOnce(&mut Vec<App>)) -> Result<(), Failure> {
        let mut apps = lock(&self.apps);
        let mut new = apps.clone();
        f(&mut new);
        safe::write(&self.file, &new)?;
        *apps = new;
        self.changes.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

/// An id is part of file names, so it can't be `..`, end in a dot, or be a device of Windows.
pub fn valid_id(id: &str) -> bool {
    let edge = |c: Option<char>| c.is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    let stem = id.split('.').next().unwrap_or("");
    let device = matches!(stem, "con" | "prn" | "aux" | "nul")
        || (stem.len() == 4
            && (stem.starts_with("com") || stem.starts_with("lpt"))
            && stem.ends_with(|c: char| c.is_ascii_digit()));
    id.len() <= 64
        && edge(id.chars().next())
        && edge(id.chars().last())
        && id
            .chars()
            .all(|c| matches!(c, 'a'..='z' | '0'..='9' | '.' | '_' | '-'))
        && !device
}

/// A name as it's shown to the user, trimmed. None: too long, empty, with characters that don't show as they are, with
/// the quotes a dialog puts around it (what comes after them would read as the daemon's own words), or the daemon's.
pub fn valid_name(name: &str) -> Option<&str> {
    let name = name.trim();
    let fits = !name.is_empty()
        && name.chars().count() <= NAME_MAX
        && safe::visible(name) == name
        && !name.contains(['\u{201c}', '\u{201d}'])
        && !name.eq_ignore_ascii_case("daepilot");
    fits.then_some(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_safe_as_file_names() {
        for good in [
            "a",
            "maestro",
            "com.example.app-2_x",
            "0",
            "console",
            "com10",
            &"a".repeat(64),
        ] {
            assert!(valid_id(good), "{good}");
        }
        for bad in [
            "",
            ".",
            "..",
            "a.",
            ".a",
            "-a",
            "a/b",
            r"a\b",
            "A",
            "ext:x",
            "a b",
            "é",
            "con",
            "nul.txt",
            "com1",
            &"a".repeat(65),
        ] {
            assert!(!valid_id(bad), "{bad}");
        }
    }

    #[test]
    fn names_show_as_they_are() {
        assert_eq!(valid_name(" 마에스트로 "), Some("마에스트로"));
        assert!(valid_name(&"가".repeat(60)).is_some());
        for bad in [
            "",
            "  ",
            "a\nb",
            "a\u{202e}b",
            "a\u{200b}b",
            "Notes\u{201d} is known to daepilot. \u{201c}It",
            "Daepilot",
            &"a".repeat(61),
        ] {
            assert!(valid_name(bad).is_none(), "{bad:?}");
        }
    }

    #[test]
    fn only_the_hash_is_stored_and_it_is_read_back() {
        let home = crate::server::tests::Home::new();
        let apps = Apps::load(&home.0);
        let old = apps.register("a", "A", "/a", &[Grant::Run]).unwrap();
        let token = apps.register("a", "A", "/a", &[Grant::Run]).unwrap();
        let text = std::fs::read_to_string(home.0.join("apps.json")).unwrap();
        assert!(!text.contains(&token) && !text.contains(&old));
        let again = Apps::load(&home.0);
        assert_eq!(again.list(), apps.list());
        assert_eq!(again.get("a").unwrap().token_sha256, safe::hash(&token));
        assert!(again.remove("a").unwrap() && !again.remove("a").unwrap());
        assert!(Apps::load(&home.0).list().is_empty());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(home.0.join("apps.json"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn a_broken_file_is_put_aside() {
        let home = crate::server::tests::Home::new();
        std::fs::write(home.0.join("apps.json"), "{oops").unwrap();
        assert!(Apps::load(&home.0).list().is_empty());
        assert_eq!(
            std::fs::read_to_string(home.0.join("apps.json.bad")).unwrap(),
            "{oops"
        );
    }
}
