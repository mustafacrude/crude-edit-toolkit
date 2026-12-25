import assert from "node:assert/strict";
import { test } from "node:test";
import { isImageLink, skippedNotice, videoCount, type UpdatesFound } from "../src/lib/tauri.ts";
import { hasUpdate, withoutUntrunc, withoutYtDlp } from "../src/lib/update-status.ts";

test("counts read naturally", () => {
  assert.equal(videoCount(1, false), "1 video");
  assert.equal(videoCount(1, true), "1+ videos");
  assert.equal(videoCount(43, false, "track"), "43 tracks");
  assert.equal(videoCount(null, true), "Videos");
});

test("tells picture links from video pages", () => {
  for (const link of [
    "https://example.com/a/photo.JPG?w=100",
    "https://www.google.com/imgres?imgurl=https%3A%2F%2Fx.y%2Fz",
    "https://encrypted-tbn0.gstatic.com/images?q=tbn:abc",
  ])
    assert.equal(isImageLink(link), true, link);
  for (const link of ["https://youtu.be/abc", "https://example.com/?file=a.png", "not a link"])
    assert.equal(isImageLink(link), false, link);
});

test("says when files were left out", () => {
  assert.equal(skippedNotice(100, 0), null);
  assert.match(skippedNotice(100, 200) ?? "", /first 100 of 300/);
});

const status = (available: boolean) => ({
  tool: "x",
  current: "1",
  latest: "2",
  available,
  downloaded: true,
  released: null,
});
const found = (ytDlp: boolean, untrunc: boolean): UpdatesFound => ({
  app: null,
  ytDlp: status(ytDlp),
  untrunc: status(untrunc),
});

test("nothing is left once the only update is installed", () => {
  assert.equal(withoutYtDlp(found(true, false)), null);
  assert.equal(withoutUntrunc(found(false, true)), null);
  assert.equal(hasUpdate(withoutYtDlp(found(true, true))), true);
  assert.equal(hasUpdate(withoutUntrunc(found(true, true))), true);
  assert.equal(withoutYtDlp(null), null);
});
