import { test } from "node:test";
import assert from "node:assert/strict";
import {
  hasDangerousMarkerAbove,
  withDangerousMarker,
  withoutDangerousMarker,
} from "../src/lib/dangerousMarker.ts";

const M = "-- @allow_dangerous_statements";

/// `|` marks the start of the statement range
const marked = (text: string) =>
  hasDangerousMarkerAbove(text.replace("|", ""), text.indexOf("|"));

test("marker directly above the statement", () => {
  assert.equal(marked(`${M}\n|DROP TABLE t;`), true);
  assert.equal(marked(`SELECT 1;\n\n  ${M}  \n-- note\n  |DROP TABLE t;`), true);
  assert.equal(marked(`-- @set a = 1\n${M}\n-- 📝 log\n|DROP TABLE t;`), true);
  // A selection starting with the end of the marker line
  assert.equal(marked(`${M}|\nDROP TABLE t;`), true);
});

test("the marker covers one statement only", () => {
  assert.equal(marked(`${M}\nDROP TABLE a;\n|DROP TABLE b;`), false);
  assert.equal(marked(`${M}\nDROP TABLE a; |DROP TABLE b;`), false);
  assert.equal(marked(`${M}\n\n|DROP TABLE t;`), false);
  assert.equal(marked(`|DROP TABLE t;\n${M}`), false);
});

test("text that is not the marker", () => {
  assert.equal(marked("|DROP TABLE t;"), false);
  assert.equal(marked("\n|DROP TABLE t;"), false);
  assert.equal(marked("--@allow_dangerous_statements\n|DROP TABLE t;"), false);
  assert.equal(marked(`${M}: false\n|DROP TABLE t;`), false);
  assert.equal(marked("-- no @allow_dangerous_statements\n|DROP TABLE t;"), false);
  assert.equal(marked(`/*\n${M}\n*/\n|DROP TABLE t;`), false);
  // Meta commands must stay at the start of the text that is sent
  assert.equal(marked(`${M}\n|\\dt`), false);
});

test("the line put in front of the statement", () => {
  const sql = "DROP TABLE t;";
  assert.equal(withDangerousMarker(sql, false), sql);
  assert.equal(withDangerousMarker(sql, true), `${M}\n${sql}`);
  assert.equal(withDangerousMarker(`\n  ${sql}`, true), `${M}\n${sql}`);
  assert.equal(withoutDangerousMarker(withDangerousMarker(sql, true)), sql);
});
