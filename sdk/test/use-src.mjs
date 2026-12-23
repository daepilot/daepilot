// Preloaded into the examples: `@daepilot/sdk` is the source here, no build needed.
import { registerHooks } from "node:module";

registerHooks({
  resolve: (name, context, next) =>
    name === "@daepilot/sdk"
      ? { url: new URL("../src/index.ts", import.meta.url).href, format: "module-typescript", shortCircuit: true }
      : next(name, context),
});
