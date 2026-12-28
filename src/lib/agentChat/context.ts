/// What Queryfolio tells a coding agent with each message (CYBERNEURA-DEV-1354): which
/// connection the user is on, which query file is open, and the statement at the cursor, so
/// that "fix this query" needs no explanation. Pure functions; tested with node.
///
/// What is sent: the connection name, the engine, the active database, file paths, the SQL at
/// the cursor, and (first message only) table and column names and the Queryfolio skill. Never
/// sent: passwords, and no query results are added here (but the agent reads the query file,
/// and Run and Log writes results into it). Host and user names are not put into the prompt as
/// such, but the default query folder name is built from them (it is part of the file path), and
/// `_queryfolio.md` in that folder, which the agent can read, lists them.

export interface AgentEditorContext {
  /// Connection name as shown in the app
  connection: string;
  /// Engine name of the connection (mysql / postgres / ...)
  engine: string;
  /// Active database / schema (null when the connection has none selected)
  database: string | null;
  /// Absolute path of the query file open in the editor (null when no file is open)
  filePath: string | null;
  /// The statement at the cursor, or the selection (empty when there is none)
  statement: string;
  /// The editor holds changes that could not be saved, so the file on disk is behind it
  unsaved?: boolean;
}

/// Longest statement quoted in the context. The file itself is on disk for the agent to read
export const MAX_STATEMENT_CHARS = 4_000;

/// Budget of the table / column list in the first message of a conversation
export const MAX_SCHEMA_CHARS = 8_000;

const clip = (text: string, max: number): string =>
  text.length > max ? `${text.slice(0, max)}\n… (truncated)` : text;

