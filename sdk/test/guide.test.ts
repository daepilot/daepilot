import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";
import { fileURLToPath } from "node:url";
import ts from "typescript";
import { blocks } from "./guide.ts";

const here = fileURLToPath(new URL(".", import.meta.url)).replaceAll("\\", "/");

/** As much of Electron as the guide uses. */
const ELECTRON = `declare module "electron" {
  export const app: { isPackaged: boolean };
  export const ipcMain: { handle(channel: string, answer: (event: unknown, ...args: any[]) => unknown): void };
}
declare namespace NodeJS { interface Process { resourcesPath: string } }`;

/** `connect({ program })` comes with the daemon's packages. Until then this block can't be checked. */
const early = !/^ {2}program\?:/m.test(readFileSync(new URL("../src/client.ts", import.meta.url), "utf8"));

test("the code in the guide fits the SDK", (t) => {
  const files = new Map([[`${here}guide-electron.d.ts`, ELECTRON]]);
  for (const { language, name, code } of blocks) {
    if (language !== "ts") continue;
    if (name === "electron" && early) t.diagnostic("not checked: electron, there is no `program` in ConnectOptions yet");
    else files.set(`${here}guide-${name}.ts`, `${code}\nexport {};\n`);
  }
  assert.ok(files.size > 10);

  const { config } = ts.readConfigFile(`${here}../tsconfig.json`, ts.sys.readFile);
  const { options } = ts.parseJsonConfigFileContent(config, ts.sys, `${here}..`);
  const host = ts.createCompilerHost(options);
  const { fileExists, readFile, getSourceFile } = host;
  host.fileExists = (file) => files.has(file) || fileExists(file);
  host.readFile = (file) => files.get(file) ?? readFile(file);
  host.getSourceFile = (file, version, ...rest) =>
    files.has(file) ? ts.createSourceFile(file, files.get(file)!, version) : getSourceFile(file, version, ...rest);
  const program = ts.createProgram([...files.keys()], options, host);
  const wrong = [...files.keys()].flatMap((file) => {
    const source = program.getSourceFile(file);
    return [...program.getSyntacticDiagnostics(source), ...program.getSemanticDiagnostics(source)];
  });
  assert.equal(ts.formatDiagnostics(wrong, { ...host, getCanonicalFileName: (file) => file }), "");
});
