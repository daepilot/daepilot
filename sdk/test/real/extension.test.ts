import assert from "node:assert/strict";
import { execFile } from "node:child_process";
import { mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { build } from "esbuild";
import { connect, type Daepilot } from "../../src/index.ts";
import { startTestDaemon, type TestDaemon } from "../../src/testing.ts";
import { program, unready, until } from "./site.ts";

const src = fileURLToPath(new URL("../../src/index.ts", import.meta.url));

describe("extensions of the real daemon", { skip: unready }, () => {
  let daemon: TestDaemon;
  let daepilot: Daepilot;
  beforeEach(async () => {
    daemon = await startTestDaemon({ program: program("daepilot") });
    daepilot = await connect({ app: "ext-test", name: "Ext Test", grants: ["run", "extension"] });
  });
  afterEach(async () => {
    await daepilot.close();
    await daemon.close();
  });

  /** The folder of an extension "one" that runs `code`. */
  async function make(code: string, manifest = {}): Promise<string> {
    const folder = join(daemon.folder, "one");
    mkdirSync(folder, { recursive: true });
    await build({
      stdin: { contents: `import { extension } from "@daepilot/sdk";\n${code}`, loader: "ts", resolveDir: folder },
      alias: { "@daepilot/sdk": src },
      bundle: true,
      platform: "node",
      format: "esm",
      outfile: join(folder, "main.mjs"),
    });
    const all = { name: "one", version: "1", command: ["node", "main.mjs"], autostart: true, grants: ["run"], ...manifest };
    writeFileSync(join(folder, "daepilot.json"), JSON.stringify(all));
    return folder;
  }

  const one = async () => (await daepilot.extensions.list())[0]!;

  /** `daepilot …`, as the user types it. */
  async function command(...args: string[]): Promise<string> {
    const env = { ...process.env, DAEPILOT_CONSENT: join(daemon.home, "..", "consent"), USERPROFILE: daemon.home, HOME: daemon.home };
    return (await promisify(execFile)(program("daepilot"), args, { env, windowsHide: true })).stdout.trim();
  }

  test("what it wrote and why it ended, for the app and in the terminal", async () => {
    const { extensions } = daepilot;
    const folder = await make(`
      console.log("OUT", process.env.DAEPILOT_TOKEN);
      const self = await extension();
      self.onCall(() => void setTimeout(() => { throw new Error("CRASH"); }));`);
    await extensions.install(folder);
    await extensions.call("one", "crash");
    await until(async () => (await one()).lastError && (await one()).state === "running");
    const { error, lastError } = await one();
    assert.equal(error, null);
    assert.match(lastError!.message, /^it ended \(exit .*Error: CRASH/s);
    const log = (await extensions.log("one")).map(({ from, text }) => `${from}: ${text}`);
    assert.equal(log.filter((line) => line === "stdout: OUT ***").length, 2);
    assert.ok(log.some((line) => /^stderr: Error: CRASH/.test(line)), log.join("\n"));
    assert.ok(log.includes("daepilot: it starts again in 1 s"));
    assert.equal((await extensions.log("one", { lines: 1 })).length, 1);

    assert.match(await command("extensions"), /^one {2}1 {2}running {2}Ext Test {2}.* ago: it ended/);
    assert.match(await command("extensions", "log", "one"), / ago {2}stderr {4}Error: CRASH/);
    assert.equal(await command("extensions", "stop", "one"), "one is stopped");
    assert.equal((await one()).state, "stopped");
    assert.equal(await command("extensions", "start", "one"), "one is started");
    await assert.rejects(command("extensions", "log", "../one"), /no extension/);
    // It is wanted most when nothing runs.
    await daemon.stop();
    assert.match(await command("extensions", "log", "one"), /stopped by the user/);
  });

  test("what it keeps is there after an update, also what it had only in memory", async () => {
    const { extensions } = daepilot;
    const code = `
      import { readFileSync, writeFileSync } from "node:fs";
      import { join } from "node:path";
      const self = await extension();
      const file = join(self.data, "count");
      let count = 0;
      try { count = Number(readFileSync(file, "utf8")); } catch {}
      self.onCall((method) => (method === "slow" ? (count = NaN) : ++count));
      self.onStop(async () => {
        await new Promise((done) => setTimeout(done, Number.isNaN(count) ? 60_000 : 200));
        writeFileSync(file, String(count));
      });`;
    const { data } = await extensions.install(await make(code));
    await extensions.call("one", "count");
    assert.equal(await extensions.call("one", "count"), 2);
    await extensions.install(await make(code, { version: "2" }));
    assert.equal(await extensions.call("one", "count"), 3);
    await daemon.stop();
    await daemon.start();
    assert.equal(await extensions.call("one", "count"), 4);
    // One that takes too long is ended all the same.
    await extensions.call("one", "slow");
    const began = Date.now();
    await extensions.stop("one");
    assert.ok(Date.now() - began < 15_000);
    assert.equal(readFileSync(join(data!, "count"), "utf8"), "3");
    assert.ok((await extensions.log("one")).some((l) => l.text === "it is ended before it was done stopping"));
    // The stop lasts.
    await daemon.stop();
    await daemon.start();
    assert.equal((await one()).state, "stopped");
    assert.equal((await extensions.install(await make(code, { version: "3" }))).state, "stopped");
    assert.equal((await extensions.start("one")).state, "running");
    await extensions.remove("one");
    assert.throws(() => readFileSync(join(data!, "count")), { code: "ENOENT" });
  });

  test("one that opens what it needs before it takes calls", async () => {
    const code = `
      const self = await extension();
      await new Promise((done) => setTimeout(done, 500));
      self.onCall((method) => method + "!");`;
    const { extensions } = daepilot;
    await extensions.install(await make(code));
    assert.equal(await extensions.call("one", "early"), "early!");
    await extensions.remove("one");
  });

  test("calls to one that takes none leave the app room for the rest", async () => {
    const { extensions } = daepilot;
    await extensions.install(await make("await extension();"));
    const calls = Array.from({ length: 300 }, () => extensions.call("one", "x").then(() => "answered", (error) => error.kind));
    // Those that are too many are refused at once, and by then the others wait.
    assert.equal(await calls.at(-1), "invalid");
    assert.equal(await (await daepilot.run("hi")).result(), "hi");
    await extensions.stop("one");
    assert.deepEqual([...new Set(await Promise.all(calls))].sort(), ["interrupted", "invalid"]);
    await extensions.remove("one");
  });

  test("an update that doesn't run gives way to the version that did, and nobody is asked twice", async () => {
    const { extensions } = daepilot;
    const good = await make('(await extension()).onCall(() => "good");');
    await extensions.install(good);
    assert.equal((await extensions.install(good, { ifChanged: true })).state, "running");
    const bad = await make('throw new Error("BAD");', { version: "2" });
    const first = await extensions.install(bad, { ifChanged: true });
    assert.equal(first.version, "2");
    assert.match(first.error!, /BAD/);
    await until(async () => (await one()).version === "1");
    assert.equal(await extensions.call("one", "x"), "good");
    assert.match((await one()).lastError!.message, /^version 2 failed, so 1 is back: it ended.*BAD/s);
    assert.equal((await extensions.install(bad, { ifChanged: true })).version, "1");
    // Other code under the same version, as during development.
    const better = await extensions.install(await make('(await extension()).onCall(() => "better");'), { ifChanged: true });
    assert.equal(better.version, "1");
    assert.equal(await extensions.call("one", "x"), "better");
    const installed = (await extensions.log("one")).filter((l) => l.text.endsWith("is installed")).length;
    assert.equal(installed, 3);
  });

  test("a call right after a crash, and after a restart of the daemon, is answered", async () => {
    const { extensions } = daepilot;
    const states: string[] = [];
    extensions.onChanged(({ state, error }) => states.push(error ? `${state}: ${error}` : state));
    await extensions.install(await make('(await extension()).onCall((method) => (method === "end" ? process.exit(1) : "ok"));'));
    await assert.rejects(extensions.call("one", "end"), { kind: "interrupted" });
    assert.equal(await extensions.call("one", "x"), "ok");
    const code = process.platform === "win32" ? "exit code" : "exit status";
    assert.deepEqual(states, ["stopped", "starting", "running", "starting", `starting: it ended (${code}: 1)`, "running"]);
    await daemon.stop();
    const call = extensions.call("one", "x");
    await daemon.start();
    assert.equal(await call, "ok");
    await extensions.stop("one");
    await assert.rejects(extensions.call("one", "x"), { kind: "unsupported" });
  });
});
