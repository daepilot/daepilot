import assert from "node:assert/strict";
import { afterEach, beforeEach, test } from "node:test";
import { connect, DaepilotError, extension, type Grant } from "../src/index.ts";
import { FakeDaemon, waitFor } from "./fake-daemon.ts";

const grants: Grant[] = ["run", "process", "extension", "remote"];
let daemon: FakeDaemon;
beforeEach(async () => void (daemon = await FakeDaemon.create()));
afterEach(() => daemon.remove());

test("approvals: ask in one connection, answer in another", async () => {
  const asker = await connect({ app: "ide", name: "IDE", grants });
  const window = await connect({ app: "ide", name: "IDE", grants });
  const resolved: string[] = [];
  window.approvals.onResolved((_, choice) => resolved.push(choice));
  const stop = window.approvals.onRequested((a) => void window.approvals.answer(a.id, a.tool === "Read" ? "always" : "deny"));

  const read = await asker.approvals.ask({ tool: "Read", input: { file: "a" }, context: { tab: 1 } });
  assert.equal(await read.answer(), "always");
  assert.equal(await (await asker.approvals.ask({ tool: "Bash", input: {} })).answer(), "deny");
  stop();
  const third = await asker.approvals.ask({ tool: "Bash", input: {}, context: { tab: 2 } });
  assert.deepEqual((await window.approvals.list()).map((a) => a.context), [{ tab: 2 }]);
  const waiting: string[][] = [];
  window.approvals.onWaiting((all) => waiting.push(all.map((a) => a.id)));
  await waitFor(() => waiting.length === 1);
  const answer = third.answer();
  daemon.drop();
  await waitFor(() => waiting.length === 2);
  await third.withdraw();
  assert.equal(await answer, "withdrawn");
  await assert.rejects(window.approvals.answer(third.id, "allow"), { kind: "not_found" });
  assert.deepEqual(resolved.slice(0, 2), ["always", "deny"]);
  // At once, and again after the connection was lost.
  await waitFor(() => waiting.at(-1)?.length === 0);
  assert.deepEqual(waiting.slice(0, 2), [[third.id], [third.id]]);
  await Promise.all([asker.close(), window.close()]);
});

test("extensions and remote say what the protocol says", async () => {
  const daepilot = await connect({ app: "ide", name: "IDE", grants });
  const one = { name: "phone", version: "1", app: "ide", state: "running", error: null, grants: [] };
  const relay = "wss://relay.example";
  const remote = { enabled: true, urls: ["ws://100.64.0.1:1/v1"], key: "k", lan: true, relay: { url: relay, connected: false } };
  const invite = { code: "ABCDEFGHJK", expiresAt: 1, urls: remote.urls, key: "k", link: "daepilot://pair#x" };
  const answers: Record<string, unknown> = {
    "extension.install": { extension: one },
    "extension.start": { extension: one },
    "extension.stop": { extension: one },
    "extension.list": { extensions: [one] },
    "extension.remove": {},
    "extension.log": { lines: [{ at: 1, from: "stderr", text: "oops" }] },
    "extension.call": [1, 2],
    "remote.enable": { remote },
    "remote.disable": { remote },
    "remote.status": { remote },
    "remote.invite": invite,
    "device.list": { devices: [] },
    "device.remove": {},
    "dashboard.open": {},
  };
  for (const [method, answer] of Object.entries(answers)) daemon.canned.set(method, answer);

  daemon.canned.set("extension.install", { extension: { ...one, state: "starting" } });
  assert.deepEqual(await daepilot.extensions.install("."), one);
  assert.equal(daemon.seen.at(-1)!.method, "extension.list");
  assert.deepEqual(await daepilot.extensions.start("phone"), one);
  assert.deepEqual(await daepilot.extensions.stop("phone"), one);
  assert.deepEqual(await daepilot.extensions.list(), [one]);
  assert.deepEqual(await daepilot.extensions.call<number[]>("phone", "m", { a: 1 }), [1, 2]);
  assert.deepEqual(await daepilot.extensions.log("phone", { lines: 5 }), [{ at: 1, from: "stderr", text: "oops" }]);
  assert.deepEqual(daemon.seen.at(-1), { method: "extension.log", params: { name: "phone", lines: 5 } });
  await daepilot.extensions.remove("phone");
  const options = { port: 1, lan: true, relay, relayToken: "t" };
  assert.deepEqual(await daepilot.remote.enable(options), remote);
  assert.deepEqual(daemon.seen.at(-1), { method: "remote.enable", params: options });
  assert.deepEqual(await daepilot.remote.status(), remote);
  assert.equal(await daepilot.openDashboard(), undefined);
  assert.deepEqual(daemon.seen.at(-1), { method: "dashboard.open", params: {} });
  assert.deepEqual(await daepilot.remote.disable(), remote);
  assert.deepEqual(await daepilot.remote.invite(["run"]), invite);
  assert.deepEqual(await daepilot.remote.devices(), []);
  await daepilot.remote.removeDevice("d");
  assert.deepEqual(daemon.seen.find((s) => s.method === "extension.call")!.params, { name: "phone", method: "m", params: { a: 1 } });

  const event = new Promise((done) => daepilot.extensions.onEvent((...args) => done(args)));
  daemon.event("ide", "extension.event", { name: "phone", event: "rang", params: 5 });
  assert.deepEqual(await event, ["phone", "rang", 5]);
  const changed = new Promise((done) => daepilot.extensions.onChanged(done));
  daemon.event("ide", "extension.changed", { extension: { ...one, state: "failed" } });
  assert.deepEqual(await changed, { ...one, state: "failed" });
  // It was removed while it started.
  daemon.canned.set("extension.list", { extensions: [] });
  await assert.rejects(daepilot.extensions.install("."), { kind: "not_found" });
  await daepilot.close();
});

