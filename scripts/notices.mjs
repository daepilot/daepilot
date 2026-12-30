// The licences of what is built into the daepilot program, which ask to be passed on with it.
//
//   node scripts/notices.mjs            writes daemon/THIRD-PARTY.txt
//   node scripts/notices.mjs --check    says whether it is up to date

import { execFileSync } from "node:child_process";
import { existsSync, readdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const root = fileURLToPath(new URL("..", import.meta.url));
const file = join(root, "daemon/THIRD-PARTY.txt");
const TARGETS = ["x86_64-pc-windows-msvc", "aarch64-pc-windows-msvc", "x86_64-apple-darwin", "aarch64-apple-darwin"];
TARGETS.push("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu");

// These have MIT's text in their repository only: whose it is, as it says there.
const MIT = { "https://github.com/Nugine/simd": "Copyright (c) 2021 Nugine" };

const cargo = (...args) => execFileSync("cargo", [...args, "--locked"], { cwd: root, encoding: "utf8", maxBuffer: 2 ** 28 });
const targets = TARGETS.flatMap((target) => ["--target", target]);
const tree = cargo("tree", "-p", "daepilot", "-e", "normal", "--prefix", "none", "--format", "{p}", ...targets);
const used = new Set(tree.split(/\r?\n/).map((line) => line.split(" ").slice(0, 2).join(" ")));
const { packages } = JSON.parse(cargo("metadata", "--format-version", "1"));
// Packages without a source are this repository's.
const theirs = packages.filter(({ name, version, source }) => source && used.has(`${name} v${version}`));

const read = (path) => readFileSync(path, "utf8").replaceAll("\r\n", "\n").replace(/[ \t]+$/gm, "").replace(/^\n+|\n+$/g, "");
const textsOf = ({ manifest_path }) => {
  const folder = dirname(manifest_path);
  const files = readdirSync(folder, { withFileTypes: true }).filter((entry) => entry.isFile());
  const names = files.map(({ name }) => name).filter((name) => /^(licen[sc]e|copying|notice|copyright|unlicense)/i.test(name));
  return names.sort().map((name) => read(join(folder, name)));
};

const texts = new Map();
const missing = [];
for (const its of theirs) {
  let found = textsOf(its);
  if (!found.length) {
    // Some of a repository's packages come without the text that its others have.
    const sibling = packages.find((p) => p !== its && p.repository && p.repository === its.repository && p.license === its.license && textsOf(p).length);
    if (sibling) found = textsOf(sibling);
    else if (its.license === "MIT" && MIT[its.repository]) {
      found = [read(join(root, "LICENSE")).replace(/^Copyright .*$/m, MIT[its.repository])];
    }
  }
  if (!found.length) missing.push(`${its.name} ${its.version} (${its.license}, ${its.repository})`);
  for (const text of found) texts.set(text, [...(texts.get(text) ?? []), `${its.name} ${its.version}`]);
}
if (missing.length) {
  console.error(["no licence text comes with:", ...missing].join("\n  "));
  process.exit(1);
}

// The dashboard's typeface.
const font = read(join(root, "daemon/src/server/dashboard/fonts/LICENSE.txt"));
texts.set(font, ["Pretendard"]);

const byName = (a, b) => (a < b ? -1 : 1);
const list = theirs.map(({ name, version, license }) => `${name} ${version}: ${license}`).concat("Pretendard: OFL-1.1").sort(byName);
const parts = [...texts].map(([text, names]) => [names.sort(byName).join(", "), text]).sort(([a], [b]) => byName(a, b));
const line = "-".repeat(80);
const all = [
  "The daepilot program contains these packages, under the licences below.",
  list.join("\n"),
  ...parts.map(([names, text]) => `${line}\n${names}\n${line}\n\n${text}`),
].join("\n\n");

if (!process.argv.includes("--check")) {
  writeFileSync(file, `${all}\n`);
  console.log(`${theirs.length} packages, ${texts.size} texts`);
} else if (!existsSync(file) || readFileSync(file, "utf8").replaceAll("\r\n", "\n") !== `${all}\n`) {
  console.error("daemon/THIRD-PARTY.txt isn't up to date: node scripts/notices.mjs");
  process.exit(1);
}
