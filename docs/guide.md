# Guide

How to use the user's own coding agent from a TypeScript app. For an app in Rust there is [a guide of its own](rust.md).

**Not published yet.** `@daepilot/sdk` is not on npm, and there is no release of the daemon. Until then you build both from this repository, as below. Names and behaviour may still change.

## What it is

The user has a coding agent for the command line installed and is logged in to it. A small daemon on their computer runs it for your app. Your app talks to the daemon through the SDK; it never starts the agent and never sees its login.

What that means for your app:

- Your app needs no API key. Its tasks count towards the user's own plan and its limits.
- The terms of that plan are between the user and whoever sells it. Read them for what your app does.
- The daemon runs the agent's own program, unchanged, and never reads its login.
- A user without an agent, or not logged in, can't use this part of your app. Say so, and keep the rest working.
- Answers differ between agents and models, and from one time to the next.

## From an empty folder

You need Node 22.18 or newer, and Rust to build the daemon. In a clone of this repository:

```sh
cargo build
npm --prefix sdk install
npm --prefix sdk run build
```

Then in an empty folder, with the path of your clone:

```sh
npm init -y
npm pkg set type=module
npm install ../daepilot/sdk zod
```

Tell the SDK where the daemon's program is: set `DAEPILOT_BIN` to `target/debug/daepilot` in the clone, as a full path (`daepilot.exe` on Windows). This is `main.ts`:

```ts hello
import { connect } from "@daepilot/sdk";

const daepilot = await connect({ app: "my-app", name: "My App" });
const task = await daepilot.run("Name three rivers in Europe.");
console.log(await task.result());
await daepilot.close();
```

```sh
node main.ts
```

`connect` starts the daemon if none runs. The first time, the daemon asks the user in a dialog of the system, outside your app:

> “My App” asks:
>
> Allow it to give tasks to your coding agent?

Below that is the path of the program that asks. With `node main.ts` that is Node itself.

- After a yes your app isn't asked for again, until it wants more or its program is another file.
- After a no, `connect` fails with `consent_denied`. Don't try again by yourself: offer a button.
- `app` is your app's id. Its tasks belong to that id, so keep it.
- An open connection keeps a Node program running. `close()` ends it; tasks go on without it.

## Text while it is written

```ts stream part
const task = await daepilot.run("Explain in one paragraph why the sky is blue.");
task.onText((text) => show(text));
const answer = await task.result();
```

`text` is always all of it so far, so showing it is all there is to do. An agent that uses a tool writes something before and starts its answer over after; then `text` is the new one. In a terminal, where nothing can be taken back, print the second argument: what was added since the last time.

Some agents can't stream. Their text comes at once, at the end.

## Data instead of text

