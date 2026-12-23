import { execFile, spawn } from "node:child_process";
import { existsSync } from "node:fs";
import { mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import { homedir, userInfo } from "node:os";
import { delimiter, dirname, isAbsolute, join } from "node:path";
import { promisify } from "node:util";
import { DaepilotError, hasKind } from "./error.ts";
import { proveDaemon } from "./proof.ts";
import { Socket, type Handlers } from "./socket.ts";

const START_MS = 30_000;
const windows = process.platform === "win32";

export function daepilotHome(): string {
  return process.env.DAEPILOT_HOME || join(homedir(), ".daepilot");
}

/** Connects to the running daemon. With `start` it is started when nothing answers. */
export async function reach(start: boolean, handlers: Handlers, signal: AbortSignal): Promise<Socket> {
  try {
    return await openRunning(handlers, signal);
  } catch (error) {
    if (!start || signal.aborted || !hasKind(error, "disconnected")) throw error;
  }
  await startDaemon();
  return openRunning(handlers, signal);
}

async function openRunning(handlers: Handlers, signal: AbortSignal): Promise<Socket> {
  const file = join(daepilotHome(), "daemon.json");
  // Written in this order.
  const key = await daemonToken().catch(() => "");
  const text = await readFile(file, "utf8").catch(() => "");
  let port: unknown;
  try {
    port = JSON.parse(text).port;
  } catch {
    // none, or half written: the same as no daemon
  }
  if (typeof port !== "number" || !key) throw new DaepilotError("disconnected", `no running daemon in ${file}`);
  return Socket.open(`ws://127.0.0.1:${port}/v1`, handlers, signal, proveDaemon(key, port));
}

export function findBinary(): string {
  if (process.env.DAEPILOT_BIN) return process.env.DAEPILOT_BIN;
  const name = windows ? "daepilot.exe" : "daepilot";
  // PATH is searched here because Windows would look in the current folder first.
  const folders = (process.env.PATH ?? "").split(delimiter).filter(isAbsolute);
  const found = [join(daepilotHome(), "bin"), ...folders].map((f) => join(f, name)).find((f) => existsSync(f));
  if (!found) throw new DaepilotError("daemon_missing", "daepilot is not installed on this computer");
  return found;
}

/** `daepilot daemon start` returns once the daemon answers. */
function startDaemon(): Promise<void> {
  const binary = findBinary();
  return new Promise((resolve, reject) => {
    const fail = (why: string) => {
      clearTimeout(timer);
      reject(new DaepilotError("daemon_missing", `${binary} daemon start: ${why}`));
    };
    const child = spawn(binary, ["daemon", "start"], {
      stdio: ["ignore", "ignore", "pipe"],
      windowsHide: true,
    });
    const timer = setTimeout(() => child.kill(), START_MS);
    let said = "";
    child.stderr.setEncoding("utf8").on("data", (text: string) => (said += text));
    child.on("error", (error) => fail(error.message));
    // Not "close": the daemon may have inherited the pipe.
    child.on("exit", (code) => {
      clearTimeout(timer);
      setImmediate(() => {
        child.stderr.destroy();
        if (code === 0) resolve();
        else fail(said.trim() || (code === null ? "took too long" : `exit code ${code}`));
      });
    });
  });
}

export async function daemonToken(): Promise<string> {
  const file = join(daepilotHome(), "daemon.token");
  try {
    return (await readFile(file, "utf8")).trim();
  } catch {
    throw new DaepilotError("unauthorized", `can't read ${file}`);
  }
}

const tokenFile = (app: string) => join(daepilotHome(), "clients", `${app}.token`);

export async function readToken(app: string): Promise<string | undefined> {
  const token = await readFile(tokenFile(app), "utf8").catch(() => "");
  return token.trim() || undefined;
}

export async function saveToken(app: string, token: string): Promise<void> {
  const file = tokenFile(app);
  const draft = `${file}.${process.pid}`;
  await mkdir(dirname(file), { recursive: true, mode: 0o700 });
  try {
    // Restricted while still empty, then filled, then put in place.
    await writeFile(draft, "", { mode: 0o600 });
    if (windows) await onlyOwner(draft);
    await writeFile(draft, token);
    await rename(draft, file);
  } catch (error) {
    await rm(draft, { force: true });
    throw new DaepilotError("internal", `can't save the app's token in ${file}: ${(error as Error).message}`);
  }
}

/** Windows has no file mode: without this the file gets the access rules of its folder. */
async function onlyOwner(file: string): Promise<void> {
  const icacls = join(process.env.SystemRoot ?? "C:\\Windows", "System32", "icacls.exe");
  const { username } = userInfo();
  const user = process.env.USERDOMAIN ? `${process.env.USERDOMAIN}\\${username}` : username;
  const run = (...rules: string[]) => promisify(execFile)(icacls, [file, ...rules], { windowsHide: true });
  // Some folders hand their rules down unmarked; only after a reset does "/inheritance:r" remove those too.
  await run("/reset");
  await run("/inheritance:r", "/grant:r", `${user}:F`);
}
