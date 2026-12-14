// SQL formatter. Reproduces the user-specified style (2-space indent, shallow levels, major
// keywords at line start). It has no external dependencies such as @codemirror and is
// implemented with a small hand-written tokenizer (never breaking string literals or comments
// is the top priority).
//
// Design policy:
// - SELECT (and SELECTs joined by UNION/INTERSECT/EXCEPT), WITH (CTEs in front of any of these),
//   UPDATE, DELETE and INSERT are formatted. Anything else (DDL, MERGE, CALL etc.) is returned as is.
// - A statement is formatted by `formatStatement`, which picks the grammar from the first word.
//   WITH and INSERT ... SELECT call it again for the statement inside, so a part that cannot be
//   formatted makes the whole input come back as is (CTE bodies fall back to one line instead).
// - The words of those statements (UPDATE, SET, INTO, VALUES, RETURNING, CONFLICT ...) are NOT in
//   KEYWORDS. They are uppercased only at the position where the grammar says they are keywords,
//   because the same word elsewhere can be a name (`app.update`, a table called `returning`) and
//   names are case-sensitive on some servers. A write statement must never be pointed elsewhere.
// - Text the tokenizer cannot model safely is not formatted at all (`unsafeToLayOut`).
// - Input that cannot be parsed, is unsupported, or contains line comments (-- or #) is returned as is.
// - Has a safety net: the formatted result is re-tokenized, and if its token sequence (ignoring
//   whitespace) does not match the input, the original is returned (missing, broken or
//   reordered tokens are detected and formatting is abandoned).

type TokType =
  | "ws"
  | "lineComment"
  | "blockComment"
  | "string"
  | "number"
  | "word"
  | "punct";

interface Token {
  type: TokType;
  text: string;
  /** A name by position (qualified, or where a table is named), never a keyword (`markNames`) */
  name?: boolean;
}

/**
 * Lexical differences per dialect. The only one so far is T-SQL (mssql):
 * - Keep a `[name]` bracketed identifier as one token (whitespace and symbols inside are part of
 *   the identifier; turning `[order-id]` into `[order - id]` would refer to a different object)
 * - Read `#temp` / `##global` temporary table names as identifiers (in other dialects
 *   `#` starts a MySQL-style line comment)
 * - Keep a `N'...'` Unicode string literal, prefix included, as one token
 */
export type SqlDialect = "mssql";

// Set of keywords that are uppercased for comparison and output. Function names (count/sum etc.)
// are intentionally excluded to preserve what the user wrote.
const KEYWORDS = new Set<string>([
  "SELECT",
  "DISTINCT",
  "ALL",
  "FROM",
  "WHERE",
  "GROUP",
  "BY",
  "HAVING",
  "ORDER",
  "LIMIT",
  "OFFSET",
  "UNION",
  "INTERSECT",
  "EXCEPT",
  "JOIN",
  "INNER",
  "LEFT",
  "RIGHT",
  "FULL",
  "OUTER",
  "CROSS",
  "NATURAL",
  "STRAIGHT_JOIN",
  "ON",
  "USING",
  "AS",
  "AND",
  "OR",
  "NOT",
  "IN",
  "IS",
  "NULL",
  "LIKE",
  "ILIKE",
  "BETWEEN",
  "EXISTS",
  "CASE",
  "WHEN",
  "THEN",
  "ELSE",
  "END",
  "ASC",
  "DESC",
  "TRUE",
  "FALSE",
]);

// Multi-character operators (try longer ones first)
const MULTI_PUNCT = [
  "->>",
  "->",
  "<=>",
  "<=",
  ">=",
  "<>",
  "!=",
  "||",
  "::",
  ":=",
  "<<",
  ">>",
];

// Characters allowed in identifiers. In addition to ASCII alphanumerics, _ and $, non-ASCII
// (U+0080 and above, e.g. Japanese aliases) is allowed. The range is checked explicitly via
// charCodeAt so that symbols do not leak into identifiers.
const isWordStart = (c: string): boolean =>
  /[A-Za-z_$]/.test(c) || c.charCodeAt(0) >= 0x80;
const isWordPart = (c: string): boolean =>
  /[A-Za-z0-9_$]/.test(c) || c.charCodeAt(0) >= 0x80;

