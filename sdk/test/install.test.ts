// The whole way for an app that only has the packages, with the real daemon (`cargo build` first) in temporary homes.

import assert from "node:assert/strict";
import { execFileSync, execSync, spawn, spawnSync, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { chmodSync, cpSync, existsSync, mkdirSync, mkdtempSync, readdirSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { runInNewContext } from "node:vm";
import { afterEach, beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { build } from "esbuild";
import ts from "typescript";
import { VERSION } from "../src/index.ts";
import { waitFor } from "./fake-daemon.ts";
import { code } from "./guide.ts";

const root = fileURLToPath(new URL("../..", import.meta.url));
const exe = process.platform === "win32" ? "daepilot.exe" : "daepilot";
const target = `${process.platform}-${process.arch}`;
const built = process.env.DAEPILOT_TEST_BIN ?? join(root, "target", "debug", exe);
const skip = [built, join(root, "sdk", "dist", "index.js")].find((file) => !existsSync(file));
const options = { skip: skip && `${skip} isn't built`, timeout: 180_000 };

/** As long as the version, and older or newer than any real one. */
const older = `0.0.${"1".repeat(VERSION.length - 4)}`;
const newer = `9.9.${"9".repeat(VERSION.length - 4)}`;

let folder: string;
let home: string;
let env: NodeJS.ProcessEnv;
let apps: ChildProcess[];

beforeEach(() => {
  folder = mkdtempSync(join(tmpdir(), "daepilot-install-"));
  home = join(folder, "home");
  apps = [];
  writeFileSync(join(folder, "consent"), "allow");
  // The daemon answers for the user, and there is no other daepilot in reach.
  env = { ...process.env, DAEPILOT_HOME: home, DAEPILOT_CONSENT: join(folder, "consent"), PATH: "" };
  delete env.DAEPILOT_BIN;
});

afterEach(async () => {
  for (const app of apps) app.kill();
  if (!skip) {
    try {
      execFileSync(built, ["daemon", "stop"], { env, stdio: "ignore" });
    } catch {
      // none runs
    }
  }
  // Windows holds on to a program for a moment after it ended.
  rmSync(folder, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
});

/** The program with another version number in it. */
function program(version: string, to: string): void {
  const bytes = readFileSync(built);
  for (let at = 0; (at = bytes.indexOf(VERSION, at)) >= 0; at += version.length) bytes.write(version, at);
  writeFileSync(to, bytes);
  chmodSync(to, 0o755);
  if (process.platform === "darwin") execFileSync("codesign", ["-f", "-s", "-", to]);
}

/** An app in a folder of its own, its packages as `scripts/npm.mjs` makes them. */
function make(name: string, version = VERSION): string {
  const app = join(folder, name);
  const programs = join(folder, `${name}-programs`);
  mkdirSync(programs);
  cpSync(built, join(programs, `daepilot-${target}${process.platform === "win32" ? ".exe" : ""}`));
  const packages = join(folder, `${name}-packages`);
  execFileSync(process.execPath, [join(root, "scripts", "npm.mjs"), programs, packages, "--partial"]);
  const modules = join(app, "node_modules", "@daepilot");
  mkdirSync(modules, { recursive: true });
  renameSync(join(packages, "sdk"), join(modules, "sdk"));
  renameSync(join(packages, `bin-${target}`), join(modules, `bin-${target}`));
  if (version !== VERSION) {
    // As if that version of the packages had been installed.
    program(version, join(modules, `bin-${target}`, "bin", exe));
    writeFileSync(join(modules, "sdk", "dist", "version.js"), `export const VERSION = "${version}";\n`);
  }
  writeFileSync(
    join(app, "main.mjs"),
    `import { createInterface } from "node:readline";
     import { connect } from "@daepilot/sdk";
     const say = (what) => console.log(JSON.stringify(what));
     const daepilot = await connect({ app: "${name}", name: "${name}", grants: ["process"], program: process.env.PROGRAM })
       .catch(({ kind, message }) => (say({ kind, message }), process.exit(1)));
     say("connected");
     for await (const line of createInterface({ input: process.stdin })) {
       try {
         say((await eval(line)) ?? null);
       } catch ({ kind, message }) {
         say({ kind, message });
       }
     }
     await daepilot.close();`,
  );
  return app;
}

/** Runs an app: what it says first, and a way to have it do something. */
async function run(app: string, more: NodeJS.ProcessEnv = {}) {
  const child = spawn(process.execPath, ["main.mjs"], { cwd: app, env: { ...env, ...more }, stdio: ["pipe", "pipe", "inherit"] });
  apps.push(child);
  const lines = createInterface({ input: child.stdout! })[Symbol.asyncIterator]();
  const next = async () => JSON.parse((await lines.next()).value);
  const first = await next();
  return { first, does: (code: string) => (child.stdin!.write(`${code}\n`), next()) };
}

const daemon = () => JSON.parse(readFileSync(join(home, "daemon.json"), "utf8"));
const runs = (version: string) => existsSync(join(home, "daemon.json")) && daemon().version === version;
const starts = () => readFileSync(join(home, "daemon.log"), "utf8").match(/started: pid/g)?.length;
const forever = `{ name: "a", command: [process.execPath, "-e", "setInterval(() => {}, 1000)"], keep: true }`;

test("nothing installed: the package's program is, starts and is connected to", options, async () => {
  const app = make("one");
  const one = await run(app);
  assert.equal(one.first, "connected");
  assert.equal((await one.does("daepilot.status()")).version, VERSION);
  assert.ok(existsSync(join(home, "bin", exe)));

  // a newer app while a program of the first one runs: it doesn't wait, and works with the daemon that is there
  const started = await one.does(`daepilot.process.start(${forever}).then((p) => p.name)`);
  assert.equal(started, "a");
  const two = await run(make("two", newer));
  assert.equal(two.first, "connected");
  assert.equal((await two.does("daepilot.status()")).version, VERSION);
  assert.equal(await two.does(`daepilot.process.start(${forever}).then((p) => p.name)`), "a");
  await one.does(`daepilot.process.open("a").then((p) => p.kill())`);
  assert.equal((await two.does("daepilot.status()")).version, VERSION);
  await two.does(`daepilot.process.open("a").then((p) => p.kill())`);
  await waitFor(() => runs(newer));
  assert.equal((await one.does("daepilot.status()")).version, newer);
  assert.equal((await two.does("daepilot.status()")).version, newer);

  // an older app leaves it alone
  const three = await run(make("three", older));
  assert.equal((await three.does("daepilot.status()")).version, newer);
  assert.equal(starts(), 2);

  // a crash: the installed one comes back
  const { pid } = daemon();
  process.kill(pid, "SIGKILL");
  await waitFor(() => daemon().pid !== pid);
  // for all of them
  for (const app of [one, two, three]) assert.equal((await app.does("daepilot.status()")).version, newer);

  // stopped by the user: only something new starts it
  execFileSync(join(home, "bin", exe), ["daemon", "stop"], { env });
  assert.deepEqual(await one.does("daepilot.process.list()"), { kind: "disconnected", message: "daepilot was stopped" });
  assert.deepEqual(await two.does("daepilot.process.list()"), { kind: "disconnected", message: "daepilot was stopped" });
  assert.equal(starts(), 3);
  assert.equal(await one.does(`daepilot.process.start(${forever}).then((p) => p.name)`), "a");
  assert.equal((await two.does("daepilot.status()")).version, newer);
  assert.equal(starts(), 4);
});

test("`daepilot`, installed by npm into an empty folder, is the SDK", options, async () => {
  make("made");
  const app = join(folder, "app");
  const packed = join(app, "packed");
  mkdirSync(packed, { recursive: true });
  const npm = (...args: string[]) => {
    const quiet = ["--offline", "--ignore-scripts", "--no-audit", "--no-fund", "--loglevel=error"];
    const its = { ...process.env, npm_config_cache: join(folder, "npm-cache"), npm_config_update_notifier: "false" };
    // In a shell, as Windows needs one for npm.
    execSync(["npm", ...args, ...quiet].join(" "), { cwd: app, env: its, stdio: ["ignore", "ignore", "inherit"] });
  };
  // Where the registry would be: what the SDK needs is packed too, from what this repository installed.
  const from = join(app, "from");
  const [made, noble] = [join(folder, "made", "node_modules", "@daepilot"), join(root, "sdk", "node_modules", "@noble")];
  cpSync(join(folder, "made-packages", "daepilot"), join(from, "daepilot"), { recursive: true });
  for (const name of ["sdk", `bin-${target}`]) cpSync(join(made, name), join(from, name), { recursive: true });
  for (const name of ["ciphers", "curves", "hashes"]) cpSync(join(noble, name), join(from, name), { recursive: true });
  npm("pack", ...readdirSync(from).map((name) => `./from/${name}`), "--pack-destination", "packed");
  rmSync(from, { recursive: true });
  writeFileSync(join(app, "package.json"), '{ "type": "module" }');
  npm("install", ...readdirSync(packed).map((file) => `./packed/${file}`));
  // One SDK, not another one inside of `daepilot`.
  assert.ok(!existsSync(join(app, "node_modules", "daepilot", "node_modules")));

  writeFileSync(
    join(app, "main.mjs"),
    `import { connect } from "daepilot";
     const daepilot = await connect({ app: "short", name: "Short" });
     console.log((await daepilot.status()).version);
     await daepilot.close();
     for (const entry of ["", "/device", "/testing"]) {
       const [short, sdk] = await Promise.all([import("daepilot" + entry), import("@daepilot/sdk" + entry)]);
       const names = Object.keys(sdk);
       console.log(names.length > 0 && names.join() === Object.keys(short).join() && names.every((name) => short[name] === sdk[name]));
     }`,
  );
  const said = execFileSync(process.execPath, ["main.mjs"], { cwd: app, env, encoding: "utf8" });
  assert.deepEqual(said.trim().split("\n"), [VERSION, "true", "true", "true"]);

  // Its command, as npx runs it: what only looks installs nothing, and what starts a daemon starts the installed one.
  const bin = join(app, "node_modules", ".bin");
  const daepilot = (home: string, ...args: string[]) => {
    const its = { ...env, DAEPILOT_HOME: home, PATH: [bin, dirname(process.execPath), process.env.PATH].join(delimiter) };
    const { status, stdout, stderr } = spawnSync(`daepilot ${args.join(" ")}`, { cwd: app, env: its, encoding: "utf8", shell: true, timeout: 60_000 });
    return { status, said: (stdout + stderr).trim() };
  };
  const fresh = join(folder, "fresh");
  assert.deepEqual(daepilot(fresh, "--version"), { status: 0, said: `daepilot ${VERSION}` });
  assert.deepEqual(daepilot(fresh, "status"), { status: 1, said: "the daemon isn't running" });
  assert.ok(!existsSync(join(fresh, "bin")));
  try {
    const { status, said } = daepilot(fresh, "open", "--url");
    assert.equal(status, 0, said);
    assert.match(said, /^http:\/\/127\.0\.0\.1:\d+\/#/);
    assert.ok(existsSync(join(fresh, "bin", exe)));
    assert.match(daepilot(fresh, "status").said, new RegExp(VERSION));
  } finally {
    assert.equal(daepilot(fresh, "daemon", "stop").status, 0);
  }

  // The types: right, wrong, and all names of them.
  const main = join(app, "main.ts");
  writeFileSync(
    main,
    `import { connect, type Daepilot, type RunOptions } from "daepilot";
     import { pair } from "daepilot/device";
     import { startTestDaemon, type TestDaemon } from "daepilot/testing";
     import * as sdk from "@daepilot/sdk";
     const how: RunOptions = { readOnly: true };
     const daepilot: Daepilot = await connect({ app: "short", name: "Short" });
     export const text: string = await (await daepilot.run("hi", how)).result();
     export const same: typeof connect = sdk.connect;
     export const daemon: TestDaemon = await startTestDaemon();
     // @ts-expect-error: the app has no name
     await connect({ app: "short" });
     // @ts-expect-error: not an invitation
     await pair(1, { name: "x" });`,
  );
  for (const [module, moduleResolution] of [
    [ts.ModuleKind.NodeNext, ts.ModuleResolutionKind.NodeNext],
    [ts.ModuleKind.ESNext, ts.ModuleResolutionKind.Bundler],
  ] as const) {
    const typeRoots = [join(root, "sdk", "node_modules", "@types")];
    const how = { module, moduleResolution, target: ts.ScriptTarget.ES2023, strict: true, noEmit: true, typeRoots, types: ["node"] };
    const program = ts.createProgram([main], how);
    const wrong = ts.getPreEmitDiagnostics(program).map(({ messageText }) => ts.flattenDiagnosticMessageText(messageText, "\n"));
    assert.deepEqual(wrong, []);
    const checker = program.getTypeChecker();
    const names = (entry: string) => {
      const { resolvedModule } = ts.resolveModuleName(entry, main, how, ts.sys, undefined, undefined, ts.ModuleKind.ESNext);
      const file = program.getSourceFile(resolvedModule!.resolvedFileName)!;
      return checker.getExportsOfModule(checker.getSymbolAtLocation(file)!).map((its) => its.name).sort();
    };
    for (const entry of ["", "/device", "/testing"]) {
      assert.deepEqual(names(`daepilot${entry}`), names(`@daepilot/sdk${entry}`));
    }
    assert.ok(names("daepilot").includes("AgentInfo"));
  }

  // In a page.
  const page = async (code: string) => {
    const stdin = { contents: code, resolveDir: app };
    const { outputFiles } = await build({ stdin, bundle: true, write: false, platform: "browser", format: "iife", globalName: "sdk", logLevel: "silent" });
    return outputFiles[0]!.text;
  };
  const failed = runInNewContext(`${await page('export * from "daepilot"')}; sdk.connect({}).catch((error) => error)`);
  assert.match((await failed).message, /doesn't work in a browser/);
  assert.match(await page('export * from "daepilot/device"'), /pair/);
});

test("two apps of different versions that start at the same moment", options, async () => {
  const both = [make("one"), make("two", newer)];
  for (let round = 0; round < Number(process.env.TEST_ROUNDS ?? 3); round++) {
    const running = await Promise.all(both.map((app) => run(app)));
    assert.deepEqual(running.map(({ first }) => first), ["connected", "connected"], `round ${round}`);
    await waitFor(() => runs(newer));
    for (const app of running) assert.equal((await app.does("daepilot.status()")).version, newer);
    assert.ok(starts()! <= 2);
    for (const app of apps.splice(0)) {
      app.stdin!.end();
      await once(app, "exit");
    }
    execFileSync(join(home, "bin", exe), ["daemon", "stop"], { env });
    rmSync(home, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  }
});

test("an app's own tests run with the package's program, and install nothing", options, () => {
  const app = make("tested");
  writeFileSync(
    join(app, "main.mjs"),
    `import { connect } from "@daepilot/sdk";
     import { startTestDaemon } from "@daepilot/sdk/testing";
     const daemon = await startTestDaemon();
     const daepilot = await connect({ app: "tested", name: "Tested", grants: ["process"] });
     console.log((await daepilot.status()).version);
     await daepilot.close();
     await daemon.close();`,
  );
  const said = execFileSync(process.execPath, ["main.mjs"], { cwd: app, env, encoding: "utf8" });
  assert.equal(said.trim(), VERSION);
  assert.ok(!existsSync(home));
});

for (const format of ["esm", "cjs"] as const) {
  test(`an app bundled into one file (${format}), with the program beside it`, options, async () => {
    const app = make("bundled");
    const main = join(app, "main.mjs");
    // Without `await` outside of a function, which CommonJS doesn't have.
    writeFileSync(
      main,
      `import { connect } from "@daepilot/sdk";
       connect({ app: "bundled", name: "Bundled", program: process.env.PROGRAM })
         .then(async (daepilot) => {
           console.log((await daepilot.status()).version);
           await daepilot.close();
         })
         .catch(({ kind }) => console.log(kind));`,
    );
    const alone = join(folder, "alone");
    const file = join(alone, format === "esm" ? "main.mjs" : "main.cjs");
    await build({ entryPoints: [main], outfile: file, bundle: true, platform: "node", format, logLevel: "silent" });
    const program = join(alone, exe);
    renameSync(join(app, "node_modules", "@daepilot", `bin-${target}`, "bin", exe), program);
    const run = (more: NodeJS.ProcessEnv) =>
      execFileSync(process.execPath, [file], { cwd: alone, env: { ...env, ...more }, encoding: "utf8" }).trim();
    assert.equal(run({}), "daemon_missing");
    assert.equal(run({ PROGRAM: program }), VERSION);
  });
}

test("the guide's Electron app: the SDK in app.asar, the program beside it", options, () => {
  // A folder stands in for the archive, and a few lines for Electron.
  const resources = join(folder, "resources");
  const app = join(resources, "app.asar");
  const modules = join(app, "node_modules");
  mkdirSync(resources);
  renameSync(make("packed"), app);
  const unpacked = join(resources, "app.asar.unpacked", "node_modules", "@daepilot");
  mkdirSync(unpacked, { recursive: true });
  renameSync(join(modules, "@daepilot", `bin-${target}`), join(unpacked, `bin-${target}`));
  mkdirSync(join(modules, "electron"));
  writeFileSync(join(modules, "electron", "package.json"), '{ "type": "module", "exports": "./index.js" }');
  writeFileSync(
    join(modules, "electron", "index.js"),
    `export const app = { isPackaged: true };
     export const ipcMain = { handle: (_, answer) => (globalThis.ask = answer) };
     process.resourcesPath = ${JSON.stringify(resources)};`,
  );
  const more = `globalThis.explain = (error) => error.kind;
    // Two windows, before there is a connection.
    console.log(JSON.stringify(await Promise.all([globalThis.ask({}, "hi"), globalThis.ask({}, "ho")])));
    await (await connection).close();`;
  writeFileSync(join(app, "main.ts"), `// @ts-nocheck\n${code("electron")}\n${more}`);
  writeFileSync(join(app, "package.json"), '{ "type": "module" }');
  // No agent of this computer is found: that is how far it gets.
  const user = join(folder, "user");
  mkdirSync(user);
  const options = { cwd: app, env: { ...env, HOME: user, USERPROFILE: user }, encoding: "utf8" } as const;
  const said = execFileSync(process.execPath, ["main.ts"], options);
  assert.deepEqual(JSON.parse(said), [{ problem: "agent_missing" }, { problem: "agent_missing" }]);
  const log = readFileSync(join(home, "daemon.log"), "utf8");
  assert.equal(log.match(/register my-app/g)?.length, 1);
  assert.equal(log.match(/connection \d+: App my-app/g)?.length, 1);
  assert.ok(existsSync(join(home, "bin", exe)));
});

test("an app packed without the package gives the path", options, async () => {
  const app = make("packed");
  const from = join(app, "node_modules", "@daepilot", `bin-${target}`, "bin", exe);
  const beside = join(app, exe);
  renameSync(from, beside);
  const without = await run(app);
  assert.deepEqual(without.first, { kind: "daemon_missing", message: "daepilot is not installed on this computer" });
  const wrong = await run(app, { PROGRAM: join(app, "nothing-here") });
  assert.equal(wrong.first.kind, "daemon_missing");
  assert.match(wrong.first.message, /nothing-here/);
  const packed = await run(app, { PROGRAM: beside });
  assert.equal(packed.first, "connected");
  assert.ok(existsSync(join(home, "bin", exe)));
});