Give a schema, and the result is data that matches it. [zod](https://zod.dev) 4.2 or newer works as it is, and so does any library with [Standard JSON Schema](https://standardschema.dev):

```ts schema part
import { z } from "zod";

const City = z.object({ name: z.string(), population: z.number() });
const task = await daepilot.run("Name the three largest cities of Spain.", { schema: z.object({ cities: z.array(City) }) });
const { cities } = await task.result();
for (const { name, population } of cities) console.log(`${name}: ${population}`);
```

A plain JSON Schema works too; give the type yourself, as in `run<Cities>(…)`. When the answer doesn't match, the agent is asked once more, then the task fails with `bad_answer`. The schema is about form: whether the numbers are right it can't tell.

## A conversation

`continue` goes on from an earlier task. The agent knows what was said:

```ts continue part
const first = await daepilot.run("Suggest a name for a small bakery.");
console.log(await first.result());
const second = await daepilot.run("Shorter, please.", { continue: first.id });
console.log(await second.result());
```

The earlier task must be done. You can go on from the same one twice, for two different ways. Without `continue`, a task knows nothing of the others.

`system` sets what holds for the whole conversation, such as the tone.

## Let the user choose the agent

Without `agent`, daepilot takes an installed one that can be held to all its limits. `daepilot.agents()` lists what is there, for a choice in your settings:

```ts choose part
const agents = (await daepilot.agents()).filter((a) => a.installed && a.answers.hold !== "no");
show(agents.map(({ name, answers }) => (answers.why ? `${name} (${answers.why})` : name)));

const chosen = agents[0];
if (chosen) {
  const task = await daepilot.run("Name three rivers in Europe.", { agent: chosen.id, loose: true });
  console.log(await task.result());
}
```

- `answers` is for tasks without a folder, `folder` for those with one. An agent may do the one and not the other.
- `hold` says how far the agent can be held to what this guide promises. `strict`: to all of it. `loose`: not to all, and `why` says what it may do. `no`: it can't do such a task.
- A `loose` agent runs only with `loose: true`, and after the user agreed in a dialog of the system. They are asked once for your app and that agent, at the computer, also when a phone gives the task: `run` waits for the answer. Your app isn't told that the question is up, so on a phone, say that it may be, if `run` takes more than a moment. For a `strict` one `loose: true` changes nothing.
- `loggedIn` is `null` when that can't be told without running the agent.
- `model` is passed on as it is. Its names are the agent's own.

## Work in a folder

Without a folder the agent only answers: it has no files, no commands and no tools. With one it can read there, and asks before it changes a file or runs a command. This needs the `folder` grant:

```ts folder
import { createInterface } from "node:readline/promises";
import { connect } from "@daepilot/sdk";

const daepilot = await connect({ app: "my-app", name: "My App", grants: ["run", "folder", "process"] });
const terminal = createInterface({ input: process.stdin, output: process.stdout });

// An agent may ask several things at once. A terminal can only show one.
let last = Promise.resolve();
daepilot.approvals.onRequested(({ id, tool, input }) => {
  last = last.then(async () => {
    const said = await terminal.question(`${tool} ${JSON.stringify(input, null, 2)}\nAllow it? (y/n) `);
    daepilot.approvals.answer(id, said === "y" ? "allow" : "deny");
  });
});

const task = await daepilot.run("Write a short README.md for this project.", { folder: "." });
console.log(await task.result());
terminal.close();
await daepilot.close();
```

Who answers depends on the grants:

- With `run` and `folder` only, the daemon asks the user in its own dialog. You write nothing for it.
- With `process` too, your app asks, in its own window, and answers for the user. `process` lets an app run any program, and the user is told so. Ask for it only if you need it.

In a window, show all that wait. This is right at the start, after each change, and after a lost connection:

```ts waiting part
daepilot.approvals.onWaiting((waiting) => {
  show(waiting.map(({ id, tool, input, answeredBy }) => ({ id, tool, input, buttons: answeredBy === "app" })));
});
```

`answeredBy` is `dialog` when the daemon asks the user itself. Show such a prompt without buttons, as one that waits for the computer: an answer from your app is `forbidden`.

Show all of `input`: it is what the user agrees to. `always` instead of `allow` holds for the same tool in the same conversation. After a no the agent goes on without it, and usually says so.

## When something fails

Everything that fails is a `DaepilotError` with a `kind`. Decide by `kind`, not by the message. `connect` and `run` fail when a task can't begin; `result` fails with what went wrong in it. These are the ones a user can do something about:

```ts errors part
import { DaepilotError } from "@daepilot/sdk";

/** What to tell the user. undefined: nothing. */
function explain(error: unknown): string | undefined {
  if (!(error instanceof DaepilotError)) throw error;
  switch (error.kind) {
    case "consent_denied":
      return "You didn't allow this. You can try again and choose Yes.";
    case "agent_missing":
      return "No coding agent was found on this computer. Install one, log in to it, and try again.";
    case "agent_login":
      return "Your coding agent isn't logged in. Open it in a terminal, log in, and try again.";
    case "agent_limit":
      return `Your coding agent's limit is reached. It says: ${error.message}`;
    case "agent_failed":
      return `Your coding agent stopped with an error: ${error.message}`;
    case "bad_answer":
      return "The answer couldn't be used. Try again.";
    case "interrupted":
      return "The work was interrupted, maybe because the computer was turned off. Start it again.";
    case "daemon_missing":
    case "timeout":
    case "draining":
      return "daepilot can't be reached right now. Try again in a minute.";
    case "disconnected":
      return "The connection was lost. Look whether it was done before you start it again.";
    case "cancelled":
    case "closed":
      return undefined;
    default:
      throw error;
  }
}
```

What is left is for you, not for the user:

| `kind` | Usually |
|---|---|
| `invalid` | a parameter is wrong; the message says which |
| `forbidden` | a grant is missing in `connect` |
| `not_found`, `exists` | no task or process of that name, or one that still runs |
| `unsupported` | this agent, or this computer, can't do that |
| `unauthorized` | on a phone: it is no longer paired |
| `unknown_method`, `internal` | a bug, or a daemon older than the SDK |

After `agent_limit`, wait or let the user choose: the same task again at once fails again.

## Tasks that outlive the app

A task goes on when your app is closed. Keep its id, and ask for it when the app is back:

```ts later
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { connect } from "@daepilot/sdk";

