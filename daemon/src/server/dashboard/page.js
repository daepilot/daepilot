// What comes from the daemon holds names that apps chose: it is only ever put in as text.

const WORDS = {
  en: {
    running: (version, since) => `${version}, running since ${since}`,
    stopsWhenIdle: "stops when idle",
    now: { none: "Nothing is running", running: (n) => `${n} running`, queued: (n) => `${n} waiting` },
    usage: "Usage",
    apps: "Apps",
    remote: "Remote access",
    recent: "Recent",
    noUsage: "No tasks",
    noApps: "No apps",
    noRecent: "No tasks",
    periods: ["24 hours", "7 days", "30 days"],
    tasks: (n) => (n === 1 ? "1 task" : `${n} tasks`),
    programs: (n) => (n === 1 ? "1 program running" : `${n} programs running`),
    connected: "connected",
    seen: (when) => `last seen ${when}`,
    never: "never connected",
    off: "Off",
    on: (ways) => `On: ${ways.join(", ")}`,
    lan: "local network",
    relay: (url, up) => `relay ${url}${up ? "" : " (not reached)"}`,
    states: { queued: "waiting", running: "running", done: "done", failed: "failed", cancelled: "stopped" },
    errors: {
      agent_missing: "agent not installed",
      agent_login: "agent not logged in",
      agent_limit: "agent's limit reached",
      agent_failed: "agent failed",
      bad_answer: "answer didn't fit",
      interrupted: "interrupted",
      consent_denied: "not allowed",
    },
    grants: {
      run: "tasks",
      folder: "folders",
      process: "any program",
      extension: "extensions",
      remote: "devices",
    },
    failures: (n) => `${n} failed`,
    stop: "Stop",
    stopDaemon: "Stop daepilot",
    remove: "Remove",
    turnOff: "Turn off",
    sure: "Sure?",
    failed: "That didn't work. Try again",
    units: ["h", "min", "s"],
    ended: "Not connected",
    again: "daepilot isn't running, or this page is too old. Open it again from your app or with: npx daepilot open",
  },
  ko: {
    running: (version, since) => `${version}, ${since}부터 실행 중`,
    stopsWhenIdle: "하던 일이 끝나면 꺼짐",
    now: { none: "도는 작업 없음", running: (n) => `${n}개 실행 중`, queued: (n) => `${n}개 기다림` },
    usage: "사용량",
    apps: "앱",
    remote: "원격 접속",
    recent: "최근 작업",
    noUsage: "작업 없음",
    noApps: "앱 없음",
    noRecent: "작업 없음",
    periods: ["24시간", "7일", "30일"],
    tasks: (n) => `작업 ${n}개`,
    programs: (n) => `프로그램 ${n}개 실행 중`,
    connected: "연결됨",
    seen: (when) => `마지막 접속 ${when}`,
    never: "접속한 적 없음",
    off: "꺼짐",
    on: (ways) => `켜짐: ${ways.join(", ")}`,
    lan: "내부 네트워크",
    relay: (url, up) => `릴레이 ${url}${up ? "" : " (연결 안 됨)"}`,
    states: { queued: "기다림", running: "실행 중", done: "끝남", failed: "실패", cancelled: "멈춤" },
    errors: {
      agent_missing: "에이전트가 없음",
      agent_login: "에이전트 로그인 필요",
      agent_limit: "에이전트 한도 초과",
      agent_failed: "에이전트 오류",
      bad_answer: "답 형식이 틀림",
      interrupted: "중단됨",
      consent_denied: "허락 안 함",
    },
    grants: {
      run: "작업",
      folder: "폴더",
      process: "모든 프로그램",
      extension: "확장",
      remote: "기기",
    },
    failures: (n) => `실패 ${n}개`,
    stop: "멈추기",
    stopDaemon: "daepilot 끄기",
    remove: "제거",
    turnOff: "끄기",
    sure: "정말요?",
    failed: "안 됐어요. 다시 눌러 보세요",
    units: ["시간", "분", "초"],
    ended: "연결 안 됨",
    again: "daepilot이 꺼졌거나 오래된 화면이에요. 쓰던 앱에서 다시 열거나 이렇게 여세요: npx daepilot open",
  },
};

const korean = navigator.language.split("-")[0] === "ko";
const words = korean ? WORDS.ko : WORDS.en;
document.documentElement.lang = korean ? "ko" : "en";

const HOURS = [24, 7 * 24, 30 * 24];
const LOOK_MS = 2_000;
const HIDDEN_MS = 60_000;
const SURE_MS = 4_000;
const RECENT_MAX = 20;
/** The color of a state: page.css and parts.css. */
const LOOKS = { running: "ok", queued: "caution" };
/** More failures than this are told once, above the list: red everywhere says nothing. */
const RED_MAX = 3;
/** Looks in a row that fail before the page gives up: a daemon that starts again has another address. */
const FAILS_MAX = 3;

