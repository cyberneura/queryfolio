import { test } from "node:test";
import assert from "node:assert/strict";
import {
  addedCellText,
  buildDeleteStatements,
  buildInsertStatements,
  buildPendingStatements,
  duplicateRow,
  emptyRow,
  isAddedCellDefault,
  isBooleanType,
  editsOutsideDeletedRows,
  isAddedCellNull,
  isBinaryDisplayValue,
  type AddedRow,
} from "../src/lib/rowChanges.ts";
import {
  buildUpdateStatements,
  extractOriginalTable,
  literalFromInput,
  singleTableSelectTable,
  type CellEdit,
} from "../src/lib/editableResult.ts";

const columns = ["id", "name", "score"];
const rows = [
  [1, "alice", 10],
  [2, "bob's", null],
  [3, "carol", 30],
];

const added = (source: unknown[], inputs: Record<string, string | null> = {}, id = 1): AddedRow => ({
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
      `UPDATE OR ABORT "users" SET "name" = 'y' WHERE "id" = 3`,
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

// CYBERNEURA-DEV-1571: a cell edit must not touch rows other than the edited one
test("SQLite cell edits use UPDATE OR ABORT; MySQL and PostgreSQL use a plain UPDATE", () => {
  const edits: CellEdit[] = [{ rowIndex: 0, column: "name", original: "alice", input: "z" }];
  // A plain UPDATE to the value of another row's `UNIQUE ... ON CONFLICT REPLACE` column
  // would delete that row
  assert.deepEqual(buildUpdateStatements("sqlite", "users", ["id"], columns, rows, edits), [
    `UPDATE OR ABORT "users" SET "name" = 'z' WHERE "id" = 1`,
  ]);
  assert.deepEqual(buildUpdateStatements("mysql", "users", ["id"], columns, rows, edits), [
    "UPDATE `users` SET `name` = 'z' WHERE `id` = 1",
  ]);
  // No UPDATE ONLY on PostgreSQL: it matches no row of a partitioned table. Inheritance
  // children sharing the key are stopped by the backend's affected-row check instead
  assert.deepEqual(buildUpdateStatements("postgres", "users", ["id"], columns, rows, edits), [
    `UPDATE "users" SET "name" = 'z' WHERE "id" = 1`,
  ]);
});

test("a table name ending in $ keeps its spelling instead of falling back to lowercase", () => {
  assert.equal(singleTableSelectTable("SELECT * FROM Users$ WHERE id = 1"), "Users$");
  assert.equal(singleTableSelectTable("SELECT * FROM Users$"), "Users$");
  assert.equal(singleTableSelectTable("SELECT id, name FROM app.Users$ ORDER BY id"), "app.Users$");
  assert.equal(singleTableSelectTable("SELECT * FROM Users WHERE id = 1"), "Users");
});

test("a MySQL executable comment makes the result not editable", () => {
  // MySQL reads `users$` aliased as `Users$`; stripping the comment would name `Users$`
  assert.equal(singleTableSelectTable("SELECT * FROM /*!50000 users$ AS */ Users$"), null);
  assert.equal(singleTableSelectTable("SELECT /*! STRAIGHT_JOIN */ * FROM users"), null);
  // A plain block comment is still only a comment
  assert.equal(singleTableSelectTable("SELECT /* note */ * FROM users"), "users");
});

test("extractOriginalTable returns null when the spelling cannot be found", () => {
  assert.equal(extractOriginalTable("SELECT * FROM Users$ WHERE id = 1", "users$"), "Users$");
  // The name continues past the match: not the same table
  assert.equal(extractOriginalTable("SELECT * FROM Users$x", "users$"), null);
  assert.equal(extractOriginalTable("SELECT * FROM Users_2", "users"), null);
  assert.equal(extractOriginalTable("SELECT * FROM other", "users"), null);
});

// CYBERNEURA-DEV-1659
test("Set to NULL writes the keyword NULL whatever the original type is", () => {
  for (const engine of ["mysql", "postgres", "sqlite"] as const) {
    for (const original of ["text", 10, true, null, { a: 1 }]) {
      assert.equal(literalFromInput(engine, original, null), "NULL");
      assert.equal(literalFromInput(engine, original, ""), "''");
      assert.equal(literalFromInput(engine, original, "NULL"), "'NULL'");
    }
  }
  const edits: CellEdit[] = [
    { rowIndex: 0, column: "name", original: "alice", input: null },
    { rowIndex: 0, column: "score", original: 10, input: null },
    { rowIndex: 2, column: "name", original: "carol", input: "" },
  ];
  assert.deepEqual(buildUpdateStatements("mysql", "users", ["id"], columns, rows, edits), [
    "UPDATE `users` SET `name` = NULL, `score` = NULL WHERE `id` = 1",
    "UPDATE `users` SET `name` = '' WHERE `id` = 3",
  ]);
});

test("a duplicated row inserts NULL for a cell set to NULL, and shows it apart from ''", () => {
  const row = added(rows[0], { name: null, score: "" });
  assert.deepEqual(
    buildInsertStatements("postgres", "users", ["id"], new Set(columns), columns, [row]),
    { ok: true, statements: [`INSERT INTO "users" ("name", "score") VALUES (NULL, '')`] },
  );
  assert.equal(addedCellText(row, "name", 1, ["id"]), "");
  assert.equal(isAddedCellNull(row, "name", 1, ["id"]), true);
  assert.equal(isAddedCellNull(row, "score", 2, ["id"]), false);
  // A copied NULL is NULL too; an empty primary key is left out, not inserted as NULL
  assert.equal(isAddedCellNull(added(rows[1]), "score", 2, ["id"]), true);
  assert.equal(isAddedCellNull(added(rows[0]), "id", 0, ["id"]), false);
  // A binary column that cannot be copied can still be set to NULL
  assert.deepEqual(
    buildInsertStatements("mysql", "t", ["id"], new Set(["id", "name"]), ["id", "name"],
      [added([1, "base64:AAE="], { name: null })], new Set(["name"])),
    { ok: true, statements: ["INSERT INTO `t` (`name`) VALUES (NULL)"] },
  );
});

// ---- Empty rows (Add row, CYBERNEURA-DEV-1765) ----

const empty = (inputs: Record<string, string | null> = {}): AddedRow => ({
  ...emptyRow(1),
  inputs: new Map(Object.entries(inputs)),
});
const insertOf = (engine: "mysql" | "postgres" | "sqlite", row: AddedRow) =>
  buildInsertStatements(engine, "users", ["id"], new Set(columns), columns, [row]);

test("an empty row inserts only the columns that got a value", () => {
  assert.deepEqual(insertOf("postgres", empty({ name: "dave" })), {
    ok: true,
    statements: [`INSERT INTO "users" ("name") VALUES ('dave')`],
  });
  assert.deepEqual(insertOf("mysql", empty({ id: "9", score: "1.5" })), {
    ok: true,
    statements: ["INSERT INTO `users` (`id`, `score`) VALUES ('9', '1.5')"],
  });
});

test("an empty row writes an emptied cell as '' and a cell set to NULL as NULL", () => {
  const row = empty({ name: "", score: null });
  assert.deepEqual(insertOf("sqlite", row), {
    ok: true,
    statements: [`INSERT OR ABORT INTO "users" ("name", "score") VALUES ('', NULL)`],
  });
  assert.equal(isAddedCellNull(row, "name", 1, ["id"]), false);
  assert.equal(isAddedCellNull(row, "score", 2, ["id"]), true);
  assert.equal(isAddedCellDefault(row, "name", ["id"]), false);
  assert.equal(isAddedCellDefault(row, "score", ["id"]), false);
});

test("an untouched cell of an empty row is the default, not NULL", () => {
  const row = empty({ name: "x" });
  assert.equal(isAddedCellDefault(row, "score", ["id"]), true);
  assert.equal(isAddedCellNull(row, "score", 2, ["id"]), false);
  assert.equal(addedCellText(row, "score", 2, ["id"]), "");
  assert.equal(isAddedCellDefault(row, "id", ["id"]), true);
  // A duplicated row keeps writing its copied values, NULL included
  assert.equal(isAddedCellDefault(added(rows[1]), "score", ["id"]), false);
});

test("an empty row without any value is refused with what to do", () => {
  for (const row of [empty(), empty({ id: " " })]) {
    const built = insertOf("postgres", row);
    assert.equal(built.ok, false);
    assert.match(built.ok ? "" : built.reason, /no value in any column/);
  }
});

test("an empty row can be added to a result without rows", () => {
  assert.deepEqual(
    buildPendingStatements({
      engine: "sqlite",
      table: "users",
      pkColumns: ["id"],
      editableColumns: new Set(["name", "score"]),
      columns,
      rows: [],
      edits: [],
      deleted: new Set(),
      added: [empty({ name: "first" })],
    }),
    { ok: true, statements: [`INSERT OR ABORT INTO "users" ("name") VALUES ('first')`] },
  );
});

test("a boolean typed into an empty row is a boolean literal, not text", () => {
  assert.deepEqual(
    ["boolean", "BOOL", "tinyint(1)", "tinyint(4)", "TEXT", ""].map(isBooleanType),
    [true, true, true, false, false, false],
  );
  const build = (engine: "mysql" | "postgres" | "sqlite", text: string) =>
    buildInsertStatements(engine, "t", ["id"], new Set(["id", "ok"]), ["id", "ok"],
      [empty({ ok: text })], new Set(), new Set(["ok"]));
  assert.deepEqual(build("sqlite", "true"), {
    ok: true,
    statements: [`INSERT OR ABORT INTO "t" ("ok") VALUES (1)`],
  });
  assert.deepEqual(build("postgres", "f"), {
    ok: true,
    statements: [`INSERT INTO "t" ("ok") VALUES (FALSE)`],
  });
});
