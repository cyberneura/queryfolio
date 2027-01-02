import { Channel, invoke } from "@tauri-apps/api/core";
import type { FinishedQuery } from "./queryNotify";

/// SSH tunnel info (secrets excluded. Corresponds to config::SshTunnelInfo in the backend)
export interface SshTunnelInfo {
  host: string;
  port: number;
  user: string;
  /// Host alias in ~/.ssh/config (in system ssh delegation mode). null in libssh2 mode
  ssh_config: string | null;
}

/// Engine capability declaration (corresponds to engines::EngineCapabilities in the backend).
/// The UI decides what to show by these flags, not by engine name.
export interface EngineCapabilities {
  /// Syntax highlighting language of the editor
  editor_language: "sql" | "redis" | "es";
  /// Extension of query files (without the dot)
  file_extension: string;
  /// Whether listing / switching schemas (databases) is supported
  supports_schemas: boolean;
  /// Whether the schema browser (TABLES pane) is supported
  supports_tables: boolean;
  /// Whether tables can only be listed once a database is chosen (mysql / postgres / mssql).
  /// With no active schema, the TABLES pane lists the databases (SCHEMAS) instead
  tables_need_schema: boolean;
  supports_explain: boolean;
  supports_format: boolean;
  /// Whether cell editing in the result grid (UPDATE generation) is supported
  supports_editable_cells: boolean;
  /// Whether AI features (SQL generation / explanation) are supported
  supports_ai: boolean;
  /// Whether the database / tables can be dumped (mysqldump / pg_dump)
  supports_dump: boolean;
  /// Whether the PROCESS LIST pane is supported (mysql / postgres)
  supports_process_list: boolean;
  /// Manual transactions (Auto / Manual in the editor toolbar; mysql / postgres / sqlite)
  supports_manual_transaction: boolean;
  /// The TABLES slot is a key browser instead (KEYS; redis, CYBERNEURA-DEV-1587)
  supports_key_browser: boolean;
  /// Whether `\d+ <table>` (indexes, foreign keys, CREATE statement) is supported
  supports_table_definition: boolean;
}

export interface ConnectionInfo {
  name: string;
  description: string | null;
  engine: string;
  has_ssh_tunnel: boolean;
  /// Host to connect to (null if not set)
  host: string | null;
  /// Port to connect to (null if not set)
  port: number | null;
  /// User to connect as (null if not set)
  user: string | null;
  schema: string | null;
  /// SSH tunnel info (secrets excluded). null if no tunnel is used
  ssh_tunnel: SshTunnelInfo | null;
  readonly: boolean;
  /// A connection that is allowed to run dangerous statements (UPDATE/DELETE without WHERE, DROP/TRUNCATE).
  /// Even when true, confirmation is requested before running
  allow_dangerous_statements: boolean;
  /// Display group name in the connection list (null if not in a group)
  group_name: string | null;
  /// Color marking the connection (its own or its group's; validated and normalized by the
  /// backend: a CSS color name or #rrggbb / #rgb). null when neither is set
  color: string | null;
  /// Whether the password is fetched with password_command (neither the command nor its
  /// output is passed to the frontend)
  password_from_command: boolean;
  /// Effective TLS mode of SQL engines (mysql / postgres).
  /// disable / prefer may downgrade to plaintext (prefer is sqlx's default).
  /// null for other engines
  sql_ssl_mode: string | null;
  /// Engine capability declaration (used to decide what the UI shows)
  capabilities: EngineCapabilities;
}

export interface QueryResult {
  columns: string[];
  rows: unknown[][];
  row_count: number;
  affected_rows: number | null;
  truncated: boolean;
  applied_limit: number | null;
  elapsed_ms: number;
  /// The switch target when the active schema was switched with `\c` (null otherwise)
  switched_schema: string | null;
  /** SQLite only: indexes of the columns where some cell was a BLOB (absent when none). */
  binary_columns?: number[];
  /// Columns whose shown value cannot name a row through a literal (JSON, arrays, floats,
  /// binary, ...; QueryResult.key_unsafe_columns). A key in one of them is not usable.
  key_unsafe_columns?: number[];
}

/// One entry of the query execution history (corresponds to history::HistoryEntry in the backend)
export interface QueryHistoryEntry {
  /// Execution time (ISO 8601)
  time: string;
  sql: string;
  /// Active schema (database) at execution time
  schema: string | null;
  /// Number of rows fetched or affected (null on failure)
  row_count: number | null;
  elapsed_ms: number;
  success: boolean;
  /// Set when a safety guard stopped the statement before it ran (absent otherwise)
  blocked?: "readonly" | "dangerous";
}

