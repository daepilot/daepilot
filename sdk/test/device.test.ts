import assert from "node:assert/strict";
import { once } from "node:events";
import { connect as dial, createServer, type AddressInfo, type Server, type Socket as Tcp } from "node:net";
import { afterEach, beforeEach, test, type TestContext } from "node:test";
import { connectDevice, pair, type Device, type Pairing } from "../src/device.ts";
import type { Grant } from "../src/index.ts";
import { FakeDaemon, waitFor } from "./fake-daemon.ts";

const MB = 1024 * 1024;
const phone = { name: "Phone" };
let daemon: FakeDaemon;
/** Runs after the test, whether it failed or not. */
let cleanUp: (() => unknown)[];
beforeEach(async () => {
  daemon = await FakeDaemon.create();
  cleanUp = [];
  await daemon.start();
});
afterEach(async () => {
  for (const run of cleanUp.reverse()) await run();
  await daemon.remove();
});

const paired = (urls?: string[], grants: Grant[] = ["run"]) => pair(daemon.invite("ide", grants, urls).link, phone);

function connected(pairing: Pairing): Device & { states: string[] } {
  const device = connectDevice(pairing);
  cleanUp.push(() => device.close());
  const states: string[] = [];
  device.onState((state, why) => states.push(why ? `${state}: ${why.kind}` : state));
  return Object.assign(device, { states });
}

const hellos = () => daemon.seen.filter((s) => s.method === "hello").length;

async function listening(server: Server): Promise<number> {
  await once(server.listen(0, "127.0.0.1"), "listening");
  cleanUp.push(() => server.close());
  return (server.address() as AddressInfo).port;
}

/** An address of the daemon that can go away and come back. */
async function road(): Promise<{ url: string; open: boolean; cut(): void }> {
  const through = new Set<Tcp>();
  const server = createServer((from) => {
    if (!self.open) return void from.destroy();
    const to = dial(Number(new URL(daemon.url).port), "127.0.0.1");
    for (const [a, b] of [[from, to], [to, from]] as const) {
      through.add(a);
      a.pipe(b);
      a.on("error", () => {}).on("close", () => b.destroy());
    }
  });
  const self = {
    url: `ws://127.0.0.1:${await listening(server)}/v1/sealed`,
    open: true,
    cut() {
      self.open = false;
      for (const socket of through) socket.destroy();
    },
  };
  cleanUp.push(() => self.cut());
  return self;
}

test("paired once, then the same as the app beside the daemon, as far as its grants go", async () => {
  const pairing = await paired();
  assert.deepEqual(Object.keys(pairing).sort(), ["device", "key", "token", "urls"]);
  assert.deepEqual(daemon.seen.map((s) => s.method), ["device.pair"]);
  assert.deepEqual(Object.keys(daemon.seen[0]!.params).sort(), ["code", "name"]);

  const device = connected(JSON.parse(JSON.stringify(pairing)));
  assert.equal(device.state, "connecting");
  const task = await device.run("hi", { folder: "notes" });
  assert.equal(device.state, "connected");
  assert.equal(daemon.seen.find((s) => s.method === "task.run")!.params.folder, "notes");
  const pieces: string[] = [];
  task.onText((_, added) => pieces.push(added));
  daemon.writeText(task.id, 0, "안녕");
  await waitFor(() => pieces.length === 1);
  daemon.writeText(task.id, 2, " 👋");
  daemon.finishTask(task.id, { text: "안녕 👋" });
  assert.equal(await task.result(), "안녕 👋");
  assert.equal(pieces.join(""), "안녕 👋");
  assert.deepEqual((await device.tasks()).map((t) => t.id), [task.id]);
  await assert.rejects(device.process.list(), { kind: "forbidden" });

  await device.close();
  assert.deepEqual(device.states, ["connected", "ended: closed"]);
  await assert.rejects(device.tasks(), { kind: "closed" });
  await waitFor(() => daemon.connections === 0);
});

test("processes and approvals", async () => {
  const device = connected(await paired(undefined, ["process"]));
  const shell = await device.process.start({ name: "shell", command: ["sh"], folder: "../here", terminal: { cols: 80, rows: 24 } });
  assert.equal(shell.info.folder, "../here");
  const bytes = Uint8Array.from({ length: 100_000 }, (_, i) => i);
  let got = Buffer.alloc(0);
  shell.onOutput((more) => (got = Buffer.concat([got, more])));
  daemon.output("shell", bytes.subarray(0, 70_000));
  await waitFor(() => got.length === 70_000);
  daemon.drop();
  daemon.output("shell", bytes.subarray(70_000));
  await waitFor(() => got.length === 100_000);
  assert.ok(got.equals(bytes));
  await shell.write(bytes);
  assert.ok(Buffer.concat(daemon.process("shell").input).equals(bytes));

  device.approvals.onRequested(({ id }) => void device.approvals.answer(id, "allow"));
  const question = await device.approvals.ask({ tool: "Bash", input: {} });
  assert.equal(await question.answer(), "allow");
});

