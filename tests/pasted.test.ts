import assert from "node:assert/strict";
import { test } from "node:test";
import { readPasted } from "../src/lib/pasted.ts";

test("sorts links from paths and ignores the rest", () => {
  const pasted = '  https://youtu.be/abc \r\n"C:\\My clips\\a b.mp4"\n\nsome words\n\\\\nas\\raw\\c.mov';
  assert.deepEqual(readPasted(pasted), {
    urls: ["https://youtu.be/abc"],
    paths: ["C:\\My clips\\a b.mp4", "\\\\nas\\raw\\c.mov"],
  });
  assert.deepEqual(readPasted("see https://youtu.be/abc"), { urls: [], paths: [] });
});

test("the same line twice counts once", () => {
  assert.deepEqual(readPasted("https://a.b/c\nhttps://a.b/c\nD:\\x.mp4\n\"D:\\x.mp4\""), {
    urls: ["https://a.b/c"],
    paths: ["D:\\x.mp4"],
  });
});
