// node main.ts apple brave cloud
import { existsSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { connect } from "@daepilot/sdk";

interface Quiz {
  questions: { question: string; answer: string }[];
}

const text = { type: "string" };
const question = {
  type: "object",
  properties: { question: text, answer: text },
  required: ["question", "answer"],
  additionalProperties: false,
};
const schema = {
  type: "object",
  properties: { questions: { type: "array", items: question } },
  required: ["questions"],
  additionalProperties: false,
};

const unfinished = "word-quiz.task";
const words = process.argv.slice(2).join(", ") || "apple, brave, cloud";

const daepilot = await connect({ app: "word-quiz", name: "Word Quiz" });
try {
  const task = existsSync(unfinished)
    ? daepilot.task<Quiz>(readFileSync(unfinished, "utf8"), { schema })
    : await daepilot.run<Quiz>(`Make one quiz question for each of these words: ${words}`, { schema });
  writeFileSync(unfinished, task.id);
  console.log(`Waiting for task ${task.id}. Stop this and run it again: it goes on.`);

  const quiz = await task.result();
  for (const { question, answer } of quiz.questions) console.log(`${question}\n  ${answer}`);
} finally {
  // Stopped with Ctrl+C, this doesn't run and the file stays for the next time.
  rmSync(unfinished, { force: true });
  await daepilot.close();
}
