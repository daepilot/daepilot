import { resolve } from "node:path";
import { setTimeout as sleep } from "node:timers/promises";
import { daemonToken, daepilotHome, reach, readToken, saveToken } from "./daemon.ts";
import { Daepilot, sayHello } from "./daepilot.ts";
import { DaepilotError, hasKind } from "./error.ts";
import { Link, REASONS, type Dial } from "./link.ts";
import { callback } from "./listeners.ts";
import { check, invalid } from "./options.ts";
import { cancellable } from "./sleep.ts";
import type { Grant } from "./wire.ts";

/** A daemon that restarts gets this long to come back by itself before it is started from here. */
const RESTART_MS = 1_500;
/** How long another copy of the app may take to save the token it was given. */
const OTHER_COPY_MS = 2_000;

export interface ConnectOptions {
  /** The app's id: 1 to 64 of `a-z 0-9 . _ -`. */
  app: string;
  /** What the user sees, at most 60 characters. */
  name: string;
  /** What the app may do. The user is asked once, and again when it wants more. Default: `["run"]`. */
  grants?: Grant[];
  /**
   * The `daepilot` program the app brings, as a full path. Needed only when the app is packed in a way that
   * `@daepilot/bin-<platform>-<arch>` isn't found in, or can't be run from: bundled into one file, or in an Electron
   * `app.asar`. Ship `bin/daepilot` (`daepilot.exe` on Windows) of that package beside the app, in Electron with
   * `asarUnpack` or `extraResources`, and give its path there.
   */
  program?: string;
  /** Gives up when it is aborted, with `cancelled`. A question to the user that is up goes away. */
  signal?: AbortSignal;
  /** Called when the user is asked, now or after they removed the app: there is a question on the screen. */
  onAsking?: () => void;
}

const OPTIONS: Record<keyof ConnectOptions, true> = { app: true, name: true, grants: true, program: true, signal: true, onAsking: true };

/**
 * Connects to the daemon, installing and starting it when it isn't there. The first time, the user is asked to agree.
 */
export async function connect(options: ConnectOptions): Promise<Daepilot> {
  check("connect", options ?? {}, OPTIONS);
  const { app, name, grants = ["run"], program, signal, onAsking } = options ?? {};
  if (typeof app !== "string" || typeof name !== "string") throw invalid("connect: app and name are missing, or no texts");
  // Checked here because the id becomes a file name.
  if (!/^[a-z0-9._-]{1,64}$/.test(app) || /^\.+$/.test(app)) {
    throw invalid(`not an app id: "${app}" (use 1 to 64 of a-z 0-9 . _ -)`);
  }
  const link = new Link(dialAsApp(app, name, grants, program, onAsking), resolve, true);
  const daepilot = new Daepilot(link);
  await cancellable(signal, () => link.start(), () => void link.close());
  return daepilot;
}

function dialAsApp(app: string, name: string, grants: Grant[], program?: string, onAsking = () => {}): Dial {
  const home = daepilotHome();
  /** The token there was when the daemon didn't know the app any more. */
  let refused: { token: string | undefined } | undefined;
  return async (handlers, signal, downMs, stopped, news) => {
    const start = !stopped && (downMs === 0 || downMs > RESTART_MS);
    const wants = () => downMs === 0 || news();
    const open = () => reach(start, wants, handlers, signal, program);
    let wanted = grants;
    let tried: string | undefined;
    // A connection that a test forgot must not go on to the user's own daemon.
    if (daepilotHome() !== home) throw new DaepilotError("closed", "DAEPILOT_HOME is another folder now");
    if (refused && !wants() && (await readToken(app)) === refused.token) throw REASONS.removed();
    refused = undefined;
    for (let registered = false; ; ) {
      for (let token = await readToken(app); token; token = await otherToken(app, tried)) {
        tried = token;
        const socket = await open();
        try {
          const { grants: has } = await sayHello(socket, { app, token });
          if (registered || grants.every((g) => has.includes(g))) return socket;
          // With what it has: else two copies that want different things would take it from each other for ever.
          wanted = [...new Set([...has, ...grants])];
          void socket.close();
          break;
        } catch (error) {
          void socket.close();
          if (!hasKind(error, "unauthorized")) throw error;
        }
      }
      if (registered) throw new DaepilotError("unauthorized", "the daemon refuses the token it just gave");
      // The user is asked when the app wants something, not because it was removed.
      if (!wants()) {
        refused = { token: await readToken(app) };
        throw REASONS.removed();
      }
      const socket = await open();
      try {
        // Another copy may have got one while the daemon started.
        const late = await readToken(app);
        if (late && late !== tried) {
          void socket.close();
          continue;
        }
        const params = { daemonToken: await daemonToken(), app, name, grants: wanted };
        const asked = socket.request("app.register", params);
        if (!signal.aborted) callback(onAsking);
        const { token } = await asked;
        registered = true;
        await saveToken(app, (tried = token));
        // On the same connection: while it is there, a copy that asks the same gets the same answer.
        await sayHello(socket, { app, token });
        return socket;
      } catch (error) {
        void socket.close();
        if (!registered || !hasKind(error, "unauthorized")) throw error;
      }
    }
  };
}

/**
 * The token that replaces a refused one. Registering replaces the token of every running copy of the app, so another
 * copy may be about to save the new one: asking the user again would shut that copy out in turn.
 */
async function otherToken(app: string, tried: string | undefined): Promise<string | undefined> {
  for (const end = performance.now() + OTHER_COPY_MS; performance.now() < end; await sleep(50)) {
    const token = await readToken(app);
    if (token && token !== tried) return token;
  }
  return undefined;
}
