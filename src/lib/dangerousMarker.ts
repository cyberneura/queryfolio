/// `-- @allow_dangerous_statements` on the comment lines right above a statement lets that one
/// statement past the dangerous-statement guard on a connection without the setting of the same
/// name. The backend decides (`has_allow_dangerous_marker` in db.rs) from the text it receives, but
/// the statement range of the editor usually does not include the comments above it, so the marker
/// line is sent in front of the statement.

/// The space after `--` is required: MySQL does not read `--@...` as a comment
const MARKER_LINE = /^\s*--[ \t]+@allow_dangerous_statements\s*$/;

/// The line put in front of a marked statement
const MARKER = "-- @allow_dangerous_statements\n";

/// Whether the marker is among the line comments directly above the statement that starts at
/// `from` in `doc`. A blank line or anything else in between ends the search, and so does code
/// before the statement on its own line (the marker belongs to the first statement of a line).
export const hasDangerousMarkerAbove = (doc: string, from: number): boolean => {
  // A selection can start with blank lines
  const start = from + (doc.slice(from).match(/^\s*/)?.[0].length ?? 0);
  // Meta commands (`\d`) are only recognized at the start of the text, and are never dangerous
  if (doc[start] === "\\") {
    return false;
  }
  let lineStart = doc.lastIndexOf("\n", start - 1) + 1;
  if (start === 0 || doc.slice(lineStart, start).trim() !== "") {
    return false;
  }
  while (lineStart > 0) {
    const end = lineStart - 1;
    lineStart = end === 0 ? 0 : doc.lastIndexOf("\n", end - 1) + 1;
    const line = doc.slice(lineStart, end);
    if (!line.trimStart().startsWith("--")) {
      return false;
    }
    if (MARKER_LINE.test(line)) {
      return true;
    }
  }
  return false;
};

/// Leading whitespace is dropped: a blank line after the marker would end its effect
export const withDangerousMarker = (sql: string, marked: boolean): string =>
  marked ? MARKER + sql.trimStart() : sql;

/// The SQL without the marker put in front of it (for short labels)
export const withoutDangerousMarker = (sql: string): string =>
  sql.startsWith(MARKER) ? sql.slice(MARKER.length) : sql;
