//! Putting one in place, once the person agreed to it.

use super::*;
use std::path::Path;

const LIMIT: folder::Limit = folder::Limit {
    bytes: 256 * 1024 * 1024,
    files: 50_000,
};

impl Extensions {
    pub(super) fn install(
        &self,
        who: &Caller,
        path: &str,
        if_changed: bool,
    ) -> Result<Value, Failure> {
        let from = Path::new(path);
        if !from.is_absolute() {
            return Err(Failure::invalid("path is an absolute path"));
        }
        // before copying: whether it is an extension at all
        folder::manifest(from)?;
        if !self.lock().installing.insert(who.app.clone()) {
            let message = "another install of this app isn't done yet";
            return Err(Failure::new(ErrorKind::Exists, message));
        }
        let done = self.copied(who, from, if_changed);
        self.lock().installing.remove(&who.app);
        done
    }

    /// Copies the folder, and goes on with the copy.
    fn copied(&self, who: &Caller, from: &Path, if_changed: bool) -> Result<Value, Failure> {
        safe::create_dir(&self.dir).map_err(Failure::internal)?;
        let new = self.dir.join(format!(".new-{}", safe::id()));
        let done = folder::copy(from, &new, LIMIT).and_then(|hash| {
            if if_changed && let Some(same) = self.same(who, &new, &hash)? {
                return Ok(same);
            }
            self.agreed(who, from, &new, hash)
        });
        let _ = std::fs::remove_dir_all(&new);
        done
    }

    /// The extension as it is, when the copy in `new` is what is installed, or what failed in its place.
    fn same(&self, who: &Caller, new: &Path, hash: &str) -> Result<Option<Value>, Failure> {
        let name = folder::manifest(new)?.name;
        let st = self.lock();
        let ext = st.all.get(&name).filter(|e| e.record.app == who.app);
        let ext = ext.filter(|e| [&e.record.hash, &e.record.refused].contains(&&hash.to_string()));
        // its folder is gone when the daemon ended while it was being removed
        let ext = ext.filter(|_| self.dir.join(&name).is_dir());
        Ok(ext.map(|e| json!({ "extension": self.view(e) })))
    }

    /// Asks the person about the copy in `new`, and puts it in place.
    fn agreed(
        &self,
        who: &Caller,
        from: &Path,
        new: &Path,
        hash: String,
    ) -> Result<Value, Failure> {
        let m = folder::manifest(new)?;
        let most = self.most(&who.app).unwrap_or_default();
        if let Some(g) = m.grants.iter().find(|g| !who.can(**g) || !most.contains(g)) {
            let message = format!(
                "the app itself doesn't have the grant {}",
                json!(g).as_str().unwrap_or("")
            );
            return Err(Failure::new(ErrorKind::Forbidden, message));
        }
        let taken = || match self.lock().all.get(&m.name) {
            Some(e) if e.record.app != who.app => Err(Failure::new(
                ErrorKind::Exists,
                "another app has an extension of this name",
            )),
            Some(e) => Ok(Some(e.record.version.clone())),
            None => Ok(None),
        };
        let old = taken()?;

        let app = self
            .ctx
            .out
            .app(&who.app)
            .map_or_else(|| "daepilot".into(), |(name, _)| name);
        let korean = self.ctx.consent.korean();
        let old = old.map(|v| safe::visible(&v));
        let login = m.autostart && self.login.can();
        let text = if korean {
            let change = old
                .map(|v| format!(" (지금 있는 {v} 버전 대신)"))
                .unwrap_or_default();
            let start = if login {
                " 컴퓨터에 로그인하면 daepilot과 함께 저절로 시작되고,"
            } else {
                ""
            };
            format!(
                "확장 {} {}{change} 설치를 허락할까요? 이 프로그램은 앱을 닫아도 뒤에서 돌고,{start} 이 컴퓨터에서 내가 할 수 있는 일은 무엇이든 할 수 있어요.",
                m.name, m.version
            )
        } else {
            let change = old
                .map(|v| format!(" in place of version {v}"))
                .unwrap_or_default();
            let start = if login {
                " starts by itself when you log in, and daepilot with it,"
            } else {
                ""
            };
            format!(
                "It wants to install the extension {} {}{change}. This program runs in the background, also while the app is closed,{start} and can do anything you can do on this computer.",
                m.name, m.version
            )
        };
        let grants: Vec<String> = m
            .grants
            .iter()
            .map(|g| json!(g).as_str().unwrap_or("").into())
            .collect();
        let [command, may, none, place] = if korean {
            ["명령", "권한", "없음", "위치"]
        } else {
            ["Command", "Grants", "none", "From"]
        };
        let detail = format!(
            "{command}: {}\n{may}: {}\n{place}: {}",
            folder::command_line(&m.command),
            if grants.is_empty() {
                none.into()
            } else {
                grants.join(", ")
            },
            safe::visible(&from.display().to_string())
        );
        let still = || !self.lock().stopped && self.ctx.out.is_open(who.conn);
        if self.noes.enough(&who.app) {
            return Err(self.ctx.consent.denied());
        }
        let question = Question { app, text, detail };
        let yes = self.ctx.consent.ask(&question, &still);
        let there = still();
        if there && self.ctx.consent.cannot().is_none() {
            self.noes.heard(&who.app, yes);
        }
        let yes = yes && there;
        if !yes {
            return Err(self.ctx.consent.denied());
        }

        let queue = self.queue(who);
        let _next = queue.lock().unwrap();
        let _op = self.ops.take();
        // the person took a while: is all of it still so?
        taken()?;
        let most = self.most(&who.app).ok_or_else(|| {
            Failure::new(ErrorKind::Forbidden, "the app may install none any more")
        })?;
        if m.grants.iter().any(|g| !most.contains(g)) {
            return Err(Failure::new(ErrorKind::Forbidden, "the app lost a grant"));
        }
        let name = m.name.clone();
        self.again(&name, || self.put(who, m, new, hash, login))?;
        self.starts_at_login(Some(&name));
        self.of(who, &name, |e| json!({ "extension": self.view(e) }))
    }

