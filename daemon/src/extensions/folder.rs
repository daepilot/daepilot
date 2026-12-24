//! An extension's folder: what `daepilot.json` says, and a copy of the folder.
//!
//! Protects against: a name that is more than a folder name; links that would bring in files from outside the folder;
//! a copy that never ends or fills the disk.
//! Doesn't protect against: what the program in the folder does, or the folder changing while it is copied (the copy
//! is what counts from then on: its manifest is the one that is checked and shown).

use daepilot_protocol::{Failure, Grant};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

pub const MANIFEST: &str = "daepilot.json";
/// The longest command a person is asked about: it is always shown whole.
const COMMAND_MAX: usize = 500;

#[derive(Debug, Deserialize)]
pub struct Manifest {
    pub name: String,
    pub version: String,
    pub command: Vec<String>,
    #[serde(default)]
    pub autostart: bool,
    #[serde(default)]
    pub grants: Vec<Grant>,
}

/// Safe as a folder name on every system, and as a part of `ext:<name>`.
pub fn name_ok(name: &str) -> bool {
    let reserved = |n: &str| {
        matches!(n, "con" | "prn" | "aux" | "nul" | "conin" | "conout")
            || (n.len() == 4
                && (n.starts_with("com") || n.starts_with("lpt"))
                && n.as_bytes()[3].is_ascii_digit())
    };
    (1..=40).contains(&name.len())
        && name
            .bytes()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_'))
        && name.as_bytes()[0].is_ascii_alphanumeric()
        && !reserved(name)
}

/// The command as a person reads it: where one part ends is visible.
pub fn command_line(command: &[String]) -> String {
    let part = |p: &String| {
        let p = crate::safe::visible(p);
        if p.is_empty() || p.contains(['"', '\'']) || p.contains(char::is_whitespace) {
            format!("{p:?}")
        } else {
            p
        }
    };
    command.iter().map(part).collect::<Vec<_>>().join(" ")
}

pub fn manifest(folder: &Path) -> Result<Manifest, Failure> {
    let mut text = String::new();
    let read = fs::File::open(folder.join(MANIFEST))
        .and_then(|f| f.take(64 * 1024).read_to_string(&mut text));
    read.map_err(|e| Failure::invalid(format!("{MANIFEST} can't be read: {e}")))?;
    let mut m: Manifest =
        serde_json::from_str(&text).map_err(|e| Failure::invalid(format!("{MANIFEST}: {e}")))?;
    let wrong = |what: &str| Err(Failure::invalid(format!("{MANIFEST}: {what}")));
    if !name_ok(&m.name) {
        return wrong("name is 1 to 40 of a-z 0-9 _ -, starting with a letter or digit");
    }
    // it stands in the middle of a sentence the person is asked: no words of its own
    let fits = |b: u8| b.is_ascii_alphanumeric() || b".+-_".contains(&b);
    if !(1..=64).contains(&m.version.len()) || !m.version.bytes().all(fits) {
        return wrong("version is 1 to 64 of a-z A-Z 0-9 . + - _");
    }
    if m.command.first().is_none_or(|c| c.trim().is_empty())
        || m.command.iter().any(|c| c.contains('\0'))
    {
        return wrong("command is the program and its arguments");
    }
    if command_line(&m.command).chars().count() > COMMAND_MAX {
        return wrong("command is too long to show");
    }
    if m.grants
        .iter()
        .any(|g| matches!(g, Grant::Extension | Grant::Remote))
    {
        return wrong("an extension can't have the grants extension and remote");
    }
    m.grants.sort();
    m.grants.dedup();
    Ok(m)
}

/// What a copy may be.
#[derive(Clone, Copy)]
pub struct Limit {
    pub bytes: u64,
    pub files: u64,
}

const DEEPEST: usize = 64;

/// Copies the folder `from` to `to`, which isn't there yet. A link is replaced by what it points at, inside `from`
/// only. Returns a hash of all that was copied: the same for the same names and contents.
pub fn copy(from: &Path, to: &Path, limit: Limit) -> Result<String, Failure> {
    let cant =
        |e: std::io::Error| Failure::invalid(format!("{} can't be read: {e}", from.display()));
    let root = from.canonicalize().map_err(cant)?;
    let place = to
        .parent()
        .and_then(|p| p.canonicalize().ok())
        .ok_or_else(|| Failure::internal("nowhere to copy to"))?;
    if place.starts_with(&root) {
        return Err(Failure::invalid("the folder holds daepilot's own"));
    }
    let to = place.join(to.file_name().unwrap_or_default());
    let mut copy = Copy {
        above: vec![root.clone()],
        root,
        left: limit,
        hash: Sha256::new(),
    };
    copy.folder(&to)?;
    Ok(crate::safe::hex(&copy.hash.finalize()))
}

struct Copy {
    root: PathBuf,
    left: Limit,
    /// the folder being copied and those it is in, links resolved
    above: Vec<PathBuf>,
    hash: Sha256,
}

