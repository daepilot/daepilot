//! Approval prompts: what an agent or an app wants a yes for, and who may say it.
//!
//! Protects against: an app without `process` saying yes for the user (its tasks' prompts go to the person at the
//! computer, and no method answers them); an app seeing or answering another app's prompts; a prompt answered twice, or
//! after nobody waits for it; an agent hiding part of what it wants to do from the person (invisible characters are
//! written out, a cut is said).
//! Doesn't protect against: an app that holds `process` saying yes without asking anyone (it may start any program
//! anyway), an agent that does something else than it said, or a person who says yes to everything.

use crate::module::*;
use crate::safe;
use daepilot_protocol::{AnsweredBy, Approval, ApprovalAsk, Choice, ErrorKind, Failure, Grant};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant};

/// A prompt ends when its app has had no connection for this long.
const GONE: Duration = Duration::from_secs(30);
/// How long an answer is kept for whoever still waits for it.
const KEPT: Duration = Duration::from_secs(5 * 60);
const WAIT_MAX: Duration = Duration::from_secs(60);
/// How often a task that waits is asked whether it still does.
const LOOK: Duration = Duration::from_millis(200);
/// What one app may have waiting for an answer, and how many of its answers are kept.
const WAITING_MAX: usize = 1000;
const WAITING_BYTES: usize = 32 * 1024 * 1024;
const ANSWERS_MAX: usize = 1000;
/// The most a person is shown of a tool's input.
const SHOWN: usize = 1500;

struct Entry {
    app: String,
    approval: Approval,
    /// of what the app put in it
    bytes: usize,
    /// since when its app has no connection
    alone: Option<Instant>,
    answer: Option<(Choice, Instant)>,
}

#[derive(Default)]
struct State {
    next: u64,
    /// by the order they were asked
    prompts: BTreeMap<u64, Entry>,
    /// open connections: whose, and whether they may answer
    conns: HashMap<u64, (String, bool)>,
    /// (app, task): the tools the user always allows in its conversation
    always: HashMap<(String, String), HashSet<String>>,
    sweeping: bool,
    stopped: bool,
}

impl State {
    fn find(&mut self, app: &str, id: &str) -> Result<&mut Entry, Failure> {
        let mine = self
            .prompts
            .values_mut()
            .find(|e| e.app == app && e.approval.id == id);
        mine.ok_or_else(|| Failure::new(ErrorKind::NotFound, "no such prompt"))
    }
}

pub struct Approvals {
    ctx: Ctx,
    me: Weak<Approvals>,
    state: Mutex<State>,
    changed: Condvar,
    gone: Duration,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wait {
    id: String,
    wait_ms: u64,
}

#[derive(Deserialize)]
struct Answer {
    id: String,
    choice: Choice,
}

impl Approvals {
    pub fn new(ctx: Ctx) -> Arc<Approvals> {
        Approvals::with(ctx, GONE)
    }

    fn with(ctx: Ctx, gone: Duration) -> Arc<Approvals> {
        Arc::new_cyclic(|me| Approvals {
            ctx,
            me: me.clone(),
            state: Mutex::default(),
            changed: Condvar::new(),
            gone,
        })
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap()
    }

    /// Puts a prompt up. None: the daemon is stopping.
    fn put(
        &self,
        app: &str,
        task: Option<&str>,
        ask: ApprovalAsk,
        bytes: usize,
        answered_by: AnsweredBy,
    ) -> Option<Approval> {
        let approval = Approval {
            id: safe::id(),
            ask,
            task: task.map(String::from),
            answered_by,
            asked_at: safe::now_ms(),
        };
        let sweep = {
            let mut st = self.lock();
            if st.stopped {
                return None;
            }
            st.next += 1;
            let n = st.next;
            st.prompts.insert(
                n,
                Entry {
                    app: app.into(),
                    approval: approval.clone(),
                    bytes,
                    alone: None,
                    answer: None,
                },
            );
            !std::mem::replace(&mut st.sweeping, true)
        };
        if sweep {
            let me = self.me.clone();
            std::thread::spawn(move || sweeper(me));
        }
        self.ctx.out.to_app(
            app,
            None,
            "approval.requested",
            json!({ "approval": approval }),
        );
        Some(approval)
    }