// Splits the input string into a token sequence. Strings and comments are kept as a single
// token with their contents intact.
function tokenize(sql: string, dialect?: SqlDialect): Token[] {
  const tokens: Token[] = [];
  const n = sql.length;
  const mssql = dialect === "mssql";
  let i = 0;
  while (i < n) {
    const c = sql[i];

    // Whitespace
    if (c === " " || c === "\t" || c === "\r" || c === "\n" || c === "\f") {
      let j = i + 1;
      while (j < n && /\s/.test(sql[j])) j++;
      tokens.push({ type: "ws", text: sql.slice(i, j) });
      i = j;
      continue;
    }

    // Line comment (-- ...)
    if (c === "-" && sql[i + 1] === "-") {
      let j = i + 2;
      while (j < n && sql[j] !== "\n") j++;
      tokens.push({ type: "lineComment", text: sql.slice(i, j) });
      i = j;
      continue;
    }

    // Bracketed identifier ([name]) - T-SQL. `]]` is an escaped `]`. If it is not closed,
    // take everything to the end as one token (better to return the original than to break it)
    if (mssql && c === "[") {
      let j = i + 1;
      while (j < n) {
        if (sql[j] === "]") {
          if (sql[j + 1] === "]") {
            j += 2;
            continue;
          }
          j += 1;
          break;
        }
        j += 1;
      }
      tokens.push({ type: "string", text: sql.slice(i, j) });
      i = j;
      continue;
    }

    // Line comment (# ...) - MySQL. In T-SQL, # starts a temporary table name
    if (c === "#" && !mssql) {
      let j = i + 1;
      while (j < n && sql[j] !== "\n") j++;
      tokens.push({ type: "lineComment", text: sql.slice(i, j) });
      i = j;
      continue;
    }

    // Block comment (/* ... */)
    if (c === "/" && sql[i + 1] === "*") {
      let j = i + 2;
      while (j < n && !(sql[j] === "*" && sql[j + 1] === "/")) j++;
      j = Math.min(n, j + 2);
      tokens.push({ type: "blockComment", text: sql.slice(i, j) });
      i = j;
      continue;
    }

    // String / quoted identifier ( ' " ` )
    if (c === "'" || c === '"' || c === "`") {
      const quote = c;
      let j = i + 1;
      while (j < n) {
        const d = sql[j];
        // ' and " take backslash escapes into account (MySQL etc.)
        if (d === "\\" && (quote === "'" || quote === '"')) {
          j += 2;
          continue;
        }
        if (d === quote) {
          if (sql[j + 1] === quote) {
            // Escape by doubling the quote
            j += 2;
            continue;
          }
          j += 1;
          break;
        }
        j += 1;
      }
      tokens.push({ type: "string", text: sql.slice(i, j) });
      i = j;
      continue;
    }

    // Number (hex / decimal / exponent). Only checked when it starts with a digit or ".digit"
    // (a pre-guard so that we do not slice on every character).
    if (
      (c >= "0" && c <= "9") ||
      (c === "." && sql[i + 1] >= "0" && sql[i + 1] <= "9")
    ) {
      const numMatch =
        /^(0[xX][0-9a-fA-F]+|(?:\d+\.?\d*|\.\d+)(?:[eE][+-]?\d+)?)/.exec(
          sql.slice(i),
        );
      if (numMatch) {
        tokens.push({ type: "number", text: numMatch[0] });
        i += numMatch[0].length;
        continue;
      }
    }

    // Identifier / keyword (T-SQL #temp / ##global are identifiers too; the second # is
    // also read as part of the name)
    if (isWordStart(c) || (mssql && c === "#")) {
      let j = i + 1;
      while (j < n && (isWordPart(sql[j]) || (mssql && sql[j] === "#"))) j++;
      // A T-SQL Unicode string N'...' is one literal made of the prefix and the string.
      // As separate tokens, whitespace would end up between N and '...', turning it into a different expression
      if (mssql && j === i + 1 && (c === "N" || c === "n") && sql[j] === "'") {
        let k = j + 1;
        while (k < n) {
          if (sql[k] === "'") {
            if (sql[k + 1] === "'") {
              k += 2;
              continue;
            }
            k += 1;
            break;
          }
          k += 1;
        }
        tokens.push({ type: "string", text: sql.slice(i, k) });
        i = k;
        continue;
      }
      tokens.push({ type: "word", text: sql.slice(i, j) });
      i = j;
      continue;
    }

    // Multi-character symbols
    let matched = false;
    for (const op of MULTI_PUNCT) {
      if (sql.startsWith(op, i)) {
        tokens.push({ type: "punct", text: op });
        i += op.length;
        matched = true;
        break;
      }
    }
    if (matched) continue;

    // Single-character symbols
    tokens.push({ type: "punct", text: c });
    i += 1;
  }
  return tokens;
}

// Some words are names by position even when they spell a keyword, and names are case-sensitive on
// some servers (MySQL table names on Linux), so they must be left exactly as typed:
// - part of a qualified name (`app.order`, `t.select`): MySQL allows reserved words after a dot
// - where a table is named: right after FROM / JOIN / INTO / UPDATE / ONLY / TABLE, and after the
//   commas of that list (`delete from ilike`: ILIKE is a keyword only in PostgreSQL)
// Such tokens are flagged (`markNames`) and are then neither uppercased nor read as the start of a
// clause.
const isWord = (t: Token | undefined): boolean => !!t && t.type === "word" && !t.name;
const up = (t: Token | undefined): string => (isWord(t) ? (t as Token).text.toUpperCase() : "");
const wordUpAt = (toks: Token[], i: number): string =>
  isWord(toks[i]) ? toks[i].text.toUpperCase() : "";

const BEFORE_TABLE_NAME = new Set(["FROM", "JOIN", "INTO", "UPDATE", "ONLY", "TABLE"]);
// Words that follow those without being a table name (FROM LATERAL (...), INSERT INTO t SELECT,
// FOR UPDATE OF / NOWAIT / SKIP LOCKED, UPDATE ... SET, IS DISTINCT FROM NULL ...)
const NOT_A_TABLE_NAME = new Set([
  "LATERAL", "ONLY", "SELECT", "SET", "VALUES", "DEFAULT", "WITH", "NULL", "TRUE", "FALSE", "OF",
  "NOWAIT", "SKIP", "UNNEST", "CASE", "NOT",
  // Reserved in every supported dialect, so never an unquoted table name; reading them as one
  // would hide the clause they start
  "FROM", "WHERE", "JOIN", "ON", "GROUP", "ORDER", "LIMIT", "UNION",
]);

