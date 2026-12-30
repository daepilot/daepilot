/** The real programs, and the relay as a test needs it. */

import { spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { existsSync } from "node:fs";
import { networkInterfaces } from "node:os";
import { join } from "node:path";
import { createInterface } from "node:readline";
import { fileURLToPath } from "node:url";

const windows = process.platform === "win32";
const target = process.env.CARGO_TARGET_DIR ?? fileURLToPath(new URL("../../../target", import.meta.url));
export const program = (name: string) => join(target, "debug", windows ? `${name}.exe` : name);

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
