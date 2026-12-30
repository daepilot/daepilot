import assert from "node:assert/strict";
import { randomBytes } from "node:crypto";
import { resolve } from "node:path";
import { afterEach, beforeEach, test } from "node:test";
import { connect, type Daepilot, type Process } from "../src/index.ts";
import { FakeDaemon, waitFor } from "./fake-daemon.ts";

const options = { app: "ide", name: "IDE", grants: ["process" as const] };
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

const terminal = { cols: 80, rows: 24 };
const shell = () => daepilot.process.start({ name: "shell", command: ["sh"], terminal, keep: true });

/** All its output, checking that every piece follows the last. */
function collect(p: Process) {
  const got = { bytes: Buffer.alloc(0), exit: undefined as number | null | undefined };
  p.onOutput((bytes, { at }) => {
    assert.equal(at, got.bytes.length);
    got.bytes = Buffer.concat([got.bytes, bytes]);
  });
  p.onExit((code) => (got.exit = code));
  return got;
}

test("start, write, resize, output, exit", async () => {
  const env = { A: "1", B: null };
  const p = await daepilot.process.start({ name: "shell", command: ["sh"], folder: ".", env, terminal });
  assert.deepEqual(daemon.seen.find((s) => s.method === "process.start")!.params, {
    name: "shell",
    command: ["sh"],
    folder: resolve("."),
    env,
    terminal,
  });
  p.write("ls\r");
  p.write(new Uint8Array([3]));
  await p.resize(100, 30);
  await p.closeInput();
  const { input, info } = daemon.process("shell");
  assert.equal(Buffer.concat(input).toString(), "ls\r\x03");
  assert.deepEqual(info.terminal, { cols: 100, rows: 30 });

  const events: string[] = [];
  p.onExit((code) => events.push(`exit ${code}`));
  daemon.output("shell", "bye");
  daemon.exit("shell", 3);
  p.onText((text) => events.push(text));
  await waitFor(() => events.length === 2);
  assert.deepEqual(events, ["bye", "exit 3"]);
  await assert.rejects(p.write("x"), { kind: "not_found" });
  void p.write("x");
  await p.kill();
  await daepilot.process.forget("shell");
  assert.deepEqual(await daepilot.process.list(), []);
});

test("an exit says why", async () => {
  const p = await shell();
  const told: unknown[] = [];
  p.onExit((code, end) => told.push(code, end));
  daepilot.process.onChange((process) => told.push(process.name, process.end));
  daemon.exit("shell", 1, "killed");
  await waitFor(() => told.length > 2);
  assert.deepEqual(told, [1, "killed", "shell", "killed"]);
  assert.equal((await daepilot.process.get("shell")).end, "killed");
});

test("output says the size of its terminal", async () => {
  const p = await shell();
  const sizes: unknown[] = [];
  daemon.output("shell", "small");
  await p.resize(100, 30);
  daemon.output("shell", "large");
  p.onOutput((_, { size }) => sizes.push(size));
  await waitFor(() => sizes.length === 2);
  assert.deepEqual(sizes, [terminal, { cols: 100, rows: 30 }]);
});

test("a name in use", async () => {
  await shell();
  await assert.rejects(shell(), { kind: "exists" });
});

test("output from before anyone listened is held, with its two streams", async () => {
  const p = await daepilot.process.start({ name: "build", command: ["make"] });
  daemon.output("build", "out");
  daemon.output("build", "err", 1);
  await daepilot.status();
  const got: [string, number][] = [];
  p.onText((text, stream) => got.push([text, stream]));
  await waitFor(() => got.length === 2);
  assert.deepEqual(got, [["out", 0], ["err", 1]]);
});

test("characters split over two pieces", async () => {
  const p = await shell();
  let text = "";
  p.onText((piece) => (text += piece));
  const bytes = Buffer.from("한글 😀");
  for (const byte of bytes) daemon.output("shell", new Uint8Array([byte]));
  await waitFor(() => text === "한글 😀");
});

test("a large write arrives whole and in order", async () => {
  const p = await shell();
  const data = randomBytes(5_000_001);
  await p.write(data);
  assert.ok(Buffer.concat(daemon.process("shell").input).equals(data));
});

test("no byte is lost or repeated when connections are cut in the middle of output", async () => {
  const p = await shell();
  const got = collect(p);
  const all = randomBytes(3_000_000);
  for (let i = 0, piece = 0; i < all.length; i += 50_000, piece++) {
    daemon.output("shell", all.subarray(i, i + 50_000));
    if (piece % 12 === 5) daemon.drop();
    if (piece % 4 === 0) await waitFor(() => daemon.connections === 1);
    else await new Promise(setImmediate);
  }
  daemon.exit("shell", 0);
  await waitFor(() => got.exit !== undefined);
  assert.ok(got.bytes.equals(all));
  assert.equal(got.exit, 0);
  assert.equal(p.id, daemon.process("shell").info.id);
});

