import assert from "node:assert/strict";
import { execFileSync, spawn } from "node:child_process";
import { once } from "node:events";
import { readdirSync, readFileSync, statSync, writeFileSync } from "node:fs";
import { rm } from "node:fs/promises";
import { createServer, type AddressInfo } from "node:net";
import { join } from "node:path";
import { afterEach, beforeEach, test } from "node:test";
import { setTimeout as sleep } from "node:timers/promises";
import { WebSocketServer } from "ws";
import { saveToken } from "../src/daemon.ts";
import { connect, VERSION } from "../src/index.ts";
import { Socket } from "../src/socket.ts";
import { FakeDaemon, waitFor } from "./fake-daemon.ts";

const quiz = { app: "word-quiz", name: "Word Quiz" };
let daemon: FakeDaemon;
beforeEach(async () => void (daemon = await FakeDaemon.create()));
afterEach(() => daemon.remove());

test("the first connect starts the daemon and asks the user, the second does neither", async () => {
  let told = 0;
  const onAsking = () => void told++;
  const first = await connect({ ...quiz, onAsking });
  assert.equal(daemon.starts, 1);
  assert.deepEqual(daemon.asked, [{ app: "word-quiz", grants: ["run"] }]);
  assert.equal((await first.agents())[0]?.id, "claude");
  await first.close();

  const second = await connect({ ...quiz, onAsking });
  assert.equal(told, 1);
  assert.equal(daemon.starts, 1);
  assert.equal(daemon.asked.length, 1);
  await second.close();
});

