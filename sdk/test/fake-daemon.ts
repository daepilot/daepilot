/** A daemon that follows docs/protocol.md without agents, programs or dialogs. It answers devices on the same port. */

import { createHash, createHmac, generateKeyPairSync, randomBytes } from "node:crypto";
import { once } from "node:events";
import { existsSync } from "node:fs";
import { mkdir, mkdtemp, rm, writeFile } from "node:fs/promises";
import { createServer, type Server } from "node:http";
import type { AddressInfo } from "node:net";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { WebSocketServer } from "ws";
import { VERSION } from "../src/version.ts";
import type { AgentInfo, Approval, Choice, Grant, Invite, ProcessEnd, ProcessInfo, TaskInfo } from "../src/wire.ts";
import { publicBytes, SealedEnd } from "./sealed-end.ts";

class Refusal extends Error {
  kind: string;
  constructor(kind: string, message = kind) {
    super(message);
    this.kind = kind;
  }
}

/** The daemon's end of a connection: a WebSocket, or a sealed one. */
interface End {
  send(text: string): void;
  close(code: number): void;
  terminate(): void;
  pause(): void;
}

interface Conn {
  ws: End;
  sealed?: SealedEnd;
  app?: string;
  device?: string;
  grants: Grant[];
  proved?: boolean;
  /** Slow requests it waits for now. */
  slow: number;
}

interface FakeProcess {
  app: string;
  info: ProcessInfo;
  /** Everything it ever wrote, per stream; `info.kept` says from where on it is kept. */
  written: Buffer[];
  attached: Set<Conn>;
  input: Buffer[];
}

const AGENT: AgentInfo = {
  id: "claude",
  name: "Claude Code",
  installed: true,
  version: "1",
  loggedIn: null,
  answers: { hold: "strict", why: null },
  folder: { hold: "loose", why: "It does as it likes." },
  readOnly: { hold: "no", why: "It writes as it likes." },
  forks: true,
};
const NEEDS: [prefix: string, grant: Grant][] = [
  ["process.", "process"],
  ["task.", "run"],
  ["agent.", "run"],
  ["approval.", "process"],
  ["extension.", "extension"],
  ["remote.", "remote"],
  ["device.", "remote"],
];

const sha = (text: string) => createHash("sha256").update(text).digest("hex");

export class FakeDaemon {
  readonly home: string;
  consent: "yes" | "no" | "never" = "yes";
  /** Every consent asked for: the app and what it wants. */
  asked: { app: string; grants: Grant[] }[] = [];
  /** Every request, by method. */
  seen: { method: string; params: any }[] = [];
  /** Requests that never get their answer: the connection is cut instead. */
  cutOn = new Set<string>();
  /** Runs when a request arrives, before it is answered. */
  onRequest: (method: string, params: any) => void = () => {};
  /** It takes no new tasks. */
  draining = false;
  starts = 0;
  startFails: string | undefined;
  /** The next requests of these methods get this answer. */
  canned = new Map<string, unknown>();
  /** Methods it is too old for. */
  unknown = new Set<string>();
  tasks = new Map<string, { app: string; info: TaskInfo; waiting: Set<() => void> }>();
  processes: FakeProcess[] = [];
  extensionToken = "extension-token";
  devices = new Map<string, { sha: string; app: string; grants: Grant[] }>();
  /** The daemon's own key, for devices. */
  keys = generateKeyPairSync("x25519");
  /** Every address a device came to. */
  paths: string[] = [];
  /** Where the next start listens. 0: anywhere. */
  port = 0;
  /** Where it tells devices it is. An older daemon doesn't. */
  urls: string[] | undefined;
  /** The relay hangs up on a device with this code. */
  relayCloses: number | undefined;
  #codes = new Map<string, { app: string; grants: Grant[] }>();
  apps = new Map<string, { sha: string; grants: Grant[] }>();
  #approvals = new Map<string, { app: string; approval: Approval; choice?: Choice; waiting: Set<() => void> }>();
  #conns = new Set<Conn>();
  #server: WebSocketServer | undefined;
  #starter: Server | undefined;
  #requests = new Map<number, (answer: any) => void>();
  #ids = 0;

  private constructor(home: string) {
    this.home = home;
  }