/// Table / view info (corresponds to schema_info::TableInfo in the backend)
export interface TableInfo {
  /// Table name (without schema qualification)
  name: string;
  /// Owning schema name (PostgreSQL only. null for MySQL / SQLite)
  schema: string | null;
  /// "table" or "view"
  kind: string;
  /// Qualified name that can be embedded in SQL. Use this value for the table argument of
  /// listColumns and for insertion into the editor
  qualified_name: string;
}

/// Column info (corresponds to schema_info::ColumnInfo in the backend)
export interface ColumnInfo {
  name: string;
  data_type: string;
  nullable: boolean;
}

/// AI settings info (corresponds to ai::AiInfo in the backend). api_key is not included
export interface AiInfo {
  configured: boolean;
  /// Model name in use (empty string if not set)
  model: string;
}

export interface ConfigInfo {
  config_path: string;
  config_exists: boolean;
  source: string;
  sqlfiles_dir: string;
}

export const getConnections = () =>
  invoke<ConnectionInfo[]>("get_connections");

export const resetConnections = () => invoke<void>("reset_connections");

export type QueryPhase = "connecting" | "running";
export type QueryPhaseListener = (phase: QueryPhase) => void;

const invokeWithQueryPhase = <T>(
  command: string,
  args: Record<string, unknown>,
  onPhase?: QueryPhaseListener,
) => {
  const channel = onPhase ? new Channel<QueryPhase>(onPhase) : undefined;
  return invoke<T>(command, { ...args, onPhase: channel ?? null }).finally(() => {
    // A phase arriving after the result must not update a reused result tab.
    if (channel) {
      channel.onmessage = () => {};
    }
  });
};

/// writable is the state of the Writable switch (unspecified / false means read-only, the safe side).
/// For a config connection with readonly: true, writes are rejected regardless of writable.
/// If applyDefaultLimit is false, the default_limit from the config is not added automatically
/// (to get all rows for Copy / Export). When omitted, it is added as before.
/// logRefetch is the Run and Log re-fetch (CYBERNEURA-DEV-1167): no default_limit, cancellable as
/// the connection's running query, always read-only (the agent guard, whatever writable says),
/// and refused when the active schema is no longer expectedSchema.
/// fullFetch is the Copy / Export re-fetch (CYBERNEURA-DEV-1572), required with
/// applyDefaultLimit = false: refused with SCHEMA_CHANGED_ERROR_MESSAGE (outputRefetch.ts) when
/// the active schema is no longer expectedSchema.
export const runQuery = (
  connection: string,
  sql: string,
  maxRows?: number,
  writable?: boolean,
  applyDefaultLimit?: boolean,
  logRefetch?: { expectedSchema: string | null },
  transaction?: number | null,
  fullFetch?: { expectedSchema: string | null },
  onPhase?: QueryPhaseListener,
  /// Re-run: refused (AppError::SchemaChanged) when the active database is not this one
  rerun?: { expectedSchema: string | null },
  /// A run shown in a result tab, labelled with this database: refused the same way when
  /// another one is active (switched while the run was getting a connection, CYBERNEURA-DEV-1718)
  display?: { expectedSchema: string | null },
) =>
  invokeWithQueryPhase<QueryResult>("run_query", {
    connection,
    sql,
    maxRows,
    writable,
    applyDefaultLimit,
    logRefetch: logRefetch ?? null,
    transaction: transaction ?? null,
    fullFetch: fullFetch ?? null,
    rerun: rerun ?? null,
    display: display ?? null,
  }, onPhase);

/// Start a manual transaction on the connection (CYBERNEURA-DEV-1398) and return its id. The
/// backend holds one pooled connection for it, and every run_query of the connection then runs
/// on that session. Returns the open one's id if the connection already has one
export const beginTransaction = (connection: string) =>
  invoke<number>("begin_transaction", { connection });

/// Commit (commit = true) or roll back the connection's manual transaction. The transaction
/// ends either way, also when this rejects (the backend closes its connection)
export const endTransaction = (connection: string, transaction: number, commit: boolean) =>
  invoke<void>("end_transaction", { connection, transaction, commit });

export interface OpenTransaction {
  connection: string;
  id: number;
}

/// Every open manual transaction (the backend's state is the source of truth: a disconnect or a
/// discarded pool ends one without the frontend asking)
export const listTransactions = () => invoke<OpenTransaction[]>("list_transactions");