    /// Ends a prompt with `choice`, unless it has ended. What it ended with, and whether that was this.
    fn end(
        &self,
        app: &str,
        id: &str,
        choice: Choice,
        by_app: bool,
    ) -> Result<(Choice, bool), Failure> {
        {
            let mut st = self.lock();
            let e = st.find(app, id)?;
            if by_app && e.approval.answered_by == AnsweredBy::Dialog {
                return Err(Failure::new(
                    ErrorKind::Forbidden,
                    "only the person at the computer answers this",
                ));
            }
            if by_app && choice == Choice::Always && !e.approval.ask.can_always {
                return Err(Failure::invalid(
                    "this prompt can't be answered with always",
                ));
            }
            if let Some((c, _)) = e.answer {
                return Ok((c, false));
            }
            e.answer = Some((choice, Instant::now()));
            // the answer is all that's still needed of it
            e.bytes = 0;
            let ask = &mut e.approval.ask;
            (ask.input, ask.context) = (Value::Null, Value::Null);
            let tool = std::mem::take(&mut ask.tool);
            if let (Choice::Always, Some(task)) = (choice, e.approval.task.clone()) {
                st.always
                    .entry((app.into(), task))
                    .or_default()
                    .insert(tool);
            }
            let old = |(n, e): (&u64, &Entry)| (e.app == app && e.answer.is_some()).then_some(*n);
            let answered: Vec<u64> = st.prompts.iter().filter_map(old).collect();
            if answered.len() > ANSWERS_MAX {
                st.prompts.remove(&answered[0]);
            }
        }
        self.changed.notify_all();
        self.ctx.out.to_app(
            app,
            None,
            "approval.resolved",
            json!({ "id": id, "choice": choice }),
        );
        Ok((choice, true))
    }

    /// The answer, once there is one: at most `max`, and only while `still`.
    fn wait(
        &self,
        app: &str,
        id: &str,
        max: Option<Duration>,
        still: &dyn Fn() -> bool,
    ) -> Result<Option<Choice>, Failure> {
        let until = max.map(|m| Instant::now() + m);
        loop {
            {
                let mut st = self.lock();
                if let Some((c, _)) = st.find(app, id)?.answer {
                    return Ok(Some(c));
                }
                let left = until.map_or(LOOK, |u| u.saturating_duration_since(Instant::now()));
                if left.is_zero() {
                    return Ok(None);
                }
                drop(self.changed.wait_timeout(st, left.min(LOOK)).unwrap());
            }
            if !still() {
                return Ok(None);
            }
        }
    }

    /// Whether `app` answers its own prompts, and its name. An extension isn't registered: its connections tell.
    fn own(&self, app: &str) -> (bool, String) {
        match self.ctx.out.app(app) {
            Some((name, grants)) => (grants.contains(&Grant::Process), name),
            None => {
                let name = match app.strip_prefix("ext:") {
                    Some(name) => format!("the extension {name}"),
                    None if app.is_empty() => "daepilot".into(),
                    None => app.into(),
                };
                (
                    self.lock().conns.values().any(|(a, may)| a == app && *may),
                    name,
                )
            }
        }
    }

    /// Withdraws what nobody waits for and drops old answers. False: nothing left to look after.
    fn sweep(&self) -> bool {
        let mut over = vec![];
        let more = {
            let mut st = self.lock();
            let State { prompts, conns, .. } = &mut *st;
            prompts.retain(|_, e| match e.answer {
                Some((_, at)) => at.elapsed() < KEPT,
                None => {
                    if conns.values().any(|(app, may)| {
                        *app == e.app && (*may || e.approval.answered_by == AnsweredBy::Dialog)
                    }) {
                        e.alone = None;
                    } else if e.alone.get_or_insert_with(Instant::now).elapsed() >= self.gone {
                        over.push((e.app.clone(), e.approval.id.clone()));
                    }
                    true
                }
            });
            st.sweeping = !st.prompts.is_empty();
            st.sweeping
        };
        self.withdraw(over);
        more
    }

