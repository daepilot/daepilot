#!/usr/bin/env node
// Stands in for Claude Code: speaks as much of its stream-json as the daemon needs, and does what the prompt says.
//   say <text>            the text, word by word
//   wait <file> <text>    the first word, and the rest once the file is there
//   use <tool> <json>     asks to use a tool, and says whether it was allowed
// Told anything else, it does the same again.
import { existsSync } from "node:fs";
import { createInterface } from "node:readline";

const args = process.argv.slice(2);
if (args[0] === "--version") finish("9.8.7 (scripted)");
if (args[0] === "auth") finish('{"loggedIn":true}');

function finish(text) {
  console.log(text);
  process.exit();
}

const put = (message) => process.stdout.write(`${JSON.stringify(message)}\n`);
const stream = (event) => put({ type: "stream_event", event });
const write = (text) => stream({ type: "content_block_delta", delta: { type: "text_delta", text } });
const lines = createInterface({ input: process.stdin })[Symbol.asyncIterator]();
const take = async () => {
  const { value, done } = await lines.next();
  if (done) process.exit();
  return JSON.parse(value);
};

const { request } = await take();
const tools = args[args.indexOf("--tools") + 1].split(",").filter(Boolean);
if (request.jsonSchema) tools.push("StructuredOutput");

let what, rest;
for (;;) {
  [, what, rest] = /^\s*(say|wait|use) (.*)$/s.exec((await take()).message.content) ?? [, what, rest];
  put({ type: "system", subtype: "init", tools, mcp_servers: [], permissionMode: "default" });
  stream({ type: "message_start" });
  let text = rest;
  if (what === "use") {
    const [, name, json] = /^(\w+) (.*)$/s.exec(rest);
    const input = JSON.parse(json);
    write("Let me see. ");
    put({ type: "assistant", message: { content: [{ type: "tool_use", id: "u1", name, input }] } });
    const ask = { subtype: "can_use_tool", tool_name: name, input, tool_use_id: "u1" };
    put({ type: "control_request", request_id: "q1", request: ask });
    const { response } = await take();
    const yes = response.response.behavior === "allow";
    put({ type: "user", message: { content: [{ type: "tool_result", tool_use_id: "u1", is_error: !yes }] } });
    text = yes ? "allowed" : "denied";
    stream({ type: "message_start" });
  }
  let said = 0;
  if (what === "wait") {
    const [, file, all] = /^(\S+) (.*)$/s.exec(rest);
    text = all;
    said = all.indexOf(" ") + 1;
    write(all.slice(0, said));
    while (!existsSync(file)) await new Promise((done) => setTimeout(done, 10));
  }
  for (const word of text.slice(said).match(/\S+\s*/g) ?? []) write(word);
  const structured_output = request.jsonSchema && JSON.parse(text);
  put({ type: "result", subtype: "success", is_error: false, result: text, structured_output });
}