/// Tell the backend how many changes of the result grid are waiting for Submit (it asks before
/// quitting and does not restart for an update while there are any)
export const setPendingChangeCount = (count: number) =>
  invoke<void>("set_pending_change_count", { count });

/// Answer the backend's `save-before-leaving` request `id` with the files that could not be saved
export const answerLeaveRequest = (id: number, unsaved: string[]) =>
  invoke<void>("answer_leave_request", { id, unsaved });

/// The start of the backend's AppError::TransactionEnded: run_query was given a transaction id
/// that is no longer open, and ran nothing
export const TRANSACTION_ENDED_ERROR_PREFIX =
  "The manual transaction on this connection is no longer open";

/// Request cancellation of the query running on a connection. false if nothing is running.
/// The cancelled run_query returns with an error of CANCELLED_ERROR_MESSAGE.
export const cancelQuery = (connection: string) =>
  invoke<boolean>("cancel_query", { connection });

/// The string returned by the backend's AppError::Cancelled (for detecting cancellation)
export const CANCELLED_ERROR_MESSAGE = "Query cancelled";
/// The user's Reconnect ended the run (AppError::ConnectionReset in the backend)
export const CONNECTION_RESET_ERROR_MESSAGE =
  "The connection was reset by Reconnect. A statement already sent may or may not have completed.";

/// Whether the run was stopped by the user rather than failed
export const isStoppedByUser = (message: string): boolean =>
  message === CANCELLED_ERROR_MESSAGE || message === CONNECTION_RESET_ERROR_MESSAGE;

/// Returns the reason if it is a dangerous statement (UPDATE/DELETE without WHERE, DROP/TRUNCATE)
/// that the backend would run (allow_dangerous_statements, or the marker above the statement),
/// otherwise null. Decides whether confirmation is needed before running.
export const checkDangerousStatement = (connection: string, sql: string) =>
  invoke<string | null>("check_dangerous_statement", { connection, sql });

/// Returns whether it is OK to run the SQL again to re-fetch all rows for Copy / Export.
/// Only statements judged read-only return true, so a statement with writes is never run twice.
export const canRerunForOutput = (connection: string, sql: string) =>
  invoke<boolean>("can_rerun_for_output", { connection, sql });

/// What a Run and Log output file (`-- 📝 label out=<name>`) received
export interface RunLogFile {
  /// The name as written (trimmed)
  file_name: string;
  row_count: number;
  /// The result itself was cut (the re-fetch's row cap, or the backend's truncation)
  truncated: boolean;
}

/// Write a Run and Log output file into the connection's query folder from rows the frontend
/// already has (the displayed result was complete, or is not safe to run again). The backend
/// serializes it (CSV / JSON / TSV by extension)
export const writeRunLogOutput = (
  connection: string,
  fileName: string,
  result: QueryResult,
) =>
  invoke<RunLogFile>("write_run_log_output", {
    connection,
    fileName,
    rows: { columns: result.columns, rows: result.rows, truncated: result.truncated },
  });

/// Run a Run and Log statement again without default_limit (read-only, cancellable, refused if
/// the active schema is no longer expectedSchema) and write the whole result into its output
/// file in the backend, so the rows never pass through the WebView
export const runLogToFile = (
  connection: string,
  sql: string,
  fileName: string,
  expectedSchema: string | null,
  onPhase?: QueryPhaseListener,
) =>
  invokeWithQueryPhase<RunLogFile>("run_log_to_file", {
    connection,
    sql,
    fileName,
    expectedSchema,
  }, onPhase);

/// Returns the query execution history, newest first. search is a substring match on SQL (case-insensitive).
/// `schema` keeps entries whose recorded database contains it (case-insensitive)
export const listQueryHistory = (
  connection: string,
  search?: string,
  limit?: number,
  schema?: string,
) => invoke<QueryHistoryEntry[]>("list_query_history", { connection, search, schema, limit });

/// One row of the FILES pane (corresponds to query_files::QueryFileEntry in the backend)
export interface QueryFileEntry {
  /// File name (with extension)
  file_name: string;
  /// Last modified time (milliseconds since the UNIX epoch). null if unavailable
  modified_ms: number | null;
  /// File size (bytes)
  size: number;
}

/// List of a connection's query files (descending by modified time = most recently edited first)
export const listQueryFiles = (connection: string) =>
  invoke<QueryFileEntry[]>("list_query_files", { connection });

/// One hit of the query file search (corresponds to query_files::FileSearchHit in the backend)
export interface FileSearchHit {
  /// Connection whose folder holds the file
  connection: string;
  /// File name of the hit (with extension. .sql / .redis / .es)
  file_name: string;
  /// Whether the file name matched the query
  name_match: boolean;
  /// The first line whose contents matched (for preview. null for name matches, whose
  /// contents are not read)
  content_preview: string | null;
}