    /// Puts what is in `new` in place, and starts it if it is to run. With `ops` held.
    fn put(
        &self,
        who: &Caller,
        m: folder::Manifest,
        new: &Path,
        hash: String,
        login: bool,
    ) -> Result<(), Failure> {
        let last = {
            let st = self.lock();
            st.all.get(&m.name).map(|e| (e.record.clone(), e.trial))
        };
        if last.is_none() {
            // of one that is gone, maybe of another app
            self.clear(&m.name)?;
            self.settle(&m.name);
            Log::new(&self.dir, &m.name).remove();
        }
        let ran = self.halt(&m.name, "stopped for another version", Stop::Warned);
        let place = self.dir.join(&m.name);
        let hash_of_old = last.as_ref().map_or("", |(r, _)| &r.hash);
        let old = aside(&self.dir, &m.name, hash_of_old);
        let had = place.exists();
        if had && let Err(e) = rename(&place, &old) {
            if ran {
                self.start(&m.name);
            }
            return Err(e);
        }
        let record = Record {
            name: m.name.clone(),
            version: m.version,
            app: who.app.clone(),
            command: m.command,
            autostart: m.autostart,
            grants: m.grants,
            login,
            works: false,
            hash,
            refused: String::new(),
            off: last.as_ref().is_some_and(|(r, _)| r.off),
        };
        if let Err(e) =
            rename(new, &place).and_then(|()| safe::write(&self.record(&m.name), &record))
        {
            // back to what was there
            let _ = std::fs::remove_dir_all(&place);
            if had && rename(&old, &place).is_ok() && ran {
                self.start(&m.name);
            }
            return Err(e);
        }
        if let Some((last, false)) = last
            && (last.works && had)
        {
            self.keep_before(&last, &old);
        }
        // one that is on trial itself isn't kept: the one before it is
        let _ = std::fs::remove_dir_all(&old);
        let start = (record.autostart && !record.off) || ran;
        {
            let mut st = self.lock();
            let log = match st.all.get(&m.name) {
                Some(e) => e.log.clone(),
                None => Arc::new(Log::new(&self.dir, &m.name)),
            };
            log.say(&format!("version {} is installed", record.version));
            let ext = Ext::new(record, log, &self.dir);
            self.tell(&ext);
            st.all.insert(m.name.clone(), ext);
        }
        // the person agreed to less this time
        self.cut(&m.name);
        if start {
            self.start(&m.name);
        }
        Ok(())
    }
}

impl Extensions {
    /// Keeps the version in `old`, which worked, in case the one in its place doesn't.
    fn keep_before(&self, last: &Record, old: &Path) {
        let (folder, record) = before(&self.dir, &last.name);
        // the record is last: without it the folder is nothing
        if rename(old, &folder).is_ok() {
            let _ = safe::write(&record, last);
        }
    }

