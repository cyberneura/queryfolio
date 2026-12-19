import { test } from "node:test";
import assert from "node:assert/strict";
import {
  databaseLabel,
  formatElapsed,
  parseHistorySearch,
  ranOnOtherDatabase,
} from "../src/lib/historyView.ts";

test("parseHistorySearch takes db:<name> out of the SQL text", () => {
  assert.deepEqual(parseHistorySearch("select users"), { text: "select users", db: null });
  assert.deepEqual(parseHistorySearch("db:app_staging"), { text: "", db: "app_staging" });
  assert.deepEqual(parseHistorySearch("select db:app users"), { text: "select users", db: "app" });
  assert.deepEqual(parseHistorySearch("  DB:App  "), { text: "", db: "App" });
});

test("parseHistorySearch reads quoted names and the last db: wins", () => {
  assert.deepEqual(parseHistorySearch('db:"Sales Data" from'), { text: "from", db: "Sales Data" });
  assert.deepEqual(parseHistorySearch('db:"a""b"'), { text: "", db: 'a"b' });
  assert.deepEqual(parseHistorySearch('db:"open'), { text: "", db: "open" });
  assert.deepEqual(parseHistorySearch("db:one db:two"), { text: "", db: "two" });
});

test("parseHistorySearch keeps the SQL text's own spacing", () => {
  assert.deepEqual(parseHistorySearch("SELECT 'a  b'"), { text: "SELECT 'a  b'", db: null });
  assert.deepEqual(parseHistorySearch("  where  x  "), { text: "where  x", db: null });
  assert.deepEqual(parseHistorySearch("SELECT 'a  b'  db:app  from"), { text: "SELECT 'a  b' from", db: "app" });
});

test("parseHistorySearch ignores an empty db: and db: inside a word", () => {
  assert.deepEqual(parseHistorySearch("db: users"), { text: "users", db: null });
  assert.deepEqual(parseHistorySearch('db:""'), { text: "", db: null });
  assert.deepEqual(parseHistorySearch("xdb:1"), { text: "xdb:1", db: null });
});

test("formatElapsed shows ms below a second and seconds with one decimal above", () => {
  assert.equal(formatElapsed(0), "0 ms");
  assert.equal(formatElapsed(12.4), "12 ms");
  assert.equal(formatElapsed(999), "999 ms");
  assert.equal(formatElapsed(1000), "1.0 s");
  assert.equal(formatElapsed(1849), "1.8 s");
  assert.equal(formatElapsed(65_432), "65.4 s");
  assert.equal(formatElapsed(-1), "");
  assert.equal(formatElapsed(Number.NaN), "");
});

test("ranOnOtherDatabase only flags rows with a different recorded database", () => {
  assert.equal(ranOnOtherDatabase("app", "app"), false);
  assert.equal(ranOnOtherDatabase("app", "app_staging"), true);
  assert.equal(ranOnOtherDatabase("App", "app"), true);
  assert.equal(ranOnOtherDatabase(null, "app"), false);
  assert.equal(ranOnOtherDatabase("", "app"), false);
  assert.equal(ranOnOtherDatabase("app", null), false);
  assert.equal(ranOnOtherDatabase("app", ""), false);
});

test("databaseLabel shows the file name of a SQLite / DuckDB path", () => {
  assert.equal(databaseLabel("/Users/me/data/app.sqlite", "sqlite"), "app.sqlite");
  assert.equal(databaseLabel("/Users/me/data/app.sqlite", "sqlite3"), "app.sqlite");
  assert.equal(databaseLabel("C:\\data\\x.duckdb", "duckdb"), "x.duckdb");
  assert.equal(databaseLabel("/tmp/", "duckdb"), "/tmp/");
  assert.equal(databaseLabel("app", "sqlite"), "app");
});

test("databaseLabel keeps other engines' names as they are", () => {
  assert.equal(databaseLabel("team/sales", "postgres"), "team/sales");
  assert.equal(databaseLabel("app", "mysql"), "app");
  assert.equal(databaseLabel("a/b", undefined), "a/b");
});
