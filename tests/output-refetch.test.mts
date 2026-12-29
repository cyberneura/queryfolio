import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  isSchemaChangedError,
  SCHEMA_CHANGED_ERROR_MESSAGE,
} from "../src/lib/outputRefetch.ts";

// Windows checkouts may have CRLF line endings
const readSource = (path: string): string =>
  readFileSync(new URL(path, import.meta.url), "utf8").replace(/\r\n/g, "\n");

// CYBERNEURA-DEV-1572: Copy / Export after switching the database do not re-fetch

test("the schema-changed message is the backend's AppError::SchemaChanged", () => {
  const errorRs = readSource("../src-tauri/src/error.rs");
  assert.ok(
    errorRs.includes(`#[error("${SCHEMA_CHANGED_ERROR_MESSAGE}")]\n    SchemaChanged,`),
    "error.rs and outputRefetch.ts must spell the message the same way",
  );
});

test("only the schema-changed refusal falls back to the displayed result", () => {
  assert.equal(isSchemaChangedError(SCHEMA_CHANGED_ERROR_MESSAGE), true);
  assert.equal(isSchemaChangedError("Query cancelled"), false);
  assert.equal(isSchemaChangedError("Database error: relation does not exist"), false);
});

test("the Copy / Export re-fetch passes the result tab's database to the backend", () => {
  const store = readSource("../src/lib/stores/app.svelte.ts");
  const start = store.indexOf("const fetchResultWithoutDefaultLimit");
  const body = store.slice(start, store.indexOf("\n};", start));
  // Taken from the tab before the first await, then used for the re-fetch
  assert.match(body, /const \{ result, connection, sql, schema \} = tab;/);
  assert.match(body, /\{ expectedSchema: schema \}/);
  assert.doesNotMatch(body.slice(body.indexOf("await")), /tab\./);
  assert.match(body, /isSchemaChangedError/);
});

// CYBERNEURA-DEV-1692: Submit must not write to the database being switched to

test("Submit passes the result tab's database and refuses while a switch is in flight", () => {
  const store = readSource("../src/lib/stores/app.svelte.ts");
  const start = store.indexOf("const submitCellEdits");
  const body = store.slice(start, store.indexOf("\n};", start));
  const call = body.indexOf("api.runStatements(");
  assert.match(
    body.slice(0, call),
    /const blocker = batchStartBlocker\(tab\.connection, [^)]*\);\n  if \(blocker\) \{\n    toast\.warning\(blocker\);\n    return false;/,
  );
  assert.match(body.slice(call, body.indexOf(");", body.indexOf("schema,", call))), /schema,/);
  assert.match(body.slice(call), /isSchemaChangedError/);
});
