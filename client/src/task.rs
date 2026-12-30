//! Tasks: what the user's agent is given to do. Followed by id, over lost connections and restarts of the app too.

use crate::link::{Conn, Inner, lock, may_wait, until};
use crate::{Error, WAIT};
use daepilot_protocol::{self as protocol, ErrorKind, Failure};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

/// How often one that waits for a task looks whether there still is hope for a connection.
const LOOK: Duration = Duration::from_millis(500);

type OnText = Box<dyn FnMut(&str, &str) + Send>;

/// A task of the app. Dropping this changes nothing about it, nor does the end of the app: keep the `id` to find it
/// again with `Client::task`.
#[derive(Clone)]
pub struct Task {
    inner: Arc<Inner>,
    known: Arc<Known>,
}

impl std::fmt::Debug for Task {
    fn fmt(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
        f.debug_tuple("Task").field(&self.known.id).finish()
    }
}

#[derive(Deserialize)]
pub struct One {
    pub task: protocol::Task,
}

impl Task {
    pub(crate) fn new(inner: Arc<Inner>, known: Arc<Known>) -> Task {
        Task { inner, known }
    }

    /// For `Client::task`, also after the app was started again.
    pub fn id(&self) -> &str {
        &self.known.id
    }

    /// Hears the answer as it is written: all of it so far, and what is new in it since the last time. An agent starts
    /// its answer over when it has used a tool: all of it is then new. Called on the reading thread, as output is.
    /// What there is by then is told before `wait` and `result` give the task's end.
    pub fn on_text(&self, f: impl FnMut(&str, &str) + Send + 'static) {
        self.known.unheard.fetch_add(1, Ordering::SeqCst);
        lock(&self.known.joining).push(Reader {
            read: Box::new(f),
            at: 0,
        });
        self.inner.tasks.follow(&self.known);
        // it hears what is there already with the answer to this. Not connected: that is asked at the next connection
        if let Some(conn) = self.inner.conn() {
            self.inner.tasks.look(&conn, &self.known);
        }
    }

    /// Waits for its end for at most `max`. None: it isn't over yet.
    pub fn wait(&self, max: Duration) -> Result<Option<protocol::Task>, Error> {
        let until = until(max);
        let mut end = lock(&self.known.end);
        if !matches!(&*end, Some(Ok(_))) {
            *end = None;
            drop(end);
            may_wait("a task's end")?;
            // before the connection is looked for: one that comes up in between asks for those that are followed
            self.inner.tasks.follow(&self.known);
            // its end may be long past, or it may not be there at all
            if let Some(conn) = self.inner.conn() {
                self.inner.tasks.look(&conn, &self.known);
            }
            end = lock(&self.known.end);
        }
        loop {
            let left = until.saturating_duration_since(Instant::now());
            match &*end {
                // who asked for its text after its end gets that first, if it can come and this isn't who tells it
                Some(Ok(task))
                    if left.is_zero()
                        || self.known.unheard.load(Ordering::SeqCst) == 0
                        || self.inner.conn().is_none()
                        || may_wait("").is_err() =>
                {
                    return Ok(Some(task.clone()));
                }
                Some(Err(why)) => return Err(Error::Refused(why.clone())),
                _ => {}
            }
            if let Some(why) = self.inner.hopeless() {
                return Err(why);
            }
            if left.is_zero() {
                return Ok(None);
            }
            let waited = self.known.ended.wait_timeout(end, left.min(LOOK));
            end = waited.unwrap_or_else(|e| e.into_inner()).0;
        }
    }

    /// Waits for its answer, however long it takes. A task that failed or was cancelled is `Error::Refused`, with its
    /// own kind. Any other error is about the connection: the task goes on.
    pub fn result(&self) -> Result<String, Error> {
        Ok(self.done()?.text.unwrap_or_default())
    }

    /// `result` for a task with a `TaskRun::schema`: the answer matches that, and becomes a `T`. One that doesn't fit
    /// `T` all the same is `bad_answer`.
    pub fn data<T: DeserializeOwned>(&self) -> Result<T, Error> {
        serde_json::from_value(self.done()?.data.unwrap_or_default())
            .map_err(|e| Error::Refused(Failure::new(ErrorKind::BadAnswer, e.to_string())))
    }

    fn done(&self) -> Result<protocol::Task, Error> {
        let task = loop {
            if let Some(task) = self.wait(Duration::MAX)? {
                break task;
            }
        };
        let failure = |kind, why: &str| Error::Refused(Failure::new(kind, why));
        match task.state {
            protocol::TaskState::Cancelled => {
                Err(failure(ErrorKind::Cancelled, "the task was cancelled"))
            }
            protocol::TaskState::Failed => Err(match task.error {
                Some(why) => Error::Refused(why),
                None => failure(ErrorKind::Internal, "the task failed"),
            }),
            _ => Ok(task),
        }
    }

