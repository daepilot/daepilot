import { DaepilotError } from "./error.ts";
import { Initiator, MAX_MESSAGE, TAG, type Cipher } from "./noise.ts";
import { MAX_FRAME, origin, type Wire } from "./socket.ts";
import { Utf8 } from "./utf8.ts";

const PROLOGUE = "daepilot-sealed-v1";
/** The first byte of what is sealed. */
const PART = 0;
const LAST = 1;
const ALIVE = 2;
const END = 3;
const PART_BYTES = MAX_MESSAGE - TAG - 1;

const ALIVE_MS = 30_000;
const SILENCE_MS = 90_000;

/** Why a relay hangs up. */
const RELAY: Record<number, string> = {
  4404: "the computer is off, or not connected to its relay",
  4408: "the computer doesn't answer its relay",
  4429: "the relay has too many connections",
};

/**
 * A WebSocket that only the daemon with this key can read and answer: "Sealed connections" in docs/protocol.md. To the
 * outside it is one with text messages, and it is open once the daemon has shown that it holds the key.
 */
export class Sealed implements Wire {
  readonly url: string;
  readonly keepsAlive = true;
  why: string | undefined;
  onopen: Wire["onopen"] = null;
  onmessage: Wire["onmessage"] = null;
  onerror: Wire["onerror"] = null;
  onclose: Wire["onclose"] = null;
  #ws: WebSocket;
  #handshake: Initiator;
  #decoder = new Utf8(true);
  #send: Cipher | undefined;
  #receive: Cipher | undefined;
  #parts: Uint8Array[] = [];
  #size = 0;
  #over = false;
  #alive: ReturnType<typeof setTimeout> | undefined;
  #silence: ReturnType<typeof setTimeout> | undefined;

  constructor(url: string, key: Uint8Array) {
    this.url = url;
    this.#handshake = new Initiator(key, PROLOGUE);
    let ws: WebSocket;
    try {
      ws = new WebSocket(url);
    } catch (error) {
      // A page from https may not open ws://, for one.
      throw new DaepilotError("disconnected", `can't connect to ${origin(url)}: ${(error as Error).message}`);
    }
    this.#ws = ws;
    ws.binaryType = "arraybuffer";
    ws.onopen = () => {
      this.why = `what answers at ${origin(url)} is not the computer this was paired with`;
      try {
        ws.send(this.#handshake.start());
      } catch {
        this.#end();
      }
    };
    ws.onmessage = ({ data }) => {
      let text: string | undefined;
      try {
        text = this.#read(data);
      } catch {
        return this.#end();
      }
      if (text !== undefined) this.onmessage?.({ data: text });
    };
    ws.onerror = () => this.#end();
    ws.onclose = ({ code }) => {
      // Whoever is in between can say anything here: it is something to show, nothing more.
      this.why = RELAY[code] ?? this.why;
      this.#end();
    };
  }

  get readyState(): number {
    if (this.#over) return WebSocket.CLOSED;
    return this.#send ? this.#ws.readyState : WebSocket.CONNECTING;
  }

  send(text: string): void {
    const bytes = new TextEncoder().encode(text);
    let at = 0;
    for (; bytes.length - at > PART_BYTES; at += PART_BYTES) this.#seal(PART, bytes.subarray(at, at + PART_BYTES));
    this.#seal(LAST, bytes.subarray(at));
  }

  close(): void {
    if (!this.#send) return this.#end();
    this.#rest();
    this.#ws.close();
  }

  #seal(type: number, bytes?: Uint8Array): void {
    if (this.#over || !this.#send || this.#ws.readyState !== WebSocket.OPEN) return;
    const plain = new Uint8Array(1 + (bytes?.length ?? 0));
    plain[0] = type;
    if (bytes) plain.set(bytes, 1);
    this.#ws.send(this.#send.seal(plain));
    clearTimeout(this.#alive);
    this.#alive = setTimeout(() => this.#seal(ALIVE), ALIVE_MS);
  }

  /** Gives a message once its last part is here. Whatever it throws at ends the connection. */
  #read(data: unknown): string | undefined {
    if (typeof data === "string") throw new Error("text");
    const message = new Uint8Array(data as ArrayBuffer);
    if (message.length > MAX_MESSAGE) throw new Error("too long");
    if (!this.#receive) {
      const { payload, send, receive } = this.#handshake.finish(message);
      if (payload.length) throw new Error("a payload in the handshake");
      this.#send = send;
      this.#receive = receive;
      this.why = undefined;
      this.#heard();
      this.#alive = setTimeout(() => this.#seal(ALIVE), ALIVE_MS);
      this.onopen?.({});
      return undefined;
    }
    const plain = this.#receive.open(message);
    const type = plain[0];
    this.#heard();
    if (type === ALIVE) return undefined;
    if (type === END && plain.length === 3) {
      this.#end(plain[1]! * 256 + plain[2]!);
      return undefined;
    }
    if (type !== PART && type !== LAST) throw new Error("another first byte");
    const part = plain.subarray(1);
    this.#size += part.length;
    if (this.#size > MAX_FRAME) throw new Error("too large");
    if (part.length) this.#parts.push(part);
    if (type === PART) return undefined;
    const text = this.#decoder.decode(joined(this.#parts, this.#size));
    this.#parts = [];
    this.#size = 0;
    return text;
  }

  #heard(): void {
    clearTimeout(this.#silence);
    this.#silence = setTimeout(() => this.#end(), SILENCE_MS);
  }

  #rest(): void {
    clearTimeout(this.#alive);
    clearTimeout(this.#silence);
  }

  /** Doesn't wait for the other end, which may be gone. `code`: what the daemon said. */
  #end(code?: number): void {
    if (this.#over) return;
    this.#over = true;
    this.#rest();
    this.#parts = [];
    const ws = this.#ws;
    // Some still report an error after this: it must have a listener, but says nothing new.
    ws.onopen = ws.onmessage = ws.onclose = null;
    ws.onerror = () => {};
    ws.close();
    this.onclose?.({ code });
  }
}

function joined(parts: Uint8Array[], size: number): Uint8Array {
  if (parts.length === 1) return parts[0]!;
  const all = new Uint8Array(size);
  let at = 0;
  for (const part of parts) {
    all.set(part, at);
    at += part.length;
  }
  return all;
}
