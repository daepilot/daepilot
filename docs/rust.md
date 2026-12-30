# Guide for Rust

How to use the user's own coding agent, and their terminals and processes, from an app in Rust: a Tauri app, a terminal app, a server on their own computer. This page is enough by itself. For TypeScript there is [the guide](guide.md).

**Not published yet.** `daepilot-client` is not on crates.io, and there is no release of the daemon. Until then you build both from this repository, as below. Names and behaviour may still change.

## What it is

The user has a coding agent for the command line installed and is logged in to it. A small daemon on their computer runs it for your app. Your app talks to the daemon through this crate; it never starts the agent and never sees its login.

- Your app needs no API key. Its tasks count towards the user's own plan and its limits, and the terms of that plan are between the user and whoever sells it.
- A user without an agent, or not logged in, can't use this part of your app. Say so, and keep the rest working.
- What the daemon runs for you, it can keep running while your app is closed.

The crate uses threads and calls that block. It needs no async runtime and brings none: in an async app, wait in a thread for blocking work (`tokio::task::spawn_blocking`, or an `async` command of Tauri with one).

## From an empty folder

You need a current Rust. In a clone of this repository, `cargo build -p daepilot` makes the daemon. Then, with the path of your clone:

```sh
cargo new my-app
cd my-app
cargo add --path ../daepilot/client
cargo add serde --features derive
cargo add serde_json
```

Tell the crate where the daemon's program is: set `DAEPILOT_BIN` to `target/debug/daepilot` in the clone, as a full path (`daepilot.exe` on Windows). This is `src/main.rs`:

```rust,no_run
use daepilot_client::{Client, Error, Options, protocol::Grant};
use std::time::Duration;

fn main() -> Result<(), Error> {
    let options = Options::new("my-app", "My App", "1.0.0", &[Grant::Run]);
    let daepilot = Client::new(options, |_, _| {});
    daepilot.wait(Duration::MAX)?;
    let task = daepilot.run("Name three rivers in Europe.")?;
    println!("{}", task.result()?);
    Ok(())
}
```

`Client::new` returns at once and connects in the background; it starts the daemon if none runs. The first time, the daemon asks the user in a dialog of the system, outside your app, whether it may do what your grants say. `wait` returns when they answered.

- `my-app` is your app's id. Its tasks and processes belong to that id, so keep it.
- After a yes your app isn't asked for again, until it wants more grants or its program is another file.
- The grants: `Run` gives the agent tasks that only answer, `Folder` lets a task work in a folder, `Process` starts programs. Ask only for what you need: the user is told each.

## The connection

One `Client` for the whole app is enough. Clones share the connection, and it comes back by itself after a drop. The second argument of `Client::new` hears how it goes, for a line in your window:

```rust,no_run
use daepilot_client::{Client, Link, Options};

fn connect(options: Options, show: impl Fn(String) + Send + Sync + 'static) -> Client {
    Client::new(options, move |_, link| match link {
        Link::Asking => show("Please answer the question of daepilot.".into()),
        Link::Up { .. } => show("Connected.".into()),
        Link::Down(why) => show(format!("Not connected: {why}")),
    })
}
```

- `wait(max)` waits until it is connected, at the start and after a drop. When waiting doesn't help it fails at once: the user said no, or there is no daemon and none can be started.
- `error()` says why there is no connection now.
- **After a no** the user isn't asked again by itself. Give them a button, and call `retry()` there: that asks once more. It also starts a daemon that the user stopped.
- **One `Client` is enough** for a process: make it once and use its clones everywhere. Copies of your app that connect at the same time are one question.
- `close()` ends the connection for good. Tasks go on without it.
- **Callbacks** (`on_text`, `on_waiting`, the output of a process) run on the thread that reads the connection. They may send, as `write` does, but not wait: a call that waits for an answer fails there. Hand over what you got, through a channel or your window's event loop, and return.

## Tasks

### Text while it is written

```rust,no_run
use daepilot_client::{Client, Error};

fn explain(daepilot: &Client, show: impl Fn(&str) + Send + 'static) -> Result<String, Error> {
    let task = daepilot.run("Explain in one paragraph why the sky is blue.")?;
    task.on_text(move |all, _new| show(all));
    task.result()
}
```

