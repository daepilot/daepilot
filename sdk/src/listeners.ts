/** Runs an app's callback. What it throws is the app's own uncaught error and stops nothing here. */
export function callback(run: () => void): void {
  try {
    run();
  } catch (error) {
    queueMicrotask(() => {
      throw error;
    });
  }
}

/** Callbacks of the app. */
export class Listeners<A extends unknown[]> {
  #all = new Set<{ run: (...args: A) => void }>();

  get size(): number {
    return this.#all.size;
  }

  /** Returns how to stop listening. */
  add(run: (...args: A) => void): () => void {
    const entry = { run };
    this.#all.add(entry);
    return () => void this.#all.delete(entry);
  }

  emit(...args: A): void {
    for (const { run } of [...this.#all]) callback(() => run(...args));
  }
}

/** For calls an app may leave unawaited: a failure then is not an unhandled rejection. */
export function quiet<T>(promise: Promise<T>): Promise<T> {
  promise.catch(() => {});
  return promise;
}
