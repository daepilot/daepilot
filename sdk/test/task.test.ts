import assert from "node:assert/strict";
import { getEventListeners } from "node:events";
import { afterEach, beforeEach, test } from "node:test";
import { z } from "zod";
import { connect, type Daepilot } from "../src/index.ts";
import { FakeDaemon, waitFor } from "./fake-daemon.ts";

const options = { app: "word-quiz", name: "Word Quiz" };
let daemon: FakeDaemon;
let daepilot: Daepilot;
beforeEach(async () => {
  daemon = await FakeDaemon.create();
  daepilot = await connect(options);
});
afterEach(async () => {
  await daepilot.close();
  await daemon.remove();
});

test("text without a schema", async () => {
  const task = await daepilot.run("hi", { model: "m", continue: "t0" });
  const { params } = daemon.seen.find((s) => s.method === "task.run")!;
  assert.deepEqual(params, { prompt: "hi", model: "m", continue: "t0" });
  const result: Promise<string> = task.result();
  daemon.finishTask(task.id, { text: "hello" });
  assert.equal(await result, "hello");
  assert.equal(await task.result(), "hello");
});

test("the states of a task, and of all", async () => {
  const all: string[] = [];
  daepilot.onTask((task) => all.push(`${task.label} ${task.state}`));
  const task = await daepilot.run("hi", { label: "part 1", first: true });
  const { params } = daemon.seen.find((s) => s.method === "task.run")!;
  assert.deepEqual(params, { prompt: "hi", label: "part 1", first: true });
  assert.equal((await daepilot.tasks())[0]!.label, "part 1");
  const states: string[] = [];
  const later: string[] = [];
  const stop = task.onState((state) => states.push(state));
  daepilot.task(task.id).onState((state) => later.push(state));
  await waitFor(() => states.length && later.length);
  // changes that nobody heard of are asked for
  daemon.drop();
  daemon.tasks.get(task.id)!.info.state = "queued";
  await waitFor(() => daepilot.state !== "connected");
  await daepilot.status();
  daemon.changeTask(task.id, { state: "running" });
  daemon.finishTask(task.id, { text: "x" });
  await waitFor(() => later.length === 2);
  assert.deepEqual([states, later], [["running", "done"], ["running", "done"]]);
  assert.deepEqual(all, ["part 1 running", "part 1 done"]);
  stop();
  task.onState((state) => states.push(state));
  await waitFor(() => states.length === 3);
  assert.equal(states[2], "done");
});

test("an answer from before the end doesn't bring a task back", async () => {
  const task = await daepilot.run("hi");
  const states: string[] = [];
  daemon.canned.set("task.get", { task: { ...daemon.tasks.get(task.id)!.info } });
  daemon.onRequest = (method, { waitMs }) => {
    if (method === "task.get" && !waitMs) daemon.finishTask(task.id, { text: "x" });
  };
  task.onState((state) => states.push(state));
  await task.info();
  assert.deepEqual(states, ["running", "done"]);
});

test("a task that is given up while there is no connection ends when there is one again", async () => {
  const stop = new AbortController();
  const task = await daepilot.run("hi", { signal: stop.signal });
  await daemon.end(4000);
  stop.abort();
  // longer than anything waits for a daemon that was stopped
  await assert.rejects(daepilot.agents(), { reason: "stopped" });
  await daemon.start();
  await daepilot.agents();
  assert.equal(daemon.tasks.get(task.id)!.info.state, "cancelled");
});

test("nothing listens to a signal whose tasks have ended, or whose connection has", async () => {
  const { signal } = new AbortController();
  const task = await daepilot.run("hi", { signal });
  await daepilot.run("ho", { signal });
  assert.equal(getEventListeners(signal, "abort").length, 2);
  // the end of the first is missed
  daemon.drop();
  daemon.tasks.get(task.id)!.info.state = "done";
  await waitFor(() => daepilot.state !== "connected");
  await daepilot.agents();
  await waitFor(() => getEventListeners(signal, "abort").length < 2);
  await daepilot.close();
  assert.equal(getEventListeners(signal, "abort").length, 0);
});

