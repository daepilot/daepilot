// Preloaded into the examples: `@daepilot/sdk` is the source here, and what else they need is this package's own.
import { registerHooks } from "node:module";

const src = {
  "@daepilot/sdk": "../src/index.ts",
  "@daepilot/sdk/device": "../src/device.ts",
  "@daepilot/sdk/testing": "../src/testing.ts",
};

registerHooks({
  resolve(name, context, next) {
    if (src[name]) return { url: new URL(src[name], import.meta.url).href, format: "module-typescript", shortCircuit: true };
    return next(name, ["esbuild", "uqr", "zod"].includes(name) ? { ...context, parentURL: import.meta.url } : context);
  },
});
