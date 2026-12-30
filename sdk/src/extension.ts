import { resolve } from "node:path";
import { Daepilot, sayHello } from "./daepilot.ts";
import { DaepilotError } from "./error.ts";
import { Link } from "./link.ts";
import { Socket } from "./socket.ts";

/** The daemon is gone or has started another copy of the extension: this one can't come back. */
const GIVE_UP_MS = 30_000;
/** How long a call waits for `onCall`: a little less than the daemon waits for the answer, which can't say why. */
const HANDLER_MS = 55_000;

export interface ExtensionOptions {
  /** The daemon is gone for good. Default: the process exits, because the daemon starts a new one. */
  onLost?: () => void;
}

type Handler = (method: string, params: any, app: string) => unknown;

/** What an extension has: the same as an app, and events for the app that installed it. */
export class Extension extends Daepilot {
  #link: Link;
  #handler: Handler | undefined;
  #given!: () => void;
  #isGiven = new Promise<void>((given) => (this.#given = given));
  #finish: ((ms: number) => unknown) | undefined;
  #ready!: () => void;
  #isReady = new Promise<void>((ready) => (this.#ready = ready));

  /** @internal */
  constructor(link: Link) {
    super(link);
    this.#link = link;
    link.onRequest = async (method, params) => {
      if (method === "extension.invoke") return (await this.#handles())(params.method, params.params, params.app);
      await this.#isReady;
      if (method !== "extension.stopping" || !this.#finish) throw new DaepilotError("unknown_method", method);
      await this.#finish(params.ms);
      return {};
    };
  }

  async #handles(): Promise<Handler> {
    if (!this.#handler) {
      let timer: ReturnType<typeof setTimeout> | undefined;
      const late = new Promise<void>((done) => (timer = setTimeout(done, HANDLER_MS).unref()));
      await Promise.race([this.#isGiven, late]);
      clearTimeout(timer);
    }
    if (!this.#handler) throw new DaepilotError("timeout", "the extension takes no calls: it hasn't set `onCall`");
    return this.#handler;
  }

  /**
   * Answers what the app asks with `extensions.call`. What came before waits for it, up to a minute, so the extension can
   * open what it needs first. A call to one that never sets it fails then, with `timeout`.
   */
  onCall(handler: Handler): void {
    this.#handler = handler;
    this.#given();
  }

  /**
   * It is about to be ended: stopped, removed, or another version comes. The daemon ends it when `handler` is done, or
   * after `ms` (3000). It isn't called after a crash, or when the computer loses its power.
   */
  onStop(handler: (ms: number) => unknown): void {
    this.#finish = handler;
  }

  /** A folder for what it wants to find again. It stays over updates, and is deleted when the extension is removed. */
  get data(): string {
    const folder = process.env.DAEPILOT_DATA;
    if (!folder) throw new DaepilotError("unsupported", "this daemon is too old to give an extension a folder");
    return folder;
  }

  /** What the app hears with `extensions.onEvent`, while it is connected. */
  emit(event: string, params: unknown = {}): Promise<void> {
    return this.#link.request("extension.emit", { event, params }, () => {});
  }

  /** @internal After this, it has said what it does when it is ended, if anything. */
  _started(): void {
    setImmediate(this.#ready);
  }
}

/** For a program started by the daemon as an extension. */
export async function extension(options: ExtensionOptions = {}): Promise<Extension> {
  const { DAEPILOT_URL: url, DAEPILOT_EXTENSION: name, DAEPILOT_TOKEN: token } = process.env;
  if (!url || !name || !token) {
    throw new DaepilotError("invalid", "not started by the daemon: install this folder with `extensions.install`");
  }
  const link = new Link(async (handlers, signal, downMs) => {
    if (downMs > GIVE_UP_MS) throw new DaepilotError("unauthorized", "the daemon is gone");
    const socket = await Socket.open(url, handlers, signal);
    try {
      await sayHello(socket, { extension: name, token });
      return socket;
    } catch (error) {
      void socket.close();
      throw error;
    }
  }, resolve);
  const self = new Extension(link);
  link.onLost = options.onLost ?? (() => process.exit(1));
  await link.start();
  self._started();
  return self;
}
