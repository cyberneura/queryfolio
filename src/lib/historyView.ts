// Display and filtering helpers for the HISTORY pane (CYBERNEURA-DEV-1588).
// Pure functions, tested in tests/history-view.test.mts.

/// What the history search box asks for: SQL text and a database name.
export interface HistorySearch {
  /// Words matched against the SQL (sent to the backend as is; empty = no SQL filter)
  text: string;
  /// Database filter from `db:<name>` (null = no database filter)
  db: string | null;
}

/// Splits the search box into the SQL text and a `db:<name>` filter. The name may be quoted
/// (`db:"Sales Data"`, `""` inside the quotes is a literal `"`) for names with spaces. Only the
/// last `db:` counts; a bare `db:` with no name is ignored. `db:` must start a word, so
/// `WHERE xdb:1` in a search stays SQL text. The SQL text keeps its own spacing (the backend
/// matches it as a substring); only a removed `db:` token leaves a single space behind.
export function parseHistorySearch(input: string): HistorySearch {
  let db: string | null = null;
  let found = false;
  const rest: string[] = [];
  let i = 0;
  const n = input.length;
  while (i < n) {
    if (/\s/.test(input[i])) {
      rest.push(input[i]);
      i++;
      continue;
    }
    // A word starts here
    if (input.slice(i, i + 3).toLowerCase() === "db:") {
      let j = i + 3;
      let name = "";
      if (input[j] === '"') {
        j++;
        while (j < n) {
          if (input[j] === '"') {
            if (input[j + 1] === '"') {
              name += '"';
              j += 2;
              continue;
            }
            j++;
            break;
          }
          name += input[j];
          j++;
        }
      } else {
        while (j < n && !/\s/.test(input[j])) {
          name += input[j];
          j++;
        }
      }
      if (name !== "") db = name;
      found = true;
      i = j;
      // Join the text around the token with one space, not the spaces on both sides
      while (rest.length > 0 && /\s/.test(rest[rest.length - 1])) rest.pop();
      rest.push(" ");
      while (i < n && /\s/.test(input[i])) i++;
      continue;
    }
    while (i < n && !/\s/.test(input[i])) {
      rest.push(input[i]);
      i++;
    }
  }
  return { text: (found ? rest.join("") : input).trim(), db };
}

/// Elapsed time for a history row: milliseconds below a second, seconds with one decimal above.
export function formatElapsed(ms: number): string {
  if (!Number.isFinite(ms) || ms < 0) return "";
  if (ms < 1000) return `${Math.round(ms)} ms`;
  // Floor rather than round so 999.96 s never reads as a value it did not reach
  return `${(Math.floor(ms / 100) / 10).toFixed(1)} s`;
}

/// Whether a row ran on a database other than the current one. Rows without a recorded
/// database (older history, engines without one) and connections without an active database
/// are not flagged: there is nothing to compare.
export function ranOnOtherDatabase(entrySchema: string | null, current: string | null): boolean {
  return entrySchema != null && entrySchema !== "" && current != null && current !== "" &&
    entrySchema !== current;
}

/// Short label for a database: SQLite / DuckDB record the file path, so only its last part is
/// shown (the full value goes in the title). Other engines' names are shown as they are (a
/// PostgreSQL database may be called `team/sales`).
export function databaseLabel(schema: string, engine: string | undefined): string {
  if (engine !== "sqlite" && engine !== "sqlite3" && engine !== "duckdb") return schema;
  const parts = schema.split(/[\\/]/);
  const last = parts[parts.length - 1];
  return last === "" ? schema : last;
}