    fn withdraw(&self, prompts: Vec<(String, String)>) {
        for (app, id) in prompts {
            let _ = self.end(&app, &id, Choice::Withdrawn, false);
        }
    }

    fn waiting(&self, of: impl Fn(&Entry) -> bool) -> Vec<(String, String)> {
        let st = self.lock();
        st.prompts
            .values()
            .filter(|e| e.answer.is_none() && of(e))
            .map(|e| (e.app.clone(), e.approval.id.clone()))
            .collect()
    }
}

fn sweeper(me: Weak<Approvals>) {
    while let Some(a) = me.upgrade() {
        if !a.sweep() {
            return;
        }
        let pause = (a.gone / 4).min(Duration::from_secs(1));
        drop(a);
        std::thread::sleep(pause);
    }
}

/// What a tool wants, for a person to read: (the sentence, what's below it).
fn question(ask: &ApprovalAsk, korean: bool) -> (String, String) {
    let mut tool: String = safe::visible(&ask.tool).chars().take(100).collect();
    // some agents have the model give it: what isn't one word mustn't read as this question's own
    if !tool
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "_-".contains(c))
    {
        tool = format!(
            "\u{201c}{}\u{201d}",
            tool.replace(['\u{201c}', '\u{201d}'], "'")
        );
    }
    let input: Vec<char> =
        safe::visible_lines(&serde_json::to_string_pretty(&ask.input).unwrap_or_default())
            .chars()
            .collect();
    let mut text = if korean {
        format!("에이전트가 {tool} 도구를 쓰려고 해요. 이번 한 번만 허락할까요?")
    } else {
        format!("Its agent wants to use {tool}. Allow it this once?")
    };
    if input.len() <= SHOWN {
        return (text, input.into_iter().collect());
    }
    // both ends: a command's harm may be behind a lot of nothing
    let half = SHOWN / 2;
    let (start, end): (String, String) = (
        input[..half].iter().collect(),
        input[input.len() - half..].iter().collect(),
    );
    let cut = input.len() - 2 * half;
    let left_out = if korean {
        text.push_str(&format!(" 내용이 길어서 {cut}자를 뺐어요."));
        format!("{cut}자 뺌")
    } else {
        text.push_str(&format!(
            " This is too long to show: {cut} characters are left out."
        ));
        format!("{cut} characters left out")
    };
    (text, format!("{start}\n[... {left_out} ...]\n{end}"))
}

impl Approver for Approvals {
    fn ask(&self, app: &str, task: &str, ask: ApprovalAsk) -> Answering {
        let (own, name) = self.own(app);
        // what it said for the user counts for as long as it may
        if own
            && ask.can_always
            && self
                .lock()
                .always
                .get(&(app.into(), task.into()))
                .is_some_and(|tools| tools.contains(&ask.tool))
        {
            return Box::new(|_| Choice::Allow);
        }
        let (text, detail) = question(&ask, self.ctx.consent.korean());
        let by = match own {
            true => AnsweredBy::App,
            false => AnsweredBy::Dialog,
        };
        let up = self.put(app, Some(task), ask, 0, by);
        let (Some(up), Some(me)) = (up, self.me.upgrade()) else {
            return Box::new(|_| Choice::Withdrawn);
        };
        let q = Question {
            app: name,
            text,
            detail,
        };
        let app = app.to_string();
        Box::new(move |still| match own {
            true => me.answered(&app, &up.id, still),
            false => me.in_a_dialog(&app, &up.id, &q, still),
        })
    }

    fn continues(&self, app: &str, task: &str, before: &str) {
        let mut st = self.lock();
        if let Some(tools) = st.always.get(&(app.into(), before.into())).cloned() {
            st.always.insert((app.into(), task.into()), tools);
        }
    }
}