test("mistakes that TypeScript would find", async () => {
  const run = (options: object) => daepilot.run("x", options);
  const wrong: [() => Promise<unknown>, RegExp][] = [
    [() => run({ shema: {} }), /^run: there is no option "shema", did you mean "schema"\?$/],
    [() => run({ cwd: "." }), /^run: there is no option "cwd", there are system, agent, /],
    [() => run({ schema: "cards" }), /^schema: a schema of zod or a JSON Schema is expected, not "cards"$/],
    [() => run({ schema: { cards: z.array(z.string()) } }), /^schema: "cards" is no keyword of JSON Schema: did you forget z\.object/],
    [() => run({ schema: { title: z.string() } }), /^schema: "title" is no keyword/],
    [() => run({ schema: { name: "Madrid" } }), /^schema: "name" is no keyword/],
    [() => daepilot.process.start({ name: "a", command: ["b"], cwd: "." } as never), /^process\.start: there is no option "cwd"/],
    [() => daepilot.remote.enable({ rely: "wss://x" } as never), /^remote\.enable: .* did you mean "relay"\?$/],
    [() => connect(undefined as never), /^connect: app and name are missing/],
    [() => connect({ ...options, grant: ["run"] } as never), /^connect: .* did you mean "grants"\?$/],
  ];
  const before = daemon.seen.length;
  for (const [make, message] of wrong) await assert.rejects(make, { kind: "invalid", message });
  assert.equal(daemon.seen.length, before);
  // these are schemas
  for (const schema of [{}, { $ref: "#/$defs/a", $defs: { a: {} } }, { enum: ["a"] }]) await run({ schema });
});

test("an agent that does it only loosely", async () => {
  const [agent] = await daepilot.agents();
  assert.deepEqual([agent!.answers.hold, agent!.folder.hold], ["strict", "loose"]);
  await daepilot.run("hi", { agent: agent!.id, folder: "/x", loose: true });
  const { params } = daemon.seen.find((s) => s.method === "task.run")!;
  assert.equal(params.loose, true);
});

test("a task that may only read", async () => {
  const task = await daepilot.run("look", { folder: "/x", readOnly: true });
  const { params } = daemon.seen.find((s) => s.method === "task.runReadOnly")!;
  assert.deepEqual([params.prompt, params.readOnly], ["look", true]);
  daemon.finishTask(task.id, { text: "seen" });
  assert.equal(await task.result(), "seen");
  await daepilot.run("do", { folder: "/x", readOnly: false });
  assert.equal(daemon.seen.filter((s) => s.method === "task.run").length, 1);
});

