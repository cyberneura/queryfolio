/**
 * Row deletions and duplicated rows in the result grid (CYBERNEURA-DEV-1478).
 *
 * They join the cell edits of editableResult.ts as pending changes: nothing runs until Submit,
 * and Preview / Edit show the generated SQL first. The same conditions as cell editing apply
 * (a single-table SELECT whose result has every primary key column, MySQL / PostgreSQL /
 * SQLite), and the same quoting helpers are used, so the dialects stay in one place.
 *
 * - A row marked for deletion becomes `DELETE FROM t WHERE <pk> = <value>` (the WHERE of the
 *   cell-edit UPDATE). Cell edits of that row are dropped: the deletion wins.
 * - A duplicated row copies the values of its source row, with the primary key columns empty.
 *   An empty primary key column is left out of the INSERT (auto-increment / default fills it);
 *   any column can be typed into before Submit.
 *
 * The statements run in the order DELETE → UPDATE → INSERT, so a duplicated row can take
 * over a unique value of a row deleted in the same Submit.
 */

import {
  buildUpdateStatements,
  literalFromInput,
  primaryKeyWhere,
  quoteIdent,
  quoteQualified,
  type CellEdit,
  type CellInput,
  type NormalizedEngine,
} from "./editableResult.ts";
import { insertLiteral } from "./insertStatements.ts";

/// Most rows Duplicate row keeps pending per result. Added rows are rendered outside the
/// virtualized grid (one input per column), so the count is bounded.
export const MAX_ADDED_ROWS = 100;

/// Binary values that are not UTF-8 arrive from the backend as `base64:<data>` text. Written
/// back as a literal, that text names a different value (a TEXT key with the same spelling can
/// even match instead), so such a value is never used for a WHERE or copied into an INSERT.
/// Text that really starts with `base64:` is refused too: the two cannot be told apart.
export function isBinaryDisplayValue(value: unknown): boolean {
  return typeof value === "string" && value.startsWith("base64:");
}

/// A pending row made by Duplicate row. `source` is the copied row (the original values, kept
/// as type hints for typed input), `inputs` the values typed into its cells (or set to NULL) by
/// column name.
export interface AddedRow {
  id: number;
  source: readonly unknown[];
  inputs: ReadonlyMap<string, CellInput>;
}

export type BuiltStatements =
  | { ok: true; statements: string[] }
  | { ok: false; reason: string };

/// DELETE statements for the rows marked for deletion (original row indexes), in row order.
export function buildDeleteStatements(
  engine: NormalizedEngine,
  table: string,
  pkColumns: readonly string[],
  columns: readonly string[],
  rows: readonly (readonly unknown[])[],
  rowIndexes: Iterable<number>,
): string[] {
  const qualifiedTable = quoteQualified(engine, table);
  return [...new Set(rowIndexes)]
    .sort((a, b) => a - b)
    .filter((i) => rows[i] !== undefined)
    .map(
      (i) =>
        `DELETE FROM ${qualifiedTable} WHERE ${primaryKeyWhere(engine, pkColumns, columns, rows[i])}`,
    );
}

/// The text shown in a cell of a duplicated row: the typed value, otherwise the copied value
/// (empty for primary key columns, which start empty, and for NULL: see isAddedCellNull).
export function addedCellText(
  row: AddedRow,
  column: string,
  colIndex: number,
  pkColumns: readonly string[],
): string {
  const typed = row.inputs.get(column);
  if (typed !== undefined) return typed ?? "";
  if (pkColumns.includes(column)) return "";
  const v = row.source[colIndex];
  if (v === null || v === undefined) return "";
  return typeof v === "object" ? JSON.stringify(v) : String(v);
}

/// Whether a cell of a duplicated row will be inserted as NULL: set to NULL, or a copied NULL
/// (an empty text is '' instead). Not for primary key columns: an empty one is left out
export function isAddedCellNull(
  row: AddedRow,
  column: string,
  colIndex: number,
  pkColumns: readonly string[],
): boolean {
  if (pkColumns.includes(column)) return false;
  const typed = row.inputs.get(column);
  return typed !== undefined ? typed === null : row.source[colIndex] == null;
}

/// A duplicated row of `source`. The primary key columns start empty (left out of the INSERT).
export function duplicateRow(id: number, source: readonly unknown[]): AddedRow {
  return { id, source: [...source], inputs: new Map() };
}

