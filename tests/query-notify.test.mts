import { test } from "node:test";
import assert from "node:assert/strict";
import { batchRunReport, MIN_REPORTED_MS, singleRunReport } from "../src/lib/queryNotify.ts";
import type { QueryResult } from "../src/lib/api.ts";

const result = (over: Partial<QueryResult> = {}): QueryResult => ({
  columns: ["id"],
  rows: [[1], [2]],
  row_count: 2,
  affected_rows: null,
  truncated: false,
  applied_limit: null,
  elapsed_ms: 1500,
  switched_schema: null,
  ...over,
});

test("short runs are not reported at all", () => {
  assert.equal(singleRunReport("c", MIN_REPORTED_MS - 1, result(), null, false), null);
  assert.equal(batchRunReport("c", 10, ["ok"], false), null);
});

test("a single run reports the outcome and the rows, never the SQL or values", () => {
  const report = singleRunReport("prod", 21_000.4, result({ row_count: 12345 }), null, false);
  assert.deepEqual(report, {
    connection: "prod",
    outcome: "succeeded",
    rows: 12345,
    elapsedMs: 21_000,
    statements: null,
  });
  // Only these keys reach the backend
  assert.deepEqual(Object.keys(report!).sort(), ["connection", "elapsedMs", "outcome", "rows", "statements"]);
  // Affected rows for a statement that returns none
  assert.equal(singleRunReport("prod", 21_000, result({ affected_rows: 7, row_count: 0 }), null, false)?.rows, 7);
  assert.deepEqual(singleRunReport("prod", 21_000, null, "boom", false), {
    connection: "prod",
    outcome: "failed",
    rows: null,
    elapsedMs: 21_000,
    statements: null,
  });
  assert.equal(singleRunReport("prod", 21_000, null, null, true)?.outcome, "cancelled");
});

test("a batch is failed on any error or an early stop, cancelled on a cancel, otherwise succeeded", () => {
  assert.equal(batchRunReport("c", 30_000, ["ok", "ok"], false)?.outcome, "succeeded");
  assert.equal(batchRunReport("c", 30_000, ["ok", "error", "not run"], false)?.outcome, "failed");
  assert.equal(batchRunReport("c", 30_000, ["ok", "cancelled", "not run"], false)?.outcome, "cancelled");
  assert.equal(batchRunReport("c", 30_000, ["ok", "not run"], true)?.outcome, "failed");
  assert.equal(batchRunReport("c", 30_000, ["ok", "ok", "ok"], false)?.statements, 3);
  // Cancelled between two statements: no "cancelled" status, but the user cancelled
  assert.equal(batchRunReport("c", 30_000, ["ok", "not run"], false, true)?.outcome, "cancelled");
});
