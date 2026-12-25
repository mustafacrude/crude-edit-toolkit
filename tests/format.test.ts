import assert from "node:assert/strict";
import { test } from "node:test";
import { ago, bytes, clock, fileName, siteName } from "../src/lib/format.ts";

test("clock reads like a player's", () => {
  assert.equal(clock(0), "0:00");
  assert.equal(clock(41), "0:41");
  assert.equal(clock(59.7), "1:00");
  assert.equal(clock(3725), "1:02:05");
  assert.equal(clock(-3), "0:00");
});

test("ago rounds down", () => {
  const now = Date.UTC(2026, 0, 10);
  assert.equal(ago(now - 9_000, now), "just now");
  assert.equal(ago(now + 5_000, now), "just now");
  assert.equal(ago(now - 59_000, now), "59s ago");
  assert.equal(ago(now - 3_599_000, now), "59m ago");
  assert.equal(ago(now - 86_399_000, now), "23h ago");
  assert.doesNotMatch(ago(now - 86_400_000, now), /ago/);
});

test("bytes picks the unit people expect", () => {
  assert.equal(bytes(0), "0 KB");
  assert.equal(bytes(10 * 1024), "10 KB");
  assert.equal(bytes(1.5 * 1024 ** 2), "1.5 MB");
  assert.equal(bytes(15_248_112_640), "14.2 GB");
});

test("bytes moves up a unit instead of rounding to 1024", () => {
  assert.equal(bytes(1024 ** 2 - 1), "1.0 MB");
  assert.equal(bytes(1024 ** 3 - 1), "1.0 GB");
  assert.equal(bytes(99.97 * 1024 ** 2), "100 MB");
});

test("names", () => {
  assert.equal(fileName("D:\\Raw\\日本 clip.mkv"), "日本 clip.mkv");
  assert.equal(fileName("/home/x/a.mp4"), "a.mp4");
  assert.equal(siteName("YoutubeTab"), "YouTube");
  assert.equal(siteName("Vimeo"), "Vimeo");
});
