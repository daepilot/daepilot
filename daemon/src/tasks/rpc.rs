//! JSON-RPC over an agent's stdin and stdout, a message a line: what acp.rs and codex.rs have in common. Both ends ask;
//! what the agent asks may wait for the person while the rest goes on.

use super::agent::{Run, Silence, TICK, failure};
use super::child::{Child, Input, Next};
use daepilot_protocol::{ErrorKind, Failure};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

/// What an agent says by itself.
pub trait Peer {
    fn told(&mut self, rpc: &Rpc, method: &str, params: &Value) -> Result<(), Failure>;
    /// It waits for an answer to `id`: `Rpc::answer`, `Rpc::put` or `Rpc::unknown`.
    fn asked(&mut self, rpc: &Rpc, id: Value, method: &str, params: &Value) -> Result<(), Failure>;
    /// It has said nothing for a moment.
    fn quiet(&mut self, _rpc: &Rpc) -> Result<(), Failure> {
        Ok(())
    }
}

/// What came of one look: an answer to a request of ours.
type Answered = Option<(u64, Result<Value, Value>)>;

#[derive(Default)]
struct Asks {
    open: AtomicUsize,
    /// how often something was not allowed
    noes: AtomicUsize,
    /// what got a yes or a no, by the agent's own id for it. The last one counts: it may ask twice about one thing
    answered: Mutex<HashMap<String, bool>>,
    /// questions it took back
    withdrawn: Mutex<HashSet<String>>,
    over: AtomicBool,
}

pub struct Rpc {
    pub child: Child,
    run: Arc<Run>,
    asks: Arc<Asks>,
    count: u64,
}

impl Drop for Rpc {
    fn drop(&mut self) {
        self.asks.over.store(true, Ordering::SeqCst);
    }
}

/// A question of the agent's: what a yes and a no look like to it.
pub struct Question {
    pub id: Value,
    /// its id for what it wants to do
    pub item: String,
    pub yes: Value,
    pub no: Value,
}

impl Question {
    fn answer(self, asks: &Asks, input: &Input, yes: bool) {
        asks.answered.lock().unwrap().insert(self.item, yes);
        if !yes {
            asks.noes.fetch_add(1, Ordering::SeqCst);
        }
        let result = if yes { self.yes } else { self.no };
        reply(input, self.id, result);
    }
}

fn reply(input: &Input, id: Value, result: Value) {
    input.line(&json!({ "jsonrpc": "2.0", "id": id, "result": result }));
}

impl Rpc {
    pub fn new(child: Child, run: &Arc<Run>) -> Rpc {
        Rpc {
            child,
            run: run.clone(),
            asks: Arc::default(),
            count: 0,
        }
    }

    /// Asks it something. The number its answer has.
    pub fn send(&mut self, method: &str, params: Value) -> u64 {
        self.count += 1;
        // (when it has ended already, `step` says why)
        self.child.input.line(
            &json!({ "jsonrpc": "2.0", "id": self.count, "method": method, "params": params }),
        );
        self.count
    }

    pub fn tell(&self, method: &str, params: Value) {
        self.child
            .input
            .line(&json!({ "jsonrpc": "2.0", "method": method, "params": params }));
    }

    /// Asks it something, to its answer. Err inside: its error. With `max` it has that long.
    pub fn call(
        &mut self,
        peer: &mut impl Peer,
        method: &str,
        params: Value,
        max: Option<Duration>,
    ) -> Result<Result<Value, Value>, Failure> {
        let n = self.send(method, params);
        let (mut silence, began) = (Silence::new(), Instant::now());
        loop {
            if let Some((id, answer)) = self.step(peer, &mut silence)?
                && id == n
            {
                return Ok(answer);
            }
            if max.is_some_and(|m| began.elapsed() > m) {
                let words = format!("the agent didn't answer to {method} in time");
                return Err(Failure::new(ErrorKind::AgentFailed, words));
            }
        }
    }

    /// Takes the next thing it says, if it says something soon.
    pub fn step(
        &mut self,
        peer: &mut impl Peer,
        silence: &mut Silence,
    ) -> Result<Answered, Failure> {
        let mut v = match self.child.next(TICK) {
            Next::Line(v) => v,
            Next::Quiet => {
                if self.asks.open.load(Ordering::SeqCst) > 0 {
                    silence.heard();
                }
                silence.check()?;
                peer.quiet(self)?;
                return Ok(None);
            }
            Next::End => return Err(failure(&self.child.complaint())),
        };
        silence.heard();
        let (id, params) = (v["id"].take(), v["params"].take());
        match v["method"].as_str() {
            Some(method) if id.is_null() => peer.told(self, method, &params)?,
            Some(method) => peer.asked(self, id, method, &params)?,
            None => {
                let answer = match v["error"].take() {
                    Value::Null => Ok(v["result"].take()),
                    e => Err(e),
                };
                return Ok(id.as_u64().map(|id| (id, answer)));
            }
        }
        Ok(None)
    }

    pub fn answer(&self, q: Question, yes: bool) {
        q.answer(&self.asks, &self.child.input, yes);
    }

    /// Leaves a question to the person, and waits for the answer on a thread of its own.
    pub fn put(&self, q: Question, tool: String, given: Value) {
        let (asks, input) = (self.asks.clone(), self.child.input.clone());
        asks.open.fetch_add(1, Ordering::SeqCst);
        let answered = self.run.ask(&tool, given);
        thread::spawn(move || {
            let id = q.id.to_string();
            let still = || {
                !asks.over.load(Ordering::SeqCst) && !asks.withdrawn.lock().unwrap().contains(&id)
            };
            let yes = answered(&still);
            if still() {
                q.answer(&asks, &input, yes);
            }
            asks.open.fetch_sub(1, Ordering::SeqCst);
        });
    }

    /// Answers what isn't a question of yes or no.
    pub fn reply(&self, id: Value, result: Value) {
        reply(&self.child.input, id, result);
    }

    /// Nothing we do for it.
    pub fn unknown(&self, id: Value) {
        let error = json!({ "code": -32601, "message": "not supported" });
        self.child
            .input
            .line(&json!({ "jsonrpc": "2.0", "id": id, "error": error }));
    }

    pub fn withdraw(&self, id: &Value) {
        self.asks.withdrawn.lock().unwrap().insert(id.to_string());
    }

    pub fn agreed(&self, item: &str) -> bool {
        self.asks.answered.lock().unwrap().get(item) == Some(&true)
    }

    pub fn refused(&self, item: &str) -> bool {
        self.asks.answered.lock().unwrap().get(item) == Some(&false)
    }

    /// The next thing with this id is another one.
    pub fn forget(&self, item: &str) {
        self.asks.answered.lock().unwrap().remove(item);
    }

    pub fn noes(&self) -> usize {
        self.asks.noes.load(Ordering::SeqCst)
    }
}

/// An error's own words.
pub fn words(e: &Value) -> String {
    let data = &e["data"];
    let more = [&data["message"], &data["details"], &data["error"], data];
    let more = more.iter().find_map(|m| m.as_str()).unwrap_or("");
    let first = e["message"].as_str().unwrap_or("");
    if more.is_empty() || first.contains(more) {
        first.into()
    } else {
        format!("{first}: {more}")
    }
}
