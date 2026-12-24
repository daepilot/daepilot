//! Putting one in place, once the person agreed to it.

use super::*;
use std::path::Path;

const LIMIT: folder::Limit = folder::Limit {
    bytes: 256 * 1024 * 1024,
    files: 50_000,
};

impl Extensions {
    pub(super) fn install(&self, who: &Caller, path: &str) -> Result<Value, Failure> {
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
        let done = self.copied(who, from);
        self.lock().installing.remove(&who.app);
        done
    }

    /// Copies the folder, and goes on with the copy.
    fn copied(&self, who: &Caller, from: &Path) -> Result<Value, Failure> {
        safe::create_dir(&self.dir).map_err(Failure::internal)?;
        let new = self.dir.join(format!(".new-{}", safe::id()));
        let done = folder::copy(from, &new, LIMIT).and_then(|()| self.agreed(who, from, &new));
        let _ = std::fs::remove_dir_all(&new);
        done
    }

    /// Asks the person about the copy in `new`, and puts it in place.
    fn agreed(&self, who: &Caller, from: &Path, new: &Path) -> Result<Value, Failure> {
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
        let text = if korean {
            let change = old
                .map(|v| format!(" (지금 있는 {v} 버전 대신)"))
                .unwrap_or_default();
            format!(
                "확장 {} {}{change} 설치를 허락할까요? 이 프로그램은 앱을 닫아도 뒤에서 돌고, 이 컴퓨터에서 내가 할 수 있는 일은 무엇이든 할 수 있어요.",
                m.name, m.version
            )
        } else {
            let change = old
                .map(|v| format!(" in place of version {v}"))
                .unwrap_or_default();
            format!(
                "It wants to install the extension {} {}{change}. This program runs in the background, also while the app is closed, and can do anything you can do on this computer.",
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
        let yes = self
            .ctx
            .consent
            .ask(&Question { app, text, detail }, &still)
            && still();
        if !yes {
            return Err(self.ctx.consent.denied());
        }

        let _op = self.ops.lock().unwrap();
        // the person took a while: is all of it still so?
        taken()?;
        let most = self
            .most(&who.app)
            .ok_or_else(|| Failure::new(ErrorKind::Forbidden, "the app was removed"))?;
        if m.grants.iter().any(|g| !most.contains(g)) {
            return Err(Failure::new(ErrorKind::Forbidden, "the app lost a grant"));
        }
        let name = m.name.clone();
        self.again(&name, || self.put(who, m, new))?;
        self.of(who, &name, |e| json!({ "extension": e.view() }))
    }

    /// Puts what is in `new` in place, and starts it if it is to run. With `ops` held.
    fn put(&self, who: &Caller, m: folder::Manifest, new: &Path) -> Result<(), Failure> {
        let off = {
            let st = self.lock();
            st.all.get(&m.name).map(|e| e.record.off)
        };
        if off.is_none() {
            // of one that is gone, maybe of another app
            self.clear(&m.name)?;
        }
        let ran = self.halt(&m.name, "stopped for another version", Stop::Warned);
        let place = self.dir.join(&m.name);
        let old = aside(&self.dir, &m.name);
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
            off: off.unwrap_or(false),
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
        if start {
            self.start(&m.name);
        }
        Ok(())
    }
}

/// Where the folder of extension `name` is while another takes its place.
pub(super) fn aside(dir: &Path, name: &str) -> PathBuf {
    dir.join(format!(".old-{name}.{}", safe::id()))
}

/// Puts back the folders whose replacement never came: the daemon ended in the middle.
pub(super) fn put_back(dir: &Path) {
    for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
        let file = entry.file_name().to_string_lossy().into_owned();
        if let Some((name, _)) = file.strip_prefix(".old-").and_then(|f| f.split_once('.'))
            && folder::name_ok(name)
            && !dir.join(name).exists()
        {
            let _ = std::fs::rename(entry.path(), dir.join(name));
        }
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