/// A message of the query file search, in the order the backend sent it
export type FileSearchMessage =
  | { kind: "hits"; hits: FileSearchHit[] }
  /// The search ran to the end (never sent for a superseded or cancelled search)
  | { kind: "done" };

/// Search ids must keep growing (the backend drops an id older than one it has seen), so the
/// counter lives here and not in the modal, which is mounted per use. It starts from the clock
/// because the backend outlives a reload of the page
let fileSearchSeq = Date.now();
export const nextFileSearchId = () => ++fileSearchSeq;

/// Search the query files of every connection by file name and contents (case-insensitive
/// substring match). Hits arrive on `onMessage` as they are found: every file name match
/// first, then content matches. `firstConnection` is searched first.
export const searchAllQueryFiles = (
  searchId: number,
  query: string,
  firstConnection: string | null,
  onMessage: (message: FileSearchMessage) => void,
) => {
  const channel = new Channel<FileSearchMessage>();
  channel.onmessage = onMessage;
  return invoke<void>("search_all_query_files", {
    searchId,
    query,
    firstConnection,
    onMessage: channel,
  });
};

/// Stop the running query file search (pass a new id from nextFileSearchId)
export const cancelQueryFileSearch = (searchId: number) =>
  invoke<void>("cancel_query_file_search", { searchId });

export const readQueryFile = (connection: string, fileName: string) =>
  invoke<string>("read_query_file", { connection, fileName });

/// Returns the absolute path of a query file (for "Copy full path" in FilesPane).
export const queryFilePath = (connection: string, fileName: string) =>
  invoke<string>("query_file_path", { connection, fileName });

export const writeQueryFile = (
  connection: string,
  fileName: string,
  content: string,
) => invoke<void>("write_query_file", { connection, fileName, content });

/// Write with optimistic locking. Writes only when expectedBase matches the current contents on disk.
/// Returns true if written, false if nothing was written because it was changed outside the app.
export const writeQueryFileIfUnchanged = (
  connection: string,
  fileName: string,
  content: string,
  expectedBase: string,
) =>
  invoke<boolean>("write_query_file_if_unchanged", {
    connection,
    fileName,
    content,
    expectedBase,
  });

export const createQueryFile = (connection: string, fileName: string) =>
  invoke<string>("create_query_file", { connection, fileName });

export const deleteQueryFile = (connection: string, fileName: string) =>
  invoke<void>("delete_query_file", { connection, fileName });

export const renameQueryFile = (
  connection: string,
  oldName: string,
  newName: string,
) => invoke<string>("rename_query_file", { connection, oldName, newName });

/// Move a query file to another connection's folder (drag & drop from FILES to
/// CONNECTIONS). Returns the file name after the move.
/// The backend rejects a move between engines whose query file extensions differ.
export const moveQueryFile = (
  fromConnection: string,
  toConnection: string,
  fileName: string,
) =>
  invoke<string>("move_query_file", { fromConnection, toConnection, fileName });

export const listSchemas = (connection: string) =>
  invoke<string[]>("list_schemas", { connection });

export const setActiveSchema = (connection: string, schema: string) =>
  invoke<void>("set_active_schema", { connection, schema });

export const getActiveSchema = (connection: string) =>
  invoke<string | null>("get_active_schema", { connection });

/// Discard the pool / SSH tunnel of the given connection (called when all editor tabs are closed).
/// The connection settings remain, and it is re-established automatically the next time it is needed
/// (opening a file / schema browser / query).
export const disconnect = (connection: string) =>
  invoke<void>("disconnect", { connection });

export type ConnectionStatus =
  | "connecting" | "connected" | "disconnected" | "last_connected" | "unknown";

export const connectionStatus = (connection: string) =>
  invoke<ConnectionStatus>("connection_status", { connection });

export type ReconnectMode = "manual" | "after_cancellation" | "cancelled_while_connecting";

/// Returns whether a connection was opened.
export const reconnect = (connection: string, mode: ReconnectMode) =>
  invoke<boolean>("reconnect", { connection, mode });

/// Returns the list of tables / views. refresh = true discards the cache and re-fetches.
export const listTables = (connection: string, refresh?: boolean) =>
  invoke<TableInfo[]>("list_tables", { connection, refresh });

