import assert from "node:assert/strict";
import { test } from "node:test";
import { createSaver } from "../src/lib/settings-saver.ts";

interface Prefs {
  a: number;
  b: number;
}

/** A backend that answers when told to, and a screen showing one value. */
function setup() {
  let shown: Prefs = { a: 0, b: 0 };
  let stored = shown;
  const waiting: ((ok: boolean) => void)[] = [];
  const save = createSaver<Prefs>(
    (v) => (shown = v),
    (v) =>
      new Promise((resolve, reject) =>
        waiting.push((ok) => (ok ? resolve((stored = v)) : reject("no"))),
      ),
  );
  /** React shows a new value a moment later, so `current` lags within one tick. */
  const lagging = shown;
  const answer = async (ok = true) => {
    await new Promise((r) => setTimeout(r));
    waiting.shift()?.(ok);
    await new Promise((r) => setTimeout(r));
  };
  return { save, lagging, answer, shown: () => shown, stored: () => stored };
}

test("two quick changes are both kept", async () => {
  const s = setup();
  const first = s.save(() => s.lagging, { a: 1 });
  const second = s.save(() => s.lagging, { b: 1 });
  assert.deepEqual(s.shown(), { a: 1, b: 1 });
  await s.answer();
  assert.deepEqual(s.shown(), { a: 1, b: 1 }, "the first answer must not undo the second change");
  await s.answer();
  assert.deepEqual(await Promise.all([first, second]), [null, null]);
  assert.deepEqual(s.stored(), { a: 1, b: 1 });
});

test("a refused change is undone, and only that one", async () => {
  const s = setup();
  const first = s.save(() => s.lagging, { a: 1 });
  const second = s.save(() => s.lagging, { b: 1 });
  await s.answer(false);
  await s.answer(true);
  assert.deepEqual(await Promise.all([first, second]), ["no", null]);
  assert.deepEqual(s.shown(), { a: 0, b: 1 });
  assert.deepEqual(s.stored(), { a: 0, b: 1 });
});

test("a refused first change doesn't stick once the screen has caught up", async () => {
  const s = setup();
  const first = s.save(s.shown, { a: 1 });
  await s.answer(false);
  assert.equal(await first, "no");
  assert.deepEqual(s.shown(), { a: 0, b: 0 });
  const second = s.save(s.shown, { b: 1 });
  await s.answer();
  assert.equal(await second, null);
  assert.deepEqual(s.stored(), { a: 0, b: 1 });
});