test("opened twice: each gets all of it once", async () => {
  const first = collect(await shell());
  daemon.output("shell", "0123456789");
  await waitFor(() => first.bytes.length === 10);
  const second = collect(await daepilot.process.open("shell"));
  const parts: { at: number; text: string }[] = [];
  const third = await daepilot.process.open("shell", { from: [4] });
  third.onOutput((bytes, { at }) => parts.push({ at, text: Buffer.from(bytes).toString() }));
  daemon.output("shell", "abc");
  daemon.drop();
  daemon.output("shell", "def");
  daemon.exit("shell", null);
  await waitFor(() => first.exit === null && second.exit === null);
  assert.equal(first.bytes.toString(), "0123456789abcdef");
  assert.equal(second.bytes.toString(), "0123456789abcdef");
  assert.deepEqual(parts[0], { at: 4, text: "456789" });
  assert.equal(parts.map((part) => part.text).join(""), "456789abcdef");
});

test("opening a later part doesn't take from who is behind", async () => {
  const first = await shell();
  daemon.output("shell", "0123456789");
  await daepilot.status();
  await first.detach();
  const behind = collect(await daepilot.process.open("shell", { from: [0] }));
  await daepilot.process.open("shell", { from: [8] });
  assert.deepEqual(daemon.seen.filter((s) => s.method === "process.open").map((s) => s.params.from.length), [1, 1]);
  daemon.output("shell", "x");
  await waitFor(() => behind.bytes.length === 11);
});

test("one view opens a process while another lets go of it", async () => {
  const before = await shell();
  const opening = daepilot.process.open("shell");
  await before.detach();
  const got = collect(await opening);
  daemon.output("shell", "still here");
  await waitFor(() => got.bytes.toString() === "still here");
  assert.equal(daemon.process("shell").attached.size, 1);
});

test("an offset from an earlier, longer process of the name", async () => {
  await shell();
  daemon.output("shell", "short");
  const p = await daepilot.process.open("shell", { from: [1000] });
  let text = "";
  p.onText((piece) => (text += piece));
  daemon.output("shell", " and new");
  await waitFor(() => text === " and new");
});

test("the app restarts and opens its process", async () => {
  await shell();
  daemon.output("shell", "before");
  await daepilot.close();
  daemon.output("shell", " while");
  daepilot = await connect(options);
  const got = collect(await daepilot.process.open("shell"));
  daemon.output("shell", " after");
  await waitFor(() => got.bytes.toString() === "before while after");
  await assert.rejects(daepilot.process.open("nothing"), { kind: "not_found" });
});

test("output the daemon no longer has shows as a jump", async () => {
  await shell();
  daemon.output("shell", "0123456789");
  daemon.process("shell").info.kept[0]![0] = 6;
  const p = await daepilot.process.open("shell", { from: [2] });
  const at = await new Promise((done) => p.onOutput((_, output) => done(output.at)));
  assert.equal(at, 6);
});

test("a process that went with the daemon", async () => {
  const p = await shell();
  const got = collect(p);
  await daemon.stop();
  await waitFor(() => got.exit !== undefined);
  assert.equal(got.exit, null);
});

test("the processes of an app that the user removed have ended, though the daemon can't tell it any more", async () => {
  const got = collect(await shell());
  daemon.apps.clear();
  daemon.drop();
  await waitFor(() => got.exit !== undefined);
  assert.deepEqual([got.exit, daepilot.state, daemon.asked.length], [null, "connecting", 1]);
  // Also when it wants something at once, and the user says no.
  await daepilot.process.start({ name: "other", command: ["sh"] });
  const other = collect(await daepilot.process.open("other"));
  daemon.apps.clear();
  daemon.consent = "no";
  daemon.drop();
  await waitFor(() => daemon.connections === 0);
  await assert.rejects(shell(), { kind: "consent_denied" });
  await waitFor(() => other.exit !== undefined);
  assert.equal(other.exit, null);
});

test("a later process of the same name is another one", async () => {
  const old = await shell();
  const got = collect(old);
  await daemon.stop();
  await daemon.start();
  // Another window of the app was faster.
  const other = await connect(options);
  await other.process.start({ name: "shell", command: ["sh"], terminal });
  daemon.output("shell", "new");
  await waitFor(() => got.exit !== undefined);
  assert.deepEqual([got.exit, got.bytes.length], [null, 0]);
  await old.kill();
  assert.ok(daemon.process("shell").info.running);
  await other.close();
});

test("kill, and an app's callback that throws harms nobody else", async () => {
  const p = await shell();
  const thrown = new Promise((done) => process.setUncaughtExceptionCaptureCallback(done));
  p.onExit(() => {
    throw new Error("the app's own");
  });
  const code = new Promise((done) => p.onExit(done));
  await p.kill();
  assert.equal(await code, 1);
  assert.match(String(await thrown), /the app's own/);
  process.setUncaughtExceptionCaptureCallback(null);
  assert.equal((await daepilot.process.get("shell")).running, false);
});
