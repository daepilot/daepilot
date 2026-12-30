/** What an app's tests can do with `startTestDaemon`. */

import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { existsSync, mkdtempSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, test } from "node:test";
import { promisify } from "node:util";
import { connect, DaepilotError, type Daepilot, type RunOptions } from "../../src/index.ts";
import { startTestDaemon, type TestDaemon, type TestDaemonOptions, type Turn } from "../../src/testing.ts";
import { program, until } from "./site.ts";

// what is taken without `program`: the one that was built, whatever this computer has
process.env.DAEPILOT_BIN = program("daepilot");

const notes = { app: "notes", name: "Notes" };
const open: (Daepilot | TestDaemon)[] = [];
afterEach(async () => {
  for (const it of open.splice(0).reverse()) await it.close();
});

async function start(options?: TestDaemonOptions): Promise<TestDaemon> {
  const daemon = await startTestDaemon(options);
  open.push(daemon);
  return daemon;
}

async function app(options = {}): Promise<Daepilot> {
  const daepilot = await connect({ ...notes, ...options });
  open.push(daepilot);
  return daepilot;
}

const answer = async (daepilot: Daepilot, ...run: Parameters<Daepilot["run"]>) => (await daepilot.run(...run)).result();

test("a second one after one with a program of its own, and one in a program that the test starts", async () => {
  await (await startTestDaemon({ program: program("daepilot") })).close();
  await start();
  assert.equal(await answer(await app(), "hi"), "hi");
  const testing = new URL("../../src/testing.ts", import.meta.url).href;
  const inner = `import { startTestDaemon } from ${JSON.stringify(testing)}; await (await startTestDaemon()).close(); console.log("ok")`;
  const { stdout } = await promisify(execFile)(process.execPath, ["--input-type=module", "-e", inner]);
  assert.equal(stdout.trim(), "ok");
});

test("no agent, and one that isn't logged in", async () => {
  const none = await start({ agents: [] });
  const daepilot = await app();
  assert.deepEqual((await daepilot.agents()).filter((a) => a.installed), []);
  await assert.rejects(answer(daepilot, "hi"), { kind: "agent_missing" });
  await daepilot.close();
  await none.close();

  await start({ loggedIn: false });
  const again = await app();
  assert.equal((await again.agents()).find((a) => a.id === "claude")?.loggedIn, false);
  await assert.rejects(answer(again, "hi"), { kind: "agent_login" });
});

test("agents of the user aren't found, wherever they are", async () => {
  const theirs = mkdtempSync(join(tmpdir(), "daepilot-test-"));
  try {
    writeFileSync(join(theirs, "claude.cmd"), "@echo 9.9.9");
    writeFileSync(join(theirs, "claude"), "#!/bin/sh\necho 9.9.9\n", { mode: 0o755 });
    await start({ agents: [], env: { PATH: theirs } });
    assert.deepEqual((await (await app()).agents()).filter((a) => a.installed), []);
  } finally {
    rmSync(theirs, { recursive: true });
  }
});

