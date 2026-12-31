import assert from "node:assert/strict";
import { test } from "node:test";
import {
  asRefusal,
  count,
  driveEnding,
  isDriveLink,
  toFetch,
  type DrivePreview,
} from "../src/lib/drive.ts";

test("Drive links go to the Drive screen, and only those", () => {
  for (const link of [
    "https://drive.google.com/drive/folders/1AbCdEfGhIjK?usp=sharing",
    " https://drive.google.com/open?id=1AbCdEfGhIjK ",
    "https://drive.google.com/file/d/1AbCdEfGhIjK/view",
  ])
    assert.equal(isDriveLink(link), true, link);
  for (const link of [
    "https://youtu.be/abc",
    "https://evil.example/drive.google.com/drive/folders/1AbCdEfGhIjK",
    "https://drive.google.com.evil.example/drive/folders/1AbCdEfGhIjK",
    "not a link",
    "",
  ])
    assert.equal(isDriveLink(link), false, link);
});

const preview = (over: Partial<DrivePreview>): DrivePreview => ({
  scan: "s",
  name: "Shoot",
  dir: "D:\\Shoot",
  public: true,
  files: 10,
  bytes: 1000,
  missing: 6,
  missingBytes: 600,
  done: 2,
  differs: 2,
  differsBytes: 300,
  differing: [],
  skipped: 0,
  skips: [],
  renamed: 0,
  renames: [],
  room: 700,
  ...over,
});

test("only counts files that differ when they're to be replaced", () => {
  assert.deepEqual(toFetch(preview({}), false), { files: 6, bytes: 600, fits: true });
  assert.deepEqual(toFetch(preview({}), true), { files: 8, bytes: 900, fits: false });
});

test("a full drive blocks the download, an unknown one doesn't", () => {
  assert.equal(toFetch(preview({ room: 599 }), false).fits, false);
  assert.equal(toFetch(preview({ room: 600 }), false).fits, true);
  assert.equal(toFetch(preview({ room: null }), true).fits, true);
});

test("says how it ended and what to do next", () => {
  const view = { phase: "finished", failed: 0, downloaded: 5, files: 5 } as const;
  assert.deepEqual(driveEnding("done", view), { heading: "Done", tone: "ok", again: null });
  assert.equal(driveEnding("done", { ...view, files: 0 }).heading, "Everything was already here");
  assert.deepEqual(driveEnding("failed", { ...view, failed: 1 }), {
    heading: "1 file couldn't be downloaded",
    tone: "error",
    again: "Retry failed",
  });
  assert.equal(driveEnding("failed", { ...view, phase: "stopped", failed: 3 }).again, "Resume");
  assert.equal(driveEnding("cancelled", view).again, "Resume");
  // After the app was closed there's no detail left, only the job.
  assert.equal(driveEnding("interrupted", null).again, "Resume");
});

test("reads refusals from the backend and anything else that goes wrong", () => {
  assert.deepEqual(asRefusal({ kind: "needsSignIn", message: "Sign in." }), {
    kind: "needsSignIn",
    message: "Sign in.",
  });
  assert.deepEqual(asRefusal("broken"), { kind: "other", message: "broken" });
});

test("counts read naturally", () => {
  assert.equal(count(1, "file"), "1 file");
  assert.equal(count(1200, "file"), "1,200 files");
});
