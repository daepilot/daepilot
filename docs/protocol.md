# Protocol

For people who write a client. To use daepilot from TypeScript, see [guide.md](guide.md).

Version 1. The types are in `protocol/src/lib.rs`; this file says what they mean. When the two disagree, fix one of them in the same change.

All apps share one daemon, and it is as new as the newest of them. So a daemon speaks every version there ever was: the client says in `hello` which one it speaks, and the daemon answers in that. `unsupported` is only for a version it doesn't know; then the client may say `hello` again with an older one, because a busy daemon can't be replaced at once. A new method, field, event, `kind` or grant is not a new version: who doesn't know it passes over it.

## Transport

- One WebSocket per client, `ws://127.0.0.1:<port>/v1`. Text frames, one JSON-RPC 2.0 message each. No batches.
- Requests go both ways. A client request without an `id` is a notification: no answer.
- An event is a notification from the daemon: `{"jsonrpc":"2.0","method":"process.output","params":{…}}`.
- An error carries `data.kind` (`ErrorKind`, snake_case). Clients decide by `kind`, never by the message.
- What can't be read is answered with `invalid`: with its own `id` when that can be told, as for one nested more than 127 deep, else with null. Half of a surrogate pair (`"\ud83d"`), which JavaScript writes when it cut a text there, is read as U+FFFD.
- Requests of one connection are handled in order, except slow ones, which answer when they are done.
- A handshake with an `Origin` header is refused: web pages can't talk to the daemon.
- A close frame is answered with one, then the socket is closed.
- A daemon that ends closes with 4000 when the user stopped it, with 1012 when a newer one takes its place, else with 1001. After a crash there is no close frame.
- After 4000, or when it finds `daemon.stopped` before it would start the daemon, a client doesn't start it by itself. It takes up one that runs, and starts one only when its app asks for something new: `task.run`, `task.runReadOnly`, `process.start`, `approval.ask`, `extension.install`, `extension.start`, `extension.call`, `remote.enable`, `remote.invite`, `dashboard.open`, or is started again itself.
- To a device it says why inside the sealed connection (see there). More codes for devices: 4001, remote access was turned off, and the device stays paired; 4002, the device isn't paired any more: it, its app or, with `daepilot remote reset`, the key is gone. A device takes only 4002 as the end of its pairing, and 1000 as a reason to come back.
- The daemon pings every 30 s. A client that hears nothing for 90 s reconnects. A client that doesn't read is dropped.
- A frame is at most 16 MB, and 64 KB before `hello`. At most 256 connections from this computer, 32 from Tailscale, 32 from private networks and 32 through a relay may be waiting for their `hello`; the next one is hung up on.

## Files

`~/.daepilot`, or `DAEPILOT_HOME`:

| File | What |
|---|---|
| `daemon.json` | `{pid, port, version, protocol, startedAt}` |
| `daemon.token` | the daemon's own token, readable by this user only |
| `daemon.stopped` | there after the user stopped the daemon, before it hangs up, until one starts: for a client that wasn't connected then |
| `daemon.lock` | one daemon per home |
| `daemon.log`, `daemon.log.1` | its log: at most 1 MB, and the 1 MB before that |
| `bin/daepilot[.exe]`, `install.lock` | the installed program; one install at a time |
| `bin/daepilotw.exe` | Windows, with autostart on: starts the daemon without a console window |
| `apps.json` | registered apps: id, name, executable, grants, SHA-256 of the token. One that can't be read is kept as `apps.json.bad`, and the apps ask again |
| `autostart.json` | which parts of the daemon it starts at login for, `remote` and `extensions`; not there when it doesn't, or when the user turned that on |
| `clients/<app>.token` | where the SDKs keep an app's token, readable by this user only |
| `tasks/<app>/<id>.json` | tasks and their answers |
| `usage.json` | how many tasks each app gave each agent and how long they ran, by the hour, for 30 days |
| `tasks/<app>/empty/` | the folder of tasks that only answer |
| `tasks/<app>/<id>.agent/`, `tasks/<app>/<id>.pi.jsonl` | what an agent needs to go on from a task, prompts included, when it can keep it apart from its own. Claude Code can't: it keeps it in `~/.claude/projects`, where it stays when the app is removed |
| `tasks/<app>/loose.json` | what the user agreed to for each agent that is only loosely held |
| `extensions/<name>/`, `extensions/<name>.json` | installed extensions; what the user agreed to for each |
| `extensions/<name>.log`, `extensions/<name>.log.1` | what it wrote, and what the daemon did with it: at most 1 MB, and the 1 MB before that |
| `extensions/<name>.data/` | what an extension keeps |
| `extensions/<name>.before/`, `extensions/<name>.before.json` | the version before, until the new one has run for a minute |
| `devices.json` | paired devices, SHA-256 of their tokens; whether `remote` is on, its port and other options |
| `asked`, `browsed` | only in an automated run: what the user would have been asked, a JSON string on each line; the address a browser would have opened |
| `remote.key` | the private half of the daemon's key for sealed connections, readable by this user only |