test("agents of each kind: what they are asked, what they answer, and what they want to do", async () => {
  const turns: Omit<Turn, "say" | "use" | "signal">[] = [];
  const daemon = await start({
    agents: ["claude", "copilot", "droid"],
    agent: async ({ say, use, signal, ...turn }) => {
      turns.push(turn);
      if (turn.prompt === "list") return ["a", "b"];
      if (turn.prompt === "limit") throw new DaepilotError("agent_limit", "come back at noon");
      if (turn.prompt === "write") return (await use("Write", { file_path: "a", content: "b" })) ? "done" : "not done";
      return turn.prompt;
    },
  });
  const daepilot = await app({ grants: ["run", "folder", "process"] });
  daepilot.approvals.onRequested(({ id, tool, input }) => {
    assert.deepEqual([tool, input], ["Write", { file_path: "a", content: "b" }]);
    void daepilot.approvals.answer(id, "allow");
  });
  const holds = (await daepilot.agents()).filter((a) => a.installed).map((a) => [a.id, a.answers.hold, a.folder.hold, a.loggedIn]);
  assert.deepEqual(holds, [
    ["claude", "strict", "strict", true],
    ["copilot", "strict", "loose", true],
    ["droid", "loose", "loose", true],
  ]);
  const schema = { type: "array", items: { type: "string" } };
  for (const agent of ["claude", "copilot", "droid"]) {
    const how = { agent, loose: true };
    turns.length = 0;
    const first = await daepilot.run("hi you", { ...how, model: "big", label: "not for the agent" });
    assert.equal(await first.result(), "hi you");
    assert.equal(await answer(daepilot, "and", { ...how, continue: first.id }), "and");
    assert.deepEqual(await (await daepilot.run("list", { ...how, schema })).result(), ["a", "b"]);
    await assert.rejects(answer(daepilot, "limit", how), { kind: "agent_limit", message: /come back at noon/ });
    assert.equal(await answer(daepilot, "write", { ...how, folder: daemon.folder }), "done");
    const plain = { agent, earlier: [], system: undefined, model: undefined, schema: undefined, folder: undefined, readOnly: false };
    assert.deepEqual(turns, [
      { ...plain, prompt: "hi you", model: "big" },
      { ...plain, prompt: "and", earlier: ["hi you"], model: "big" },
      { ...plain, prompt: "list", schema },
      { ...plain, prompt: "limit" },
      { ...plain, prompt: "write", folder: daemon.folder },
    ]);
    assert.equal(await answer(daepilot, "x", { ...how, system: "Be short." }), agent === "droid" ? "Be short.\n\nx" : "x");
    assert.equal(turns.at(-1)!.system, agent === "droid" ? undefined : "Be short.");
  }
});

test("a task that may only read: what else the agent wants is refused, and the user isn't asked", async () => {
  const read: Record<string, unknown>[] = [];
  const daemon = await start({
    agents: ["claude", "copilot", "droid"],
    agent: async ({ use, readOnly, folder }) => {
      read.push({ readOnly, folder });
      const may = [await use("Read", { file_path: "a.txt" }), await use("Write", { file_path: "a.txt", content: "b" }), await use("Bash", { command: "ls" })];
      return may.join();
    },
  });
  // An app with `process` would be asked too.
  for (const grants of [["run", "folder"], ["run", "folder", "process"]]) {
    const daepilot = await app({ grants });
    daepilot.approvals.onRequested(({ tool }) => assert.fail(tool));
    const asked = daemon.asked.length;
    assert.equal(await answer(daepilot, "x", { folder: daemon.folder, readOnly: true }), "true,false,false");
    assert.equal(daemon.asked.length, asked);
  }
  assert.deepEqual(read[0], { readOnly: true, folder: daemon.folder });
  const daepilot = await app({ grants: ["run", "folder", "process"] });
  const holds = (await daepilot.agents()).filter((a) => a.installed).map((a) => [a.id, a.readOnly.hold, a.forks]);
  assert.deepEqual(holds, [["claude", "strict", true], ["copilot", "loose", true], ["droid", "no", false]]);
  // (what Copilot says of reading can't be relied on: where it asks, the answer is no)
  const loose = { folder: daemon.folder, readOnly: true, loose: true };
  assert.equal(await answer(daepilot, "x", { ...loose, agent: "copilot" }), "false,false,false");
  assert.equal(read.at(-1)!.readOnly, true);
  await assert.rejects(answer(daepilot, "x", { ...loose, agent: "droid" }), { kind: "unsupported", message: /change files/ });
  await assert.rejects(answer(daepilot, "x", { readOnly: true }), { kind: "invalid", message: /readOnly/ });
});

