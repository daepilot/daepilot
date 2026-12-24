import assert from "node:assert/strict";
import { execFile, spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdirSync, writeFileSync } from "node:fs";
import { request } from "node:http";
import { createServer, type AddressInfo } from "node:net";
import { join } from "node:path";
import { after, afterEach, beforeEach, describe, test } from "node:test";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";
import { build } from "esbuild";
import { connect, DaepilotError } from "../../src/index.ts";
import { startTestDaemon, type ScriptedAgent, type TestDaemon } from "../../src/testing.ts";
import { blocks, code } from "../guide.ts";
import { program, Relay, unready, until } from "./site.ts";

const useSrc = new URL("../use-src.mjs", import.meta.url).href;
const write = { file_path: "README.md", content: "# Hello" };

async function freePort(): Promise<number> {
  const server = createServer().listen(0, "127.0.0.1");
  await once(server, "listening");
  const { port } = server.address() as AddressInfo;
  await new Promise((done) => server.close(done));
  return port;
}

describe("the code in docs/guide.md, run", { skip: unready }, () => {
  let daemon: TestDaemon;
  let folder: string;
  const ran = new Set<string>();
  const cleanup: (() => unknown)[] = [];

  beforeEach(async () => {
    daemon = await startTestDaemon({ program: program("daepilot") });
    folder = daemon.folder;
    writeFileSync(join(folder, "package.json"), '{ "type": "module" }');
  });
  afterEach(async () => {
    for (const run of cleanup.splice(0).reverse()) await run();
    await daemon.close();
  });

  function start(name: string, env: Record<string, string> = {}, text = code(name)) {
    ran.add(name);
    writeFileSync(join(folder, `${name}.ts`), text);
    const args = ["--import", useSrc, `${name}.ts`];
    const child = spawn(process.execPath, args, { cwd: folder, env: { ...process.env, ...env }, windowsHide: true });
    cleanup.push(() => child.kill());
    const app = { child, out: "", err: "", ended: once(child, "close") };
    child.stdout.on("data", (data) => (app.out += data));
    child.stderr.on("data", (data) => (app.err += data));
    return app;
  }

  /** What it printed. */
  async function run(name: string, env?: Record<string, string>, text?: string): Promise<string> {
    const app = start(name, env, text);
    const [exit] = await app.ended;
    assert.equal(exit, 0, app.err || app.out);
    return app.out;
  }

  const answers = (agent: ScriptedAgent) => void (daemon.agent = agent);

  test("hello, and what the user is asked", async () => {
    answers(() => "Rhine, Danube, Loire");
    assert.equal(await run("hello"), "Rhine, Danube, Loire\n");
    assert.equal(daemon.asked.length, 1);
    // The guide shows it. A Korean Windows would ask in Korean, a consent file doesn't.
    assert.match(daemon.asked[0]!, /^“My App” asks:\n\nAllow it to give tasks to your coding agent\?\n\n.*node/);
  });

  test("stream", async () => {
    answers(async ({ say }) => {
      say("Blue ");
      say("light");
    });
    const lines = (await run("stream")).trimEnd().split("\n");
    assert.equal(lines.at(-1), "Blue light");
    assert.equal(lines.at(-2), '["Blue light"]');
  });

  test("schema", async () => {
    answers(({ schema }) => (schema ? { cities: [{ name: "Madrid", population: 3_400_000 }] } : "none"));
    assert.equal(await run("schema"), "Madrid: 3400000\n");
  });

  test("continue", async () => {
    answers(({ prompt, earlier }) => [...earlier, prompt].join(" / "));
    const name = "Suggest a name for a small bakery.";
    assert.equal(await run("continue"), `${name}\n${name} / Shorter, please.\n`);
  });

  test("choose", async () => {
    answers(() => "Rhine, Danube, Loire");
    const [list, answer] = (await run("choose")).split("\n");
    assert.match(list!, /^\[\["Claude Code"/);
    assert.equal(answer, "Rhine, Danube, Loire");
  });

  test("folder: a no and a yes in the terminal", async () => {
    answers(async ({ use }) => ((await use("Write", write)) ? "Written." : "Not written."));
    for (const [key, said] of [["n", "Not written."], ["y", "Written."]] as const) {
      const app = start("folder");
      await until(() => app.out.includes("(y/n)") || app.child.exitCode !== null);
      app.child.stdin.write(`${key}\n`);
      assert.equal((await app.ended)[0], 0, app.err);
      assert.match(app.out, /^Write \{\n {2}"file_path": "README.md",\n {2}"content": "# Hello"/);
      assert.ok(app.out.endsWith(`${said}\n`), app.out);
    }
  });

  test("waiting", async () => {
    answers(async ({ use }) => ((await use("Write", write)) ? "Written." : "Not written."));
    const lines = (await run("waiting")).trimEnd().split("\n");
    assert.equal(lines[0], "[[]]");
    assert.deepEqual(JSON.parse(lines[1]!)[0][0].input, write);
    assert.deepEqual(lines.slice(2).sort(), ["Written.", "[[]]"]);
  });

  test("read-only", async () => {
    answers(async ({ use, readOnly }) => `${readOnly} ${await use("Write", write)}`);
    assert.equal(await run("read-only"), "true false\n");
  });

  test("errors", async () => {
    answers(({ prompt }) => {
      throw new DaepilotError(prompt as "agent_login", `it is ${prompt}`);
    });
    const [login, limit, failed] = (await run("errors")).split("\n");
    assert.match(login!, /isn't logged in/);
    assert.match(limit!, /limit is reached. It says: it is agent_limit/);
    assert.match(failed!, /stopped with an error: it is agent_failed/);
  });

  test("later: stopped, and started again", async () => {
    let go = () => {};
    let turns = 0;
    answers(async () => {
      turns++;
      await new Promise<void>((done) => (go = done));
      return "Once upon a time";
    });
    const first = start("later");
    await until(() => turns);
    // Only then is its id in the file.
    await until(() => existsSync(join(folder, "task.txt")));
    first.child.kill();
    await first.ended;
    const second = start("later");
    go();
    assert.equal((await second.ended)[0], 0, second.err);
    assert.equal(second.out, "Once upon a time\n");
    assert.equal(turns, 1);
  });

  test("many: the question goes before the parts that wait", async () => {
    const order: string[] = [];
    const go: (() => void)[] = [];
    answers(async ({ prompt }) => {
      order.push(prompt);
      if (prompt.startsWith("fill")) await new Promise<void>((done) => go.push(done));
      return "x";
    });
    const filler = await connect({ app: "filler", name: "Filler" });
    cleanup.push(() => filler.close());
    for (let i = 0; i < 4; i++) await filler.run(`fill ${i}`);
    const app = start("many");
    await until(() => app.out.includes('["question","queued"]') || app.child.exitCode !== null);
    await until(() => go.length === 4);
    // One place first: those that begin together may be heard in any order.
    go.shift()!();
    await until(() => order.length > 4);
    for (const end of go) end();
    assert.equal((await app.ended)[0], 0, app.err);
    assert.equal(order[4], "What is a lighthouse?");
    assert.match(app.out, /^\["part 0","queued"\]$/m);
    assert.match(app.out, /^\["question","done"\]$/m);
  });

  test("web: only its own page may ask", async () => {
    let asked = 0;
    answers(({ prompt }) => `${++asked}. ${prompt}`);
    const port = await freePort();
    const app = start("web", {}, code("web").replaceAll("4321", `${port}`));
    const own = `127.0.0.1:${port}`;
    const ask = (method: string, path: string, headers: object) =>
      new Promise<[number?, string?]>((done) => {
        const call = request({ port, host: "127.0.0.1", method, path, headers: { host: own, ...headers } }, async (answer) => {
          done([answer.statusCode, Buffer.concat(await answer.toArray()).toString()]);
        });
        call.on("error", () => done([]));
        call.end(method === "POST" ? "안녕" : undefined);
      });
    await until(async () => (await ask("GET", "/", {}))[0] === 200 || app.child.exitCode !== null);
    assert.match((await ask("GET", "/", {}))[1]!, /<form>/);
    assert.equal((await fetch(`http://${own}/`)).headers.get("x-frame-options"), "DENY");
    for (const headers of [{}, { origin: "https://evil.example" }, { origin: "null" }, { origin: `http://${own}`, host: `evil.example:${port}` }]) {
      assert.deepEqual(await ask("POST", "/ask", headers), [403, ""]);
    }
    assert.deepEqual(await ask("GET", "/", { host: "evil.example" }), [403, ""]);
    assert.equal(daemon.asked.length, 0);
    assert.deepEqual(await ask("POST", "/ask", { origin: `http://${own}` }), [200, "1. 안녕"]);
    // The user removed the app and says no: the next time somebody asks, they are asked again.
    await promisify(execFile)(program("daepilot"), ["apps", "remove", "my-app"], { windowsHide: true });
    daemon.consent = "deny";
    assert.equal((await ask("POST", "/ask", { origin: `http://${own}` }))[0], 500);
    daemon.consent = "allow";
    assert.deepEqual(await ask("POST", "/ask", { origin: `http://${own}` }), [200, "2. 안녕"]);
  });

  test("process: a second copy of the app finds the server", async () => {
    writeFileSync(
      join(folder, "server.js"),
      `import { existsSync } from "node:fs";
      console.log("listening " + process.env.FROM_THE_APP);
      setInterval(() => existsSync("stop") && process.exit(3), 10);`,
    );
    const env = { FROM_THE_APP: "yes" };
    const first = start("process", env);
    await until(() => first.out.includes("listening yes") || first.child.exitCode !== null);
    const second = start("process", { FROM_THE_APP: "no" });
    await until(() => second.out.includes("listening yes") || second.child.exitCode !== null);
    writeFileSync(join(folder, "stop"), "");
    for (const app of [first, second]) {
      assert.equal((await app.ended)[0], 0, app.err);
      assert.equal(app.out, "listening yes\nIt ended with 3.\n");
    }
  });

  test("terminal", async () => {
    assert.match(await run("terminal"), /exit/);
  });

  /** The folder `extension`, as the guide makes it, with the code of one of its blocks. */
  async function bundle(name: string, text = code(name)): Promise<void> {
    mkdirSync(join(folder, "extension"), { recursive: true });
    writeFileSync(join(folder, "extension/daepilot.json"), code("manifest"));
    ran.add(name).add("manifest");
    await build({
      stdin: { contents: text, loader: "ts", resolveDir: folder },
      alias: { "@daepilot/sdk": fileURLToPath(new URL("../../src/index.ts", import.meta.url)) },
      bundle: true,
      platform: "node",
      format: "esm",
      outfile: join(folder, "extension/main.mjs"),
    });
  }

  test("an extension: bundled, installed once, asked", async () => {
    answers(({ prompt }) => prompt.replace("Summarize this in one sentence:\n", "In short: "));
    await bundle("extension");
    for (let i = 0; i < 2; i++) {
      const out = await run("install");
      assert.match(out, /^my-app-digest digested \{ summary: 'In short: …' \}$/m);
      assert.match(out, /^In short: …$/m);
    }
    assert.equal(daemon.asked.filter((question) => /install the extension my-app-digest 1\.0\.0/.test(question)).length, 1);
  });

  test("an extension that keeps something, and one with a mistake", async () => {
    await bundle("keep");
    assert.match(await run("develop"), /^running \n(.*\n)*.* daepilot version 1\.0\.0 starts\n/);
    const app = await connect({ app: "my-app", name: "My App" });
    cleanup.push(() => app.close());
    const { extensions } = app;
    assert.deepEqual(await extensions.call("my-app-digest", "add", "one"), ["one"]);
    await bundle("keep", `console.log("new code");\n${code("keep")}`);
    assert.match(await run("develop"), / stdout new code\n/);
    assert.deepEqual(await extensions.call("my-app-digest", "add", "two"), ["one", "two"]);
    await bundle("keep", 'throw new Error("a mistake");');
    const out = await run("develop");
    assert.match(out, /^starting it ended \(exit/);
    assert.match(out, / stderr Error: a mistake\n/);
  });

  test("invite, and the phone", async () => {
    const relay = new Relay();
    cleanup.push(() => relay.stop());
    await relay.start();
    const options = `{ relay: "${relay.url}", relayToken: "${relay.token}" }`;
    const text = code("invite").replace('{ relay: "wss://relay.example.com" }', options);
    const [link, expiresAt] = JSON.parse(await run("invite", {}, text));
    assert.ok(expiresAt > Date.now());
    answers(() => "Lima");
    const said = (await run("phone", { LINK: link })).trimEnd().split("\n");
    assert.deepEqual([said[0], said.at(-1)], ['["connected",null]', '["ended","closed"]']);
    assert.ok(said.includes('["Lima"]'));
  });

  test("dashboard", async () => {
    await run("dashboard");
    assert.match(daemon.opened!, /^http:\/\/127\.0\.0\.1:\d+\/#\w+/);
  });

  test("testing", async () => {
    const out = await run("testing", { DAEPILOT_BIN: program("daepilot") });
    assert.match(out, /pass 1/);
  });

  after(() => {
    // That one is in test/install.test.ts.
    const all = blocks.filter(({ name }) => name && name !== "electron").map(({ name }) => name);
    assert.deepEqual([...ran].sort(), all.sort());
  });
});