`daepilot uninstall` turns the start at login off, stops the daemon and removes these files; another file in the folder stays. An app that brings a daemon installs it again when it is opened.

On unix files are `0600` and folders `0700`. On Windows the daemon creates its home and its files with access for the user, SYSTEM and administrators only, nothing inherited. A home that was there keeps its own access.

## Finding and starting the daemon

A client reads `daemon.json` and connects. When there is none, or nothing answers, it runs `daepilot daemon start`, which returns once the daemon answers, and reads the files again. The binary: `DAEPILOT_BIN`, then `~/.daepilot/bin/daepilot[.exe]`, then `PATH`.

`daemon start` gives the daemon the environment of the user, not that of the app that ran it, which may hold the app's secrets: on Windows what the registry has for the user, on Linux and macOS what belongs to the session (`HOME`, `LANG`, `DISPLAY`, `XDG_*`, `SSH_AUTH_SOCK`, the proxies and the like; the list is in `daemon/src/env.rs`) and `PATH`; everywhere `DAEPILOT_*`. On Linux and macOS the daemon then asks the user's login shell once, in the background, for all a new terminal has, `PATH` and the user's own keys included. That is what agents, extensions and processes without `baseEnv` get, and where programs are looked for. Who needs it in the first 10 s waits for it; a shell that doesn't say within a minute is given up. The shell has `VSCODE_RESOLVING_ENVIRONMENT=1`, so that a `.zshrc` that starts tmux can leave that out. `daemon run`, and an automated run with `DAEPILOT_CONSENT`, keeps the environment it is run with; `daemon run` asks the shell only when it has no `TERM`. An automated run with `DAEPILOT_AGENTS` looks for agents in the folder that names, and nowhere else.

After a crash `daemon.json` stays, and any program, another user's too, may listen on that port since. So a client that found the daemon this way reads `daemon.token`, asks for `daemon.prove`, and compares the proof in constant time before it sends anything else or believes anything it is sent. A wrong proof, or none within a few seconds, is the same as no daemon. An extension has its address and token from the daemon itself, and a device can't read the file: they start with `hello`.

### Installing

`daepilot install` puts the program that is run into `<home>/bin`, unless that version or a newer one is there (versions compared as semver), and prints the path. A link in the way is replaced, not followed; a folder is an error. When an older daemon runs, it is told to make room (`daemon.stop` with `restart`): it goes on, new work included, until nothing runs, then it stops and starts the installed one. `install` waits for that only when nothing runs; else the old daemon stays in use meanwhile, by the app that installed too. The installed program's `daemon start` tells an older daemon the same.

An app brings the program with it: the TypeScript SDK in `@daepilot/bin-<platform>-<arch>` or by a path the app gives (`connect({ program })`), the Rust client by a path (`Options::program`). Before starting the daemon, or when the one that runs is older than what it brought, a client runs `install` of its own copy. When that fails it goes on with what is there. `DAEPILOT_BIN` turns this off.

`daepilot autostart on|off|status`: start the installed program when the user logs in, without administrator rights: a value under the user's `Run` key on Windows, a LaunchAgent on macOS, a systemd user unit on Linux or, on a desktop that doesn't tell systemd about itself, an XDG autostart entry. Each home has an entry of its own.

Remote access and extensions that start by themselves turn it on, once the user agreed to it in the question for them; `autostart.json` says for which of them it is on. With the last of them it goes off again, unless the user had turned it on; when an update of an extension doesn't need it any more, once the version before can't come back. After `daepilot autostart on` or `off` it is as the user said, until somebody is asked again. In an automated run with `DAEPILOT_CONSENT` it is never turned on, and no question speaks of it.

## Before `hello`

Only these are answered on a new connection. The rest get `unauthorized`. A connection that says nothing useful for 30 s is closed (one waiting for consent is not).

| Method | Params | Result |
|---|---|---|
| `daemon.prove` | `{nonce}` | `{proof}` |
| `hello` | `{protocol, app, token, client: {name, version}}` | `{protocol, version, app, grants}` |
| `hello` (extension) | `{protocol, extension, token, client}` | the same |
| `hello` (device) | `{protocol, device, token, client}` | the same, and `urls` as in `remote.status` |
| `hello` (command line) | `{protocol, daemonToken, client}` | the same, `app: ""` |
| `app.register` | `{daemonToken, app, name, grants}` | `{token, grants}` |
| `device.pair` | `{code, name}` | `{device, token, app, grants}` |

