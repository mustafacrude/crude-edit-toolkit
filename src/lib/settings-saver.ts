/**
 * Saves changes to a value that lives in the backend, showing each one at once.
 * `show` puts a value on screen; `save` stores it and resolves to what was stored.
 *
 * Saves run one at a time, each on top of what the last one stored, so quick
 * changes don't overwrite each other and a refused one is undone on its own.
 */
export function createSaver<T extends object>(
  show: (value: T) => void,
  save: (value: T) => Promise<T>,
) {
  let stored: T | null = null;
  let waiting: Partial<T>[] = [];
  let last: Promise<unknown> = Promise.resolve();

  /** `initial` is what's stored before the first change. Resolves to an error message, or null. */
  return (initial: () => T, patch: Partial<T>): Promise<string | null> => {
    // Read once, before anything unsaved is shown: `initial` may follow the screen.
    const base = (stored ??= initial());
    const showAll = () => show(Object.assign({}, stored ?? base, ...waiting));
    waiting.push(patch);
    showAll();
    const run = last.then(async () => {
      let error: string | null = null;
      try {
        stored = await save({ ...(stored ?? base), ...patch });
      } catch (e) {
        error = String(e);
      }
      waiting = waiting.filter((p) => p !== patch);
      showAll();
      return error;
    });
    last = run;
    return run;
  };
}
