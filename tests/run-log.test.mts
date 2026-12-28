import { test } from "node:test";
import assert from "node:assert/strict";
import { formatRunLogBlock, planRunLogWrite, runLogErrorBody } from "../src/lib/runLog.ts";

const SQL = "SELECT * FROM missing;";
const TIME = "2026-12-28 12:59:52";

/// Write an error block below SQL in doc, the way the editor applies it
const writeError = (doc: string, error: string, output: string | null = null): string => {
  const from = doc.indexOf(SQL);
  const write = planRunLogWrite(
    doc,
    { sql: SQL, from, to: from + SQL.length, logLabel: "x", allowDangerous: false },
    (label) => formatRunLogBlock(label, TIME, runLogErrorBody(error, output)),
  );
  if (typeof write === "string") throw new Error(write);
  return doc.slice(0, write.from) + write.insert + doc.slice(write.to);
};

test("an error is written below the statement and the next statement stays", () => {
  assert.equal(
    writeError(`-- 📝 Step 1\n${SQL}\n\nSELECT 2;\n`, "Database error: no such table"),
    `-- 📝 Step 1\n${SQL}\n\n/* 🗒️ Step 1 ${TIME}\n(error)\nDatabase error: no such table\n*/\n\nSELECT 2;\n`,
  );
});

test("an error replaces the previous result, and the same error again changes nothing", () => {
  const before = `-- 📝 Step 1\n${SQL}\n\n/* 🗒️ Step 1 2026-01-01 00:00:00\nid\n1\n*/\n\nSELECT 2;\n`;
  const once = writeError(before, "boom");
  assert.ok(!once.includes("\nid\n1\n"));
  assert.equal(once.match(/🗒/gu)?.length, 1);
  assert.equal(writeError(once, "boom"), once);
});

test("comment delimiters in the message cannot end or nest the block", () => {
  const doc = writeError(`-- 📝 a\n${SQL}\n`, "near '*/ DROP TABLE t; /*'");
  const block = doc.slice(doc.indexOf("/*"));
  assert.equal(block.indexOf("*/"), block.trimEnd().length - 2);
  assert.equal(block.lastIndexOf("/*"), 0);
});

test("the body names the output file that was not written", () => {
  assert.equal(
    runLogErrorBody("boom\r\nline 2\n", "orders.tsv"),
    "(error)\nboom\nline 2\n(orders.tsv was not written)",
  );
});

test("a long message is cut without leaving half of a surrogate pair", () => {
  const body = runLogErrorBody(`${"a".repeat(9_999)}📝${"b".repeat(100)}`, null);
  assert.equal(body, `(error)\n${"a".repeat(9_999)}…`);
});

test("a failed output file is not reported as a failed statement", () => {
  const lines = runLogErrorBody("disk full", "ids.tsv", true).split("\n");
  assert.equal(lines[0], "(output error)");
  assert.ok(lines.includes("disk full"));
  assert.equal(lines.at(-1), "(ids.tsv was not written)");
});
