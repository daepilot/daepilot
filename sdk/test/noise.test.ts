import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { Cipher, Initiator } from "../src/noise.ts";

const hex = (text: string) => new Uint8Array(Buffer.from(text, "hex"));
const { vectors } = JSON.parse(readFileSync(new URL("./noise-vectors.json", import.meta.url), "utf8"));

test("the published vectors of this pattern", () => {
  assert.equal(vectors.length, 1);
  for (const v of vectors) {
    assert.equal(v.protocol_name, "Noise_NK_25519_ChaChaPoly_SHA256");
    const [first, second, ...later] = v.messages.map((m: any) => ({ payload: hex(m.payload), ciphertext: hex(m.ciphertext) }));
    const handshake = new Initiator(hex(v.init_remote_static), hex(v.init_prologue), hex(v.init_ephemeral));
    assert.deepEqual(handshake.start(first.payload), first.ciphertext);
    const { payload, send, receive, hash } = handshake.finish(second.ciphertext);
    assert.deepEqual(payload, second.payload);
    assert.deepEqual(hash, hex(v.handshake_hash));
    assert.ok(later.length >= 4);
    later.forEach((message: any, i: number) => {
      if (i % 2 === 0) assert.deepEqual(send.seal(message.payload), message.ciphertext);
      else assert.deepEqual(new Uint8Array(receive.open(message.ciphertext)), message.payload);
    });
  }
});

test("an answer that was changed, cut, or made for another handshake", () => {
  const [v] = vectors;
  const answer = hex(v.messages[1].ciphertext);
  const begin = (prologue = v.init_prologue) => {
    const handshake = new Initiator(hex(v.init_remote_static), hex(prologue), hex(v.init_ephemeral));
    handshake.start(hex(v.messages[0].payload));
    return handshake;
  };
  for (let i = 0; i < answer.length; i++) {
    const changed = answer.slice();
    changed[i]! ^= 1;
    assert.throws(() => begin().finish(changed), `byte ${i}`);
  }
  for (const length of [0, 31, 47, answer.length - 1]) assert.throws(() => begin().finish(answer.slice(0, length)));
  assert.throws(() => begin("00").finish(answer));
  assert.equal(begin().finish(answer).payload.length, v.messages[1].payload.length / 2);
});

test("keys that make the shared secret zero are refused", () => {
  const low = [
    "0000000000000000000000000000000000000000000000000000000000000000",
    "0100000000000000000000000000000000000000000000000000000000000000",
    "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
    "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
    "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
  ];
  const good = hex(vectors[0].init_remote_static);
  for (const key of low) {
    assert.throws(() => new Initiator(hex(key), "p").start(), key);
    const handshake = new Initiator(good, "p");
    handshake.start();
    assert.throws(() => handshake.finish(hex(key + "00".repeat(16))), key);
  }
});

test("every handshake has its own key, every message its own nonce", () => {
  const good = hex(vectors[0].init_remote_static);
  assert.notDeepEqual(new Initiator(good, "p").start(), new Initiator(good, "p").start());
  const key = new Uint8Array(32).fill(7);
  const [out, back] = [new Cipher(key), new Cipher(key)];
  const sealed = Array.from({ length: 300 }, () => out.seal(new Uint8Array(4)));
  assert.equal(new Set(sealed.map((s) => Buffer.from(s).toString("hex"))).size, 300);
  for (const s of sealed.slice(0, 299)) back.open(s);
  assert.throws(() => back.open(sealed[0]!), "a message sent again");
});

test("without random bytes it says what is missing", (t) => {
  t.mock.getter(globalThis, "crypto", () => ({}));
  assert.throws(() => new Initiator(new Uint8Array(32), "p"), { kind: "unsupported", message: /react-native-get-random-values/ });
});
