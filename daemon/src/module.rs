//! How the parts of the daemon meet: the server owns connections and hands each request to the module that lists its
//! method; a module answers, and sends events through `Outbox`. No module knows another one.
//!
//! Made in this order by `server::serve`:
//! - `process::Processes::new(ctx) -> Arc<Processes>`
//! - `approvals::Approvals::new(ctx) -> Arc<Approvals>` (`Module + Approver`)
//! - `tasks::Tasks::new(ctx, Arc<dyn Approver>) -> Arc<Tasks>`
//! - `extensions::Extensions::new(ctx) -> Arc<Extensions>` (`Module + ExtensionGate`), then `started(url)`
//! - `remote::Remote::new(ctx, Accept) -> Arc<Remote>` (`Module + DeviceGate`), then `started()`

use crate::server::line::Transport;
use daepilot_protocol::{ApprovalAsk, Choice, Failure, Grant};
use serde_json::Value;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone, Debug, PartialEq)]
pub enum Kind {
    App,
    /// a paired phone or computer, acting for `Caller::app`
    Device(String),
    /// an extension, by name; its `Caller::app` is `ext:<name>`
    Extension(String),
    /// the `daepilot` command (it read the daemon's own token)
    Cli,
}

/// Who asks: checked by the server before a module sees it.
#[derive(Clone, Debug, PartialEq)]
pub struct Caller {
    /// this connection
    pub conn: u64,
    pub app: String,
    pub kind: Kind,
    pub grants: Vec<Grant>,
}

impl Caller {
    pub fn can(&self, g: Grant) -> bool {
        self.grants.contains(&g)
    }

    /// For methods that look over all apps.
    pub fn is_cli(&self, method: &str) -> Result<(), Failure> {
        if self.kind == Kind::Cli {
            return Ok(());
        }
        let why = format!("{method} is for the daepilot command");
        Err(Failure::new(daepilot_protocol::ErrorKind::Forbidden, why))
    }
}

/// Sends to connections. Never blocks: a connection that doesn't read is dropped by the server.
pub trait Outbox: Send + Sync {
    /// An event to one connection. False: it's gone.
    fn to_conn(&self, conn: u64, event: &str, params: Value) -> bool;
    /// Bytes on their way to a connection that it hasn't taken yet. 0 too when it's gone. Who has much to send holds
    /// back while this is high: too much of it, and the server drops the connection.
    fn waiting(&self, _conn: u64) -> usize {
        0
    }
    /// Pings to a connection since it was last heard: it is busy, or hangs. Not a time, which goes on while the
    /// computer sleeps.
    fn unanswered(&self, _conn: u64) -> u32 {
        0
    }
    /// The most that `waiting` says for a connection `to_app` reaches.
    fn waiting_app(&self, _app: &str, _needs: Option<Grant>) -> usize {
        0
    }
    /// An event to every connection of `app` (its devices included) that holds `needs`. How many got it.
    fn to_app(&self, app: &str, needs: Option<Grant>, event: &str, params: Value) -> usize;
    /// A request from the daemon to a connection, waiting for its answer.
    fn request(
        &self,
        conn: u64,
        method: &str,
        params: Value,
        max: Duration,
    ) -> Result<Value, Failure>;
    /// Ends a connection (its extension stopped).
    fn close(&self, conn: u64);
    /// The same, saying why.
    fn close_with(&self, conn: u64, _code: u16) {
        self.close(conn);
    }
    /// Whether a connection is still there. A call that waits for long asks this: `gone` comes only after it.
    fn is_open(&self, _conn: u64) -> bool {
        true
    }
    /// Open connections of `app`.
    fn connections(&self, app: &str) -> usize;
    /// A registered app as the user knows it, and what it may do. None: not registered (an extension isn't).
    fn app(&self, app: &str) -> Option<(String, Vec<Grant>)>;
    /// `app` is gone for good, though it was never registered (an extension was removed): the server calls every
    /// module's `removed`, so the next extension of that name doesn't get what this one had.
    fn forget(&self, _app: &str) {}
    /// An extension may do `now` and no more: the server calls every module's `changed`.
    fn changed(&self, _app: &str, _now: &[Grant]) {}
    /// Whether `who` still may what it could when its call came: its app may have been removed since, or allowed again
    /// with less. A part asks with its lock held as it takes something up, so its `changed` and `removed` find that or
    /// it isn't taken up. An app may have hung up right after its call, an extension not: its rights end with that.
    fn still(&self, who: &Caller, needs: Grant) -> Result<(), Failure> {
        let may = match who.app.as_str() {
            "" => true,
            app if app.starts_with("ext:") => self.is_open(who.conn),
            app => self.app(app).is_some_and(|(_, g)| g.contains(&needs)),
        };
        may.then_some(()).ok_or_else(|| {
            let why = "it may not do this any more";
            Failure::new(daepilot_protocol::ErrorKind::Forbidden, why)
        })
    }
}

/// Who a `hello` turned out to be.
#[derive(Clone, Debug, PartialEq)]
pub struct Who {
    pub app: String,
    pub kind: Kind,
    pub grants: Vec<Grant>,
}

