import assert from "node:assert/strict";
import { test } from "node:test";
import { Utf8 } from "../src/utf8.ts";

const strictly = (decode: () => string) => {
  try {
    return decode();
  } catch {
    return "not UTF-8";
  }
};

function same(bytes: Uint8Array): void {
  const said = () => Buffer.from(bytes).toString("hex").slice(0, 80);
  assert.ok(new Utf8().decode(bytes) === new TextDecoder().decode(bytes), said());
  const strict = strictly(() => new TextDecoder("utf-8", { fatal: true }).decode(bytes));
  assert.ok(strictly(() => new Utf8(true).decode(bytes)) === strict, said());
}

test("every character, and more of them than fit at once", () => {
  let all = "";
  for (let code = 0; code <= 0x10ffff; code++) if (code < 0xd800 || code > 0xdfff) all += String.fromCodePoint(code);
  assert.ok(new Utf8(true).decode(Buffer.from(all)) === all);
  for (const length of [0, 1, 4095, 4096, 4097, 4098, 8192]) {
    for (const text of ["x", "한", "👋"]) same(Buffer.from(text.repeat(length)));
    same(new Uint8Array(length).fill(0xff));
    same(new Uint8Array(length).fill(0xe2));
  }
});

test("what isn't UTF-8, the same as Node's own decoder", () => {
  // The bytes at every edge of the table, in every order.
  const edges = [0x00, 0x7f, 0x80, 0x8f, 0x90, 0x9f, 0xa0, 0xbf, 0xc1, 0xc2, 0xdf, 0xe0, 0xe1, 0xed, 0xef, 0xf0, 0xf3, 0xf4, 0xf5, 0xff];
  for (const a of edges)
    for (const b of edges) for (const c of edges) for (const d of edges) same(Uint8Array.of(a, b, c, d));
  for (const text of ["\ufeffx", "\ufeff\ufeffx", "x\ufeff"]) same(Buffer.from(text));
});

test("in pieces, cut anywhere", () => {
  const bytes = Uint8Array.of(...Buffer.from("\ufeff날씨 👋 é"), 0xf0, 0x9f, 0x41, 0xe2, 0x82, ...Buffer.from("€"), 0xf0, 0x9f);
  for (let i = 0; i <= bytes.length; i++) {
    for (let k = i; k <= bytes.length; k++) {
      const [mine, node] = [new Utf8(), new TextDecoder()];
      const pieces = [bytes.subarray(0, i), bytes.subarray(i, k), bytes.subarray(k)];
      assert.deepEqual(pieces.map((p) => mine.decode(p, true)), pieces.map((p) => node.decode(p, { stream: true })));
      assert.equal(mine.decode(new Uint8Array()), node.decode());
    }
  }
});
