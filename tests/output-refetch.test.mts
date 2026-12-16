import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  isSchemaChangedError,
  SCHEMA_CHANGED_ERROR_MESSAGE,
} from "../src/lib/outputRefetch.ts";

// CYBERNEURA-DEV-1572: Copy / Export after switching the database do not re-fetch

test("the schema-changed message is the backend's AppError::SchemaChanged", () => {
  const errorRs = readFileSync(new URL("../src-tauri/src/error.rs", import.meta.url), "utf8");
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
  const store = readFileSync(new URL("../src/lib/stores/app.svelte.ts", import.meta.url), "utf8");
  const start = store.indexOf("const fetchResultWithoutDefaultLimit");
  const body = store.slice(start, store.indexOf("\n};", start));
  // Taken from the tab before the first await, then used for the re-fetch
  assert.match(body, /const \{ result, connection, sql, schema \} = tab;/);
  assert.match(body, /\{ expectedSchema: schema \}/);
  assert.doesNotMatch(body.slice(body.indexOf("await")), /tab\./);
  assert.match(body, /isSchemaChangedError/);
});
