import assert from "node:assert/strict";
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

test("the code in the guide fits the SDK", () => {
  const files = new Map([[`${here}guide-electron.d.ts`, ELECTRON]]);
  for (const { language, name, code } of blocks) {
    if (language === "ts") files.set(`${here}guide-${name}.ts`, `${code}\nexport {};\n`);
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
