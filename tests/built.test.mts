// builtLine (src/lib/built.ts): the second line of the About dialog. Dates are made from local
// values (`new Date(2026, 11, 3, 10, 20)`) so that the expectations do not depend on the machine's
// time zone (CI is UTC).
import { test } from "node:test";
import assert from "node:assert/strict";
import { builtLine, zoneName } from "../src/lib/built.ts";

test("formats the local date and time to the minute with the zone in parentheses", () => {
  assert.equal(builtLine(new Date(2026, 11, 3, 10, 20, 59), "JST"), "(2026-12-03 10:20 JST)");
});

test("pads single-digit months, days, hours and minutes", () => {
  assert.equal(builtLine(new Date(2026, 0, 5, 7, 3), "PDT"), "(2026-01-05 07:03 PDT)");
});

test("keeps a numeric abbreviation as the OS gives it", () => {
  assert.equal(builtLine(new Date(2026, 11, 3, 0, 0), "+04"), "(2026-12-03 00:00 +04)");
});

test("falls back to the WebView's name when the OS has none", () => {
  assert.equal(builtLine(new Date(2026, 11, 3, 23, 59), null, () => "GMT+9"), "(2026-12-03 23:59 GMT+9)");
  assert.equal(builtLine(new Date(2026, 11, 3, 23, 59), "", () => "GMT+9"), "(2026-12-03 23:59 GMT+9)");
});

test("leaves the zone out rather than a trailing space when nothing names it", () => {
  assert.equal(builtLine(new Date(2026, 11, 3, 10, 20), null, () => ""), "(2026-12-03 10:20)");
});

test("the WebView names the zone", () => {
  // Which name depends on the machine and its language
  const name = zoneName(new Date(2026, 11, 3, 10, 20));
  assert.ok(name !== "", name);
});