function markNames(toks: Token[]): void {
  for (let i = 0; i < toks.length; i++) {
    if (toks[i].type !== "word") continue;
    if (toks[i - 1]?.text === "." || toks[i + 1]?.text === ".") toks[i].name = true;
  }
  const markTableAt = (i: number): boolean => {
    const t = toks[i];
    if (!t || t.type !== "word" || NOT_A_TABLE_NAME.has(t.text.toUpperCase())) return false;
    t.name = true;
    return true;
  };
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.type !== "word" || t.name || !BEFORE_TABLE_NAME.has(t.text.toUpperCase())) continue;
    let k = i + 1;
    while (markTableAt(k)) {
      // Skip the rest of this table reference (qualified parts, an alias) up to a comma at the same
      // level; stop at anything that ends the list
      k++;
      while (k < toks.length && (toks[k].text === "." || toks[k].name)) k++;
      if (wordUpAt(toks, k) === "AS") {
        // `users AS ilike`: the alias is a name whatever it spells
        k++;
        if (toks[k]?.type === "word") {
          toks[k].name = true;
          k++;
        }
      } else if (toks[k]?.type === "word" && !KEYWORDS.has(toks[k].text.toUpperCase()) && toks[k + 1]?.text === ",") k++;
      if (toks[k]?.text !== ",") break;
      k++;
    }
  }
  // A word used as a qualifier (`ilike.x`) or declared as an alias is that name wherever else it is
  // written (`update users ilike set ilike.x = 1`): uppercasing only the declaration breaks the
  // references where aliases are case-sensitive (MySQL on Unix)
  const qualifiers = new Set<string>();
  for (let i = 0; i < toks.length; i++) {
    const t = toks[i];
    if (t.type !== "word" || !t.name) continue;
    if (toks[i + 1]?.text === "." || wordUpAt(toks, i - 1) === "AS") qualifiers.add(t.text.toUpperCase());
  }
  if (qualifiers.size === 0) return;
  for (const t of toks) {
    if (t.type === "word" && qualifiers.has(t.text.toUpperCase())) t.name = true;
  }
}

// SQL Server compares identifiers with the database collation, which can be case-sensitive, and
// the keyword list above holds words that are plain identifiers there (ILIKE, LIMIT, OFFSET, USING,
// TRUE ...): `update t set ilike = 1` names a column. In a write statement, uppercasing one can
// hit another column, so there every word that is not reserved in T-SQL is a name: kept as written
// and never the start of a clause. (The other engines fold or ignore the case of unquoted column
// names; their case-sensitive names — MySQL tables and aliases — are found by position above.)
const TSQL_RESERVED = new Set([
  "ALL", "AND", "ANY", "AS", "ASC", "BETWEEN", "BY", "CASE", "CROSS", "DEFAULT", "DELETE", "DESC",
  "DISTINCT", "ELSE", "END", "EXCEPT", "EXISTS", "FROM", "FULL", "GROUP", "HAVING", "IN", "INNER",
  "INSERT", "INTERSECT", "INTO", "IS", "JOIN", "LEFT", "LIKE", "NOT", "NULL", "ON", "OR", "ORDER",
  "OUTER", "RIGHT", "SELECT", "SET", "THEN", "TOP", "UNION", "UPDATE", "VALUES", "WHEN", "WHERE",
  "WITH",
]);

function markNonReservedInWrites(toks: Token[]): void {
  const writes = toks.some((t) => {
    if (t.type !== "word" || t.name) return false;
    const w = t.text.toUpperCase();
    return w === "UPDATE" || w === "DELETE" || w === "INSERT";
  });
  if (!writes) return;
  for (const t of toks) {
    if (t.type === "word" && !TSQL_RESERVED.has(t.text.toUpperCase())) t.name = true;
  }
}

// Display text of a word token. Keywords are uppercased; others keep the original.
function displayText(t: Token): string {
  if (t.type === "word" && !t.name && KEYWORDS.has(t.text.toUpperCase())) {
    return t.text.toUpperCase();
  }
  return t.text;
}

// Decides whether whitespace should go between two tokens.
function needSpace(prev: Token, cur: Token): boolean {
  const p = prev.text;
  const c = cur.text;

  // No space right after (based on the previous token)
  if (p === "(" || p === "[" || p === ".") return false;
  if (p === "::") return false;

  // No space right before (based on the next token)
  if (c === "," || c === ";" || c === ")" || c === "]") return false;
  if (c === "." || c === "::") return false;

  // The ( of a function call sticks to the identifier (count(*) etc.).
  // A ( after a reserved word gets a space (IN (...), VALUES (...) etc.).
  if (c === "(") {
    if (prev.type === "word" && (prev.name || !KEYWORDS.has(p.toUpperCase()))) return false;
    return true;
  }

  return true;
}

// Formats the token sequence onto one line (uppercase keywords, adjust whitespace).
function renderInline(tokens: Token[]): string {
  let out = "";
  let prev: Token | null = null;
  for (const t of tokens) {
    if (prev && needSpace(prev, t)) out += " ";
    out += displayText(t);
    prev = t;
  }
  return out;
}

interface ClauseInfo {
  name: string;
  wordCount: number;
}

// Words after which a following `returning` is a name (a table, an alias target, an operand), and
// words that cannot start the list of a RETURNING clause
const NOT_BEFORE_RETURNING = new Set([
  "UPDATE", "DELETE", "FROM", "JOIN", "INTO", "ONLY", "TABLE", "AS", "SET", "WHERE", "AND", "OR",
  "NOT", "ON", "BY", "USING", "LIKE", "IN", "BETWEEN", "SELECT", "DISTINCT", "HAVING", "WHEN",
  "THEN", "ELSE", "IS", "LIMIT", "OFFSET", "CASE",
]);
const NOT_AFTER_RETURNING = new Set(["SET", "USING", "VALUES", "DEFAULT"]);

