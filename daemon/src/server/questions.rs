//! Several copies of an app that start for the first time together: the user is asked once, for all of them.

use super::lock;
use crate::peer;
use daepilot_protocol::{Failure, Grant};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How long a yes also is for one who asks the same, while who asked is still connected: that one is about to save its
/// token, and the other has just looked for it.
const YES: Duration = Duration::from_secs(10);

/// What `app.register` asks the user, as the user sees it.
pub struct Wish {
    pub app: String,
    pub name: String,
    pub exe: String,
    pub grants: Vec<Grant>,
}

impl Wish {
    /// Whether a yes to this is a yes to `other`.
    fn covers(&self, other: &Wish) -> bool {
        self.app == other.app
            && self.name == other.name
            && peer::same_exe(&self.exe, &other.exe)
            && other.grants.iter().all(|g| self.grants.contains(g))
    }
}

/// The app's token and grants.
pub type Given = Result<(String, Vec<Grant>), Failure>;

enum State {
    Asking,
    /// None: who asked is gone, and with it the question
    Answered(Option<Given>, Instant),
}

pub struct Question {
    wish: Wish,
    /// the connection it was asked on
    conn: u64,
    state: Mutex<State>,
    answered: Condvar,
}

impl Question {
    fn answer(&self, given: Option<Given>) {
        let mut s = lock(&self.state);
        if matches!(*s, State::Asking) {
            *s = State::Answered(given, Instant::now());
            self.answered.notify_all();
        }
    }

    fn is_up(&self) -> bool {
        matches!(*lock(&self.state), State::Asking)
    }

    /// Whether it says something to one who asks the same now.
    fn stands(&self, there: &impl Fn(u64, &str, &str) -> bool) -> bool {
        match &*lock(&self.state) {
            State::Asking => true,
            State::Answered(Some(Ok((token, _))), at) => {
                at.elapsed() < YES && there(self.conn, &self.wish.app, token)
            }
            State::Answered(..) => false,
        }
    }

    /// Waits for the answer. None: nobody will give one.
    fn wait(&self, still: &dyn Fn() -> bool) -> Option<Given> {
        let mut s = lock(&self.state);
        loop {
            match &*s {
                State::Answered(given, _) => return given.clone(),
                State::Asking if !still() => return None,
                State::Asking => {
                    let wait = self.answered.wait_timeout(s, Duration::from_millis(100));
                    s = wait.unwrap_or_else(|e| e.into_inner()).0;
                }
            }
        }
    }
}

/// The question of one that asks. Dropped without an answer it is over too.
pub struct Mine(Arc<Question>);

impl Mine {
    /// `given`: None when who asked left before the user answered.
    pub fn answer(self, given: Option<Given>) {
        self.0.answer(given);
    }
}

impl Drop for Mine {
    fn drop(&mut self) {
        self.0.answer(None);
    }
}

#[derive(Default)]
pub struct Questions(Mutex<Vec<Arc<Question>>>);

impl Questions {
    /// What was answered to the same question, waited for if it is on the screen. Err: it has to be asked. Another one
    /// about the same app is waited for too: who takes the place of whom isn't known before.
    /// `there`: whether a connection is open and an app's token its own.
    pub fn same(
        &self,
        wish: Wish,
        conn: u64,
        still: &dyn Fn() -> bool,
        there: impl Fn(u64, &str, &str) -> bool,
    ) -> Result<Option<Given>, Mine> {
        loop {
            let other = {
                let mut all = lock(&self.0);
                all.retain(|q| q.stands(&there));
                let same = |q: &&Arc<Question>| q.conn != conn && q.wish.covers(&wish);
                let before = |q: &&Arc<Question>| q.wish.app == wish.app && q.is_up();
                match all.iter().find(same).or_else(|| all.iter().find(before)) {
                    Some(q) => q.clone(),
                    None => {
                        let q = Arc::new(Question {
                            wish,
                            conn,
                            state: Mutex::new(State::Asking),
                            answered: Condvar::new(),
                        });
                        all.push(q.clone());
                        return Err(Mine(q));
                    }
                }
            };
            let given = other.wait(still).filter(|_| other.wish.covers(&wish));
            if given.is_some() || !still() {
                return Ok(given);
            }
        }
    }
}