test("an invite: as an object, in another link, and only once", async () => {
  const { code, key, urls } = daemon.invite("ide", ["run"]);
  await pair({ code, key, urls }, phone);
  await assert.rejects(pair({ code, key, urls }, phone), { kind: "unauthorized" });
  await waitFor(() => daemon.connections === 0);
  const text = daemon.invite("ide", ["run"]).link.split("#")[1];
  await pair(`https://app.example/pair?x=1#${text}\n`, phone);
  await pair(daemon.invite("ide", ["run"]).link.split("#")[1]!, phone);
});

test("what isn't an invite, or a pairing", async () => {
  const link = (what: unknown) => `daepilot://pair#${Buffer.from(JSON.stringify(what)).toString("base64url")}`;
  const { code, key, urls } = daemon.invite("ide", ["run"]);
  const bad = [
    "",
    "hello",
    "daepilot://pair#%%%",
    link(null),
    link({ v: 2, code, key, urls }),
    link({ v: 1, key, urls }),
    link({ v: 1, code, key: key.slice(1), urls }),
    link({ v: 1, code, urls }),
    link({ v: 1, code, key, urls: [] }),
    link({ v: 1, code, key, urls: ["https://a"] }),
    link({ v: 1, code, key, urls: ["wss://a", 1] }),
    link({ v: 1, code, key, urls, more: "x".repeat(20_000) }),
  ];
  for (const text of bad) await assert.rejects(pair(text, phone), { kind: "invalid" }, text.slice(0, 80));
  assert.throws(() => connectDevice({} as Pairing), { kind: "invalid" });
  assert.throws(() => connectDevice({ device: "d", token: "t", key, urls: [] }), { kind: "invalid" });
  assert.deepEqual(daemon.paths, []);
});

test("another daemon at the address learns nothing", async () => {
  const other = await FakeDaemon.create();
  cleanUp.push(() => other.remove());
  await other.start();
  const invite = daemon.invite("ide", ["run"], [other.sealedUrl]);
  await assert.rejects(pair(invite.link, phone), { kind: "disconnected", message: /not the computer this was paired with/ });
  assert.equal(other.paths.length, 1);
  assert.deepEqual(other.seen, []);

  const device = connected({ ...(await paired()), urls: [other.sealedUrl, daemon.sealedUrl] });
  assert.deepEqual(await device.tasks(), []);
  assert.deepEqual(other.seen, []);
});

test("a key that anybody could answer for", async () => {
  const key = "A".repeat(43);
  await assert.rejects(pair({ ...daemon.invite("ide", ["run"]), key }, phone), { kind: "disconnected" });
  assert.deepEqual(daemon.seen, []);
});

test("the plain address is never used: its token would be readable", async () => {
  const pairing = await paired([daemon.url]);
  const device = connected(pairing);
  await device.tasks();
  assert.deepEqual(new Set(daemon.paths), new Set(["/v1/sealed"]));
});

const breaks: [string, (end: FakeDaemon["sealed"][number]) => void][] = [
  ["a changed byte", (end) => ((end.tamper = (bytes) => (bytes[bytes.length >> 1]! ^= 1, bytes)), end.send('{"id":0}'))],
  ["a missing tag", (end) => ((end.tamper = (bytes) => bytes.subarray(0, 10)), end.send('{"id":0}'))],
  ["a message left out", (end) => ((end.tamper = () => Buffer.alloc(0)), end.seal(2))],
  ["a message sent twice", (end) => ((end.tamper = (bytes) => (end.socket.send(bytes), bytes)), end.seal(2))],
  ["a text frame", (end) => end.socket.send('{"jsonrpc":"2.0","method":"task.changed","params":{}}')],
  ["another first byte", (end) => end.seal(3, Buffer.from("{}"))],
  ["no first byte", (end) => ((end.seal as any) = () => {}, end.send(""), end.socket.send(Buffer.alloc(16)))],
  ["not UTF-8", (end) => end.seal(1, Buffer.from([0x22, 0xff, 0x22]))],
  ["not JSON", (end) => end.send("hello")],
  ["more than 16 MB", (end) => void Array.from({ length: 300 }, () => end.seal(0, Buffer.alloc(60_000, " ")))],
];
for (const [what, send] of breaks) {
  test(`${what} ends the connection, and a new one takes its place`, async () => {
    const device = connected(await paired());
    const task = await device.run("hi");
    const result = task.result();
    await waitFor(() => daemon.seen.at(-1)?.method === "task.get");
    const [end] = daemon.sealed;
    const ended = once(end!, "close");
    send(end!);
    await ended;
    await waitFor(() => hellos() === 2);
    daemon.finishTask(task.id, { text: "done" });
    assert.equal(await result, "done");
    assert.deepEqual(device.states, ["connected", "connecting", "connected"]);
  });
}

