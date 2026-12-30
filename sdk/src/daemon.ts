import { execFile, spawn } from "node:child_process";
import { randomUUID } from "node:crypto";
import { existsSync, readFileSync, statSync } from "node:fs";
import { mkdir, readFile, rename, rm, writeFile } from "node:fs/promises";
import { createRequire } from "node:module";
import { homedir, userInfo } from "node:os";
import { delimiter, dirname, isAbsolute, join } from "node:path";
import { promisify } from "node:util";
import { DaepilotError, hasKind } from "./error.ts";
import { proveDaemon } from "./proof.ts";
import { STOPPED } from "./link.ts";
import { Socket, type Handlers } from "./socket.ts";
import { VERSION } from "./version.ts";

const START_MS = 30_000;
const START_TRIES = 5;
/** Another install may be at work, a virus scanner looks at the new program, the old daemon ends. */
const INSTALL_MS = 60_000;
const windows = process.platform === "win32";

export function daepilotHome(): string {
  return process.env.DAEPILOT_HOME || join(homedir(), ".daepilot");
}

/**
 * What the daemon's program is found and started with. In an app's test it is what `startTestDaemon` made: with this
 * process's own, the daemon would ask the person and have their agents.
 */
export function environment(): NodeJS.ProcessEnv {
  const test = process.env.DAEPILOT_TEST;
  if (!test) return process.env;
  try {
    return JSON.parse(readFileSync(test, "utf8"));
  } catch {
    throw new DaepilotError("daemon_missing", "the test daemon was closed");
  }
}

/** When the daemon started that was last told of a newer program: once is enough. */
let told: unknown;

/**
 * Connects to the running daemon. With `start` it is started when nothing answers, and `program`, or else the one of
 * the package for this computer, is installed when it is newer than what is there. One that the user stopped is started
 * only when it is `wanted`.
 */
export async function reach(
  start: boolean,
  wanted: () => boolean,
  handlers: Handlers,
  signal: AbortSignal,
  program?: string,
): Promise<Socket> {
  const brought = start && !environment().DAEPILOT_BIN ? (program ?? packaged()) : undefined;
  const { version, startedAt } = await runningInfo();
  // `install` compares versions itself. The package has the SDK's, which saves asking it.
  if (brought && startedAt !== undefined && startedAt !== told && (program || version !== VERSION)) {
    told = startedAt;
    // Can't it be replaced now, the one that runs does.
    await install(brought).catch(() => {});
  }
  try {
    return await openRunning(handlers, signal);
  } catch (error) {
    if (!start || signal.aborted || !hasKind(error, "disconnected")) throw error;
    if (!wanted() && isStopped()) {
      // It told only those that were connected.
      handlers.closed?.(STOPPED);
      throw error;
    }
  }
  const failed = brought && (await install(brought).then(() => undefined, (error: unknown) => error));
  for (let tries = 1; ; tries++) {
    try {
      await run(findBinary(), ["daemon", "start"], START_MS);
    } catch (error) {
      throw failed ?? error;
    }
    try {
      return await openRunning(handlers, signal);
    } catch (error) {
      // The one found by then may have been about to make room for a newer one: then once more.
      if (tries === START_TRIES || signal.aborted || !hasKind(error, "disconnected") || isStopped()) throw error;
    }
  }
}

/** By the user. */
const isStopped = () => existsSync(join(daepilotHome(), "daemon.stopped"));

const infoFile = () => join(daepilotHome(), "daemon.json");

/** Empty: none runs, or the file is half written. After a crash it is still there. */
async function runningInfo(): Promise<{ port?: unknown; version?: unknown; startedAt?: unknown }> {
  try {
    return JSON.parse(await readFile(infoFile(), "utf8")) ?? {};
  } catch {
    return {};
  }
}

async function openRunning(handlers: Handlers, signal: AbortSignal): Promise<Socket> {
  // Written in this order.
  const key = await daemonToken().catch(() => "");
  const { port } = await runningInfo();
  if (typeof port !== "number" || !key) throw new DaepilotError("disconnected", `no running daemon in ${infoFile()}`);
  return Socket.open(`ws://127.0.0.1:${port}/v1`, handlers, signal, proveDaemon(key, port));
}

export const programName = windows ? "daepilot.exe" : "daepilot";

export function findBinary(): string {
  const { DAEPILOT_BIN, PATH } = environment();
  if (DAEPILOT_BIN) return DAEPILOT_BIN;
  // PATH is searched here because Windows would look in the current folder first.
  const folders = (PATH ?? "").split(delimiter).filter(isAbsolute);
  const installed = join(daepilotHome(), "bin", programName);
  const found = existsSync(installed) ? installed : folders.map((f) => join(f, programName)).find(isProgram);
  if (!found) throw new DaepilotError("daemon_missing", "daepilot is not installed on this computer");
  return found;
}

/** Not npm's `daepilot`, a script that looks for the program here too: it would find itself. */
function isProgram(file: string): boolean {
  try {
    return statSync(file).isFile() && !readFileSync(file).subarray(0, 2).equals(Buffer.from("#!"));
  } catch {
    return false;
  }
}

/** The program npm installed with the SDK. None: no package for this computer, or the app is packed without it. */
export function packaged(): string | undefined {
  try {
    const name = `@daepilot/bin-${process.platform}-${process.arch}`;
    return createRequire(import.meta.url).resolve(`${name}/bin/${programName}`);
  } catch {
    return undefined;
  }
}

/** Puts the program in the daemon's folder, unless that version or a newer one is there. */
function install(program: string): Promise<void> {
  return run(program, ["install"], INSTALL_MS);
}

function run(binary: string, args: string[], maxMs: number): Promise<void> {
  return new Promise((resolve, reject) => {
    const fail = (why: string) => {
      clearTimeout(timer);
      reject(new DaepilotError("daemon_missing", `${binary} ${args.join(" ")}: ${why}`));
    };
    const child = spawn(binary, args, { env: environment(), stdio: ["ignore", "ignore", "pipe"], windowsHide: true });
    const timer = setTimeout(() => child.kill(), maxMs);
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
  const draft = `${file}.${randomUUID()}`;
  await mkdir(dirname(file), { recursive: true, mode: 0o700 });
  try {
    // Restricted while still empty, then filled, then put in place.
    await writeFile(draft, "", { mode: 0o600 });
    if (windows) await onlyOwner(draft);
    await writeFile(draft, token);
    await replace(draft, file);
  } catch (error) {
    await rm(draft, { force: true });
    throw new DaepilotError("internal", `can't save the app's token in ${file}: ${(error as Error).message}`);
  }
}

/** Windows refuses while the app's other copy or a virus scanner has the old one open. */
async function replace(draft: string, file: string): Promise<void> {
  for (let tries = 0; ; tries++) {
    try {
      return await rename(draft, file);
    } catch (error) {
      if (!windows || tries === 20 || !["EPERM", "EACCES", "EBUSY"].includes((error as { code: string }).code)) throw error;
      await new Promise((done) => setTimeout(done, 10));
    }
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