- `daemon.prove` shows that this is the daemon that wrote `daemon.token`. `nonce`: 32 random bytes, new for every connection. `proof`: HMAC-SHA256 with the text of `daemon.token` as the key over the text `daepilot-daemon-v1:<port>:<nonce>`, with the port the daemon listens on and `nonce` as it was sent. Both are base64url without padding. Answered once per connection, and not over the network; another length is `invalid`.
- `app` is the app's id: 1 to 64 of `a-z 0-9 . _ -`, with a letter or digit first and last, and no device name of Windows (`con`, `com1`). `name` is what the user sees, at most 60 characters, without `“` and `”`, and not `daepilot`.
- `app.register` asks the person at the computer in a system dialog, outside the app, naming the app, its executable and what it asks for, and the app it takes the place of when the id was registered with another name or executable. No: `consent_denied`. On Linux the dialog is `zenity`'s or `kdialog`'s: with neither, or without a screen, every answer is no, and the error's message, `daemon.status` and `daemon.log` say why. After three noes the same program isn't asked about for 5 minutes, whatever id or name it gives: `consent_denied` at once. Registering again asks again and replaces the token. That, and removing the app, closes the connections of the app and its devices; its running extensions start again with the grants it has now.
- What needs a grant the app doesn't have any more ends when it registers again: its processes (`process`), its tasks that aren't done (`run`, or `folder` for those in one; they are `failed`, `forbidden`), its extensions (`extension`; they stay installed, and those with `autostart` start again once it has that grant) and its devices' access (`remote`). What an extension left running ends in the same way when it loses a grant, by its app or by another version of it. A request that is still on its way then, or when the app is removed, is `forbidden`.
- Copies of an app that start together are one question. Who registers the same (`app`, `name`, executable, and no grant more) while the question is up gets the answer to it, and the same token; so does one within 10 s of a yes, while the connection it was asked on is open and the token is still the app's. Any other question about the same `app` waits until this one is answered: only then is it known whose place it takes. A client looks for a token of another copy once more right before it registers, saves its own first, and then says `hello` on the same connection.
- The daemon asks the OS which executable is at the other end of a local connection and keeps it with the app. A later `hello` from another executable is `unauthorized`, and so is one after the user removed the app: the client looks whether another copy has saved another token, and else registers again, which asks the user. One that was connected does that only when its app asks for something new, as after 4000; until then it looks at the token's file and leaves the daemon alone. When the OS can't tell, `hello` is refused. An AppImage runs from another place at each start, so there the user is asked each time.
- After `app.register` or `device.pair` the connection still has to say `hello`.
- An app, a device and an extension have at most 64 connections each; `hello` on one more is `invalid`.
- `hello` and `device.pair` never say which part was wrong. A device takes `unauthorized` as the end of its pairing; a daemon that is just stopping, or turning remote access off, answers its `hello` with `draining`.

## Grants

`run`, `folder`, `process`, `extension`, `remote`. A method that needs one answers `forbidden` without it. The command line holds only `extension` and `remote`: any program of the user can read `daemon.token`, so it must not start anything by itself.

What the token protects against: other users of the computer, web pages, and an app using what the user didn't agree to. It does not stop a hostile program already running as the same user.

## Daemon

| Method | Params | Result |
|---|---|---|
| `daemon.status` | `{}` | `{version, protocol, pid, startedAt, connections, busy, draining, cannotAsk}`; `cannotAsk`: why nobody can be asked for consent there, or null |
| `daemon.stop` (command line) | `{whenIdle, restart}` | `{}` |
| `app.list` (command line) | `{}` | `{apps: [{app, name, exe, grants, connected}]}` |
| `app.remove` (command line) | `{app}` | `{}` |
| `process.count` (command line) | `{}` | `{running: {<app>: n}}` |
| `task.all` (command line) | `{}` | `{tasks: [{id, app, name, agent, state, createdAt, startedAt, endedAt, error}]}` |
| `task.stop` (command line) | `{id}` | `{}` |
| `task.usage` (command line) | `{}` | `{usage: [{at, app, name, agent, tasks, ms}]}` |
| `dashboard.open` (apps) | `{}` | `{}` |
| `dashboard.open` (command line) | `{}` | `{url}` |

- `whenIdle`: stops once nothing is running. Until then new work gets `draining`: `task.run`, `task.runReadOnly`, `process.start`, `extension.start`, and `app.register`. So does what comes in the moment before a newer daemon takes over. Nothing of it was done, so a client may ask again a few times, over the next connection too.
- `restart`: the same, but new work is taken until then, and the installed program starts in its place. It waits for a question to the person and an `extension.call` at work too. A stop without it wins.
- The command line says `hello` with the protocol number in `daemon.json`: `daemon.prove`, its `hello`, `daemon.status` and `daemon.stop` stay the same in every version, so a newer program can replace any older daemon.

- What looks over all apps says who, when and how long, never what was asked or answered, nor the names of processes: any program of the user can be the command line. `name` and `agent` are as the user knows them. `task.all` has every task that hasn't ended and the last 100 that have, newest first; `error` is a kind. An app sees a task the user stopped as `cancelled`.
- `usage`: tasks whose agent was started, in the hour that began at `at`; `ms` is how long they ran, added when they end. 30 days, without those of an app that was removed. What an app has its own processes do isn't in it: the daemon doesn't know what they are.

### The dashboard

A page in the user's browser with the same, on a port of its own on 127.0.0.1. It can stop a task, remove an app or a device, turn remote access off and stop the daemon. It can't allow anything: that is asked in a system dialog only.

