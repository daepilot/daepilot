// The one version of the daemon, the Rust client, the SDK and the packages with the programs.
//
//   node scripts/version.mjs          checks that it is the same everywhere
//   node scripts/version.mjs 0.2.0    sets it

import { readFileSync, writeFileSync } from "node:fs";
import { fileURLToPath } from "node:url";

const SEMVER = /^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?$/;
const path = (file) => fileURLToPath(new URL(`../${file}`, import.meta.url));
const read = (file) => readFileSync(path(file), "utf8");

// Every place it is in: the text before it, itself, the text after it. Git may have written the lines the Windows way.
const places = [
  ["Cargo.toml", /(\[workspace\.package\]\r?\nversion = ")([^"]*)(")/g, 1],
  // Packages without a source are this repository's.
  ["Cargo.lock", /(\nname = "[^"]*"\r?\nversion = ")([^"]*)("\r?\n(?!source))/g],
  ["sdk/package.json", /("name": "@daepilot\/sdk",\r?\n {2}"version": ")([^"]*)(")/g, 1],
  ["sdk/package-lock.json", /("name": "@daepilot\/sdk",\r?\n\s*"version": ")([^"]*)(")/g, 2],
  ["sdk/src/version.ts", /(VERSION = ")([^"]*)(")/g, 1],
];

function fail(why) {
  console.error(why);
  process.exit(1);
}

const wanted = process.argv[2];
if (wanted !== undefined && !SEMVER.test(wanted)) fail(`not a version: ${wanted}`);

const members = JSON.parse(read("Cargo.toml").match(/^members = (\[.*\])/m)[1]);
for (const member of members) {
  if (!/^version\.workspace = true\r?$/m.test(read(`${member}/Cargo.toml`))) {
    fail(`${member}/Cargo.toml has a version of its own: write "version.workspace = true"`);
  }
}

const found = [];
for (const [file, pattern, times = members.length] of places) {
  const text = read(file);
  const versions = [...text.matchAll(pattern)].map((match) => match[2]);
  if (versions.length !== times) fail(`${file}: the version is there ${versions.length} times, not ${times}`);
  if (wanted !== undefined) writeFileSync(path(file), text.replace(pattern, (_, before, __, after) => before + wanted + after));
  else found.push(...versions.map((version) => [file, version]));
}
if (wanted !== undefined) {
  console.log(`set to ${wanted}`);
} else if (new Set(found.map(([, version]) => version)).size > 1) {
  fail(["not the same version everywhere:", ...found.map(([file, version]) => `  ${version}  ${file}`)].join("\n"));
} else {
  console.log(found[0][1]);
}
