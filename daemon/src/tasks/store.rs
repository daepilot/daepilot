//! Tasks on disk: `tasks/<app>/<id>.json`, the agent's own files of a task beside it.

use super::pi::SESSION;
use crate::safe;
use crate::server::files;
use daepilot_protocol::Task;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// A task and what a later one needs to go on with it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Record {
    pub app: String,
    pub task: Task,
    /// once it is done
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub talk: Option<Talk>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Talk {
    pub session: String,
    pub folder: Option<PathBuf>,
    pub system: Option<String>,
    pub model: Option<String>,
}

pub struct Store(PathBuf);

/// An id as the daemon makes them: safe in a path.
pub fn is_id(id: &str) -> bool {
    id.len() == 17
        && id.starts_with('t')
        && id[1..]
            .bytes()
            .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

pub fn new_id() -> String {
    format!("t{}", safe::id())
}

/// An app's folder name: its id; for an extension (`ext:<name>`) and the command line (empty) one with a `+`, which no
/// app id has. None: not an id, or a name Windows keeps for itself. The server checks ids too; a path is never built from
/// anything else.
fn folder_name(app: &str) -> Option<String> {
    let edge = |b: Option<&u8>| b.is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit());
    if app.is_empty() {
        return Some("+cli".into());
    }
    if let Some(name) = app.strip_prefix("ext:") {
        let ok = |b: &u8| edge(Some(b)) || b"_-".contains(b);
        let fits =
            name.len() <= 64 && edge(name.as_bytes().first()) && name.as_bytes().iter().all(ok);
        return fits.then(|| format!("ext+{name}"));
    }
    let (id, stem) = (app.as_bytes(), app.split('.').next().unwrap_or(""));
    let device = ["con", "prn", "aux", "nul"].contains(&stem)
        || (stem.len() == 4
            && ["com", "lpt"].iter().any(|d| stem.starts_with(d))
            && stem.as_bytes()[3].is_ascii_digit());
    let ok = |b: &u8| edge(Some(b)) || b"._-".contains(b);
    let fits =
        id.len() <= 64 && edge(id.first()) && edge(id.last()) && id.iter().all(ok) && !device;
    fits.then(|| app.into())
}

/// After a task's id: the folder its agent keeps its things in.
pub const OWN: &str = ".agent";

/// Copies a folder. What it links to isn't followed.
pub fn copy(from: &Path, to: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(to)?;
    for e in std::fs::read_dir(from)? {
        let e = e?;
        let (kind, to) = (e.file_type()?, to.join(e.file_name()));
        if kind.is_dir() {
            copy(&e.path(), &to)?;
        } else if kind.is_file() {
            std::fs::copy(e.path(), to)?;
        }
    }
    Ok(())
}

impl Store {
    pub fn new(home: &Path) -> Store {
        Store(home.join("tasks"))
    }

    fn dir(&self, app: &str) -> std::io::Result<PathBuf> {
        let name = folder_name(app)
            .ok_or_else(|| std::io::Error::other(format!("not an app id: {app:?}")))?;
        Ok(self.0.join(name))
    }

    /// Whether a folder is in the daemon's home.
    pub fn holds(&self, folder: &Path) -> bool {
        let home = self.0.parent().and_then(|h| h.canonicalize().ok());
        let real = folder.canonicalize();
        home.is_some_and(|h| real.is_ok_and(|f| f.starts_with(h)))
    }

    pub fn log(&self, line: &str) {
        if let Some(home) = self.0.parent() {
            files::log(home, line);
        }
    }

    /// Where a task's files start.
    pub fn files(&self, app: &str, id: &str) -> std::io::Result<PathBuf> {
        if !is_id(id) {
            return Err(std::io::Error::other("not a task id"));
        }
        Ok(self.dir(app)?.join(id))
    }

    /// What the user agreed to for this app (loose.rs).
    pub fn agreed(&self, app: &str) -> std::io::Result<PathBuf> {
        Ok(self.dir(app)?.join("loose.json"))
    }

    /// The folder in which an app's tasks only answer: always the same one, since an agent finds a conversation again by
    /// its folder. No task can write in it.
    pub fn empty(&self, app: &str) -> std::io::Result<PathBuf> {
        let app = self.dir(app)?;
        let dir = app.join("empty");
        for dir in [&self.0, &app, &dir] {
            safe::create_dir(dir)?;
        }
        match std::fs::read_dir(&dir)?.next() {
            None => Ok(dir),
            Some(_) => Err(std::io::Error::other(format!(
                "{} isn't empty",
                dir.display()
            ))),
        }
    }

    pub fn save(&self, r: &Record) {
        let bytes = serde_json::to_vec(r).expect("a record is JSON");
        let saved = self
            .files(&r.app, &r.task.id)
            .and_then(|f| safe::write_bytes(&f.with_extension("json"), &bytes));
        if let Err(e) = saved {
            self.log(&format!("task {} can't be saved: {e}", r.task.id));
        }
    }

    pub fn delete(&self, app: &str, id: &str) {
        let Ok(files) = self.files(app, id) else {
            return;
        };
        let _ = std::fs::remove_file(files.with_extension("json"));
        self.drop_own(app, id);
    }

    /// Nothing goes on from this task: what its agent kept goes.
    pub fn drop_own(&self, app: &str, id: &str) {
        if let Ok(files) = self.files(app, id) {
            let _ = std::fs::remove_file(files.with_extension(&SESSION[1..]));
            let _ = std::fs::remove_dir_all(files.with_extension(&OWN[1..]));
        }
    }

