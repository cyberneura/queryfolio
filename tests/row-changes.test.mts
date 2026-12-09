import { test } from "node:test";
import assert from "node:assert/strict";
import {
  addedCellText,
  buildDeleteStatements,
  buildInsertStatements,
  buildPendingStatements,
  duplicateRow,
  editsOutsideDeletedRows,
  isBinaryDisplayValue,
  type AddedRow,
} from "../src/lib/rowChanges.ts";
import type { CellEdit } from "../src/lib/editableResult.ts";

const columns = ["id", "name", "score"];
const rows = [
  [1, "alice", 10],
  [2, "bob's", null],
  [3, "carol", 30],
];

const added = (source: unknown[], inputs: Record<string, string> = {}, id = 1): AddedRow => ({
  id,
  source,
  inputs: new Map(Object.entries(inputs)),
});

test("a deletion names the row by its primary key, per dialect, in row order", () => {
  assert.deepEqual(buildDeleteStatements("mysql", "users", ["id"], columns, rows, [2, 0]), [
    "DELETE FROM `users` WHERE `id` = 1",
    "DELETE FROM `users` WHERE `id` = 3",
  ]);
  assert.deepEqual(
    buildDeleteStatements("postgres", "app.users", ["id", "name"], columns, rows, [1]),
    [`DELETE FROM "app"."users" WHERE "id" = 2 AND "name" = 'bob''s'`],
  );
  // Duplicates and rows that no longer exist are ignored
  assert.deepEqual(buildDeleteStatements("sqlite", "t", ["id"], columns, rows, [0, 0, 9]), [
    `DELETE FROM "t" WHERE "id" = 1`,
  ]);
});

test("a duplicated row leaves the empty primary key out and copies the other values", () => {
  const built = buildInsertStatements(
    "postgres",
    "users",
    ["id"],
    new Set(columns),
    columns,
    [duplicateRow(1, rows[1])],
  );
  assert.deepEqual(built, {
    ok: true,
    statements: [`INSERT INTO "users" ("name", "score") VALUES ('bob''s', NULL)`],
  });
});

test("typed values of a duplicated row use the typed-input rules (the source type is the hint)", () => {
  const built = buildInsertStatements("mysql", "users", ["id"], new Set(columns), columns, [
    added(rows[0], { id: "42", name: "dave", score: "x1" }),
  ]);
  assert.deepEqual(built, {
    ok: true,
    statements: ["INSERT INTO `users` (`id`, `name`, `score`) VALUES (42, 'dave', 'x1')"],
  });
  // A primary key with only spaces is still "left empty"
  const blank = buildInsertStatements("mysql", "users", ["id"], new Set(columns), columns, [
    added(rows[0], { id: "  " }),
  ]);
  assert.deepEqual(blank, {
    ok: true,
    statements: ["INSERT INTO `users` (`name`, `score`) VALUES ('alice', 10)"],
  });
});

test("only real table columns are inserted", () => {
  const built = buildInsertStatements("sqlite", "t", ["id"], new Set(["id", "name"]), columns, [
    added(rows[0]),
  ]);
  assert.deepEqual(built, { ok: true, statements: [`INSERT OR ABORT INTO "t" ("name") VALUES ('alice')`] });
});

test("JSON cells are inserted as JSON text; PostgreSQL arrays and NUL are refused", () => {
  const cols = ["id", "doc"];
  const json = buildInsertStatements("mysql", "t", ["id"], new Set(cols), cols, [
    added([1, { a: 1 }]),
  ]);
  assert.deepEqual(json, { ok: true, statements: ["INSERT INTO `t` (`doc`) VALUES ('{\"a\":1}')"] });

  const arr = buildInsertStatements("postgres", "t", ["id"], new Set(cols), cols, [
    added([1, ["a", "b"]]),
  ]);
  assert.equal(arr.ok, false);
  assert.match(arr.ok ? "" : arr.reason, /"doc"/);
  // A typed value replaces the array, so it can be inserted
  const typed = buildInsertStatements("postgres", "t", ["id"], new Set(cols), cols, [
    added([1, ["a", "b"]], { doc: "{a,b}" }),
  ]);
  assert.deepEqual(typed, { ok: true, statements: [`INSERT INTO "t" ("doc") VALUES ('{a,b}')`] });

  const nul = buildInsertStatements("sqlite", "t", ["id"], new Set(cols), cols, [
    added([1, "a\u0000b"]),
  ]);
  assert.equal(nul.ok, false);
});

test("a duplicated row with nothing to insert is refused", () => {
  const built = buildInsertStatements("sqlite", "t", ["id"], new Set(["id"]), ["id"], [
    added([1]),
  ]);
  assert.equal(built.ok, false);
});

test("the cell text of a duplicated row: typed, copied, primary key empty", () => {
  const row = added([7, null, { k: 1 }], { name: "typed" });
  const cols = ["id", "name", "doc"];
  assert.equal(addedCellText(row, "id", 0, ["id"]), "");
  assert.equal(addedCellText(row, "name", 1, ["id"]), "typed");
  assert.equal(addedCellText(row, "doc", 2, ["id"]), '{"k":1}');
  assert.equal(addedCellText(added([7, null]), cols[1], 1, ["id"]), "");
});