test("a daemon from before `readOnly`: it says so, and nothing runs", async () => {
  daemon.unknown.add("task.runReadOnly");
  const read = daepilot.run("look", { folder: "/x", readOnly: true });
  await assert.rejects(read, { kind: "unknown_method", message: /older than `readOnly`, so the task wasn't started/ });
  assert.equal(daemon.tasks.size, 0);
  const strict = { hold: "strict", why: null };
  const old = { id: "claude", name: "Claude Code", installed: true, version: "1", loggedIn: null, answers: strict, folder: strict };
  daemon.canned.set("agent.list", { agents: [old] });
  const [agent] = await daepilot.agents();
  assert.deepEqual([agent!.folder.hold, agent!.readOnly.hold, agent!.forks], ["strict", "no", false]);
  assert.match(agent!.readOnly.why!, /older/);
});

test("data with a JSON Schema", async () => {
  const schema = { type: "object", properties: { n: { type: "number" } } };
  const task = await daepilot.run<{ n: number }>("count", { schema });
  assert.deepEqual(daemon.seen.find((s) => s.method === "task.run")!.params.schema, schema);
  daemon.finishTask(task.id, { text: '{"n":1}', data: { n: 1 } });
  const { n }: { n: number } = await task.result();
  assert.equal(n, 1);
  assert.deepEqual(await daepilot.task(task.id).result(), { n: 1 });
});

test("a zod schema gives the type, and its own reading of the data", async () => {
  const schema = z.object({ word: z.string(), at: z.iso.datetime().transform((s) => new Date(s)) });
  const task = await daepilot.run("when", { schema });
  const sent = daemon.seen.find((s) => s.method === "task.run")!.params.schema;
  assert.equal(sent.properties.word.type, "string");
  daemon.finishTask(task.id, { data: { word: "a", at: "2026-01-02T03:04:05Z" } });
  const answer: { word: string; at: Date } = await task.result();
  assert.equal(answer.at.getUTCFullYear(), 2026);
  assert.equal((await daepilot.task(task.id, { schema }).result()).at.getUTCDate(), 2);

  const wrong = await daepilot.run("when", { schema });
  daemon.finishTask(wrong.id, { data: { word: 1 } });
  await assert.rejects(wrong.result(), { kind: "bad_answer" });
});

test("a task that fails has the daemon's kind", async () => {
  const task = await daepilot.run("hi");
  daemon.changeTask(task.id, { state: "failed", error: { kind: "agent_login", message: "log in first" } });
  await assert.rejects(task.result(), { name: "DaepilotError", kind: "agent_login", message: "log in first" });
});

test("cancel", async () => {
  const task = await daepilot.run("hi");
  const result = assert.rejects(task.result(), { kind: "cancelled" });
  await task.cancel();
  await result;
  assert.equal((await task.info()).state, "cancelled");
  await assert.rejects(daepilot.task("nothing").cancel(), { kind: "not_found" });
  void daepilot.task("nothing").cancel();
});

test("text as it is written, also from before anyone listened", async () => {
  const task = await daepilot.run("hi");
  daemon.writeText(task.id, 0, "one ");
  await daepilot.status();
  const pieces: string[] = [];
  task.onText((_, added) => pieces.push(added));
  await waitFor(() => pieces.length === 1);
  daemon.writeText(task.id, 4, "two 😀 ");
  daemon.finishTask(task.id, { text: "one two 😀 three" });
  await task.result();
  assert.deepEqual(pieces, ["one ", "two 😀 ", "three"]);
  const late: string[] = [];
  task.onText((text) => late.push(text));
  await waitFor(() => late.length);
  assert.deepEqual(late, ["one two 😀 three"]);
});

test("an agent that can't stream", async () => {
  const task = await daepilot.run("hi");
  let text = "";
  task.onText((_, added) => (text += added));
  daemon.finishTask(task.id, { text: "all at once" });
  await task.result();
  assert.equal(text, "all at once");
});

test("no text is lost or repeated over a lost connection", async () => {
  const task = await daepilot.run("hi");
  let text = "";
  task.onText((_, added) => (text += added));
  const result = task.result();
  daemon.writeText(task.id, 0, "abc");
  await waitFor(() => text === "abc");
  daemon.drop();
  await waitFor(() => daemon.connections === 0);
  daemon.writeText(task.id, 3, "def");
  await waitFor(() => daemon.connections === 1);
  await daepilot.status();
  daemon.writeText(task.id, 6, "ghi");
  daemon.finishTask(task.id, { text: "abcdefghi" });
  assert.equal(await result, "abcdefghi");
  assert.equal(text, "abcdefghi");
});

test("what was written while the app was away is there at once", async () => {
  const { id } = await daepilot.run("hi");
  daemon.writeText(id, 0, "abc");
  await daepilot.close();
  daemon.writeText(id, 3, "def");
  daepilot = await connect(options);
  let text = "";
  daepilot.task(id).onText((_, added) => (text += added));
  await waitFor(() => text === "abcdef");
  daemon.drop();
  await waitFor(() => daemon.connections === 0);
  daemon.writeText(id, 6, "ghi");
  await waitFor(() => text === "abcdefghi");
  daemon.writeText(id, 9, "jkl");
  await waitFor(() => text === "abcdefghijkl");
});

test("a final answer that differs from what was written", async () => {
  const task = await daepilot.run("hi");
  const pieces: [string, string][] = [];
  task.onText((text, added) => pieces.push([text, added]));
  daemon.writeText(task.id, 0, "one two");
  daemon.finishTask(task.id, { text: "one three" });
  assert.equal(await task.result(), "one three");
  assert.deepEqual(pieces, [["one two", "one two"], ["one three", "one three"]]);
});

test("a final answer with less white space at its end is nothing new", async () => {
  const task = await daepilot.run("hi");
  const pieces: string[] = [];
  task.onText((text) => pieces.push(text));
  daemon.writeText(task.id, 0, "one\n");
  daemon.finishTask(task.id, { text: "one" });
  assert.equal(await task.result(), "one");
  assert.deepEqual(pieces, ["one\n"]);
});

test("an answer that starts over", async () => {
  const task = await daepilot.run("hi");
  const pieces: [string, string][] = [];
  task.onText((text, added) => pieces.push([text, added]));
  daemon.writeText(task.id, 0, "wrong");
  daemon.writeText(task.id, 0, "ri");
  daemon.writeText(task.id, 2, "ght");
  daemon.finishTask(task.id, { text: "right" });
  await task.result();
  assert.deepEqual(pieces, [["wrong", "wrong"], ["ri", "ri"], ["right", "ght"]]);
});

test("more tasks at once than the daemon works on requests", async () => {
  const tasks = await Promise.all(Array.from({ length: 300 }, () => daepilot.run("hi")));
  const results = tasks.map((task) => task.result());
  const late = daepilot.task(tasks[1]!.id).result();
  // the last ones first: their results don't wait for the earlier ones
  for (const task of tasks.slice(200)) daemon.finishTask(task.id, { text: task.id });
  assert.deepEqual(await Promise.all(results.slice(200)), tasks.slice(200).map((task) => task.id));
  for (const task of tasks.slice(0, 200)) daemon.finishTask(task.id, { text: task.id });
  await Promise.all(results);
  assert.equal(await late, tasks[1]!.id);
});

test("a waiting result goes on after the daemon restarted", async () => {
  const task = await daepilot.run("hi");
  const result = task.result();
  await daemon.stop();
  daemon.finishTask(task.id, { text: "done meanwhile" });
  assert.equal(await result, "done meanwhile");
  assert.equal(daemon.starts, 2);
});

test("the app restarts and finds its task", async () => {
  const { id } = await daepilot.run("hi");
  await daepilot.close();
  daepilot = await connect(options);
  assert.deepEqual((await daepilot.tasks()).map((t) => t.id), [id]);
  const result = daepilot.task(id).result();
  daemon.finishTask(id, { text: "still here" });
  assert.equal(await result, "still here");
});
