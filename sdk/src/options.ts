import { DaepilotError } from "./error.ts";

export const invalid = (message: string) => new DaepilotError("invalid", message);

/** Refuses an option that isn't one: in a JavaScript file nothing else does, and it would just be passed over. */
export function check(method: string, options: object, known: Record<string, true>): void {
  const names = Object.keys(known);
  const wrong = Object.keys(options).find((name) => !names.includes(name));
  if (wrong === undefined) return;
  const [near] = names.map((name) => ({ name, far: distance(name, wrong) })).sort((a, b) => a.far - b.far);
  const hint = near!.far <= 2 ? `did you mean "${near!.name}"?` : `there are ${names.join(", ")}`;
  throw invalid(`${method}: there is no option "${wrong}", ${hint}`);
}

/** How many letters are to be added, left out or replaced to make one of the other. */
function distance(a: string, b: string): number {
  let row = Array.from({ length: b.length + 1 }, (_, i) => i);
  for (const letter of a.toLowerCase()) {
    let left = row[0]! + 1;
    row = [left, ...[...b.toLowerCase()].map((other, i) => (left = Math.min(left + 1, row[i + 1]! + 1, row[i]! + Number(other !== letter))))];
  }
  return row.at(-1)!;
}