// Whether the word RETURNING at toks[i] is the clause, judged from its neighbours. `returning` is
// not reserved in MySQL or SQL Server, where it can be a table or an alias (`UPDATE returning SET`,
// `FROM returning`, `DELETE FROM t returning WHERE`); treating that as the clause would uppercase a
// name. When in doubt this answers false and the word stays as typed.
function isReturningClause(toks: Token[], i: number): boolean {
  const prev = toks[i - 1];
  const next = toks[i + 1];
  if (!prev || !next) return false;
  const prevOk =
    prev.type === "number" ||
    prev.type === "string" ||
    prev.text === ")" ||
    prev.text === "]" ||
    (prev.type === "word" && !NOT_BEFORE_RETURNING.has(prev.text.toUpperCase()));
  if (!prevOk) return false;
  if (next.type === "number" || next.type === "string") return true;
  if (next.text === "*" || next.text === "(") return true;
  if (next.type !== "word") return false;
  const w = next.text.toUpperCase();
  // CASE / NOT / NULL ... can start an expression; clause words cannot
  if (NOT_AFTER_RETURNING.has(w)) return false;
  return !KEYWORDS.has(w) || ["CASE", "NOT", "NULL", "TRUE", "FALSE", "DISTINCT", "EXISTS"].includes(w);
}

// Which statement the clauses belong to. The clause words differ: SET and RETURNING start a clause
// in UPDATE / DELETE, but are ordinary words inside a SELECT
type StatementKind = "select" | "update" | "delete";

// If toks[i] is a keyword that starts a new clause, return its info.
function matchClauseStarter(
  toks: Token[],
  i: number,
  kind: StatementKind = "select",
): ClauseInfo | null {
  if (!isWord(toks[i])) return null;
  const w = toks[i].text.toUpperCase();
  const w2 = wordUpAt(toks, i + 1);
  if (kind !== "select") {
    switch (w) {
      case "UPDATE":
        return kind === "update" ? { name: "UPDATE", wordCount: 1 } : null;
      case "SET":
        return kind === "update" ? { name: "SET", wordCount: 1 } : null;
      case "DELETE":
        if (kind !== "delete") return null;
        // `DELETE FROM t` is one header. MySQL's `DELETE t1 FROM t1 JOIN ...` keeps them apart
        return w2 === "FROM"
          ? { name: "DELETE FROM", wordCount: 2 }
          : { name: "DELETE", wordCount: 1 };
      case "RETURNING":
        return isReturningClause(toks, i) ? { name: "RETURNING", wordCount: 1 } : null;
      // A SELECT here would be a subquery without parentheses, which these statements do not have;
      // set operations neither. Treat them as not a clause, so the statement is left as is
      case "SELECT":
      case "UNION":
      case "INTERSECT":
      case "EXCEPT":
      case "GROUP":
      case "HAVING":
      case "OFFSET":
        return null;
    }
  }
  switch (w) {
    case "SELECT":
      return { name: "SELECT", wordCount: w2 === "DISTINCT" || w2 === "ALL" ? 2 : 1 };
    case "FROM":
      return { name: "FROM", wordCount: 1 };
    case "WHERE":
      return { name: "WHERE", wordCount: 1 };
    case "GROUP":
      return w2 === "BY" ? { name: "GROUP BY", wordCount: 2 } : null;
    case "ORDER":
      return w2 === "BY" ? { name: "ORDER BY", wordCount: 2 } : null;
    case "HAVING":
      return { name: "HAVING", wordCount: 1 };
    case "LIMIT":
      return { name: "LIMIT", wordCount: 1 };
    case "OFFSET":
      return { name: "OFFSET", wordCount: 1 };
    case "UNION":
      return {
        name: "UNION",
        wordCount: w2 === "ALL" || w2 === "DISTINCT" ? 2 : 1,
      };
    case "INTERSECT":
      return {
        name: "INTERSECT",
        wordCount: w2 === "ALL" || w2 === "DISTINCT" ? 2 : 1,
      };
    case "EXCEPT":
      return {
        name: "EXCEPT",
        wordCount: w2 === "ALL" || w2 === "DISTINCT" ? 2 : 1,
      };
    default:
      return null;
  }
}

// Number of tokens in a JOIN keyword phrase (LEFT OUTER JOIN etc.) starting at toks[k].
// Returns 0 if it does not end in JOIN (not a JOIN clause).
function matchJoin(toks: Token[], k: number): number {
  if (wordUpAt(toks, k) === "STRAIGHT_JOIN") return 1;
  const mods = new Set([
    "INNER",
    "LEFT",
    "RIGHT",
    "FULL",
    "OUTER",
    "CROSS",
    "NATURAL",
  ]);
  let j = k;
  let count = 0;
  while (isWord(toks[j]) && mods.has(toks[j].text.toUpperCase())) {
    j++;
    count++;
  }
  if (wordUpAt(toks, j) === "JOIN") return count + 1;
  return 0;
}

interface Clause {
  name: string;
  headerTokens: Token[];
  body: Token[];
}

// Splits the token sequence into clauses (SELECT / FROM / WHERE ...).
function segment(toks: Token[], kind: StatementKind = "select"): Clause[] | null {
  const clauses: Clause[] = [];
  let i = 0;
  while (i < toks.length) {
    const cl = matchClauseStarter(toks, i, kind);
    if (!cl) return null;
    const headerTokens = toks.slice(i, i + cl.wordCount);
    i += cl.wordCount;
    const body: Token[] = [];
    let depth = 0;
    while (i < toks.length) {
      const t = toks[i];
      if (depth === 0 && t.type === "word" && matchClauseStarter(toks, i, kind)) {
        break;
      }
      if (t.text === "(") depth++;
      else if (t.text === ")") depth--;
      body.push(t);
      i++;
    }
    clauses.push({ name: cl.name, headerTokens, body });
  }
  return clauses;
}

// Split at top-level commas and output each element on its own line with a 2-space indent
// and a trailing comma (for SELECT / GROUP BY / ORDER BY).
function renderCommaList(body: Token[]): string {
  if (body.length === 0) return "";
  const items: Token[][] = [];
  let cur: Token[] = [];
  let depth = 0;
  for (const t of body) {
    if (t.text === "(") depth++;
    else if (t.text === ")") depth--;
    if (depth === 0 && t.text === ",") {
      items.push(cur);
      cur = [];
      continue;
    }
    cur.push(t);
  }
  items.push(cur);
  return items
    .map(
      (it, idx) => "  " + renderInline(it) + (idx < items.length - 1 ? "," : ""),
    )
    .join("\n");
}