test("a changed handshake", async () => {
  const relay = createServer((from) => {
    const to = dial(Number(new URL(daemon.url).port), "127.0.0.1");
    let upgraded = false;
    from.on("error", () => {}).on("close", () => to.destroy()).pipe(to);
    to.on("error", () => {}).on("close", () => from.destroy());
    to.on("data", (data) => {
      const text = data.toString("latin1");
      const end = text.indexOf("\r\n\r\n") + 4;
      if (upgraded) data[data.length - 1]! ^= 1;
      else if (end > 3 && data.length > end) data[data.length - 1]! ^= 1;
      upgraded = true;
      from.write(data);
    });
  });
  const url = `ws://127.0.0.1:${await listening(relay)}/v1/sealed`;
  await assert.rejects(paired([url]), { kind: "disconnected", message: /not the computer this was paired with/ });
  assert.deepEqual(daemon.seen, []);
});

test("a relay says why it hangs up, and the device goes on trying", async () => {
  const pairing = await paired([daemon.relayUrl]);
  const why: string[] = [];
  const device = connected(pairing);
  device.onState((_, error) => error && why.push(error.message));
  await device.tasks();
  for (const [code, text] of [[4404, /is off/], [4408, /doesn't answer/], [4429, /too many/]] as const) {
    why.length = 0;
    daemon.relayCloses = code;
    await assert.rejects(paired([daemon.relayUrl]), { kind: "disconnected", message: text });
    daemon.drop();
    await waitFor(() => why.length >= 2);
    assert.match(why[0]!, text);
    daemon.relayCloses = undefined;
    assert.equal((await device.tasks()).length, 0);
    assert.equal(device.state, "connected");
  }
});

test("a dead first address holds nothing up", async () => {
  const hung: Tcp[] = [];
  const silent = createServer((socket) => void hung.push(socket.on("error", () => {}).resume()));
  const urls = [`ws://127.0.0.1:${await listening(silent)}/v1/sealed`, "ws://127.0.0.1:1/v1/sealed", daemon.sealedUrl];
  const pairing = await paired(urls);
  assert.deepEqual(pairing.urls, urls);
  // Still no answer from the first, and it was let go. Node itself may dial once more after that: it isn't counted.
  assert.ok(hung.length > 0);
  if (!hung[0]!.destroyed) await once(hung[0]!, "close");
  await connected(pairing).tasks();
});

test("only one of several good addresses is kept", async () => {
  const roads = await Promise.all([road(), road(), road()]);
  const device = connected(await paired(roads.map((r) => r.url)));
  await device.tasks();
  await waitFor(() => daemon.connections === 1);
  assert.equal(hellos(), 1);
});

test("the network changes: it goes on at another address", async () => {
  const [home, away] = [await road(), await road()];
  const device = connected(await paired([home.url, away.url]));
  const task = await device.run("hi");
  home.cut();
  daemon.finishTask(task.id, { text: "while nobody was there" });
  assert.equal(await task.result(), "while nobody was there");
  home.open = true;
  away.cut();
  assert.equal((await device.tasks()).length, 1);
});

test("other addresses: told to the app, and used for the next connection", async () => {
  const [old, next, last] = [await road(), await road(), await road()];
  const pairing = await paired([old.url]);
  daemon.urls = [next.url, old.url];
  const device = connected(pairing);
  const stored: Pairing[] = [];
  device.onPairing((changed) => stored.push(changed));
  await device.tasks();
  assert.deepEqual(stored, [{ ...pairing, urls: [next.url, old.url] }]);
  old.cut();
  await waitFor(() => hellos() === 2);
  await device.tasks();
  // The same again is no news.
  assert.equal(stored.length, 1);

  daemon.move([last.url, next.url]);
  await waitFor(() => stored.length === 2);
  next.cut();
  await waitFor(() => hellos() === 3);
  await device.tasks();
  assert.deepEqual(device.pairing, { ...pairing, urls: [last.url, next.url] });
  assert.deepEqual(stored.at(-1), device.pairing);

  // What was stored is enough for an app that starts anew: the first address is gone for good.
  await device.close();
  await connected(JSON.parse(JSON.stringify(stored.at(-1)))).tasks();
});

test("news that changes nothing, and never the key", async () => {
  const pairing = await paired();
  const device = connected(pairing);
  let changes = 0;
  device.onPairing(() => changes++);
  await device.tasks();
  for (const urls of [undefined, null, [], "ws://a", [1], ["https://a"], [daemon.url, ""], [daemon.sealedUrl]]) daemon.move(urls);
  daemon.event("ide", "remote.changed", { key: "x", device: "x", token: "x", urls: [daemon.sealedUrl] });
  daemon.event("ide", "remote.changed", undefined as any);
  await device.tasks();
  assert.equal(changes, 0);
  daemon.event("ide", "remote.changed", { key: "x", device: "x", token: "x", urls: ["ws://127.0.0.1:1/v1", daemon.sealedUrl] });
  await device.tasks();
  assert.equal(changes, 1);
  assert.deepEqual(device.pairing, { ...pairing, urls: ["ws://127.0.0.1:1/v1", daemon.sealedUrl] });
});

test("the address in use is kept when the daemon doesn't know it", async () => {
  const forwarded = await road();
  daemon.urls = [`${daemon.url}`];
  const device = connected(await paired([forwarded.url]));
  await device.tasks();
  assert.deepEqual(device.pairing.urls, [daemon.url, forwarded.url]);
  forwarded.cut();
  await waitFor(() => hellos() === 2);
  await device.tasks();
  // Now the plain address is in use, as the sealed one it stands for.
  assert.deepEqual(device.pairing.urls, [daemon.url]);
});

test("an app that closed isn't told to store anything", async () => {
  const device = connected(await paired());
  await device.tasks();
  let told = false;
  device.onPairing(() => (told = true));
  daemon.move(["ws://127.0.0.1:1/v1"]);
  await device.close();
  assert.ok(!told);
});

test("messages of any size up to 16 MB, both ways", async () => {
  const device = connected(await paired());
  for (const prompt of ["é".repeat(65_535), "한".repeat(65_519), "x".repeat(16 * MB - 200)]) {
    const task = await device.run(prompt);
    assert.ok(daemon.seen.findLast((s) => s.method === "task.run")!.params.prompt === prompt);
    daemon.tasks.get(task.id)!.info.text = prompt;
    assert.ok((await task.info()).text === prompt);
    daemon.tasks.clear();
  }
  await assert.rejects(device.run("x".repeat(16 * MB)), { kind: "invalid" });
  await assert.rejects(device.run("한".repeat(6 * MB)), { kind: "invalid" });
  assert.deepEqual(device.states, ["connected"]);
});

/** Timers that only run when told to, for a device made after this. The `waitFor` it gives has a real one. */
function stopClock(t: TestContext) {
  const real = globalThis.setTimeout;
  t.mock.timers.enable({ apis: ["setTimeout"] });
  return async (condition: () => unknown) => {
    while (!condition()) await new Promise((done) => real(done, 5));
  };
}

test("a sign of life every 30 s, and none for 90 s ends it", async (t) => {
  const pairing = await paired();
  const until = stopClock(t);
  const device = connected(pairing);
  t.mock.timers.tick(0);
  await device.tasks();
  const [end] = daemon.sealed;
  t.mock.timers.tick(29_999);
  await device.tasks();
  t.mock.timers.tick(29_999);
  await device.tasks();
  assert.equal(end!.alive, 0);
  t.mock.timers.tick(30_000);
  await until(() => end!.alive === 1);
  end!.seal(2);
  await device.tasks();
  t.mock.timers.tick(30_000);
  t.mock.timers.tick(30_000);
  await until(() => end!.alive === 3);
  assert.equal(hellos(), 1);
  assert.equal(device.state, "connected");
  daemon.freeze();
  t.mock.timers.tick(30_000);
  assert.equal(device.state, "connecting");
  t.mock.timers.tick(50);
  await until(() => device.state === "connected");
  assert.equal(hellos(), 2);
});

test("resume: finds a dead connection, leaves a good one alone, and doesn't wait for the next try", async (t) => {
  const way = await road();
  const pairing = await paired([way.url]);
  const until = stopClock(t);
  const device = connected(pairing);
  t.mock.timers.tick(0);
  await device.tasks();
  device.resume();
  await device.status();
  t.mock.timers.tick(5_000);
  assert.equal(device.state, "connected");

  daemon.freeze();
  device.resume();
  t.mock.timers.tick(4_999);
  assert.equal(device.state, "connected");
  t.mock.timers.tick(1);
  assert.equal(device.state, "connecting");
  t.mock.timers.tick(50);
  await until(() => device.state === "connected");

  way.cut();
  await until(() => device.state === "connecting");
  t.mock.timers.tick(50);
  await until(() => device.states.at(-1) === "connecting: disconnected");
  way.open = true;
  device.resume();
  await until(() => device.state === "connected");
});

test("a device that is no longer paired", async () => {
  const pairing = await paired();
  const device = connected(pairing);
  const result = (await device.run("hi")).result();
  daemon.devices.clear();
  daemon.drop();
  await assert.rejects(result, { kind: "unauthorized" });
  assert.equal(device.state, "ended");
  await assert.rejects(device.tasks(), { kind: "unauthorized" });

  const later = connected(pairing);
  await assert.rejects(later.tasks(), { kind: "unauthorized" });
  assert.deepEqual(later.states, ["ended: unauthorized"]);
  await waitFor(() => daemon.connections === 0);
});

test("the user stops the daemon: the device is told, and is back when it runs again", async () => {
  const device = connected(await paired());
  const why: string[] = [];
  device.onState((_, error) => error && why.push(error.message));
  await device.agents();
  daemon.port = Number(new URL(daemon.url).port);
  await daemon.end(4000);
  // it can't start one, whatever it asks
  await assert.rejects(device.run("hi"), { kind: "disconnected", message: "daepilot was stopped" });
  assert.deepEqual([...new Set(why)], ["daepilot was stopped"]);
  await daemon.start();
  device.resume();
  assert.equal((await device.agents()).length, 1);
});

test("remote access is turned off and on again: the device says so, and comes back", async () => {
  const device = connected(await paired());
  const why: string[] = [];
  device.onState((_, error) => error && why.push(error.message));
  await device.agents();
  daemon.port = Number(new URL(daemon.url).port);
  await daemon.end(4001);
  const off = "remote access was turned off at the computer";
  await assert.rejects(device.run("hi"), { kind: "disconnected", message: off });
  assert.equal(device.state, "connecting");
  assert.deepEqual([...new Set(why)], [off]);
  await daemon.start();
  device.resume();
  assert.equal((await device.agents()).length, 1);
});

test("a device that is removed while it is connected", async () => {
  const device = connected(await paired());
  const result = (await device.run("hi")).result();
  daemon.sealed[0]!.close(4002);
  await assert.rejects(result, { kind: "unauthorized" });
  assert.deepEqual(device.states, ["connected", "ended: unauthorized"]);
  await assert.rejects(device.agents(), { kind: "unauthorized" });
  assert.equal(hellos(), 1);
});

test("what somebody in between says ends no pairing, and has no task run twice", async () => {
  const device = connected(await paired());
  for (const code of [1012, 4000, 4001, 4002]) {
    await device.agents();
    device.states.length = daemon.seen.length = 0;
    daemon.onRequest = (method) => {
      if (method !== "task.run") return;
      daemon.onRequest = () => {};
      daemon.sealed[0]!.socket.close(code);
    };
    await assert.rejects(device.run("hi"), { kind: "disconnected", message: /lost before the answer/ });
    await device.agents();
    assert.deepEqual(device.states, ["connecting", "connected"]);
    assert.equal(daemon.seen.filter((s) => s.method === "task.run").length, 1);
  }
});

test("a newer daemon takes over: what the old one didn't do is asked again", async () => {
  const device = connected(await paired());
  await device.agents();
  daemon.onRequest = (method) => {
    if (method !== "task.run") return;
    daemon.onRequest = () => {};
    daemon.sealed[0]!.close(1012);
  };
  assert.ok(daemon.tasks.has((await device.run("hi")).id));
});

test("asked before the daemon can be reached, answered when it is", async () => {
  const pairing = await paired();
  daemon.port = Number(new URL(daemon.url).port);
  await daemon.stop();
  const device = connected(pairing);
  const tasks = device.tasks();
  await waitFor(() => device.states.length >= 2);
  assert.deepEqual(new Set(device.states), new Set(["connecting: disconnected"]));
  await daemon.start();
  assert.deepEqual(await tasks, []);
});

test("closed before it ever connected", async () => {
  const pairing = await paired();
  await daemon.stop();
  const device = connected(pairing);
  const tasks = assert.rejects(device.tasks(), { kind: "closed" });
  await device.close();
  await tasks;
  assert.deepEqual(device.states.at(-1), "ended: closed");
});