  /** Points this process's environment at a temporary home. Not started: `connect` does that. */
  static async create(): Promise<FakeDaemon> {
    const daemon = new FakeDaemon(await mkdtemp(join(tmpdir(), "daepilot-sdk-")));
    const starter = createServer(async (_, answer) => {
      if (daemon.startFails) return answer.writeHead(500).end(daemon.startFails);
      await daemon.start();
      answer.end();
    }).listen(0, "127.0.0.1");
    await once(starter, "listening");
    daemon.#starter = starter;
    Object.assign(process.env, {
      DAEPILOT_HOME: daemon.home,
      DAEPILOT_BIN: process.execPath,
      NODE_OPTIONS: `--import ${new URL("./fake-bin.mjs", import.meta.url).href}`,
      FAKE_DAEMON_STARTER: `http://127.0.0.1:${(starter.address() as AddressInfo).port}`,
    });
    return daemon;
  }

  get url(): string {
    return `ws://127.0.0.1:${(this.#server!.address() as AddressInfo).port}/v1`;
  }

  get key(): string {
    return publicBytes(this.keys.publicKey).toString("base64url");
  }

  /** Where devices come in: directly, or as if through a relay. */
  get sealedUrl(): string {
    return `${this.url}/sealed`;
  }

  get relayUrl(): string {
    return `${this.url}/to/${createHash("sha256").update(publicBytes(this.keys.publicKey)).digest("base64url")}`;
  }

  invite(app: string, grants: Grant[], urls = [this.sealedUrl]): Invite {
    const code = randomBytes(16).toString("base64url");
    this.#codes.set(code, { app, grants });
    const { key } = this;
    const link = `daepilot://pair#${Buffer.from(JSON.stringify({ v: 1, code, key, urls })).toString("base64url")}`;
    return { code, expiresAt: Date.now() + 300_000, urls, key, link };
  }

