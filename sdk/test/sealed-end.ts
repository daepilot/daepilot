/**
 * The daemon's end of a sealed connection, written from the text of docs/protocol.md on Node's own crypto: it shares no
 * code with what it tests.
 */

import {
  createCipheriv,
  createDecipheriv,
  createHash,
  createPublicKey,
  diffieHellman,
  generateKeyPairSync,
  hkdfSync,
  type KeyObject,
  type KeyPairKeyObjectResult,
} from "node:crypto";
import { EventEmitter } from "node:events";
import type { WebSocket } from "ws";

export const publicBytes = (key: KeyObject): Buffer => Buffer.from(key.export({ format: "jwk" }).x!, "base64url");
const publicKey = (bytes: Buffer): KeyObject =>
  createPublicKey({ key: { kty: "OKP", crv: "X25519", x: bytes.toString("base64url") }, format: "jwk" });

const sha256 = (...parts: Buffer[]) => createHash("sha256").update(Buffer.concat(parts)).digest();

function derive(chain: Buffer, input: Buffer): [Buffer, Buffer] {
  const both = Buffer.from(hkdfSync("sha256", input, chain, "", 64));
  return [both.subarray(0, 32), both.subarray(32)];
}

function crypt(seal: boolean, key: Buffer, n: number, ad: Buffer, data: Buffer): Buffer {
  const nonce = Buffer.alloc(12);
  nonce.writeBigUInt64LE(BigInt(n), 4);
  const options = { authTagLength: 16 };
  if (seal) {
    const cipher = createCipheriv("chacha20-poly1305", key, nonce, options);
    cipher.setAAD(ad, { plaintextLength: data.length });
    return Buffer.concat([cipher.update(data), cipher.final(), cipher.getAuthTag()]);
  }
  const decipher = createDecipheriv("chacha20-poly1305", key, nonce, options);
  decipher.setAAD(ad, { plaintextLength: data.length - 16 });
  decipher.setAuthTag(data.subarray(-16));
  return Buffer.concat([decipher.update(data.subarray(0, -16)), decipher.final()]);
}

const NONE = Buffer.alloc(0);

/** Answers the first message. Throws when it wasn't made for these keys. */
function answer(keys: KeyPairKeyObjectResult, message: Buffer) {
  let hash = sha256(Buffer.from("Noise_NK_25519_ChaChaPoly_SHA256"), Buffer.from("daepilot-sealed-v1"));
  let chain: Buffer = Buffer.from("Noise_NK_25519_ChaChaPoly_SHA256");
  let key: Buffer;
  hash = sha256(hash, publicBytes(keys.publicKey));
  const theirs = message.subarray(0, 32);
  hash = sha256(hash, theirs);
  [chain, key] = derive(chain, diffieHellman({ privateKey: keys.privateKey, publicKey: publicKey(theirs) }));
  if (crypt(false, key, 0, hash, message.subarray(32)).length) throw new Error("a payload");
  hash = sha256(hash, message.subarray(32));

  const mine = generateKeyPairSync("x25519");
  hash = sha256(hash, publicBytes(mine.publicKey));
  [chain, key] = derive(chain, diffieHellman({ privateKey: mine.privateKey, publicKey: publicKey(theirs) }));
  const [receive, send] = derive(chain, NONE);
  return { reply: Buffer.concat([publicBytes(mine.publicKey), crypt(true, key, 0, hash, NONE)]), receive, send };
}

/** Emits `message` with the text, and `close`. */
export class SealedEnd extends EventEmitter {
  /** Changes what goes out, as somebody in between could. */
  tamper: (bytes: Buffer) => Buffer = (bytes) => bytes;
  /** Signs of life it got. */
  alive = 0;
  readonly socket: WebSocket;
  #keys: { send: Buffer; receive: Buffer } | undefined;
  #sent = 0;
  #got = 0;
  #parts: Buffer[] = [];

  constructor(socket: WebSocket, keys: KeyPairKeyObjectResult) {
    super();
    this.socket = socket;
    socket.on("close", () => this.emit("close"));
    socket.on("message", (data: Buffer, binary) => {
      try {
        if (!binary || data.length > 65535) throw new Error("doesn't fit");
        if (this.#keys) return this.#read(data);
        const { reply, ...both } = answer(keys, data);
        this.#keys = both;
        socket.send(reply);
      } catch {
        socket.close();
      }
    });
  }

  #read(data: Buffer): void {
    const plain = crypt(false, this.#keys!.receive, this.#got++, NONE, data);
    if (plain[0] === 2) this.alive++;
    else if (plain[0] !== 0 && plain[0] !== 1) throw new Error("another first byte");
    else this.#parts.push(plain.subarray(1));
    if (plain[0] !== 1) return;
    const text = Buffer.concat(this.#parts.splice(0));
    if (text.length > 16 * 1024 * 1024) throw new Error("too large");
    this.emit("message", text);
  }

  /** One transport message, whatever is in it. */
  seal(type: number, bytes: Buffer = NONE): void {
    const plain = Buffer.concat([Buffer.from([type]), bytes]);
    this.socket.send(this.tamper(crypt(true, this.#keys!.send, this.#sent++, NONE, plain)));
  }

  send(text: string): void {
    const bytes = Buffer.from(text);
    // Not the largest parts there can be: the other side takes any.
    for (let at = 0; at < bytes.length; at += 50_000) {
      this.seal(at + 50_000 < bytes.length ? 0 : 1, bytes.subarray(at, at + 50_000));
    }
  }

  close(code: number): void {
    this.seal(3, Buffer.from([code >> 8, code & 255]));
    this.socket.close(1000);
  }

  terminate(): void {
    this.socket.terminate();
  }

  pause(): void {
    this.socket.pause();
  }
}
