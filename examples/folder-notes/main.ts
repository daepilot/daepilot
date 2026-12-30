// node main.ts path/to/folder
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { connect } from "@daepilot/sdk";

const unfinished = "folder-notes.task";
const folder = process.argv[2] ?? ".";

const daepilot = await connect({ app: "folder-notes", name: "Folder Notes", grants: ["run", "folder"] });
try {
  const task = existsSync(unfinished)
    ? daepilot.task(readFileSync(unfinished, "utf8"))
    : await daepilot.run("Look at the files here and write short notes on what each one is for.", { folder });
  writeFileSync(unfinished, task.id);
  console.error(`Waiting for task ${task.id}. Stop this and run it again: it goes on.`);

  // The whole text again: it has used a tool, and starts its answer over.
  task.onText((text, added) => process.stdout.write(text === added ? `\n${added}` : added));
  await task.result();
  process.stdout.write("\n");
} finally {
  // Stopped with Ctrl+C, this doesn't run and the file stays for the next time.
  rmSync(unfinished, { force: true });
  await daepilot.close();
}