- `dashboard.open` makes its address, `http://127.0.0.1:<port>/#<key>`. For an app the daemon opens it in the browser and doesn't tell it, since who has it can do what the user can; when no browser can be opened it is `unsupported`. Devices and extensions can't ask for it.
- The key works once, within 60 s, and on Linux and macOS only for the same user. The page changes it for a token it keeps in its tab. The port closes when no page asked for 10 minutes; a page of before a restart is of no use after it.
- A request with another `Host` than this computer's, or with another `Origin` than the page's own, is refused.

## Processes: `process`

An app's processes are its own. Another app's answer `not_found`, the same as one that doesn't exist.

| Method | Params | Result |
|---|---|---|
| `process.start` | `ProcessStart` | `{process}` |
| `process.open` | `{name, from?}` | `{process}` |
| `process.detach` | `{name}` | `{}` |
| `process.get` | `{name}` | `{process}` |
| `process.list` | `{}` | `{processes}` |
| `process.write` | `{name, b64}` | `{}` |
| `process.resize` | `{name, cols, rows}` | `{}` |
| `process.closeInput` | `{name}` | `{}` |
| `process.stop` | `{name, waitMs?}` | `{process}` |
| `process.kill` | `{name}` | `{}` |
| `process.forget` | `{name}` | `{}` |

- `start` attaches the connection. A name whose process is still running is `exists`; an ended one is replaced.
- `open` attaches the connection and sends what is kept from the offsets in `from` (one per stream; absent = the oldest kept), then what comes next, with no gap and no overlap. The result comes before the first output. An ended process sends what is kept, then its exit.
- Streams: a terminal has one (0). A piped process has stdout (0) and stderr (1).
- Kept per stream: the last 1 MB of a terminal, the last 8 MB of a pipe. If `from` is older than that, output starts at the oldest kept byte: a client sees the jump in `at`.
- The connection that reads fastest sets the pace: a process that writes faster than that waits, so the only one attached misses nothing, however slow it is. One that reads slower than another holds up nobody. It falls behind, and once what it is due is no longer kept it goes on at the oldest kept byte, with a jump in `at`.
- All that take the `name` of a process take an `id` too, for that run of it only: `not_found` once a later process has the name.
- `write` keeps its order. It is usually sent as a notification.
- `stop` asks the process to end and answers once it has, with all it started. What is left after `waitMs` (5000, at most 60000) is killed. On Linux and macOS asking is SIGTERM to its process group, in a terminal SIGHUP too, as a closed window sends it. On Windows it is Ctrl+C in its console, which a program can take as SIGINT; one that has no console, as a program with windows, can't be asked and is killed at once. What takes no notice is killed when the time is up: an idle `cmd.exe` or PowerShell, for one, or a batch file (`npm.cmd`) in a terminal, which first asks whether to end. With pipes that question gets its answer: `stop` also ends the input there.
- `kill` ends the whole process tree. To find what made itself independent, the daemon puts `DAEPILOT_TREE` in the environment of what it starts on Linux and macOS, terminals excepted: there `tmux` and the like stay, as in any terminal. What a daemon left when it crashed or was killed, the next one in that home ends there by the same means; on Windows it ends with the daemon.
- Without `keep`, a process ends 10 s after the last connection attached to it is gone. With `keep` it runs until it ends or is killed.
- An ended process stays listed, with its output, for 10 minutes or until `forget`. One with `keep` stays for 3 days, after 10 minutes with the last 1 MB of each stream: an app that isn't always open finds out what became of it over a night or a weekend. The oldest go sooner when an app's hold more than 64 MB together. All of it is in the daemon's memory, never in a file, since output may hold secrets: it goes when the daemon ends.
- `cmd.exe` with one argument after its `/c` or `/k` runs that as a line typed there, with quotes, `&&` and all: `["cmd.exe", "/d", "/c", "node -e \"1\" && echo \"x y\""]`. For that the daemon puts `DAEPILOT_QUOTE` in its environment. Several arguments are each quoted as for any other program.
- On Windows a terminal asks for the cursor position before it starts; the daemon answers, and leaves the question out of the output.

Events, to attached connections:

- `process.output {name, id, stream, at, b64, size}`: `at` is the offset of the first byte. Sent at most every 16 ms, 64 KB at a time. `size` (`{cols, rows}`, terminals only) is the size the terminal had for this piece, also when it is sent again later: who draws each piece at its size sees what was there. No piece spans two sizes.
- `process.exit {name, id, code, end}`: after the last output. `end` says why, as in `Process`: `exited` by itself (`code` null: by a signal, on Linux and macOS), `stopped` because the app had it asked to end and it did in time, `killed` because the app asked for it or nobody was attached any more, `daemon` because the daemon was stopped. When the daemon stops, the exits come before it closes the connections; a daemon that crashed says nothing. When a name is used again, the last events of the process before may come after the answer to `start`: tell them apart by `id`.