`all` is always all of it so far, so showing it is all there is to do. An agent that uses a tool writes something before and starts its answer over after; then `all` is the new one. In a terminal, where nothing can be taken back, print `new`. Some agents can't stream: their text comes at once, at the end.

`result` waits however long it takes. `wait(max)` is for a while only, and `cancel()` ends the task.

### Data instead of text

Give a [JSON Schema](https://json-schema.org), and the answer is data that matches it, as a type of yours:

```rust,no_run
use daepilot_client::{Client, Error, protocol::TaskRun};
use serde::Deserialize;
use serde_json::json;

#[derive(Deserialize)]
struct City {
    name: String,
    population: u64,
}

fn cities(daepilot: &Client) -> Result<Vec<City>, Error> {
    #[derive(Deserialize)]
    struct Answer {
        cities: Vec<City>,
    }
    let city = json!({
        "type": "object",
        "properties": { "name": { "type": "string" }, "population": { "type": "integer" } },
        "required": ["name", "population"],
    });
    let task = daepilot.run(TaskRun {
        schema: Some(json!({
            "type": "object",
            "properties": { "cities": { "type": "array", "items": city } },
            "required": ["cities"],
        })),
        ..TaskRun::new("Name the three largest cities of Spain.")
    })?;
    Ok(task.data::<Answer>()?.cities)
}
```

The schema and the type are yours to keep alike; a crate such as `schemars` makes the one from the other. When the answer doesn't match, the agent is asked once more, then the task fails with `BadAnswer`. The schema is about form: whether the numbers are right it can't tell.

### A conversation, and which agent

`TaskRun` has the rest of what a task can be given:

```rust,no_run
use daepilot_client::{Client, Error, protocol::{Hold, TaskRun}};

fn name_a_bakery(daepilot: &Client) -> Result<String, Error> {
    let agents = daepilot.agents()?;
    let chosen = agents.iter().find(|a| a.installed && a.answers.hold == Hold::Strict);
    let first = daepilot.run(TaskRun {
        agent: chosen.map(|a| a.id.clone()),
        system: Some("Be brief.".into()),
        ..TaskRun::new("Suggest a name for a small bakery.")
    })?;
    first.result()?;
    let second = daepilot.run(TaskRun {
        continues: Some(first.id().into()),
        ..TaskRun::new("Shorter, please.")
    })?;
    second.result()
}
```

- `continues` goes on from an earlier task that is done, with the same agent and folder; from the same one twice, if the agent's `forks` is true. Without it, a task knows nothing of the others.
- Without `agent`, daepilot takes an installed one that can be held to all its limits.
- `agents()` lists what daepilot knows, for a choice in your settings. `answers` is for tasks without a folder, `folder` for those with one, `read_only` for those that may only read there; `why` says in a sentence what the agent can't be held to.
- An agent that is `Hold::Loose` runs only when it is named and with `loose: true`, and after the user agreed in a dialog of the system. `run` waits for their answer.

### Work in a folder

Without a folder the agent only answers: it has no files, no commands and no tools. With one it can read there, and asks before it changes a file or runs a command. This needs the grant `Folder`:

```rust,no_run
use daepilot_client::{Client, Error, protocol::TaskRun};

fn write_a_readme(daepilot: &Client) -> Result<String, Error> {
    let task = daepilot.run(TaskRun {
        folder: Some(".".into()),
        ..TaskRun::new("Write a short README.md for this project.")
    })?;
    task.result()
}
```

A relative folder is one in the folder your app runs in; the same holds for that of a process.

Who is asked for a change depends on the grants. With `Run` and `Folder` only, the daemon asks the user in its own dialog, and you write nothing for it. With `Process` too, your app asks in its own window and answers for the user:

```rust,no_run
use daepilot_client::{Client, Error, protocol::{AnsweredBy, Approval, Choice}};

fn show_what_waits(daepilot: &Client, show: impl Fn(Vec<Approval>) + Send + Sync + 'static) {
    daepilot.on_waiting(move |all| show(all.to_vec()));
}

/// The buttons of one.
fn clicked(daepilot: &Client, prompt: &Approval, yes: bool) -> Result<(), Error> {
    if prompt.answered_by == AnsweredBy::Dialog {
        return Ok(()); // the daemon asks for this one itself: show it without buttons
    }
    daepilot.answer(&prompt.id, if yes { Choice::Allow } else { Choice::Deny })
}
```

`on_waiting` gives all that wait: now, after each change, and after a lost connection. Show all of `ask.input`: it is what the user agrees to. `Choice::Always` holds for the same tool in the same conversation. After a no the agent goes on without it, and usually says so. What is in `ask.input` depends on the agent: [the guide](guide.md#what-an-approval-is-about) has a table.

With `read_only: true` beside `folder` the agent only reads there. Whatever else it wants is refused, and nobody is asked. An agent that can't be held to that is `Unsupported`, and a daemon that is older than this runs nothing: `UnknownMethod`.

### Tasks that outlive the app

A task goes on when your app is closed. Keep its id, and ask for it when the app is back:

```rust,no_run
use daepilot_client::{Client, Task};

/// What still runs from before.
fn unfinished(daepilot: &Client, kept: &str) -> Option<Task> {
    let task = daepilot.task(kept);
    let runs = task.info().is_ok_and(|t| !t.state.ended());
    runs.then_some(task)
}
```

`tasks()` lists your app's, newest first. Answers are kept for 30 days, at most 200 of them. A few tasks run at a time, over all apps, and the rest wait as `Queued`. A task doesn't outlive the daemon or the computer: it has then failed, with `Interrupted`.

## Processes

With the grant `Process` the daemon runs programs for your app. With `keep` they stay when the app is closed, and it finds them again by name:

```rust,no_run
use daepilot_client::protocol::{End, ErrorKind, ProcessStart};
use daepilot_client::{Client, Error, From, OnExit, OnOutput, Proc, own_env};
use std::io::Write;

fn dev_server(daepilot: &Client) -> Result<Proc, Error> {
    let start = ProcessStart {
        folder: Some(".".into()),
        base_env: Some(own_env()),
        keep: true,
        ..ProcessStart::new("dev-server", ["node", "server.js"])
    };
    let (on_output, on_exit) = callbacks();
    match daepilot.start(&start, on_output, on_exit) {
        // It still runs, from before.
        Err(e) if e.kind() == Some(ErrorKind::Exists) => {
            let (on_output, on_exit) = callbacks();
            daepilot.open("dev-server", From::Oldest, on_output, on_exit)
        }
        started => started,
    }
}

fn callbacks() -> (OnOutput, OnExit) {
    let on_output = Box::new(|piece: daepilot_client::Output| {
        let _ = std::io::stdout().write_all(&piece.data);
    });
    let on_exit = Box::new(|exit: daepilot_client::Exit| match exit.end {
        Some(End::Exited) => println!("It ended with {:?}.", exit.code),
        Some(End::Stopped | End::Killed) => println!("It was stopped."),
        Some(End::Daemon) => println!("daepilot was stopped, and it with it."),
        None => println!("What became of it isn't known."),
    });
    (on_output, on_exit)
}
```

- `on_output` gets the output in order, nothing twice, also across a lost connection. `on_exit` is called once, after the last output. When a `Client` is closed neither is called again.
- `name` is yours to choose: anything that isn't empty. A new process may take the name of one that has ended.
- Without `base_env` a process has the environment of the user, as a new terminal does. `own_env()` gives it that of your app. `env` changes single variables of either.
- Without `keep` it ends 10 seconds after your app is gone.
- `stop(max)` asks it to end, as Ctrl+C does, and kills what is left after `max`. `kill()` ends it at once. Both take everything it started along. On one that has ended, `kill()` ends what it left behind (`Process::tree_gone` is then `Some(false)`): do that before you start a server again whose port is still taken.
- Only `End::Exited` with a code other than 0 is a failure of the program.
- `on_process` tells every window of your app when a process starts, changes size or ends, whichever window did it. After a drop ask for all with `processes()`.
- To run a line as it's typed in a shell, give it to the shell as one argument: `["sh", "-c", line]`, or `["cmd.exe", "/d", "/c", line]` on Windows. Quotes in it stay as they are.

**What is kept.** `open` gives the output from before too: the last 8 MB of each stream, 1 MB of a terminal. That of a process that ended is there for 10 minutes. With `keep` it's 3 days, after 10 minutes only the last 1 MB of each stream. All of it is in the memory of the daemon and gone when that ends: write down what you need for longer.

**Terminals.** With `terminal: Some(Terminal { cols, rows })` a process runs in a terminal, for a shell or anything that draws. Its bytes go to a terminal emulator; `resize(cols, rows)` when your window changes. Output from before was written for the size of its time, and `Output::size` says that with each piece: set the emulator to it before you write the piece, and to the size of your window at the end.

## When something fails

Every call fails with an `Error`. `kind()` is `Some` when the daemon said no, or the task failed:

```rust,no_run
use daepilot_client::{Error, Reason, protocol::ErrorKind};

/// What to tell the user. None: nothing.
fn explain(error: &Error) -> Option<String> {
    let text = match error {
        Error::NoDaemon(_) if error.reason() == Some(Reason::Stopped) => "You stopped daepilot.",
        Error::NoDaemon(_) | Error::Untrusted(_) => "daepilot can't be started on this computer.",
        Error::Offline(_) | Error::Timeout => "daepilot can't be reached. Try again in a minute.",
        Error::Lost => "The connection was lost. Look whether it was done before you start it again.",
        Error::Refused(why) => match why.kind {
            ErrorKind::Unauthorized => "This app was removed in daepilot. Try again, and allow it once more.",
            ErrorKind::ConsentDenied => "You didn't allow this. You can try again and choose Yes.",
            ErrorKind::AgentMissing => "No coding agent was found on this computer. Install one and log in to it.",
            ErrorKind::AgentLogin => "Your coding agent isn't logged in. Open it in a terminal and log in.",
            ErrorKind::AgentLimit | ErrorKind::AgentFailed => {
                return Some(format!("Your coding agent says: {}", why.message));
            }
            ErrorKind::BadAnswer => "The answer couldn't be used. Try again.",
            ErrorKind::Interrupted => "The work was interrupted. Start it again.",
            ErrorKind::Draining => "daepilot is being updated. Try again in a minute.",
            ErrorKind::Cancelled => return None,
            _ => return Some(format!("This didn't work: {why}")),
        },
    };
    Some(text.into())
}
```

And what your code can do:

| `Error` | What it means | What to do |
|---|---|---|
| `Offline` | there is no connection: it wasn't done | `wait(max)`, then again |
| `Lost`, `Timeout` | no answer came: it may have been done (`maybe_done()`) | look (`process`, `tasks`) before you do it again. A process whose `start` was `Lost` is ended |
| `NoDaemon` | no program was found, or it doesn't start | see [Shipping it](#shipping-it) |
| `Untrusted` | your own `Options::check` refused it | |
| `Refused`, `Draining` | a newer daemon takes over | `wait(max)`, then again |
| `Refused`, `Invalid` | a parameter is wrong; the message says which | |
| `Refused`, `Forbidden` | a grant is missing in `Options` | |
| `Refused`, `NotFound`, `Exists` | no task or process of that name, or one that still runs | |
| `Refused`, `Unsupported` | this agent, or this computer, can't do that | |
| `Refused`, `UnknownMethod`, `Internal` | a bug, or a daemon older than this crate | |

All about tasks (`run`, `tasks`, `agents`, …) waits for a connection by itself, for a minute at most, and does the next thing to do for `Draining`. Processes don't: a key that is pressed a minute late is worse than one that is lost.

The user may also not want the connection to come back. The `reason()` of `client.error()` then says what they did: `Reason::Stopped`, they stopped daepilot, or `Reason::Removed`, they removed your app. A stopped daemon starts, and a user who removed your app is asked, only when your app asks for something new, such as a task, a process or an approval, or calls `retry()`. So don't do these by yourself, only when the user does something. Reading, such as `tasks()`, or `wait` neither starts nor asks.

## Tests for your app

The feature `testing` has a daemon for your tests, with an agent that you write and without anybody who is asked:

```sh
cargo add --dev --path ../daepilot/client --features testing
```

```rust,no_run
use daepilot_client::protocol::{Choice, TaskRun};
use daepilot_client::testing::TestDaemon;
use serde_json::json;

#[test]
fn the_user_allows_a_change() {
    let daemon = TestDaemon::start("allows");
    daemon.agent(|turn| {
        turn.say("Let me see. ");
        let yes = turn.wants(
            "Write",
            json!({ "file_path": "README.md", "content": "# Hello" }),
        );
        Ok(if yes { "Written." } else { "Not written." })
    });
    let daepilot = daemon.client("my-app");
    let task = daepilot
        .run(TaskRun {
            folder: Some(daemon.folder.to_string_lossy().into()),
            ..TaskRun::new("Write a README.")
        })
        .unwrap();
    let (waits, prompts) = std::sync::mpsc::channel();
    daepilot.on_waiting(move |all| all.iter().for_each(|p| drop(waits.send(p.id.clone()))));
    daepilot
        .answer(&prompts.recv().unwrap(), Choice::Allow)
        .unwrap();
    assert_eq!(task.result().unwrap(), "Written.");
}
```

- `client` is one that has connected; `options` is for your own `Client::new`. They have the grants `Run`, `Folder` and `Process`: `Options { grants, ..daemon.options("my-app") }` for those of your app.
- `agent` gives a text, or data for a task with a schema. To see how your app takes a failure, return one: `Err(Failure::new(ErrorKind::AgentLimit, "resets at 3 pm"))`. `AgentLogin`, `AgentLimit` and `AgentFailed` are what an agent can fail with.
- `agents(vec![])` is a computer without an agent, `agents(vec![agent("codex", Hold::Loose)])` one whose agent has to be named and agreed to.
- `consent(false)` is a user who says no; `asked()` counts how often they were asked.
- `remove("my-app")` is a user who removes your app.
- `stop()` and `start_again()` show what your app does when the daemon goes away.
- For a program that the test starts, your app itself for one, set the variables of `env()`.

By default this daemon is a small fake inside the test, written from the protocol: nothing to build or install. With `DAEPILOT_BIN` set to a daemon's program, the same tests run against that, except those that use `agents`. Run them both ways before a release.

Neither reaches your own daemon, agents or logins. Once a `TestDaemon` was started, a `Client` in that process that would use your own `~/.daepilot` is refused. What runs in the test daemon has an empty home and a `PATH` of the system's folders only; a process that your app gives its own environment (`base_env`) has that instead.

## Shipping it

Your app brings the daemon's program with it and says where that is:

```rust,no_run
use daepilot_client::{Options, protocol::Grant};

fn options() -> std::io::Result<Options> {
    let file = if cfg!(windows) { "daepilot.exe" } else { "daepilot" };
    Ok(Options {
        program: Some(std::env::current_exe()?.with_file_name(file)),
        ..Options::new("my-app", "My App", env!("CARGO_PKG_VERSION"), &[Grant::Run])
    })
}
```

The program is never run from there: the client has it install itself into `~/.daepilot/bin`, when there is none or an older one, and starts that. All apps of the user share one daemon. A newer one takes the place of an older one as soon as nothing runs in that, and your app works with the older one until then.

**Where to get it.** There is no release yet, so build it: `cargo build --release -p daepilot` in a clone, once for each system you ship to, and take `target/release/daepilot` (`daepilot.exe`). It is one file and needs nothing else.

- **Tauri**: put it into `src-tauri/binaries` as `daepilot-<target triple>`, with `.exe` on Windows, and name it in `tauri.conf.json`: `"bundle": { "externalBin": ["binaries/daepilot"] }`. Tauri puts it beside your app's program without the triple, where the code above looks. This was not tried in a packed app yet.
- **An archive or installer of your own**: put it beside your program.
- **`cargo install`** brings your program only. Tell the user to get daepilot too: without `program`, it is looked for in `~/.daepilot/bin` and in `PATH`. Else `wait` fails with `NoDaemon`.
- Sign it as you sign your own program.

While `DAEPILOT_BIN` is set, nothing is installed and `program` isn't looked at.

- Connect when the user first uses the feature, not when the app starts: the question then comes when it makes sense.
- The daemon knows your app by its program. When an update puts that in another folder, the user is asked again.
- The user can see and remove your app with `daepilot apps`, or in the page that `open_dashboard()` opens. Put a button for it in your settings.

What goes over the connection is in [protocol.md](protocol.md).