  /** The sealed connections of now. */
  get sealed(): SealedEnd[] {
    return [...this.#conns].flatMap((conn) => conn.sealed ?? []);
  }

  get connections(): number {
    return this.#conns.size;
  }

  async start(): Promise<void> {
    if (this.#server) return;
    this.starts++;
    const server = new WebSocketServer({ host: "127.0.0.1", port: this.port, maxPayload: 16 * 1024 * 1024 });
    await once(server, "listening");
    this.#server = server;
    await rm(join(this.home, "daemon.stopped"), { force: true });
    server.shouldHandle = ({ url }) => ["/v1", "/v1/sealed", new URL(this.relayUrl).pathname].includes(url!);
    server.on("connection", (socket, request) => {
      const plain = request.url === "/v1";
      if (plain && request.headers.origin) return socket.terminate();
      if (!plain) this.paths.push(request.url!);
      if (request.url!.startsWith("/v1/to/") && this.relayCloses) return socket.close(this.relayCloses);
      const sealed = plain ? undefined : new SealedEnd(socket, this.keys);
      const ws = sealed ?? socket;
      const conn: Conn = { ws, grants: [], slow: 0, ...(sealed && { sealed }) };
      this.#conns.add(conn);
      ws.on("message", (data) => void this.#read(conn, JSON.parse(String(data))));
      ws.on("close", () => {
        this.#conns.delete(conn);
        for (const p of this.processes) p.attached.delete(conn);
      });
    });
    await mkdir(this.home, { recursive: true });
    await writeFile(join(this.home, "daemon.token"), "daemon-token\n");
    const { port } = server.address() as AddressInfo;
    const info = { pid: process.pid, port, version: VERSION, protocol: 1, startedAt: Date.now() };
    await writeFile(join(this.home, "daemon.json"), JSON.stringify(info));
  }

  /** As if it crashed: running tasks are interrupted, processes are gone, `daemon.json` stays behind. */
  async stop(): Promise<void> {
    const server = this.#server;
    this.#server = undefined;
    this.drop();
    if (server) await new Promise((done) => server.close(done));
    this.processes = [];
  }

  /** Ends in order: `code` says why. */
  async end(code: number): Promise<void> {
    const server = this.#server;
    this.#server = undefined;
    await rm(join(this.home, "daemon.json"));
    for (const { ws } of this.#conns) ws.close(code);
    if (server) await new Promise((done) => server.close(done));
  }

  async remove(): Promise<void> {
    await this.stop();
    this.#starter?.close();
    await rm(this.home, { recursive: true, force: true });
  }

  /** Cuts every connection. */
  drop(): void {
    for (const { ws } of this.#conns) ws.terminate();
  }

  /** Connections open so far get no answers any more. */
  freeze(): void {
    for (const { ws } of this.#conns) ws.pause();
  }

  hasFile(...path: string[]): boolean {
    return existsSync(join(this.home, ...path));
  }

  // --- what a test makes happen ---

  event(app: string, method: string, params: object): void {
    for (const conn of this.#conns) if (conn.app === app) this.#send(conn, { method, params });
  }

  /** A request to the app's connection. */
  request(app: string, method: string, params: object): Promise<any> {
    const conn = [...this.#conns].find((c) => c.app === app)!;
    const id = ++this.#ids;
    return new Promise((done) => {
      this.#requests.set(id, done);
      this.#send(conn, { id, method, params });
    });
  }

  /** Its addresses are others now. */
  move(urls: unknown): void {
    this.urls = urls as string[];
    for (const conn of this.#conns) if (conn.device) this.#send(conn, { method: "remote.changed", params: { urls } });
  }

  changeTask(id: string, change: Partial<TaskInfo>): void {
    const task = this.tasks.get(id)!;
    Object.assign(task.info, change);
    this.event(task.app, "task.changed", { task: task.info });
    if (change.state !== "running") for (const wake of [...task.waiting]) wake();
  }

  finishTask(id: string, answer: { text?: string; data?: unknown }): void {
    this.changeTask(id, { state: "done", endedAt: Date.now(), ...answer });
  }

  writeText(id: string, at: number, text: string): void {
    const task = this.tasks.get(id)!;
    task.info.text = (task.info.text ?? "").slice(0, at) + text;
    this.event(task.app, "task.text", { id, at, text });
  }

  process(name: string): FakeProcess {
    return this.processes.findLast((p) => p.info.name === name)!;
  }

  output(name: string, data: string | Uint8Array, stream = 0): void {
    const p = this.process(name);
    const at = p.info.kept[stream]![1];
    const bytes = Buffer.from(data as Uint8Array);
    p.written[stream] = Buffer.concat([p.written[stream]!, bytes]);
    p.info.kept[stream]![1] += bytes.length;
    for (const conn of p.attached) this.#sendOutput(conn, p, stream, at);
  }

  exit(name: string, code: number | null, end: ProcessEnd = "exited"): void {
    const p = this.process(name);
    Object.assign(p.info, { running: false, exitCode: code, end });
    for (const conn of p.attached) {
      this.#send(conn, { method: "process.exit", params: { name, id: p.info.id, code, end } });
      this.#send(conn, { method: "process.changed", params: { process: p.info } });
    }
  }

  // --- the protocol ---

  #send(conn: Conn, message: object): void {
    conn.ws.send(JSON.stringify({ jsonrpc: "2.0", ...message }));
  }

  #sendOutput(conn: Conn, p: FakeProcess, stream: number, from: number): void {
    const { name, id, kept, terminal } = p.info;
    const size = terminal ?? undefined;
    for (let at = Math.max(from, kept[stream]![0]); at < kept[stream]![1]; at += 65536) {
      const b64 = p.written[stream]!.subarray(at, at + 65536).toString("base64");
      this.#send(conn, { method: "process.output", params: { name, id, stream, at, b64, size } });
    }
  }

  async #read(conn: Conn, { id, method, params, ...answer }: any): Promise<void> {
    if (method === undefined) return this.#requests.get(id)?.(answer);
    this.seen.push({ method, params });
    this.onRequest(method, params);
    if (this.cutOn.delete(method)) return conn.ws.terminate();
    if (!this.#server) return;
    let after = () => {};
    const slow = ["task.run", "task.runReadOnly", "task.get", "approval.wait"].includes(method);
    if (slow) conn.slow++;
    try {
      if (slow && conn.slow > 256) throw new Refusal("invalid", "too many requests at once");
      const result = await this.#call(conn, method, params, (run) => (after = run));
      this.#send(conn, { id, result });
      after();
    } catch (error) {
      if (!(error instanceof Refusal)) throw error;
      this.#send(conn, { id, error: { code: -32000, message: error.message, data: { kind: error.kind } } });
    } finally {
      if (slow) conn.slow--;
    }
  }

  async #call(conn: Conn, method: string, params: any, then: (run: () => void) => void): Promise<unknown> {
    if (conn.sealed && conn.app === undefined && method !== "device.pair" && !(method === "hello" && params.device)) {
      throw new Refusal("unauthorized");
    }
    if (method === "device.pair") {
      const invite = this.#codes.get(params.code);
      this.#codes.delete(params.code);
      if (!invite) throw new Refusal("unauthorized");
      const token = randomBytes(16).toString("hex");
      const device = `d${++this.#ids}`;
      this.devices.set(device, { sha: sha(token), ...invite });
      return { device, token, ...invite };
    }
    if (method === "daemon.prove") {
      if (conn.proved || Buffer.from(params.nonce, "base64url").length !== 32) throw new Refusal("invalid");
      conn.proved = true;
      return { proof: createHmac("sha256", "daemon-token").update(`daepilot-daemon-v1:${new URL(this.url).port}:${params.nonce}`).digest("base64url") };
    }
    if (method === "app.register") return this.#register(conn, params);
    if (method === "hello") return this.#hello(conn, params);
    if (conn.app === undefined) throw new Refusal("unauthorized");
    const app = conn.app;
    if (this.unknown.has(method)) throw new Refusal("unknown_method", `no method ${method}`);
    if (this.canned.has(method)) return this.canned.get(method);
    const need = NEEDS.find(([prefix]) => method.startsWith(prefix))?.[1];
    if (need && !conn.grants.includes(need) && !app.startsWith("ext:")) throw new Refusal("forbidden", `needs ${need}`);

    switch (method) {
      case "daemon.status":
        return { version: VERSION, protocol: 1, pid: 1, startedAt: 0, connections: this.#conns.size, busy: 0, draining: false };
      case "agent.list":
        return { agents: [AGENT] };
      case "task.runReadOnly":
      case "task.run": {
        if (this.draining) throw new Refusal("draining");
        const info: TaskInfo = {
          id: `t${++this.#ids}`,
          label: params.label ?? null,
          agent: params.agent ?? "claude",
          state: "running",
          createdAt: Date.now(),
          endedAt: null,
          text: null,
          data: null,
          error: null,
        };
        this.tasks.set(info.id, { app, info, waiting: new Set() });
        await new Promise(setImmediate);
        return { task: { ...info } };
      }
      case "task.list":
        return { tasks: [...this.tasks.values()].filter((t) => t.app === app).map((t) => t.info).reverse() };
      case "task.get": {
        const task = this.#task(app, params.id);
        if (params.waitMs && task.info.state === "running") await until(task.waiting, params.waitMs);
        return { task: task.info };
      }
      case "task.cancel": {
        const task = this.#task(app, params.id);
        if (task.info.state === "running") this.changeTask(params.id, { state: "cancelled", endedAt: Date.now() });
        return { task: task.info };
      }
      case "process.start": {
        if (this.#processOf(app, params.name)?.info.running) throw new Refusal("exists");
        const info: ProcessInfo = {
          name: params.name,
          id: `p${++this.#ids}`,
          pid: 1,
          command: params.command,
          folder: params.folder ?? null,
          terminal: params.terminal ?? null,
          keep: params.keep ?? false,
          startedAt: Date.now(),
          running: true,
          exitCode: null,
          end: null,
          treeGone: null,
          attached: 1,
          kept: params.terminal ? [[0, 0]] : [[0, 0], [0, 0]],
        };
        const written = info.kept.map(() => Buffer.alloc(0));
        this.processes.push({ app, info, written, attached: new Set([conn]), input: [] });
        return { process: structuredClone(info) };
      }
      case "process.list":
        return { processes: this.processes.filter((p) => p.app === app).map((p) => p.info) };
    }
    if (method.startsWith("process.")) {
      const p = this.#processOf(app, params.name);
      if (!p || (params.id ?? p.info.id) !== p.info.id) throw new Refusal("not_found");
      switch (method) {
        case "process.open":
          p.attached.add(conn);
          then(() => {
            p.info.kept.forEach((_, stream) => this.#sendOutput(conn, p, stream, params.from?.[stream] ?? 0));
            if (!p.info.running) {
              const { name, id, exitCode, end } = p.info;
              this.#send(conn, { method: "process.exit", params: { name, id, code: exitCode, end } });
            }
          });
          return { process: structuredClone(p.info) };
        case "process.get":
          return { process: p.info };
        case "process.detach":
          p.attached.delete(conn);
          return {};
        case "process.write":
          p.input.push(Buffer.from(params.b64, "base64"));
          return {};
        case "process.resize":
          p.info.terminal = { cols: params.cols, rows: params.rows };
          return {};
        case "process.closeInput":
          return {};
        case "process.kill":
          then(() => this.exit(params.name, 1));
          return {};
        case "process.forget":
          this.processes = this.processes.filter((other) => other !== p);
          return {};
      }
    }
    if (method === "approval.ask") {
      const approval: Approval = { canAlways: false, context: null, ...params, id: `a${++this.#ids}`, task: null, answeredBy: "app", askedAt: 0 };
      this.#approvals.set(approval.id, { app, approval, waiting: new Set() });
      this.event(app, "approval.requested", { approval });
      return { approval };
    }
    if (method === "approval.list") {
      return { approvals: [...this.#approvals.values()].filter((a) => a.app === app && !a.choice).map((a) => a.approval) };
    }
    if (method.startsWith("approval.")) {
      const a = this.#approvals.get(params.id);
      if (!a || a.app !== app) throw new Refusal("not_found");
      if (method === "approval.wait") {
        if (!a.choice) await until(a.waiting, params.waitMs);
        return { choice: a.choice ?? null };
      }
      if (a.choice) throw new Refusal("not_found");
      a.choice = method === "approval.withdraw" ? "withdrawn" : params.choice;
      this.event(app, "approval.resolved", { id: params.id, choice: a.choice });
      for (const wake of [...a.waiting]) wake();
      return {};
    }
    throw new Refusal("unknown_method", method);
  }

  #register(asker: Conn, { daemonToken, app, grants }: any): object {
    if (daemonToken !== "daemon-token") throw new Refusal("unauthorized");
    this.asked.push({ app, grants });
    if (this.consent === "no") throw new Refusal("consent_denied", "the user said no");
    if (this.consent === "never") return new Promise(() => {});
    const token = randomBytes(16).toString("hex");
    this.apps.set(app, { sha: sha(token), grants });
    for (const conn of this.#conns) if (conn.app === app && conn !== asker) conn.ws.terminate();
    return { token, grants };
  }

  #hello(conn: Conn, { protocol, app, extension, device, token }: any): object {
    if (protocol !== 1) throw new Refusal("unsupported");
    if (extension) {
      if (token !== this.extensionToken) throw new Refusal("unauthorized");
      conn.app = `ext:${extension}`;
    } else if (device) {
      const known = this.devices.get(device);
      if (!known || known.sha !== sha(token)) throw new Refusal("unauthorized");
      Object.assign(conn, { app: known.app, device, grants: known.grants });
    } else {
      const known = this.apps.get(app);
      if (!known || known.sha !== sha(token)) throw new Refusal("unauthorized");
      conn.app = app;
      conn.grants = known.grants;
    }
    return { protocol: 1, version: VERSION, app: conn.app!, grants: conn.grants, ...(device && { urls: this.urls }) };
  }

  #task(app: string, id: string) {
    const task = this.tasks.get(id);
    if (!task || task.app !== app) throw new Refusal("not_found");
    return task;
  }

  #processOf(app: string, name: string): FakeProcess | undefined {
    return this.processes.findLast((p) => p.app === app && p.info.name === name);
  }
}

function until(waiting: Set<() => void>, ms: number): Promise<void> {
  return new Promise((done) => {
    const wake = () => {
      clearTimeout(timer);
      waiting.delete(wake);
      done();
    };
    const timer = setTimeout(wake, ms);
    timer.unref();
    waiting.add(wake);
  });
}

/** Waits for a condition; the test runner's own timeout is the limit. */
export async function waitFor(condition: () => unknown): Promise<void> {
  while (!condition()) await new Promise((done) => setTimeout(done, 5));
}