To every connection of the app that holds `process`:

- `process.changed {process}`: one was started, resized or has ended, whoever asked for it. The one that starts it hears it too, after the answer.

## Tasks: `run`

| Method | Params | Result |
|---|---|---|
| `agent.list` | `{}` | `{agents: [AgentInfo]}` |
| `task.run` | `TaskRun` | `{task}` |
| `task.runReadOnly` | `TaskRun` with a `folder` | `{task}` |
| `task.get` | `{id, waitMs?}` | `{task}` |
| `task.list` | `{}` | `{tasks}`, newest first |
| `task.cancel` | `{id}` | `{task}` |

- `run` answers at once with a queued or running task. `get` with `waitMs` (at most 60000) answers when it ends or the time is up.
- A running task's `text` is what is written so far, and the `at` of its next `task.text` is its length: a client that reconnects goes on from there.
- Without `folder` the agent only answers: no tools, no files, no commands, no settings of the user's projects, in an empty folder. With `folder` (needs the `folder` grant; not one in daepilot's own home) it may read there; each change or command is approved first, and so is reading elsewhere. When daepilot's own home is somewhere in that folder, as in the user's home folder, reading there and every search are approved first too.
- No settings, hooks, instruction files or MCP servers of the user or the project apply to a task, in a folder either. On Windows a program in the folder isn't taken for one in `PATH`: the agent names it with `.\`.
- `task.runReadOnly`: it may only read in `folder`. Reading elsewhere, changes, commands and all else is refused, and nobody is asked: no approval is put up. When daepilot's own home is somewhere in that folder, reading there and every search are refused too. An agent that says it did more all the same, or what was refused, is ended, and the task fails with `agent_failed`. It holds for this task: one that goes on from it with `task.run` is like any other, and the other way round.
- It is a method of its own because an older daemon passes over a field that it doesn't know, and would let the agent write: this it answers with `unknown_method`, and nothing runs. `TaskRun` has `readOnly: true` for clients to keep it in; `task.run` with it is `invalid`.
- What reads: with `claude` its tools `Read`, `Glob` and `Grep`, the only ones it is given; with `opencode` `read`, `glob`, `grep` and `list`, with `copilot` `view`, `grep` and `glob`, with `antigravity` `read_file`. These three can still run what the folder brings, so they are `loose`, as in any folder. The others don't do it: `codex` reads by running commands, `pi` doesn't ask before it reads, and `grok`, `kimi`, `mistral-vibe`, `droid` and `hermes` may run commands without asking.
- Not every agent can be held to these three. `AgentInfo` says how far for each kind of task, `answers` (without a folder), `folder` and `readOnly`: `{hold, why}`. An older daemon doesn't tell `readOnly`: then it is `no`. `strict`: to all of it. `loose`: not to all, and `why` says in a sentence what it may do. `no`: it can't do such a task, or it is too old a version.
- `loose` runs only when the task has `loose: true` and the user agreed: `run` asks them once per app and agent, in a system dialog that says what the agent may do, and answers when they did. `consent_denied`: they didn't; they aren't asked again for 5 minutes. A yes holds until the app is removed or the agent may do something else than what was said. Otherwise `unsupported`.
- Without `agent` it is the first installed one that does the task strictly, else `agent_missing`: a loose one has to be named.
- `agent.list` starts programs, so what it finds counts for 20 s. `version` and `loggedIn` are null when an agent doesn't say in time; a version it said earlier stays.
- With `schema`, `data` is checked against it by the daemon. An answer that doesn't match is asked for once more, then `bad_answer`; so is one whose check takes longer than 5 s.
- `continue` goes on from an earlier task that is `done`, with the same agent and the same `folder`. `model` and `system` stay unless they are given, `schema` doesn't. The earlier task can be continued again, from where it ended, if `forks` in `AgentInfo` is true. If not (`grok`, `kimi`, `mistral-vibe`, `droid` and `hermes`, and all as an older daemon tells them) its conversation only gets longer.
- An ended task's answer is kept 30 days, at most 200 per app. One that a queued or running task continues stays until that has ended.
- Tasks go on when the app is closed. At most 4 run at a time over all apps; the rest are queued. A place that gets free goes to the app with the fewest running, then to the one whose last turn is longest ago. A device counts as its app, an extension as itself.
- An app may have 200 tasks and 32 MB of prompts and schemas that aren't done yet; one more is `invalid`. `system` is at most 256 KB.
- `label`: the app's own word for a task, at most 200 characters, given back in `Task`. The agent isn't told, and `task.all` doesn't have it.
- `first`: before the app's other queued tasks, behind those that are `first` too. It changes nothing for other apps.
- A task that was running when the daemon stopped is `failed` with `interrupted`.
- `error.kind`: `agent_missing`, `agent_login`, `agent_limit`, `agent_failed`, `bad_answer`, `interrupted`; `unsupported` or `consent_denied` when an agent became less strict while the task waited.
- The daemon runs the user's own command line agent, unchanged, and never reads its login.

