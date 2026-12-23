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