/// Checks an extension's `hello` (extensions/). None: refused.
pub trait ExtensionGate: Send + Sync {
    fn hello(&self, name: &str, token: &str) -> Option<Who>;
}

/// Checks a device's `hello` and pairs new ones (remote/).
pub trait DeviceGate: Send + Sync {
    fn hello(&self, device: &str, token: &str) -> Option<Who>;
    /// Whether every device is refused now, however good its token.
    fn off(&self) -> bool;
    /// Where devices find the daemon, for the answer to the `hello` of `conn`. What changes later is an event.
    fn urls(&self, conn: u64) -> Vec<String>;
    /// `device.pair`'s result.
    fn pair(&self, code: &str, name: &str) -> Result<Value, Failure>;
}

/// Makes a connection's handshake, within the time given. On the connection's own thread, once it's let in.
pub type Opens = Box<dyn FnOnce(Duration) -> std::io::Result<Box<dyn Transport>> + Send>;

/// Where a connection comes from. Counted apart: strangers of one don't keep out those of another.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Way {
    /// this computer, any user of it
    Here,
    Tailscale,
    /// a private network, where anybody may be
    Private,
    Relay,
}

/// Hands the server a connection from the network (remote/ listens, the server speaks).
pub type Accept = Arc<dyn Fn(Way, Opens) + Send + Sync>;

pub struct Question {
    /// who wants it, as the user knows it
    pub app: String,
    pub text: String,
    /// shown below the text as is (a command, a path)
    pub detail: String,
}

/// Asks the person at this computer, outside any app: an app can't answer for them.
pub trait Consent: Send + Sync {
    /// Blocks until answered. `still` turns false when nobody waits for the answer any more.
    fn ask(&self, q: &Question, still: &dyn Fn() -> bool) -> bool;
    /// Whether the person reads Korean. Else a question is in English.
    fn korean(&self) -> bool {
        false
    }
    /// Why nobody can be asked, so that every answer is no.
    fn cannot(&self) -> Option<&'static str> {
        None
    }
    /// Opens a page of the daemon's in the person's browser. Err: why it can't.
    fn browse(&self, _url: &str) -> Result<(), String> {
        Err("there is no browser".into())
    }
    /// What to tell who asked, after a no.
    fn denied(&self) -> Failure {
        let why = match self.cannot() {
            Some(why) => format!("nobody can be asked: {why}"),
            None => "the user said no".into(),
        };
        Failure::new(daepilot_protocol::ErrorKind::ConsentDenied, why)
    }
}

/// Waits for the answer to a prompt that is up, while its `still` says so. Blocks.
pub type Answering = Box<dyn FnOnce(&dyn Fn() -> bool) -> Choice + Send>;

/// Puts an approval prompt up for an app's task (approvals.rs).
pub trait Approver: Send + Sync {
    /// Prompts are shown in the order of these calls.
    fn ask(&self, app: &str, task: &str, ask: ApprovalAsk) -> Answering;
    /// `task` goes on with the conversation of the earlier task `before`: what the user always allows there holds
    /// here too. Called before `task` asks for anything.
    fn continues(&self, _app: &str, _task: &str, _before: &str) {}
}

/// What every module is given.
#[derive(Clone)]
pub struct Ctx {
    /// `~/.daepilot`
    pub home: PathBuf,
    pub out: Arc<dyn Outbox>,
    pub consent: Arc<dyn Consent>,
}

/// A method: its name, and the grant a caller needs for it.
pub type Method = (&'static str, Option<Grant>);

pub trait Module: Send + Sync {
    fn methods(&self) -> &'static [Method];
    /// Whether a method may take long: it then runs on a thread of its own. The rest run in the order they came, on
    /// the connection's thread.
    fn slow(&self, _method: &str) -> bool {
        false
    }
    fn call(&self, who: &Caller, method: &str, params: Value) -> Result<Value, Failure>;
    /// `call` went well and its answer is queued for the connection (or there is none to send: a notification). Events
    /// that have to come after the answer start here. On the thread of that `call`, before the next one.
    fn answered(&self, _who: &Caller, _method: &str, _result: &Value) {}
    /// A connection said `hello`. Its `gone` always follows.
    fn came(&self, _who: &Caller) {}
    /// A connection ended, and this module's last call for it has returned.
    fn gone(&self, _who: &Caller) {}
    /// An app registered again, or an extension was started anew: it has the grants `now`. What acts for it starts over
    /// with them, and what needed another one ends.
    fn changed(&self, _app: &str, _now: &[Grant]) {}
    /// An app was removed: what it had goes too.
    fn removed(&self, _app: &str) {}
    /// Work that would be lost if the daemon stopped now (it restarts only when this is 0 everywhere).
    fn busy(&self) -> usize {
        0
    }
    /// The daemon is about to stop for a newer one: a part may leave word of what is to go on there. `stop` follows.
    fn makes_room(&self) {}
    /// The daemon is stopping.
    fn stop(&self) {}
}