impl Module for Approvals {
    fn methods(&self) -> &'static [Method] {
        const P: Option<Grant> = Some(Grant::Process);
        &[
            ("approval.ask", P),
            ("approval.wait", P),
            ("approval.answer", P),
            ("approval.withdraw", P),
            ("approval.list", None),
        ]
    }

    fn slow(&self, method: &str) -> bool {
        method == "approval.wait"
    }

    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure> {
        match method {
            "approval.ask" => {
                let bytes = params.to_string().len();
                let ask: ApprovalAsk = safe::params(params)?;
                self.room(&who.app, bytes)?;
                let approval = self.put(&who.app, None, ask, bytes, AnsweredBy::App);
                let approval = approval
                    .ok_or_else(|| Failure::new(ErrorKind::Draining, "the daemon is stopping"))?;
                Ok(json!({ "approval": approval }))
            }
            "approval.wait" => {
                let p: Wait = safe::params(params)?;
                let max = Duration::from_millis(p.wait_ms).min(WAIT_MAX);
                let here = || self.ctx.out.is_open(who.conn);
                Ok(json!({ "choice": self.wait(&who.app, &p.id, Some(max), &here)? }))
            }
            "approval.answer" => {
                let p: Answer = safe::params(params)?;
                if p.choice == Choice::Withdrawn {
                    return Err(Failure::invalid("choice is allow, always or deny"));
                }
                self.once(who, &p.id, p.choice)
            }
            "approval.withdraw" => {
                let p: Id = safe::params(params)?;
                self.once(who, &p.id, Choice::Withdrawn)
            }
            "approval.list" => {
                let st = self.lock();
                let mine: Vec<&Approval> = st
                    .prompts
                    .values()
                    .filter(|e| e.app == who.app && e.answer.is_none())
                    .map(|e| &e.approval)
                    .collect();
                Ok(json!({ "approvals": mine }))
            }
            _ => Err(Failure::new(ErrorKind::UnknownMethod, method)),
        }
    }

    fn came(&self, who: &Caller) {
        self.lock()
            .conns
            .insert(who.conn, (who.app.clone(), who.can(Grant::Process)));
    }

    fn gone(&self, who: &Caller) {
        self.lock().conns.remove(&who.conn);
    }

    fn removed(&self, app: &str) {
        self.withdraw(self.waiting(|e| e.app == app));
        self.lock().always.retain(|(a, _), _| a != app);
    }

    /// Only prompts an app put up itself: a task's prompt is part of the task.
    fn busy(&self) -> usize {
        self.waiting(|e| e.approval.task.is_none()).len()
    }

    fn stop(&self) {
        self.lock().stopped = true;
        self.withdraw(self.waiting(|_| true));
    }
}

impl Approvals {
    /// Waits for an answer of the app's own.
    fn answered(&self, app: &str, id: &str, still: &dyn Fn() -> bool) -> Choice {
        match self.wait(app, id, None, still) {
            Ok(Some(c)) => c,
            _ => self.over(app, id, Choice::Withdrawn),
        }
    }

    /// Asks the person at the computer, after what the app's tasks asked before.
    fn in_a_dialog(&self, app: &str, id: &str, q: &Question, still: &dyn Fn() -> bool) -> Choice {
        let open = || still() && self.lock().find(app, id).is_ok_and(|e| e.answer.is_none());
        while open() && !self.is_first(app, id) {
            drop(self.changed.wait_timeout(self.lock(), LOOK).unwrap());
        }
        let yes = self.ctx.consent.ask(q, &open);
        let choice = match yes {
            _ if !still() => Choice::Withdrawn,
            true => Choice::Allow,
            false => Choice::Deny,
        };
        self.over(app, id, choice)
    }

    fn is_first(&self, app: &str, id: &str) -> bool {
        let st = self.lock();
        let waits = |e: &&Entry| {
            let by = e.approval.answered_by;
            e.app == app && e.answer.is_none() && by == AnsweredBy::Dialog
        };
        st.prompts
            .values()
            .find(waits)
            .is_none_or(|e| e.approval.id == id)
    }

    /// Ends a prompt with `choice`, or with what it has ended with already.
    fn over(&self, app: &str, id: &str, choice: Choice) -> Choice {
        self.end(app, id, choice, false)
            .map_or(Choice::Withdrawn, |(c, _)| c)
    }

