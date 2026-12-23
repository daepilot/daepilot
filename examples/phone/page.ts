import {
  connectDevice,
  DaepilotError,
  pair,
  type AgentInfo,
  type Answer,
  type Approval,
  type Device,
  type Pairing,
  type TaskInfo,
} from "@daepilot/sdk/device";

/** Good enough for a test page. Any script of this origin can read it: a real app keeps the token somewhere better. */
const STORED = "daepilot-pairing";
/** A question that just appeared under the finger isn't answered by a tap meant for what was there. */
const SETTLE_MS = 600;
/** A task that hasn't begun by then most likely waits for a person. */
const BEGIN_MS = 1000;

const $ = <T extends HTMLElement = HTMLElement>(id: string) => document.getElementById(id) as T;
const say = (error: unknown) => (error instanceof DaepilotError ? error.message : String(error));

function make(tag: string, className: string, text = ""): HTMLElement {
  const element = document.createElement(tag);
  element.className = className;
  element.textContent = text;
  return element;
}

let device: Device | undefined;

// --- pairing ---

const pairForm = $<HTMLFormElement>("pair");
const link = $<HTMLTextAreaElement>("link");
const deviceName = $<HTMLInputElement>("name");
deviceName.value = /iPhone|iPad|Android|Windows|Mac|Linux/.exec(navigator.userAgent)?.[0] ?? "Browser";

function showPairing(why = ""): void {
  void device?.close();
  device = undefined;
  $("app").hidden = true;
  pairForm.hidden = false;
  $("state").textContent = "Not paired";
  $("pair-error").textContent = why;
}

pairForm.onsubmit = async (event) => {
  event.preventDefault();
  const button = pairForm.querySelector("button")!;
  button.disabled = true;
  $("pair-error").textContent = "";
  try {
    const pairing = await pair(link.value, { name: deviceName.value });
    localStorage.setItem(STORED, JSON.stringify(pairing));
    link.value = "";
    showApp(pairing);
  } catch (error) {
    const used = error instanceof DaepilotError && error.kind === "unauthorized";
    $("pair-error").textContent = used ? "This link was used already, or is too old." : say(error);
  } finally {
    button.disabled = false;
  }
};

// --- connection ---

function showApp(pairing: Pairing): void {
  pairForm.hidden = true;
  $("app").hidden = false;
  $("state").textContent = "Connecting";
  $("approval-list").replaceChildren();
  $("task-list").replaceChildren();
  $("answer").textContent = "";

  const mine = (device = connectDevice(pairing));
  // The computer has other addresses now: without them this page may not find it the next time.
  mine.onPairing((changed) => {
    if (mine === device) localStorage.setItem(STORED, JSON.stringify(changed));
  });
  mine.onState((state, why) => {
    if (mine !== device) return;
    if (state === "connected") {
      $("state").textContent = "Connected";
      void showAgents(mine);
      void showTasks(mine);
      void showApprovals(mine);
    } else if (state === "connecting") {
      $("state").textContent = why ? `Connecting: ${why.message}` : "Connecting";
    } else if (why?.kind === "unauthorized") {
      localStorage.removeItem(STORED);
      showPairing("The computer no longer knows this device. Pair it again.");
    } else {
      $("state").textContent = `Not connected: ${why?.message}`;
    }
  });
  mine.approvals.onRequested((approval) => addApproval(mine, approval));
  mine.approvals.onResolved((id, choice) => settle(id, choice));
}

const resume = () => document.visibilityState === "visible" && device?.resume();
document.addEventListener("visibilitychange", resume);
window.addEventListener("online", resume);

$("forget").onclick = () => {
  localStorage.removeItem(STORED);
  showPairing();
};

// --- approvals ---

const SAID = { allow: "Allowed", always: "Always allowed", deny: "Denied", withdrawn: "No longer asked" };
const rowOf = (id: string) => [...$("approval-list").children].find((row) => (row as HTMLElement).dataset.id === id);

async function showApprovals(from: Device): Promise<void> {
  const waiting = await from.approvals.list().catch(() => []);
  if (from !== device) return;
  $("approval-list").replaceChildren();
  $("approvals").hidden = true;
  for (const approval of waiting) addApproval(from, approval);
}

function addApproval(from: Device, { id, tool, input, canAlways, answeredBy }: Approval): void {
  if (rowOf(id)) return;
  const row = make("li", "");
  row.dataset.id = id;
  const buttons = make("div", "buttons");
  const button = (text: string, choice: Answer) => {
    const one = make("button", "", text) as HTMLButtonElement;
    one.type = "button";
    one.disabled = true;
    setTimeout(() => (one.disabled = false), SETTLE_MS);
    one.onclick = async () => {
      try {
        await from.approvals.answer(id, choice);
        settle(id, choice);
      } catch (error) {
        // Answered at the computer just before: `onResolved` tells how.
        if (error instanceof DaepilotError && error.kind === "not_found") return;
        buttons.replaceChildren(make("p", "error", say(error)));
      }
    };
    buttons.append(one);
  };
  if (answeredBy === "dialog") {
    // The app has no `process` grant, so nobody answers it here.
    buttons.append(make("p", "quiet", "Waiting for an answer at the computer"));
  } else {
    button("Allow", "allow");
    if (canAlways) button("Always", "always");
    button("Deny", "deny");
  }
  row.append(make("div", "", tool));
  // Field by field, with real line breaks: what is agreed to has to be readable.
  const fields: [string, unknown][] = typeof input === "object" && input ? Object.entries(input) : [["", input]];
  for (const [name, value] of fields) {
    const shown = typeof value === "string" ? value : JSON.stringify(value, null, 2);
    row.append(make("div", "quiet", name), make("pre", "", shown));
  }
  row.append(buttons);
  $("approval-list").append(row);
  $("approvals").hidden = false;
}

