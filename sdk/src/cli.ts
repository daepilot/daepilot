#!/usr/bin/env node
/** `npx daepilot …`: the commands of the daemon's program, wherever that is. */

import { spawn, spawnSync } from "node:child_process";
import { environment, findBinary, packaged } from "./daemon.ts";

const args = process.argv.slice(2);
const brought = environment().DAEPILOT_BIN ? undefined : packaged();

// These leave a daemon running, or have it start later. It has to be the installed program, for all apps: npx deletes
// what it brought when it likes. The others only look, and install nothing.
if (brought && ["open", "daemon", "autostart"].includes(args[0] ?? "") && !(args[0] === "daemon" && args[1] !== "start")) {
  // Can't it be replaced now, what is there does.
  spawnSync(brought, ["install"], { env: environment(), stdio: ["ignore", "ignore", "inherit"], windowsHide: true });
}

function program(): string | undefined {
  try {
    return findBinary();
  } catch {
    return brought;
  }
}

const found = program();
if (found) {
  const child = spawn(found, args, { env: environment(), stdio: "inherit" });
  // Ctrl+C in a terminal goes to both: this one waits for how the other ends.
  process.on("SIGINT", () => {});
  process.on("SIGTERM", () => void child.kill());
  child.on("error", (error) => {
    console.error(`${found}: ${error.message}`);
    process.exitCode = 1;
  });
  child.on("exit", (code) => (process.exitCode = code ?? 1));
} else {
  console.error(`there is no daepilot for ${process.platform}-${process.arch}`);
  process.exitCode = 1;
}
