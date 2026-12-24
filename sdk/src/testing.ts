/**
 * For an app's own tests: the real daemon, in a home of its own, with an agent that does what the test says and
 * without anybody who is asked. It touches nothing of the user's daemon, agents and logins.
 */

import { execFile, spawn, type ChildProcess } from "node:child_process";
import { once } from "node:events";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, writeFileSync } from "node:fs";
import { rm } from "node:fs/promises";
import { createServer, type AddressInfo, type Server, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { promisify } from "node:util";
import { findBinary, packaged } from "./daemon.ts";
import { DaepilotError, hasKind } from "./error.ts";
import type { JsonSchema } from "./task.ts";

const windows = process.platform === "win32";
const START_MS = 30_000;
const STOP_MS = 10_000;

/** Found before the environment was changed. */
let usual: string | undefined;

/** What the agent is asked, and what it can do before it answers. */
export interface Turn {
  prompt: string;
  /** The prompts before it in the same conversation. */
  earlier: string[];
  schema: JsonSchema | undefined;
  /** The folder it works in, if the task has one. */
  folder: string | undefined;
  /** Writes a piece of the answer. */
  say(text: string): void;
  /**
   * Asks to use a tool, `Write` or `Bash` for example, and tells whether it may. Nothing is done: the test does what
   * is to be seen of it. What the agent says next starts its answer over. It may ask for several at once.
   */
  use(tool: string, input: object): Promise<boolean>;
}

/**
 * Plays the user's agent. It returns its answer: a text, data for a task with a schema, or nothing when it has said it
 * all. A `DaepilotError` of kind `agent_login`, `agent_limit` or `agent_failed` that it throws is how the task fails.
 */
export type ScriptedAgent = (turn: Turn) => unknown;

export interface TestDaemonOptions {
  /** Default: it answers with the prompt. */
  agent?: ScriptedAgent;
  /** The `daepilot` program. Default: the one `connect` would install or start. */
  program?: string;
  /**
   * More for the daemon's environment, which its processes and extensions get. Its `PATH` has only Node and what comes
   * with the system.
   */
  env?: Record<string, string>;
}

/**
 * Starts one. From then on `connect` in this process, and in those it starts, finds this daemon and no other: so one at
 * a time. After `close` it finds none.
 */
export async function startTestDaemon(options: TestDaemonOptions = {}): Promise<TestDaemon> {
  // The app's own copy, as `connect` would install it, before an installed one.
  const program = options.program ?? (usual ??= (!process.env.DAEPILOT_BIN && packaged()) || findBinary());
  const daemon = new TestDaemon(program, options);
  try {
    await daemon._listen();
    await daemon.start();
  } catch (error) {
    await daemon.close();
    throw error;
  }
  return daemon;
}

export class TestDaemon {
  /** Can be changed at any time, for the next turn. */
  agent: ScriptedAgent;
  /** Its own folder, in place of `~/.daepilot`. */
  readonly home: string;
  /** An empty one for tasks to work in, gone after `close`. */
  readonly folder: string;
  #root = mkdtempSync(join(tmpdir(), "daepilot-test-"));
  #program: string;
  #env: NodeJS.ProcessEnv;
  #consent: "allow" | "deny" = "allow";
  #daemon: ChildProcess | undefined;
  #said = "";
  #agents: Server;
  #conversations = new Map<string, string[]>();

  /** @internal */
  constructor(program: string, { agent, env }: TestDaemonOptions) {
    this.#program = program;
    this.agent = agent ?? (({ prompt }) => prompt);
    this.home = join(this.#root, "home");
    this.folder = join(this.#root, "folder");
    const [bin, user] = [join(this.#root, "bin"), join(this.#root, "user")];
    for (const folder of [this.home, this.folder, bin, user]) mkdirSync(folder);
    this.consent = "allow";
    this.#agents = createServer((socket) => void this.#play(socket).catch(() => socket.destroy()));
    // Another home and a short PATH: no agent of this computer is found.
    const system = windows ? [join(process.env.SystemRoot ?? "C:\\Windows", "System32")] : ["/usr/bin", "/bin"];
    const rest = Object.entries(process.env).filter(([name]) => !/^(path|node_options|daepilot_.*)$/i.test(name));
    const path = [bin, dirname(process.execPath), ...system].join(delimiter);
    this.#env = { ...Object.fromEntries(rest), PATH: path, HOME: user, USERPROFILE: user, ...env, DAEPILOT_HOME: this.home };
    // No program there: `connect` would start a daemon that asks the person.
    Object.assign(process.env, { DAEPILOT_HOME: this.home, DAEPILOT_BIN: join(this.#root, "started by the test") });
  }

  /** What the user says to every question from now on. */
  get consent(): "allow" | "deny" {
    return this.#consent;
  }

  set consent(answer: "allow" | "deny") {
    this.#consent = answer;
    writeFileSync(join(this.#root, "consent"), answer);
  }

  /** What the user would have been asked in a dialog so far. */
  get asked(): string[] {
    return this.#said
      .split(/^NOBODY WAS ASKED, .*? by --consent: /m)
      .slice(1)
      .map((question) => question.trim());
  }

  /** Again, after `stop`. */
  async start(): Promise<void> {
    const args = ["daemon", "run", "--consent", join(this.#root, "consent")];
    const daemon = spawn(this.#program, args, { env: this.#env, stdio: ["ignore", "ignore", "pipe"], windowsHide: true });
    this.#daemon = daemon;
    daemon.stderr.setEncoding("utf8").on("data", (text: string) => (this.#said += text));
    let failed: string | undefined;
    daemon.on("error", (error) => (failed = error.message));
    daemon.on("exit", () => (failed ??= this.#said.trim() || "it ended"));
    for (const end = Date.now() + START_MS; !this.#answers(daemon.pid); await pause(10)) {
      if (Date.now() > end) failed ??= "took too long";
      if (failed !== undefined) throw new DaepilotError("daemon_missing", `${this.#program}: ${failed}`);
    }
  }

  /** The file of an earlier one may still be there. */
  #answers(pid: number | undefined): boolean {
    try {
      return pid !== undefined && JSON.parse(readFileSync(join(this.home, "daemon.json"), "utf8")).pid === pid;
    } catch {
      return false;
    }
  }

  /** `crash`: at once, without a chance to end things. */
  async stop({ crash = false } = {}): Promise<void> {
    const daemon = this.#daemon;
    this.#daemon = undefined;
    if (daemon?.pid === undefined || daemon.exitCode !== null || daemon.signalCode !== null) return;
    const ended = once(daemon, "exit");
    const kill = () => void daemon.kill("SIGKILL");
    if (crash) kill();
    else await promisify(execFile)(this.#program, ["daemon", "stop"], { env: this.#env, windowsHide: true }).catch(kill);
    const timer = setTimeout(kill, STOP_MS);
    await ended;
    clearTimeout(timer);
  }

  /** Stops it and removes all of it. */
  async close(): Promise<void> {
    await this.stop();
    this.#agents.close();
    await rm(this.#root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  }

  /** @internal Puts the agent in place: a program that only passes on what it's told, to here. */
  async _listen(): Promise<void> {
    this.#agents.listen(0, "127.0.0.1").unref();
    await once(this.#agents, "listening");
    const { port } = this.#agents.address() as AddressInfo;
    const bin = join(this.#root, "bin");
    const file = join(bin, windows ? "agent.mjs" : "claude");
    writeFileSync(file, passOn(port));
    if (windows) writeFileSync(join(bin, "claude.cmd"), '@node "%dp0%\\agent.mjs" %*');
    else chmodSync(file, 0o755);
  }

  /** One run of the agent, as Claude Code speaks: a line of JSON for each message. */
  async #play(socket: Socket): Promise<void> {
    socket.on("error", () => {});
    /** Several tools may wait at once: each answer names the one it is for. */
    const asked = new Map<string, (may: boolean) => void>();
    const messages = (async function* () {
      for await (const line of createInterface({ input: socket })) {
        const message = JSON.parse(line);
        if (message.type !== "control_response") yield message;
        else asked.get(message.response.request_id)!(message.response.response.behavior === "allow");
      }
    })();
    const following = () => {
      const next = messages.next();
      // The connection broke: whoever waits is told, and often nobody does.
      next.catch(() => {});
      return next;
    };
    // The next one is always asked for, else no answer is read while the agent plays.
    let next = following();
    const take = async (): Promise<any> => {
      const { value, done } = await next;
      if (done) throw new Error("ended by the daemon");
      next = following();
      return value;
    };
    const put = (message: object) => void socket.write(`${JSON.stringify(message)}\n`);

    const { args, cwd } = await take();
    const after = (name: string): string | undefined => (args.includes(name) ? args[args.indexOf(name) + 1] : undefined);
    const tools = (after("--tools") ?? "").split(",").filter(Boolean);
    const earlier = [...(this.#conversations.get(after("--resume") ?? "") ?? [])];
    this.#conversations.set(after("--session-id") ?? "", earlier);
    const { request } = await take();
    const schema: JsonSchema | undefined = request.jsonSchema;
    if (schema) tools.push("StructuredOutput");

    for (let uses = 0; ; ) {
      const { message } = await take();
      let said = "";
      let over = true;
      const say = (text: string) => {
        if (over) put({ type: "stream_event", event: { type: "message_start" } });
        said = over ? text : said + text;
        over = false;
        put({ type: "stream_event", event: { type: "content_block_delta", delta: { type: "text_delta", text } } });
      };
      const use = async (name: string, input: object) => {
        const id = `use-${++uses}`;
        put({ type: "assistant", message: { content: [{ type: "tool_use", id, name, input }] } });
        put({ type: "control_request", request_id: id, request: { subtype: "can_use_tool", tool_name: name, input, tool_use_id: id } });
        const answer = new Promise<boolean>((done) => asked.set(id, done));
        const may = await Promise.race([answer, next.then(() => Promise.reject(new Error("ended by the daemon")))]);
        put({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: id, is_error: !may }] } });
        over = true;
        return may;
      };
      put({ type: "system", subtype: "init", tools, mcp_servers: [], permissionMode: "default" });
      try {
        const prompt: string = message.content;
        const answer = await this.agent({ prompt, earlier: [...earlier], schema, folder: tools.includes("Read") ? cwd : undefined, say, use });
        earlier.push(prompt);
        const text = answer === undefined ? said : typeof answer === "string" ? answer : JSON.stringify(answer);
        if (over && !schema) for (const word of text.match(/\s*\S+\s*$|\s*\S+/g) ?? []) say(word);
        const data = schema && typeof answer !== "string" ? answer : undefined;
        put({ type: "result", subtype: "success", is_error: false, result: text, structured_output: data });
      } catch (error) {
        const kind = hasKind(error, "agent_login") ? "authentication_failed" : hasKind(error, "agent_limit") ? "rate_limit" : "unknown";
        put({ type: "assistant", error: kind, message: { content: [] } });
        put({ type: "result", subtype: "success", is_error: true, result: error instanceof Error ? error.message : String(error) });
      }
    }
  }
}

const passOn = (port: number) => `#!/usr/bin/env node
import { connect } from "node:net";
const args = process.argv.slice(2);
if (args[0] === "--version") console.log("9.8.7 (scripted)");
else if (args[0] === "auth") console.log('{"loggedIn":true}');
else {
  const test = connect(${port}, "127.0.0.1");
  test.write(JSON.stringify({ args, cwd: process.cwd() }) + "\\n");
  test.on("error", () => process.exit(1)).on("close", () => process.exit());
  process.stdin.pipe(test).pipe(process.stdout);
}
`;

const pause = (ms: number) => new Promise((done) => setTimeout(done, ms));
