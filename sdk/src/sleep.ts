import { DaepilotError } from "./error.ts";

export const cancelled = () => new DaepilotError("cancelled", "cancelled by the app");

/** What `work` gives, or the error `cancelled` as soon as the app's `signal` is aborted, after `undo`. */
export async function cancellable<T>(signal: AbortSignal | undefined, work: () => Promise<T>, undo = () => {}): Promise<T> {
  if (!signal) return work();
  if (signal.aborted) throw cancelled();
  let abort!: () => void;
  const aborted = new Promise<never>((_, reject) => {
    abort = () => {
      undo();
      reject(cancelled());
    };
  });
  signal.addEventListener("abort", abort);
  try {
    return await Promise.race([aborted, work()]);
  } finally {
    signal.removeEventListener("abort", abort);
  }
}

/** Fails when `signal` is aborted. */
export function sleep(ms: number, signal: AbortSignal): Promise<void> {
  return new Promise((resolve, reject) => {
    const end = (settle: () => void) => {
      clearTimeout(timer);
      signal.removeEventListener("abort", abort);
      settle();
    };
    const abort = () => end(() => reject(new Error("aborted")));
    const timer = setTimeout(() => end(resolve), ms);
    signal.addEventListener("abort", abort);
    if (signal.aborted) abort();
  });
}