test("a deletion wins over cell edits of the same row", () => {
  const edits: CellEdit[] = [
    { rowIndex: 0, column: "name", original: "alice", input: "x" },
    { rowIndex: 2, column: "name", original: "carol", input: "y" },
  ];
  assert.deepEqual(
    editsOutsideDeletedRows(edits, new Set([0])).map((e) => e.rowIndex),
    [2],
  );
  const built = buildPendingStatements({
    engine: "sqlite",
    table: "users",
    pkColumns: ["id"],
    editableColumns: new Set(["name", "score"]),
    columns,
    rows,
    edits,
    deleted: new Set([0]),
    added: [duplicateRow(1, rows[2])],
  });
  // DELETE → UPDATE → INSERT, and no UPDATE of the deleted row
  assert.deepEqual(built, {
    ok: true,
    statements: [
      `DELETE FROM "users" WHERE "id" = 1`,
      `UPDATE "users" SET "name" = 'y' WHERE "id" = 3`,
      `INSERT OR ABORT INTO "users" ("name", "score") VALUES ('carol', 30)`,
    ],
  });
});

test("a refused duplicated row refuses the whole group", () => {
  const built = buildPendingStatements({
    engine: "postgres",
    table: "t",
    pkColumns: ["id"],
    editableColumns: new Set(["tags"]),
    columns: ["id", "tags"],
    rows: [[1, ["a"]]],
    edits: [],
    deleted: new Set([0]),
    added: [duplicateRow(1, [1, ["a"]])],
  });
  assert.equal(built.ok, false);
});

test("binary values shown as base64 text are not copied into an INSERT", () => {
  assert.equal(isBinaryDisplayValue("base64:AAE="), true);
  assert.equal(isBinaryDisplayValue("plain"), false);
  const cols = ["id", "blob"];
  const built = buildInsertStatements("sqlite", "t", ["id"], new Set(cols), cols, [
    added([1, "base64:AAE="]),
  ]);
  assert.equal(built.ok, false);
  const typed = buildInsertStatements("sqlite", "t", ["id"], new Set(cols), cols, [
    added([1, "base64:AAE="], { blob: "x" }),
  ]);
  assert.deepEqual(typed, { ok: true, statements: [`INSERT OR ABORT INTO "t" ("blob") VALUES ('x')`] });
});

test("MySQL values with a backslash are written the same way whatever NO_BACKSLASH_ESCAPES is", () => {
  const rows2 = [[1, "a\\b"]];
  assert.deepEqual(buildDeleteStatements("mysql", "t", ["id", "name"], ["id", "name"], rows2, [0]), [
    "DELETE FROM `t` WHERE `id` = 1 AND `name` = CONVERT(X'615c62' USING utf8mb4)",
  ]);
});

test("a SQLite BLOB column is not copied into a duplicated row unless typed", () => {
  const cols = ["id", "data"];
  const refused = buildInsertStatements(
    "sqlite",
    "t",
    ["id"],
    new Set(cols),
    cols,
    [added([1, "abc"])],
    new Set(["data"]),
  );
  assert.equal(refused.ok, false);
  const typed = buildInsertStatements(
    "sqlite",
    "t",
    ["id"],
    new Set(cols),
    cols,
    [added([1, "abc"], { data: "xyz" })],
    new Set(["data"]),
  );
  assert.deepEqual(typed, { ok: true, statements: [`INSERT OR ABORT INTO "t" ("data") VALUES ('xyz')`] });
});

test("rows whose primary key is an array or a binary value are not deleted or updated", () => {
  const base = {
    engine: "postgres" as const,
    table: "t",
    pkColumns: ["id"],
    editableColumns: new Set(["name"]),
    columns: ["id", "name"],
    added: [],
  };
  // PostgreSQL enum arrays come as JS arrays: ARRAY['{foo}'] would be written as '{foo}'
  const arrayKey = buildPendingStatements({
    ...base,
    rows: [[["{foo}"], "a"]],
    edits: [],
    deleted: new Set([0]),
  });
  assert.equal(arrayKey.ok, false);
  const arrayKeyEdit = buildPendingStatements({
    ...base,
    rows: [[["foo"], "a"]],
    edits: [{ rowIndex: 0, column: "name", original: "a", input: "b" }],
    deleted: new Set(),
  });
  assert.equal(arrayKeyEdit.ok, false);
  const binaryKey = buildPendingStatements({
    ...base,
    rows: [["abc", "a"]],
    edits: [],
    deleted: new Set([0]),
    binaryColumns: new Set(["id"]),
  });
  assert.equal(binaryKey.ok, false);
  // JSONB: '"123"' and '123' both look like 123 / "123"
  const jsonKey = buildPendingStatements({
    ...base,
    rows: [["123", "a"]],
    edits: [],
    deleted: new Set([0]),
    keyUnsafeColumns: new Set(["id"]),
  });
  assert.equal(jsonKey.ok, false);
  const plain = buildPendingStatements({
    ...base,
    rows: [[1, "a"]],
    edits: [],
    deleted: new Set([0]),
  });
  assert.deepEqual(plain, { ok: true, statements: ['DELETE FROM "t" WHERE "id" = 1'] });
});
