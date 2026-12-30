// Makes the npm packages: the SDK, one for each computer's daepilot program, which npm picks from by itself, and
// `daepilot`, the SDK by a shorter name.
//
//   node scripts/npm.mjs <programs> <out> [--partial]
//
// <programs> holds daepilot-<platform>-<arch>[.exe]; all six, unless --partial. sdk/dist must be built.
// They are published by hand. With "private" in sdk/package.json they can't be.

import { execFileSync } from "node:child_process";
import { chmodSync, copyFileSync, cpSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { join, resolve } from "node:path";
import { fileURLToPath } from "node:url";

const TARGETS = ["win32-x64", "win32-arm64", "darwin-x64", "darwin-arm64", "linux-x64", "linux-arm64"];
const root = fileURLToPath(new URL("..", import.meta.url));

function fail(why) {
  console.error(why);
  process.exit(1);
}

const args = process.argv.slice(2);
const partial = args.includes("--partial");
const [programs, out, ...rest] = args.filter((arg) => arg !== "--partial");
if (!programs || !out || rest.length) fail("usage: node scripts/npm.mjs <programs> <out> [--partial]");
if (existsSync(out)) fail(`${out} is there already`);

execFileSync(process.execPath, [join(root, "scripts/version.mjs")], { stdio: ["ignore", "ignore", "inherit"] });
const { scripts, devDependencies, ...sdk } = JSON.parse(readFileSync(join(root, "sdk/package.json"), "utf8"));
const { version, license, private: isPrivate } = sdk;
const licence = join(root, "LICENSE");
if (!isPrivate && !(license && existsSync(licence))) {
  fail(
    "The packages can't be published without a licence: put its text into LICENSE and its SPDX name into " +
      '"license" in sdk/package.json, or set "private" there.',
  );
}
if (!existsSync(join(root, "sdk/dist/index.js"))) fail("sdk/dist isn't built: npm run build in sdk/");

const programOf = (target) => join(programs, `daepilot-${target}${target.startsWith("win32") ? ".exe" : ""}`);
const targets = TARGETS.filter((target) => existsSync(programOf(target)));
const missing = TARGETS.filter((target) => !targets.includes(target));
if (!targets.length || (missing.length && !partial)) fail(`not in ${programs}: ${missing.join(", ")}`);

const here = `${process.platform}-${process.arch}`;
if (targets.includes(here)) {
  const said = execFileSync(resolve(programOf(here)), ["--version"], { encoding: "utf8" }).trim();
  if (said !== `daepilot ${version}`) fail(`${programOf(here)} says it is "${said}", not ${version}`);
}

function write(name, manifest, fill) {
  const folder = join(out, name);
  mkdirSync(folder, { recursive: true });
  writeFileSync(join(folder, "package.json"), `${JSON.stringify(manifest, null, 2)}\n`);
  if (license && existsSync(licence)) copyFileSync(licence, join(folder, "LICENSE"));
  fill(folder);
  console.log(`${manifest.name}@${version}`);
}

for (const target of targets) {
  const [os, cpu] = target.split("-");
  const manifest = {
    name: `@daepilot/bin-${target}`,
    version,
    private: isPrivate,
    description: `The daepilot program for ${target}. @daepilot/sdk brings it.`,
    license,
    os: [os],
    cpu: [cpu],
    // Built against glibc.
    libc: os === "linux" ? ["glibc"] : undefined,
    files: ["bin", "THIRD-PARTY.txt"],
  };
  write(`bin-${target}`, manifest, (folder) => {
    mkdirSync(join(folder, "bin"));
    const program = join(folder, "bin", os === "win32" ? "daepilot.exe" : "daepilot");
    copyFileSync(programOf(target), program);
    // Artifacts lose it on their way.
    chmodSync(program, 0o755);
    copyFileSync(join(root, "daemon/THIRD-PARTY.txt"), join(folder, "THIRD-PARTY.txt"));
  });
}
const optionalDependencies = Object.fromEntries(targets.map((target) => [`@daepilot/bin-${target}`, version]));
write("sdk", { ...sdk, optionalDependencies }, (folder) => {
  cpSync(join(root, "sdk/dist"), join(folder, "dist"), { recursive: true });
  const readme = `# ${sdk.name}

${sdk.description}

[Guide](https://github.com/daepilot/daepilot/blob/main/docs/guide.md)
`;
  writeFileSync(join(folder, "README.md"), readme);
});

// What `@daepilot/sdk` is for whoever asks, Node, a bundler for a page or TypeScript, is decided there: so there is no
// entry for browsers here.
const entries = Object.keys(sdk.exports).map((entry) => [entry, entry === "." ? "index" : entry.slice(2)]);
const alias = {
  name: "daepilot",
  version,
  private: isPrivate,
  description: "Another name for @daepilot/sdk.",
  license,
  type: "module",
  exports: Object.fromEntries(entries.map(([entry, file]) => [entry, { types: `./${file}.d.ts`, default: `./${file}.js` }])),
  bin: { daepilot: "cli.js" },
  sideEffects: false,
  files: ["cli.js", ...entries.flatMap(([, file]) => [`${file}.js`, `${file}.d.ts`])],
  engines: sdk.engines,
  dependencies: { [sdk.name]: version },
};
write("daepilot", alias, (folder) => {
  for (const [entry, file] of entries) {
    const all = `export * from "${sdk.name}${entry.slice(1)}";\n`;
    writeFileSync(join(folder, `${file}.js`), all);
    writeFileSync(join(folder, `${file}.d.ts`), all);
  }
  // `npx daepilot`: the SDK's own command, which it doesn't export.
  const cli = `#!/usr/bin/env node\nawait import(new URL("cli.js", import.meta.resolve("${sdk.name}")));\n`;
  writeFileSync(join(folder, "cli.js"), cli);
  const readme = `# daepilot

The official name of this package is [\`${sdk.name}\`](https://www.npmjs.com/package/${sdk.name}). This one only exports it again, in the same version.

\`npx daepilot open\` opens the dashboard, \`npx daepilot --help\` tells the other commands.
`;
  writeFileSync(join(folder, "README.md"), readme);
});