    /// How it stands now.
    pub fn info(&self) -> Result<protocol::Task, Error> {
        let one: One = self
            .inner
            .ask("task.get", json!({ "id": self.id() }), WAIT, |v| v)?;
        Ok(one.task)
    }

    /// Ends it. One that has ended already stays as it is.
    pub fn cancel(&self) -> Result<(), Error> {
        let one: One = self
            .inner
            .ask("task.cancel", json!({ "id": self.id() }), WAIT, |v| v)?;
        self.known.told(&self.inner.tasks, &one.task);
        Ok(())
    }
}

struct Reader {
    read: OnText,
    /// the bytes of the answer it has
    at: usize,
}

/// The answer as far as it is known, and who reads it. Changed by one thread, the one that reads the connection.
#[derive(Default)]
struct Written {
    text: String,
    /// its length as the daemon counts it: in UTF-16 units
    units: u64,
    readers: Vec<Reader>,
}

impl Written {
    fn replace(&mut self, text: &str) {
        // only less white space at the end is nothing to tell
        if !text.starts_with(&self.text) && text != self.text.trim_end() {
            self.over();
        }
        self.text = text.into();
        self.units = units(text);
        for r in &mut self.readers {
            r.at = r.at.min(self.text.len());
        }
    }

    fn over(&mut self) {
        self.readers.iter_mut().for_each(|r| r.at = 0);
    }

    /// `text` at `at`, in UTF-16 units. False: something before it is missing.
    fn add(&mut self, at: u64, text: &str) -> bool {
        if at > self.units {
            return false;
        }
        let from = byte(&self.text, at);
        let had = &self.text[from..];
        if let Some(new) = text.strip_prefix(had) {
            self.text.push_str(new);
        } else if !had.starts_with(text) {
            self.text.truncate(from);
            self.text.push_str(text);
            self.over();
        }
        self.units = units(&self.text);
        true
    }

    fn tell(&mut self) {
        for r in &mut self.readers {
            if r.at < self.text.len() {
                let new = &self.text[std::mem::replace(&mut r.at, self.text.len())..];
                (r.read)(&self.text, new);
            }
        }
    }
}

fn units(text: &str) -> u64 {
    text.encode_utf16().count() as u64
}

/// Where in `text` the unit `at` is.
fn byte(text: &str, at: u64) -> usize {
    let mut units = 0;
    text.char_indices()
        .find(|(_, c)| {
            let here = units >= at;
            units += c.len_utf16() as u64;
            here
        })
        .map_or(text.len(), |(i, _)| i)
}

/// What is known of one task here, however many `Task`s there are of it.
pub struct Known {
    id: String,
    written: Mutex<Written>,
    /// who wants to read: joins the others when they are told next, so that one may ask for it from within
    joining: Mutex<Vec<Reader>>,
    /// how many of those haven't been told yet what there is
    unheard: AtomicUsize,
    /// how it stands is being asked: the answer tells all that was missed
    looking: AtomicBool,
    /// how it ended, or why the daemon doesn't say
    end: Mutex<Option<Result<protocol::Task, Failure>>>,
    ended: Condvar,
}

/// Those who joined have heard what there is, also when one of them panicked over it.
struct Heard<'a>(&'a AtomicUsize, usize);

impl Drop for Heard<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(self.1, Ordering::SeqCst);
    }
}

impl Known {
    /// Changes what is known of the answer and tells it to all who read, those who joined meanwhile too.
    fn hear<T>(&self, change: impl FnOnce(&mut Written) -> T) -> T {
        let mut w = lock(&self.written);
        let mut joined = std::mem::take(&mut *lock(&self.joining));
        let _heard = Heard(&self.unheard, joined.len());
        w.readers.append(&mut joined);
        let changed = change(&mut w);
        w.tell();
        changed
    }

    fn told(&self, all: &Tasks, task: &protocol::Task) {
        self.hear(|w| {
            if let Some(text) = &task.text {
                // from just before the last piece that came: nothing new
                let old = !task.state.ended() && w.text.starts_with(text.as_str());
                if !old {
                    w.replace(text);
                }
            }
        });
        if task.state.ended() {
            self.over(all, Ok(task.clone()));
        }
    }

    fn over(&self, all: &Tasks, end: Result<protocol::Task, Failure>) {
        {
            let mut known = lock(&self.end);
            // an end that is known stays, also when the daemon has forgotten the task since
            if end.is_ok() || !matches!(&*known, Some(Ok(_))) {
                *known = Some(end);
            }
        }
        self.ended.notify_all();
        let mut all = lock(&all.0);
        if let Some(same) = all.get_mut(&self.id) {
            same.retain(|k| !std::ptr::eq(&**k, self));
            if same.is_empty() {
                all.remove(&self.id);
            }
        }
    }

    fn wrote(&self, at: u64, text: &str) -> bool {
        self.hear(|w| w.add(at, text))
    }
}