const file = "task.txt";
const daepilot = await connect({ app: "my-app", name: "My App" });
const task = existsSync(file)
  ? daepilot.task(readFileSync(file, "utf8"))
  : await daepilot.run("Write a long story about a lighthouse.");
writeFileSync(file, task.id);
try {
  console.log(await task.result());
} finally {
  rmSync(file);
  await daepilot.close();
}
```

- Stop it with Ctrl+C while it waits, start it again, and it waits for the same task.
- A task with a schema needs it here too: `daepilot.task(id, { schema })`.
- `daepilot.tasks()` lists your app's tasks, newest first, with their text or error. Answers are kept for 30 days, at most 200 of them.
- A few tasks run at a time, over all apps. The rest wait as `queued`.
- `task.cancel()` ends one.
- A task doesn't outlive the computer, or the daemon: it is then `failed`, with `interrupted`.

When the daemon restarts or was updated, the connection comes back by itself. What you ask meanwhile waits, up to a minute. When the user stopped the daemon, your app doesn't start it again by itself: what waits fails after a few seconds with `disconnected`, and the daemon starts when your app asks for something new, such as a task or a process. `daepilot.onState` tells you, if you want to show it. After the state `ended` it doesn't come back: call `connect` again when the user wants something.

## Processes and terminals

With the `process` grant the daemon runs programs for your app. With `keep` they stay when the app is closed, and it finds them again by name:

```ts process part
import { DaepilotError, type Process } from "@daepilot/sdk";

async function devServer(): Promise<Process> {
  const command = ["node", "server.js"];
  try {
    return await daepilot.process.start({ name: "dev-server", command, folder: ".", baseEnv: process.env, keep: true });
  } catch (error) {
    // It still runs, from before.
    if (error instanceof DaepilotError && error.kind === "exists") return daepilot.process.open("dev-server");
    throw error;
  }
}

const server = await devServer();
server.onText((text) => process.stdout.write(text));
console.log(`It ended with ${await server.ended()}.`);
```

- `open` gives the output from before too, as far as it is kept: the last 8 MB of each stream, 1 MB of a terminal.
- A slow reader, such as a phone on a bad network, doesn't slow a process down while another one reads faster. If it falls too far behind it misses some: `at` in `onOutput` jumps.
- One that ended can be opened for 10 minutes more, to read its output. With `keep` it's 3 days, after 10 minutes only the last 1 MB of it, and as long as the daemon runs. `start` with its name takes its place.
- `baseEnv: process.env` gives it your app's environment. Without it, it has the user's, as a new terminal does; what your app adds goes in `env`.
- Without `keep` it ends soon after your app is gone.
- `stop()` asks it to end, as Ctrl+C does, and kills what is left after 5 seconds. `kill()` ends it at once. Both take everything it started along; `kill()` on one that has ended takes what it left behind.
- `onExit` says why it ended as well as its code: `exited`, `stopped`, `killed`, or `daemon` when the daemon was stopped. Only `exited` with a code other than 0 is a failure of the program.
- `daepilot.process.onChange` tells every window of your app when a process starts, changes size or ends, whichever window did it.
- To run a line as it's typed in a shell, give it to the shell as one argument: `["sh", "-c", line]`, or `["cmd.exe", "/d", "/c", line]` on Windows. Quotes in it stay as they are.

With `terminal` it runs in a terminal, for a shell or anything that draws. `onOutput` gives the bytes, for a terminal emulator such as xterm.js:

```ts terminal part
const shell = await daepilot.process.start({
  name: "shell",
  command: [process.platform === "win32" ? "cmd.exe" : "sh"],
  terminal: { cols: 80, rows: 24 },
});
shell.onOutput((bytes) => screen.write(bytes));
await shell.write("exit\r");
await shell.ended();
```

Call `shell.resize(cols, rows)` when the window changes. Output from before was written for the size of its time: `onOutput` says it with each piece (`size`), so set the emulator to it before you write the piece, and to the size of your window at the end.

## An extension: your code while the app is closed

An extension is a program of yours that the daemon starts, and starts again when it ends. With `autostart` that begins when the user logs in, before any app is opened. It has the same SDK. This one is `digest.ts`:

```ts extension
import { extension } from "@daepilot/sdk";