/// One key of the Redis KEYS pane (CYBERNEURA-DEV-1587)
export interface RedisKeyInfo {
  /// The key for display (invalid UTF-8 replaced)
  key: string;
  /// The key as one argument of an editor line (quoted / escaped when needed)
  arg: string;
  /// TYPE reply: string / hash / list / set / zset / stream, or a module type
  type: string;
  /// Seconds to live; null = no expiry
  ttl: number | null;
}

export interface RedisKeyPage {
  keys: RedisKeyInfo[];
  /// Where the next page starts; "0" = everything has been read
  cursor: string;
}

/// One page of keys matching pattern (SCAN MATCH) from cursor ("0" = the start), on the
/// connection's current database. Sends only SCAN / TYPE / TTL (works with Writable off)
export const scanRedisKeys = (connection: string, cursor: string, pattern: string) =>
  invoke<RedisKeyPage>("scan_redis_keys", { connection, cursor, pattern });

/// Returns the column list of a table. Pass TableInfo.qualified_name as table.
export const listColumns = (connection: string, table: string) =>
  invoke<ColumnInfo[]>("list_columns", { connection, table });

/// Returns a map of table name -> column name list (for SQL completion).
/// With refresh = true the backend discards its cache for the active schema first (after a DDL).
export const getSchemaMap = (connection: string, refresh = false) =>
  invoke<Record<string, string[]>>("get_schema_map", { connection, refresh });

/// One column of a process row as returned by the server (for the detail view)
export interface ProcessField {
  name: string;
  value: string | null;
}

/// One server process / session (SHOW FULL PROCESSLIST / pg_stat_activity), normalized
export interface ProcessInfo {
  id: string;
  user: string | null;
  host: string | null;
  db: string | null;
  /// MySQL Command / PostgreSQL state (or backend_type for background processes)
  command: string | null;
  /// Seconds in the current state
  time_secs: number | null;
  /// MySQL State / PostgreSQL wait event
  state: string | null;
  /// The statement being run
  info: string | null;
  /// Not using the server (Sleep / idle / background). Hidden by default
  idle: boolean;
  /// Ids of the sessions this one is waiting on for a lock (empty when not waiting, or when the
  /// server does not tell). An id may not be in the list
  blocked_by: string[];
  fields: ProcessField[];
}

/// Returns the server's process list, busiest first. Works while a query is running on the
/// same connection (it uses another pooled connection)
export const listProcesses = (connection: string) =>
  invoke<ProcessInfo[]>("list_processes", { connection });

/// What to do to another session from the PROCESS LIST pane (CYBERNEURA-DEV-1399)
export type ProcessAction = "cancel_query" | "kill_connection";

/// Cancels another session's statement (MySQL KILL QUERY / PostgreSQL pg_cancel_backend) or
/// closes its connection (KILL / pg_terminate_backend). Refused on a config readonly connection and
/// while `writable` (the Writable switch) is false. Resolves to false when PostgreSQL reports it did
/// not signal the process (it was already gone)
export const signalProcess = (
  connection: string,
  id: string,
  action: ProcessAction,
  writable: boolean,
) => invoke<boolean>("signal_process", { connection, id, action, writable });

/// Returns the column names that make up the table's primary key (for cell editing in the result grid).
/// An empty array for a table with no primary key.
export const getPrimaryKeys = (connection: string, table: string) =>
  invoke<string[]>("get_primary_keys", { connection, table });

/// A single-column foreign key (corresponds to schema_info::ForeignKeyInfo)
export interface ForeignKeyInfo {
  column: string;
  /// Schema / database of the referenced table (null for the main SQLite database)
  ref_schema: string | null;
  ref_table: string;
  ref_column: string;
}

/// Returns the single-column foreign keys of a table (MySQL / PostgreSQL / SQLite; empty for
/// the other engines). For following a reference from a result cell (CYBERNEURA-DEV-1319).
export const getForeignKeys = (connection: string, table: string) =>
  invoke<ForeignKeyInfo[]>("get_foreign_keys", { connection, table });

/// Apply the result grid's pending changes (UPDATE / DELETE / INSERT) in a single transaction.
/// writable means the same as in runQuery (false is read-only).
/// Returns the total number of affected rows. Refused with SCHEMA_CHANGED_ERROR_MESSAGE
/// (outputRefetch.ts), applying nothing, when the active schema is not expectedSchema.
export const runStatements = (
  connection: string,
  statements: string[],
  writable: boolean,
  expectedSchema: string | null,
) =>
  invoke<number>("run_statements", { connection, statements, writable, expectedSchema });