/// A code fence longer than any backtick run in `text`, so that the text cannot close it
const fenceFor = (text: string): string => {
  let longest = 0;
  for (const run of text.match(/`+/g) ?? []) {
    longest = Math.max(longest, run.length);
  }
  return "`".repeat(Math.max(3, longest + 1));
};

/// `table(col, col)` lines for as many tables as fit the budget; the rest are counted
export const schemaSummary = (
  map: Record<string, string[]> | null,
  maxChars = MAX_SCHEMA_CHARS,
): string => {
  if (!map) {
    return "";
  }
  const tables = Object.keys(map);
  if (tables.length === 0) {
    return "";
  }
  const lines: string[] = [];
  let used = 0;
  let listed = 0;
  for (const table of tables) {
    const line = `${table}(${map[table].join(", ")})`;
    if (used + line.length + 1 > maxChars) {
      break;
    }
    lines.push(line);
    used += line.length + 1;
    listed += 1;
  }
  if (listed < tables.length) {
    lines.push(`… and ${tables.length - listed} more tables`);
  }
  return lines.join("\n");
};

const contextLines = (context: AgentEditorContext): string[] => {
  const lines = [
    `Connection: ${context.connection} (${context.engine})` +
      (context.database ? `, database: ${context.database}` : ""),
  ];
  lines.push(
    context.filePath
      ? `Query file open in the editor: ${context.filePath}`
      : "No query file is open in the editor.",
  );
  if (context.filePath && context.unsaved) {
    lines.push(
      "Warning: the editor has changes that could not be saved; the file on disk is older.",
    );
  }
  const statement = context.statement.trim();
  if (statement) {
    const clipped = clip(statement, MAX_STATEMENT_CHARS);
    const fence = fenceFor(clipped);
    lines.push("Statement at the cursor:", `${fence}sql`, clipped, fence);
  }
  return lines;
};

/// The text of a SKILL.md without its YAML frontmatter (which is for the tools that pick a skill)
export const skillBody = (file: string): string =>
  file.replace(/^---\r?\n[\s\S]*?\r?\n---\r?\n/, "").trim();

/// Where the linked files are when they could not be written to this machine
const SKILL_URL = "https://github.com/cyberneura/queryfolio/tree/main/skills/queryfolio";

/// The skill is written for an agent outside the app; the note in front of it says what is
/// different in the chat pane
const skillLines = (skill: string, skillDir: string | null): string[] => [
  "<queryfolio-skill>",
  "How Queryfolio works. The text below is also used by agents outside the app. You are in the",
  "app's own chat pane, so edit the query file that is open in the editor directly: you do not",
  "need `queryfolio write` / `queryfolio open` for it, and advice to prefer files that are not",
  "open does not apply.",
  skillDir
    ? `The files it links to are below ${skillDir}`
    : `The files it links to are below ${SKILL_URL}`,
  "",
  skill,
  "</queryfolio-skill>",
  "",
];

/// Repeated with every message: the skill is sent once, and an agent that compacts a long
/// conversation may drop it
const RUN_LOG_LINES = [
  "Run and Log: directly above every new statement you write, put the marker line",
  "`-- 📝 <short label>` (add `out=<name>.tsv` to the label when the result will be large).",
  "When the user runs that statement, Queryfolio writes the result below it as a",
  "`/* 🗒️ <label> <time> ... */` block; with `out=` the rows go to that file next to the query",
  "file and the block only names it. When the statement failed, the block has the line `(error)`",
  "and the error message instead. That is how you see query results: ask the user to run the",
  "statement and tell you when it is done, then read the file again. Marked statements must be",
  "run one at a time: running several selected statements together writes no results. When you",
  "only change an existing statement, add a marker only if you need its result. Do not delete",
  "existing result blocks.",
];

export interface ChatPromptExtras {
  /// The output of schemaSummary (first message of a conversation only)
  schema?: string;
  /// The output of skillBody (first message of a conversation only)
  skill?: string;
  /// Directory with the files of the skill (null: not available on this machine)
  skillDir?: string | null;
  /// The conversation's connection has an SQL editor, the only kind where Run and Log works
  runLog?: boolean;
}

/// The text sent to the chat agent for one user message. `context` is null when the
/// conversation's connection is not the selected one (a queued message sent after a switch);
/// the skill and the Run and Log rule do not depend on the editor, so they are sent anyway.
export const chatPrompt = (
  request: string,
  context: AgentEditorContext | null,
  { schema = "", skill = "", skillDir = null, runLog = false }: ChatPromptExtras = {},
): string => {
  const intro = skill ? skillLines(skill, skillDir) : [];
  if (!context && !runLog && !skillDir) {
    return [...intro, request].join("\n");
  }
  const lines = [
    ...intro,
    "<queryfolio-context>",
    "The user is working in Queryfolio, a SQL client. Edits to the open query file appear in",
    "its editor (already saved to disk; the user runs the SQL there, you cannot run it).",
    ...(runLog ? RUN_LOG_LINES : []),
    // Repeated for the same reason as the Run and Log rule
    ...(skillDir
      ? [
          "Before you answer about Queryfolio itself (features, connection settings), read",
          `${skillDir}/SKILL.md and the reference file it names.`,
        ]
      : []),
    ...(context ? contextLines(context) : []),
  ];
  if (schema) {
    lines.push("Tables (name(columns)):", schema);
  }
  lines.push("</queryfolio-context>", "", request);
  return lines.join("\n");
};

/// The prompt of a one-shot run from the inline AI field above the editor: the agent edits the
/// open query file as instructed, and its short final message is shown to the user.
export const oncePrompt = (
  instruction: string,
  context: AgentEditorContext,
  schema = "",
): string => {
  const lines = [
    "You are asked from the SQL editor of Queryfolio, a SQL client, to change the query file",
    "that is open there. Edit that file directly as instructed below (the editor reloads it).",
    "Do not run anything. When done, reply with one or two short sentences saying what you",
    "changed; that reply is shown to the user in a notification.",
    "",
    ...contextLines(context),
  ];
  if (schema) {
    lines.push("Tables (name(columns)):", schema);
  }
  lines.push("", "Instruction:", instruction.trim());
  return lines.join("\n");
};
