import { createHmac, randomBytes, timingSafeEqual } from "node:crypto";
import type { Socket } from "./socket.ts";

/** Fails unless the other end knows the daemon's `key`: another program may have its port since it ended. */
export function proveDaemon(key: string, port: number): (socket: Socket) => Promise<void> {
  return async (socket) => {
    const nonce = randomBytes(32).toString("base64url");
    const { proof } = await socket.request("daemon.prove", { nonce });
    const right = createHmac("sha256", key).update(`daepilot-daemon-v1:${port}:${nonce}`).digest();
    const given = Buffer.from(String(proof), "base64url");
    if (given.length !== right.length || !timingSafeEqual(given, right)) throw new Error("not the daemon");
  };
}