    pub fn delete_app(&self, app: &str) -> std::io::Result<()> {
        match std::fs::remove_dir_all(self.dir(app)?) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
            r => r,
        }
    }

    /// Everything kept, oldest first. What a stopped daemon left half written goes.
    pub fn load(&self) -> Vec<Record> {
        let list = |d: &Path| {
            std::fs::read_dir(d)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
        };
        let (mut all, mut kept) = (vec![], vec![]);
        for file in list(&self.0).flat_map(|d| list(&d)) {
            let Some((id, end)) = file
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.split_once('.'))
            else {
                continue;
            };
            if !is_id(id) {
                continue;
            }
            if end == "json" {
                let read = std::fs::read(&file)
                    .ok()
                    .and_then(|b| serde_json::from_slice::<Record>(&b).ok());
                // (a file somewhere else than where its task belongs is nobody's)
                let own = |r: &Record| {
                    self.files(&r.app, id)
                        .is_ok_and(|f| f.with_extension(end) == file)
                };
                all.extend(read.filter(|r| r.task.id == id && own(r)));
            } else if end == &OWN[1..] || end == &SESSION[1..] {
                kept.push((id.to_string(), file));
            } else {
                let _ = std::fs::remove_file(&file);
            }
        }
        for (id, dir) in kept {
            if !all.iter().any(|r| r.task.id == id && r.talk.is_some()) {
                let _ = std::fs::remove_file(&dir);
                let _ = std::fs::remove_dir_all(dir);
            }
        }
        all.sort_by_key(|r| r.task.created_at);
        all
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_app_has_a_folder_of_its_own() {
        let apps = [
            "",
            "maestro",
            "com.example.app",
            "ext:phone",
            "ext-phone",
            "ext.phone",
            "ext:con",
            "cli",
            "com10",
            "a",
        ];
        let names: Vec<String> = apps.iter().map(|a| folder_name(a).unwrap()).collect();
        assert_eq!(
            names[..4],
            ["+cli", "maestro", "com.example.app", "ext+phone"]
        );
        let dir = crate::tasks::fake::temp();
        let store = Store::new(dir.path());
        for app in apps {
            let empty = store.empty(app).unwrap().canonicalize().unwrap();
            // each is a real folder right below tasks/
            let tasks = dir.path().join("tasks").canonicalize().unwrap();
            assert_eq!(empty.parent().unwrap().parent().unwrap(), tasks);
        }
        assert_eq!(
            std::fs::read_dir(dir.path().join("tasks")).unwrap().count(),
            apps.len()
        );
        for bad in [
            ".", "..", "../x", "a/b", "a\\b", "a.", ".a", "-a", "A", "é", "a b", "con", "con.x",
            "lpt1", "c:", "ext:", "ext:..", "ext:a/b", "ext:a:b", "ext:-a", "ext+a", "+cli",
        ] {
            assert_eq!(folder_name(bad), None, "{bad}");
            assert!(store.empty(bad).is_err() && store.delete_app(bad).is_err());
        }
        assert_eq!(folder_name(&"a".repeat(65)), None);
    }

    fn record(app: &str) -> Record {
        let task = Task {
            id: new_id(),
            agent: "fake".into(),
            state: daepilot_protocol::TaskState::Done,
            created_at: 1,
            ended_at: Some(2),
            text: Some("the answer".into()),
            data: None,
            error: None,
        };
        Record {
            app: app.into(),
            task,
            talk: None,
        }
    }

    #[cfg(windows)]
    #[test]
    fn others_cannot_read_a_task_in_a_home_open_to_them() {
        use crate::safe::fakes::{is_open_to_all, open_to_all};
        let dir = crate::tasks::fake::temp();
        open_to_all(dir.path());
        let store = Store::new(dir.path());
        let r = record("a");
        store.empty("a").unwrap();
        store.save(&r);
        // what an agent makes for itself has it from the folder
        let files = store.files("a", &r.task.id).unwrap();
        std::fs::write(files.with_extension("pi.jsonl"), "").unwrap();
        for end in ["", "a", "a/empty"] {
            assert!(
                !is_open_to_all(&dir.path().join("tasks").join(end)),
                "{end}"
            );
        }
        for end in ["json", "pi.jsonl"] {
            assert!(!is_open_to_all(&files.with_extension(end)), "{end}");
        }
    }

    /// Windows: a virus scanner looks at each new file for a moment, and lets nobody replace it meanwhile.
    #[cfg(windows)]
    #[test]
    fn an_answer_is_saved_though_somebody_reads_the_file() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = crate::tasks::fake::temp();
        let store = Store::new(dir.path());
        let mut r = record("a");
        store.empty("a").unwrap();
        store.save(&r);
        let file = store.files("a", &r.task.id).unwrap().with_extension("json");
        // (1: others may read, not replace)
        let mut held = std::fs::OpenOptions::new();
        let held = held.read(true).share_mode(1).open(file).unwrap();
        let reader = std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(30));
            drop(held);
        });
        r.task.text = Some("the new answer".into());
        store.save(&r);
        reader.join().unwrap();
        let text = store.load()[0].task.text.clone();
        assert_eq!(text.as_deref(), Some("the new answer"));
    }

    #[test]
    fn what_cannot_be_saved_is_in_the_log() {
        let dir = crate::tasks::fake::temp();
        // (its folder isn't there)
        Store::new(dir.path()).save(&record("a"));
        let log = std::fs::read_to_string(dir.path().join("daemon.log")).unwrap();
        assert!(log.contains("can't be saved"), "{log}");
        assert!(!log.contains("the answer"), "{log}");
    }

    #[test]
    fn ids_that_could_be_paths_are_not_ids() {
        assert!(is_id(&new_id()));
        for bad in [
            "",
            "t1",
            "../../etc/passwd",
            "t../../../../../a",
            "t0123456789ABCDEF",
            "t0123456789abcde/",
            "tééééééée",
        ] {
            assert!(!is_id(bad), "{bad}");
        }
    }
}
