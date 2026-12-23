/** The real daemon and relay, in a home of their own, with a scripted agent and nobody to ask. */

import { execFile, spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { chmodSync, copyFileSync, existsSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { rm } from "node:fs/promises";
import { networkInterfaces, tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";
import { promisify } from "node:util";

const windows = process.platform === "win32";
const target = process.env.CARGO_TARGET_DIR ?? fileURLToPath(new URL("../../../target", import.meta.url));
const program = (name: string) => join(target, "debug", windows ? `${name}.exe` : name);

/** Why these tests can't run here. */
export const unready = ["daepilot", "daepilot-relay"].every((name) => existsSync(program(name)))
  ? // The daemon would listen on its address, and the firewall might ask the person about it.
    Object.keys(networkInterfaces()).some((name) => /^tailscale/i.test(name)) && "this computer is on Tailscale"
  : `no programs in ${join(target, "debug")}: run "cargo build --workspace" first`;

export const pause = (ms: number) => new Promise((done) => setTimeout(done, ms));
/** The test runner's own timeout is the limit. */
export async function until(condition: () => unknown): Promise<void> {
  while (!(await condition())) await pause(10);
}

export class Site {
  readonly root = mkdtempSync(join(tmpdir(), "daepilot-real-"));
  readonly home = join(this.root, "home");
  readonly folder = join(this.root, "folder");
  /** Runs when a test is over, the last first. */
  after: (() => unknown)[] = [];
  #env: NodeJS.ProcessEnv;
  #consent = join(this.root, "consent");
  #daemon: ChildProcess | undefined;
  #said = "";

  constructor() {
    const [bin, user] = [join(this.root, "bin"), join(this.root, "user")];
    for (const folder of [bin, user, this.folder, this.home]) mkdirSync(folder);
    const agent = join(bin, windows ? "agent.mjs" : "claude");
    copyFileSync(new URL("./agent.mjs", import.meta.url), agent);
    if (windows) writeFileSync(join(bin, "claude.cmd"), '@node "%dp0%\\agent.mjs" %*');
    else chmodSync(agent, 0o755);
    // Another user's folder and a short PATH: no agent of this computer is found.
    const path = [bin, dirname(process.execPath), ...(windows ? [`${process.env.SystemRoot}\\System32`] : ["/usr/bin", "/bin"])];
    const rest = Object.entries(process.env).filter(([name]) => !/^(path|NODE_.*|DAEPILOT_.*)$/i.test(name));
    this.#env = { ...Object.fromEntries(rest), PATH: path.join(delimiter), HOME: user, USERPROFILE: user, DAEPILOT_HOME: this.home };
    this.consent("allow");
    // The SDK must not start one itself: that one would ask the person.
    Object.assign(process.env, { DAEPILOT_HOME: this.home, DAEPILOT_BIN: join(this.root, "none") });
  }

  consent(answer: "allow" | "deny"): void {
    writeFileSync(this.#consent, answer);
  }

  /** Every question somebody would have been asked, with its answer. */
  get asked(): string[] {
    return this.#said.split("NOBODY WAS ASKED, ").slice(1);
  }

  async start(): Promise<void> {
    const args = ["daemon", "run", "--consent", this.#consent];
    const daemon = spawn(program("daepilot"), args, { env: this.#env, stdio: ["ignore", "ignore", "pipe"], windowsHide: true });
    this.#daemon = daemon;
    daemon.stderr.on("data", (data) => (this.#said += data));
    // The file of an earlier one may still be there.
    const mine = () => JSON.parse(readFileSync(join(this.home, "daemon.json"), "utf8")).pid === daemon.pid;
    await until(() => {
      if (daemon.exitCode !== null) throw new Error(`the daemon ended: ${this.#said}`);
      try {
        return mine();
      } catch {
        return false;
      }
    });
  }

  /** `crash`: without a chance to say goodbye. */
  async stop(crash = false): Promise<void> {
    const daemon = this.#daemon;
    if (!daemon || daemon.exitCode !== null || daemon.signalCode !== null) return;
    const ended = once(daemon, "exit");
    if (crash) daemon.kill("SIGKILL");
    else await promisify(execFile)(program("daepilot"), ["daemon", "stop"], { env: this.#env, windowsHide: true });
    await ended;
  }

  async relay(): Promise<Relay> {
    const relay = new Relay();
    this.after.push(() => relay.stop());
    await relay.start();
    return relay;
  }

  async remove(): Promise<void> {
    for (const run of this.after.splice(0).reverse()) await run();
    await this.stop().catch(() => this.stop(true));
    await rm(this.root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  }
}

/** Keeps its address over a restart. */
export class Relay {
  readonly token = "only for this test";
  #at = "127.0.0.1:0";
  #process: ChildProcess | undefined;

  get url(): string {
    return `ws://${this.#at}`;
  }

  async start(): Promise<void> {
    const args = ["--listen", this.#at, "--token", this.token, "--rate", "100000000"];
    const relay = spawn(program("daepilot-relay"), args, { stdio: ["ignore", "pipe", "inherit"], windowsHide: true });
    this.#process = relay;
    for await (const line of createInterface({ input: relay.stdout })) {
      this.#at = /^listening on (.+)$/.exec(line)![1]!;
      return;
    }
    throw new Error("the relay doesn't start");
  }

  async stop(): Promise<void> {
    const relay = this.#process;
    this.#process = undefined;
    if (!relay || relay.exitCode !== null) return;
    const ended = once(relay, "exit");
    relay.kill();
    await ended;
  }
}