Events, to the app's connections that hold `run`:

- `task.changed {task}`: every change of state.
- `task.text {id, at, text}`: the answer as it is written. `at` counts UTF-16 units before `text`. An agent that can't stream sends none. `at: 0` starts anew, and the client drops what it had: the agent goes on after using a tool, or is asked a second time. The final `text` in `task.changed` replaces what was streamed.

## Approvals

| Method | Params | Result |
|---|---|---|
| `approval.ask` (`process`) | `ApprovalAsk` | `{approval}` |
| `approval.wait` (`process`) | `{id, waitMs}` | `{choice}`, null while waiting |
| `approval.answer` (`process`) | `{id, choice}` | `{}` |
| `approval.withdraw` (`process`) | `{id}` | `{}` |
| `approval.list` | `{}` | `{approvals}` |

- An app's prompts are its own, as its processes are.
- A prompt is answered once: `allow`, `always` or `deny`. A second answer is `not_found`. `always` to a prompt without `canAlways` is `invalid`.
- `wait` holds for at most 60000 ms. It gives the answer for 5 minutes after it was given; `withdrawn` counts as one.
- An app that holds `process` answers its own prompts, from any of its connections or devices. For any other app the daemon asks in a system dialog, so an app can't say yes for the user.
- An app may have 1000 prompts and 32 MB of them waiting for an answer; one more is `invalid`. Its last 1000 answers are kept.
- An agent may ask several things at once. They are put up, and shown in dialogs, in the order it asked, and may be answered in any other: a yes is for that one alone, and an agent that uses something else with it is ended.
- A prompt ends when its task does, or when the app has had no connection that could answer it for 30 s: a phone without `process` doesn't count, but for one in a system dialog any connection does.
- `always` holds for the same tool in the same task's conversation, until the daemon stops. For a prompt an app put up itself, the app remembers it.
- For what an agent asks, `tool` and `input` are its own, not made alike. `claude`: the name and the input of its tool, unchanged. `codex`: `Command` with those of `command`, `cwd`, `reason`, `additionalPermissions` and `networkApprovalContext` that it sent, or `Edit` with `changes` and maybe `reason`. The others: the tool's `name`, else a word for its `kind` (`Read`, `Search`, `Edit`, `Delete`, `Move`, `Command`, `Fetch`), else its `title`; and its `rawInput`, with `paths` from its `locations`, and `asks` when it asks about a part of a command. A `rawInput` that is no object is in `input`; without any there is `title`.
- `approval`: what `ask` was given, and `{id, task, answeredBy, askedAt}`. `answeredBy` is `app`, or `dialog` for one asked in a system dialog: that one is listed too, but `answer` and `withdraw` are `forbidden` for it.

Events, to the app's connections: `approval.requested {approval}`, `approval.resolved {id, choice}` (`withdrawn` when nobody waits any more).

## Extensions: `extension`

A program of its own that the daemon keeps running, so it works while the app is closed. It dies alone: agents and tasks go on.

`daepilot.json` in its folder:

```json
{ "name": "phone", "version": "1.0.0", "command": ["node", "main.js"], "autostart": true, "grants": ["run"] }
```

| Method | Params | Result |
|---|---|---|
| `extension.install` | `{path, ifChanged?}` | `{extension}` |
| `extension.remove` | `{name}` | `{}` |
| `extension.list` | `{}` | `{extensions}` |
| `extension.log` | `{name, lines?}` | `{lines: [{at, from, text}]}` |
| `extension.start`, `extension.stop` | `{name}` | `{extension}` |
| `extension.call` | `{name, method, params}` | what the extension answers |