/** The row stays as high as it is, so that the next one's buttons don't move under the finger. */
function settle(id: string, choice: keyof typeof SAID): void {
  rowOf(id)?.querySelector(".buttons")?.replaceChildren(make("p", "quiet", SAID[choice]));
}

// --- agents ---

const agentList = $<HTMLSelectElement>("agent");
const folderField = $<HTMLInputElement>("folder");
let agents: AgentInfo[] = [];

/** The chosen one, and how far it can be held to a task like this. */
function chosen() {
  const agent = agents.find(({ id }) => id === agentList.value);
  return agent && { id: agent.id, ...(folderField.value.trim() ? agent.folder : agent.answers) };
}

async function showAgents(from: Device): Promise<void> {
  const all = await from.agents().catch(() => undefined);
  if (from !== device || !all) return;
  agents = all.filter(({ installed }) => installed);
  const before = agentList.value;
  agentList.replaceChildren(new Option("Automatic", ""), ...agents.map(({ id, name }) => new Option(name, id)));
  agentList.value = agents.some(({ id }) => id === before) ? before : "";
  showNote();
}

const showNote = () => ($("agent-note").textContent = chosen()?.why ?? "");
agentList.onchange = folderField.oninput = showNote;

// --- tasks ---

const runForm = $<HTMLFormElement>("run");
const stop = $<HTMLButtonElement>("stop");

runForm.onsubmit = async (event) => {
  event.preventDefault();
  if (!device) return;
  const from = device;
  const run = runForm.querySelector("button")!;
  const answer = $("answer");
  const folder = folderField.value.trim();
  const agent = chosen();
  run.disabled = true;
  for (const row of [...$("approval-list").children]) if (!row.querySelector("button")) row.remove();
  $("approvals").hidden = !$("approval-list").children.length;
  answer.textContent = $("run-error").textContent = "";
  const loose = agent?.hold === "loose";
  // The daemon asks the user once whether the app may use such an agent. It doesn't tell this page that it does.
  const waiting = setTimeout(() => {
    if (loose && from === device && from.state === "connected") answer.textContent = "Waiting for an answer at the computer";
  }, BEGIN_MS);
  try {
    const run = from.run($<HTMLTextAreaElement>("prompt").value, { agent: agent?.id, folder: folder || undefined, loose });
    const task = await run.finally(() => {
      clearTimeout(waiting);
      answer.textContent = "";
    });
    stop.disabled = false;
    stop.onclick = () => void task.cancel();
    void showTasks(from);
    task.onText((text) => (answer.textContent = text));
    answer.textContent = await task.result();
  } catch (error) {
    const stopped = error instanceof DaepilotError && error.kind === "cancelled";
    if (from === device && !stopped) $("run-error").textContent = say(error);
  } finally {
    run.disabled = false;
    stop.disabled = true;
    void showTasks(from);
  }
};

/** Running tasks somebody here waits for already, to show their end. */
const followed = new Set<string>();

async function showTasks(from: Device): Promise<void> {
  const tasks = await from.tasks().catch(() => undefined);
  if (from !== device || !tasks) return;
  const list = $("task-list");
  const open = new Set([...list.querySelectorAll("details[open]")].map((d) => (d as HTMLElement).dataset.id));
  $("no-tasks").hidden = tasks.length > 0;
  list.replaceChildren(...tasks.map((task) => taskRow(task, open.has(task.id))));
  for (const { id, state } of tasks) {
    if ((state !== "running" && state !== "queued") || followed.has(id)) continue;
    followed.add(id);
    const ended = () => {
      followed.delete(id);
      if (from === device && from.state !== "ended") void showTasks(from);
    };
    const task = from.task(id);
    task.onText((text) => {
      const row = list.querySelector<HTMLElement>(`[data-id="${id}"]`);
      if (from === device && row) fill(row, text, "running");
    });
    task.result().then(ended, ended);
  }
}

function taskRow({ id, state, createdAt, text, error }: TaskInfo, open: boolean): HTMLElement {
  const details = make("details", "") as HTMLDetailsElement;
  details.dataset.id = id;
  details.open = open;
  const summary = make("summary", "");
  const at = new Date(createdAt);
  const today = at.toDateString() === new Date().toDateString();
  const time = at.toLocaleString("en-GB", today ? { hour: "2-digit", minute: "2-digit" } : { day: "numeric", month: "short" });
  summary.append(make("span", "quiet", time), make("span", "first"), make("span", "quiet", state));
  details.append(summary, make("div", "text"));
  fill(details, error?.message ?? text ?? "", state);
  const row = make("li", "");
  row.append(details);
  return row;
}

function fill(row: HTMLElement, text: string, state: TaskInfo["state"]): void {
  const none = !text.trim();
  row.classList.toggle("none", none);
  const running = state === "running" || state === "queued";
  const shown = none ? (running ? "No text yet" : "No text") : text.trim();
  row.querySelector(".first")!.textContent = shown.split("\n")[0]!;
  row.querySelector(".text")!.textContent = shown;
}

// --- start ---

function start(): void {
  const invited = location.hash.slice(1);
  const stored = localStorage.getItem(STORED);
  if (invited) {
    // Out of the address bar and the history. It is only filled in: a link from a stranger must not pair by itself.
    history.replaceState(null, "", location.pathname);
    link.value = invited;
    showPairing();
  } else if (stored) {
    showApp(JSON.parse(stored));
  } else {
    showPairing();
  }
}

// A link opened while the page is already there.
window.addEventListener("hashchange", start);
start();
