/**
 * The initiator of `Noise_NK_25519_ChaChaPoly_SHA256` (noiseprotocol.org, revision 34): it knows the other end's public
 * key and stays anonymous itself.
 */

import { chacha20poly1305 } from "@noble/ciphers/chacha.js";
import { x25519 } from "@noble/curves/ed25519.js";
import { hkdf } from "@noble/hashes/hkdf.js";
import { sha256 } from "@noble/hashes/sha2.js";
import { DaepilotError } from "./error.ts";

const NAME = "Noise_NK_25519_ChaChaPoly_SHA256";
const KEY = 32;
const EMPTY: Uint8Array = new Uint8Array(0);

export const TAG = 16;
export const MAX_MESSAGE = 65535;

/** One direction. Every message has its own nonce, counted up, so messages open only in the order they were sealed. */
export class Cipher {
  #key: Uint8Array;
  #n = 0;

  constructor(key: Uint8Array) {
    this.#key = key;
  }

  seal(plain: Uint8Array, ad = EMPTY): Uint8Array<ArrayBuffer> {
    return chacha20poly1305(this.#key, this.#nonce(), ad).encrypt(plain) as Uint8Array<ArrayBuffer>;
  }

  /** Throws when it isn't what the other end sealed. Nothing may be opened after that. */
  open(sealed: Uint8Array, ad = EMPTY): Uint8Array {
    return chacha20poly1305(this.#key, this.#nonce(), ad).decrypt(sealed);
  }

  #nonce(): Uint8Array {
    if (this.#n >= Number.MAX_SAFE_INTEGER) throw new Error("too many messages under one key");
    const nonce = new Uint8Array(12);
    const view = new DataView(nonce.buffer);
    view.setUint32(4, this.#n % 2 ** 32, true);
    view.setUint32(8, Math.floor(this.#n / 2 ** 32), true);
    this.#n++;
    return nonce;
  }
}

export interface Opened {
  payload: Uint8Array;
  send: Cipher;
  receive: Cipher;
  /** The same at both ends, and only there. */
  hash: Uint8Array;
}

/** One handshake: `start` once, then `finish` once with the answer. */
export class Initiator {
  #secret: Uint8Array;
  #theirs: Uint8Array;
  /** The name is as long as a hash, so it is the first one. */
  #hash: Uint8Array = ascii(NAME);
  #chain = this.#hash;
  #cipher: Cipher | undefined;

  /** `secret` only for a test: a second handshake with the same one is not secret. */
  constructor(theirs: Uint8Array, prologue: string | Uint8Array, secret = random(KEY)) {
    if (theirs.length !== KEY) throw new DaepilotError("invalid", "not a daemon's key");
    this.#secret = secret;
    this.#theirs = theirs;
    this.#mix(typeof prologue === "string" ? ascii(prologue) : prologue);
    this.#mix(theirs);
  }

  start(payload = EMPTY): Uint8Array<ArrayBuffer> {
    const mine = x25519.getPublicKey(this.#secret);
    this.#mix(mine);
    this.#agree(this.#theirs);
    const sealed = this.#cipher!.seal(payload, this.#hash);
    this.#mix(sealed);
    return join(mine, sealed);
  }

  /** Throws unless the answer comes from who has the key. */
  finish(message: Uint8Array): Opened {
    if (message.length < KEY + TAG) throw new Error("too short");
    const theirs = message.slice(0, KEY);
    const sealed = message.subarray(KEY);
    this.#mix(theirs);
    this.#agree(theirs);
    const payload = this.#cipher!.open(sealed, this.#hash);
    this.#mix(sealed);
    const [send, receive] = this.#derive(EMPTY);
    return { payload, send: new Cipher(send), receive: new Cipher(receive), hash: this.#hash };
  }

  #mix(data: Uint8Array): void {
    this.#hash = sha256(join(this.#hash, data));
  }

  #agree(theirs: Uint8Array): void {
    // Throws when the shared secret is all zero: such a key was chosen so that anybody knows the secret.
    const [chain, key] = this.#derive(x25519.getSharedSecret(this.#secret, theirs));
    this.#chain = chain;
    this.#cipher = new Cipher(key);
  }

  #derive(input: Uint8Array): [Uint8Array, Uint8Array] {
    const both = hkdf(sha256, input, this.#chain, EMPTY, 2 * KEY);
    return [both.slice(0, KEY), both.slice(KEY)];
  }
}

function random(length: number): Uint8Array {
  // React Native has none by itself.
  if (typeof globalThis.crypto?.getRandomValues !== "function") {
    throw new DaepilotError(
      "unsupported",
      "no `crypto.getRandomValues` here: in React Native, import `react-native-get-random-values` first",
    );
  }
  return globalThis.crypto.getRandomValues(new Uint8Array(length));
}

const ascii = (text: string): Uint8Array => Uint8Array.from(text, (c) => c.charCodeAt(0));

function join(a: Uint8Array, b: Uint8Array): Uint8Array<ArrayBuffer> {
  const both = new Uint8Array(a.length + b.length);
  both.set(a);
  both.set(b, a.length);
  return both;
}