// Formats the body of a FROM clause. Table references, JOINs and ONs are each output on
// their own line with a 2-space indent (the levels are not made deeper).
function renderFrom(body: Token[]): string {
  const lines: string[] = [];
  let buf: Token[] = [];
  let depth = 0;
  const flush = () => {
    if (buf.length) {
      lines.push("  " + renderInline(buf));
      buf = [];
    }
  };
  let p = 0;
  while (p < body.length) {
    const t = body[p];
    if (depth === 0) {
      const jn = matchJoin(body, p);
      if (jn > 0) {
        flush();
        for (let q = 0; q < jn; q++) buf.push(body[p + q]);
        p += jn;
        continue;
      }
      const u = t.type === "word" ? t.text.toUpperCase() : "";
      if (u === "ON" || u === "USING") {
        flush();
        buf.push(t);
        p++;
        continue;
      }
      if (t.text === ",") {
        buf.push(t);
        flush();
        p++;
        continue;
      }
    }
    if (t.text === "(") depth++;
    else if (t.text === ")") depth--;
    buf.push(t);
    p++;
  }
  flush();
  return lines.join("\n");
}

// Formats the body of WHERE / HAVING. Breaks the line at top-level AND / OR and outputs
// each condition with a 2-space indent. The AND in BETWEEN ... AND ... and AND/OR
// inside CASE ... END are not split.
function renderCondition(body: Token[]): string {
  const lines: string[] = [];
  let buf: Token[] = [];
  let depth = 0;
  let caseDepth = 0;
  let pendingBetween = 0;
  const flush = () => {
    if (buf.length) {
      lines.push("  " + renderInline(buf));
      buf = [];
    }
  };
  for (const t of body) {
    if (t.text === "(") depth++;
    else if (t.text === ")") depth--;
    if (depth === 0 && t.type === "word") {
      const u = t.text.toUpperCase();
      if (u === "CASE") {
        caseDepth++;
      } else if (u === "END" && caseDepth > 0) {
        caseDepth--;
      } else if (u === "BETWEEN") {
        pendingBetween++;
      } else if ((u === "AND" || u === "OR") && caseDepth === 0) {
        if (u === "AND" && pendingBetween > 0) {
          // This is the AND of BETWEEN ... AND ..., so do not split
          pendingBetween--;
        } else {
          flush();
          buf.push(t);
          continue;
        }
      }
    }
    buf.push(t);
  }
  flush();
  return lines.join("\n");
}

// Formats one clause into a string.
const POSITIONAL_HEADERS = new Set(["UPDATE", "SET", "DELETE", "DELETE FROM", "RETURNING"]);

function renderClause(cl: Clause): string {
  // The clause words of UPDATE / DELETE are keywords only by position (not in KEYWORDS), so
  // renderInline would leave them as typed
  const header = POSITIONAL_HEADERS.has(cl.name) ? cl.name : renderInline(cl.headerTokens);
  switch (cl.name) {
    case "SELECT":
    case "GROUP BY":
    case "ORDER BY":
    // UPDATE ... SET a = 1, b = 2 (one assignment per line), RETURNING a, b, and the table list of
    // MySQL's `DELETE t1, t2 FROM ...`
    case "SET":
    case "RETURNING":
    case "DELETE": {
      const b = renderCommaList(cl.body);
      return b ? header + "\n" + b : header;
    }
    // The target of UPDATE / DELETE FROM is a table reference like FROM's (MySQL allows joins there)
    case "UPDATE":
    case "DELETE FROM":
    case "FROM": {
      const b = renderFrom(cl.body);
      return b ? header + "\n" + b : header;
    }
    case "WHERE":
    case "HAVING": {
      const b = renderCondition(cl.body);
      return b ? header + "\n" + b : header;
    }
    case "LIMIT":
    case "OFFSET": {
      const b = renderInline(cl.body);
      return b ? header + " " + b : header;
    }
    default: {
      // UNION / INTERSECT / EXCEPT usually have an empty body (a SELECT follows right after)
      const b = renderInline(cl.body);
      return b ? header + "\n  " + b : header;
    }
  }
}

// Converts the whitespace-free token sequence into an array of keys for comparison.
// A word ignores case; anything else (string, comment, number, symbol) is compared by
// exact match.
function signature(sql: string, dialect?: SqlDialect): string[] {
  return tokenize(sql, dialect)
    .filter((t) => t.type !== "ws")
    .map((t) => (t.type === "word" ? t.text.toLowerCase() : t.text));
}

function sameTokens(a: string, b: string, dialect?: SqlDialect): boolean {
  const sa = signature(a, dialect);
  const sb = signature(b, dialect);
  if (sa.length !== sb.length) return false;
  for (let i = 0; i < sa.length; i++) {
    if (sa[i] !== sb[i]) return false;
  }
  return true;
}

// Index of the `)` that closes the `(` at toks[open], or -1.
function closingParen(toks: Token[], open: number): number {
  let depth = 0;
  for (let i = open; i < toks.length; i++) {
    if (toks[i].text === "(") depth++;
    else if (toks[i].text === ")") {
      depth--;
      if (depth === 0) return i;
    }
  }
  return -1;
}

// Indents every line by two spaces.
function indent(text: string): string {
  return text
    .split("\n")
    .map((line) => "  " + line)
    .join("\n");
}

// A string or block comment that spans lines cannot be indented without changing the token
const hasMultilineToken = (toks: Token[]): boolean =>
  toks.some((t) => t.text.includes("\n"));