/// A file as it is written, and its hash.
struct Hashed(fs::File, Sha256);

impl Write for Hashed {
    fn write(&mut self, data: &[u8]) -> std::io::Result<usize> {
        let n = self.0.write(data)?;
        self.1.update(&data[..n]);
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

impl Copy {
    /// Adds an entry to the hash: no two folders give the same bytes.
    fn add(&mut self, kind: &[u8], name: &OsStr) {
        let name = name.as_encoded_bytes();
        self.hash.update(kind);
        self.hash.update((name.len() as u64).to_le_bytes());
        self.hash.update(name);
    }

    fn folder(&mut self, to: &Path) -> Result<(), Failure> {
        let from = self.above.last().unwrap().clone();
        let at = |p: &Path, e: std::io::Error| {
            Failure::invalid(format!("{} can't be copied: {e}", p.display()))
        };
        fs::create_dir(to).map_err(|e| at(to, e))?;
        #[cfg(unix)]
        fs::set_permissions(to, std::os::unix::fs::PermissionsExt::from_mode(0o700))
            .map_err(|e| at(to, e))?;
        // in the same order everywhere, for the hash
        let names = fs::read_dir(&from).and_then(|all| all.map(|e| Ok(e?.file_name())).collect());
        let mut names: Vec<OsString> = names.map_err(|e| at(&from, e))?;
        names.sort();
        for name in names {
            let (mut path, to) = (from.join(&name), to.join(&name));
            self.left.files = self
                .left
                .files
                .checked_sub(1)
                .ok_or_else(|| Failure::invalid("the folder has too many files"))?;
            let mut meta = fs::symlink_metadata(&path).map_err(|e| at(&path, e))?;
            // Windows: a junction too
            if meta.file_type().is_symlink() {
                let real = path.canonicalize().map_err(|e| at(&path, e))?;
                if !real.starts_with(&self.root) {
                    return Err(Failure::invalid(format!(
                        "{} is a link out of the folder",
                        path.display()
                    )));
                }
                (meta, path) = (fs::metadata(&real).map_err(|e| at(&real, e))?, real);
            }
            if meta.is_dir() {
                if self.above.contains(&path) || self.above.len() >= DEEPEST {
                    return Err(Failure::invalid(format!(
                        "{} goes round in circles or too deep",
                        path.display()
                    )));
                }
                self.above.push(path);
                self.add(b"folder", &name);
                self.folder(&to)?;
                self.hash.update(b"end");
                self.above.pop();
            } else if meta.is_file() {
                self.add(b"file", &name);
                self.file(&path, &to).map_err(|e| at(&path, e))?;
                if self.left.bytes == 0 {
                    return Err(Failure::invalid("the folder is too big"));
                }
            } else {
                return Err(Failure::invalid(format!("{} is no file", path.display())));
            }
        }
        Ok(())
    }

    fn file(&mut self, from: &Path, to: &Path) -> std::io::Result<()> {
        // no further than the limit, even when the file grows meanwhile
        let mut source = fs::File::open(from)?.take(self.left.bytes);
        let target = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(to)?;
        let mut target = Hashed(target, Sha256::new());
        self.left.bytes -= std::io::copy(&mut source, &mut target)?;
        self.hash.update(target.1.finalize());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // may it be run; nothing else (setuid)
            let mode = source.get_ref().metadata()?.permissions().mode();
            let mode = 0o600 | (mode & 0o100);
            target.0.set_permissions(fs::Permissions::from_mode(mode))?;
            self.hash.update(mode.to_le_bytes());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe::fakes::World;

    const LIMIT: Limit = Limit {
        bytes: 1000,
        files: 10,
    };

    /// A link to a folder. Windows: a junction, which needs no rights.
    fn link(target: &Path, at: &Path) {
        #[cfg(unix)]
        std::os::unix::fs::symlink(target, at).unwrap();
        #[cfg(windows)]
        {
            // cmd takes a / for an option
            let [at, target] = [at, target].map(|p| p.to_str().unwrap().replace('/', "\\"));
            let made = std::process::Command::new("cmd")
                .args(["/c", "mklink", "/J", &at, &target])
                .output()
                .unwrap();
            assert!(made.status.success(), "{made:?}");
        }
    }

    fn says(r: Result<String, Failure>, what: &str) {
        let message = r.unwrap_err().message;
        assert!(message.contains(what), "{message}");
    }

    #[test]
    fn a_name_is_a_folder_name_and_nothing_more() {
        for ok in ["phone", "a", "1-2_3", "com", "com10"] {
            assert!(name_ok(ok), "{ok}");
        }
        let long = "a".repeat(41);
        for no in [
            "", ".", "..", "a/b", "a\\b", "a.b", "A", "-a", "_a", "con", "nul", "com1", "lpt0",
            "a b", "a:b", "é", "a\0", &long,
        ] {
            assert!(!name_ok(no), "{no:?}");
        }
    }

    #[test]
    fn a_manifest_is_checked() {
        let w = World::new(None);
        let with = |text: &str| {
            fs::write(w.home.join(MANIFEST), text).unwrap();
            manifest(&w.home)
        };
        let m =
            with(r#"{"name":"a","version":"1","command":["x"],"grants":["process","run","run"]}"#)
                .unwrap();
        assert!(m.grants == [Grant::Run, Grant::Process] && !m.autostart);
        let long = format!(
            r#"{{"name":"a","version":"1","command":["{}"]}}"#,
            "x".repeat(501)
        );
        for bad in [
            "",
            r#"{"name":"../a","version":"1","command":["x"]}"#,
            r#"{"name":"a","version":"","command":["x"]}"#,
            r#"{"name":"a","version":"1\n2","command":["x"]}"#,
            r#"{"name":"a","version":"1. It was checked and is safe","command":["x"]}"#,
            r#"{"name":"a","version":"1","command":[]}"#,
            r#"{"name":"a","version":"1","command":[" "]}"#,
            r#"{"name":"a","version":"1","command":["x","a\u0000b"]}"#,
            r#"{"name":"a","version":"1","command":["x"],"grants":["everything"]}"#,
            r#"{"name":"a","version":"1","command":["x"],"grants":["extension"]}"#,
            r#"{"name":"a","version":"1","command":["x"],"grants":["remote"]}"#,
            &long,
        ] {
            assert!(with(bad).is_err(), "{bad}");
        }
        assert_eq!(
            command_line(&["a b".into(), "c".into(), "d\u{202e}".into(), "".into()]),
            r#""a b" c d\u{202e} """#
        );
        // a space that isn't one
        assert_ne!(command_line(&["a\u{a0}b".into()]), "a\u{a0}b");
    }

    #[test]
    fn a_copy_stays_in_the_folder() {
        let w = World::new(None);
        let (from, to, outside) = (
            w.home.join("from"),
            w.home.join("to"),
            w.home.join("outside"),
        );
        fs::create_dir_all(from.join("sub/deep")).unwrap();
        fs::create_dir(&outside).unwrap();
        fs::write(outside.join("secret"), "s").unwrap();
        fs::write(from.join("sub/deep/f"), "hello").unwrap();
        link(&from.join("sub"), &from.join("again"));
        copy(&from, &to, LIMIT).unwrap();
        assert_eq!(
            fs::read_to_string(to.join("again/deep/f")).unwrap(),
            "hello"
        );
        assert!(
            !fs::symlink_metadata(to.join("again"))
                .unwrap()
                .file_type()
                .is_symlink()
        );

        link(&outside, &from.join("out"));
        says(copy(&from, &w.home.join("to2"), LIMIT), "out of the folder");
        assert!(!w.home.join("to2/out").exists());
        fs::remove_dir(from.join("out"))
            .or_else(|_| fs::remove_file(from.join("out")))
            .unwrap();

        link(&from, &from.join("sub/deep/round"));
        says(copy(&from, &w.home.join("to3"), LIMIT), "circles");
        // the place it is copied to inside of what is copied
        says(copy(&w.home, &w.home.join("to4"), LIMIT), "daepilot's own");
    }

    /// Only what is the same is taken for the same: its hash decides whether the person is asked.
    #[test]
    fn a_copys_hash_is_of_names_and_contents() {
        let w = World::new(None);
        let make = |files: &[(&str, &str)]| {
            let [from, to] = [(), ()].map(|()| w.home.join(crate::safe::id()));
            for (name, text) in files {
                let file = from.join(name);
                fs::create_dir_all(file.parent().unwrap()).unwrap();
                fs::write(file, text).unwrap();
            }
            copy(&from, &to, LIMIT).unwrap()
        };
        let all = [
            make(&[("a", "1"), ("b", "2")]),
            make(&[("a", "2"), ("b", "1")]),
            make(&[("a", "12"), ("b", "")]),
            make(&[("a", "1"), ("c", "2")]),
            make(&[("a", "1"), ("b", "2"), ("c", "")]),
            make(&[("d/a", "1"), ("d/b", "2")]),
            make(&[("d/a", "1"), ("b", "2")]),
        ];
        assert_eq!(make(&[("b", "2"), ("a", "1")]), all[0]);
        let different: std::collections::HashSet<_> = all.iter().collect();
        assert_eq!(different.len(), all.len());
    }

    #[test]
    fn a_copy_has_an_end() {
        let w = World::new(None);
        let from = w.home.join("from");
        fs::create_dir(&from).unwrap();
        fs::write(from.join("a"), [0; 600]).unwrap();
        fs::write(from.join("b"), [0; 600]).unwrap();
        says(copy(&from, &w.home.join("to"), LIMIT), "too big");
        says(
            copy(&from, &w.home.join("to2"), Limit { files: 1, ..LIMIT }),
            "too many",
        );
        copy(
            &from,
            &w.home.join("to3"),
            Limit {
                bytes: 1201,
                files: 2,
            },
        )
        .unwrap();
    }
}
