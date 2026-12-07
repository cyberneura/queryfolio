import { test } from "node:test";
import assert from "node:assert/strict";
import { liveElapsedSecs } from "../src/lib/processElapsed.ts";

const fetchedAt = 1_000_000;

test("adds the whole seconds passed since the fetch", () => {
  assert.equal(liveElapsedSecs(5, fetchedAt, fetchedAt), 5);
  assert.equal(liveElapsedSecs(5, fetchedAt, fetchedAt + 999), 5);
  assert.equal(liveElapsedSecs(5, fetchedAt, fetchedAt + 1000), 6);
  assert.equal(liveElapsedSecs(5, fetchedAt, fetchedAt + 2500), 7);
});

test("keeps a missing time missing", () => {
  assert.equal(liveElapsedSecs(null, fetchedAt, fetchedAt + 5000), null);
});

test("uses the fetched value as is without a fetch time", () => {
  assert.equal(liveElapsedSecs(12, null, fetchedAt), 12);
});

test("does not count down when the clock moves backwards", () => {
  assert.equal(liveElapsedSecs(5, fetchedAt, fetchedAt - 3000), 5);
});
