import { resolve } from "node:path";
import { Daepilot, sayHello } from "./daepilot.ts";
import { DaepilotError } from "./error.ts";
import { Link } from "./link.ts";
import { Socket } from "./socket.ts";

/** The daemon is gone or has started another copy of the extension: this one can't come back. */
const GIVE_UP_MS = 30_000;

export interface ExtensionOptions {
  /** Answers what the app asks with `extensions.call`. */
  onInvoke?: (method: string, params: any, app: string) => unknown;
  /** The daemon is gone for good. Default: the process exits, because the daemon starts a new one. */
  onLost?: () => void;
}

/** What an extension has: the same as an app, and events for the app that installed it. */
export class Extension extends Daepilot {
  #link: Link;

  /** @internal */
  constructor(link: Link) {
    super(link);
    this.#link = link;
  }

  emit(event: string, params: unknown = {}): Promise<void> {
    return this.#link.request("extension.emit", { event, params }, () => {});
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
  link.onRequest = (method, params) => {
    if (method !== "extension.invoke" || !options.onInvoke) throw new DaepilotError("unknown_method", method);
    return options.onInvoke(params.method, params.params, params.app);
  };
  link.onLost = options.onLost ?? (() => process.exit(1));
  await link.start();
  return self;
}
