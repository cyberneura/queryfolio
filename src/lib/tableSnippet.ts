/// The table name the TABLES pane inserts into the editor (click / Enter in the filter /
/// double click). Names come from the database catalog, and a database file someone handed you
/// (SQLite / DuckDB) can contain a table named `x; DROP TABLE y; --`, so a name that is not a plain
/// identifier is quoted per engine instead of being pasted as is.
import { quoteIdent, type NormalizedEngine } from "./editableResult.ts";
import { RESERVED_WORDS } from "./editor/sqlCompletion.ts";

export type SnippetTable = {
  name: string;
  schema?: string | null;
  qualified_name: string;
};

/// Engines whose names are quoted here. Others (mssql already brackets its names; es / dynamodb /
/// redis are not SQL identifiers) keep the backend's qualified_name.
const SQL_ENGINES: Record<string, NormalizedEngine> = {
  mysql: "mysql",
  mariadb: "mysql",
  postgres: "postgres",
  postgresql: "postgres",
  sqlite: "sqlite",
  sqlite3: "sqlite",
  duckdb: "sqlite", // DuckDB quotes identifiers with "…" like SQLite
};

/// The schema left out of the inserted name, same as the backend's qualified_name and SQL
/// completion. This is for typing convenience: on a connection whose search_path puts another
/// schema first, `users` may resolve elsewhere (Show definition uses schema + name for that reason).
const DEFAULT_SCHEMA: Record<string, string> = {
  postgres: "public",
  postgresql: "public",
  duckdb: "main",
};

/// Whether an identifier can be written unquoted and still mean the same name. PostgreSQL folds
/// unquoted identifiers to lowercase, so a name with capitals must be quoted there. Reserved words
/// (a table named `order`) are quoted too, with the same list as SQL completion.
function isPlain(engine: NormalizedEngine, ident: string): boolean {
  const shape =
    engine === "postgres"
      ? /^[\u0061-\u007a_][\u0061-\u007a\u0030-\u0039_$]*$/.test(ident)
      : /^[\u0041-\u005a\u0061-\u007a_][\u0041-\u005a\u0061-\u007a\u0030-\u0039_$]*$/.test(ident);
  return shape && !RESERVED_WORDS.has(ident.toLowerCase());
}

export function quoteIdentIfNeeded(engine: NormalizedEngine, ident: string): string {
  return isPlain(engine, ident) ? ident : quoteIdent(engine, ident);
}

export function snippetTableName(engine: string | undefined, table: SnippetTable): string {
  const key = (engine ?? "").toLowerCase();
  const sqlEngine = SQL_ENGINES[key];
  if (!sqlEngine) {
    return table.qualified_name;
  }
  const name = quoteIdentIfNeeded(sqlEngine, table.name);
  const schema = table.schema;
  if (!schema || schema === DEFAULT_SCHEMA[key]) {
    return name;
  }
  return `${quoteIdentIfNeeded(sqlEngine, schema)}.${name}`;
}

/// The name the TABLES pane hands back to the backend for a row — "Show definition" (`\d+`)
/// and the column list of an expanded row: the row's own schema and name, every part quoted
/// (`"public"."User"`, `` `shop`.`order-items` ``), so the backend matches the catalog spelling
/// exactly whatever characters the name has. The schema is kept even when it is the default
/// one: on a connection whose search_path puts another schema first, a bare `users` could
/// resolve to another table than the row that was clicked. Other engines (SQL Server already
/// brackets its names; es / dynamodb are not SQL) get the backend's qualified_name.
export function exactTableName(engine: string | undefined, table: SnippetTable): string {
  const sqlEngine = SQL_ENGINES[(engine ?? "").toLowerCase()];
  if (!sqlEngine) {
    return table.qualified_name;
  }
  const name = quoteIdent(sqlEngine, table.name);
  return table.schema ? `${quoteIdent(sqlEngine, table.schema)}.${name}` : name;
}