const $ = (id) => document.getElementById(id);
let state;
let period = 1;
/** The button that waits for a second press. */
let sure;
let busy = false;
let timer;

function el(tag, className, ...inside) {
  const e = document.createElement(tag);
  if (className) e.className = className;
  e.append(...inside.filter((i) => i !== undefined && i !== ""));
  return e;
}

/** Ends something, on the second press. `gone`: what can't be had back. */
function button(key, label, method, params, look = "", gone = false) {
  const asks = sure === key;
  const b = el("button", `btn ${asks && gone ? "danger" : look}`, asks ? words.sure : label);
  b.type = "button";
  b.dataset.key = key;
  b.disabled = busy;
  b.onclick = async () => {
    if (sure !== key) {
      sure = key;
      $("error").textContent = "";
      show();
      setTimeout(() => {
        if (sure !== key) return;
        sure = undefined;
        show();
      }, SURE_MS);
      return;
    }
    sure = undefined;
    busy = true;
    show();
    try {
      await ask(method, params);
      $("error").textContent = "";
      if (method === "daemon.stop") return end();
    } catch (e) {
      if (e.over) return end();
      // what is gone already is what was wanted
      $("error").textContent = e.kind === "not_found" ? "" : words.failed;
    } finally {
      busy = false;
      show();
    }
    look();
  };
  return b;
}

const note = (...inside) => el("div", "note", ...inside);
const tag = (text, look = "") => el("span", `tag ${look}`, text);
const name = (text, ...tags) => el("div", "name", el("span", "", text), ...tags);

function row(what, when, ...more) {
  return el("li", "row", el("div", "main", ...what), when === undefined ? undefined : el("div", "note num", when), ...more);
}

function list(id, rows, none) {
  $(id).replaceChildren(...(rows.length || !none ? rows : [el("li", "row", note(none))]));
}

function long(ms) {
  const s = Math.max(0, Math.round(ms / 1000));
  const parts = [Math.floor(s / 3600), Math.floor(s / 60) % 60, s % 60];
  const first = parts.findIndex((n) => n > 0);
  if (first < 0) return `0 ${words.units[2]}`.replace(korean ? " " : "", "");
  const space = korean ? "" : " ";
  const said = parts.map((n, i) => `${n}${space}${words.units[i]}`);
  return said
    .slice(first, first + 2)
    .filter((_, i) => parts[first + i] > 0)
    .join(" ");
}

function at(ms) {
  const day = new Date(ms).toDateString() === new Date().toDateString() ? {} : { month: "short", day: "numeric" };
  return new Intl.DateTimeFormat(document.documentElement.lang, { ...day, hour: "numeric", minute: "2-digit" }).format(ms);
}