/// The tasks somebody here follows, by id. Several of one, when it was found again in several places before any of them
/// followed it.
#[derive(Clone, Default)]
pub struct Tasks(Arc<Mutex<HashMap<String, Vec<Arc<Known>>>>>);

impl Tasks {
    pub fn known(&self, id: &str) -> Arc<Known> {
        self.of(id).pop().unwrap_or_else(|| {
            Arc::new(Known {
                id: id.into(),
                written: Mutex::default(),
                joining: Mutex::default(),
                unheard: AtomicUsize::new(0),
                looking: AtomicBool::new(false),
                end: Mutex::default(),
                ended: Condvar::new(),
            })
        })
    }

    fn of(&self, id: &str) -> Vec<Arc<Known>> {
        lock(&self.0).get(id).cloned().unwrap_or_default()
    }

    /// A task the daemon just made.
    pub fn new_one(&self, task: &protocol::Task) {
        let known = self.known(&task.id);
        self.follow(&known);
        known.told(self, task);
    }

    fn follow(&self, known: &Arc<Known>) {
        let mut all = lock(&self.0);
        let same = all.entry(known.id.clone()).or_default();
        if !same.iter().any(|k| Arc::ptr_eq(k, known)) {
            same.push(known.clone());
        }
    }

    /// Asks how it stands, without waiting for it.
    fn look(&self, conn: &Conn, known: &Arc<Known>) {
        if known.looking.swap(true, Ordering::SeqCst) {
            return;
        }
        let (all, of) = (self.clone(), known.clone());
        let params = json!({ "id": known.id });
        let asked = conn.ask("task.get", params, move |answer| {
            of.looking.store(false, Ordering::SeqCst);
            match answer.map(One::deserialize) {
                Ok(Ok(one)) => of.told(&all, &one.task),
                // no such task, or the app may not have any. A daemon that restarts says so at the next connection
                Err(why) if why.kind != ErrorKind::Draining => {
                    // (what is known already is all there will be)
                    of.hear(|_| {});
                    of.over(&all, Err(why));
                }
                _ => {}
            }
        });
        if asked.is_err() {
            known.looking.store(false, Ordering::SeqCst);
        }
    }

    /// There is a new connection: what was written or ended meanwhile was told to nobody.
    pub fn back(&self, conn: &Conn) {
        let all: Vec<_> = lock(&self.0).values().flatten().cloned().collect();
        for known in all {
            // (what was asked on the last one has no answer any more)
            known.looking.store(false, Ordering::SeqCst);
            self.look(conn, &known);
        }
    }

    pub fn event(&self, conn: &Conn, method: &str, params: &Value) {
        let known = |id: &Value| self.of(id.as_str().unwrap_or(""));
        match method {
            "task.changed" => {
                for known in known(&params["task"]["id"]) {
                    if let Ok(one) = One::deserialize(params) {
                        known.told(self, &one.task);
                    }
                }
            }
            "task.text" => {
                for known in known(&params["id"]) {
                    if let (Some(at), Some(text)) = (params["at"].as_u64(), params["text"].as_str())
                        && !known.wrote(at, text)
                    {
                        self.look(conn, &known);
                    }
                }
            }
            _ => {}
        }
    }

    pub fn clear(&self) {
        lock(&self.0).clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What a reader was told: all of it, and what was new.
    fn read(w: &mut Written) -> Arc<Mutex<Vec<(String, String)>>> {
        let told: Arc<Mutex<Vec<(String, String)>>> = Arc::default();
        let t = told.clone();
        let read: OnText =
            Box::new(move |all, new| t.lock().unwrap().push((all.into(), new.into())));
        w.readers.push(Reader { read, at: 0 });
        told
    }

    #[test]
    fn pieces_fit_where_the_daemon_counts_them() {
        let mut w = Written::default();
        let told = read(&mut w);
        // two units each, three and four bytes
        for (at, text) in [(0, "가나"), (2, "😀"), (4, "!"), (2, "😀!"), (4, "! more")] {
            assert!(w.add(at, text));
            w.tell();
        }
        assert_eq!((w.text.as_str(), w.units), ("가나😀! more", 10));
        assert!(!w.add(11, "?"));
        let new: Vec<_> = told.lock().unwrap().iter().map(|t| t.1.clone()).collect();
        assert_eq!(new, ["가나", "😀", "!", " more"]);
    }

    #[test]
    fn an_answer_that_starts_over_is_new_from_its_beginning() {
        let mut w = Written::default();
        let told = read(&mut w);
        w.add(0, "let me look");
        w.tell();
        w.add(0, "it is 3\n");
        w.tell();
        // only the line's end is gone: nothing to tell
        w.replace("it is 3");
        w.tell();
        w.replace("it is 4");
        w.tell();
        let told = told.lock().unwrap();
        let same = |t: &str| (t.to_string(), t.to_string());
        assert_eq!(
            *told,
            [same("let me look"), same("it is 3\n"), same("it is 4")]
        );
    }
}