const daepilot = await extension();

daepilot.onCall(async (method, params) => {
  if (method !== "digest") throw new Error(`there is no ${method}`);
  const task = await daepilot.run(`Summarize this in one sentence:\n${params.text}`);
  const summary = await task.result();
  await daepilot.emit("digested", { summary });
  return { summary };
});
```

The daemon copies its folder, so it needs everything in there. Bundle it into one file:

```sh
npx esbuild digest.ts --bundle --platform=node --format=esm --outfile=extension/main.mjs
```

Beside that file, `extension/daepilot.json`:

```json manifest
{ "name": "my-app-digest", "version": "1.0.0", "command": ["node", "main.mjs"], "autostart": true, "grants": ["run"] }
```

`node` must be on the user's computer. If you can't count on that, ship a program that needs nothing, and name it as `./program`.

Your app installs it, with the `extension` grant, whenever it starts. The user is asked, also whether it may start when they log in; with `ifChanged` only when a file is another one than those installed:

```ts install part
daepilot.extensions.onEvent((name, event, params) => console.log(name, event, params));
await daepilot.extensions.install("extension", { ifChanged: true });
const { summary } = await daepilot.extensions.call<{ summary: string }>("my-app-digest", "digest", { text: "…" });
console.log(summary);
```

- Its tasks are its own: the app doesn't see them in `tasks()`.
- What it sends with `emit` while your app isn't connected is lost. Let the event say only that there is something new, keep the rest in the extension, and `call` for it when your app starts.
- `call` waits while the extension starts. `unsupported`: it is stopped or failed, and the message says why. `interrupted`: it ended or was updated before it answered, and may have done some of it; ask again if that does no harm.
- `stop` lasts until `start`, over a restart and an update too. So `install` can answer `stopped`, without an error: after a `stop`, and without `autostart`. That the program in `command` isn't there shows only once it is started.
- `onChanged` tells your app when one runs, ends or fails. `startsAtLogin` in `list` is false when the daemon doesn't start at login, maybe because the user turned that off: the extension then waits until an app is opened.

### What it keeps

It runs in a copy of your folder, and an update is a new copy. What it wants to find again belongs in `data`, a folder that stays until the extension is removed:

```ts keep
import { existsSync, readFileSync, renameSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { extension } from "@daepilot/sdk";

const daepilot = await extension();
const file = join(daepilot.data, "notes.json");
const notes: string[] = existsSync(file) ? JSON.parse(readFileSync(file, "utf8")) : [];

function save() {
  // Renamed, so that the file is whole whenever the computer is turned off.
  writeFileSync(`${file}.new`, JSON.stringify(notes));
  renameSync(`${file}.new`, file);
}

daepilot.onStop(save);
daepilot.onCall((method, note) => {
  if (method === "add") notes.push(note);
  return notes;
});
```

`onStop` is called before it is stopped, updated or removed, and when the daemon stops. It has three seconds. After a crash, or when the computer is turned off, nothing calls it: save at once what must not be lost.

### Developing and debugging one

Bundle it and run this. With other code it is installed again, under the same version too, and the user, you, is asked:

```ts develop part
const { state, error } = await daepilot.extensions.install("extension", { ifChanged: true });
console.log(state, error ?? "");
for (const { at, from, text } of await daepilot.extensions.log("my-app-digest", { lines: 50 })) {
  console.log(new Date(at).toLocaleTimeString(), from, text);
}
```

The log has what the extension wrote with `console.log` and `console.error`, and when the daemon started it, why it ended and when it starts again. `lastError` in `list` says why it ended last, also when it runs again. The user has the same in the terminal, and it works when nothing runs:

```sh
daepilot extensions                      # what is installed, and how it is
daepilot extensions log my-app-digest    # stop and start work like this too
```

- After five ends in five minutes it is `failed`, until `start` or another version. If it is an update that didn't run for a minute, the version before it is put back: `version` is the old one again, and `lastError` says why. Installing the same files again with `ifChanged` does nothing then.
- To use a debugger, make the command `["node", "--inspect", "main.mjs"]` and open `chrome://inspect`. While it stands at a breakpoint it can't answer the daemon: after a minute and a half its `error` says so, and after ten minutes it is started again. `--inspect-brk` waits before the extension has said hello, which it has to within 30 seconds.
- In your app's tests, the test daemon below runs extensions too.

## The app on a phone

A phone, or a web page, can use the agent on the user's computer. It is paired with your app once, and may do what you give it, never more than the app itself. This is at the computer, with the `remote` grant:

```ts invite part
await daepilot.remote.enable({ relay: "wss://relay.example.com" });
const { link, expiresAt } = await daepilot.remote.invite(["run"]);
showQrCode(link, expiresAt);
```

`enable` opens the daemon to paired devices, for all apps, and the user is asked. After a no, they aren't asked again for five minutes. There are three ways in:

- Tailscale, if the user has it on both: nothing to set up. `enable()` alone is enough.
- `lan: true`: in the same network.
- `relay`: from anywhere, through a server. There is no public one: you [run `daepilot-relay` yourself](relay.md). It can't read what passes through.

And this is in the app on the phone:

```ts phone part
import { connectDevice, pair, type Pairing } from "@daepilot/sdk/device";

const stored = await load();
const pairing: Pairing = stored ? JSON.parse(stored) : await pair(link, { name: "Mina's phone" });
const device = connectDevice(pairing);
await save(JSON.stringify(pairing));
device.onPairing((changed) => save(JSON.stringify(changed)));
device.onState((state, why) => show(state, why?.kind));

const task = await device.run("What is the capital of Peru?");
task.onText((text) => show(text));
```

- An invite works once, for five minutes.
- The pairing holds a secret. In React Native keep it in the Keychain or Keystore. In a browser every script of the page can read it.
- `onPairing` is important: when the computer's addresses change, only the new pairing finds it.
- `device` has what the app at the computer has, except `extensions` and `remote`. Without the `process` grant it sees approvals but can't answer them.
- State `ended` with `unauthorized`: the user removed the device or your app, or reset remote access. Pair again.
- State `connecting` with a reason: `why.message` says when the user stopped daepilot or turned remote access off. The phone comes back by itself when it is on again.
- Only a phone that is connected at that moment is told. To any other the computer is just not there, whether it is off, asleep, reset or without your app. So when `connecting` stays, offer to pair again.
- Removing a device ends its access. It doesn't undo what it did: with the `process` grant it could start any program. After a lost phone, `daepilot remote reset` on the computer removes all devices and makes a new key.
- Call `device.resume()` when the app comes back to the foreground.
- React Native: import `react-native-get-random-values` before the SDK. We ran the SDK in React Native's JavaScript engine, not yet in an app on a phone.
- A page from `https://` can only use a relay: browsers don't let it open `ws://` addresses.

[examples/phone](../examples/phone) is all of this in one page.

## What the user sees of it

All apps share the user's agents, and what these cost. The dashboard is a page in the user's browser with every app that uses daepilot, what runs, how much each had the agents work, and the paired devices. The user can stop and remove them there. Put a button for it in your settings:

```ts dashboard part
await daepilot.openDashboard();
```

It shows no prompts and no answers, and the time only of `run`, not of what your app does with `process`.

The same is in the terminal, with the program in `~/.daepilot/bin`:

```sh
daepilot status            # what runs, for which app; --watch keeps it up to date
daepilot tasks             # tasks stop <id>
daepilot usage             # by app and agent: 24 hours, 7 days, 30 days
daepilot apps              # apps remove <id>
daepilot extensions        # extensions stop <name>, start <name>, log <name>
daepilot devices           # devices remove <id>, remote off
daepilot open              # the dashboard
```

`status`, `tasks`, `usage`, `apps`, `extensions` and its `log`, and `devices` take `--json`. On a computer you reach over SSH, `daepilot open --url` prints the address: forward its port (`ssh -L <port>:127.0.0.1:<port> …`) and open it within a minute.

## Tests for your app

`@daepilot/sdk/testing` starts the real daemon in a temporary folder, with an agent that you write and without anybody who is asked. No login, no plan and nothing of your own daemon is touched:

```ts testing
import assert from "node:assert/strict";
import { test } from "node:test";
import { connect } from "@daepilot/sdk";
import { startTestDaemon } from "@daepilot/sdk/testing";

test("the user allows a change", async () => {
  const daemon = await startTestDaemon({
    async agent({ prompt, say, use }) {
      say(`I was asked: ${prompt}`);
      const yes = await use("Write", { file_path: "README.md", content: "# Hello" });
      return yes ? "Written." : "Not written.";
    },
  });
  try {
    const daepilot = await connect({ app: "my-app", name: "My App", grants: ["run", "folder", "process"] });
    assert.match(daemon.asked[0]!, /My App/);
    daepilot.approvals.onRequested(({ id }) => daepilot.approvals.answer(id, "allow"));
    const task = await daepilot.run("Write a README.", { folder: daemon.folder });
    assert.equal(await task.result(), "Written.");
    await daepilot.close();
  } finally {
    await daemon.close();
  }
});
```

- From `startTestDaemon` on, `connect` finds this daemon and no other, also in programs that the test starts. After `close` it finds none.
- `agent` returns a text, or data for a schema. To see how your app takes a failure, throw one: `throw new DaepilotError("agent_limit", "resets at 3 pm")`.
- `daemon.consent = "deny"` is a user who says no. `daemon.asked` holds what they were asked.
- `daemon.folder` is an empty folder for tasks to work in.
- `daemon.stop()`, `daemon.stop({ crash: true })` and `daemon.start()` show what your app does when the daemon goes away.
- The program is the one `connect` would start; `startTestDaemon({ program })` takes another.

## Shipping it

The SDK brings the daemon's program with it, in a package for each system that npm picks by itself. `connect` puts it into `~/.daepilot/bin` and starts it. All apps of the user share one daemon: a newer one takes the place of an older one as soon as nothing runs in that, and your app works with the older one until then. For an app that runs from `node_modules` there is nothing to do.

These packages aren't on npm yet, so for now the program is the one you built, as above. `scripts/npm.mjs` makes them from programs you built. While `DAEPILOT_BIN` is set, nothing is installed and `program` isn't looked at.

- **Bundled into one file**: the bundler finds the SDK but not the program. Ship `bin/daepilot` (`daepilot.exe` on Windows) from `@daepilot/bin-<platform>-<arch>` beside your app and give `connect` its full path as `program`. The SDK is an ES module for Node; tell the bundler so (`--platform=node` in esbuild).
- **Electron**: use the SDK in the main process only. The daemon refuses web pages, and a renderer is one. A program can't be run from inside `app.asar`, so unpack it (`asarUnpack` in electron-builder) and give its path. This was tried with the same folders, not yet in a packed Electron app:

```ts electron
import { join } from "node:path";
import { app, ipcMain } from "electron";
import { connect, type Daepilot } from "@daepilot/sdk";

const file = process.platform === "win32" ? "daepilot.exe" : "daepilot";
const packed = `app.asar.unpacked/node_modules/@daepilot/bin-${process.platform}-${process.arch}/bin/${file}`;
const program = app.isPackaged ? join(process.resourcesPath, packed) : undefined;

let connection: Daepilot | undefined;

async function connected(): Promise<Daepilot> {
  if (!connection || connection.state === "ended") {
    connection = await connect({ app: "my-app", name: "My App", program });
  }
  return connection;
}

ipcMain.handle("ask", async (_event, prompt: string) => {
  try {
    const daepilot = await connected();
    const task = await daepilot.run(prompt);
    return { answer: await task.result() };
  } catch (error) {
    // Thrown, only its text would reach the window, not its `kind`.
    return { problem: explain(error) };
  }
});
```

- Connect when the user first uses the feature, not when the app starts: the question then comes when it makes sense.
- The daemon knows your app by its program. When an update puts that in another folder, the user is asked again.
- The user can see and remove your app with `daepilot apps`.

The messages below the SDK are in [protocol.md](protocol.md).