function show() {
  if (!state) return;
  const focus = document.activeElement?.dataset?.key;
  const { daemon, apps, tasks, usage, devices, remote } = state;
  const now = Date.now();

  const running = words.running(daemon.version, at(daemon.startedAt));
  $("daemon").textContent = daemon.draining ? `${running}, ${words.stopsWhenIdle}` : running;
  $("stop").replaceChildren(button("daemon", words.stopDaemon, "daemon.stop", {}));

  const open = tasks.filter((t) => !t.endedAt).reverse();
  const stateOf = (t) => (t.state === "queued" ? "queued" : "running");
  const title = el("p", "");
  for (const how of ["running", "queued"]) {
    const n = open.filter((t) => stateOf(t) === how).length;
    if (n) title.append(el("span", LOOKS[how], words.now[how](n)));
  }
  if (!open.length) title.append(words.now.none);
  // said aloud when it changes only
  if ($("now-title").textContent !== title.textContent) $("now-title").replaceChildren(...title.childNodes);
  list(
    "now",
    open.map((t) =>
      row(
        [name(t.name, tag(words.states[stateOf(t)], LOOKS[stateOf(t)])), note(t.agent)],
        t.startedAt ? long(now - t.startedAt) : undefined,
        button(`task ${t.id}`, words.stop, "task.stop", { id: t.id }),
      ),
    ),
  );

  $("periods").replaceChildren(
    ...words.periods.map((name, i) => {
      const b = el("button", "", name);
      b.type = "button";
      b.dataset.key = `period ${i}`;
      b.setAttribute("aria-pressed", String(i === period));
      b.onclick = () => {
        period = i;
        show();
      };
      return b;
    }),
  );
  const used = new Map();
  for (const u of usage) {
    if (u.at <= now - HOURS[period] * 3_600_000) continue;
    const app = used.get(u.app) ?? { name: u.name, tasks: 0, ms: 0, agents: new Set() };
    app.tasks += u.tasks;
    app.ms += u.ms;
    app.agents.add(u.agent);
    used.set(u.app, app);
  }
  const most = Math.max(1, ...[...used.values()].map((u) => u.ms));
  list(
    "usage",
    [...used.values()]
      .sort((a, b) => b.ms - a.ms || b.tasks - a.tasks)
      .map((u) => {
        const bar = el("i");
        bar.style.width = `${(u.ms / most) * 100}%`;
        const what = [name(u.name), note([...u.agents].join(", "))];
        return row(what, `${words.tasks(u.tasks)}, ${long(u.ms)}`, el("div", "bar", bar));
      }),
    words.noUsage,
  );

  const on = (it) => (it.connected ? tag(words.connected, "ok") : undefined);
  list(
    "apps",
    apps.map((a) => {
      const can = a.grants.map((g) => words.grants[g] ?? g).join(", ");
      const programs = a.programs ? tag(words.programs(a.programs)) : undefined;
      const remove = button(`app ${a.app}`, words.remove, "app.remove", { app: a.app }, "plain", true);
      return row([name(a.name, on(a), programs), note(can), note(a.exe)], undefined, remove);
    }),
    words.noApps,
  );

  const ways = ["Tailscale"];
  if (remote.lan) ways.push(words.lan);
  if (remote.relay) ways.push(words.relay(remote.relay.url, remote.relay.connected));
  const off = remote.enabled ? button("remote", words.turnOff, "remote.disable", {}, "plain") : undefined;
  list("remote", [
    row([name(remote.enabled ? words.on(ways) : words.off)], undefined, off),
    ...devices.map((d) => {
      const app = apps.find((a) => a.app === d.app)?.name ?? d.app;
      const seen = d.connected ? "" : `, ${d.seenAt ? words.seen(at(d.seenAt)) : words.never}`;
      const remove = button(`device ${d.id}`, words.remove, "device.remove", { id: d.id }, "plain", true);
      return row([name(d.name, on(d)), note(app + seen)], undefined, remove);
    }),
  ]);

  const recent = tasks.filter((t) => t.endedAt).slice(0, RECENT_MAX);
  const failed = recent.filter((t) => t.state === "failed").length;
  const many = failed > RED_MAX;
  $("failed").replaceChildren(...(many ? [tag(words.failures(failed), "warn")] : []));
  list(
    "recent",
    recent.map((t) => {
      const how = words.states[t.state] + (words.errors[t.error] ? `, ${words.errors[t.error]}` : "");
      const ended = t.state === "done" ? undefined : tag(how, t.state === "failed" && !many ? "warn" : "");
      const ran = t.startedAt ? `, ${long(t.endedAt - t.startedAt)}` : "";
      return row([name(t.name, ended), note(t.agent + ran)], at(t.createdAt));
    }),
    words.noRecent,
  );

  $("main").hidden = false;
  if (focus) document.querySelector(`[data-key="${CSS.escape(focus)}"]`)?.focus();
}

async function send(method, body, token) {
  const headers = token ? { authorization: `Bearer ${token}` } : {};
  const r = await fetch(`/api/${method}`, { method: "POST", headers, body: JSON.stringify(body) });
  const answer = await r.json();
  if (r.ok) return answer;
  throw Object.assign(new Error(answer.message ?? ""), { kind: answer.kind, over: r.status === 401 });
}

const ask = (method, params = {}) => send(method, params, sessionStorage.token);

function end() {
  clearTimeout(timer);
  timer = null;
  state = undefined;
  $("main").hidden = true;
  $("stop").replaceChildren();
  $("error").textContent = "";
  $("now").replaceChildren();
  $("now-title").textContent = words.ended;
  $("daemon").textContent = words.again;
}

let fails = 0;
let looking = false;
async function look() {
  if (looking || timer === null) return;
  looking = true;
  clearTimeout(timer);
  try {
    const got = await ask("overview");
    fails = 0;
    if (timer === null) return;
    state = got;
    show();
  } catch (e) {
    if (e.over || ++fails >= FAILS_MAX) return end();
  } finally {
    looking = false;
  }
  if (timer !== null) timer = setTimeout(look, document.hidden ? HIDDEN_MS : LOOK_MS);
}

for (const part of ["usage", "apps", "remote", "recent"]) $(`${part}-title`).textContent = words[part];

const key = location.hash.slice(1);
if (key) {
  history.replaceState(null, "", "/");
  try {
    sessionStorage.token = (await send("enter", { key })).token;
  } catch {
    sessionStorage.removeItem("token");
  }
}
if (sessionStorage.token) {
  document.addEventListener("visibilitychange", () => document.hidden || look());
  await look();
} else {
  end();
}
// Opened again in this tab: another key.
addEventListener("hashchange", () => location.reload());
