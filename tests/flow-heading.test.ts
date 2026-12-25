import assert from "node:assert/strict";
import { test } from "node:test";
import { flowHeading, type FlowEnd } from "../src/lib/flow-heading.ts";

const heading = (end: Partial<FlowEnd>) =>
  flowHeading({ done: 0, failed: 0, cancelled: 0, results: 0, videos: 0, ...end });

test("says how it ended", () => {
  assert.equal(heading({ done: 1, results: 1, videos: 1 }), "Done");
  assert.equal(heading({ done: 1 }), "Finished");
  assert.equal(heading({ done: 3, results: 3 }), "All 3 done");
  assert.equal(heading({ done: 1, results: 1, videos: 12 }), "All 12 done");
  assert.equal(heading({ failed: 1 }), "That didn't work");
  assert.equal(heading({ failed: 2 }), "2 couldn't be finished");
  assert.equal(heading({ done: 2, results: 2, failed: 1 }), "2 done, 1 couldn't be finished");
});

test("cancelled work isn't called done", () => {
  assert.equal(heading({ cancelled: 1 }), "Cancelled");
  assert.equal(heading({ cancelled: 3 }), "Cancelled");
  assert.equal(heading({ done: 2, results: 2, videos: 2, cancelled: 1 }), "2 done, 1 cancelled");
});
