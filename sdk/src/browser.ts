/** What a page gets in place of `index.ts`, which needs Node: the same names, and one sentence that helps. */

import { DaepilotError } from "./error.ts";

export { DaepilotError, hasKind } from "./error.ts";
export { VERSION } from "./version.ts";

async function no(): Promise<never> {
  const how = "call it in your server, or in the main process of Electron, or pair the page and use @daepilot/sdk/device";
  throw new DaepilotError("unsupported", `@daepilot/sdk doesn't work in a browser: ${how}`);
}

export { no as connect, no as extension };
