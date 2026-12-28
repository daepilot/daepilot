/**
 * For an app's own tests: the real daemon, in a home of its own, with an agent that does what the test says and
 * without anybody who is asked. It touches nothing of the user's daemon, agents and logins.
 */

import { execFile, spawn, type ChildProcess } from "node:child_process";
import { randomUUID } from "node:crypto";
import { once } from "node:events";
import { chmodSync, mkdirSync, mkdtempSync, readFileSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { rm } from "node:fs/promises";
import { createServer, type AddressInfo, type Server, type Socket } from "node:net";
import { tmpdir } from "node:os";
import { delimiter, dirname, join } from "node:path";
import { createInterface } from "node:readline";
import { promisify } from "node:util";
import { environment, findBinary, packaged, programName } from "./daemon.ts";
import { DaepilotError, hasKind } from "./error.ts";
import type { JsonSchema } from "./task.ts";

const windows = process.platform === "win32";
const START_MS = 30_000;
const STOP_MS = 10_000;

/** Found before the environment was changed, or as the test daemon has it that a program which started this one made. */
let usual: string | undefined;

/** The agents it can play: what their program is called, and where it keeps its login. */
const AGENTS = {
  claude: { bin: "claude", login: "" },
  copilot: { bin: "copilot", login: ".config/gh/hosts.yml" },
  droid: { bin: "droid", login: ".factory/auth.json" },
};

/**
 * `claude` is held to all a task promises (`strict`), `copilot` only when it answers and not in a folder, and `droid`
 * in neither: it is `loose`.
 */
export type TestAgent = keyof typeof AGENTS;

/** What the agent is asked, and what it can do before it answers. */
export interface Turn {
  /** Which one is asked. */
  agent: TestAgent;
  /** With `droid` your `system` comes before it, as with the real one. */
  prompt: string;
  /** `system` of the task. */
  system: string | undefined;
  /** `model` of the task, or of the one it goes on from. */
  model: string | undefined;
  /** The prompts before it in the same conversation. */
  earlier: string[];
  schema: JsonSchema | undefined;
  /** The folder it works in, if the task has one. */
  folder: string | undefined;
  /** It may only read there: `use` of anything else is refused, and nobody is asked. */
  readOnly: boolean;
  /** Aborted when the task was cancelled, or the daemon is gone. */
  signal: AbortSignal;
  /**
   * Writes a piece of the answer. The app sees it at once, but data for a schema with an object (as from `z.object`)
   * only at the end when the agent is `claude`: the real one doesn't show it before either.
   */
  say(text: string): void;
  /**
   * Asks to use a tool, `Write` or `Bash` for example, and tells whether it may. Nothing is done: the test does what
   * is to be seen of it. What the agent says next starts its answer over. It may ask for several at once.
   */
  use(tool: string, input: object): Promise<boolean>;
}

/**
 * Plays the user's agents. It returns its answer: a text, data for a task with a schema, or nothing when it has said it
 * all. A string is what the agent writes, also with a schema: there it is JSON, `'"a"'` for the text a. A `DaepilotError` of kind `agent_login`, `agent_limit` or `agent_failed` that it throws is how the task fails.
 */
export type ScriptedAgent = (turn: Turn) => unknown;

export interface TestDaemonOptions {
  /** Default: it answers with the prompt. */
  agent?: ScriptedAgent;
  /** The agents on this computer. Default: only `claude`. With `[]` there is none. */
  agents?: TestAgent[];
  /** Whether the user is logged in to them. Default: true. If not, tasks fail with `agent_login`. */
  loggedIn?: boolean;
  /** The `daepilot` program. Default: the one `connect` would install or start. */
  program?: string;
  /**
   * `false`: a computer without daepilot. No daemon runs until `connect` installs its `program`, or the one of the
   * package, and starts it. So this shows whether an app finds the program it brings.
   */
  installed?: boolean;
  /**
   * More for the daemon's environment, which its processes and extensions get. Its `PATH` has only Node and what comes
   * with the system.
   */
  env?: Record<string, string>;
}

/**
 * Starts one. From then on `connect` in this process, and in those it starts, finds this daemon and no other: so one at
 * a time. After `close` it finds none. It never starts at login.
 */
export async function startTestDaemon(options: TestDaemonOptions = {}): Promise<TestDaemon> {
  try {
    // The app's own copy, as `connect` would install it, before an installed one.
    usual ??= (!environment().DAEPILOT_BIN && packaged()) || findBinary();
  } catch (error) {
    if (!options.program && options.installed !== false) throw error;
  }
  const daemon = new TestDaemon(options.program ?? usual, options);
  try {
    await daemon._listen();
    if (options.installed !== false) await daemon.start();
  } catch (error) {
    await daemon.close();
    throw error;
  }
  return daemon;
}

/** What the user says: with `wait` the question stays on the screen until this is something else. */
export type Consent = "allow" | "deny" | "wait";

export class TestDaemon {
  /** Can be changed at any time, for the next turn. */
  agent: ScriptedAgent;
  /** Its own folder, in place of `~/.daepilot`. */
  readonly home: string;
  /** An empty one for tasks to work in, gone after `close`. */
  readonly folder: string;
  // As the agent is told it: the folder for temporary files can be a link (macOS) or a short name (Windows).
  #root = realpathSync.native(mkdtempSync(join(tmpdir(), "daepilot-test-")));
  #program: string;
  #env: NodeJS.ProcessEnv;
  #consent: Consent = "allow";
  /** The last one that this started. The app may start others. */
  #daemon: ChildProcess | undefined;
  #agents: Server;
  #installed: TestAgent[];
  #loggedIn: boolean;
  #conversations = new Map<string, string[]>();

  /** @internal */
  constructor(program: string | undefined, options: TestDaemonOptions) {
    const { agent, agents = ["claude"], loggedIn = true, installed = true, env } = options;
    this.agent = agent ?? (({ prompt }) => prompt);
    this.#installed = agents;
    this.#loggedIn = loggedIn;
    this.home = join(this.#root, "home");
    this.folder = join(this.#root, "folder");
    const [bin, user] = [join(this.#root, "bin"), join(this.#root, "user")];
    for (const folder of [this.home, this.folder, bin, user]) mkdirSync(folder);
    this.consent = "allow";
    this.#program = installed && program ? program : join(this.home, "bin", programName);
    this.#agents = createServer((socket) => void this.#play(socket).catch(() => socket.destroy()));
    // Agents are looked for in `bin` only. Another home and a short PATH: they find nothing of this computer's either.
    const system = windows ? [join(process.env.SystemRoot ?? "C:\\Windows", "System32")] : ["/usr/bin", "/bin"];
    const rest = Object.entries(process.env).filter(([name]) => !/^(path|node_options|daepilot_.*)$/i.test(name));
    const path = [bin, dirname(process.execPath), ...system].join(delimiter);
    const own = { DAEPILOT_HOME: this.home, DAEPILOT_CONSENT: join(this.#root, "consent"), DAEPILOT_AGENTS: bin };
    this.#env = { ...Object.fromEntries(rest), PATH: path, HOME: user, USERPROFILE: user, ...env, ...own };
    // What the SDK starts a daemon with. A client that doesn't know of it finds no program: its daemon would ask the
    // person.
    const forApp = join(this.#root, "env.json");
    writeFileSync(forApp, JSON.stringify({ ...this.#env, ...(installed && { DAEPILOT_BIN: program }) }), { mode: 0o600 });
    const none = join(this.#root, "started by the test");
    Object.assign(process.env, { DAEPILOT_HOME: this.home, DAEPILOT_BIN: none, DAEPILOT_TEST: forApp });
  }

  /** What the user says to every question from now on, and to one that waits. */
  get consent(): Consent {
    return this.#consent;
  }

  set consent(answer: Consent) {
    this.#consent = answer;
    writeFileSync(join(this.#root, "consent"), answer);
  }

  /** What the user has been asked in a dialog so far, the one that waits too. */
  get asked(): string[] {
    return this.#file("asked").split("\n").filter(Boolean).map((line) => JSON.parse(line));
  }

  /** The address at which the dashboard was opened last. No browser opens. */
  get opened(): string | undefined {
    return this.#file("browsed") || undefined;
  }

  /** Empty when it isn't there. */
  #file(name: string): string {
    try {
      return readFileSync(join(this.home, name), "utf8");
    } catch {
      return "";
    }
  }

  /** Again, after `stop`. Does nothing if the app has started it. */
  async start(): Promise<void> {
    if (this.#file("daemon.json") && (await this.#pid())) return;
    const args = ["daemon", "run", "--consent", join(this.#root, "consent")];
    const daemon = spawn(this.#program, args, { env: this.#env, stdio: ["ignore", "ignore", "pipe"], windowsHide: true });
    this.#daemon = daemon;
    let said = "";
    let failed: string | undefined;
    daemon.stderr.setEncoding("utf8").on("data", (text: string) => (said += text));
    daemon.on("error", (error) => (failed = error.message));
    daemon.on("exit", () => (failed ??= said.trim() || "it ended"));
    // The file of an earlier one may still be there.
    const answers = () => daemon.pid !== undefined && Number(/"pid":\s*(\d+)/.exec(this.#file("daemon.json"))?.[1]) === daemon.pid;
    for (const end = Date.now() + START_MS; !answers(); await pause(10)) {
      if (Date.now() > end) failed ??= "took too long";
      if (failed === undefined) continue;
      // The app was faster.
      if (await this.#pid()) return;
      throw new DaepilotError("daemon_missing", `${this.#program}: ${failed}`);
    }
  }

  /** Of the daemon that runs, whoever started it. */
  async #pid(): Promise<number | undefined> {
    const daemon = this.#daemon;
    if (daemon?.pid && daemon.exitCode === null && daemon.signalCode === null) return daemon.pid;
    const said = await this.#run("daemon", "status").catch(() => "");
    return Number(/ pid (\d+)/.exec(said)?.[1]) || undefined;
  }

  async #run(...args: string[]): Promise<string> {
    return (await promisify(execFile)(this.#program, args, { env: this.#env, windowsHide: true })).stdout;
  }

  /**
   * As the user does it: the app starts it again only when it wants something new. `crash`: at once, without a chance to
   * end things, and the app starts it again by itself.
   */
  async stop({ crash = false } = {}): Promise<void> {
    const pid = await this.#pid();
    // Also when none runs: then the app that is about to start one doesn't.
    if (!crash) await this.#run("daemon", "stop").catch(() => {});
    if (!pid) return;
    if (crash) kill(pid);
    for (const end = Date.now() + STOP_MS; runs(pid); await pause(10)) if (Date.now() > end) kill(pid);
  }

  /** Stops it and removes all of it. */
  async close(): Promise<void> {
    // From here on no app starts one.
    rmSync(join(this.#root, "env.json"), { force: true });
    await this.stop();
    this.#agents.close();
    await rm(this.#root, { recursive: true, force: true, maxRetries: 20, retryDelay: 100 });
  }

  /** @internal Puts the agents in place: programs that only pass on what they're told, to here. */
  async _listen(): Promise<void> {
    this.#agents.listen(0, "127.0.0.1").unref();
    await once(this.#agents, "listening");
    const { port } = this.#agents.address() as AddressInfo;
    for (const id of this.#installed) {
      const { bin, login } = AGENTS[id];
      const file = join(this.#root, "bin", windows ? `${bin}.mjs` : bin);
      writeFileSync(file, passOn(id, port, this.#loggedIn));
      if (windows) writeFileSync(join(this.#root, "bin", `${bin}.cmd`), `@node "%dp0%\\${bin}.mjs" %*`);
      else chmodSync(file, 0o755);
      if (!login || !this.#loggedIn) continue;
      const kept = join(this.#root, "user", login);
      mkdirSync(dirname(kept), { recursive: true });
      writeFileSync(kept, "scripted");
    }
  }

  /** One run of an agent's program. */
  async #play(socket: Socket): Promise<void> {
    const line = new Line(socket);
    const { agent, args, cwd, system } = await line.take();
    const after = (name: string) => {
      const at = args.findIndex((arg: string) => arg === name || arg.startsWith(`${name}=`));
      return at < 0 ? undefined : args[at].slice(name.length + 1) || args[at + 1];
    };
    const start = { agent, args, cwd, system: told(system), after };
    await (agent === "claude" ? this.#claude(line, start) : this.#acp(line, start));
  }

  /** As Claude Code speaks. */
  async #claude(line: Line, { cwd, after }: Start): Promise<void> {
    const tools = (after("--tools") ?? "").split(",").filter(Boolean);
    const { request } = await line.take();
    const run: Run = {
      agent: "claude",
      earlier: [...(this.#conversations.get(after("--resume") ?? "") ?? [])],
      model: after("--model"),
      system: told(request.systemPrompt ?? request.appendSystemPrompt),
      schema: request.jsonSchema,
      folder: tools.includes("Read") ? cwd : undefined,
      readOnly: tools.includes("Read") && !tools.includes("Write"),
      signal: line.signal,
    };
    this.#conversations.set(after("--session-id") ?? "", run.earlier);
    if (run.schema) tools.push("StructuredOutput");
    const own = !!run.schema;
    for (;;) {
      const { message } = await line.take();
      line.put({ type: "system", subtype: "init", tools, mcp_servers: [], permissionMode: "default" });
      const stream = (text: string, anew: boolean) => {
        if (anew) line.put({ type: "stream_event", event: { type: "message_start" } });
        line.put({ type: "stream_event", event: { type: "content_block_delta", delta: { type: "text_delta", text } } });
      };
      // Data it gives with a tool, so none of it is seen before the end. What it says before another tool is no data.
      let unseen = "";
      const write = own ? (text: string, anew: boolean) => void (unseen = anew ? text : unseen + text) : stream;
      const ask = async (id: string, name: string, input: object) => {
        if (unseen) stream(unseen, true);
        unseen = "";
        line.put({ type: "assistant", message: { content: [{ type: "tool_use", id, name, input }] } });
        const request = { subtype: "can_use_tool", tool_name: name, input, tool_use_id: id };
        const { response } = await line.ask(id, { type: "control_request", request_id: id, request });
        const may = response.response.behavior === "allow";
        line.put({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: id, is_error: !may }] } });
        return may;
      };
      try {
        const { text, data } = await this.#turn(run, message.content, write, ask);
        line.put({ type: "result", subtype: "success", is_error: false, result: text, structured_output: own ? data : undefined });
      } catch (error) {
        const kind = hasKind(error, "agent_login") ? "authentication_failed" : hasKind(error, "agent_limit") ? "rate_limit" : "unknown";
        line.put({ type: "assistant", error: kind, message: { content: [] } });
        line.put({ type: "result", subtype: "success", is_error: true, result: words(error) });
      }
    }
  }

  /** In the Agent Client Protocol, as the others speak. */
  async #acp(line: Line, { agent, args, cwd, system, after }: Start): Promise<void> {
    const works = after("--available-tools") === "view" || !!after("--only-tools")?.includes("Read");
    const run: Run = {
      agent,
      earlier: [],
      model: after("--model") ?? after("-m"),
      system,
      schema: undefined,
      folder: works ? cwd : undefined,
      // `droid` does no such task.
      readOnly: agent === "copilot" && works && !args.includes("--available-tools=create"),
      signal: line.signal,
    };
    let session: string = randomUUID();
    let messageId = 0;
    const update = (update: object) => line.put({ method: "session/update", params: { sessionId: session, update } });
    const write = (text: string, anew: boolean) => {
      if (anew) messageId++;
      update({ sessionUpdate: "agent_message_chunk", messageId: `${messageId}`, content: { type: "text", text } });
    };
    const ask = async (id: string, name: string, rawInput: object) => {
      const toolCall = { toolCallId: id, name, title: name, kind: "other", rawInput };
      update({ sessionUpdate: "tool_call", ...toolCall, status: "pending" });
      const options = [{ optionId: "yes", kind: "allow_once", name: "Yes" }, { optionId: "no", kind: "reject_once", name: "No" }];
      const params = { sessionId: session, toolCall, options };
      const { result } = await line.ask(id, { id, method: "session/request_permission", params });
      const may = result.outcome.optionId === "yes";
      update({ sessionUpdate: "tool_call_update", toolCallId: id, status: may ? "completed" : "failed" });
      return may;
    };
    for (;;) {
      const { id, method, params } = await line.take();
      if (method === "initialize") {
        const result = { protocolVersion: 1, agentCapabilities: { loadSession: true }, agentInfo: { name: agent, version: SCRIPTED } };
        line.put({ id, result });
      } else if (method === "session/prompt") {
        try {
          const { text, said } = await this.#turn(run, params.prompt[0].text, write, ask);
          if (text !== said) write(text, true);
          line.put({ id, result: { stopReason: "end_turn" } });
        } catch (error) {
          const code = hasKind(error, "agent_login") ? -32000 : -32603;
          line.put({ id, error: { code, message: hasKind(error, "agent_limit") ? `rate limit: ${words(error)}` : words(error) } });
        }
      } else {
        session = params.sessionId ?? session;
        run.earlier = [...(this.#conversations.get(session) ?? [])];
        this.#conversations.set(session, run.earlier);
        line.put({ id, result: { sessionId: session } });
      }
    }
  }

  /** Has the test's function answer. `write` begins its text anew when told to, `ask` waits for the answer. */
  async #turn(
    run: Run,
    given: string,
    write: (text: string, anew: boolean) => void,
    ask: (id: string, tool: string, input: object) => Promise<boolean>,
  ): Promise<{ text: string; data: unknown; said: string }> {
    if (!this.#loggedIn) throw new DaepilotError("agent_login", "not logged in");
    // A schema that the agent has no place for is behind the prompt.
    const [before, behind] = given.split(SCHEMA);
    let prompt = before!;
    if (behind !== undefined) run.schema = JSON.parse(behind);
    if (prompt.startsWith(ANSWERING)) prompt = prompt.slice(ANSWERING.length).trimStart();
    let said = "";
    let anew = true;
    const say = (text: string) => {
      write(text, anew);
      said = anew ? text : said + text;
      anew = false;
    };
    const use = async (tool: string, input: object) => {
      const may = await ask(`use-${randomUUID()}`, tool, input);
      anew = true;
      return may;
    };
    const earlier = [...run.earlier];
    const answer = await this.agent({ ...run, prompt, earlier, say, use });
    run.earlier.push(prompt);
    const text = answer === undefined ? said : typeof answer === "string" ? answer : JSON.stringify(answer);
    if (anew && !run.schema) for (const word of text.match(/\s*\S+\s*$|\s*\S+/g) ?? []) say(word);
    return { text, data: typeof answer === "string" ? undefined : answer, said: anew ? "" : said };
  }
}

/** What an agent's program was started with. */
interface Start {
  agent: TestAgent;
  args: string[];
  cwd: string;
  system: string | undefined;
  /** What is given for an option: `name value` or `name=value`. */
  after(name: string): string | undefined;
}

type Run = Omit<Turn, "prompt" | "say" | "use">;

/** A connection to an agent's program: a line of JSON for each message. */
class Line {
  readonly signal: AbortSignal;
  #socket: Socket;
  #read: any[] = [];
  #came = () => {};
  /** Several questions may wait at once: each answer names the one it is for. */
  #asked = new Map<string, (answer: any) => void>();
  #gone: Promise<never>;

  constructor(socket: Socket) {
    const gone = new AbortController();
    this.signal = gone.signal;
    this.#socket = socket;
    this.#gone = new Promise((_, reject) => {
      socket.on("error", () => {}).on("close", () => {
        gone.abort();
        reject(new Error("ended by the daemon"));
      });
    });
    // Often nobody waits then.
    this.#gone.catch(() => {});
    const lines = createInterface({ input: socket });
    lines.on("error", () => {}).on("line", (line) => {
      const message = JSON.parse(line);
      const asked = this.#asked.get(message.response?.request_id ?? message.id);
      if (asked && !message.method) return asked(message);
      this.#read.push(message);
      this.#came();
    });
  }

  put(message: object): void {
    this.#socket.write(`${JSON.stringify(message)}\n`);
  }

  /** The next message that isn't an answer. */
  async take(): Promise<any> {
    while (!this.#read.length) await Promise.race([this.#gone, new Promise<void>((came) => (this.#came = came))]);
    return this.#read.shift();
  }

  ask(id: string, message: object): Promise<any> {
    const answer = new Promise((done) => this.#asked.set(id, done));
    this.put(message);
    return Promise.race([this.#gone, answer]);
  }
}

/** The daemon's own words, which aren't the test's: see `daemon/src/tasks/`. */
const ANSWERING = "Answer the request directly. You have no tools: you can't read files, run commands or look anything up.";
const SCHEMA = /\n\n?Answer with one JSON value that matches this JSON Schema, and nothing else:\n/;
const told = (system: string | undefined) => (system === ANSWERING ? undefined : system);

const words = (error: unknown) => (error instanceof Error ? error.message : String(error));

const SCRIPTED = "9.8.7";

const passOn = (agent: TestAgent, port: number, loggedIn: boolean) => `#!/usr/bin/env node
import { readFileSync } from "node:fs";
import { connect } from "node:net";
const args = process.argv.slice(2);
if (args[0] === "--version") console.log("${SCRIPTED} (scripted)");
else if (args[0] === "auth") console.log('{"loggedIn":${loggedIn}}');
else {
  let system;
  try {
    system = readFileSync(process.env.COPILOT_HOME + "/copilot-instructions.md", "utf8");
  } catch {}
  const test = connect(${port}, "127.0.0.1");
  test.write(JSON.stringify({ agent: "${agent}", args, cwd: process.cwd(), system }) + "\\n");
  test.on("error", () => process.exit(1)).on("close", () => process.exit());
  process.stdin.pipe(test).pipe(process.stdout);
}
`;

const kill = (pid: number) => void (runs(pid) && process.kill(pid, "SIGKILL"));

function runs(pid: number): boolean {
  try {
    return process.kill(pid, 0);
  } catch {
    return false;
  }
}

const pause = (ms: number) => new Promise((done) => setTimeout(done, ms));
