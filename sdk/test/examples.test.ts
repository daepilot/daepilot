import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import { once } from "node:events";
import { existsSync, mkdirSync } from "node:fs";
import { join } from "node:path";
import { afterEach, beforeEach, test } from "node:test";
import { fileURLToPath } from "node:url";
import { FakeDaemon, waitFor } from "./fake-daemon.ts";

let daemon: FakeDaemon;
beforeEach(async () => void (daemon = await FakeDaemon.create()));
afterEach(() => daemon.remove());

function run(example: string, ...args: string[]) {
  const cwd = join(daemon.home, "cwd");
  mkdirSync(cwd, { recursive: true });
  const main = fileURLToPath(new URL(`../../examples/${example}/main.ts`, import.meta.url));
  const useSrc = new URL("./use-src.mjs", import.meta.url).href;
  const child = spawn(process.execPath, ["--import", useSrc, main, ...args], { cwd, stdio: ["ignore", "pipe", "pipe"] });
  const program = { child, out: "", err: "", ended: once(child, "close"), unfinished: join(cwd, `${example}.task`) };
  child.stdout.on("data", (data) => (program.out += data));
  child.stderr.on("data", (data) => (program.err += data));
  return program;
}

const asked = (method: string) => daemon.seen.filter((s) => s.method === method);

test("word-quiz: stopped and run again, it picks up its task", async () => {
  const first = run("word-quiz", "apple", "brave");
  await waitFor(() => /Waiting/.test(first.out));
  first.child.kill();
  await first.ended;
  assert.ok(existsSync(first.unfinished));
  assert.match(asked("task.run")[0]!.params.prompt, /apple, brave/);
  const [id] = daemon.tasks.keys();
  daemon.finishTask(id!, { data: { questions: [{ question: "A fruit?", answer: "apple" }] } });

  const second = run("word-quiz");
  assert.equal((await second.ended)[0], 0, second.err);
  assert.match(second.out, /A fruit\?\n {2}apple/);
  assert.equal(asked("task.run").length, 1);
  assert.ok(!existsSync(second.unfinished));
});

test("folder-notes: writes the text as it comes", async () => {
  const notes = run("folder-notes", "some-folder");
  await waitFor(() => /Waiting/.test(notes.err));
  assert.equal(asked("task.run")[0]!.params.folder, join(daemon.home, "cwd", "some-folder"));
  const [id] = daemon.tasks.keys();
  daemon.writeText(id!, 0, "main.ts: ");
  await waitFor(() => notes.out === "main.ts: ");
  daemon.finishTask(id!, { text: "main.ts: the program" });
  assert.equal((await notes.ended)[0], 0, notes.err);
  assert.equal(notes.out, "main.ts: the program\n");
});

test("a failed task isn't picked up again", async () => {
  const quiz = run("word-quiz");
  await waitFor(() => /Waiting/.test(quiz.out));
  const [id] = daemon.tasks.keys();
  daemon.changeTask(id!, { state: "failed", error: { kind: "agent_login", message: "log in first" } });
  assert.equal((await quiz.ended)[0], 1);
  assert.match(quiz.err, /log in first/);
  assert.ok(!existsSync(quiz.unfinished));
});