    /// The version before isn't needed any more.
    pub(super) fn settle(&self, name: &str) {
        let (folder, record) = before(&self.dir, name);
        let _ = std::fs::remove_file(record);
        let _ = std::fs::remove_dir_all(folder);
        if let Some(ext) = self.lock().all.get_mut(name) {
            ext.trial = false;
        }
    }

    /// The new version failed at its run number `run`: the one before is put back and started. The person agreed to
    /// that one too.
    pub(super) fn go_back(&self, name: &str, run: u64) {
        let _op = self.ops.take();
        let (failed, why, log) = {
            let st = self.lock();
            let ext = st.all.get(name).filter(|e| {
                // not started again, nor replaced meanwhile
                !st.stopped && e.trial && e.is == Is::Failed && e.run == run
            });
            let Some(ext) = ext else { return };
            let why = ext.error.clone().unwrap_or_default();
            (ext.record.clone(), why, ext.log.clone())
        };
        self.again(name, || {
            self.halt(name, "", Stop::AtOnce);
            let (folder, record) = before(&self.dir, name);
            let (place, new) = (self.dir.join(name), aside(&self.dir, name, &failed.hash));
            let Some(mut last) = safe::read::<Record>(&record) else {
                return;
            };
            (last.refused, last.off) = (failed.hash, false);
            let moved = rename(&place, &new)
                .and_then(|()| rename(&folder, &place).inspect_err(|_| _ = rename(&new, &place)));
            if let Err(e) = moved.and_then(|()| safe::write(&self.record(name), &last)) {
                return log.say(&format!(
                    "the version before can't be put back: {}",
                    e.message
                ));
            }
            self.settle(name);
            let _ = std::fs::remove_dir_all(&new);
            let message = format!(
                "version {} failed, so {} is back: {why}",
                failed.version, last.version
            );
            log.say(&message);
            let mut ext = Ext::new(last, log, &self.dir);
            ext.last_error = Some(Trouble::now(message));
            self.tell(&ext);
            self.lock().all.insert(name.into(), ext);
            self.cut(name);
            self.starts_at_login(None);
            self.start(name);
        });
    }
}

/// Where the version of extension `name` before this one is kept: its folder, and its record.
pub(super) fn before(dir: &Path, name: &str) -> (PathBuf, PathBuf) {
    let at = |end| dir.join(format!("{name}.before{end}"));
    (at(""), at(".json"))
}

/// What a daemon that ended in the middle left of the versions before: a folder without its record is none, and a
/// record without its folder is of one that was just put back.
pub(super) fn finish(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let name = file.split_once(".before").map(|(name, _)| name);
        let Some(name) = name.filter(|n| folder::name_ok(n)) else {
            continue;
        };
        let (folder, record) = before(dir, name);
        if !record.exists() {
            let _ = std::fs::remove_dir_all(folder);
        } else if !folder.exists() {
            let _ = std::fs::rename(record, dir.join(format!("{name}.json")));
        }
    }
}

/// Where the folder of extension `name`, of this hash, is while another takes its place.
pub(super) fn aside(dir: &Path, name: &str, hash: &str) -> PathBuf {
    dir.join(format!(".old-{name}.{hash}.{}", safe::id()))
}

/// Puts back the folders whose replacement never came, or came without its record: the daemon ended in the middle.
pub(super) fn put_back(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        let Some((name, rest)) = file.strip_prefix(".old-").and_then(|f| f.split_once('.')) else {
            continue;
        };
        if !folder::name_ok(name) {
            continue;
        }
        let place = dir.join(name);
        if place.exists() {
            let recorded = safe::read::<Record>(&dir.join(format!("{name}.json")));
            let still =
                rest.split_once('.').map(|(hash, _)| hash) == recorded.as_ref().map(|r| &*r.hash);
            let (folder, record) = before(dir, name);
            // the version before is in its place: `finish` goes on with that
            let went_back = record.exists() && !folder.exists();
            let gone = dir.join(format!(".gone-{}", safe::id()));
            if recorded.is_none() || !still || went_back || std::fs::rename(&place, gone).is_err() {
                continue;
            }
        }
        let _ = std::fs::rename(entry.path(), place);
    }
}

/// Renames a folder. Windows refuses for a moment after a program in it has ended.
pub(super) fn rename(from: &Path, to: &Path) -> Result<(), Failure> {
    let until = Instant::now() + Duration::from_secs(3);
    loop {
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if Instant::now() > until => {
                return Err(Failure::internal(format!(
                    "{} can't be moved: {e}",
                    from.display()
                )));
            }
            Err(_) => std::thread::sleep(Duration::from_millis(50)),
        }
    }
}
