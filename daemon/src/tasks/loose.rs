//! What the user agreed to for agents that can't be held to all a task promises: once per app and agent, in a system
//! dialog that says what the agent may do. Kept in the app's folder, so it goes with the app.

use super::agent::{Agent, Held, Work};
use super::store::Store;
use crate::module::{Caller, Ctx, Question};
use crate::safe;
use daepilot_protocol::{ErrorKind, Failure};
use std::collections::{HashMap, HashSet};
use std::sync::{Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

/// After a no the user isn't asked again for this long: an app may try over and over.
const LATER: Duration = Duration::from_secs(5 * 60);
/// How often who waits for another's answer looks whether it still has to.
const LOOK: Duration = Duration::from_millis(200);

type Pair = (String, &'static str);

pub struct Loose {
    ctx: Ctx,
    state: Mutex<State>,
    answered: Condvar,
}

#[derive(Default)]
struct State {
    /// dialogs that are open
    asking: HashSet<Pair>,
    refused: HashMap<Pair, Instant>,
}

/// What an agent may do, as the user is told: (English, Korean).
fn risks(agent: &dyn Agent) -> [String; 2] {
    let (mut en, mut ko) = (vec![], vec![]);
    let ways = [
        (Work::Answers, "When it only answers:", "답만 할 때:"),
        (
            Work::Folder,
            "When it works in a folder:",
            "폴더에서 일할 때:",
        ),
    ];
    for (work, title, title_ko) in ways {
        if let Held::Loose(e, k) = agent.held(work) {
            en.push(format!("{title} {e}"));
            ko.push(format!("{title_ko} {k}"));
        }
    }
    [en.join("\n\n"), ko.join("\n\n")]
}

impl Loose {
    pub fn new(ctx: Ctx) -> Loose {
        Loose {
            ctx,
            state: Mutex::default(),
            answered: Condvar::new(),
        }
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Whether the user agreed to what this agent may do now. (Not to what it could do before an update.)
    pub fn agreed(&self, store: &Store, app: &str, agent: &dyn Agent) -> bool {
        let Ok(file) = store.agreed(app) else {
            return false;
        };
        let all: HashMap<String, String> = safe::read(&file).unwrap_or_default();
        all.get(agent.id()) == Some(&risks(agent)[0])
    }

    /// Asks the user, unless they agreed before. Many who ask at once share one dialog.
    pub fn ask(&self, store: &Store, who: &Caller, agent: &dyn Agent) -> Result<(), Failure> {
        let still = || self.ctx.out.is_open(who.conn);
        let pair = (who.app.clone(), agent.id());
        let mut st = self.lock();
        loop {
            if self.agreed(store, &who.app, agent) {
                return Ok(());
            }
            if st.refused.get(&pair).is_some_and(|at| at.elapsed() < LATER) {
                return Err(self.ctx.consent.denied());
            }
            if !still() {
                let words = "nobody waits for the answer any more";
                return Err(Failure::new(ErrorKind::ConsentDenied, words));
            }
            if st.asking.insert(pair.clone()) {
                break;
            }
            let waited = self.answered.wait_timeout(st, LOOK);
            st = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
        drop(st);

        let yes = self
            .ctx
            .consent
            .ask(&self.question(&who.app, agent), &still);
        // with the lock, which `removed` takes before the app's folder goes: nothing is kept for one that is gone
        let mut st = self.lock();
        // (gone, or nobody to ask: nobody said no)
        let there = still();
        let said_no = there && self.ctx.consent.cannot().is_none();
        let saved = if yes && there {
            self.keep(store, &who.app, agent)
        } else {
            if said_no {
                st.refused.insert(pair.clone(), Instant::now());
            }
            Err(self.ctx.consent.denied())
        };
        st.asking.remove(&pair);
        self.answered.notify_all();
        saved
    }

    fn keep(&self, store: &Store, app: &str, agent: &dyn Agent) -> Result<(), Failure> {
        store.empty(app).map_err(Failure::internal)?; // (makes the app's folder)
        let file = store.agreed(app).map_err(Failure::internal)?;
        let mut all: HashMap<String, String> = safe::read(&file).unwrap_or_default();
        let [words, _] = risks(agent);
        all.insert(agent.id().into(), words);
        safe::write(&file, &all)
    }

    fn question(&self, app: &str, agent: &dyn Agent) -> Question {
        let korean = self.ctx.consent.korean();
        let app = match self.ctx.out.app(app) {
            Some((name, _)) => name,
            // (an extension isn't registered)
            None => match app.strip_prefix("ext:") {
                Some(name) => format!("the extension {name}"),
                None if app.is_empty() => "daepilot".into(),
                None => app.into(),
            },
        };
        let (name, [en, ko]) = (agent.name(), risks(agent));
        if korean {
            Question {
                app,
                text: format!(
                    "에이전트 {name}에 일을 맡기려고 해요. 이 에이전트는 묻지 않고 아래 일을 할 수 있고, daepilot이 막지 못해요. \
                     앱을 제거할 때까지 허락할까요?"
                ),
                detail: ko,
            }
        } else {
            Question {
                app,
                text: format!(
                    "It wants to give tasks to the agent {name}. Without asking you, this agent may do what is said below, \
                     and daepilot can't prevent it. Allow this until the app is removed?"
                ),
                detail: en,
            }
        }
    }

    /// The app is gone, and so is what the user said about it.
    pub fn removed(&self, app: &str) {
        self.lock().refused.retain(|(a, _), _| a != app);
    }
}