/// Coding agent settings (corresponds to agent::AgentInfo in the backend)
export interface AgentInfo {
  /// null when no agent is configured (the chat pane uses the built-in assistant)
  provider: "claude" | "codex" | null;
  provider_name: string | null;
  auto_accept_edits: boolean;
}

/// Returns the coding agent settings. Rejects if the `agent:` section is invalid.
export const getAgentInfo = () => invoke<AgentInfo>("get_agent_info");

/// Run the configured agent once in the connection's agent directory with `prompt` and return
/// its final message (the inline AI field above the editor). The agent may edit files there
/// (Claude Code has only its file tools; Codex is confined by its workspace-write sandbox).
/// Rejects with CANCELLED_ERROR_MESSAGE when cancelled by runId.
export const agentRunOnce = (runId: string, connection: string, prompt: string) =>
  invoke<{ output: string; cwd: string }>("agent_run_once", { runId, connection, prompt });

export const agentCancelOnce = (runId: string) =>
  invoke<void>("agent_cancel_once", { runId });

/// Report a finished run of the result-tab path (CYBERNEURA-DEV-1480). The backend shows an OS
/// notification when it took at least `notify_long_query_seconds` and the window is in the
/// background; resolves to whether it did. Only counts and the connection name are sent.
export const notifyQueryFinished = (query: FinishedQuery) =>
  invoke<boolean>("notify_query_finished", { query });

/// Returns the AI settings info. configured: false if there is no `ai:` section.
/// Rejects if the section exists but is invalid (unknown provider, etc.).
export const getAiInfo = () => invoke<AiInfo>("get_ai_info");

/// Generate SQL from a natural-language instruction and return it (does not run it).
export const aiGenerateSql = (connection: string, instruction: string) =>
  invoke<string>("ai_generate_sql", { connection, instruction });

/// Answer of "Fix with AI". `sql` is null when changing the SQL is not the solution
/// (e.g. a statement refused by a guard of the app).
export interface SqlFix {
  explanation: string;
  sql: string | null;
}

/// Explain the error of a failed statement and suggest a fixed SQL if there is one (does not run it).
export const aiFixSql = (
  connection: string,
  sql: string,
  errorMessage: string,
  writable: boolean,
) =>
  invoke<SqlFix>("ai_fix_sql", { connection, sql, errorMessage, writable });

/// Build and return SQL with the engine-specific EXPLAIN prefix
/// (does not run it). Statements other than SELECT / WITH are rejected.
export const buildExplainSql = (connection: string, sql: string) =>
  invoke<string>("build_explain_sql", { connection, sql });

/// Have the AI explain the EXPLAIN execution plan and return Markdown text.
export const aiExplainPlan = (
  connection: string,
  sql: string,
  planText: string,
) => invoke<string>("ai_explain_plan", { connection, sql, planText });

/// Have the AI explain the SQL statement at the cursor in plain terms and return Markdown text
/// (does not run it).
export const aiExplainSql = (connection: string, sql: string) =>
  invoke<string>("ai_explain_sql", { connection, sql });

/// One turn of the AI chat (corresponds to ai::ChatTurn in the backend).
/// role is only "user" / "assistant" (the backend builds system).
export interface ChatTurn {
  role: "user" | "assistant";
  content: string;
}

/// Record of a tool call executed by the AI agent
/// (corresponds to ai::ChatToolCall in the backend).
export interface ChatToolCall {
  name: string;
  /// The SQL that was run (the raw arguments if parsing the arguments failed)
  argument: string;
  ok: boolean;
  /// Summary of the result (row count / first line of the error message)
  summary: string;
}

/// Response of one AI chat round trip (corresponds to ai::ChatReply in the backend).
/// A failed round trip also returns in this shape instead of rejecting (so that queries
/// executed partway are not hidden). If error is non-null it failed, and content is empty.
export interface ChatReply {
  content: string;
  tool_calls: ChatToolCall[];
  error: string | null;
}

/// Run one round trip of the AI chat (agent). The conversation history is sent as is every time,
/// and the backend builds the system prompt and runs the tool-execution loop.
/// The agent can run only read-only SQL.
/// requestId is the round-trip identifier numbered by the frontend (abort specifies this ID;
/// several round trips can run on the same connection, so the connection name alone cannot distinguish them).
export const aiChat = (
  connection: string,
  history: ChatTurn[],
  requestId: string,
) => invoke<ChatReply>("ai_chat", { connection, history, requestId });

/// Abort an AI chat agent round trip (stops the running query and does not let it
/// make the next model call or tool round trip). An ID can also be specified before ai_chat has
/// started running, in which case it is aborted at start.
/// Returns true if a running query was actually stopped.
export const cancelAiChat = (connection: string, requestIds: string[]) =>
  invoke<boolean>("cancel_ai_chat", { connection, requestIds });