function formatClauses(toks: Token[], kind: StatementKind): string | null {
  const clauses = segment(toks, kind);
  if (!clauses) return null;
  // The statement must have the shape the layout assumes; anything else is left as typed
  const names = clauses.map((c) => c.name);
  if (kind === "update") {
    if (names[0] !== "UPDATE" || names[1] !== "SET") return null;
    if (clauses[0].body.length === 0 || clauses[1].body.length === 0) return null;
    if (names.filter((n) => n === "SET" || n === "UPDATE").length !== 2) return null;
  } else if (kind === "delete") {
    if (names[0] === "DELETE") {
      if (names[1] !== "FROM" || clauses[0].body.length === 0) return null;
    } else if (names[0] !== "DELETE FROM" || clauses[0].body.length === 0) {
      return null;
    }
    if (names.slice(1).some((n) => n === "DELETE" || n === "DELETE FROM")) return null;
  }
  return clauses.map(renderClause).join("\n");
}

// A CTE body kept on one line. VALUES is a keyword here by position (it is not in KEYWORDS)
function renderCteBodyInline(body: Token[]): string {
  if (up(body[0]) !== "VALUES") return renderInline(body);
  const rest = renderInline(body.slice(1));
  return "VALUES" + (rest ? " " + rest : "");
}

// WITH [RECURSIVE] name [(cols)] AS [[NOT] MATERIALIZED] ( body ), ... statement
//
//   WITH a AS (
//     SELECT ...
//   ),
//   b (x, y) AS (
//     ...
//   )
//   SELECT ...
function formatWith(toks: Token[]): string | null {
  let i = 1;
  let header = "WITH";
  if (wordUpAt(toks, i) === "RECURSIVE") {
    header += " RECURSIVE";
    i++;
  }
  const parts: string[] = [];
  for (;;) {
    // name [(cols)] AS [[NOT] MATERIALIZED]
    const nameTok = toks[i];
    if (!nameTok || (nameTok.type !== "word" && nameTok.type !== "string")) return null;
    let intro = nameTok.text;
    i++;
    if (toks[i]?.text === "(") {
      const close = closingParen(toks, i);
      if (close < 0) return null;
      intro += " " + renderInline(toks.slice(i, close + 1));
      i = close + 1;
    }
    if (wordUpAt(toks, i) !== "AS") return null;
    intro += " AS";
    i++;
    // PostgreSQL: AS [NOT] MATERIALIZED (words kept as typed)
    while (isWord(toks[i]) && toks[i].text !== "(") {
      const w = toks[i].text.toUpperCase();
      if (w !== "NOT" && w !== "MATERIALIZED") return null;
      intro += " " + w;
      i++;
    }
    if (toks[i]?.text !== "(") return null;
    const close = closingParen(toks, i);
    if (close < 0) return null;
    const body = toks.slice(i + 1, close);
    if (body.length === 0) return null;
    // The body is a statement of its own. If it cannot be formatted (or a token in it spans
    // lines), keep it on one line rather than giving up on the whole statement
    // (only its first line is indented then: the following lines may be inside a string)
    const inner = hasMultilineToken(body) ? null : formatStatement(body);
    parts.push(
      intro + " (\n" + (inner !== null ? indent(inner) : "  " + renderCteBodyInline(body)) + "\n)",
    );
    i = close + 1;
    if (toks[i]?.text === ",") {
      i++;
      continue;
    }
    break;
  }
  // The statement the CTEs belong to (SELECT / INSERT / UPDATE / DELETE)
  const rest = toks.slice(i);
  if (rest.length === 0) return null;
  const main = formatStatement(rest);
  if (main === null) return null;
  return header + " " + parts.join(",\n") + "\n" + main;
}

// Renders words that are keywords by position (INSERT IGNORE, DEFAULT VALUES ...) in uppercase.
const upperWords = (toks: Token[]): string =>
  toks.map((t) => t.text.toUpperCase()).join(" ");

// ON CONFLICT [target] DO NOTHING | DO UPDATE SET ... / ON DUPLICATE KEY UPDATE ...
// Kept on one line: its own SET / WHERE are short, and splitting them would need the UPDATE
// grammar again. Only the fixed words are uppercased here; the rest goes through renderInline.
function renderConflictClause(clause: Token[]): string {
  if (
    wordUpAt(clause, 1) === "DUPLICATE" &&
    wordUpAt(clause, 2) === "KEY" &&
    wordUpAt(clause, 3) === "UPDATE"
  ) {
    const rest = renderInline(clause.slice(4));
    return "ON DUPLICATE KEY UPDATE" + (rest ? " " + rest : "");
  }
  if (wordUpAt(clause, 1) === "CONFLICT") {
    const doAt = findTopLevel(clause, 2, (i) => wordUpAt(clause, i) === "DO");
    if (doAt < clause.length) {
      const target = renderInline(clause.slice(2, doAt));
      const action = clause.slice(doAt + 1);
      let actionText: string;
      if (action.length === 1 && wordUpAt(action, 0) === "NOTHING") {
        actionText = "NOTHING";
      } else if (wordUpAt(action, 0) === "UPDATE" && wordUpAt(action, 1) === "SET") {
        const rest = renderInline(action.slice(2));
        actionText = "UPDATE SET" + (rest ? " " + rest : "");
      } else {
        actionText = renderInline(action);
      }
      return (
        "ON CONFLICT" + (target ? " " + target : "") + " DO" + (actionText ? " " + actionText : "")
      );
    }
  }
  return renderInline(clause);
}