/// INSERT statements for the duplicated rows. Only the columns that cell editing treats as
/// real table columns are written (`insertableColumns` = primary key + editable columns).
/// A primary key column with nothing typed (or only spaces) is left out; a typed value uses the
/// typed-input rules of cell editing, an untouched value is written like the SQL INSERT copy
/// format. Refused like that format: a NUL character, and an array cell on PostgreSQL.
export function buildInsertStatements(
  engine: NormalizedEngine,
  table: string,
  pkColumns: readonly string[],
  insertableColumns: ReadonlySet<string>,
  columns: readonly string[],
  added: readonly AddedRow[],
  /// Binary columns (QueryResult.binary_columns: BYTEA, MySQL binary types, SQLite BLOB): their copied values are
  /// text that only looks like the bytes, so they are not inserted unless typed
  binaryColumns: ReadonlySet<string> = new Set(),
): BuiltStatements {
  const qualifiedTable = quoteQualified(engine, table);
  const statements: string[] = [];
  for (const row of added) {
    const names: string[] = [];
    const values: string[] = [];
    for (let c = 0; c < columns.length; c++) {
      const column = columns[c];
      if (!insertableColumns.has(column)) continue;
      const typed = row.inputs.get(column);
      const isPk = pkColumns.includes(column);
      if (isPk && (typed == null || typed.trim() === "")) continue;
      const value = typed !== undefined ? typed : row.source[c];
      if (typeof value === "string" && value.includes("\u0000")) {
        return {
          ok: false,
          reason: `The duplicated row cannot be inserted: the column "${column}" contains a NUL character, which an SQL string literal cannot hold`,
        };
      }
      if (typed === undefined && engine === "postgres" && Array.isArray(value)) {
        return {
          ok: false,
          reason: `The duplicated row cannot be inserted: the column "${column}" holds an array, which cannot be told apart from JSON on PostgreSQL. Type the value into that cell of the new row`,
        };
      }
      if (typed === undefined && value != null && binaryColumns.has(column)) {
        return {
          ok: false,
          reason: `The duplicated row cannot be inserted: the column "${column}" holds binary data, which would be inserted as text. Type the value into that cell of the new row`,
        };
      }
      if (typed === undefined && isBinaryDisplayValue(value)) {
        return {
          ok: false,
          reason: `The duplicated row cannot be inserted: the column "${column}" holds binary data shown as base64 text, which would be inserted as that text. Type the value into that cell of the new row`,
        };
      }
      names.push(quoteIdent(engine, column));
      values.push(
        typed !== undefined
          ? literalFromInput(engine, row.source[c], typed)
          : insertLiteral(engine, value),
      );
    }
    if (names.length === 0) {
      return {
        ok: false,
        reason: "The duplicated row has no column to insert",
      };
    }
    // SQLite: a table's `UNIQUE ... ON CONFLICT REPLACE` would make a plain INSERT delete the
    // row it collides with (the original being duplicated). OR ABORT fails the statement
    // instead, and the whole Submit rolls back
    const insert = engine === "sqlite" ? "INSERT OR ABORT INTO" : "INSERT INTO";
    statements.push(
      `${insert} ${qualifiedTable} (${names.join(", ")}) VALUES (${values.join(", ")})`,
    );
  }
  return { ok: true, statements };
}

/// The cell edits that still apply: edits of a row marked for deletion are dropped.
export function editsOutsideDeletedRows(
  edits: Iterable<CellEdit>,
  deleted: ReadonlySet<number>,
): CellEdit[] {
  return [...edits].filter((e) => !deleted.has(e.rowIndex));
}

export interface PendingChanges {
  engine: NormalizedEngine;
  table: string;
  pkColumns: readonly string[];
  /// Non-key columns that are real columns of the table (EditContext.editableColumns)
  editableColumns: ReadonlySet<string>;
  columns: readonly string[];
  rows: readonly (readonly unknown[])[];
  edits: Iterable<CellEdit>;
  deleted: ReadonlySet<number>;
  added: readonly AddedRow[];
  /// Binary columns (QueryResult.binary_columns: BYTEA, MySQL binary types, SQLite BLOB)
  binaryColumns?: ReadonlySet<string>;
  /// Columns whose shown value cannot name a row (QueryResult.key_unsafe_columns)
  keyUnsafeColumns?: ReadonlySet<string>;
}

/// A primary key value that cannot name its row in a WHERE: an array / object (PostgreSQL
/// arrays, including enum arrays, come as JS arrays and would be stringified, so `{foo}` and
/// `foo` could name the same row) or a value of a column the backend reports as binary or
/// key-unsafe (JSONB `"123"` and `123` are shown alike, floats, unknown types).
function unusableKeyColumn(
  p: PendingChanges,
  row: readonly unknown[] | undefined,
): string | null {
  for (const pk of p.pkColumns) {
    const v = row?.[p.columns.indexOf(pk)];
    if (
      (v !== null && typeof v === "object") ||
      p.binaryColumns?.has(pk) ||
      p.keyUnsafeColumns?.has(pk)
    ) {
      return pk;
    }
  }
  return null;
}

/// Every pending change of a result as statements, in the order DELETE → UPDATE → INSERT.
export function buildPendingStatements(p: PendingChanges): BuiltStatements {
  const edits = [...p.edits];
  const keyedRows = new Set<number>(p.deleted);
  for (const e of edits) keyedRows.add(e.rowIndex);
  for (const i of keyedRows) {
    const pk = unusableKeyColumn(p, p.rows[i]);
    if (pk !== null) {
      return {
        ok: false,
        reason: `The primary key column "${pk}" has a type whose value cannot identify the row safely (JSON, array, binary, float, ...).`,
      };
    }
  }
  const deletes = buildDeleteStatements(
    p.engine,
    p.table,
    p.pkColumns,
    p.columns,
    p.rows,
    p.deleted,
  );
  const updates = buildUpdateStatements(
    p.engine,
    p.table,
    [...p.pkColumns],
    [...p.columns],
    p.rows as unknown[][],
    editsOutsideDeletedRows(edits, p.deleted),
  );
  const inserts = buildInsertStatements(
    p.engine,
    p.table,
    p.pkColumns,
    new Set([...p.pkColumns, ...p.editableColumns]),
    p.columns,
    p.added,
    p.binaryColumns,
  );
  if (!inserts.ok) return inserts;
  return { ok: true, statements: [...deletes, ...updates, ...inserts.statements] };
}
