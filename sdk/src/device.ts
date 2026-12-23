/**
 * The app on the user's other devices: in a browser, in React Native, or in Node. It is paired once, and then has what
 * the app beside the daemon has, as far as the grants of its invite go.
 */

import { fromBase64Url } from "./bytes.ts";
import { Daepilot, sayHello, soon } from "./daepilot.ts";
import { DaepilotError, hasKind } from "./error.ts";
import { Link, type ConnectionState } from "./link.ts";
import { Listeners } from "./listeners.ts";
import { Sealed } from "./sealed.ts";
import { Socket, type Handlers } from "./socket.ts";
import { Utf8 } from "./utf8.ts";

/** An address that doesn't answer holds up the next one this long. */
const HEAD_START_MS = 250;
const OPEN_MS = 10_000;
const MAX_LINK = 16 * 1024;

/** What an invite says: `code`, `key` and `urls` of `daepilot.remote.invite()`. */
export interface PairingInvite {
  code: string;
  /** The daemon's public key. */
  key: string;
  urls: string[];
}

/**
 * What a paired device keeps: plain data, for the app to store as JSON. `token` is a secret: whoever has it can do what
 * the device may. Keep it where only this app reads it: the Keychain or Keystore in React Native, not plain storage.
 */
export interface Pairing {
  /** The device's id. */
  device: string;
  /** Secret. */
  token: string;
  /** The daemon's public key. */
  key: string;
  /** Where the daemon is, best first. They change: see `Device.onPairing`. */
  urls: string[];
}

/**
 * Pairs this device, with what `remote.invite()` gave the app at the computer: the `link`, or any other link with the
 * same text after its `#`. An invite works once. `name` is what the user sees in the list of devices.
 */
export async function pair(invite: string | PairingInvite, { name }: { name: string }): Promise<Pairing> {
  const { code, key, urls } = typeof invite === "string" ? readLink(invite) : invite;
  if (typeof code !== "string" || !code) throw new DaepilotError("invalid", "the invite has no code");
  const daemonKey = readKey(key, urls);
  const nothing: Handlers = { event() {}, request() {} };
  const socket = await openFirst(urls, daemonKey, nothing, new AbortController().signal);
  try {
    const { device, token } = await soon(socket.request("device.pair", { code, name }));
    return { device, token, key, urls: [...urls] };
  } finally {
    void socket.close();
  }
}

/**
 * Connects a paired device. It returns at once and connects by itself, now and after every loss; what is asked meanwhile
 * waits, up to a minute. `onState` tells how it stands, `onPairing` what to store from now on.
 */
export function connectDevice({ device, token, key, urls }: Pairing): Device {
  if (typeof device !== "string" || typeof token !== "string") throw new DaepilotError("invalid", "not a pairing");
  const daemonKey = readKey(key, urls);
  const link = new Link(async (handlers, signal) => {
    const socket = await openFirst(self.pairing.urls, daemonKey, handlers, signal);
    try {
      await sayHello(socket, { device, token }, (hello) => self._found(hello.urls, socket.url));
      return socket;
    } catch (error) {
      void socket.close();
      throw error;
    }
  });
  const self = new Device(link, { device, token, key, urls: [...urls] });
  link.begin();
  return self;
}

/** A paired device's connection to the daemon. */
export class Device extends Daepilot {
  #link: Link;
  #state: ConnectionState = "connecting";
  #onState = new Listeners<[state: ConnectionState, why?: DaepilotError]>();
  #pairing: Pairing;
  #onPairing = new Listeners<[pairing: Pairing]>();
  /** The address of the connection there is, or was last. */
  #used = "";

