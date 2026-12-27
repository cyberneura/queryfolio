import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import {
  countPendingChanges,
  pendingChangesLabel,
} from "../src/lib/pendingChanges.ts";

// Windows checkouts may have CRLF line endings
const store = readFileSync(
  new URL("../src/lib/stores/app.svelte.ts", import.meta.url),
  "utf8",
).replace(/\r\n/g, "\n");
const bodyOf = (declaration: string): string => {
  const start = store.indexOf(`const ${declaration} = `);
  assert.notEqual(start, -1, declaration);
  return store.slice(start, store.indexOf("\n};", start));
};

// CYBERNEURA-DEV-1657: pending changes of the result grid are not dropped silently

test("every kind of change counts, the open cell once", () => {
  const none = { edits: undefined, deleted: 0, added: 0, typing: null };
  assert.equal(countPendingChanges(none), 0);
  assert.equal(countPendingChanges({ ...none, typing: "0:name" }), 1);
  const edits = new Map([["0:name", {}], ["1:name", {}]]);
  assert.equal(countPendingChanges({ edits, deleted: 3, added: 1, typing: null }), 6);
  // Typing again into an edited cell replaces that edit
  assert.equal(countPendingChanges({ ...none, edits, typing: "0:name" }), 2);
  assert.equal(countPendingChanges({ ...none, edits, typing: "2:name" }), 3);
});

test("the label is singular for one change", () => {
  assert.equal(pendingChangesLabel(1), "1 pending change");
  assert.equal(pendingChangesLabel(2), "2 pending changes");
});

test("a tab with pending changes is neither reused nor discarded for the next query", () => {
  const body = bodyOf("prepareTargetTab");
  assert.match(body, /!current\.running &&\n\s+pendingChangesOf\(current\.id\) === 0/);
  assert.match(body, /!t\.running &&\n\s+pendingChangesOf\(t\.id\) === 0/);
});

test("closing and re-running ask first, the re-fetch after Submit does not", () => {
  const close = bodyOf("closeResultTab");
  assert.ok(close.indexOf("confirmDiscardTabChanges") < close.indexOf("resultTabs = "));
  assert.match(close, /confirmDiscardTabChanges/);
  assert.match(bodyOf("rerunTab"), /!afterSubmit && !\(await confirmDiscardTabChanges/);
  assert.match(bodyOf("submitCellEdits"), /await rerunTab\(tabId, true\);/);
});
