// The app at the computer: node host.ts [--lan] [--relay wss://…] [--page http://…]
// --page: where serve.ts shows the page. The QR code then opens it, else it holds the plain link.
import { parseArgs } from "node:util";
import { connect } from "@daepilot/sdk";
import { renderUnicodeCompact } from "uqr";

const { values } = parseArgs({
  options: { lan: { type: "boolean" }, relay: { type: "string" }, page: { type: "string" } },
});
const { lan, relay, page } = values;

const daepilot = await connect({
  app: "phone-example",
  name: "Phone Example",
  grants: ["run", "folder", "process", "remote"],
});
try {
  // Other apps use it too: without a wish of its own this one takes it as it is.
  let remote = await daepilot.remote.status();
  if (!remote.enabled || lan || relay) {
    console.log("Asking to open daepilot to paired devices…");
    remote = await daepilot.remote.enable({ lan, relay, relayToken: process.env.RELAY_TOKEN });
  }
  if (remote.relay && !remote.relay.connected) console.log(`Not connected to ${remote.relay.url} yet.`);

  const { link, expiresAt } = await daepilot.remote.invite(["run", "folder", "process"]);
  const text = page ? `${page}#${link.split("#")[1]}` : link;
  const lines = renderUnicodeCompact(text, { ecc: "L", border: 2 }).split("\n");
  // The blocks are the light parts: white on black, whatever the terminal's colours are.
  console.log(lines.map((line) => `\x1b[97;40m${line}\x1b[0m`).join("\n"));
  console.log(`\n${text}\n\nPairs one device, until ${new Date(expiresAt).toLocaleTimeString()}. Whoever has it first is paired.`);
} finally {
  await daepilot.close();
}