- `name` is 1 to 40 of `a-z 0-9 _ -`, starting with a letter or digit, and unique over all apps: another app's is `exists`.
- `version` is 1 to 64 of `a-z A-Z 0-9 . + - _`.
- `command` is at most 500 characters. Its first part is looked for in `PATH`, or in the folder when it has a `/`.
- An extension's grants are part of its app's, never `extension` or `remote`.
- The folder is at most 256 MB and 50000 files, without links that lead out of it. Installing again replaces it, whatever its version. With `ifChanged: true` nobody is asked and nothing happens when the files are those that are installed: the answer is the extension as it is, `stopped` or `failed` ones too.
- An extension: `{name, version, app, state: "stopped" \| "starting" \| "running" \| "failed", error, lastError, grants, data, startsAtLogin}`. `data` is its folder `DAEPILOT_DATA`. `error` is why it doesn't run now, or that it doesn't answer. `lastError`: `{at, message}`, why it ended last, or didn't start, or null; it stays when it runs again, until the daemon ends. `startsAtLogin`: it has `autostart`, the user agreed to the start at login, and that is on.
- `extension.log`: the last 200 lines, or `lines` of them, at most 10000, the oldest first. `from` is `stdout`, `stderr` or `daepilot`, which says when it was started, stopped and ended, and why. The log goes on over updates and restarts, and goes with the extension. The extension's token is left out of it and of the errors. A line of more than 8 KB is cut in several.
- `install` copies the folder and asks the person at the computer, naming the command and its grants, and with `autostart` that it starts when they log in, and the daemon with it. One at a time per app: a second one meanwhile is `exists`. After three noes an app isn't asked about for 5 minutes: `consent_denied`. It belongs to the app that installed it; only that app and the command line see it.
- It is started in its folder with `DAEPILOT_URL`, `DAEPILOT_EXTENSION`, `DAEPILOT_TOKEN` (new at every start) and `DAEPILOT_DATA`, and says `hello` with them within 30 s. It has its own tasks and processes, as an app named `ext:<name>`.
- `DAEPILOT_DATA` is a folder of its own for what it wants to find again. It stays over updates and goes when the extension is removed. The folder the extension runs in doesn't: an update is a new one.
- Before the daemon ends an extension it asks it `extension.stopping {ms}`: `stop`, `remove`, another version, the daemon itself stopping, for a newer one too. The extension answers when it is done, and is ended then, or after `ms` (3000). An error is an answer too. It isn't asked when its app was removed or lost a grant that the extension has, or when it doesn't answer pings.
- `autostart`: it starts with the daemon, and when it is installed; and the daemon starts when the user logs in, so it runs after a restart of the computer before any app is opened. One installed by an earlier daemon does that from its next `install` on. When a newer daemon takes over, those that ran go on there and the others don't start, whatever `autostart` says.
- `extension.stop` lasts until `extension.start`: over a restart of the daemon, and another version doesn't start either.
- One that ends by itself is started again after 1, 2, 4… up to 60 s. After 5 ends within 5 minutes it is `failed`.
- An update that is `failed` before it has run for a minute is taken back, if the version before it had said `hello` once: that one is put in its place and started, and `lastError` says why. What the new one wrote to `DAEPILOT_DATA` stays. `ifChanged` with the files that failed does nothing then either.
- One whose last connection is gone has 30 s to say `hello` again.
- `extension.call`: the daemon asks the extension `extension.invoke {app, method, params}`, and it answers within 60 s. One that isn't ready for calls yet lets them wait: the SDK does until `onCall` is set, for 55 s, then its answer is `timeout`. While it is `starting`, or replaced by another version, the call waits, up to 60 s, then it is `timeout`. When it is `stopped` or `failed` the call is `unsupported`, and the message says why it doesn't run. `interrupted`: it ended before it answered, and may have done some of it.
- An extension answers the pings of its WebSocket, as every client does; that is all it takes to count as alive. One that left three unanswered (90 s) stays `running`, with an `error` that says so, until it is heard again: it may only be busy. After twenty (10 minutes) it is ended and started again. Work that keeps it from answering for longer belongs in a process or thread of its own.
- `extension.changed {extension}` goes to the owning app's connections that hold `extension`, when the state, the error or the version is another one. Nothing is sent when one is removed.
- It sends `extension.emit {event, params}`; the owning app gets `extension.event {name, event, params}`. An extension that emits faster than the app reads waits for its answers.

## Devices: `remote`

Off until an app turns it on.

| Method | Params | Result |
|---|---|---|
| `remote.enable` | `{port?, lan?, relay?, relayToken?}` | `{remote}` |
| `remote.disable` | `{}` | `{remote}` |
| `remote.status` | `{}` | `{remote}` |
| `remote.invite` | `{grants}` | `{code, expiresAt, urls, key, link}` |
| `device.list` | `{}` | `{devices: [{id, app, name, grants, pairedAt, seenAt, connected}]}` |
| `device.remove` | `{id}` | `{}` |

