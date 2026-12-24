//! The questions that wait for the user's yes, for an app that shows them.

use crate::link::{Conn, lock};
use daepilot_protocol::Approval;
use serde::Deserialize;
use serde_json::{Value, json};
use std::sync::{Arc, Mutex};

type OnWaiting = Arc<dyn Fn(&[Approval]) + Send + Sync>;

#[derive(Deserialize)]
pub struct All {
    pub approvals: Vec<Approval>,
}

#[derive(Default)]
struct Waiting {
    /// the oldest first; None before the daemon was asked
    all: Option<Vec<Approval>>,
    hear: Vec<OnWaiting>,
}

#[derive(Clone, Default)]
pub struct Prompts(Arc<Mutex<Waiting>>);

impl Prompts {
    pub fn add(&self, f: OnWaiting) {
        lock(&self.0).hear.push(f);
    }

    /// Asks for all that wait, if somebody wants to know.
    pub fn back(&self, conn: &Conn) {
        if lock(&self.0).hear.is_empty() {
            return;
        }
        let me = self.clone();
        let _ = conn.ask("approval.list", json!({}), move |answer| {
            if let Some(all) = answer.ok().and_then(|v| All::deserialize(v).ok()) {
                me.change(|w| w.all = Some(all.approvals));
            }
        });
    }

    pub fn event(&self, method: &str, params: &Value) {
        match method {
            "approval.requested" => {
                if let Ok(new) = Approval::deserialize(&params["approval"]) {
                    self.change(|w| {
                        // listed already, when it came up while the daemon was asked for all
                        let all = w.all.iter_mut();
                        let without = all.filter(|all| all.iter().all(|a| a.id != new.id));
                        without.for_each(|all| all.push(new.clone()));
                    });
                }
            }
            "approval.resolved" => {
                self.change(|w| {
                    w.all
                        .iter_mut()
                        .for_each(|a| a.retain(|a| params["id"] != *a.id))
                });
            }
            _ => {}
        }
    }

    fn change(&self, how: impl FnOnce(&mut Waiting)) {
        let (all, hear) = {
            let mut w = lock(&self.0);
            how(&mut w);
            (w.all.clone(), w.hear.clone())
        };
        if let Some(all) = all {
            hear.iter().for_each(|f| f(&all));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_prompt_that_is_listed_and_told_is_shown_once() {
        let prompts = Prompts::default();
        let seen: Arc<Mutex<Vec<usize>>> = Arc::default();
        let s = seen.clone();
        prompts.add(Arc::new(move |all| lock(&s).push(all.len())));
        let approval = |id: &str| json!({ "id": id, "tool": "Bash", "input": {}, "askedAt": 1 });
        // the daemon had it when it was asked for all, and told of it after its answer
        let all = All::deserialize(json!({ "approvals": [approval("a")] })).unwrap();
        prompts.change(|w| w.all = Some(all.approvals));
        for id in ["a", "b"] {
            prompts.event("approval.requested", &json!({ "approval": approval(id) }));
        }
        assert_eq!(*lock(&seen), [1, 1, 2]);
    }
}
