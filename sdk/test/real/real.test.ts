import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdirSync } from "node:fs";
import { rm } from "node:fs/promises";
import { join } from "node:path";
import { afterEach, beforeEach, describe, test } from "node:test";
import { promisify } from "node:util";
import { z } from "zod";
import { connectDevice, pair, type Device, type Pairing } from "../../src/device.ts";
import { connect, type Daepilot, type Grant, type Process } from "../../src/index.ts";
import { startTestDaemon, type ScriptedAgent, type TestDaemon } from "../../src/testing.ts";
import { program, Relay, unready, until } from "./site.ts";

const MB = 1024 * 1024;

/** Lets `wait` go on. */
let go: () => void;
/**
 * - `say <text>`: answers with it
 * - `wait <text>`: its first word, and the rest after `go()`
 * - `use <tool> <json>`: asks to use a tool, and says whether it was allowed
 *
 * Told anything else, it does the same again.
 */
const agent: ScriptedAgent = async ({ prompt, earlier, schema, say, use }) => {
  const [, what, rest] = /^(say|wait|use) (.*)$/s.exec(prompt) ?? /^(\w+) (.*)$/s.exec(earlier.at(-1)!)!;
  if (what === "say") return schema ? JSON.parse(rest!) : rest;
  if (what === "wait") {
    const first = rest!.indexOf(" ") + 1;
    say(rest!.slice(0, first));
    await new Promise<void>((done) => (go = done));
    return say(rest!.slice(first));
  }
  const [, tool, input] = /^(\w+) (.*)$/s.exec(rest!)!;
  say("Let me see. ");
  return (await use(tool!, JSON.parse(input!))) ? "allowed" : "denied";
};