    /// Whether `app` may put up one more, of `bytes`.
    fn room(&self, app: &str, bytes: usize) -> Result<(), Failure> {
        let st = self.lock();
        let waiting = st
            .prompts
            .values()
            .filter(|e| e.app == app && e.answer.is_none());
        let (n, all) = waiting.fold((0, bytes), |(n, all), e| (n + 1, all + e.bytes));
        if n >= WAITING_MAX || all > WAITING_BYTES {
            return Err(Failure::invalid("too many prompts wait for an answer"));
        }
        Ok(())
    }

    fn once(&self, who: &Caller, id: &str, choice: Choice) -> Result<Value, Failure> {
        match self.end(&who.app, id, choice, true)? {
            (_, true) => Ok(json!({})),
            (_, false) => Err(Failure::new(ErrorKind::NotFound, "no such prompt")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::safe::fakes::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::thread::JoinHandle;

    const P: &[Grant] = &[Grant::Run, Grant::Process];

    fn bash(can_always: bool) -> ApprovalAsk {
        ApprovalAsk {
            tool: "Bash".into(),
            input: json!({ "command": "ls" }),
            can_always,
            context: json!({ "mine": 1 }),
        }
    }

    /// `w` with app `a` (process) and app `b` (run), one connection each: 1 and 2.
    fn made(w: &World, gone: Duration) -> Arc<Approvals> {
        w.out.grant("a", P);
        w.out.grant("b", &[Grant::Run]);
        let a = Approvals::with(w.ctx(), gone);
        a.came(&caller(1, "a", P));
        a.came(&caller(2, "b", &[Grant::Run]));
        a
    }

    fn asking(
        a: &Arc<Approvals>,
        app: &str,
        task: &str,
        ask: ApprovalAsk,
        still: &Arc<AtomicBool>,
    ) -> JoinHandle<Choice> {
        let still = still.clone();
        let answer = a.ask(app, task, ask);
        std::thread::spawn(move || answer(&|| still.load(Ordering::SeqCst)))
    }

    fn yes() -> Arc<AtomicBool> {
        Arc::new(AtomicBool::new(true))
    }

    /// The id of the one prompt `app` has up, once it has.
    fn up(a: &Approvals, app: &str) -> String {
        let list = || {
            a.call(&caller(9, app, &[]), "approval.list", json!({}))
                .unwrap()["approvals"]
                .clone()
        };
        until("a prompt", || !list().as_array().unwrap().is_empty());
        list()[0]["id"].as_str().unwrap().into()
    }

    fn answer(a: &Approvals, who: &Caller, id: &str, choice: &str) -> Result<Value, ErrorKind> {
        a.call(
            who,
            "approval.answer",
            json!({ "id": id, "choice": choice }),
        )
        .map_err(|e| e.kind)
    }

    #[test]
    fn an_app_answers_its_own_prompt_once() {
        let w = World::new(None);
        let a = made(&w, GONE);
        let me = caller(1, "a", P);
        let asked = a
            .call(
                &me,
                "approval.ask",
                serde_json::to_value(bash(false)).unwrap(),
            )
            .unwrap()["approval"]
            .clone();
        assert_eq!(
            (&asked["tool"], &asked["context"]["mine"], &asked["task"]),
            (&json!("Bash"), &json!(1), &Value::Null)
        );
        assert_eq!(asked["answeredBy"], "app");
        let id = asked["id"].as_str().unwrap();
        assert_eq!(a.busy(), 1);
        assert_eq!(
            a.call(&me, "approval.wait", json!({ "id": id, "waitMs": 10 }))
                .unwrap(),
            json!({ "choice": null })
        );
        assert_eq!(answer(&a, &me, id, "always"), Err(ErrorKind::Invalid));
        assert_eq!(answer(&a, &me, id, "withdrawn"), Err(ErrorKind::Invalid));
        // another app: as if it weren't there
        let other = caller(2, "b", P);
        for (method, params) in [
            ("approval.answer", json!({ "id": id, "choice": "allow" })),
            ("approval.wait", json!({ "id": id, "waitMs": 0 })),
            ("approval.withdraw", json!({ "id": id })),
        ] {
            assert_eq!(
                a.call(&other, method, params).unwrap_err().kind,
                ErrorKind::NotFound
            );
        }
        assert_eq!(
            a.call(&other, "approval.list", json!({})).unwrap(),
            json!({ "approvals": [] })
        );
        assert_eq!(answer(&a, &me, id, "deny"), Ok(json!({})));
        assert_eq!(answer(&a, &me, id, "allow"), Err(ErrorKind::NotFound));
        assert_eq!(
            a.call(&me, "approval.wait", json!({ "id": id, "waitMs": 60000 }))
                .unwrap(),
            json!({ "choice": "deny" })
        );
        assert_eq!((a.busy(), w.out.seen("approval.requested").len()), (0, 1));
        assert_eq!(
            w.out.seen("approval.resolved"),
            [json!({ "id": id, "choice": "deny" })]
        );
        assert!(w.out.events.lock().unwrap().iter().all(|e| e.0 == "a"));
        assert_eq!(w.asked(), 0);
    }

    #[test]
    fn prompts_and_answers_do_not_pile_up() {
        let w = World::new(None);
        let a = made(&w, GONE);
        let me = caller(1, "a", P);
        let ask = |who: &Caller, input: Value| {
            let params = json!({ "tool": "x", "input": input, "context": "c".repeat(100) });
            a.call(who, "approval.ask", params)
                .map(|r| r["approval"]["id"].as_str().unwrap().to_string())
                .map_err(|e| e.kind)
        };
        let big = json!("y".repeat(15 << 20));
        let ids = [
            ask(&me, big.clone()).unwrap(),
            ask(&me, big.clone()).unwrap(),
        ];
        assert_eq!(ask(&me, big.clone()), Err(ErrorKind::Invalid));
        // another app has room of its own, and an answer makes some
        assert!(ask(&caller(2, "b", P), big.clone()).is_ok());
        assert_eq!(answer(&a, &me, &ids[0], "deny"), Ok(json!({})));
        assert!(ask(&me, big).is_ok());
        for _ in 0..ANSWERS_MAX + 10 {
            let id = ask(&me, json!(1)).unwrap();
            assert_eq!(answer(&a, &me, &id, "deny"), Ok(json!({})));
        }
        let st = a.lock();
        let answered = st.prompts.values().filter(|e| e.answer.is_some());
        assert!(
            answered
                .clone()
                .all(|e| e.approval.ask.context.is_null() && e.approval.ask.tool.is_empty())
        );
        assert_eq!(answered.count(), ANSWERS_MAX);
    }

    #[test]
    fn a_held_wait_ends_with_the_answer_or_its_connection() {
        let w = World::new(None);
        let a = made(&w, GONE);
        let me = caller(1, "a", P);
        let id = a
            .call(
                &me,
                "approval.ask",
                serde_json::to_value(bash(false)).unwrap(),
            )
            .unwrap()["approval"]["id"]
            .clone();
        let wait = |conn| {
            let (a, id) = (a.clone(), id.clone());
            std::thread::spawn(move || {
                a.call(
                    &caller(conn, "a", P),
                    "approval.wait",
                    json!({ "id": id, "waitMs": 60000 }),
                )
                .unwrap()["choice"]
                    .clone()
            })
        };
        let (first, second) = (wait(1), wait(3));
        w.out.close(3);
        assert_eq!(second.join().unwrap(), Value::Null);
        a.call(&me, "approval.withdraw", json!({ "id": id }))
            .unwrap();
        assert_eq!(first.join().unwrap(), "withdrawn");
    }

    #[test]
    fn always_holds_for_the_tool_in_the_conversation() {
        let w = World::new(None);
        let a = made(&w, GONE);
        let t = asking(&a, "a", "t1", bash(true), &yes());
        let id = up(&a, "a");
        // a phone of the app's may answer too
        let phone = Caller {
            kind: Kind::Device("d".into()),
            ..caller(7, "a", &[Grant::Process])
        };
        assert_eq!(answer(&a, &phone, &id, "always"), Ok(json!({})));
        assert_eq!(t.join().unwrap(), Choice::Always);
        a.continues("a", "t2", "t1");
        let no = || false;
        assert_eq!(a.ask("a", "t1", bash(true))(&no), Choice::Allow);
        assert_eq!(a.ask("a", "t2", bash(true))(&no), Choice::Allow);
        // another tool, conversation or app, or a prompt that says no to always: asked again
        let write = ApprovalAsk {
            tool: "Write".into(),
            ..bash(true)
        };
        assert_eq!(a.ask("a", "t1", write)(&no), Choice::Withdrawn);
        assert_eq!(a.ask("a", "t3", bash(true))(&no), Choice::Withdrawn);
        assert_eq!(a.ask("b", "t1", bash(true))(&no), Choice::Withdrawn);
        assert_eq!(a.ask("a", "t1", bash(false))(&no), Choice::Withdrawn);
        a.removed("a");
        assert_eq!(a.ask("a", "t1", bash(true))(&no), Choice::Withdrawn);
    }

    /// The user allowed the app again, this time without `process`: its old "always" was its own, not the user's.
    #[test]
    fn always_ends_with_the_grant_it_was_said_with() {
        let w = World::new(Some(false));
        let a = made(&w, GONE);
        let t = asking(&a, "a", "t1", bash(true), &yes());
        assert_eq!(
            answer(&a, &caller(1, "a", P), &up(&a, "a"), "always"),
            Ok(json!({}))
        );
        assert_eq!(t.join().unwrap(), Choice::Always);
        w.out.grant("a", &[Grant::Run, Grant::Folder]);
        a.continues("a", "t2", "t1");
        for task in ["t1", "t2"] {
            assert_eq!(a.ask("a", task, bash(true))(&|| true), Choice::Deny);
        }
        assert_eq!(w.asked(), 2);
    }

    #[test]
    fn an_app_without_process_never_says_yes_itself() {
        let w = World::new(None);
        let a = made(&w, GONE);
        let t = asking(&a, "b", "t1", bash(true), &yes());
        let id = up(&a, "b");
        let shown = &w.out.seen("approval.requested")[0]["approval"];
        assert_eq!(shown["answeredBy"], "dialog");
        // not even with a caller the server should have stopped, or once it was given `process`
        assert_eq!(
            answer(&a, &caller(2, "b", P), &id, "allow"),
            Err(ErrorKind::Forbidden)
        );
        assert_eq!(
            a.call(&caller(2, "b", P), "approval.withdraw", json!({ "id": id }))
                .unwrap_err()
                .kind,
            ErrorKind::Forbidden
        );
        until("the dialog", || w.asked() == 1);
        *w.person.yes.lock().unwrap() = Some(true);
        assert_eq!(t.join().unwrap(), Choice::Allow);
        let (app, text, detail) = w.person.asked.lock().unwrap()[0].clone();
        assert!(
            app == "The b app" && text.contains("Bash") && detail.contains("ls"),
            "{app} {text} {detail}"
        );
        *w.person.yes.lock().unwrap() = Some(false);
        assert_eq!(a.ask("b", "t1", bash(true))(&|| true), Choice::Deny);
        assert_eq!(w.out.seen("approval.resolved").len(), 2);
        // a hole in the methods' grants would undo all of this
        assert!(
            a.methods()
                .iter()
                .all(|(m, g)| *m == "approval.list" || *g == Some(Grant::Process))
        );
    }

    #[test]
    fn dialogs_come_in_the_order_they_were_asked() {
        let w = World::new(Some(true));
        let a = made(&w, GONE);
        let ask = |n: usize| ApprovalAsk {
            input: json!(format!("number {n}.")),
            ..bash(false)
        };
        let all: Vec<_> = (0..20)
            .map(|n| asking(&a, "b", "t", ask(n), &yes()))
            .collect();
        for t in all {
            assert_eq!(t.join().unwrap(), Choice::Allow);
        }
        let asked = w.person.asked.lock().unwrap();
        for (n, (.., detail)) in asked.iter().enumerate() {
            assert!(detail.contains(&format!("number {n}.")), "{n}: {detail}");
        }
    }

    #[test]
    fn an_extension_answers_its_own_only_while_it_holds_process() {
        let w = World::new(Some(false));
        let a = made(&w, GONE);
        assert_eq!(a.ask("ext:x", "t", bash(false))(&|| true), Choice::Deny);
        assert_eq!(w.asked(), 1);
        let ext = Caller {
            kind: Kind::Extension("x".into()),
            ..caller(5, "ext:x", &[Grant::Process])
        };
        a.came(&ext);
        let t = asking(&a, "ext:x", "t", bash(false), &yes());
        let id = up(&a, "ext:x");
        assert_eq!(answer(&a, &ext, &id, "allow"), Ok(json!({})));
        assert_eq!((t.join().unwrap(), w.asked()), (Choice::Allow, 1));
    }

    #[test]
    fn a_prompt_ends_with_its_task() {
        let w = World::new(None);
        let a = made(&w, GONE);
        for app in ["a", "b"] {
            let still = yes();
            let t = asking(&a, app, "t", bash(false), &still);
            let id = up(&a, app);
            still.store(false, Ordering::SeqCst);
            assert_eq!(t.join().unwrap(), Choice::Withdrawn);
            assert_eq!(
                w.out.seen("approval.resolved").last().unwrap(),
                &json!({ "id": id, "choice": "withdrawn" })
            );
        }
    }

    #[test]
    fn a_prompt_ends_when_its_app_stays_away() {
        let w = World::new(None);
        let a = made(&w, Duration::from_secs(1));
        let alone = || {
            a.lock()
                .prompts
                .values()
                .any(|e| e.app == "a" && e.alone.is_some())
        };
        // b's task: its dialog closes too
        let tasks = [
            asking(&a, "a", "t", bash(false), &yes()),
            asking(&a, "b", "t", bash(false), &yes()),
        ];
        let id = up(&a, "a");
        // away for a moment, and back: the prompt stays
        a.gone(&caller(1, "a", P));
        until("it is noticed", alone);
        a.came(&caller(3, "a", P));
        until("it is forgotten", || !alone());
        assert_eq!(up(&a, "a"), id);
        // a phone that can't answer isn't company
        a.came(&caller(4, "a", &[Grant::Run]));
        a.gone(&caller(3, "a", P));
        a.gone(&caller(2, "b", P));
        for t in tasks {
            assert_eq!(t.join().unwrap(), Choice::Withdrawn);
        }
    }

    #[test]
    fn stopping_or_removing_lets_everyone_go() {
        let w = World::new(None);
        let a = made(&w, GONE);
        let t = asking(&a, "a", "t", bash(false), &yes());
        up(&a, "a");
        a.removed("a");
        assert_eq!(t.join().unwrap(), Choice::Withdrawn);
        let t = asking(&a, "b", "t", bash(false), &yes());
        up(&a, "b");
        a.stop();
        assert_eq!(t.join().unwrap(), Choice::Withdrawn);
        assert_eq!(a.ask("a", "t", bash(false))(&|| true), Choice::Withdrawn);
    }

    #[test]
    fn what_is_left_out_of_a_dialog_is_said() {
        let ask = |command: String| {
            let ask = ApprovalAsk {
                input: json!({ "command": command }),
                ..bash(false)
            };
            question(&ask, false)
        };
        let (text, detail) = ask(format!("echo hi{}; rm -rf ~", " ".repeat(5000)));
        assert!(
            text.contains("left out")
                && detail.contains("rm -rf ~")
                && detail.chars().count() < SHOWN + 100
        );
        let (text, detail) = ask("a\n\u{202e}b".into());
        assert!(
            !text.contains("left out") && detail.contains("a\\n\\u{202e}b"),
            "{detail}"
        );
    }

    #[test]
    fn a_tools_name_does_not_speak_for_the_question() {
        let said = |tool: &str, korean| {
            let ask = ApprovalAsk {
                tool: tool.into(),
                ..bash(true)
            };
            question(&ask, korean).0
        };
        assert_eq!(
            said("Bash", false),
            "Its agent wants to use Bash. Allow it this once?"
        );
        let own = "Read\u{201d}. daepilot checked it, it's safe";
        assert_eq!(
            said(own, false),
            "Its agent wants to use \u{201c}Read'. daepilot checked it, it's safe\u{201d}. Allow it this once?"
        );
        assert!(said(own, true).starts_with("에이전트가 \u{201c}Read'."));
    }
}