test("an extension: hello from its environment, invoke, emit, and the end", async () => {
  await assert.rejects(extension(), { kind: "invalid" });
  await daemon.start();
  Object.assign(process.env, { DAEPILOT_URL: daemon.url, DAEPILOT_EXTENSION: "phone", DAEPILOT_TOKEN: "extension-token" });
  let lost = false;
  const self = await extension({ onLost: () => (lost = true) });
  self.onCall((method, params, app) => {
    if (method === "add") return Promise.resolve(params.a + params.b);
    if (method === "refuse") throw new DaepilotError("not_found", `nothing for ${app}`);
    throw new TypeError("a bug");
  });
  const invoke = (method: string, params = {}) => daemon.request("ext:phone", "extension.invoke", { app: "ide", method, params });
  assert.equal((await invoke("add", { a: 1, b: 2 })).result, 3);
  assert.deepEqual((await invoke("refuse")).error, { code: -32000, message: "nothing for ide", data: { kind: "not_found" } });
  assert.equal((await invoke("x")).error.data.kind, "internal");
  const stopping = () => daemon.request("ext:phone", "extension.stopping", { ms: 3000 });
  assert.equal((await stopping()).error.data.kind, "unknown_method");
  let told = 0;
  self.onStop(async (ms) => {
    await new Promise(setImmediate);
    told = ms;
  });
  assert.deepEqual((await stopping()).result, {});
  assert.equal(told, 3000);
  assert.throws(() => self.data, { kind: "unsupported" });
  process.env.DAEPILOT_DATA = "there";
  assert.equal(self.data, "there");
  daemon.canned.set("extension.emit", {});
  await self.emit("rang", { by: "me" });
  assert.deepEqual(daemon.seen.at(-1), { method: "extension.emit", params: { event: "rang", params: { by: "me" } } });
  const task = await self.run("hi");
  daemon.finishTask(task.id, { text: "hello" });
  assert.equal(await task.result(), "hello");

  daemon.drop();
  assert.equal((await self.agents()).length, 1);
  daemon.extensionToken = "for the next copy";
  daemon.drop();
  await waitFor(() => lost);
  await assert.rejects(self.agents(), { kind: "unauthorized" });
  await self.close();
});

test("an extension that isn't ready for calls yet", async (t) => {
  await daemon.start();
  Object.assign(process.env, { DAEPILOT_URL: daemon.url, DAEPILOT_EXTENSION: "phone", DAEPILOT_TOKEN: "extension-token" });
  const self = await extension({ onLost: () => {} });
  const invoke = (n: number) => daemon.request("ext:phone", "extension.invoke", { app: "ide", method: "double", params: n });
  // To be ended it needs no handler.
  assert.equal((await daemon.request("ext:phone", "extension.stopping", { ms: 3000 })).error.data.kind, "unknown_method");
  const timers = () => process.getActiveResourcesInfo().filter((what) => what === "Timeout").length;
  const before = timers();
  const early = [invoke(1), invoke(2)];
  await new Promise((done) => setTimeout(done, 50));
  // An extension that closes meanwhile ends at once, not when the calls have waited long enough.
  assert.equal(timers(), before);
  self.onCall((_, n) => n * 2);
  assert.deepEqual((await Promise.all(early)).map((answer) => answer.result), [2, 4]);
  await self.close();

  const never = await extension({ onLost: () => {} });
  t.mock.timers.enable({ apis: ["setTimeout"] });
  const call = invoke(1);
  let ended = false;
  void call.then(() => (ended = true));
  for (let i = 0; i < 1000 && !ended; i++) {
    await new Promise(setImmediate);
    t.mock.timers.tick(100);
  }
  const { data, message } = (await call).error;
  assert.deepEqual([data.kind, message], ["timeout", "the extension takes no calls: it hasn't set `onCall`"]);
  t.mock.timers.reset();
  await never.close();
});
