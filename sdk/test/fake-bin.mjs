// Preloaded into node, which then stands in for the `daepilot` binary: `node daemon start`.
import { basename } from "node:path";

if (basename(process.argv[1] ?? "") === "daemon" && process.argv[2] === "start") {
  const answer = await fetch(process.env.FAKE_DAEMON_STARTER);
  if (!answer.ok) process.stderr.write(await answer.text());
  process.exit(answer.ok ? 0 : 1);
}
