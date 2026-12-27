import { test } from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { rerunQuestion } from "../src/lib/rerunCheck.ts";

// CYBERNEURA-DEV-1658: Re-run asks when the database is not the one the result came from

test("nothing to ask on the same database without pending changes", () => {
  assert.equal(rerunQuestion(0, "shop", "shop"), null);
  assert.equal(rerunQuestion(0, null, null), null);
});

test("a switched database is named on both sides", () => {
  assert.deepEqual(rerunQuestion(0, "shop_dev", "shop_prod"), {
    title: "The database was switched",
    message:
      'This result came from "shop_dev". The connection is now on "shop_prod".',
    okLabel: "Run on shop_prod",
  });
  const selected = rerunQuestion(0, null, "shop_prod");
  assert.match(selected?.message ?? "", /with no database selected\. The connection is now on "shop_prod"/);
  const unselected = rerunQuestion(0, "shop_dev", null);
  assert.match(unselected?.message ?? "", /has no database selected now/);
  assert.equal(unselected?.okLabel, "Run without a Database");
});

test("pending changes are part of the same question", () => {
  assert.deepEqual(rerunQuestion(2, "shop", "shop"), {
    title: "Pending changes",
    message: "2 pending changes will be discarded.",
    okLabel: "Discard and Re-run",
  });
  const both = rerunQuestion(1, "shop_dev", "shop_prod");
  assert.match(both?.message ?? "", /shop_prod"\.\n\n1 pending change will be discarded\.$/);
  assert.equal(both?.okLabel, "Run on shop_prod");
});

test("the run is tied to the database that was agreed to", () => {
  // Windows checkouts may have CRLF line endings
  const store = readFileSync(
    new URL("../src/lib/stores/app.svelte.ts", import.meta.url),
    "utf8",
  ).replace(/\r\n/g, "\n");
  const start = store.indexOf("const rerunTab = ");
  const body = store.slice(start, store.indexOf("\n};", start));
  assert.ok(body.indexOf("rerunQuestion(") < body.indexOf("tab.schema = schema"));
  assert.match(body, /executeBatchInTab\(tab, tab\.batch, \{ expectedSchema: schema \}\)/);
  assert.match(body, /executeTab\(tab, undefined, \{ expectedSchema: schema \}\)/);
});
