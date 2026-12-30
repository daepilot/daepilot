//! How much each app has its user's agents work: for the user, who pays for them. Never what was asked or answered.

use crate::safe;
use crate::server::files;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

const HOUR_MS: u64 = 60 * 60 * 1000;
/// As long as tasks are kept.
const KEPT_MS: u64 = super::KEPT_MS;

/// What one agent did for one app in the tasks that began in one hour.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Row {
    /// when that hour began
    pub at: u64,
    pub app: String,
    pub agent: String,
    pub tasks: u64,
    /// how long they ran
    pub ms: u64,
}

pub struct Usage {
    home: PathBuf,
    rows: Mutex<Vec<Row>>,
}

impl Usage {
    pub fn new(home: &Path) -> Usage {
        Usage {
            home: home.into(),
            rows: Mutex::new(safe::read(&Usage::file(home)).unwrap_or_default()),
        }
    }

    fn file(home: &Path) -> PathBuf {
        home.join("usage.json")
    }

    fn lock(&self) -> MutexGuard<'_, Vec<Row>> {
        self.rows.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn save(&self, rows: &[Row]) {
        if let Err(e) = safe::write(&Usage::file(&self.home), &rows) {
            files::log(&self.home, &format!("usage.json can't be written: {e}"));
        }
    }

    /// A task began at `at`.
    pub fn began(&self, app: &str, agent: &str, at: u64) {
        let hour = at - at % HOUR_MS;
        let mut rows = self.lock();
        rows.retain(|r| r.at + KEPT_MS > at);
        match rows.iter_mut().find(|r| r.is(app, agent, hour)) {
            Some(r) => r.tasks += 1,
            None => rows.push(Row {
                at: hour,
                app: app.into(),
                agent: agent.into(),
                tasks: 1,
                ms: 0,
            }),
        }
        self.save(&rows);
    }

    /// The task that began at `at` ended after `ms`.
    pub fn ran(&self, app: &str, agent: &str, at: u64, ms: u64) {
        let mut rows = self.lock();
        // (none: its app was removed meanwhile)
        if let Some(r) = rows
            .iter_mut()
            .find(|r| r.is(app, agent, at - at % HOUR_MS))
        {
            r.ms += ms;
            self.save(&rows);
        }
    }

    pub fn list(&self, now: u64) -> Vec<Row> {
        let rows = self.lock();
        rows.iter()
            .filter(|r| r.at + KEPT_MS > now)
            .cloned()
            .collect()
    }

    pub fn removed(&self, app: &str) {
        let mut rows = self.lock();
        let before = rows.len();
        rows.retain(|r| r.app != app);
        if rows.len() != before {
            self.save(&rows);
        }
    }
}

impl Row {
    fn is(&self, app: &str, agent: &str, hour: u64) -> bool {
        self.at == hour && self.app == app && self.agent == agent
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hours_add_up_and_old_ones_go() {
        let dir = crate::tasks::fake::temp();
        let u = Usage::new(dir.path());
        let t = 500_000 * HOUR_MS;
        u.began("a", "claude-code", t + 5);
        u.ran("a", "claude-code", t + 5, 1000);
        u.began("a", "claude-code", t + 9);
        u.began("a", "codex", t + 9);
        // it ends in the next hour, and counts where it began
        u.ran("a", "claude-code", t + 9, HOUR_MS);
        u.began("b", "codex", t + HOUR_MS);
        // it's there after a restart
        let u = Usage::new(dir.path());
        let rows = u.list(t + HOUR_MS);
        let short: Vec<_> = rows
            .iter()
            .map(|r| (r.app.as_str(), r.agent.as_str(), r.tasks, r.ms))
            .collect();
        assert_eq!(
            short,
            [
                ("a", "claude-code", 2, HOUR_MS + 1000),
                ("a", "codex", 1, 0),
                ("b", "codex", 1, 0)
            ]
        );
        u.removed("a");
        // a task of it that ends now brings nothing back
        u.ran("a", "codex", t + 9, 5);
        assert_eq!(u.list(t).len(), 1);
        assert_eq!(u.list(t + HOUR_MS + KEPT_MS), []);
        u.began("c", "codex", t + 2 * KEPT_MS);
        assert_eq!(Usage::new(dir.path()).list(t).len(), 1);
    }
}
