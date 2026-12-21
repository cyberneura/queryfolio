// CYBERNEURA-DEV-1521: small escapes in the TSV output, the TABLES pane snippets and cell-edit literals
import { test } from "node:test";
import assert from "node:assert/strict";
import { toTsv, toTsvRange } from "../src/lib/export.ts";
import { buildUpdateStatements, literalFromValue } from "../src/lib/editableResult.ts";
import { exactTableName, quoteIdentIfNeeded, snippetTableName } from "../src/lib/tableSnippet.ts";

const result = (columns: string[], rows: unknown[][]) =>
  ({ columns, rows, row_count: rows.length }) as unknown as Parameters<typeof toTsv>[0];

test("TSV turns a lone CR into a space, like CRLF and LF", () => {
  const r = result(["a"], [["x\r=1+1"], ["y\r\nz"], ["p\nq"]]);
  assert.equal(toTsv(r), "a\nx =1+1\ny z\np q");
  assert.ok(!toTsvRange(r, { rowStart: 0, rowEnd: 0, colStart: 0, colEnd: 0 }, true).includes("\r"));
});

test("TABLES pane snippets keep plain names and quote the rest", () => {
  const t = (name: string, schema: string | null = null) => ({ name, schema, qualified_name: schema ? `${schema}.${name}` : name });
  assert.equal(snippetTableName("sqlite", t("users")), "users");
  assert.equal(snippetTableName("sqlite", t("x; DROP TABLE y; --")), '"x; DROP TABLE y; --"');
  assert.equal(snippetTableName("SQLite3", t('a"b')), '"a""b"');
  assert.equal(snippetTableName("mysql", t("order items")), "`order items`");
  assert.equal(snippetTableName("mariadb", t("a`b")), "`a``b`");
  // PostgreSQL: public is not qualified; capitals need quotes (unquoted names fold to lowercase)
  assert.equal(snippetTableName("postgres", t("users", "public")), "users");
  assert.equal(snippetTableName("postgresql", t("Users", "app")), 'app."Users"');
  assert.equal(snippetTableName("postgres", t("t", "my schema")), '"my schema".t');
  // DuckDB: main is not qualified
  assert.equal(snippetTableName("duckdb", t("events", "main")), "events");
  assert.equal(snippetTableName("duckdb", t("e-1", "raw")), 'raw."e-1"');
  // Engines that already handle their names (or are not SQL) keep the backend's value
  assert.equal(snippetTableName("mssql", { name: "a b", schema: "dbo", qualified_name: "[a b]" }), "[a b]");
  assert.equal(snippetTableName("dynamodb", t("my-table")), "my-table");
  assert.equal(snippetTableName(undefined, t("x y")), "x y");
  assert.equal(quoteIdentIfNeeded("postgres", "_ok$1"), "_ok$1");
});

test("PostgreSQL literals with a backslash use E'…' so standard_conforming_strings does not matter", () => {
  assert.equal(literalFromValue("postgres", "plain 'q'"), "'plain ''q'''");
  assert.equal(literalFromValue("postgres", "a\\' OR 1=1 --"), "E'a\\\\'' OR 1=1 --'");
  assert.equal(literalFromValue("sqlite", "a\\b"), "'a\\b'");
  // MySQL: hex, so NO_BACKSLASH_ESCAPES does not change the value (CYBERNEURA-DEV-1478)
  assert.equal(literalFromValue("mysql", "a\\b"), "CONVERT(X'615c62' USING utf8mb4)");
  assert.equal(literalFromValue("mysql", "it's"), "'it''s'");
  const [sql] = buildUpdateStatements(
    "postgres", "t", ["id"], ["id", "name"], [["k\\' OR '1'='1", "x"]],
    [{ rowIndex: 0, column: "name", original: "x", input: "y" }],
  );
  assert.equal(sql, `UPDATE "t" SET "name" = 'y' WHERE "id" = E'k\\\\'' OR ''1''=''1'`);
});

test("snippetTableName quotes reserved words", () => {
  assert.equal(snippetTableName("postgres", { name: "order", schema: "public", qualified_name: "order" }), '"order"');
  assert.equal(snippetTableName("mysql", { name: "select", qualified_name: "select" }), "`select`");
  assert.equal(snippetTableName("postgres", { name: "users", schema: "user", qualified_name: "user.users" }), '"user".users');
});

test("exactTableName quotes every part and keeps the row's schema (CYBERNEURA-DEV-1586)", () => {
  assert.equal(exactTableName("postgres", { name: "User", schema: "public", qualified_name: '"User"' }), '"public"."User"');
  assert.equal(exactTableName("postgres", { name: 'a"b', schema: "s", qualified_name: "" }), '"s"."a""b"');
  assert.equal(exactTableName("mysql", { name: "order-items", qualified_name: "`order-items`" }), "`order-items`");
  assert.equal(exactTableName("sqlite", { name: "顧客", qualified_name: "\"顧客\"" }), '"顧客"');
  assert.equal(exactTableName("duckdb", { name: "events", schema: "main", qualified_name: "events" }), '"main"."events"');
  assert.equal(exactTableName("mssql", { name: "a b", schema: "dbo", qualified_name: "[dbo].[a b]" }), "[dbo].[a b]");
});
