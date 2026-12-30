// The page for the phone: node serve.ts [--lan] [--port 8080]
// With --lan it is plain HTTP: somebody in the same network could change the page on its way, and so get what is typed
// into it and the pairing. Only for trying it out at home; a real page comes over https.
import { readFile } from "node:fs/promises";
import { createServer } from "node:http";
import { networkInterfaces } from "node:os";
import { fileURLToPath } from "node:url";
import { parseArgs } from "node:util";
import { build } from "esbuild";

const { values } = parseArgs({ options: { lan: { type: "boolean" }, port: { type: "string", default: "8080" } } });

const file = (name: string) => fileURLToPath(new URL(name, import.meta.url));
const script = async () => {
  const { outputFiles } = await build({ entryPoints: [file("page.ts")], bundle: true, format: "esm", write: false });
  return outputFiles[0]!.text;
};
const files: Record<string, [type: string, read: () => Promise<string>]> = {
  "/": ["text/html", () => readFile(file("index.html"), "utf8")],
  "/page.css": ["text/css", () => readFile(file("page.css"), "utf8")],
  "/page.js": ["text/javascript", script],
};

const server = createServer(async ({ url }, answer) => {
  const [type, read] = files[url!.split("?")[0]!] ?? [];
  if (!read) return answer.writeHead(404).end();
  try {
    const text = await read();
    answer.writeHead(200, {
      "content-type": `${type}; charset=utf-8`,
      "content-security-policy": "default-src 'self'; img-src data:; connect-src ws: wss:",
      "cache-control": "no-store",
    });
    answer.end(text);
  } catch (error) {
    console.error(error);
    answer.writeHead(500).end();
  }
});
server.listen(Number(values.port), values.lan ? "0.0.0.0" : "127.0.0.1", () => {
  const addresses = Object.values(networkInterfaces()).flatMap((all) => all ?? []);
  const outside = addresses.filter((a) => a.family === "IPv4" && !a.internal).map((a) => a.address);
  const { port } = server.address() as { port: number };
  for (const host of ["127.0.0.1", ...(values.lan ? outside : [])]) console.log(`http://${host}:${port}/`);
  if (values.lan) console.log("Plain HTTP: somebody in this network could change the page on its way. Use it at home, to try it out.");
});