- `remote`: `{enabled, urls, key, lan, relay}`. `key`: the daemon's public key, base64url. `relay`: `{url, connected}` or null. The relay's token is never told.
- `relay` is `wss://<name>[:<port>]`, without a path (`ws://` only to 127.0.0.1, for tests); `relayToken` is 1 to 200 characters. An option left out stays as it is; `lan: false` and `relay: null` take a way in away, and `remote.disable` forgets both.
- Three ways in, any of them together: the computer's Tailscale addresses (100.64.0.0/10, fd7a:115c:a1e0::/48), always; with `lan`, its addresses in private networks, but not those of VPNs, virtual machines and containers; with `relay`, a relay server. With none of them there: `unsupported`. Over SSH, forward the local port instead; that needs nothing here.
- `urls`, best first: `ws://<tailscale>:<port>/v1/sealed`, `ws://<private>:<port>/v1/sealed`, `wss://<relay>/v1/to/<host>`. All of them are for sealed connections: outside the tailnet somebody else may have a 100.64.0.0/10 address. Tailscale's addresses, which encrypt by themselves, take the plain `/v1` too, but not from a web page. The relay is among them whether it's connected or not.
- A device keeps up with them: the result of its `hello` has `urls`, and while it's connected it gets `remote.changed {urls}` when they change. It isn't sent when there are none, and an empty `urls` in `hello` says nothing either: a device keeps those it has. A device that can't reach any of them pairs again.
- Turning it on asks the person at the computer once, naming the ways in and what a yes means: the app can connect devices from then on without another question, a device can do what the app may do, and it is on for all apps. Asking again meanwhile is `exists`. After a no, `remote.enable` of the same app is `consent_denied` for 5 minutes without a question. It stays on, on the same port, when the daemon starts again, and the daemon then starts with the computer. Without `port` the daemon picks one. On already with other options: it asks again, naming the ways that go away too, and the new ones take the place of the old. When that takes a way in away or changes the port, the codes are gone and every device's connection is closed, after `remote.changed`. With `relay` the answer waits up to 5 s for the relay, so `connected` says whether it can be reached; the way in is there as soon as it can.
- Off, it turns starting with the computer off again only if the user hadn't turned that on, and no extension needs it.
- It is on or off for all apps. Turning it off closes every device's connection with 4001; they stay paired. A device that isn't connected then finds out nothing: to it the computer is just not there.
- A code is 16 random bytes, base64url. It works once and for 5 minutes, and wrong tries don't change that. An app has one at a time. A refused `device.pair` takes a second. Without an address to connect to, `invite` is `unsupported`.
- `link` holds all a device needs, for a QR code: `daepilot://pair#` and the base64url of `{"v":1,"code","key","urls"}`.
- A device acts for the app that invited it, with a part of that app's grants. It never gets `extension` or `remote`. Removing it closes its connections with 4002 and ends its access. One that isn't connected then gets `unauthorized` at its next `hello`, if there still is a way in. It doesn't undo what the device did: with `process` it could start any program, which may have left something behind.
- A device or the key fell into other hands: `daepilot remote reset`, at the computer, turns remote access off, removes all devices and makes a new key. It is no method: the command has the daemon remove the devices, stops it, which ends what it runs, and starts it again.
- Over the network only `hello` with a device token and `device.pair` are answered before `hello`.

### Sealed connections

`/v1/sealed`, and everything through a relay. Noise, `Noise_NK_25519_ChaChaPoly_SHA256`, prologue `daepilot-sealed-v1`. The client starts it and knows the daemon's `key` from the invite, so nobody in between can read, change or answer for the daemon.

- Binary WebSocket messages only. The first from each side is its handshake message, with an empty payload. Each later one is one Noise transport message, at most 65535 bytes, so at most 65518 bytes of a message are in one part. They are cut anywhere, inside a character too.
- Its plaintext starts with one byte: 0 = a part, more follows; 1 = the last part; 2 = nothing, only a sign of life; 3 = the daemon hangs up, then the close code in two bytes, the high one first. The parts together are one JSON-RPC message in UTF-8, with the same limits as a text frame.
- Both sides send a sign of life after 30 s without sending anything else. It may come between the parts of a message. Who hears nothing for 90 s hangs up. A WebSocket's own ping is answered, but isn't a sign of life: who is in between can send one.
- The code of the WebSocket's own close frame is anybody's. The daemon always sends 1000 there, and a device takes a relay's codes as something to show, nothing more.
- Whatever doesn't fit (a text frame, a message that doesn't open, another first byte) ends the connection.
- An `Origin` header is fine here: a web page has nothing without the key, and a code or a token.

### Relay

`daepilot-relay`, a small server anyone can run. It joins two connections that both come to it, and sees sealed bytes, addresses and times, never content. It keeps nothing.

- `host`: the base64url of the SHA-256 of the daemon's public key.
- `GET /v1/host`: the daemon's line to the relay. The daemon sends the text `{"v":1,"key","token"?,"moved"?}`. The relay starts a Noise handshake with that key, the same pattern, prologue `daepilot-relay-v1`; the daemon's answer shows that it holds the key. Then text frames from the relay: `{"ready":true}`, and `{"open":"<id>"}` for each device. A later line for the same key takes the place of the earlier one; devices that are connected stay. With `moved: true` they don't: the daemon calls from another address than before, so its ends of those connections are dead, and the relay closes them with 1001. The relay pings the line every 30 s; who hears nothing for 90 s hangs up.
- `GET /v1/accept/<id>`: the daemon's end of one device's connection. `id` is 1 to 64 of `A-Z a-z 0-9 _ -` and works once, for 10 s; else it is closed with 4404.
- `GET /v1/to/<host>`: a device. Binary messages go through unchanged, both ways. No such daemon there: closed with 4404. The daemon didn't take it: 4408. Too many, for this daemon or from this address: 4429. An address with too many connections is hung up on before the handshake, or closed with 4429 when a proxy is in front.
- `token`: a relay may be set up to take only daemons that know its token. Others are closed with 4401.
- A closed end closes the other, with the same code. A device that sends and gets nothing for 120 s is hung up on.
- The daemon dials again after 1, 2, 4… up to 60 s, and at once when the computer woke up or is in a network again.
- Who knows `host`, as every device does, can ask whether that daemon is connected to the relay. A relay's limits per address hold for one IPv4 address or one IPv6 /56; who has many addresses gets around them.