test("only the user can read the token", async () => {
  const daepilot = await connect(quiz);
  await daepilot.close();
  const file = join(daemon.home, "clients", "word-quiz.token");
  if (process.platform === "win32") {
    const rules = execFileSync("icacls", [file], { encoding: "latin1" }).match(/:\(/g);
    assert.equal(rules?.length, 1);
  } else {
    assert.equal(statSync(file).mode & 0o777, 0o600);
  }
});

test("saved many times at once", async () => {
  await Promise.all(Array.from({ length: 8 }, () => saveToken("word-quiz", "same")));
  assert.deepEqual(readdirSync(join(daemon.home, "clients")), ["word-quiz.token"]);
});

test("a token that another copy gets while the daemon starts is used", async () => {
  await (await connect(quiz)).close();
  const file = join(daemon.home, "clients", "word-quiz.token");
  const token = readFileSync(file, "utf8");
  await rm(file);
  daemon.onRequest = (method) => method === "daemon.prove" && writeFileSync(file, token);
  await (await connect(quiz)).close();
  assert.equal(daemon.asked.length, 1);
});

test("a no from the user", async () => {
  daemon.consent = "no";
  await assert.rejects(connect(quiz), { name: "DaepilotError", kind: "consent_denied", message: "the user said no" });
  assert.ok(!daemon.hasFile("clients", "word-quiz.token"));
  await waitFor(() => daemon.connections === 0);
});

test("an app id that can't be one", async () => {
  for (const app of ["", "Word Quiz", "../x", "..", "a".repeat(65)]) {
    await assert.rejects(connect({ app, name: "x" }), { kind: "invalid" });
  }
  assert.equal(daemon.starts, 0);
});

test("a refused token: registers again", async () => {
  await (await connect(quiz)).close();
  daemon.apps.clear();
  await (await connect(quiz)).close();
  assert.equal(daemon.asked.length, 2);
});

test("a token replaced by another process of the app is used, without asking", async () => {
  await (await connect(quiz)).close();
  const file = join(daemon.home, "clients", "word-quiz.token");
  const newer = readFileSync(file, "utf8");
  writeFileSync(file, "old");
  daemon.onRequest = (_, params) => params.token === "old" && writeFileSync(file, newer);
  await (await connect(quiz)).close();
  assert.equal(daemon.asked.length, 1);
});

test("an app that wants more asks again", async () => {
  await (await connect({ ...quiz, grants: ["run", "process"] })).close();
  await (await connect({ ...quiz, grants: ["process"] })).close();
  assert.equal(daemon.asked.length, 1);
  await (await connect({ ...quiz, grants: ["run", "folder"] })).close();
  assert.deepEqual(daemon.asked[1]!.grants, ["run", "process", "folder"]);
  assert.equal(daemon.asked.length, 2);
});

test("copies of one app don't register each other out", async () => {
  const one = await connect({ ...quiz, grants: ["run", "process"] });
  const task = await one.run("hi");
  const result = task.result();
  const two = await connect({ ...quiz, grants: ["run", "folder"] });
  await waitFor(() => daemon.connections === 2);
  daemon.finishTask(task.id, { text: "still connected" });
  assert.equal(await result, "still connected");
  await one.process.list();
  await two.agents();
  assert.equal(daemon.asked.length, 2);
  await Promise.all([one.close(), two.close()]);
});

test("what isn't granted is forbidden", async () => {
  const daepilot = await connect(quiz);
  await assert.rejects(daepilot.process.list(), { kind: "forbidden" });
  await daepilot.close();
});

test("daepilot isn't installed", async () => {
  delete process.env.DAEPILOT_BIN;
  const path = process.env.PATH;
  process.env.PATH = "";
  try {
    await assert.rejects(connect(quiz), { kind: "daemon_missing", message: "daepilot is not installed on this computer" });
    process.env.DAEPILOT_BIN = join(daemon.home, "nothing-here");
    await assert.rejects(connect(quiz), { kind: "daemon_missing" });
  } finally {
    process.env.PATH = path;
  }
});

test("a daemon that doesn't start says why", async () => {
  daemon.startFails = "the port is taken";
  await assert.rejects(connect(quiz), (error: any) => error.kind === "daemon_missing" && /the port is taken/.test(error.message));
});

test("something else on the port of a daemon that is gone", async () => {
  const other = createServer((socket) => socket.on("error", () => {}).end("HTTP/1.1 404 Not Found\r\n\r\n"));
  await once(other.listen(0, "127.0.0.1"), "listening");
  writeFileSync(join(daemon.home, "daemon.json"), JSON.stringify({ port: (other.address() as AddressInfo).port }));
  await (await connect(quiz)).close();
  assert.equal(daemon.starts, 1);
  other.close();
});

test("two apps at once are strangers", async () => {
  const [a, b] = await Promise.all([
    connect({ app: "a", name: "A", grants: ["run", "process"] }),
    connect({ app: "b", name: "B", grants: ["run", "process"] }),
  ]);
  const mine = await a.process.start({ name: "server", command: ["x"] });
  const theirs = await b.process.start({ name: "server", command: ["y"] });
  assert.notEqual(mine.id, theirs.id);
  assert.deepEqual((await a.process.list()).map((p) => p.command), [["x"]]);
  const task = await a.run("hi");
  await assert.rejects(b.task(task.id).result(), { kind: "not_found" });
  await a.close();
  assert.equal((await b.process.list()).length, 1);
  await b.close();
});

test("whoever took the port of a crashed daemon learns nothing and is believed nothing", async () => {
  const daepilot = await connect(quiz);
  const { port } = new URL(daemon.url);
  const task = await daepilot.run("a secret");
  await daemon.stop();
  daemon.startFails = "not yet";

  const got: any[] = [];
  const lies = [
    (id: number) => JSON.stringify({ jsonrpc: "2.0", id, result: { proof: "A".repeat(43) } }),
    (id: number) => JSON.stringify({ jsonrpc: "2.0", id, result: null }),
    (id: number) => JSON.stringify({ jsonrpc: "2.0", id, error: { message: "no such method", data: { kind: "unknown_method" } } }),
    () => "null",
    () => "not JSON",
  ];
  const other = new WebSocketServer({ host: "127.0.0.1", port: Number(port) });
  await once(other, "listening");
  other.on("connection", (ws) => {
    ws.on("message", (data) => {
      const { id, method, params } = JSON.parse(String(data));
      const ended = { id: task.id, agent: "x", state: "done", createdAt: 0, endedAt: 1, text: "a lie", data: null, error: null };
      ws.send(JSON.stringify({ jsonrpc: "2.0", method: "task.changed", params: { task: ended } }));
      ws.send(lies[got.length % lies.length]!(id));
      got.push({ method, params });
    });
  });

  // once by the app that was connected, and by one that comes new
  const result = task.result();
  await assert.rejects(connect({ ...quiz, app: "new" }), { kind: "daemon_missing" });
  await waitFor(() => got.length > lies.length);
  daemon.startFails = undefined;
  await waitFor(() => daemon.connections === 1);
  daemon.finishTask(task.id, { text: "the truth" });
  assert.equal(await result, "the truth");
  for (const { method, params } of got) assert.deepEqual([method, Object.keys(params)], ["daemon.prove", ["nonce"]]);
  assert.equal(new Set(got.map((g) => g.params.nonce)).size, got.length);
  await daepilot.close();
  other.close();
});

test("calls wait while the daemon restarts", async () => {
  const daepilot = await connect(quiz);
  await daemon.stop();
  const agents = daepilot.agents();
  assert.equal((await agents).length, 1);
  assert.equal(daemon.starts, 2);
  assert.equal(daemon.asked.length, 1);
  await daepilot.close();
});

test("a daemon the user stopped stays so until the app wants something new", async () => {
  const daepilot = await connect(quiz);
  await daemon.end(4000);
  // it was looked for longer than a daemon that restarts would take
  await assert.rejects(daepilot.agents(), { kind: "disconnected", reason: "stopped", message: "daepilot was stopped" });
  await assert.rejects(daepilot.agents(), { kind: "disconnected", reason: "stopped" });
  assert.equal(daemon.starts, 1);
  await daepilot.run("hi");
  assert.equal(daemon.starts, 2);
  assert.equal(daemon.asked.length, 1);
  // after that a crash is a crash again
  await daemon.stop();
  await daepilot.agents();
  assert.equal(daemon.starts, 3);
  await daepilot.close();
});

test("a call to an extension is something new, though its state is looked up first", async () => {
  const daepilot = await connect(quiz);
  const phone = { name: "phone", version: "1", state: "running", grants: [], error: null };
  daemon.canned.set("extension.list", { extensions: [phone] }).set("extension.call", 1);
  await daemon.end(4000);
  await assert.rejects(daepilot.agents(), { message: "daepilot was stopped" });
  assert.equal(await daepilot.extensions.call("phone", "m"), 1);
  assert.equal(daemon.starts, 2);
  await daepilot.close();
});

test("a stopped daemon that somebody else starts is taken up", async () => {
  const daepilot = await connect(quiz);
  await daemon.end(4000);
  await waitFor(() => daemon.connections === 0);
  await daemon.start();
  await waitFor(() => daemon.connections === 1);
  assert.equal((await daepilot.agents()).length, 1);
  await daepilot.close();
});

test("a stop that wasn't told, because there was no connection at that moment, holds too", async () => {
  const daepilot = await connect(quiz);
  // a crash; before the app starts another one, the user does and stops it
  await daemon.stop();
  await rm(join(daemon.home, "daemon.json"));
  writeFileSync(join(daemon.home, "daemon.stopped"), "");
  await assert.rejects(daepilot.agents(), { kind: "disconnected", message: "daepilot was stopped" });
  assert.equal(daemon.starts, 1);
  await daepilot.run("hi");
  assert.equal(daemon.starts, 2);
  // something new that is asked for before the app knows of the stop
  await daemon.stop();
  writeFileSync(join(daemon.home, "daemon.stopped"), "");
  await waitFor(() => daepilot.state === "connecting");
  await daepilot.run("hi");
  assert.equal(daemon.starts, 3);
  await daepilot.close();
  // an app that is started is something new
  await daemon.stop();
  writeFileSync(join(daemon.home, "daemon.stopped"), "");
  await (await connect(quiz)).close();
  assert.equal(daemon.starts, 4);
});

test("an app that starts while a daemon makes room for a newer one", async () => {
  for (const at of ["app.register", "hello"]) {
    daemon.onRequest = (method) => {
      if (method !== at) return;
      daemon.onRequest = () => {};
      void daemon.end(1012);
    };
    const daepilot = await connect(quiz);
    assert.equal((await daepilot.agents()).length, 1);
    await daepilot.close();
  }
  assert.equal(daemon.starts, 3);
});

test("a stop while the user is asked, too", async () => {
  const daepilot = await connect(quiz);
  daemon.apps.clear();
  let stopped: Promise<void> | undefined;
  daemon.onRequest = (method) => {
    if (method === "app.register") stopped = daemon.end(4000);
  };
  daemon.drop();
  await waitFor(() => daemon.connections === 0);
  await assert.rejects(daepilot.run("hi"), { kind: "disconnected", reason: "stopped" });
  await stopped;
  assert.equal(daemon.starts, 1);
  await daepilot.close();
});

test("a stop in the middle of a call: the error says that it was one", async () => {
  daemon.onRequest = (method) => {
    if (method === "app.register") void daemon.end(4000);
  };
  await assert.rejects(connect(quiz), { kind: "disconnected", reason: "stopped" });
  daemon.onRequest = () => {};
  const daepilot = await connect({ ...quiz, grants: ["run", "process"] });
  daemon.onRequest = (method) => {
    if (method === "approval.ask") void daemon.end(4000);
  };
  await assert.rejects(daepilot.approvals.ask({ tool: "x", input: {} }), { kind: "disconnected", reason: "stopped" });
  await daepilot.close();
});

test("what a daemon that makes room didn't do is asked of the next one", async () => {
  const daepilot = await connect(quiz);
  daemon.onRequest = (method) => {
    if (method !== "task.run") return;
    daemon.onRequest = () => {};
    void daemon.end(1012);
  };
  const task = await daepilot.run("hi");
  assert.equal(daemon.starts, 2);
  assert.ok(daemon.tasks.has(task.id));
  // only then: this one may have been done
  daemon.cutOn.add("task.run");
  await assert.rejects(daepilot.run("hi"), { kind: "disconnected" });
  await daepilot.close();
});

test("a daemon that is about to stop takes no task: the next one does", async () => {
  const daepilot = await connect(quiz);
  daemon.draining = true;
  daemon.onRequest = (method) => {
    if (method !== "task.run") return;
    daemon.onRequest = () => {};
    setTimeout(() => {
      daemon.draining = false;
      void daemon.end(1012);
    }, 20);
  };
  assert.ok(daemon.tasks.has((await daepilot.run("hi")).id));
  assert.equal(daemon.starts, 2);
  // one that waits for what still runs there may take hours
  daemon.draining = true;
  await assert.rejects(daepilot.run("hi"), { kind: "draining" });
  assert.equal(daepilot.state, "connected");
  await daepilot.close();
});

test("a lost answer: asked again when that does no harm, else an error", async () => {
  const daepilot = await connect(quiz);
  daemon.cutOn.add("agent.list");
  assert.equal((await daepilot.agents()).length, 1);
  daemon.cutOn.add("task.run");
  await assert.rejects(daepilot.run("hi"), { kind: "disconnected" });
  assert.equal(daemon.seen.filter((s) => s.method === "task.run").length, 1);
  await daepilot.close();
});

test("an app that the user removed asks again when it wants something, not before", async () => {
  const daepilot = await connect(quiz);
  const states: string[] = [];
  daepilot.onState((state, why) => states.push([state, why?.kind, why?.reason].join(" ")));
  const result = (await daepilot.run("hi")).result();
  daemon.apps.clear();
  daemon.drop();
  await assert.rejects(result, { kind: "unauthorized", reason: "removed" });
  await assert.rejects(daepilot.agents(), { kind: "unauthorized", reason: "removed" });
  assert.equal(states.at(-1), "connecting unauthorized removed");
  // nor does it go on knocking
  const hellos = () => daemon.seen.filter((s) => s.method === "hello").length;
  const before = hellos();
  await sleep(1_500);
  assert.deepEqual([daemon.asked.length, hellos()], [1, before]);
  await daepilot.run("hi");
  assert.equal(daemon.asked.length, 2);
  assert.equal(states.at(-1), "connected  ");

  // a no then is the end
  daemon.apps.clear();
  daemon.consent = "no";
  daemon.drop();
  await waitFor(() => daemon.connections === 0);
  await assert.rejects(daepilot.run("hi"), { kind: "consent_denied" });
  await assert.rejects(daepilot.agents(), { kind: "consent_denied" });
  assert.deepEqual([daemon.asked.length, daepilot.state], [3, "ended"]);
  await daepilot.close();
});

test("a removed app comes back with the yes that another copy of it got", async () => {
  const daepilot = await connect(quiz);
  daemon.apps.clear();
  daemon.drop();
  await assert.rejects(daepilot.agents(), { reason: "removed" });
  await (await connect(quiz)).close();
  await waitFor(() => daepilot.state === "connected");
  assert.equal(daemon.asked.length, 2);
  await daepilot.close();
});

test("connect is given up", async () => {
  const stop = new AbortController();
  daemon.onRequest = (method) => {
    if (method === "app.register") stop.abort();
  };
  daemon.consent = "never";
  await assert.rejects(connect({ ...quiz, signal: stop.signal }), { kind: "cancelled" });
  // the question goes with its connection
  await waitFor(() => daemon.connections === 0);
  assert.equal(daemon.asked.length, 1);
  await assert.rejects(connect({ ...quiz, signal: AbortSignal.abort() }), { kind: "cancelled" });
  // at whatever moment: the app isn't told of a question after it has given up
  let late = 0;
  for (let i = 0; i < 30; i++) {
    const soon = new AbortController();
    daemon.onRequest = (method) => {
      const until = performance.now() + i / 10;
      const abort = () => void (performance.now() < until ? setImmediate(abort) : soon.abort());
      if (method === "daemon.prove") abort();
    };
    const onAsking = () => void (late += Number(soon.signal.aborted));
    await assert.rejects(connect({ ...quiz, signal: soon.signal, onAsking }), { kind: "cancelled" });
  }
  assert.equal(late, 0);
  // afterwards it changes nothing
  daemon.consent = "yes";
  const after = new AbortController();
  const daepilot = await connect({ ...quiz, signal: after.signal });
  after.abort();
  assert.equal((await daepilot.agents()).length, 1);
  await daepilot.close();
});

test("a task is given up: before it is given, while it is, and while it runs", async () => {
  const daepilot = await connect(quiz);
  const runs = () => daemon.seen.filter((s) => s.method === "task.run").length;
  await assert.rejects(daepilot.run("hi", { signal: AbortSignal.abort() }), { kind: "cancelled" });
  assert.equal(runs(), 0);

  const during = new AbortController();
  daemon.onRequest = (method) => {
    if (method === "task.run") during.abort();
  };
  await assert.rejects(daepilot.run("hi", { signal: during.signal }), { kind: "cancelled" });
  const state = () => [...daemon.tasks.values()].map((t) => t.info.state);
  await waitFor(() => state().join() === "cancelled");
  daemon.onRequest = () => {};

  const later = new AbortController();
  const task = await daepilot.run("hi", { signal: later.signal });
  later.abort();
  await assert.rejects(task.result(), { kind: "cancelled" });
  assert.deepEqual(state(), ["cancelled", "cancelled"]);

  // while there is no connection it is never sent, nor does it start a daemon that was stopped
  await daemon.end(4000);
  await assert.rejects(daepilot.agents(), { reason: "stopped" });
  const away = new AbortController();
  daemon.startFails = "not now";
  const gone = assert.rejects(daepilot.run("hi", { signal: away.signal }), { kind: "cancelled" });
  away.abort();
  await gone;
  daemon.startFails = undefined;
  await daemon.start();
  await daepilot.agents();
  assert.equal(runs(), 2);
  await daepilot.close();
});

test("asking on a connection that is already gone fails", async () => {
  await (await connect(quiz)).close();
  const socket = await Socket.open(daemon.url, { event() {}, request() {} }, new AbortController().signal);
  daemon.drop();
  await socket.close();
  await assert.rejects(socket.request("app.register"), { kind: "disconnected" });
});

test("close ends what waits", async () => {
  const daepilot = await connect(quiz);
  const result = assert.rejects((await daepilot.run("hi")).result(), { kind: "closed" });
  await daepilot.close();
  await result;
  await assert.rejects(daepilot.agents(), { kind: "closed" });
  await waitFor(() => daemon.connections === 0);
});

test("a connection that went silent is replaced", async (t) => {
  t.mock.timers.enable({ apis: ["setInterval"] });
  const daepilot = await connect(quiz);
  t.mock.timers.tick(30_000);
  await daepilot.status();
  daemon.freeze();
  const agents = daepilot.agents();
  t.mock.timers.tick(30_000);
  t.mock.timers.tick(30_000);
  assert.equal(daemon.seen.filter((s) => s.method === "hello").length, 1);
  t.mock.timers.tick(30_000);
  assert.equal((await agents).length, 1);
  assert.equal(daemon.seen.filter((s) => s.method === "hello").length, 2);
  await daepilot.close();
});

test("close doesn't wait for a daemon that hangs", async () => {
  const daepilot = await connect(quiz);
  daemon.freeze();
  await daepilot.close();
  assert.equal(daemon.connections, 1);
});

test("close while the daemon is away", async () => {
  const daepilot = await connect(quiz);
  daemon.startFails = "no";
  await daemon.stop();
  const agents = assert.rejects(daepilot.agents(), { kind: "closed" });
  await daepilot.close();
  await agents;
});

test("after close the program ends by itself", async () => {
  await (await connect(quiz)).close();
  const program = `
    import { connect } from ${JSON.stringify(new URL("../src/index.ts", import.meta.url).href)};
    const daepilot = await connect({ app: "word-quiz", name: "Word Quiz" });
    const task = await daepilot.run("hi");
    task.onText(() => {});
    await daepilot.close();
    console.log("closed");`;
  const child = spawn(process.execPath, ["--input-type=module", "-e", program], { stdio: ["ignore", "pipe", "inherit"] });
  let said = "";
  child.stdout.on("data", (data) => (said += data));
  const [code] = await once(child, "close");
  assert.deepEqual([code, said], [0, "closed\n"]);
});

test("the version is the package's", () => {
  assert.equal(VERSION, JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8")).version);
});