describe("against the real daemon and relay", { skip: unready }, () => {
  let daemon: TestDaemon;
  let folder: string;
  /** Runs when a test is over, the last first. */
  let after: (() => unknown)[];
  beforeEach(async () => {
    after = [];
    daemon = await startTestDaemon({ agent, program: program("daepilot") });
    folder = join(daemon.folder, "folder of the test");
    mkdirSync(folder);
  });
  afterEach(async () => {
    for (const run of after.reverse()) await run();
    await daemon.close();
  });

  /** `daepilot …`, at the same computer. */
  async function command(...args: string[]): Promise<string> {
    const env = { ...process.env, DAEPILOT_CONSENT: join(daemon.home, "..", "consent"), USERPROFILE: daemon.home, HOME: daemon.home };
    return (await promisify(execFile)(program("daepilot"), args, { env, windowsHide: true })).stdout;
  }

  async function startRelay(): Promise<Relay> {
    const relay = new Relay();
    after.push(() => relay.stop());
    await relay.start();
    return relay;
  }

  async function app(grants: Grant[] = ["run", "folder", "process", "remote"]): Promise<Daepilot> {
    const daepilot = await connect({ app: "real-test", name: "Real Test", grants });
    after.push(() => daepilot.close());
    return daepilot;
  }

  function connected(pairing: Pairing): Device & { states: string[]; stored: Pairing[] } {
    const device = connectDevice(pairing);
    after.push(() => device.close());
    const [states, stored]: [string[], Pairing[]] = [[], []];
    device.onState((state, why) => states.push(why ? `${state}: ${why.kind}` : state));
    device.onPairing((changed) => stored.push(changed));
    return Object.assign(device, { states, stored });
  }

  async function phone(grants: Grant[] = ["run", "folder", "process"]) {
    const [daepilot, relay] = [await app(), await startRelay()];
    const remote = await daepilot.remote.enable({ relay: relay.url, relayToken: relay.token });
    assert.deepEqual(remote.relay, { url: relay.url, connected: true });
    const pairing = await pair((await daepilot.remote.invite(grants)).link, { name: "Phone" });
    return { daepilot, relay, pairing, device: connected(pairing) };
  }

  test("an app: asked once, text as it is written, data, and a conversation that goes on", async () => {
    const daepilot = await app(["run"]);
    assert.equal(daemon.asked.length, 1);
    assert.match(daemon.asked[0]!, /^“Real Test” asks:\n\nAllow it to give tasks/);
    const again = await app(["run"]);
    assert.equal(daemon.asked.length, 1);
    assert.deepEqual((await again.agents()).filter((a) => a.installed).map((a) => [a.id, a.version, a.loggedIn]), [["claude", "9.8.7", true]]);

    const task = await daepilot.run("wait 날씨가 좋네요 👋 today");
    let text = "";
    task.onText((all) => (text = all));
    await until(() => text === "날씨가 ");
    go();
    assert.equal(await task.result(), "날씨가 좋네요 👋 today");
    assert.equal(text, "날씨가 좋네요 👋 today");

    const schema = z.object({ words: z.array(z.string()) });
    const data = await daepilot.run('say {"words":["a","b"]}', { schema });
    assert.deepEqual(await data.result(), { words: ["a", "b"] });
    const wrong = await daepilot.run('say {"words":1}', { schema });
    await assert.rejects(wrong.result(), { kind: "bad_answer" });

    const more = await daepilot.run("say more", { continue: task.id });
    assert.equal(await more.result(), "more");
    assert.deepEqual((await again.tasks()).map((t) => t.id), [more.id, wrong.id, data.id, task.id]);
    await assert.rejects(daepilot.process.list(), { kind: "forbidden" });
  });

  test("copies of an app that start together for the first time: asked once, all connected", async () => {
    const here = await Promise.all([app(), app(), app()]);
    assert.equal(daemon.asked.length, 1);
    for (const one of here) assert.equal(await (await one.run("say hi")).result(), "hi");
    await command("apps", "remove", "real-test");
    await Promise.all(here.map((one) => one.close()));

    const copy = `
      import { connect } from ${JSON.stringify(new URL("../../src/index.ts", import.meta.url).href)};
      const daepilot = await connect({ app: "real-test", name: "Real Test" });
      console.log(await (await daepilot.run("say hi")).result());
      await daepilot.close();`;
    const run = () => promisify(execFile)(process.execPath, ["--input-type=module", "-e", copy], { windowsHide: true });
    await rm(join(daemon.home, "clients"), { recursive: true });
    const all = await Promise.all(Array.from({ length: 6 }, run));
    assert.deepEqual(all.map(({ stdout }) => stdout), Array(6).fill("hi\n"));
    assert.equal(daemon.asked.length, 2);
  });

  test("the person says no", async () => {
    daemon.consent = "deny";
    await assert.rejects(app(["run"]), { kind: "consent_denied" });
  });

  test("a task in a folder is approved, and refused, from a paired device", async () => {
    const { daepilot, device } = await phone();
    // Only what is asked once it is connected comes as an event.
    await device.tasks();
    const waiting: string[][] = [];
    device.approvals.onWaiting((all) => waiting.push(all.map(({ id }) => id)));
    const input = { file_path: "notes.txt", content: "x" };
    for (const [answer, said] of [["allow", "allowed"], ["deny", "denied"]] as const) {
      const requested = new Promise<string>((done) => {
        const stop = device.approvals.onRequested((approval) => {
          stop();
          assert.equal(approval.tool, "Write");
          assert.deepEqual(approval.input, input);
          done(approval.id);
        });
      });
      const resolved: string[] = [];
      const stop = daepilot.approvals.onResolved((_, choice) => resolved.push(choice));
      const task = await daepilot.run(`use Write ${JSON.stringify(input)}`, { folder: folder });
      const id = await requested;
      assert.deepEqual((await device.approvals.list()).map((a) => [a.id, a.task]), [[id, task.id]]);
      await device.approvals.answer(id, answer);
      assert.equal(await task.result(), said);
      assert.deepEqual(resolved, [answer]);
      await assert.rejects(device.approvals.answer(id, "allow"), { kind: "not_found" });
      assert.deepEqual(waiting.slice(-3), [[], [id], []]);
      stop();
    }
    // The other way round: a task of the device's, answered at the computer.
    daepilot.approvals.onRequested(({ id }) => void daepilot.approvals.answer(id, "allow"));
    const task = await device.run(`use Write ${JSON.stringify(input)}`, { folder: folder });
    assert.equal(await task.result(), "allowed");
  });

  test("several prompts of one task: in the agent's order, and answered in any other", async () => {
    const names = ["one", "two", "three", "four", "five"];
    daemon.agent = async ({ use }) => JSON.stringify(await Promise.all(names.map((command) => use("Bash", { command }))));
    const daepilot = await app();
    const ids: string[] = [];
    const asked: string[] = [];
    daepilot.approvals.onRequested(({ id, input }) => {
      ids.push(id);
      asked.push((input as { command: string }).command);
    });
    const task = await daepilot.run("x", { folder });
    await until(() => ids.length === names.length);
    assert.deepEqual(asked, names);
    for (const [i, choice] of [[4, "allow"], [2, "deny"], [0, "allow"], [3, "allow"], [1, "deny"]] as const) {
      await daepilot.approvals.answer(ids[i]!, choice);
    }
    assert.equal(await task.result(), "[true,false,false,true,true]");
  });

  test("text cut in the middle of a character, both ways, and what is nested too deeply", async () => {
    const half = "변경: 😀".slice(0, -1);
    const asked: string[] = [];
    daemon.agent = ({ prompt }) => (asked.push(prompt), half);
    const daepilot = await app();
    assert.equal(await (await daepilot.run(half)).result(), "변경: \ufffd");
    assert.deepEqual(asked, ["변경: \ufffd"]);
    let schema: object = { type: "string" };
    for (let i = 0; i < 200; i++) schema = { items: schema };
    await assert.rejects(daepilot.run("x", { schema: { ...schema } }), { kind: "invalid", message: /can't be read: recursion limit/ });
  });

  test("keys keep their order: in a schema, and in what a tool wants to do", async () => {
    const input = { file_path: "a.ts", old_string: "z", new_string: "b" };
    const names = ["reason", "severity", "file"];
    let schema: any;
    daemon.agent = async (turn) => {
      schema = turn.schema;
      await turn.use("Edit", input);
      return { reason: "r", severity: "s", file: "f" };
    };
    const daepilot = await app();
    const shown: string[][] = [];
    daepilot.approvals.onRequested(({ id, input }) => {
      shown.push(Object.keys(input as object));
      void daepilot.approvals.answer(id, "allow");
    });
    const properties = Object.fromEntries(names.map((name) => [name, { type: "string" }]));
    const task = await daepilot.run("x", { schema: { type: "object", properties, required: names }, folder });
    assert.deepEqual(Object.keys((await task.result()) as object), names);
    assert.deepEqual([shown, Object.keys(schema.properties)], [[Object.keys(input)], names]);
  });

  /** Writes its lines while nobody may be listening, and echoes what it is told. */
  const lines = `
    let n = 0;
    const more = () => { for (let i = 0; i < 500; i++) console.log("line " + n++); if (n < 50000) setTimeout(more, 1); else console.log("end"); };
    more();
    process.stdin.on("data", (data) => process.stderr.write(data));`;
  const collect = (p: Process) => {
    const got = ["", ""];
    p.onText((text, stream) => (got[stream] += text));
    return got;
  };
  const expected = `${Array.from({ length: 50_000 }, (_, i) => `line ${i}\n`).join("")}end\n`;

  test("a process of a device's goes on over a lost connection, with no byte lost or repeated", async () => {
    const { device, relay } = await phone(["process"]);
    const p = await device.process.start({ name: "lines", command: [process.execPath, "-e", lines], folder: folder });
    const got = collect(p);
    await until(() => got[0]!.length > 10_000);
    await relay.stop();
    await until(() => device.state === "connecting");
    await relay.start();
    await p.write("still there?");
    await until(() => got[0]!.endsWith("end\n") && got[1]);
    assert.ok(got[0] === expected);
    assert.equal(got[1], "still there?");
    await p.kill();
    await p.ended();
    assert.equal(device.state, "connected");
  });

  test("a process that is asked to end can tidy up first", async () => {
    const tidy = "process.on('SIGINT', bye).on('SIGTERM', bye); function bye() { console.log('bye'); process.exit(3) } console.log('up'); setInterval(() => {}, 1000)";
    const p = await (await app()).process.start({ name: "tidy", command: [process.execPath, "-e", tidy] });
    const got = collect(p);
    await until(() => got[0]!.includes("up"));
    const ended = new Promise((resolve) => p.onExit((...how) => resolve(how)));
    await p.stop();
    assert.deepEqual(await ended, [3, "stopped"]);
    assert.ok(got[0]!.includes("bye"));
  });

  test("kill takes what a process that ended has left behind", async () => {
    // On Windows Node takes its children along when it ends, unless they are detached. Elsewhere such a one breaks away.
    const own = "{ stdio: 'ignore', detached: process.platform === 'win32' }";
    const leave = `require('child_process').spawn(process.execPath, ['-e', 'setInterval(() => {}, 1000)'], ${own}).unref()`;
    const daepilot = await app();
    const p = await daepilot.process.start({ name: "leaves", command: [process.execPath, "-e", leave] });
    assert.equal(await p.ended(), 0);
    assert.equal((await daepilot.process.get("leaves")).treeGone, false);
    await p.kill();
    assert.equal((await daepilot.process.get("leaves")).treeGone, true);
    await daepilot.process.forget("leaves");
    await p.kill();
  });

  test("a kept process outlives the app, which finds it again", async () => {
    const first = await app();
    await first.process.start({ name: "lines", command: [process.execPath, "-e", lines], keep: true });
    await first.close();
    const p = await (await app()).process.open("lines");
    const got = collect(p);
    await until(() => got[0]!.endsWith("end\n"));
    assert.ok(got[0] === expected);
    await p.kill();
  });

  test("large messages through the relay, both ways", async () => {
    const { device, daepilot } = await phone(["process"]);
    const input = "한x".repeat(2 * MB);
    const { id } = await device.approvals.ask({ tool: "Large", input });
    const [listed] = await device.approvals.list();
    assert.ok(listed!.input === input);
    await daepilot.approvals.answer(id, "deny");
    assert.deepEqual(device.states, ["connected"]);
  });

  test("what is wrong with an invite", async () => {
    const { daepilot } = await phone();
    const invite = await daepilot.remote.invite(["run"]);
    const name = { name: "Other" };
    const [url] = invite.urls;
    await assert.rejects(pair({ ...invite, code: "WRONGCODE2" }, name), { kind: "unauthorized" });
    await assert.rejects(pair({ ...invite, key: `${"A".repeat(42)}E` }, name), { message: /not the computer this was paired with/ });
    await assert.rejects(pair({ ...invite, urls: [`${url!.slice(0, -4)}AAAA`] }, name), { message: /is off/ });
    const other = await pair(invite.link, name);
    await assert.rejects(pair(invite.link, name), { kind: "unauthorized" });
    await assert.rejects(connected({ ...other, token: "x" }).tasks(), { kind: "unauthorized" });
    const device = connected(other);
    await assert.rejects(device.run("say hi", { folder: folder }), { kind: "forbidden" });
    assert.deepEqual((await daepilot.remote.devices()).map((d) => d.name).sort(), ["Other", "Phone"]);
  });

  test("a relay is replaced and taken away: the device follows", async () => {
    const { daepilot, relay, pairing, device } = await phone();
    await device.tasks();
    const second = await startRelay();
    const { urls } = await daepilot.remote.enable({ relay: second.url, relayToken: second.token });
    assert.ok(urls.length === 1 && urls[0]!.startsWith(second.url));
    // The old way was in use when the news came, and isn't once the device is back.
    await until(() => device.pairing.urls.join() === urls.join());
    assert.deepEqual(device.stored.map((p) => p.urls), [[...urls, ...pairing.urls], urls]);
    assert.deepEqual(device.pairing, { ...pairing, urls });
    await relay.stop();
    assert.deepEqual(await device.tasks(), []);
    // Stored by the app and read after it started again.
    assert.deepEqual(await connected(JSON.parse(JSON.stringify(device.stored.at(-1)))).tasks(), []);

    await daepilot.remote.disable();
    await until(() => device.state === "connecting" && device.states.at(-1) === "connecting: disconnected");
    const tasks = device.tasks();
    await assert.rejects(daepilot.remote.enable(), { kind: "unsupported" });
    await daepilot.remote.enable({ relay: second.url, relayToken: second.token });
    assert.deepEqual(await tasks, []);
    assert.deepEqual(device.pairing.urls, urls);
  });

  for (const crash of [false, true]) {
    test(`the daemon ${crash ? "crashes" : "is stopped"} and starts again under a connected device`, async () => {
      const { device, daepilot } = await phone();
      const done = await device.run("say before");
      assert.equal(await done.result(), "before");
      const running = await device.run("wait on and on");
      const failed = assert.rejects(running.result(), { kind: "interrupted" });
      await device.process.start({ name: "p", command: [process.execPath, "-e", "setInterval(() => {}, 1000)"], keep: true });
      await until(async () => (await running.info()).text);

      await daemon.stop({ crash });
      await until(() => device.state === "connecting");
      const asked = daemon.asked.length;
      if (!crash) {
        // What waits is told soon, through the relay too, and the app doesn't start it again.
        await assert.rejects(device.tasks(), { kind: "disconnected", reason: "stopped" });
        await assert.rejects(daepilot.tasks(), { kind: "disconnected", reason: "stopped" });
      }
      const tasks = crash && device.tasks();
      await daemon.start();
      await until(() => device.state === "connected");
      assert.deepEqual((await (tasks || device.tasks())).map((t) => [t.id, t.state]), [[running.id, "failed"], [done.id, "done"]]);
      await failed;
      assert.deepEqual(await device.process.list(), []);
      assert.equal(await (await daepilot.run("say after")).result(), "after");
      // Remote came back by itself, and nobody was asked again.
      assert.equal(daemon.asked.length, asked);
      assert.equal((await daepilot.remote.status()).relay!.connected, true);
    });
  }

  test("a device that is removed is told, and can't come back", async () => {
    const { daepilot, pairing, device } = await phone();
    await device.tasks();
    const [listed] = await daepilot.remote.devices();
    assert.deepEqual([listed!.id, listed!.name, listed!.connected], [pairing.device, "Phone", true]);
    await daepilot.remote.removeDevice(pairing.device);
    await until(() => device.state === "ended");
    assert.equal(device.states.at(-1), "ended: unauthorized");
    // Nor did it have to ask.
    assert.deepEqual(device.states, ["connected", "ended: unauthorized"]);
    await assert.rejects(connected(pairing).tasks(), { kind: "unauthorized" });
    assert.deepEqual(await daepilot.remote.devices(), []);
  });

  test("remote access is turned off, then the app is removed: a connected device knows which it is", async () => {
    const { daepilot, relay, device } = await phone();
    const why: string[] = [];
    device.onState((_, error) => error && why.push(`${error.reason}`));
    await device.tasks();
    await daepilot.remote.disable();
    await assert.rejects(device.tasks(), { kind: "disconnected", reason: "remote_off" });
    assert.deepEqual([...new Set(why)], ["remote_off"]);
    await daepilot.remote.enable({ relay: relay.url, relayToken: relay.token });
    device.resume();
    assert.deepEqual(await device.tasks(), []);
    const asked = daemon.asked.length;
    const server = await daepilot.process.start({ name: "server", command: [process.execPath, "-e", "setInterval(() => {}, 1000)"] });
    await command("apps", "remove", "real-test");
    await until(() => device.state === "ended");
    assert.equal(device.states.at(-1), "ended: unauthorized");
    assert.equal(why.at(-1), "removed");
    assert.equal(await server.ended(), null);
    // The app is quiet too, until it wants something.
    await assert.rejects(daepilot.tasks(), { kind: "unauthorized", reason: "removed" });
    assert.equal(daemon.asked.length, asked);
    assert.equal(await (await daepilot.run("say again")).result(), "again");
    assert.equal(daemon.asked.length, asked + 1);
  });

  test("all of remote access is reset", async () => {
    const { device } = await phone();
    await device.tasks();
    // It starts the daemon again by itself.
    after.push(() => command("daemon", "stop"));
    assert.match(await command("remote", "reset"), /1 device is removed/);
    await until(() => device.state === "ended");
    assert.equal(device.states.at(-1), "ended: unauthorized");
  });

  test("a prompt says who answers it", async () => {
    const use = 'use Write {"file_path":"notes.txt","content":"x"}';
    const without = await app(["run", "folder"]);
    const by: string[] = [];
    without.approvals.onRequested(({ answeredBy }) => by.push(answeredBy));
    assert.equal(await (await without.run(use, { folder })).result(), "allowed");
    await without.close();
    const { daepilot } = await phone();
    daepilot.approvals.onRequested(({ id, answeredBy }) => {
      by.push(answeredBy);
      void daepilot.approvals.answer(id, "deny");
    });
    assert.equal(await (await daepilot.run(use, { folder })).result(), "denied");
    assert.deepEqual(by, ["dialog", "app"]);
  });
});