// Index of the first top-level position where `match` holds, from `start`, or toks.length.
function findTopLevel(
  toks: Token[],
  start: number,
  match: (i: number) => boolean,
): number {
  let depth = 0;
  for (let i = start; i < toks.length; i++) {
    if (depth === 0 && match(i)) return i;
    if (toks[i].text === "(") depth++;
    else if (toks[i].text === ")") depth--;
  }
  return toks.length;
}

// INSERT [words] INTO target [(cols)] VALUES (...), (...) | SELECT ... | WITH ... | DEFAULT VALUES | SET ...
// followed by an optional tail: ON CONFLICT ... / ON DUPLICATE KEY UPDATE ... / RETURNING ...
//
//   INSERT INTO t (
//     a,
//     b
//   )
//   VALUES
//     (1, 2),
//     (3, 4)
//   ON CONFLICT (a) DO NOTHING
//   RETURNING
//     a
function formatInsert(toks: Token[]): string | null {
  // Header up to INTO (INSERT IGNORE INTO, INSERT LOW_PRIORITY INTO ...). INTO is required: without
  // it (MySQL allows `INSERT t ...`) the target cannot be told from a modifier
  const into = toks.findIndex((t, idx) => idx > 0 && up(t) === "INTO");
  if (into < 0 || into > 3) return null;
  if (!toks.slice(1, into).every((t) => t.type === "word")) return null;
  const header = upperWords(toks.slice(0, into + 1));

  // Target: everything up to the column list or the source
  const isSourceStart = (i: number): boolean => {
    const w = wordUpAt(toks, i);
    return (
      toks[i].text === "(" ||
      w === "VALUES" ||
      w === "SELECT" ||
      w === "WITH" ||
      w === "SET" ||
      (w === "DEFAULT" && wordUpAt(toks, i + 1) === "VALUES")
    );
  };
  let i = into + 1;
  const targetStart = i;
  while (i < toks.length && !isSourceStart(i)) i++;
  const target = toks.slice(targetStart, i);
  if (target.length === 0 || i >= toks.length) return null;
  let out = header + " " + renderInline(target);

  // Column list
  if (toks[i].text === "(") {
    const close = closingParen(toks, i);
    if (close < 0) return null;
    const cols = toks.slice(i + 1, close);
    // `INSERT INTO t (SELECT ...)` is a source in parentheses, not a column list: leave it
    const first = up(cols[0]);
    if (cols.length === 0 || first === "SELECT" || first === "WITH") return null;
    out += " (\n" + renderCommaList(cols) + "\n)";
    i = close + 1;
    if (i >= toks.length) return null;
  }

  // Tail clauses. ON alone is a join condition inside a SELECT source, so only the two-word forms
  const isTailStart = (k: number): boolean => {
    const w = wordUpAt(toks, k);
    if (w === "RETURNING") return isReturningClause(toks, k);
    if (w !== "ON") return false;
    const w2 = wordUpAt(toks, k + 1);
    return w2 === "CONFLICT" || w2 === "DUPLICATE";
  };
  const tailStart = findTopLevel(toks, i, isTailStart);
  const source = toks.slice(i, tailStart);
  if (source.length === 0) return null;

  const sourceWord = up(source[0]);
  if (sourceWord === "VALUES") {
    const rows = renderCommaList(source.slice(1));
    if (!rows) return null;
    out += "\nVALUES\n" + rows;
  } else if (sourceWord === "SELECT" || sourceWord === "WITH") {
    const inner = formatStatement(source);
    if (inner === null) return null;
    out += "\n" + inner;
  } else if (sourceWord === "SET") {
    // MySQL: INSERT INTO t SET a = 1, b = 2
    out += "\nSET\n" + renderCommaList(source.slice(1));
  } else {
    // DEFAULT VALUES. Anything after the two words is not something this grammar knows
    if (source.length !== 2) return null;
    out += "\nDEFAULT VALUES";
  }

  // Tail: one clause per line. RETURNING lists its columns; the conflict clause stays on one line
  let k = tailStart;
  while (k < toks.length) {
    const next = findTopLevel(toks, k + 1, isTailStart);
    const clause = toks.slice(k, next);
    if (up(clause[0]) === "RETURNING") {
      out += "\nRETURNING\n" + renderCommaList(clause.slice(1));
    } else {
      out += "\n" + renderConflictClause(clause);
    }
    k = next;
  }
  return out;
}

// Formats one statement (no surrounding comments, no trailing semicolon). The grammar is picked
// from the first word. Returns null if it cannot be formatted.
function formatStatement(toks: Token[]): string | null {
  switch (up(toks[0])) {
    case "SELECT":
      return formatClauses(toks, "select");
    case "WITH":
      return formatWith(toks);
    case "UPDATE":
      return formatClauses(toks, "update");
    case "DELETE":
      return formatClauses(toks, "delete");
    case "INSERT":
      return formatInsert(toks);
    default:
      return null;
  }
}

// The core of formatting. Returns null if it cannot be formatted.
const ATOMS = new Set<TokType>(["word", "number", "string"]);

// Punctuation that may touch other punctuation without forming an operator with it
const SEPARATORS = new Set(["(", ")", ",", ";", ".", "[", "]"]);

// Operators that are complete on their own, so a `-` / `+` written right after one is a sign
const SIGN_MAY_FOLLOW = new Set(["=", "<", ">", "<=", ">=", "<>", "!=", "*", "/", "%", "+", "-", "||"]);

