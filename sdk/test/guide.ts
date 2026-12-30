/** The code in docs/guide.md, and what is around it when it is checked and run. */

import { readFileSync } from "node:fs";

const guide = readFileSync(new URL("../../docs/guide.md", import.meta.url), "utf8").replaceAll("\r\n", "\n");

const ALL = `["run", "folder", "process", "extension", "remote"]`;
const CONNECTED = `
import { connect } from "@daepilot/sdk";
const daepilot = await connect({ app: "my-app", name: "My App", grants: ${ALL} });
`;
const SHOW = "const show = (...what: unknown[]) => console.log(JSON.stringify(what));\n";
const CLOSE = "\nawait daepilot.close();\n";

/** What the text says about a part, or leaves to the app, before and after it. */
const AROUND: Record<string, [before: string, after: string]> = {
  stream: [CONNECTED + SHOW, `console.log(answer);${CLOSE}`],
  schema: [CONNECTED, CLOSE],
  continue: [CONNECTED, CLOSE],
  choose: [CONNECTED + SHOW, CLOSE],
  waiting: [
    CONNECTED + SHOW,
    `daepilot.approvals.onRequested(({ id }) => daepilot.approvals.answer(id, "allow"));
    const task = await daepilot.run("Write", { folder: "." });
    console.log(await task.result());${CLOSE}`,
  ],
  "read-only": [CONNECTED, CLOSE],
  errors: [
    CONNECTED,
    `for (const kind of ["agent_login", "agent_limit", "agent_failed"]) {
      const task = await daepilot.run(kind);
      console.log(explain(await task.result().catch((error) => error)));
    }${CLOSE}`,
  ],
  many: [CONNECTED + SHOW, CLOSE],
  process: [CONNECTED, CLOSE],
  terminal: [`${CONNECTED}const screen = process.stdout;\n`, CLOSE],
  install: [CONNECTED, CLOSE],
  develop: [CONNECTED, CLOSE],
  dashboard: [CONNECTED, CLOSE],
  invite: [`${CONNECTED}${SHOW}const showQrCode = show;\n`, CLOSE],
  phone: [
    `const link = process.env.LINK!;
    const load = async (): Promise<string | undefined> => undefined;
    const save = async (_: string) => {};
    ${SHOW}`,
    "await task.result();\nawait device.close();\n",
  ],
  electron: ["", "declare function explain(error: unknown): string | undefined;\n"],
};

export interface Block {
  language: string;
  name: string;
  code: string;
}

export const blocks: Block[] = [...guide.matchAll(/^```(\w+)(?: ([\w-]+)( part)?)?\n(.*?)^```$/gms)].map((match) => {
  const [, language, name, part, text] = match as unknown as [string, string, string?, string?, string?];
  if (!name && language !== "sh") throw new Error(`docs/guide.md: a block of ${language} without a name:\n${text}`);
  const [before, after] = AROUND[name ?? ""] ?? ["", ""];
  if (part && !before) throw new Error(`docs/guide.md: ${name} is a part, of what?`);
  return { language: language!, name: name ?? "", code: before + text + after };
});

export function code(name: string): string {
  const found = blocks.filter((block) => block.name === name);
  if (found.length !== 1) throw new Error(`docs/guide.md: ${found.length} blocks are called ${name}`);
  return found[0]!.code;
}
