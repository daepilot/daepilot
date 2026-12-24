import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import { runInNewContext } from "node:vm";
import { build } from "esbuild";

const bundle = async (file: string, options: object) => {
  const { outputFiles, metafile } = await build({
    entryPoints: [fileURLToPath(new URL(`../src/${file}`, import.meta.url))],
    bundle: true,
    write: false,
    metafile: true,
    logLevel: "silent",
    ...options,
  });
  return { text: outputFiles![0]!.text, inputs: Object.keys(metafile!.inputs) };
};

// esbuild puts these in for the globals only, not for properties of the same name.
const NODE_ONLY = ["Buffer", "process", "require", "global", "setImmediate", "__dirname", "__filename"];
const define = Object.fromEntries(NODE_ONLY.map((name) => [name, `NODE_ONLY_${name}`]));

test("the device entry runs without anything of Node", async () => {
  const { text } = await bundle("device.ts", { platform: "browser", format: "iife", globalName: "sdk", define });
  assert.deepEqual(text.match(/NODE_ONLY_\w+/g), null);

  const sockets: string[] = [];
  class WebSocket {
    constructor(url: string) {
      sockets.push(url);
      throw new Error("not from this page");
    }
  }
  const { crypto, TextEncoder, AbortController, performance, setTimeout, clearTimeout, atob, btoa } = globalThis;
  // No TextDecoder: React Native may have none.
  const page = { crypto, TextEncoder, AbortController, performance, setTimeout, clearTimeout, atob, btoa, WebSocket };
  const invite = { code: "c", key: "A".repeat(42) + "E", urls: ["ws://a/v1", "wss://b/v1/to/x"] };
  const failed = runInNewContext(`${text}; sdk.pair(${JSON.stringify(invite)}, { name: "x" }).catch((error) => error)`, page);
  assert.equal((await failed).message, "can't connect to wss://b: not from this page");
  assert.deepEqual(sockets, ["ws://a/v1/sealed", "wss://b/v1/to/x"]);
});

test("the page of the phone example is made for a browser", async () => {
  const alias = { "@daepilot/sdk/device": fileURLToPath(new URL("../src/device.ts", import.meta.url)) };
  const { text } = await bundle("../../examples/phone/page.ts", { platform: "browser", format: "esm", alias, define });
  assert.deepEqual(text.match(/NODE_ONLY_\w+/g), null);
});

test("what isn't there for a browser is noticed", async () => {
  await assert.rejects(bundle("index.ts", { platform: "browser", format: "esm" }), /node:/);
  const { text } = await bundle("proof.ts", { platform: "node", format: "esm", define });
  assert.match(text, /NODE_ONLY_Buffer/);
});

test("the main entry in a page says where it belongs", async () => {
  const { exports } = JSON.parse(readFileSync(new URL("../package.json", import.meta.url), "utf8"));
  assert.deepEqual(Object.keys(exports["."]), ["types", "browser", "default"]);
  assert.equal(exports["."].browser, "./dist/browser.js");
  const { text } = await bundle("browser.ts", { platform: "browser", format: "iife", globalName: "sdk", define });
  assert.deepEqual(text.match(/NODE_ONLY_\w+/g), null);
  const failed = runInNewContext(`${text}; sdk.connect({}).catch((error) => error)`);
  assert.match((await failed).message, /doesn't work in a browser: .* @daepilot\/sdk\/device/);
  // what is there by name for one is there for the other, else the bundler's own error comes first
  assert.deepEqual(Object.keys(await import("../src/browser.ts")), Object.keys(await import("../src/index.ts")));
});

test("the Node entry doesn't load the crypto", async () => {
  const { inputs } = await bundle("index.ts", { platform: "node", format: "esm" });
  assert.ok(inputs.some((file) => file.endsWith("src/socket.ts")));
  assert.deepEqual(inputs.filter((file) => /noble|noise|sealed|device\.ts/.test(file)), []);
});