// Whether the text holds something this tokenizer does not model well enough to move whitespace
// around it. `raw` is the token sequence including whitespace tokens. sameTokens cannot catch these:
// it compares the same (wrong) tokens on both sides.
function unsafeToLayOut(raw: Token[], dialect?: SqlDialect): boolean {
  let depth = 0;
  let writes = false;
  let bracket = false;
  for (let i = 0; i < raw.length; i++) {
    const t = raw[i];
    const next = raw[i + 1];
    // Words, numbers and literals written without a space between them are one token in some
    // dialect that this tokenizer split (X'41', E'..', U&'..', _utf8'..', MySQL 0b101); a space in
    // between makes it something else. T-SQL N'..' is already one token
    if (next && ATOMS.has(t.type) && ATOMS.has(next.type)) return true;
    if (t.type === "string") {
      // PostgreSQL joins string literals separated by a newline ('a'\n'b' = 'ab'); on one line
      // the same text is a syntax error
      if (next?.type === "ws" && next.text.includes("\n") && raw[i + 2]?.type === "string") return true;
      // Whether a backslash escapes the closing quote depends on the engine (MySQL: yes; SQLite,
      // PostgreSQL, SQL Server: no). A wrong guess moves the end of the string, and with it what is
      // code and what is a comment
      if (t.text[0] !== "[" && t.text.includes("\\")) return true;
      continue;
    }
    if (t.type === "word") {
      // Dollar-quoted string ($$...$$ / $tag$...$tag$, PostgreSQL / DuckDB): read as plain words,
      // so the whitespace inside the literal would be rewritten
      if (/\$[^$]*\$/.test(t.text)) return true;
      const w = t.text.toUpperCase();
      if (w === "UPDATE" || w === "DELETE" || w === "INSERT") writes = true;
      continue;
    }
    if (t.type !== "punct") continue;
    if (t.text === "(") depth++;
    else if (t.text === ")") {
      depth--;
      if (depth < 0) return true;
    } else if (t.text === "[") bracket = true;
    // Named parameter (:name, queryParams.ts), host variables, and @local / @@global variables
    // (T-SQL, MySQL): `: name` / `@ @ SPID` are not the same thing
    if ((t.text === ":" || t.text === "@") && next && next.type !== "ws") return true;
    // Numbered / prefixed placeholders and names the tokenizer splits (SQLite `?1`, `$1` where `$`
    // is not a word character, T-SQL `#temp`): the prefix must touch what follows. A bare `?` is
    // followed by whitespace or a separator and stays formattable
    if ((t.text === "?" || t.text === "$" || t.text === "#") && next && ATOMS.has(next.type)) return true;
    // U&'d!0061ta' / U&"d!0061ta" (PostgreSQL Unicode escapes): the prefix must touch the quote
    if (t.text === "&" && next?.type === "string") return true;
    // Two symbols written together that the tokenizer split may be one operator it does not know
    // (T-SQL `+=`, PostgreSQL `<->`, `&&`, `!~`, `@>` ...); a space between them breaks it. Brackets,
    // commas and dots are separators. A sign after a comparison or arithmetic operator (`=-1`,
    // `*-1`) is two tokens anyway; after anything else it may be part of the operator
    // (PostgreSQL `?-`, `@-@`, `|+|` ...)
    if (
      next?.type === "punct" &&
      !SEPARATORS.has(t.text) &&
      !SEPARATORS.has(next.text) &&
      !((next.text === "-" || next.text === "+") && SIGN_MAY_FOLLOW.has(t.text))
    ) {
      return true;
    }
  }
  // Unbalanced parentheses: the statement is not finished, clause boundaries are a guess
  if (depth !== 0) return true;
  // SQLite / MySQL-compatible bracket identifiers ([a-b]) are not lexed outside T-SQL (there `[` is
  // also the array subscript), so spacing inside would rename the column. In a SELECT that is an
  // error at worst; in a write statement it can hit another column
  if (bracket && writes && dialect !== "mssql") return true;
  return false;
}

function tryFormat(sql: string, dialect?: SqlDialect): string | null {
  const raw = tokenize(sql, dialect);
  if (unsafeToLayOut(raw, dialect)) return null;
  let toks = raw.filter((t) => t.type !== "ws");
  if (toks.length === 0) return null;
  markNames(toks);
  if (dialect === "mssql") markNonReservedInWrites(toks);

  // Do not format when line comments are present, for safety (to avoid code being
  // commented out by a broken layout)
  if (toks.some((t) => t.type === "lineComment")) return null;

  // Leading and trailing block comments are set aside and kept as is before and after
  const preamble: Token[] = [];
  while (toks.length && toks[0].type === "blockComment") {
    preamble.push(toks.shift() as Token);
  }
  const postamble: Token[] = [];
  while (toks.length && toks[toks.length - 1].type === "blockComment") {
    postamble.unshift(toks.pop() as Token);
  }

  // Trailing semicolon
  let semi = false;
  if (toks.length && toks[toks.length - 1].text === ";") {
    semi = true;
    toks.pop();
  }
  if (toks.length === 0) return null;

  // Do not format multiple statements (a top-level ; in the middle)
  {
    let d = 0;
    for (const t of toks) {
      if (t.text === "(") d++;
      else if (t.text === ")") d--;
      else if (t.text === ";" && d === 0) return null;
    }
  }

  const body = formatStatement(toks);
  if (body === null) return null;

  let out = body;
  if (semi) out += ";";

  const pre = preamble.map((t) => t.text).join("\n");
  const post = postamble.map((t) => t.text).join("\n");
  if (pre) out = pre + "\n" + out;
  if (post) out = out + "\n" + post;
  return out;
}

// Formats an SQL string and returns it. Returns the original if it cannot be formatted or might be broken.
// dialect only covers lexical differences (see SqlDialect). When omitted: standard SQL + MySQL style.
export function formatSql(sql: string, dialect?: SqlDialect): string {
  try {
    const formatted = tryFormat(sql, dialect);
    if (formatted === null) return sql;
    // Safety net: if the token sequence has changed, discard the formatting and return the original
    if (!sameTokens(sql, formatted, dialect)) return sql;
    return formatted;
  } catch {
    return sql;
  }
}