/// The "open target" specified by a `queryfolio://open/<path>` deep link / CLI
/// (corresponds to router::OpenTarget in the backend).
export interface OpenTarget {
  /// Name of the connection the target file belongs to
  connection: string;
  /// File name to open (with extension. .sql / .redis)
  fileName: string;
}

/// Return value of frontend_ready (corresponds to LaunchResult in the backend).
export interface LaunchResult {
  /// Targets to open (those specified at launch + those that arrived while running)
  targets: OpenTarget[];
  /// Reason why resolving the launch-time target failed (shown in a toast)
  errors: string[];
}

/// Notifies that the frontend's listener registration is complete, and receives together the open
/// targets accumulated until then (launch-time deep link / CLI specification + those that arrived
/// while running) and the reason resolving the launch-time target failed. After the call, later
/// specifications arrive directly via the open-query-file event. Call it only once, right after registering the listener in onMount.
export const frontendReady = () => invoke<LaunchResult>("frontend_ready");

export const getConfigInfo = () => invoke<ConfigInfo>("get_config_info");

/// List of licenses of the dependency libraries bundled with the distribution (the body of THIRD-PARTY-NOTICES.txt).
export const getThirdPartyNotices = () => invoke<string>("third_party_notices");

/// Contents of the About dialog (about.rs, CYBERNEURA-DEV-1461).
export interface AboutInfo {
  name: string;
  /// The release version (tauri.conf.json)
  version: string;
  /// The build time in seconds since 1970 (UTC); shown in local time
  built_at: number;
  /// The local time zone's abbreviation at built_at from the OS's tzdata (`JST`); null on Windows
  zone: string | null;
}
export const getAboutInfo = () => invoke<AboutInfo>("about_info");

/// Create a template if config.yml does not exist. If created, returns its path.
export const ensureConfigFile = () =>
  invoke<string | null>("ensure_config_file");

/// Read the contents of config.yml for the config editor (creating the template first if it does not exist).
export const readConfigFile = () => invoke<string>("read_config_file");

/// Save from the config editor. Returns the path of the written file.
export const writeConfigFile = (content: string) =>
  invoke<string>("write_config_file", { content });

/// Result of add_file_connection. added = false means "a connection for the same file already existed"
/// (config.yml was not rewritten).
export type FileConnection = { name: string; added: boolean };

/// Append a connection for the chosen SQLite / DuckDB file to the servers of config.yml
/// (existing comments and order are preserved). Reloading is done by the caller.
export const addFileConnection = (path: string) =>
  invoke<FileConnection>("add_file_connection", { path });

/// The YAML config_override_command (read_command) returns.
/// can_save = config_override_write_command is set.
export type OverrideConfig = { yaml: string; can_save: boolean; read_command: string };

/// Run config_override_command and return the raw YAML obtained, for the override editor.
export const readOverrideConfigYaml = () =>
  invoke<OverrideConfig>("read_override_config_yaml");

/// Store the edited override YAML through config_override_write_command. `opened` is what
/// readOverrideConfigYaml returned; the save is refused if the stored text or the command that
/// reads it is different by now.
export const saveOverrideConfigYaml = (opened: OverrideConfig, content: string) =>
  invoke<void>("save_override_config_yaml", {
    readCommand: opened.read_command,
    original: opened.yaml,
    content,
  });

/// Character encoding on export. Default is UTF-8.
/// CP932 / EUC-JP can be chosen for tools such as Excel that do not assume UTF-8.
export type ExportEncoding = "utf-8" | "cp932" | "euc-jp";

/// In the result table's Export, write text (CSV/TSV/JSON) to the path chosen in the
/// native save dialog. The path is one the user explicitly selected.
export const writeExportFile = (
  path: string,
  contents: string,
  encoding: ExportEncoding = "utf-8",
) => invoke<void>("write_export_file", { path, contents, encoding });

/// Dump tool of a connection (corresponds to dump::DumpTool in the backend)
export type DumpTool = "mysqldump" | "pg_dump";

export interface DetectedDumpTool {
  path: string;
  /// First line of `--version` (null if it could not be run)
  version: string | null;
}

export interface DumpInfo {
  tool: DumpTool;
  /// Binaries found on this machine, the recommended one first
  tools: DetectedDumpTool[];
  /// Database dumped when the request names none (the active schema)
  default_database: string | null;
  via_ssh_tunnel: boolean;
}