test("data of `claude` comes at once, at the end, as with the real one", async () => {
  const daemon = await start({
    agents: ["claude", "copilot"],
    agent: async ({ say, use, folder }) => {
      if (folder) {
        say("Let me see.");
        await use("Write", { file_path: "a", content: "b" });
      }
      for (const piece of ['{"all"', ":[1", ",2]}"]) {
        say(piece);
        await new Promise((done) => setTimeout(done, 100));
      }
    },
  });
  const daepilot = await app({ grants: ["run", "folder", "process"] });
  daepilot.approvals.onRequested(({ id }) => void daepilot.approvals.answer(id, "allow"));
  const heard = async (options: RunOptions & { schema?: object }) => {
    const task = await daepilot.run("x", options);
    const all: string[] = [];
    task.onText((text) => all.push(text));
    await task.result();
    return all;
  };
  const schema = { type: "object", properties: { all: { type: "array" } } };
  const data = '{"all":[1,2]}';
  assert.deepEqual(await heard({ schema }), [data]);
  assert.deepEqual(await heard({ schema, folder: daemon.folder }), ["Let me see.", data]);
  assert.equal((await heard({})).length, 3);
  assert.equal((await heard({ schema, agent: "copilot" })).length, 3);
});

test("a user who takes their time", async () => {
  const daemon = await start({ agents: ["droid"] });
  daemon.consent = "wait";
  const connecting = app();
  await until(() => daemon.asked.length === 1);
  daemon.consent = "allow";
  const daepilot = await connecting;
  daemon.consent = "wait";
  const running = answer(daepilot, "hi", { agent: "droid", loose: true });
  await until(() => daemon.asked.length === 2);
  assert.match(daemon.asked[1]!, /Factory Droid/);
  daemon.consent = "deny";
  await assert.rejects(running, { kind: "consent_denied" });
});

test("a cancelled turn is told, and the dashboard isn't opened in a browser", async () => {
  let cancelled = false;
  let begun = false;
  const daemon = await start({
    agent: ({ signal }) => {
      begun = true;
      return new Promise((done) => signal.addEventListener("abort", () => done((cancelled = true))));
    },
  });
  const daepilot = await app();
  const task = await daepilot.run("hi");
  await until(() => begun);
  await task.cancel();
  await until(() => cancelled);
  assert.equal(daemon.opened, undefined);
  await daepilot.openDashboard();
  assert.match(daemon.opened!, /^http:\/\/127\.0\.0\.1:\d+\//);
});

test("a daemon that the user stopped starts when the app wants something, and one that crashed by itself", async () => {
  const daemon = await start();
  const daepilot = await app();
  await daemon.stop();
  await assert.rejects(daepilot.agents(), { reason: "stopped" });
  assert.equal(await answer(daepilot, "hi"), "hi");
  // the app's own is as good as ours
  await daemon.start();
  assert.equal(await answer(daepilot, "hi"), "hi");
  for (const crash of [true, false]) {
    await daemon.stop({ crash });
    if (crash) await daepilot.agents();
    assert.equal(await answer(daepilot, "hi"), "hi");
  }
  assert.equal(daemon.asked.length, 1);
});

test("the program that an app brings: found, installed and started, or not", async () => {
  const daemon = await start({ installed: false });
  await assert.rejects(connect({ ...notes, program: join(daemon.folder, "not there") }), { kind: "daemon_missing", message: /not there/ });
  const daepilot = await app({ program: program("daepilot") });
  assert.ok(existsSync(join(daemon.home, "bin")));
  assert.equal(await answer(daepilot, "hi"), "hi");
  assert.equal((await daepilot.agents()).filter((a) => a.installed).length, 1, "agents of this computer");
  await daemon.stop();
  await daemon.start();
  assert.equal(await answer(daepilot, "hi"), "hi");
});

test("after it is closed nothing starts one", async () => {
  await (await startTestDaemon()).close();
  await assert.rejects(connect(notes), { kind: "daemon_missing", message: /was closed/ });
});
