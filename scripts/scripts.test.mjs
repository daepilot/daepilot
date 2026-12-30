// node --test "scripts/*.test.mjs"

import assert from "node:assert/strict";
import { spawnSync } from "node:child_process";
import { cpSync, existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { afterEach, beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const members = JSON.parse(readFileSync(join(root, "Cargo.toml"), "utf8").match(/^members = (\[.*\])/m)[1]);
const ALL = ["win32-x64.exe", "win32-arm64.exe", "darwin-x64", "darwin-arm64", "linux-x64", "linux-arm64"];

// A copy of what the scripts read.
let repo;
let programs;

beforeEach(() => {
  repo = mkdtempSync(join(tmpdir(), "daepilot-scripts-"));
  const files = ["LICENSE", "Cargo.toml", "Cargo.lock", "sdk/package.json", "sdk/package-lock.json", "sdk/src/version.ts", "daemon/THIRD-PARTY.txt"];
  const scripts = ["scripts/version.mjs", "scripts/npm.mjs"];
  for (const file of [...files, ...scripts, ...members.map((m) => `${m}/Cargo.toml`)]) {
    cpSync(join(root, file), join(repo, file));
  }
  mkdirSync(join(repo, "sdk/dist"));
  writeFileSync(join(repo, "sdk/dist/index.js"), "");
  programs = join(repo, "programs");
  mkdirSync(programs);
});

afterEach(() => rmSync(repo, { recursive: true, force: true }));

function run(script, ...args) {
  const { status, stdout, stderr } = spawnSync(process.execPath, [join(repo, "scripts", script), ...args], { encoding: "utf8" });
  return { status, stdout: stdout.trim(), stderr };
}

function edit(file, change) {
  const text = readFileSync(join(repo, file), "utf8");
  const changed = change(text);
  assert.notEqual(changed, text, file);
  writeFileSync(join(repo, file), changed);
}

// Every computer's program but this one's, which would be asked for its version.
const putPrograms = () => {
  for (const name of ALL) if (!name.startsWith(`${process.platform}-${process.arch}`)) writeFileSync(join(programs, `daepilot-${name}`), name);
};
const manifest = (name) => JSON.parse(readFileSync(join(repo, "out", name, "package.json"), "utf8"));

test("a version is set everywhere, and one that differs is found", () => {
  assert.equal(run("version.mjs").status, 0);
  assert.equal(run("version.mjs", "7.8.9-rc.1").status, 0);
  assert.equal(run("version.mjs").stdout, "7.8.9-rc.1");
  assert.match(readFileSync(join(repo, "sdk/src/version.ts"), "utf8"), /"7\.8\.9-rc\.1"/);
  // nobody else's version was touched
  const others = (text) => text.split("\n[[package]]").filter((p) => p.includes("\nsource = "));
  assert.deepEqual(others(readFileSync(join(repo, "Cargo.lock"), "utf8")), others(readFileSync(join(root, "Cargo.lock"), "utf8")));

  edit("sdk/src/version.ts", (text) => text.replace("7.8.9", "7.8.8"));
  const { status, stderr } = run("version.mjs");
  assert.equal(status, 1);
  assert.match(stderr, /7\.8\.8-rc\.1 {2}sdk\/src\/version\.ts/);
});

test("what isn't a version, or has its own, is refused", () => {
  assert.match(run("version.mjs", "1.2").stderr, /not a version/);
  edit("client/Cargo.toml", (text) => text.replace("version.workspace = true", 'version = "3.0.0"'));
  assert.match(run("version.mjs").stderr, /client\/Cargo\.toml has a version of its own/);
});

test("lines that end the Windows way", () => {
  for (const file of ["Cargo.toml", "Cargo.lock", "sdk/package.json", "sdk/package-lock.json", "client/Cargo.toml"]) {
    edit(file, (text) => text.replaceAll("\r\n", "\n").replaceAll("\n", "\r\n"));
  }
  assert.equal(run("version.mjs", "7.8.9").status, 0);
  assert.equal(run("version.mjs").stdout, "7.8.9");
});

test("a package for each program, and the SDK that brings them", () => {
  putPrograms();
  const made = run("npm.mjs", programs, join(repo, "out"), "--partial");
  assert.equal(made.status, 0, made.stderr);
  const { version } = manifest("sdk");
  const wanted = manifest("sdk").optionalDependencies;
  for (const [name, dependency] of Object.entries(wanted)) {
    const [, os, cpu] = name.match(/^@daepilot\/bin-(\w+)-(\w+)$/);
    const its = manifest(`bin-${os}-${cpu}`);
    assert.deepEqual([its.name, its.version, its.os, its.cpu, its.private], [name, version, [os], [cpu], undefined]);
    assert.equal(dependency, version);
    // the licences of what is in the program go with it
    assert.ok(its.files.includes("THIRD-PARTY.txt"));
    assert.match(readFileSync(join(repo, "out", `bin-${os}-${cpu}`, "THIRD-PARTY.txt"), "utf8"), /^ring [\d.]+: /m);
    const program = os === "win32" ? "daepilot.exe" : "daepilot";
    assert.match(readFileSync(join(repo, "out", `bin-${os}-${cpu}`, "bin", program), "utf8"), new RegExp(`^${os}-${cpu}`));
  }
  assert.ok(Object.keys(wanted).length >= 5);
  assert.equal(manifest("sdk").private, undefined);
  assert.equal(manifest("sdk").scripts, undefined);
  assert.ok(existsSync(join(repo, "out/sdk/dist/index.js")));
});

test("`daepilot` is the SDK of the same version by another name", () => {
  putPrograms();
  assert.equal(run("version.mjs", "7.8.9").status, 0);
  const made = run("npm.mjs", programs, join(repo, "out"), "--partial");
  assert.equal(made.status, 0, made.stderr);
  const its = manifest("daepilot");
  assert.deepEqual([its.name, its.version, its.private], ["daepilot", "7.8.9", undefined]);
  assert.deepEqual(its.dependencies, { "@daepilot/sdk": "7.8.9" });
  assert.deepEqual(Object.keys(its.exports), Object.keys(manifest("sdk").exports));
  for (const file of Object.values(its.exports).flatMap((entry) => Object.values(entry))) {
    assert.ok(existsSync(join(repo, "out/daepilot", file)), file);
    assert.ok(its.files.includes(file.slice(2)), file);
  }
  assert.deepEqual([its.bin, manifest("sdk").bin], [{ daepilot: "cli.js" }, { daepilot: "dist/cli.js" }]);
  assert.ok(existsSync(join(repo, "out/daepilot/cli.js")) && its.files.includes("cli.js"));
  assert.match(readFileSync(join(repo, "out/daepilot/README.md"), "utf8"), /official name of this package is \[`@daepilot\/sdk`\]/);
});

test("a missing program is an error", () => {
  putPrograms();
  rmSync(join(programs, process.platform === "linux" ? "daepilot-darwin-x64" : "daepilot-linux-x64"));
  const { status, stderr } = run("npm.mjs", programs, join(repo, "out"));
  assert.equal(status, 1);
  assert.match(stderr, process.platform === "linux" ? /darwin-x64/ : /linux-x64/);
  assert.ok(!existsSync(join(repo, "out")));
});

test("nothing to publish without a licence", () => {
  putPrograms();
  rmSync(join(repo, "LICENSE"));
  const make = () => run("npm.mjs", programs, join(repo, "out"), "--partial");
  const refused = () => {
    const { status, stderr } = make();
    assert.equal(status, 1);
    assert.match(stderr, /without a licence/);
    assert.ok(!existsSync(join(repo, "out")));
  };
  // its name without its text, and its text without its name
  refused();
  writeFileSync(join(repo, "LICENSE"), "the text");
  edit("sdk/package.json", (text) => text.replace(/ {2}"license": "[^"]*",\r?\n/, ""));
  refused();
  edit("sdk/package.json", (text) => text.replace('"type":', '"license": "TEST",\n  "type":'));
  assert.equal(make().status, 0);
  for (const name of ["sdk", "bin-win32-arm64", "daepilot"]) {
    assert.equal(manifest(name).license, "TEST");
    assert.equal(manifest(name).private, undefined);
    assert.equal(readFileSync(join(repo, "out", name, "LICENSE"), "utf8"), "the text");
  }

  // what can't be published needs none
  rmSync(join(repo, "out"), { recursive: true });
  rmSync(join(repo, "LICENSE"));
  edit("sdk/package.json", (text) => text.replace('"type":', '"private": true,\n  "type":'));
  assert.equal(make().status, 0);
  for (const name of ["sdk", "bin-win32-arm64", "daepilot"]) assert.equal(manifest(name).private, true);
});