export interface DumpTable {
  /// Owning schema (PostgreSQL), unquoted
  schema: string | null;
  /// Table name, unquoted
  name: string;
}

export interface DumpRequest {
  toolPath: string;
  database: string | null;
  table: DumpTable | null;
  content: "all" | "schema" | "data";
  format: "plain" | "custom";
  singleTransaction: boolean;
  routines: boolean;
  addDrop: boolean;
  noOwner: boolean;
  extraArgs: string;
  outputPath: string;
}

export interface DumpOutcome {
  path: string;
  bytes: number;
  /// The tool's stderr on success (warnings). Empty if none
  warnings: string;
}

export interface DumpProgress {
  dumpId: string;
  bytes: number;
}

export const getDumpInfo = (connection: string) =>
  invoke<DumpInfo>("get_dump_info", { connection });

export const previewDumpCommand = (connection: string, request: DumpRequest) =>
  invoke<string>("preview_dump_command", { connection, request });

export const runDump = (
  connection: string,
  dumpId: string,
  request: DumpRequest,
) => invoke<DumpOutcome>("run_dump", { connection, dumpId, request });

export const cancelDump = (dumpId: string) =>
  invoke<boolean>("cancel_dump", { dumpId });

/// One message about a settings field (dotted key path such as `ai.model`).
export interface FieldMessage {
  field: string;
  message: string;
}

/// The local `ai:` section as the Settings window shows it. The API key itself never comes back.
export interface AiSettings {
  present: boolean;
  provider: string | null;
  model: string | null;
  base_url: string | null;
  tool_reasoning_effort: string | null;
  api_key_set: boolean;
}

/// The local `agent:` section as the Settings window shows it (settings.rs AgentSettings)
export interface AgentSettings {
  provider: string | null;
  directory: string | null;
  auto_accept_edits: boolean | null;
  /// Number of per-connection entries in `agent.directories` (edited in the text editor)
  directories: number;
}

/// Values of the general settings in the local config file (not the merged config).
export interface LocalSettings {
  default_limit: number | null;
  notify_long_query_seconds: number | null;
  sqlfiles_dir: string | null;
  config_override_command: string | null;
  ai: AiSettings;
  agent: AgentSettings;
  invalid: FieldMessage[];
}

/// Everything the Settings window shows (CYBERNEURA-DEV-1298, settings.rs). No secrets.
export interface GeneralSettingsView {
  config_path: string;
  editable: boolean;
  readonly_reason: string | null;
  has_comments: boolean;
  backup_path: string;
  backup_exists: boolean;
  local: LocalSettings;
  /// Dotted paths that config_override_command provides (read-only in the form)
  overridden: string[];
  override_error: string | null;
  effective_default_limit: number | null;
  effective_notify_long_query_seconds: number | null;
  effective_sqlfiles_dir: string | null;
  templates: { name: string; engine: string | null }[];
  folders: { connection: string; folder: string; explicit: boolean }[];
}

/// One field of a save: write the value, or remove the key (= back to the default).
/// A field that is absent from the patch is left as it is.
export type Change<T> = { op: "set"; value: T } | { op: "unset" };

export interface SettingsPatch {
  default_limit?: Change<number>;
  notify_long_query_seconds?: Change<number>;
  sqlfiles_dir?: Change<string>;
  config_override_command?: Change<string>;
  ai_provider?: Change<string>;
  ai_model?: Change<string>;
  ai_base_url?: Change<string>;
  ai_tool_reasoning_effort?: Change<string>;
  ai_api_key?: Change<string>;
  agent_provider?: Change<string>;
  agent_directory?: Change<string>;
  agent_auto_accept_edits?: Change<boolean>;
}

export type SaveOutcome =
  | { status: "saved"; path: string; changed: boolean; backup_created: string | null }
  | { status: "needs_comment_confirmation" };

export const getGeneralSettings = () =>
  invoke<GeneralSettingsView>("get_general_settings");

/// Save the Settings window's changes. With allowDropComments false, a file that has comments is
/// not written and `needs_comment_confirmation` comes back (ask the user, then save again).
export const saveGeneralSettings = (patch: SettingsPatch, allowDropComments: boolean) =>
  invoke<SaveOutcome>("save_general_settings", { patch, allowDropComments });

/// Run a config_override_command (saved or not) and return how many values it would override.
/// The values themselves are never returned.
export const testConfigOverrideCommand = (command: string) =>
  invoke<number>("test_config_override_command", { command });

/// Show config.yml in Finder / Explorer (same as Config > Reveal config folder).
export const revealConfigFile = () => invoke<void>("reveal_config_file");