  /** @internal */
  constructor(link: Link, pairing: Pairing) {
    super(link);
    this.#link = link;
    this.#pairing = pairing;
    const others = link.onEvent;
    link.onEvent = (method, params) => {
      if (method === "remote.changed") this._found(params?.urls, this.#used);
      else others(method, params);
    };
    link.onState = (state, why) => {
      this.#state = state;
      this.#onState.emit(state, why);
    };
  }

  get state(): ConnectionState {
    return this.#state;
  }

  /**
   * - `connected`: also after each reconnect. Events of the time between are not made up for, so lists the app shows are
   *   to be asked for again.
   * - `connecting`: with the reason after each try that failed.
   * - `ended`: with `unauthorized` the device is no longer paired, with `closed` the app called `close()`.
   */
  onState(listener: (state: ConnectionState, why?: DaepilotError) => void): () => void {
    return this.#onState.add(listener);
  }

  /** As it is now. */
  get pairing(): Pairing {
    return this.#pairing;
  }

  /**
   * The daemon has other addresses than before. Store this one in place of the old: a device that only knows addresses
   * the computer no longer has must be paired again. To miss none, listen right after `connectDevice`.
   */
  onPairing(listener: (pairing: Pairing) => void): () => void {
    return this.#onPairing.add(listener);
  }

  /** @internal The daemon said where it is, over a connection to `used`. */
  _found(urls: unknown, used: string): void {
    this.#used = used;
    // Not after the end: the app may have forgotten the pairing, and would store it again.
    if (this.#state === "ended" || !areUrls(urls)) return;
    // The daemon doesn't know of every way to it, a forwarded port for one. The one that works is not given up.
    const all = urls.some((url) => sealedUrl(url) === used) ? [...urls] : [...urls, used];
    if (all.join(" ") === this.#pairing.urls.join(" ")) return;
    this.#pairing = { ...this.#pairing, urls: all };
    this.#onPairing.emit(this.#pairing);
  }

  /**
   * To be called when the app comes back to the foreground or the network is there again. It works without, only slower:
   * this tries at once, and finds out within seconds whether a connection from before still lives.
   */
  resume(): void {
    this.#link.nudge();
  }
}

function readLink(link: string): PairingInvite {
  try {
    if (link.length > MAX_LINK) throw new Error("too long");
    const text = new Utf8().decode(fromBase64Url(link.slice(link.lastIndexOf("#") + 1).trim()));
    const { v, code, key, urls } = JSON.parse(text);
    if (v === 1) return { code, key, urls };
  } catch {
    // the same as another version
  }
  throw new DaepilotError("invalid", "not a pairing link this version can read");
}

/** The key as bytes. Checks what came with it too: both are from storage or from a scan. */
function readKey(key: unknown, urls: unknown): Uint8Array {
  let bytes: Uint8Array | undefined;
  try {
    bytes = fromBase64Url(key as string);
  } catch {
    // not base64
  }
  if (bytes?.length !== 32) throw new DaepilotError("invalid", "not a daemon's key");
  if (!areUrls(urls)) throw new DaepilotError("invalid", "no address of a daemon");
  return bytes;
}

function areUrls(urls: unknown): urls is string[] {
  const isUrl = (url: unknown) => typeof url === "string" && /^wss?:\/\/\S+$/.test(url);
  return Array.isArray(urls) && urls.length > 0 && urls.every(isUrl);
}

/**
 * Connects to the first of `urls` where the daemon with this key answers. They are best first, so each has a head start
 * on the next.
 */
function openFirst(urls: string[], key: Uint8Array, handlers: Handlers, signal: AbortSignal): Promise<Socket> {
  return new Promise((resolve, reject) => {
    const wires: Sealed[] = [];
    let begun = 0;
    let running = 0;
    let settled = false;
    let timer: ReturnType<typeof setTimeout> | undefined;
    /** Of the last address that said something: a relay knows more than an address nobody has. */
    let why = { of: -1, error: undefined as unknown };

    const settle = (used?: Sealed) => {
      settled = true;
      clearTimeout(timer);
      for (const wire of wires) if (wire !== used) wire.close();
    };
    const next = async () => {
      clearTimeout(timer);
      const mine = begun;
      if (mine >= urls.length) return;
      begun++;
      running++;
      timer = setTimeout(next, HEAD_START_MS);
      try {
        const wire = new Sealed(sealedUrl(urls[mine]!), key);
        wires.push(wire);
        const socket = await Socket.open(wire, handlers, signal, undefined, OPEN_MS);
        if (settled) return;
        settle(wire);
        resolve(socket);
      } catch (error) {
        running--;
        if (settled) return;
        if (mine > why.of) why = { of: mine, error };
        const over = signal.aborted || !hasKind(error, "disconnected") || (!running && begun === urls.length);
        if (!over) return void next();
        settle();
        reject(why.error);
      }
    };
    void next();
  });
}

/**
 * Tailscale's addresses come with the plain `/v1`. A web page and React Native can't use it (they send an `Origin`),
 * and outside the user's Tailscale the same address may be a stranger's computer, which would be sent the token.
 */
const sealedUrl = (url: string): string => url.replace(/\/v1$/, "/v1/sealed");

export { VERSION } from "./version.ts";
export { DaepilotError } from "./error.ts";
export type { ErrorKind } from "./error.ts";
export type { ConnectionState } from "./link.ts";
export type { Approvals, Daepilot, Extensions, Question, Remote } from "./daepilot.ts";
export type { Output, Process, Processes, StartOptions } from "./process.ts";
export type { JsonSchema, RunOptions, StandardSchema, Task } from "./task.ts";
export type * from "./wire.ts";
