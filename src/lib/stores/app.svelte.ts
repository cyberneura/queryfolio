import { toast } from "svelte-sonner";
import { writeText } from "@tauri-apps/plugin-clipboard-manager";
import { ask } from "@tauri-apps/plugin-dialog";
import { SvelteMap } from "svelte/reactivity";
import * as api from "$lib/api";
import type { LoadedTables } from "$lib/searchItems";
import type {
  AiInfo,
  ChatToolCall,
  ChatTurn,
  ConnectionInfo,
  QueryResult,
} from "$lib/api";
import { merge3 } from "$lib/mergeText";
import { sessionStatementReason } from "$lib/batchSession";
import { resetConversations } from "$lib/agentChat/conversations.svelte";
import { oncePrompt, schemaSummary } from "$lib/agentChat/context";
import type { AgentEditorContext } from "$lib/agentChat/context";
import { changesSchema, sameSchemaMap } from "$lib/editor/sqlCompletion";
import {
  RUN_LOG_FETCH_MAX_ROWS,
  planRunLogWrite,
  runLogNeedsFullFetch,
} from "$lib/runLog";
import type { RunLogOutcome, RunTarget } from "$lib/runLog";
import {
  buildCycleOrder,
  forgetMru,
  stepCycleIndex,
  touchMru,
} from "$lib/editor/tabCycle";
import { buildEngineHelpContext } from "$lib/help";
import { parsePlanTree, planTreeToText } from "$lib/planTree";
import { isSchemaChangedError } from "$lib/outputRefetch";
import { pendingChangesLabel } from "$lib/pendingChanges";
import { rerunQuestion } from "$lib/rerunCheck";
import {
  RESTORE_TABS_KEY,
  SESSION_TABS_KEY,
  buildSession,
  parseSession,
  pickActive,
  planRestore,
  restoreEnabled,
  type SessionTab,
} from "$lib/sessionTabs";
import { saveBeforeLeaving } from "$lib/leave";
import type { TabEditorState } from "$lib/editor/tabState";
import { batchRunReport, singleRunReport, type FinishedQuery } from "$lib/queryNotify";

const AUTO_SAVE_DELAY_MS = 1000;

/// Interval (ms) for checking whether the open query file was changed outside the app.
const FILE_WATCH_INTERVAL_MS = 2500;
/// Interval for re-fetching the FILES pane list (modified time / size). External changes to files
/// that are not open, and rewrites with identical content (only mtime changes), cannot be detected
/// by comparing tab contents, so alongside the watcher ticks we also periodically re-fetch the list itself (CYBERNEURA-DEV-774)
const FILE_LIST_REFRESH_INTERVAL_MS = 10_000;

/// Maximum number of result tabs. When exceeded, the oldest tab that is neither pinned, running nor
/// holding pending changes is discarded.
const MAX_RESULT_TABS = 10;

/// State of one tab in the results pane. In addition to the result set, it keeps
/// "what was run, where, and when" so the tab can be re-executed.
export interface ResultTab {
  id: number;
  pinned: boolean;
  sql: string;
  connection: string;
  schema: string | null;
  /// Execution start time (epoch ms)
  executedAt: number;
  result: QueryResult | null;
  error: string | null;
  /// Execution was aborted by a cancel request (shown differently from an error)
  cancelled: boolean;
  /// What to show then (null: "Query cancelled")
  cancelMessage: string | null;
  running: boolean;
  phase: api.QueryPhase | null;
  /// Asking the AI for an error fix suggestion (spinner shown, prevents duplicate runs)
  fixing: boolean;
  /// Fix suggestion SQL returned by the AI (null if none). It is never run automatically;
  /// the user inserts it into the editor with Apply.
  fixSuggestion: api.SqlFix | null;
  /// Statements of a selection run one by one (null for a single statement). `sql` holds them all
  /// joined (display only) and `result` is the per-statement summary built on the frontend
  batch: string[] | null;
}

/// One message shown in the AI chat pane.
/// Only role / content are sent to the LLM; everything else is auxiliary information for display.
export interface ChatMessage {
  id: number;
  role: "user" | "assistant";
  content: string;
  /// Read queries the agent ran while producing this response (assistant only)
  toolCalls?: ChatToolCall[];
  /// Fetching the response failed (the error text goes in content and is shown in red)
  failed?: boolean;
}

/// Determines whether the tab's SQL comes from EXPLAIN (used to show the Analyze with AI button).
/// SQL built by the Explain button always starts with EXPLAIN, so we decide by matching
/// the leading keyword (a hand-typed EXPLAIN also qualifies).
export const isExplainSql = (sql: string): boolean =>
  sql.trimStart().toLowerCase().startsWith("explain");

/// One open editor tab. Tabs are global (across all connections) and lined up in a single row,
/// and each tab holds its own connection. Activating a tab switches to that connection
/// (engine / schema / completion / execution are all driven by the active tab's connection).
export interface EditorTab {
  id: number;
  connection: string;
  file: string;
  content: string;
  /// Whether there are unsaved edits (goes back to false on autosave)
  dirty: boolean;
  /// Content known to be on disk (on load = what was read, on save = what was written).
  /// Used to detect external changes (compare this value with the actual file) and as the base for the 3-way merge.
  diskContent: string;
  /// Whether an external change and the local unsaved edits are in a conflict that cannot be auto-merged.
  /// While true, autosave on "close", "quit the app", etc. is suppressed so that local edits
  /// do not silently overwrite the external change (matching the warning text "reopen the file to discard"
  /// to the actual behavior).
  /// If the user keeps editing or saves explicitly, it goes back to false and normal overwrite-save applies.
  conflicted?: boolean;
}

let connections = $state<ConnectionInfo[]>([]);
let selectedConnection = $state<string | null>(null);
/// Writable switch. While false (the default), only side-effect-free statements such as
/// SELECT/SHOW can be run (enforced by the backend). To prevent accidents it starts OFF
/// in every session and is not persisted (a restart never silently makes it writable).
let writable = $state(false);
/// Open manual transactions (CYBERNEURA-DEV-1398): connection name → the backend's transaction
/// id. One per connection. While a connection has one, every statement run on it goes to the
/// transaction's session (the backend routes it; the id is passed so that a run expecting a
/// transaction that already ended runs nothing instead of auto-committing)
/// Maps, replaced on every change (`$state.raw`): connection names are arbitrary text, and a
/// plain object would not hold `__proto__` / `constructor` as keys
let transactions = $state.raw(new Map<string, number>());
/// Connections whose transaction is being started / committed / rolled back
let transactionPending = $state.raw(new Set<string>());
/// Advanced whenever this side starts or ends a transaction, so that a listTransactions answer
/// read before the change does not overwrite it (syncTransactions)
let transactionsVersion = 0;
/// List for the FILES pane (descending by modified time, with timestamps and sizes)
let fileEntries = $state<api.QueryFileEntry[]>([]);
/// Advanced every time fileEntries is rewritten. Prevents a stale fetch result that resolves later
/// from overwriting a newer list (refreshFileEntries is fire-and-forget and calls can overlap).
let fileEntriesVersion = 0;
const setFileEntries = (entries: api.QueryFileEntry[]) => {
  fileEntriesVersion++;
  fileEntries = entries;
};
/// File names only from the list (for existence checks / numbering; same order as fileEntries)
const files = $derived(fileEntries.map((e) => e.file_name));
let editorTabs = $state<EditorTab[]>([]);
let activeEditorTabId = $state<number | null>(null);
let resultTabs = $state<ResultTab[]>([]);
/// Changes of the result grid waiting for Submit, by tab id. They live in ResultsPane, which
/// registers this getter; it is read when needed, so an edit made a moment ago is included
let pendingChangeCounts: () => ReadonlyMap<number, number> = () => new Map();
const setPendingChangeSource = (source: () => ReadonlyMap<number, number>) => {
  pendingChangeCounts = source;
};
const pendingChangesOf = (tabId: number): number =>
  pendingChangeCounts().get(tabId) ?? 0;
let activeTabId = $state<number | null>(null);
let errorMessage = $state<string | null>(null);
let loadingConnections = $state(false);
let schemas = $state<string[]>([]);
let activeSchema = $state<string | null>(null);
/// The table list the TABLES pane fetched last (connection + database it belongs to), for the
/// Cmd+K search (CYBERNEURA-DEV-1208). null until TablesPane loads one; the search never
/// fetches tables itself, so it does not open a connection just to search
let loadedTables = $state<LoadedTables | null>(null);
/// A request from the search modal to expand (and scroll to) a table in the TABLES pane.
/// seq makes each request distinct so the pane can tell a new one from the last handled
let tableRevealRequest = $state<{
  connection: string;
  /// The active database when the table was chosen (null when the connection has none)
  database: string | null;
  qualifiedName: string;
  seq: number;
} | null>(null);
let tableRevealSeq = 0;
/// AI settings info (null if not yet fetched or the fetch failed)
let aiInfo = $state<AiInfo | null>(null);
/// AI settings resolution error (unknown provider etc.; shown via the button's title)
let aiError = $state<string | null>(null);
/// Generating SQL with AI (button spinner, prevents double submit)
let aiGenerating = $state(false);
/// Coding agent settings (null until loaded or when the `agent:` section is invalid)
let agentInfo = $state<api.AgentInfo | null>(null);
/// Why the agent settings could not be resolved (shown where the agent would be used)
let agentError = $state<string | null>(null);
/// ID of the one-shot agent run started from the inline AI field (null when none is running)
let agentRunId = $state<string | null>(null);
let nextAgentRunSeq = 0;
/// Explaining the execution plan with AI (button spinner, prevents double submit)
let aiAnalyzing = $state(false);
/// Markdown of the AI execution plan explanation (non-null only while the modal is shown)
let aiAnalysis = $state<string | null>(null);
/// Explaining the selected SQL with AI (button spinner, prevents double submit)
let aiExplaining = $state(false);
/// Markdown of the AI explanation of the selected SQL (non-null only while the modal is shown)
let aiExplanation = $state<string | null>(null);
/// Messages currently shown in the AI chat (right pane).
/// The schema differs per connection, so discard them when the connection changes.
let chatMessages = $state<ChatMessage[]>([]);
/// Chat generation that the in-flight round trip belongs to (null when not waiting).
/// So that the spinner of an old round trip does not linger in a new conversation after the
/// conversation is discarded, "sending" in the UI is shown only when it matches the current generation (chatSending).
let chatSendingGen = $state<number | null>(null);
/// Connection running an in-flight round trip -> set of that round trip's request IDs.
/// Treated as a "running connection" just like query execution, so that the tunnel / pool is not
/// torn down (maybeDisconnectIfIdle) merely because there is no editor tab.
/// Discarding the conversation lets the next send happen while an old round trip is still running,
/// so several can run on the same connection at once. To be able to specify which one to abort,
/// we keep a set of IDs rather than a count (the Map is rebuilt each time to keep reactivity).
let chatRunningConnections = $state<Map<string, Set<string>>>(new Map());

/// Numbering of IDs attached to chat round trips (unique within the process is enough).
let nextChatRequestSeq = 1;

/// Number of in-progress "discard conversation -> wait for abort to arrive -> switch backend" transitions.
/// New sends are not accepted during this time: an abort request targets "the IDs running at that
/// moment", so a round trip sent while we are waiting would not be aborted and would use the
/// post-switch pool with the old prompt.
/// A boolean would let the one that finishes first also release the later ones when transitions overlap
/// (e.g. schemas switched in succession), so we use a counter.
let chatTransitions = $state(0);
/// Map of table name -> column name list for SQL completion (null if not fetched or the fetch failed)
let schemaMap = $state<Record<string, string[]> | null>(null);
/// Confirmation dialog before running a dangerous statement (connection with allow_dangerous_statements enabled).
/// The modal is shown while non-null, and the user's response is passed to resolve.
let dangerousConfirm = $state<{
  reason: string;
  resolve: (ok: boolean) => void;
} | null>(null);
/// Batches waiting, after a failed statement, for "stop" or "ignore errors and run the rest".
/// Queued rather than replaced: batches on different connections can fail at the same time, and
/// replacing would stop the first one without asking and apply a click meant for it to the other.
/// The modal shows the head of the queue
let batchErrorPrompts = $state<{
  tabId: number;
  connection: string;
  index: number;
  total: number;
  statement: string;
  error: string;
  resolve: (continueRunning: boolean) => void;
}[]>([]);

// Sequence number for result tab IDs (unique within the session is enough, so not persisted)
let nextTabId = 1;
// Sequence number for editor tab IDs
let nextEditorTabId = 1;
/// Undo history, selection and scroll position of the tabs that are not shown, by tab id
/// (CYBERNEURA-DEV-1764). Handed over by SqlEditor when it is taken down, and dropped with the
/// tab (`dropEditorStatesOfClosedTabs`). Kept in memory only
const editorStates = new Map<number, TabEditorState>();
/// Remember the editor tab ID last active for each connection and restore it when returning to the connection
const lastActiveTabByConnection = new Map<string, number>();

/// Order in which editor tabs were last activated (head = most recent). Used for the Ctrl+Tab cycling order.
/// Kept independently of the tab layout because it follows history order, not display order.
/// Not $state: the UI does not render it, so it does not need to be reactive.
let tabMruOrder: number[] = [];

/// Cycling state while Tab is pressed repeatedly with Ctrl held down (null = not cycling).
/// order is a snapshot of the MRU order at the start of the cycle.
///
/// The key point is that **the MRU is not rewritten during cycling**. Promoting on every press would
/// just bounce between the two most recent tabs instead of "advancing as many times as pressed".
/// When Ctrl is released (endEditorTabCycle), the selected tab is promoted to the head exactly once. This
/// way, pressing Ctrl+Tab twice as single presses alternates between two tabs (same as ordinary MRU switching).
let tabCycle: { order: number[]; index: number } | null = null;

/// Serialization queue for cycling. Each step awaits a connection switch, so pressing Ctrl+Tab
/// rapidly runs several steps concurrently, and depending on completion order the "last visible tab"
/// and tabCycle.index can drift apart. Feeding steps through in order removes that drift structurally.
/// The commit (endEditorTabCycle) is queued in the same queue as well, so the MRU is settled in the
/// state after the key input has been fully processed.
let tabCycleChain: Promise<void> = Promise.resolve();
const queueTabCycleStep = (step: () => void | Promise<void>): Promise<void> => {
  tabCycleChain = tabCycleChain.then(step).catch(() => {});
  return tabCycleChain;
};

/// Cycle generation. Advanced each time a cycle is aborted. **Remember the generation when queuing and
/// check it just before running**: aborting only sets `tabCycle` to null, so on its own a step that was
/// already queued would run later and recreate the cycle
/// (moving away from the tab the user explicitly chose).
let tabCycleGeneration = 0;

/// Abort the cycle in progress (when a move other than cycling happens: tab click, opening a file,
/// closing a tab, etc.).
const cancelTabCycle = () => {
  tabCycle = null;
  tabCycleGeneration++;
};

/// Promote a tab to the head of the MRU. Not called during cycling (for the reason above).
const touchTabMru = (id: number) => {
  tabMruOrder = touchMru(tabMruOrder, id);
};

const getActiveEditorTab = (): EditorTab | null =>
  editorTabs.find((t) => t.id === activeEditorTabId) ?? null;

/// Generation number of the running loadSchemaMap. Used so that, on successive connection / schema
/// switches, only the result of the latest request is applied even if an old response resolves later.
let schemaMapGeneration = 0;

/// Schema maps fetched so far, by connection + active schema (CYBERNEURA-DEV-1355). Selecting a
/// connection clears the editor's map and re-fetches it; with this cache the completion of a
/// connection seen before works at once (stale-while-revalidate) instead of being empty until the
/// catalog query returns. Showing it opens no connection. Cleared by a settings reload.
const schemaMapCache = new Map<string, Record<string, string[]>>();
const schemaMapCacheKey = (connection: string, schema: string | null) =>
  `${connection}\u0001${schema ?? ""}`;

/// Guards on writing a fetched map into schemaMapCache: the latest request per key wins (an
/// older fetch resolving late must not overwrite the result of a refresh after a DDL), and
/// nothing fetched before a settings reload is kept (the same connection name may now point at
/// another server).
const schemaMapRequestSeq = new Map<string, number>();
let schemaMapCacheEpoch = 0;

/// Connections whose backend schema cache is known to be stale (a DDL ran but the catalog was
/// not re-read because the connection was about to be closed). The next fetch for them asks
/// the backend to discard its cache first.
const staleSchemaConnections = new Set<string>();

const dropSchemaMapCache = (connection: string) => {
  for (const key of [...schemaMapCache.keys()]) {
    if (key.startsWith(`${connection}\u0001`)) {
      schemaMapCache.delete(key);
    }
  }
};

/// Delays before retrying a failed schema map fetch. A failure used to leave the editor without
/// completion until the next connection / schema switch
const SCHEMA_MAP_RETRY_DELAYS_MS = [2_000, 10_000];

/// Generation number of the running applyConnectionContext. On successive connection switches, checks
/// before commit whether this is the latest generation, so that the response of a slow connection resolving later
/// does not overwrite the new connection's files / schemas / activeSchema (same intent as schemaMapGeneration)
let connectionContextGeneration = 0;

/// File / tab navigation generation. Advanced each time a file is opened (selectFile) or a tab is activated
/// (activateEditorTab). Used by processing that awaits to check whether the user navigated to another
/// file / tab in the meantime (connectionContextGeneration only catches connection switches, so
/// moves between files within the same connection are covered by this one).
let navigationGeneration = 0;

let autoSaveTimer: ReturnType<typeof setTimeout> | null = null;
/// ID of the editor tab with an autosave scheduled (the target while debouncing)
let autoSavePendingTabId: number | null = null;

const toErrorMessage = (e: unknown): string =>
  typeof e === "string" ? e : e instanceof Error ? e.message : String(e);

/// Effective Writable for the given connection. The Writable switch is a single one in the toolbar and
/// represents the state of the currently selected connection, so for another connection (e.g. re-running
/// from another connection's tab) it is always false (read-only). Both the execution guard and the
/// dangerous statement confirmation use this value, keeping "writes are allowed only on the connection the toggle shows" consistent.
const effectiveWritable = (connection: string): boolean =>
  connection === selectedConnection && writable;

const loadConnections = async () => {
  loadingConnections = true;
  errorMessage = null;
  try {
    connections = await api.getConnections();
    // The resolved connection config is already cached in the backend, so
    // fetching the AI settings is cheap here (the fetch command is not re-run)
    await loadAiInfo();
  } catch (e) {
    errorMessage = toErrorMessage(e);
    connections = [];
  } finally {
    loadingConnections = false;
  }
};

/// Fetch the AI settings info (configured / model).
/// Unconfigured returns configured: false, and a config resolution error
/// (unknown provider etc.) goes into aiError and is explained in the AI button's title.
const loadAiInfo = async () => {
  try {
    aiInfo = await api.getAiInfo();
    aiError = null;
  } catch (e) {
    aiInfo = null;
    aiError = toErrorMessage(e);
  }
  try {
    agentInfo = await api.getAgentInfo();
    agentError = null;
  } catch (e) {
    agentInfo = null;
    agentError = toErrorMessage(e);
  }
};

/// What a coding agent is told about the editor, as one consistent snapshot: the connection,
/// the open query file (as an absolute path), `statement` (the statement at the cursor, which
/// the caller reads from the editor in the same tick as this call) and the table list.
/// null when `connection` is not the selected one.
///
/// **The open file is saved first**, so that the agent reads what the editor shows; the agent
/// then edits the file on disk and the external-change watcher brings the edit back.
///
/// Everything is captured before the first await and checked after the last one: the user can
/// switch tabs or connections while the file is being saved, and the statement of one file must
/// not be sent with the path of another, nor the tables of another connection.
const agentEditorContext = async (
  connection: string,
  statement: string,
): Promise<{ context: AgentEditorContext; schema: string } | null> => {
  if (connection !== selectedConnection) {
    return null;
  }
  const tab = getActiveEditorTab();
  const openTab = tab && tab.connection === connection ? tab : null;
  const database = activeSchema;
  const schema = schemaSummary(schemaMap);
  const info = connections.find((c) => c.name === connection);
  const saved = await flushPendingSave();
  let filePath: string | null = null;
  if (openTab) {
    try {
      filePath = await api.queryFilePath(connection, openTab.file);
    } catch {
      // The path is context only; the message is still worth sending without it
    }
  }
  // The tab was closed meanwhile: there is no open file to talk about any more
  const stillOpen = openTab !== null && editorTabs.some((t) => t.id === openTab.id);
  return {
    context: {
      connection,
      engine: info?.engine ?? "sql",
      database,
      filePath: stillOpen ? filePath : null,
      statement: stillOpen ? statement : "",
      unsaved: stillOpen && (!saved || openTab.dirty || openTab.conflicted === true),
    },
    schema,
  };
};

/// Run the configured agent once from the inline AI field: it edits the open query file as
/// instructed and its final message is shown in a toast. Returns true on success (used to
/// decide whether to close the input field).
const runAgentOnce = async (instruction: string, statement: string): Promise<boolean> => {
  const connection = selectedConnection;
  if (!connection) {
    toast.warning("Select a connection first");
    return false;
  }
  if (!getActiveEditorTab()) {
    toast.warning("Select or create a query file first");
    return false;
  }
  if (!instruction.trim()) {
    toast.warning("Enter an instruction for the agent");
    return false;
  }
  if (aiGenerating) {
    return false;
  }
  aiGenerating = true;
  const runId = `once-${Date.now()}-${++nextAgentRunSeq}`;
  agentRunId = runId;
  const agentName = agentInfo?.provider_name ?? "The agent";
  try {
    const snapshot = await agentEditorContext(connection, statement);
    if (!snapshot || !snapshot.context.filePath) {
      toast.warning("Select or create a query file first");
      return false;
    }
    if (snapshot.context.unsaved) {
      // The agent edits the file on disk. Editing an older copy than the editor shows would
      // end in a conflict, or in losing one side
      toast.warning("Save the query file first", {
        description: "The editor has changes that could not be saved (or a conflict to resolve).",
      });
      return false;
    }
    if (agentRunId !== runId) {
      // Cancelled while the file was being saved
      return false;
    }
    const result = await api.agentRunOnce(
      runId,
      connection,
      oncePrompt(instruction, snapshot.context, snapshot.schema),
    );
    // Bring the agent's edit into the editor now instead of at the next watcher tick
    await fileWatchTick();
    toast.success(`${agentName} finished`, {
      description: result.output || "(no message)",
      duration: 15_000,
    });
    return true;
  } catch (e) {
    const message = toErrorMessage(e);
    // The agent may have edited the file before it was stopped or failed
    await fileWatchTick();
    if (message === api.CANCELLED_ERROR_MESSAGE) {
      toast.info(`${agentName} was stopped`);
    } else {
      toast.error(`${agentName} failed`, { description: message, duration: 15_000 });
    }
    return false;
  } finally {
    if (agentRunId === runId) {
      agentRunId = null;
    }
    aiGenerating = false;
  }
};

/// Stop the one-shot agent run started from the inline AI field
const cancelAgentOnce = () => {
  const runId = agentRunId;
  if (runId) {
    // Clearing the ID also stops a run that has not been sent yet (runAgentOnce checks it
    // after preparing the context); the backend remembers the cancellation for a run whose
    // command is still on its way
    agentRunId = null;
    void api.agentCancelOnce(runId).catch(() => {});
  }
};

/// Reload the connection settings (pools and SSH tunnels are discarded too).
/// Clear the selection state of the old settings first, and reselect only if a connection with
/// the same name still exists (the file list is also re-fetched with the new settings).
/// Returns false on failure (errorMessage has been set).
/// Number of settings reloads in progress. A batch must not start then: the backend reset drops
/// the schema override, and its next statement would go to the default database. A counter,
/// because reloads can overlap and the first to finish must not lift the guard for the others.
/// State, because the search modal drops its hits while a reload runs (the backend resolves names
/// with the new config before `connections` is replaced)
let reloadsInProgress = $state(0);

const reloadConnections = async (): Promise<boolean> => {
  reloadsInProgress++;
  try {
    return await reloadConnectionsUnguarded();
  } finally {
    reloadsInProgress--;
  }
};

const reloadConnectionsUnguarded = async (): Promise<boolean> => {
  // A reload discards all editor tabs. Conflicted tabs are not saved by saveAllDirtyTabs
  // (so external changes are not silently overwritten), so proceeding as is would lose local edits
  // without saving or an explicit discard. While a conflict remains, abort the reload and
  // ask the user to resolve it (overwrite by saving / discard by reopening).
  const conflicted = editorTabs.find((t) => t.conflicted);
  if (conflicted) {
    errorMessage =
      `Cannot reload config while "${conflicted.file}" has an unresolved ` +
      `external-change conflict. Resolve it with Overwrite or Discard in the ` +
      `editor toolbar, then reload.`;
    return false;
  }
  // Tabs are discarded, so save all unsaved tabs first, not just the pending one
  if (!(await saveAllDirtyTabs())) {
    return false;
  }
  // The result tabs are discarded below, and the changes not submitted yet with them.
  // Asked before the transactions are rolled back, so that Cancel leaves everything as it was
  const pending = resultTabs.reduce((sum, t) => sum + pendingChangesOf(t.id), 0);
  if (
    pending > 0 &&
    !(await confirmDiscard(
      `Reloading the config closes the result tabs. ${pendingChangesLabel(pending)} will be discarded.`,
      "Discard and Reload",
    ))
  ) {
    errorMessage = "Reload cancelled: a result tab has pending changes.";
    return false;
  }
  // The backend reset closes every pool, and the manual transactions with them
  const open = [...transactions.keys()];
  if (open.length > 0) {
    if (
      !(await confirmRollback(
        `Reloading the config rolls back the open manual transaction on: ${open.join(", ")}.`,
        "Roll Back and Reload",
      ))
    ) {
      errorMessage = "Reload cancelled: a manual transaction is open.";
      return false;
    }
    for (const connection of open) {
      await finishTransaction(connection, false, false);
    }
    const left = [...transactions.keys()];
    if (left.length > 0) {
      errorMessage =
        `Reload cancelled: could not roll back the transaction on ${left.join(", ")} ` +
        "while a query runs on it. Wait for it or cancel it, then reload.";
      return false;
    }
  }
  // Abort a chat awaiting a response **before** resetConnections and wait until the request
  // arrives. If deferred / fire-and-forget, an agent still holding the pre-reload connection config
  // could reopen the discarded pool and keep running tools with stale credentials / schema.
  await clearChatAndWait();
  // Stop running batches **before** the backend reset: it drops the schema override and pools,
  // and a batch's next statement could otherwise be sent before its tab is discarded below.
  // A statement already in flight still runs where it was sent
  for (const tab of resultTabs) {
    if (tab.running && tab.batch !== null) {
      batchCancelRequests.add(tab.id);
    }
  }
  stopBatchErrorPrompts(() => true);
  // The backend ends the chat agents in reset_connections (their provider, directories and
  // connections may all have changed); drop their conversations with them
  resetConversations();
  cancelAgentOnce();
  try {
    await api.resetConnections();
  } catch (e) {
    endChatTransition();
    errorMessage = toErrorMessage(e);
    return false;
  }
  // The reset ended any transaction started meanwhile
  transactionsVersion++;
  transactions = new Map();
  // The backend swap is done, so the chat transition is over
  // (round trips sent from now on run with the new settings)
  endChatTransition();
  const previousConnection = selectedConnection;
  selectedConnection = null;
  // The connection set changes, so a table list loaded before the reload must not feed the search
  loadedTables = null;
  tableRevealRequest = null;
  // The connections are replaced by the settings reload, so also return Writable to the safe side (OFF)
  writable = false;
  setFileEntries([]);
  // The settings are replaced wholesale, so discard all open editor tabs
  if (autoSaveTimer) {
    clearTimeout(autoSaveTimer);
    autoSaveTimer = null;
  }
  autoSavePendingTabId = null;
  // Even if a connection switch (applyConnectionContext) is in flight before/after the reset, advance the
  // generation so that its old response cannot commit later and revive a stale connection
  connectionContextGeneration++;
  editorTabs = [];
  dropEditorStatesOfClosedTabs();
  activeEditorTabId = null;
  lastActiveTabByConnection.clear();
  tabMruOrder = [];
  cancelTabCycle();
  // A settings reload makes the backend discard all pools / tunnels (resetConnections).
  // Also clear the established flags so they can be re-established at the next opportunity.
  resourcesLoaded.clear();
  // A reload discards the pools of all connections, so advance the global reset generation so that an
  // in-flight schema import (of any connection) does not re-register a discarded pool as "established".
  // The per-connection generation (connectionLifecycleGen) would miss in-flight work of a connection
  // that is not selected, so resets are detected with this generation shared by all connections.
  connectionsResetGen++;
  // The settings are replaced wholesale, so discard all tabs including pinned ones
  resultTabs = [];
  activeTabId = null;
  // Batches waiting on their error prompt have lost their tabs; stop them instead of leaving the
  // prompts up
  stopBatchErrorPrompts(() => true);
  schemas = [];
  activeSchema = null;
  aiInfo = null;
  aiError = null;
  agentInfo = null;
  agentError = null;
  aiAnalysis = null;
  aiExplanation = null;
  // Chat abort and discard were done before resetConnections (clearChat)
  // Advance the generation and discard so that an in-flight fetch cannot later write an old map
  schemaMapGeneration++;
  schemaMap = null;
  // The reloaded settings may point the same connection name at another server
  schemaMapCache.clear();
  schemaMapCacheEpoch++;
  staleSchemaConnections.clear();
  await loadConnections();
  if (errorMessage) {
    return false;
  }
  if (
    previousConnection &&
    connections.some((c) => c.name === previousConnection)
  ) {
    await selectConnection(previousConnection);
  }
  return true;
};

/// Re-fetch the schema map for SQL completion in the background.
/// Completion is only an aid, so on failure continue without completion and do not notify
/// (it is retried a couple of times, see SCHEMA_MAP_RETRY_DELAYS_MS).
/// refresh: also discard the backend cache (after a statement that changed the schema).
const loadSchemaMap = async (refresh = false, attempt = 0) => {
  const connection = selectedConnection;
  const generation = ++schemaMapGeneration;
  if (!connection) {
    schemaMap = null;
    return;
  }
  const cacheKey = schemaMapCacheKey(connection, activeSchema);
  // Offer what was fetched for this connection + schema before while fetching; never the
  // candidates of another schema
  const cached = schemaMapCache.get(cacheKey) ?? null;
  if (!sameSchemaMap(schemaMap, cached)) {
    schemaMap = cached;
  }
  const wasStale = staleSchemaConnections.has(connection);
  const requestSeq = (schemaMapRequestSeq.get(cacheKey) ?? 0) + 1;
  schemaMapRequestSeq.set(cacheKey, requestSeq);
  const epoch = schemaMapCacheEpoch;
  try {
    const map = await api.getSchemaMap(connection, refresh || wasStale);
    if (
      epoch === schemaMapCacheEpoch &&
      schemaMapRequestSeq.get(cacheKey) === requestSeq
    ) {
      schemaMapCache.set(cacheKey, map);
      if (wasStale) {
        staleSchemaConnections.delete(connection);
      }
    }
    // If a newer request has started, discard the old response. An unchanged map is not
    // reassigned: that would rebuild the editor's completion for nothing
    if (generation === schemaMapGeneration && !sameSchemaMap(schemaMap, map)) {
      schemaMap = map;
    }
  } catch {
    // Continue silently without completion (neither toast nor errorMessage), and try again
    // later unless something else has started a fetch or the connection has been closed
    const delay = SCHEMA_MAP_RETRY_DELAYS_MS[attempt];
    if (delay !== undefined) {
      setTimeout(() => {
        if (
          generation === schemaMapGeneration &&
          selectedConnection === connection &&
          resourcesLoaded.has(connection)
        ) {
          void loadSchemaMap(refresh, attempt + 1);
        }
      }, delay);
    }
  }
};

/// Call after a statement ran successfully.
///
/// - A connection that is in use by an editor tab but not established (its first attempt
///   failed and the query then reconnected by itself) gets its schema list / completion map now.
/// - If the statement may have changed the tables / columns (CREATE / ALTER / DROP / RENAME),
///   re-fetch the completion candidates so that the new table completes right away.
///
/// **Nothing is fetched for a connection without an editor tab**: it is about to be
/// disconnected (maybeDisconnectIfIdle runs right after this), and a catalog query arriving
/// after the disconnect would reopen its tunnel with nothing left to close it. Its caches are
/// only marked stale, and the next fetch refreshes them.
const refreshSchemaAfterStatement = (connection: string, sql: string) => {
  const schemaChanged = changesSchema(sql);
  const inUse = editorTabs.some((t) => t.connection === connection);
  if (schemaChanged) {
    dropSchemaMapCache(connection);
    staleSchemaConnections.add(connection);
  }
  if (!inUse || connection !== selectedConnection) {
    return;
  }
  if (!resourcesLoaded.has(connection)) {
    // loadSchemaMap (run by the import) sees the stale mark and refreshes
    void ensureConnectionResources(connection);
    return;
  }
  if (schemaChanged) {
    void loadSchemaMap(true);
  }
};

// Commit the pending autosave. Returns false if saving fails.
// The caller should abort screen navigation on false, to protect unsaved edits.
const flushPendingSave = async (): Promise<boolean> => {
  if (autoSaveTimer) {
    clearTimeout(autoSaveTimer);
    autoSaveTimer = null;
  }
  const pendingId = autoSavePendingTabId;
  autoSavePendingTabId = null;
  // Commit only the debounce-scheduled tab (= the tab edited until just now).
  // So that another tab's save failure does not drag the navigation down, the target is limited to one tab
  // (editor tabs persist across connections, so switching does not lose their content).
  if (pendingId == null) {
    return true;
  }
  const tab = editorTabs.find((t) => t.id === pendingId);
  if (tab && tab.dirty) {
    return saveEditorTab(tab);
  }
  return true;
};

/// Save all dirty editor tabs (best-effort). Returns true if all succeed.
/// Called before discarding tabs (reloadConnections) so unsaved edits are not lost.
/// A dirty tab whose pending flag was cleared by an autosave failure is reliably included here too.
const saveAllDirtyTabs = async (): Promise<boolean> => {
  if (autoSaveTimer) {
    clearTimeout(autoSaveTimer);
    autoSaveTimer = null;
  }
  autoSavePendingTabId = null;
  let ok = true;
  for (const tab of editorTabs) {
    // Do not save conflicted tabs (so external changes are not silently overwritten by local edits).
    // Only when the user resolves the conflict by continuing to edit / saving explicitly is it saved as a normal dirty tab.
    if (tab.dirty && !tab.conflicted) {
      if (!(await saveEditorTab(tab))) {
        ok = false;
      }
    }
  }
  return ok;
};

const dropEditorStatesOfClosedTabs = () => {
  for (const id of editorStates.keys()) {
    if (!editorTabs.some((t) => t.id === id)) {
      editorStates.delete(id);
    }
  }
};

/// Remember the editor state of a tab whose editor goes away. That also happens when the tab is
/// closed, after it has left the list: there is nothing to keep (nor to serialize) then
const keepEditorState = (tabId: number, capture: () => TabEditorState) => {
  if (editorTabs.some((t) => t.id === tabId)) {
    editorStates.set(tabId, capture());
  }
};

const editorStateOf = (tabId: number): TabEditorState | null =>
  editorStates.get(tabId) ?? null;

/// Save every edited tab because the app is about to quit or restart, and return the names of the
/// files whose edits could not be saved (leave.rs asks about them)
const saveAllBeforeLeaving = (): Promise<string[]> => {
  if (autoSaveTimer) {
    clearTimeout(autoSaveTimer);
    autoSaveTimer = null;
  }
  autoSavePendingTabId = null;
  return saveBeforeLeaving(() => editorTabs, saveEditorTab);
};

/// Load the file list, schema and completion map of the given connection and switch the connection
/// context (does not touch editor tabs). Used by both connection selection and tab activation.
///
/// Important: reflect `selectedConnection` **all at once at the end**, after loading finishes.
/// If `selectedConnection = name` is set first, during the await there is a mismatch of "the connection is
/// new (name) but the editor is still showing the old tab's SQL", and pressing Run in that window
/// would run the old SQL on the new connection (fatal for a DB client). The caller's update of
/// `activeEditorTabId` happens in the same microtask right after this function resolves, so no user
/// action (macrotask) can interrupt between the commit and the tab update, and the connection and tab always stay consistent.
///
/// Returns true if committed. If overtaken by a newer request during successive switches, nothing is
/// reflected and false is returned (the caller aborts without touching activeEditorTabId).
const applyConnectionContext = async (name: string): Promise<boolean> => {
  const generation = ++connectionContextGeneration;
  const defaultSchema = connections.find((c) => c.name === name)?.schema ?? null;
  let loadedFiles: api.QueryFileEntry[] = [];
  let filesError: string | null = null;
  try {
    loadedFiles = await api.listQueryFiles(name);
  } catch (e) {
    filesError = toErrorMessage(e);
  }
  // If a newer switch started during the await, discard this response (prevents overwriting)
  if (generation !== connectionContextGeneration) {
    return false;
  }
  // Fetching the active schema does not open a connection (it only returns schema_override or the config
  // value), so it is fine to do on selection. The schema list (listSchemas) opens a connection,
  // so it is not fetched here (to avoid "the tunnel opens the moment it is selected").
  let schema = defaultSchema;
  try {
    schema = (await api.getActiveSchema(name)) ?? schema;
  } catch {
    // getActiveSchema does not open a connection, but just in case keep the default schema on failure
  }
  if (generation !== connectionContextGeneration) {
    return false;
  }
  // From here to resolve, reflect the connection context in one go without awaiting.
  // When switching to another connection, return Writable to the safe side (OFF). This prevents the accident
  // of moving to another connection (e.g. production) with writes still allowed on one and writing by mistake.
  // Keep it on re-selecting the same connection (e.g. switching editor tabs of the same connection).
  if (selectedConnection !== name) {
    writable = false;
    // Also discard the AI chat conversation and abort the running agent.
    // The schema in the system prompt differs per connection so the conversation cannot carry over, and
    // merely discarding it would let the backend keep running tools on the pre-switch connection
    clearChat();
  }
  selectedConnection = name;
  errorMessage = filesError;
  setFileEntries(filesError ? [] : loadedFiles);
  activeSchema = schema;
  // The schema list / completion map open a connection, so they are not fetched at selection time
  // (to avoid "the tunnel opens the moment it is selected"). Leave only the current schema in the dropdown, and
  // import the full list and completion map via ensureConnectionResources when a file is loaded into the
  // editor / the schema browser is opened.
  schemas = schema ? [schema] : [];
  // Swap the completion candidates for the new connection's (also advance the generation to prevent
  // a late write from an old fetch). A map fetched for this connection + schema before is offered
  // at once — that opens no connection; it is re-fetched when the connection is established
  schemaMapGeneration++;
  schemaMap = schemaMapCache.get(schemaMapCacheKey(name, schema)) ?? null;
  if (resourcesLoaded.has(name)) {
    // When an already established connection is re-selected, the tunnel is still open, so re-fetch the schema
    // list / completion map reset above and restore the UI (dropdown / completion). This does not newly open
    // a tunnel (it does not violate the "do not open at selection" policy).
    // Do not clear resourcesLoaded — clearing it and re-registering asynchronously would race with the disconnect
    // check (maybeDisconnectIfIdle) and re-registration if another connection is switched to in that gap, and a
    // tunnel with no editor tab could be left open. Keep the established state and re-fetch only the UI.
    void loadConnectionSchemaResources(name);
  }
  return true;
};

/// Names of connections that are established (tunnel/pool opened, schema list and completion map imported).
/// Registered in ensureConnectionResources and removed on disconnect / reset.
/// Use this as the source of truth for the connection state and do not substitute the presence of a cache (schemas etc.)
/// (the cache remains after disconnect, so substituting would miss the trigger to reopen).
const resourcesLoaded = new Set<string>();

/// Per connection, "the number of times a disconnect / reset happened". Used to detect whether the connection was
/// disconnected while waiting for the schema import (listSchemas is async and the tunnel is opened in the meantime).
/// Remember the value at the start of the import, and if it changed after completion we know "it was disconnected while waiting"
/// (state (selectedConnection / editorTabs) alone cannot distinguish a selected connection whose last tab was closed
/// and disconnected from a selected connection kept alive only by the schema browser, so we count events).
const connectionLifecycleGen = new Map<string, number>();
const bumpConnectionLifecycle = (connection: string) => {
  connectionLifecycleGen.set(
    connection,
    (connectionLifecycleGen.get(connection) ?? 0) + 1,
  );
};

/// A settings reload (reloadConnections -> resetConnections) discards the pools/tunnels of all connections at once.
/// The per-connection generation would miss "in-flight imports of non-selected connections", so
/// resets are detected with this generation shared by all connections. Remember it at the start of the import,
/// and if it advanced after completion we know "a global reset happened while waiting".
let connectionsResetGen = 0;

/// Import the connection's schema list / completion map and reflect them in the UI (dropdown / completion).
/// This is the point where listSchemas acquires the pool (= opens the tunnel). Returns true if listSchemas
/// succeeded and no disconnect intervened during the import (used by the caller to manage resourcesLoaded).
/// If another connection was switched to during the import, skip reflecting (selectedConnection guard).
/// resourcesLoaded itself is not touched here — to separate the "is it established" decision from
/// "is it importing", so that a switch during a re-import does not conflict with lifecycle management
/// (maybeDisconnectIfIdle).
const loadConnectionSchemaResources = async (
  connection: string,
): Promise<boolean> => {
  const gen = connectionLifecycleGen.get(connection) ?? 0;
  const resetGen = connectionsResetGen;
  let loaded: string[];
  try {
    loaded = await api.listSchemas(connection);
  } catch {
    // A connection failure etc. is not fatal. Keep only the current value in the dropdown and retry at the next opportunity.
    return false;
  }
  // If a disconnect (closing the last editor tab / switching to another connection) or a settings reload
  // intervened while waiting for the import, this connection is no longer alive. In case listSchemas
  // reopened the tunnel, close it again (if idle), and do neither the UI reflection nor the registration as established.
  // Without this, an idle connection would remain "established" and the lazy lifecycle would break. Disconnects are detected by
  // the per-connection generation, and a settings reload (discarding all connections) by the global reset generation.
  if (
    (connectionLifecycleGen.get(connection) ?? 0) !== gen ||
    connectionsResetGen !== resetGen
  ) {
    maybeDisconnectIfIdle(connection);
    return false;
  }
  if (selectedConnection === connection) {
    schemas = loaded;
    // Also import the completion map (it uses the same pool, so no additional tunnel is opened.
    // On failure continue without completion).
    void loadSchemaMap();
  }
  return true;
};

/// Call at the moment the tunnel / connection should actually be opened (when a file is loaded into the editor,
/// when the schema browser is opened). Establish the connection and import the schema list and completion map.
/// Not called by connection selection alone (to avoid opening the tunnel the moment it is selected).
/// Does nothing if already established (resourcesLoaded). It is cleared on disconnect, so after closing
/// all editors and disconnecting, opening again re-establishes it here reliably.
const ensureConnectionResources = async (connection: string) => {
  if (connection !== selectedConnection || resourcesLoaded.has(connection)) {
    return;
  }
  // One import per connection lifecycle at a time: several triggers arrive together (opening a
  // file activates its tab first), and each would issue its own catalog requests. The key
  // carries the lifecycle / reset generations: an import that started before a disconnect is
  // rejected when it completes (loadConnectionSchemaResources), so a tab reopened meanwhile must
  // start its own instead of joining that one. A failed import leaves no entry, so the next
  // trigger retries
  const key = [
    connection,
    connectionLifecycleGen.get(connection) ?? 0,
    connectionsResetGen,
  ].join("\u0001");
  const running = resourceImports.get(key);
  if (running) {
    return running;
  }
  const run = importConnectionResources(connection).finally(() => {
    if (resourceImports.get(key) === run) {
      resourceImports.delete(key);
    }
  });
  resourceImports.set(key, run);
  return run;
};

const resourceImports = new Map<string, Promise<void>>();

const importConnectionResources = async (connection: string) => {
  // Registering before success would mistake a failed connection for "established" and miss retries, so
  // register after listSchemas (which opens the connection) succeeds. If a disconnect intervened during the import,
  // loadConnectionSchemaResources returns false (and closes the reopened tunnel again),
  // so do not register in that case — do not mistake an idle connection for "established".
  if (await loadConnectionSchemaResources(connection)) {
    resourcesLoaded.add(connection);
  }
};

/// Destroy the SSH tunnel / pool if this connection is no longer needed (no editor tab, and no running
/// query / cell edit). Called when an editor tab is closed and when a query completes. It is not
/// destroyed while a query is running (cutting the tunnel midway would break the running query's connection).
/// schema_override remains in the backend, so after reopening it connects with the same active schema.
/// It is reopened automatically the next time a file is opened / the schema browser is opened /
/// a query is run.
const maybeDisconnectIfIdle = (connection: string) => {
  if (editorTabs.some((t) => t.connection === connection)) {
    return;
  }
  // Disconnecting would roll the manual transaction back. Closing the last tab asks first
  // (removeEditorTab), so a transaction left here is one the user chose to keep
  if (transactionOf(connection) !== null) {
    return;
  }
  if (isConnectionRunning(connection) || outputFetches.has(connection)) {
    return;
  }
  resourcesLoaded.delete(connection);
  // The table list of a closed connection is no longer "loaded" for the Cmd+K search
  // (the TABLES pane reloads it when opened again)
  if (loadedTables?.connection === connection) {
    loadedTables = null;
  }
  if (tableRevealRequest?.connection === connection) {
    tableRevealRequest = null;
  }
  // Record the disconnect event. If this connection's schema import is in flight, detect on completion that
  // "it was disconnected while waiting" and prevent registration as established (avoids defeating the lazy lifecycle).
  bumpConnectionLifecycle(connection);
  // fire-and-forget. A failure is not fatal (it is overwritten the next time the connection is reopened), so
  // swallow it to avoid an unhandled rejection.
  void api.disconnect(connection).catch(() => {});
};

/// Pick, among the editor tabs tied to the connection, the one to restore as active.
/// Prefer the most recently active tab, else the last opened tab, else null.
const pickTabForConnection = (name: string): number | null => {
  const remembered = lastActiveTabByConnection.get(name);
  if (
    remembered != null &&
    editorTabs.some((t) => t.id === remembered && t.connection === name)
  ) {
    return remembered;
  }
  for (let i = editorTabs.length - 1; i >= 0; i--) {
    if (editorTabs[i].connection === name) {
      return editorTabs[i].id;
    }
  }
  return null;
};

const selectConnection = async (name: string) => {
  if (name === selectedConnection) {
    // Re-selecting the current connection cancels an in-progress switch to another connection (since
    // applyConnectionContext does not change selectedConnection until commit, the current connection appears
    // selected during it). Advancing the generation keeps the in-flight switch from committing,
    // matching the intent of the operation, "stay on the current connection".
    connectionContextGeneration++;
    return;
  }
  const previous = selectedConnection;
  // Unsaved tabs are saved best-effort, but a save failure does not stop the switch.
  // Editor tabs persist across connections, so switching does not lose their content
  // (even if saving fails, e.g. not writable, they stay dirty in the tab).
  await flushPendingSave();
  // Result tabs and editor tabs persist across connections (not discarded on connection switch).
  // If overtaken by a newer switch, abort without touching the tab selection.
  if (!(await applyConnectionContext(name))) {
    return;
  }
  // Explicitly choosing a connection is a separate operation from cycling. If cycling is in progress
  // (e.g. the connection was clicked with Ctrl held), abort the cycle here and treat it as a normal move
  // (otherwise later steps would run on the old order snapshot).
  cancelTabCycle();
  // Restore the tab last open on this connection (the editor shows empty if none)
  activeEditorTabId = pickTabForConnection(name);
  if (activeEditorTabId != null) {
    // This path does not go through activateEditorTab, so update the MRU here ourselves
    touchTabMru(activeEditorTabId);
    // Showing a tab is an opportunity to use the connection, as in activateEditorTab. A tab
    // normally means the connection is already established (no-op), but a tab reopened by the
    // launch-time restore has never connected, and neither has one whose first attempt failed:
    // without this the schema list and completion stay empty until another file is opened.
    void ensureConnectionResources(name);
  }
  // If the connection switched from has "no editor tab at all", judge it no longer needed and close the
  // tunnel / pool. A connection where only the schema browser (TABLES) was opened has no editor tab and
  // does not go through removeEditorTab / executeTab, so if not closed here it stays open.
  // A connection with editor tabs makes maybeDisconnectIfIdle a no-op and stays open after the switch
  // (per the policy "a tunnel once made stays open").
  if (previous) {
    maybeDisconnectIfIdle(previous);
  }
};

/// Activate an editor tab. If the tab's connection differs from the current one, switch to
/// that connection (files / schema / completion are aligned to the tab's connection too).
///
/// @param viaCycle - Whether it was called from Ctrl+Tab cycling. For paths other than cycling (tab
///   click etc.), abort the cycle in progress and treat it as a normal move. This prevents, when a
///   tab is clicked with Ctrl held, continuing from the old cycle position without putting that tab
///   on the MRU.
const activateEditorTab = async (id: number, viaCycle = false) => {
  if (!viaCycle) {
    cancelTabCycle();
  }
  if (id === activeEditorTabId) {
    return;
  }
  const tab = editorTabs.find((t) => t.id === id);
  if (!tab) {
    return;
  }
  // Activating a tab is navigation too. Advance the generation so that processing that awaits can
  // detect that "the user then moved to another tab".
  const navGen = ++navigationGeneration;
  // Unsaved tabs are saved best-effort, but a save failure does not stop activation.
  // (so that unsaved SQL can still be viewed / copied even if saving fails, e.g. not writable.
  //  The tab remains, so the content is not lost)
  await flushPendingSave();
  const previous = selectedConnection;
  if (tab.connection === selectedConnection) {
    // A switch to another connection may be in flight (an earlier tab activation that is still
    // loading its connection context). Choosing a tab of the current connection means staying
    // here, as re-selecting the connection does: without this the switch would commit later
    // and this tab's SQL would run on the other connection.
    connectionContextGeneration++;
  } else {
    // If overtaken by a newer switch, do not activate this tab
    if (!(await applyConnectionContext(tab.connection))) {
      return;
    }
    // Activating a tab is also a path that switches the connection. If the connection switched from was opened only via the schema browser
    // (no editor tab), close it here too, as selectConnection does.
    // Without closing this path, the tunnel of a connection where only TABLES was opened would be left open.
    if (previous) {
      maybeDisconnectIfIdle(previous);
    }
  }
  // If the user moved to another tab / file during the await, writing
  // activeEditorTabId here would overwrite that move. A cycling step that involves a connection switch
  // is especially long, and a click during it hits this.
  if (navGen !== navigationGeneration) {
    return;
  }
  activeEditorTabId = id;
  lastActiveTabByConnection.set(tab.connection, id);
  if (!tabCycle) {
    touchTabMru(id);
  }
  // A connection whose first attempt failed (VPN down, tunnel timeout) is not established, and
  // nothing fetched its schema list / completion map again until another file was opened. Coming
  // back to one of its tabs is an opportunity to use the connection, like opening a file
  // (no-op when already established). Not when the tab was closed while this was awaiting:
  // closing the last tab disconnects, and this would open the connection again
  if (editorTabs.some((t) => t.id === id)) {
    void ensureConnectionResources(tab.connection);
  }
};

/// Move one step forward / back in history (MRU) order with Ctrl+Tab / Ctrl+Shift+Tab.
/// Pressing repeatedly with Ctrl held advances that many steps deeper.
/// Steps are queued so they are processed in order even when pressed rapidly.
const cycleEditorTab = (direction: 1 | -1): Promise<void> => {
  // Generation at the time the key was pressed. If the cycle was aborted before execution, this step
  // is treated as if it never happened.
  const generation = tabCycleGeneration;
  return queueTabCycleStep(() => {
    if (generation !== tabCycleGeneration) {
      return;
    }
    return cycleEditorTabStep(direction);
  });
};

const cycleEditorTabStep = async (direction: 1 | -1) => {
  if (editorTabs.length === 0) {
    return;
  }
  if (!tabCycle) {
    const order = buildCycleOrder(
      tabMruOrder,
      editorTabs.map((t) => t.id),
    );
    const current = activeEditorTabId == null ? -1 : order.indexOf(activeEditorTabId);
    // When there is no active tab (e.g. a connection with no tabs is selected), start from
    // "one before the head" so that the first Ctrl+Tab lands on the head of the history.
    // In the reverse direction, start from "one after the tail" = 0 so it lands on the tail. Starting at 0
    // would skip the most recent tab and move to the second one.
    tabCycle = {
      order,
      index: current >= 0 ? current : direction === 1 ? -1 : 0,
    };
  }
  const cycle = tabCycle;
  if (cycle.order.length === 0) {
    return;
  }
  cycle.index = stepCycleIndex(cycle.index, direction, cycle.order.length);
  await activateEditorTab(cycle.order[cycle.index], true);
};

/// End the cycle when Ctrl is released (or the window loses focus).
/// Only now is the tab currently being viewed promoted to the head of the MRU.
/// It is queued after pending steps, so the commit always comes after the last move.
const endEditorTabCycle = (): Promise<void> =>
  queueTabCycleStep(() => {
    if (!tabCycle) {
      return;
    }
    tabCycle = null;
    if (activeEditorTabId != null) {
      touchTabMru(activeEditorTabId);
    }
  });

// Switch the active schema (database). Returns true on success.
const changeActiveSchema = async (schema: string): Promise<boolean> => {
  const connection = selectedConnection;
  if (!connection || schema === activeSchema) {
    return true;
  }
  // Each statement of a batch reaches the database through the connection's current schema, so
  // a switch would send the rest of the batch to another database
  if (isBatchRunning(connection)) {
    toast.warning("Wait for the running statements to finish before switching the database.");
    return false;
  }
  // Switching rebuilds the pool, which would roll the manual transaction back
  if (transactionOf(connection) !== null) {
    errorMessage = "Commit or roll back the manual transaction before switching the database.";
    return false;
  }
  // Save unsaved tabs best-effort (a failure does not stop the schema switch)
  await flushPendingSave();
  // Discard the AI chat conversation **before** the switch and wait until the abort arrives.
  // The schema in the system prompt changes so the conversation cannot carry over, and if the switch
  // came first, a round trip awaiting a response would run queries on the new schema's pool
  // with the old prompt
  await clearChatAndWait();
  let switching = false;
  try {
    // A batch may have started during the awaits above. From here on the switch and a batch
    // start exclude each other: runBatch / rerunTab refuse while the connection is switching
    if (isBatchRunning(connection)) {
      toast.warning("Wait for the running statements to finish before switching the database.");
      return false;
    }
    if (isReconnecting(connection)) {
      toast.warning("Wait for the reconnection to finish before switching the database.");
      return false;
    }
    switching = true;
    schemaSwitchingConnections.set(
      connection,
      (schemaSwitchingConnections.get(connection) ?? 0) + 1,
    );
    schemaSwitches.set(connection, schemaSwitchesOf(connection) + 1);
    await api.setActiveSchema(connection, schema);
    // If we moved to another connection during the switch, do not apply that schema display to the new connection
    if (selectedConnection !== connection) {
      return false;
    }
    activeSchema = schema;
    errorMessage = null;
    // Fetch the completion candidates of the target schema in the background (do not wait)
    void loadSchemaMap();
    return true;
  } catch (e) {
    errorMessage = toErrorMessage(e);
    return false;
  } finally {
    if (switching) {
      const remaining = (schemaSwitchingConnections.get(connection) ?? 1) - 1;
      if (remaining > 0) {
        schemaSwitchingConnections.set(connection, remaining);
      } else {
        schemaSwitchingConnections.delete(connection);
      }
    }
    // End the transition regardless of success (so that input does not stay blocked on failure)
    endChatTransition();
  }
};

/// Open a file. If a tab is already open, activate it; otherwise load the
/// content, create a new tab and activate it (called from FilesPane).
const selectFile = async (fileName: string) => {
  // Record this file open as a navigation generation (to later check whether we moved to another file / tab
  // during the await).
  const navGen = ++navigationGeneration;
  // Fix the connection to load from before the await. Even if the connection switches while loading,
  // the tab is always tied to "the connection the content was read from" (prevents running / saving on the wrong connection).
  const connection = selectedConnection;
  if (!connection) {
    return;
  }
  const existing = editorTabs.find(
    (t) => t.connection === connection && t.file === fileName,
  );
  if (existing) {
    // When reopening a conflicted tab, follow the warning text "reopen the file to discard them":
    // discard local edits and re-read the disk content (best-effort. On failure keep the current state).
    if (existing.conflicted) {
      let disk: string | undefined;
      try {
        disk = await api.readQueryFile(connection, fileName);
      } catch (e) {
        errorMessage = toErrorMessage(e);
      }
      // If the user moved to another connection during the load await, or to another file / tab within the same
      // connection, do not rewrite the tab with this result and do not steal focus (so a slow load does
      // not roll back newer navigation; same policy as the stale-read guard on the path that creates a not-yet-arrived tab).
      // A file move within the same connection is not caught by comparing the connection, so it is checked
      // with the navigation generation.
      if (selectedConnection !== connection || navigationGeneration !== navGen) {
        return;
      }
      if (disk !== undefined) {
        existing.content = disk;
        existing.diskContent = disk;
        existing.dirty = false;
        existing.conflicted = false;
        cancelPendingSaveFor(existing.id);
        conflictNotified.delete(existing.id);
        // Its undo history leads back to the discarded edits, which an undo would then save
        // over the file
        editorStates.delete(existing.id);
        toast.info(`Reloaded "${fileName}" (discarded unsaved edits)`);
      }
    }
    await activateEditorTab(existing.id);
    // Opening a file in the editor = an opportunity to use the connection. Re-establish the tunnel / connection
    // (this also recovers when reopened after closing all editors and disconnecting).
    void ensureConnectionResources(connection);
    return;
  }
  // Save unsaved tabs best-effort (a failure does not stop the file open)
  await flushPendingSave();
  try {
    const content = await api.readQueryFile(connection, fileName);
    // If the connection switched during the load, discard this load result
    // (the user is no longer looking at that connection, so do not open it)
    if (selectedConnection !== connection) {
      return;
    }
    // The same file got a tab while this was reading (the launch-time restore adds tabs on its
    // own): show that tab instead of opening the file twice
    const openedMeanwhile = editorTabs.find(
      (t) => t.connection === connection && t.file === fileName,
    );
    if (openedMeanwhile) {
      await activateEditorTab(openedMeanwhile.id);
      void ensureConnectionResources(connection);
      return;
    }
    const tab: EditorTab = {
      id: nextEditorTabId++,
      connection,
      file: fileName,
      content,
      dirty: false,
      diskContent: content,
    };
    editorTabs = [...editorTabs, tab];
    // Opening a new tab is an explicit move. This path does not go through activateEditorTab, so abort
    // the cycle in progress here (otherwise the next Ctrl+Tab would continue from an old snapshot
    // that does not include this tab).
    cancelTabCycle();
    activeEditorTabId = tab.id;
    lastActiveTabByConnection.set(connection, tab.id);
    touchTabMru(tab.id);
    errorMessage = null;
    // Loading a file into the editor = an opportunity to use the connection. Open the tunnel / connection here
    // and import the schema list and completion map (they were not opened at connection selection).
    void ensureConnectionResources(connection);
  } catch (e) {
    errorMessage = toErrorMessage(e);
  }
};

/// Open the file specified by a deep link (`queryfolio://open/<path>`) / the CLI.
/// Switch to the target connection and then open the file. If the connection is not in the settings, show an error.
/// (receives the connection / fileName already verified by the backend to be under the storage area)
const openFileByTarget = async (connection: string, fileName: string) => {
  // A deep link to a running instance can, rarely, arrive before the initial load of the connection list
  // completes. So as not to discard it as "no such connection" while still empty, load first if not loaded.
  if (connections.length === 0) {
    await loadConnections();
  }
  if (!connections.some((c) => c.name === connection)) {
    errorMessage = `Connection '${connection}' is not defined in the config`;
    return;
  }
  // selectConnection is a no-op for the same connection (files are already loaded), and for a different
  // connection it switches and loads the file list. If overtaken, selectedConnection changes,
  // so the guard below does not open.
  await selectConnection(connection);
  if (selectedConnection !== connection) {
    return;
  }
  // If the file is not in the list, re-fetch the FILES pane. The CLI's
  // `queryfolio write <connection> <file-name>` creates files outside the running instance, so
  // if that connection is already selected (= selectConnection is a no-op), the file can be opened
  // in the editor yet never appears in the list.
  if (!files.includes(fileName)) {
    try {
      const latest = await api.listQueryFiles(connection);
      if (selectedConnection === connection) {
        setFileEntries(latest);
      }
    } catch {
      // The file can be opened even if refreshing the list fails (only a display issue).
      // It will be re-fetched the next time this connection is selected.
    }
    // If we moved to another connection during the fetch wait, touch neither that connection's list nor
    // the open target (selectFile opens on "the currently selected connection", so it would open
    // a same-named file on the switched-to connection).
    if (selectedConnection !== connection) {
      return;
    }
  } else {
    // Even for a file in the list, if the CLI's write rewrote its content, the modified time and size
    // have changed. Do not make opening wait for this (only a display issue)
    refreshFileEntries(connection);
  }
  // If the tab is already open, compare with the disk content before activating it.
  // The CLI's `queryfolio write` rewrites files outside this process, so waiting for the external change
  // polling (FILE_WATCH_INTERVAL_MS) would, even though you opened a query that was rewritten, **show the old SQL
  // for up to 2.5 seconds and let it be run as is**.
  // The check uses the same path as normal polling (local unsaved edits are treated as a conflict and
  // are not silently discarded).
  const opened = editorTabs.find(
    (t) => t.connection === connection && t.file === fileName,
  );
  if (opened) {
    await checkTabForExternalChange(opened.id);
    // If we moved to another connection while waiting for the comparison, do not touch the open target
    // (same guard as the list re-fetch above).
    if (selectedConnection !== connection) {
      return;
    }
    // A conflict found just now is left to the editor's Overwrite / Discard: selectFile would
    // take this open as "reopen to discard" and drop the unsaved edits without asking
    if (opened.conflicted) {
      await activateEditorTab(opened.id);
      return;
    }
  }
  await selectFile(fileName);
};

// ---- Reopening the tabs of the last session (CYBERNEURA-DEV-1538) ----
// What is remembered and why it is per machine: see lib/sessionTabs.ts.

const readLocalStorage = (key: string): string | null => {
  try {
    return localStorage.getItem(key);
  } catch {
    return null;
  }
};

/// Whether the tabs are reopened at launch (Settings; this machine only; on unless turned off)
let restoreTabsOnLaunch = $state(restoreEnabled(readLocalStorage(RESTORE_TABS_KEY)));
/// The launch-time restore has run (or was skipped). Nothing is saved before that: the empty tab
/// list of a starting app would overwrite the session it is about to restore.
let sessionRestoreSettled = $state(false);
/// Whether an empty tab list may be saved. False when the restore could not place saved tabs
/// because their connection is missing (the config failed to load, or an override command was
/// down): the saved list is then kept until the user opens a tab.
let sessionSaveArmed = false;

const setRestoreTabsOnLaunch = (enabled: boolean) => {
  restoreTabsOnLaunch = enabled;
  try {
    if (enabled) {
      localStorage.removeItem(RESTORE_TABS_KEY);
    } else {
      localStorage.setItem(RESTORE_TABS_KEY, "0");
      // Turned off: do not keep a list of what was open either
      localStorage.removeItem(SESSION_TABS_KEY);
    }
  } catch {
    // The setting then lasts for this session only
  }
  if (enabled) {
    // The tabs open now are the session from here on
    sessionSaveArmed = true;
  }
};

/// Write the open tabs to localStorage. Called from an effect on the page whenever the tab list
/// or the active tab changes (the SQL is not read, so typing does not get here).
const persistSessionTabs = () => {
  // Read the reactive state first so the calling effect tracks it even when nothing is written
  const session = buildSession(editorTabs, lastActiveTabByConnection, activeEditorTabId);
  if (!sessionRestoreSettled || !restoreTabsOnLaunch) {
    return;
  }
  if (!sessionSaveArmed) {
    if (session.tabs.length === 0) {
      return;
    }
    sessionSaveArmed = true;
  }
  try {
    localStorage.setItem(SESSION_TABS_KEY, JSON.stringify(session));
  } catch {
    // Not being able to remember the tabs must not get in the way of using them
  }
};

/// Reopen the query files that were open when the app last quit. Called once at launch, after the
/// connection list is loaded and before the files named on the command line / in a deep link
/// are opened (those then end up active).
///
/// Only the files are read. No connection is opened for a tab that is merely restored: the
/// active tab's connection is the only one that connects (activateEditorTab, as when the user
/// clicks a tab). Writable, manual transactions and result tabs are not restored.
///
/// @param activate - Whether to show the tab that was active. False when the launch names files
///   to open: one of those becomes the active tab, and the saved one's connection is not opened.
const restoreSessionTabs = async (activate = true) => {
  if (sessionRestoreSettled) {
    return;
  }
  try {
    if (!restoreTabsOnLaunch) {
      return;
    }
    const session = parseSession(readLocalStorage(SESSION_TABS_KEY));
    if (!session || session.tabs.length === 0) {
      sessionSaveArmed = true;
      return;
    }
    const plan = planRestore(
      session,
      connections.map((c) => c.name),
    );
    // Saved tabs of a missing connection: keep the saved list until a tab is opened (see above)
    sessionSaveArmed = plan.skipped === 0;
    const resetGen = connectionsResetGen;
    const reopened: SessionTab[] = [];
    let unreadable = 0;
    for (const target of plan.tabs) {
      let content: string | null = null;
      try {
        content = await api.readQueryFile(target.connection, target.file);
      } catch {
        // Deleted, renamed or moved since (or not readable right now): skip it
      }
      // The config was reloaded while reading: the tabs were discarded with it, and the plan
      // was made from the old connection list
      if (connectionsResetGen !== resetGen) {
        return;
      }
      if (content === null) {
        unreadable++;
        continue;
      }
      if (editorTabs.some((t) => t.connection === target.connection && t.file === target.file)) {
        continue;
      }
      const tab: EditorTab = {
        id: nextEditorTabId++,
        connection: target.connection,
        file: target.file,
        content,
        dirty: false,
        diskContent: content,
      };
      editorTabs = [...editorTabs, tab];
      reopened.push(target);
    }
    const idOf = (target: SessionTab): number | null =>
      editorTabs.find((t) => t.connection === target.connection && t.file === target.file)?.id ??
      null;
    for (const target of session.activeByConnection) {
      const id = idOf(target);
      if (id != null && !lastActiveTabByConnection.has(target.connection)) {
        lastActiveTabByConnection.set(target.connection, id);
      }
    }
    // No file could be read at all (the folder is not reachable right now, e.g. a synced or
    // network folder): keep the saved list rather than replace it with an empty one
    if (reopened.length === 0 && unreadable > 0) {
      sessionSaveArmed = false;
    }
    const missing = plan.skipped + unreadable;
    if (missing > 0) {
      toast.info(
        missing === 1
          ? "1 tab from the last session could not be reopened"
          : `${missing} tabs from the last session could not be reopened`,
        { description: "The file could not be read, or its connection is no longer in the config." },
      );
    }
    // Only when the user has not opened something else meanwhile
    const active = pickActive(session, reopened);
    const activeId = active ? idOf(active) : null;
    if (activate && activeId != null && activeEditorTabId == null) {
      await activateEditorTab(activeId);
    }
  } finally {
    sessionRestoreSettled = true;
  }
};

/// Close an editor tab. If unsaved, save before closing (best-effort).
/// When the active tab is closed, activate the right neighbor (or the left one if none).
const removeEditorTab = async (id: number, save: boolean) => {
  const tab = editorTabs.find((t) => t.id === id);
  if (!tab) {
    return;
  }
  // When closing a conflicted tab (external change vs local unsaved edits), do not silently lose either.
  // A normal dirty tab is saved before closing, but saving a conflicted tab would silently overwrite the external
  // change, and conversely discarding would silently lose the local edits. Which one to throw away should be left to
  // the user's explicit action (overwrite by saving / discard by reopening), so block the close and
  // prompt for resolution with a toast. save=false (closing because the file was deleted etc.) neither saves nor overwrites, so it is excluded.
  if (save && tab.conflicted) {
    toast.warning(
      `"${tab.file}" has unsaved edits conflicting with an external change`,
      {
        description:
          "Resolve it first with Overwrite or Discard in the editor toolbar, then close.",
      },
    );
    return;
  }
  // If an autosave is still scheduled for this tab, cancel it (so it does not run after closing)
  if (autoSavePendingTabId === id) {
    if (autoSaveTimer) {
      clearTimeout(autoSaveTimer);
      autoSaveTimer = null;
    }
    autoSavePendingTabId = null;
  }
  // A normal dirty tab is saved before closing (a conflicted tab was already blocked above, so it
  // does not reach here).
  if (save && tab.dirty) {
    // If saving fails, do not close (so unsaved content is not lost along with memory)
    if (!(await saveEditorTab(tab))) {
      return;
    }
    // If edited further during the save await, saveEditorTab leaves dirty set.
    // Abort the close so that edit is not lost (the autosave timer will commit it later)
    if (tab.dirty) {
      return;
    }
  }
  // Closing the connection's last tab disconnects it, which ends its manual transaction: ask,
  // and roll back explicitly (the default) rather than leave it to the closed connection.
  // After the save, so that a failed save does not leave the transaction rolled back for a
  // tab that stays open
  if (
    transactionOf(tab.connection) !== null &&
    !editorTabs.some((t) => t.id !== id && t.connection === tab.connection)
  ) {
    if (
      !(await confirmRollback(
        `"${tab.file}" is the last tab of ${tab.connection}, which has an open manual ` +
          "transaction. Closing it rolls the transaction back.",
        "Roll Back and Close",
      ))
    ) {
      return;
    }
    await finishTransaction(tab.connection, false, false);
    // Refused (a query is running): keep the tab, the transaction is still open
    if (transactionOf(tab.connection) !== null) {
      return;
    }
  }
  // The array may have changed during the awaits above, so re-obtain the position
  const index = editorTabs.findIndex((t) => t.id === id);
  if (index < 0) {
    return;
  }
  editorTabs = editorTabs.filter((t) => t.id !== id);
  dropEditorStatesOfClosedTabs();
  tabMruOrder = forgetMru(tabMruOrder, id);
  // If a tab is closed during cycling (with Ctrl held), the order snapshot is left
  // with a vanished ID. Proceeding as is would select a nonexistent tab and waste one step,
  // so abort the cycle itself (the next Ctrl+Tab is rebuilt from the current tab layout)
  if (tabCycle) {
    cancelTabCycle();
  }
  if (lastActiveTabByConnection.get(tab.connection) === id) {
    lastActiveTabByConnection.delete(tab.connection);
  }
  if (activeEditorTabId === id) {
    // After filter, the right-hand neighbor has moved up into the original index position
    const neighbor = editorTabs[index] ?? editorTabs[index - 1] ?? null;
    activeEditorTabId = null;
    if (neighbor) {
      await activateEditorTab(neighbor.id);
    }
  }
  // When all of this connection's editor tabs are closed, close the SSH tunnel / pool
  maybeDisconnectIfIdle(tab.connection);
};

const closeEditorTab = (id: number) => {
  void removeEditorTab(id, true);
};

const createFile = async (fileName: string) => {
  const connection = selectedConnection;
  if (!connection) {
    return;
  }
  try {
    const normalized = await api.createQueryFile(connection, fileName);
    // If the connection switched to another during creation, do not pollute the new connection's list and do not open
    if (selectedConnection !== connection) {
      return;
    }
    setFileEntries(await api.listQueryFiles(connection));
    await selectFile(normalized);
  } catch (e) {
    errorMessage = toErrorMessage(e);
  }
};

const deleteFile = async (fileName: string) => {
  const connection = selectedConnection;
  if (!connection) {
    return;
  }
  try {
    await api.deleteQueryFile(connection, fileName);
    // Close the open tab of the deleted file (the file is gone, so do not save)
    const victims = editorTabs.filter(
      (t) => t.connection === connection && t.file === fileName,
    );
    for (const v of victims) {
      await removeEditorTab(v.id, false);
    }
    // Update the list unless the connection switched in the course of closing the tab
    if (selectedConnection === connection) {
      setFileEntries(await api.listQueryFiles(connection));
    }
  } catch (e) {
    errorMessage = toErrorMessage(e);
  }
};

// Rename a file. Returns the normalized new file name on success, null on failure.
// If a tab has the target file open, save before renaming and follow it after success.
const renameFile = async (
  oldName: string,
  newName: string,
): Promise<string | null> => {
  // Even if the connection switches across awaits, do the rename against the connection at the start
  // (prevents mix-ups from a connection switch during flushPendingSave)
  const connection = selectedConnection;
  if (!connection) {
    return null;
  }
  // If a tab has the target file open, commit its unsaved content first
  const opened = editorTabs.some(
    (t) => t.connection === connection && t.file === oldName,
  );
  if (opened && !(await flushPendingSave())) {
    return null;
  }
  try {
    const normalized = await api.renameQueryFile(connection, oldName, newName);
    // If the connection switched during the rename, do not overwrite with the old connection's list
    if (selectedConnection === connection) {
      setFileEntries(await api.listQueryFiles(connection));
    }
    // Make the open tab's file name follow
    for (const t of editorTabs) {
      if (t.connection === connection && t.file === oldName) {
        t.file = normalized;
      }
    }
    errorMessage = null;
    return normalized;
  } catch (e) {
    errorMessage = toErrorMessage(e);
    return null;
  }
};

// Move a query file to another connection's folder (drag & drop from FILES to CONNECTIONS).
// Returns true on success; on failure sets errorMessage and returns false.
//
// The source (fromConnection) is received from the caller as **the connection at the time the drag started**.
// If we looked at selectedConnection, a connection switch during the drag would move a
// same-named file of another connection.
const moveFileToConnection = async (
  fileName: string,
  fromConnection: string,
  toConnection: string,
): Promise<boolean> => {
  if (fromConnection === toConnection) {
    return false;
  }
  // Save and close the tab that has the target file open **before moving**. The order is the key point:
  // - If we save after moving, the file is recreated at the source path.
  // - If we only save and leave it open, characters typed while waiting for the move I/O vanish in a state of
  //   "neither in the moved file nor in the UI". If we close it, that window does not exist.
  //
  // removeEditorTab(save=true) returns without closing the tab if saving fails or if it was edited further during
  // the save (it also cancels the autosave schedule inside). If it could not be fully closed, abort
  // the move itself. Reopening on the destination connection is left to the user —
  // swapping the tab's connection would stop matching the pool / SSH tunnel references (maybeDisconnectIfIdle).
  const openedTabs = editorTabs.filter(
    (t) => t.connection === fromConnection && t.file === fileName,
  );
  for (const tab of openedTabs) {
    await removeEditorTab(tab.id, true);
  }
  if (
    editorTabs.some(
      (t) => t.connection === fromConnection && t.file === fileName,
    )
  ) {
    return false;
  }
  try {
    await api.moveQueryFile(fromConnection, toConnection, fileName);
  } catch (e) {
    errorMessage = toErrorMessage(e);
    // There are paths where the move is rejected (a same-named file exists at the destination / an engine with a different extension /
    // they share a save folder). The file remains at the source, so reopen the closed
    // tab and return to the editing state (the content was saved before closing).
    // So as not to overwrite the original error even on failure, put errorMessage back last.
    const moveError = errorMessage;
    if (openedTabs.length > 0) {
      await openFileByTarget(fromConnection, fileName);
    }
    errorMessage = moveError;
    return false;
  }
  // Refresh the list currently shown whether it is the source or the destination
  // (it disappears from the source and appears at the destination). When a tab is closed, the neighboring tab can become
  // active and the selected connection can change to the destination, so looking only at the source
  // would leave the moved file out of the list.
  const shown = selectedConnection;
  if (shown === fromConnection || shown === toConnection) {
    setFileEntries(await api.listQueryFiles(shown));
  }
  errorMessage = null;
  return true;
};

// Copy the absolute path of a query file to the clipboard. Returns true on success.
// On failure, sets errorMessage and returns false.
const copyFilePath = async (fileName: string): Promise<boolean> => {
  const connection = selectedConnection;
  if (!connection) {
    return false;
  }
  try {
    const path = await api.queryFilePath(connection, fileName);
    await writeText(path);
    errorMessage = null;
    return true;
  } catch (e) {
    errorMessage = toErrorMessage(e);
    return false;
  }
};

// Save the content of an editor tab. Returns true on success.
// On failure, sets errorMessage while keeping dirty.
//
// force=false (default): an implicit save (autosave, save before closing, etc.). With the backend's
//   write_query_file_if_unchanged, write only when the known base (diskContent) matches the current
//   disk content (optimistic locking). If they differ, do not write and leave it to external change handling
//   (auto-merge or conflict detection). Returns true if the merge goes through cleanly and the tab becomes saved, false
//   if a conflict remains. Putting the check and the write adjacent in a single backend call
//   eliminates the TOCTOU of a frontend round trip.
// force=true: the user's explicit overwrite (Overwrite button). The intent is to replace the disk content
//   with the local content whatever it is, so write without checking.
//   (The auto-merge write-back does not use force but the CAS with expectedBase=disk directly.)
//
// Saves of one tab run one after the other: two at once could both pass the check, and the older
// content could then be written last.
const saveEditorTab = (
  tab: EditorTab,
  opts: { force?: boolean } = {},
): Promise<boolean> => {
  const running = savesInFlight.get(tab.id);
  const save = running
    ? running.then(() => saveEditorTabNow(tab, opts))
    : saveEditorTabNow(tab, opts);
  savesInFlight.set(tab.id, save);
  void save.then(() => {
    if (savesInFlight.get(tab.id) === save) {
      savesInFlight.delete(tab.id);
    }
  });
  return save;
};

/// Never rejects (a failure is reported through errorMessage)
const savesInFlight = new Map<number, Promise<boolean>>();

const saveEditorTabNow = async (
  tab: EditorTab,
  opts: { force?: boolean },
): Promise<boolean> => {
  // If edited further during the write, that stale save completion must not
  // clear the dirty of the new edit (prevents lost updates). Remember the saved content and clear dirty on completion
  // only if the content has not changed.
  const saved = tab.content;
  const expectedBase = tab.diskContent;
  try {
    if (!opts.force) {
      // CAS write in the backend. If it cannot write, there is an external change.
      let wrote: boolean;
      try {
        wrote = await api.writeQueryFileIfUnchanged(
          tab.connection,
          tab.file,
          saved,
          expectedBase,
        );
      } catch (e) {
        errorMessage = `Failed to save the file: ${toErrorMessage(e)}`;
        return false;
      }
      if (!wrote) {
        // The disk differs from the base = there is an external change. Do not silently overwrite; leave it to external change handling
        // (auto-merge / conflict detection). If the auto-merge goes through cleanly the tab becomes saved
        // (dirty=false), so return that actual result (so that close / reload / rename do not mistake
        // a successful merge for a "save failure" and abort).
        await checkTabForExternalChange(tab.id);
        const after = editorTabs.find((t) => t.id === tab.id);
        return !!after && !after.dirty && !after.conflicted;
      }
      // Wrote it -> state settled.
      tab.diskContent = saved;
      tab.conflicted = false;
      if (tab.content === saved) {
        tab.dirty = false;
      }
      refreshFileEntries(tab.connection);
      return true;
    }
    await api.writeQueryFile(tab.connection, tab.file, saved);
    // Remember the content we wrote as the known disk content. This keeps the external change
    // watcher from mistaking "our own save" for an external change.
    tab.diskContent = saved;
    // An explicit save / auto-merge save went through = the local content has been reflected on the disk.
    // The conflict state is resolved, so lift the autosave suppression.
    tab.conflicted = false;
    if (tab.content === saved) {
      tab.dirty = false;
    }
    refreshFileEntries(tab.connection);
    return true;
  } catch (e) {
    errorMessage = `Failed to save the file: ${toErrorMessage(e)}`;
    return false;
  }
};

// A save or external change alters the file's modified time and size, so if that connection's list is being shown,
// re-fetch it (the FILES pane shows time and size in descending order of modified time. CYBERNEURA-DEV-774).
// It is only a display issue, so ignore failures and do not make callers wait (separate from whether the save succeeded).
const refreshFileEntries = (connection: string) => {
  if (selectedConnection !== connection) {
    return;
  }
  // Version at the time the fetch started. If the list was rewritten before resolution (a later-started fetch,
  // file creation / deletion, etc.), do not overwrite with this stale result
  const version = ++fileEntriesVersion;
  void api
    .listQueryFiles(connection)
    .then((latest) => {
      // If we moved to another connection while waiting for the fetch, do not overwrite that list either
      if (selectedConnection !== connection || version !== fileEntriesVersion) {
        return;
      }
      // Most periodic fetches show no change, so do not rewrite if identical (avoids re-rendering)
      const same =
        latest.length === fileEntries.length &&
        latest.every(
          (e, i) =>
            e.file_name === fileEntries[i].file_name &&
            e.modified_ms === fileEntries[i].modified_ms &&
            e.size === fileEntries[i].size,
        );
      if (!same) {
        setFileEntries(latest);
      }
    })
    .catch(() => {});
};

// Save the active editor tab (for explicit saves from the Toolbar etc.)
const saveCurrentFile = async (): Promise<boolean> => {
  const tab = getActiveEditorTab();
  if (!tab) {
    return true;
  }
  return saveEditorTab(tab);
};

/// For the active conflicted tab, discard the local unsaved edits and re-read the disk content.
/// A means to explicitly invoke, from an always-reachable UI (the toolbar), the same effect as the warning text's
/// "reopen the file to discard" (an escape hatch for cases where the reopen path is unreachable, e.g. clicking the
/// selected file again becomes Rename).
const discardActiveFileConflict = async (): Promise<void> => {
  const tab = getActiveEditorTab();
  if (!tab || !tab.conflicted) {
    return;
  }
  const { id, connection, file } = tab;
  let disk: string;
  try {
    disk = await api.readQueryFile(connection, file);
  } catch (e) {
    errorMessage = toErrorMessage(e);
    return;
  }
  // If the tab was closed / moved to another connection / the file name changed during the load await
  // do not apply (an old load must not break the current state).
  const cur = editorTabs.find((t) => t.id === id);
  if (
    !cur ||
    selectedConnection !== connection ||
    cur.connection !== connection ||
    cur.file !== file
  ) {
    return;
  }
  cur.content = disk;
  cur.diskContent = disk;
  cur.dirty = false;
  cur.conflicted = false;
  cancelPendingSaveFor(id);
  conflictNotified.delete(id);
  toast.info(`Reloaded "${file}" (discarded unsaved edits)`);
};

/// For the active conflicted tab, overwrite the disk with the local edits (the user's
/// explicit intent to overwrite). It writes with force, bypassing the CAS, so it intentionally replaces the external change.
const overwriteActiveFileConflict = async (): Promise<boolean> => {
  const tab = getActiveEditorTab();
  if (!tab) {
    return true;
  }
  return saveEditorTab(tab, { force: true });
};

/// Schedule (re-arm) the debounced autosave for the given tab. Any existing schedule is cancelled
/// (matching the existing spec that autosave targets only one tab at a time).
const scheduleAutoSave = (tabId: number) => {
  autoSavePendingTabId = tabId;
  if (autoSaveTimer) {
    clearTimeout(autoSaveTimer);
  }
  autoSaveTimer = setTimeout(() => {
    autoSaveTimer = null;
    const id = autoSavePendingTabId;
    autoSavePendingTabId = null;
    const target = editorTabs.find((t) => t.id === id);
    // Do not implicitly save a conflicted tab (the CAS in saveEditorTab protects this too, but to avoid a useless read
    // reject it here as well). saveEditorTab has no force, so if an external write came in during
    // the debounce, the CAS before writing detects it and, without overwriting, leaves it to conflict detection.
    if (target && target.dirty && !target.conflicted) {
      void saveEditorTab(target);
    }
  }, AUTO_SAVE_DELAY_MS);
};

/// Change notification from the editor. Updates the active tab's content and schedules
/// a debounced autosave. The schedule targets the tab being edited.
const updateEditorContent = (content: string) => {
  const tab = getActiveEditorTab();
  if (!tab || content === tab.content) {
    return;
  }
  tab.content = content;
  tab.dirty = true;
  // Do not schedule an implicit autosave during a conflict (so external changes are not silently overwritten).
  // The edit is reflected, but resolution is left to the user's explicit action (toolbar Overwrite / Discard).
  // If the edit makes the content match the disk, the next watcher tick resolves the conflict automatically.
  if (!tab.conflicted) {
    scheduleAutoSave(tab.id);
  }
};

/// The active schema of a connection, whether or not it is the selected one.
/// undefined when it cannot be determined (the backend could not be asked)
const currentSchemaOf = async (
  connection: string,
): Promise<string | null | undefined> => {
  if (selectedConnection === connection) {
    return activeSchema;
  }
  // Same resolution as applyConnectionContext (the config default if there is no override)
  const defaultSchema =
    connections.find((c) => c.name === connection)?.schema ?? null;
  let schema: string | null;
  try {
    schema = (await api.getActiveSchema(connection)) ?? defaultSchema;
  } catch {
    return undefined;
  }
  // If we returned to that connection while waiting, the frontend's value is the latest
  return selectedConnection === connection ? activeSchema : schema;
};

/// Write the `-- 📝` result log back to a tab that **became inactive** after execution
/// (CYBERNEURA-DEV-858). Writing back to the active tab is done by SqlEditor.writeRunLog
/// (as a CodeMirror change to keep the cursor while editing).
///
/// Rewrites the tab body (tab.content) directly without going through the editor. The decision uses the same
/// planRunLogWrite as the editor path (range matching, re-fetching the label), and in addition:
/// - The tab was closed / moved to another connection -> do not write (stale)
/// - The executed connection's active schema changed since execution started -> do not write
///   (while another connection is open, activeSchema belongs to that other connection, so ask the backend)
/// - A tab in conflict with an external change -> do not write (conflicted). Resolution is left to the user's explicit action
///
/// An unedited CRLF file keeps tab.content as CRLF, but CodeMirror builds the target at positions
/// normalized to LF, so align to LF before matching.
///
/// If the tab becomes active again while waiting for the schema query, return "active"
/// (the caller rewrites via the editor path; the displayed body is not replaced wholesale).
///
/// Save right after writing. Autosave can hold a schedule for only one tab, so scheduling here
/// would steal the schedule of another tab being edited.
const writeRunLogToInactiveTab = async (
  tabId: number,
  connection: string,
  expectedSchema: string | null,
  target: RunTarget,
  buildBlock: (label: string) => string,
): Promise<RunLogOutcome | "active"> => {
  const findTab = () =>
    editorTabs.find((t) => t.id === tabId && t.connection === connection);
  if (!findTab()) {
    return "stale";
  }
  const schema = await currentSchemaOf(connection);
  if (schema === undefined) {
    return "stale";
  }
  const tab = findTab();
  if (!tab) {
    return "stale";
  }
  if (activeEditorTabId === tabId) {
    return "active";
  }
  if (schema !== expectedSchema) {
    return "stale";
  }
  if (tab.conflicted) {
    return "conflicted";
  }
  // As with CodeMirror, normalize line breaks to LF before matching (target positions are LF-based).
  // Even when written via the editor path, doc.toString() returns LF, so the result is the same
  const doc = tab.content.replace(/\r\n?/g, "\n");
  const write = planRunLogWrite(doc, target, buildBlock);
  if (typeof write === "string") {
    return write;
  }
  tab.content = doc.slice(0, write.from) + write.insert + doc.slice(write.to);
  tab.dirty = true;
  // If a stale schedule remains for this tab, remove it (we save the current content below, so it would be redundant)
  cancelPendingSaveFor(tabId);
  // CAS save. Even on failure it stays in the tab as dirty, and errorMessage reports it
  void saveEditorTab(tab);
  return "written";
};

/// Insert a SQL snippet from the history panel / schema browser.
/// Append to the end of the open file (append rather than replace, so as not to
/// overwrite existing edits). Does not execute. Returns true if inserted.
/// Reflection into the editor is done by the $effect on the SqlEditor side.
const insertSqlSnippet = (sql: string): boolean => {
  if (!selectedConnection) {
    toast.warning("Select a connection first");
    return false;
  }
  const tab = getActiveEditorTab();
  if (!tab) {
    toast.warning("Select or create a query file first");
    return false;
  }
  const trimmed = tab.content.replace(/\s+$/, "");
  updateEditorContent(trimmed ? `${trimmed}\n\n${sql}\n` : `${sql}\n`);
  return true;
};

/// Generate SQL with AI from a natural-language instruction and insert it into the editor
/// (not run automatically. The user runs it after reviewing the content).
/// Returns true on success (used to decide whether to close the input field).
const generateSql = async (instruction: string): Promise<boolean> => {
  if (!selectedConnection) {
    toast.warning("Select a connection first");
    return false;
  }
  if (!getActiveEditorTab()) {
    toast.warning("Select or create a query file first");
    return false;
  }
  if (!instruction.trim()) {
    toast.warning("Enter an instruction for the SQL to generate");
    return false;
  }
  if (aiGenerating) {
    return false;
  }
  aiGenerating = true;
  try {
    const sql = await api.aiGenerateSql(selectedConnection, instruction);
    if (!sql.trim()) {
      toast.warning("The AI returned an empty response");
      return false;
    }
    // If the connection / file selection is lost during generation, nothing is inserted
    // (insertSqlSnippet shows a warning), so notify only on success
    if (!insertSqlSnippet(sql)) {
      return false;
    }
    toast.success("Generated SQL inserted into the editor");
    return true;
  } catch (e) {
    toast.error("Failed to generate SQL", {
      description: toErrorMessage(e),
    });
    return false;
  } finally {
    aiGenerating = false;
  }
};

/// From the SQL and error message recorded in the tab, ask the AI for a fix suggestion and
/// write it to the tab (not run automatically. The user inserts it into the editor with Apply).
const fixSqlWithAi = async (tabId: number) => {
  const tab = resultTabs.find((t) => t.id === tabId);
  if (!tab || !tab.error || !tab.sql.trim()) {
    return;
  }
  // Prevent double execution (the button is disabled too, but guard defensively)
  if (tab.fixing) {
    return;
  }
  // If Re-run during the query produces a different execution result, keep the execution time
  // so we do not write a fix suggestion for the old error
  const requestedExecutedAt = tab.executedAt;
  tab.fixing = true;
  try {
    const fixed = await api.aiFixSql(
      tab.connection,
      tab.sql,
      tab.error,
      effectiveWritable(tab.connection),
    );
    // If the tab was discarded during the query (settings reload etc.) or the result was
    // replaced by a re-run, discard the old fix suggestion
    const current = resultTabs.find((t) => t.id === tabId);
    if (!current || current.executedAt !== requestedExecutedAt) {
      return;
    }
    if (!fixed.explanation && !fixed.sql) {
      toast.warning("The AI returned an empty response");
      return;
    }
    tab.fixSuggestion = fixed;
  } catch (e) {
    toast.error("Failed to get a fix suggestion", {
      description: toErrorMessage(e),
    });
  } finally {
    tab.fixing = false;
  }
};

/// Insert the AI's fix suggestion into the editor and close the suggestion display (does not execute).
/// If it could not be inserted (no connection / file selected, connection switched), keep the suggestion.
const applyFixSuggestion = (tabId: number) => {
  const tab = resultTabs.find((t) => t.id === tabId);
  if (!tab?.fixSuggestion?.sql) {
    return;
  }
  // Result tabs persist across connections, so switching connections while a suggestion is displayed
  // would insert into a file of another connection (another dialect). Prevent the wrong insertion
  if (selectedConnection !== tab.connection) {
    toast.warning(
      `This suggestion is for '${tab.connection}'. Switch back to that connection to apply it.`,
    );
    return;
  }
  if (insertSqlSnippet(tab.fixSuggestion.sql)) {
    toast.success("Fixed SQL inserted into the editor");
    tab.fixSuggestion = null;
  }
};

/// Discard the AI's fix suggestion and close the suggestion display.
const dismissFixSuggestion = (tabId: number) => {
  const tab = resultTabs.find((t) => t.id === tabId);
  if (tab) {
    tab.fixSuggestion = null;
  }
};

/// Number of query executions that have finished (any connection, success or not).
/// HistoryPane reloads on its change: queries on different connections run in parallel,
/// so "is any query running" may stay true across a finished query and cannot be the trigger
let queryCompletions = $state(0);

/// Connections applying cell edits (running run_statements). Included in isConnectionRunning
/// to suppress parallel execution on the same connection, as with query execution.
let applyingConnections = $state(new Set<string>());

/// The id of the connection's open manual transaction (null = Auto)
const transactionOf = (connection: string): number | null =>
  transactions.get(connection) ?? null;

const isTransactionPending = (connection: string): boolean => transactionPending.has(connection);

/// Connections that ran DDL inside their transaction: the completion map was re-read on another
/// connection, which does not see uncommitted DDL, so it is read again after the commit
const schemaChangedInTransaction = new Set<string>();

const setTransaction = (connection: string, id: number | null) => {
  transactionsVersion++;
  const next = new Map(transactions);
  if (id === null) {
    next.delete(connection);
  } else {
    next.set(connection, id);
  }
  transactions = next;
};

const setTransactionPending = (connection: string, pending: boolean) => {
  const next = new Set(transactionPending);
  if (pending) {
    next.add(connection);
  } else {
    next.delete(connection);
  }
  transactionPending = next;
};

/// Whether the connection's transaction changed since a run was asked for (the run then does
/// not happen: a statement meant for the transaction must not run auto-committed, and one meant
/// for Auto must not land in a transaction)
const transactionChangedSince = (connection: string, expected: number | null): boolean => {
  if (transactionOf(connection) === expected) {
    return false;
  }
  toast.warning(
    `The transaction mode of ${connection} changed while the run was being prepared. ` +
      "Run it again.",
  );
  return true;
};

/// Ask before something that rolls the connection's manual transaction back. Resolves to false
/// when the dialog cannot be shown (keep the transaction)
const confirmRollback = (message: string, okLabel: string): Promise<boolean> =>
  ask(message, {
    title: "Manual transaction",
    kind: "warning",
    okLabel,
    cancelLabel: "Cancel",
  }).catch(() => false);

/// Ask before something that throws away the pending changes of the result grid. Resolves to
/// false when the dialog cannot be shown (keep the changes)
const confirmDiscard = (
  message: string,
  okLabel: string,
  title = "Pending changes",
): Promise<boolean> =>
  ask(message, {
    title,
    kind: "warning",
    okLabel,
    cancelLabel: "Cancel",
  }).catch(() => false);

/// Result tabs with a confirmation showing (a second click does not open another)
const tabPrompts = new Set<number>();

/// Show a confirmation about a result tab, one at a time (false while another is up)
const confirmForTab = async (
  tabId: number,
  show: () => Promise<boolean>,
): Promise<boolean> => {
  if (tabPrompts.has(tabId)) {
    return false;
  }
  tabPrompts.add(tabId);
  try {
    return await show();
  } finally {
    tabPrompts.delete(tabId);
  }
};

/// Re-read the open transactions from the backend, the source of truth: a cancel that could
/// not stop its statement discards the connection's pool, and the transaction with it. Warns
/// about a transaction that ended without the user ending it
const syncTransactions = async () => {
  const version = transactionsVersion;
  let open: api.OpenTransaction[];
  try {
    open = await api.listTransactions();
  } catch {
    return;
  }
  if (version !== transactionsVersion) {
    return;
  }
  const next = new Map<string, number>();
  for (const tx of open) {
    next.set(tx.connection, tx.id);
  }
  for (const [connection, id] of transactions) {
    if (next.get(connection) !== id) {
      toast.warning(`The manual transaction on ${connection} ended`, {
        description:
          "Its connection was closed, so the server rolled it back. Switch to Manual to " +
          "start a new one.",
      });
    }
  }
  transactions = next;
};

/// Start a manual transaction on the connection (Manual in the editor toolbar)
const startTransaction = async (connection: string): Promise<boolean> => {
  if (
    isTransactionPending(connection) ||
    isReconnecting(connection) ||
    transactionOf(connection) !== null
  ) {
    return false;
  }
  // The reload asked about the transactions open when it started; one begun meanwhile would
  // be dropped by its reset without asking
  if (reloadsInProgress > 0) {
    toast.warning("The config is reloading. Switch to Manual once it finishes.");
    return false;
  }
  setTransactionPending(connection, true);
  try {
    setTransaction(connection, await api.beginTransaction(connection));
    return true;
  } catch (e) {
    toast.error("Could not start the transaction", { description: toErrorMessage(e) });
    return false;
  } finally {
    setTransactionPending(connection, false);
  }
};

/// Commit or roll back the connection's transaction. restart = stay in Manual with a new
/// transaction (the toolbar's Commit / Rollback); otherwise the connection goes back to Auto.
/// The transaction ends even when this fails (the backend closes its connection, and the server
/// rolls back what was not committed)
const finishTransaction = async (
  connection: string,
  commit: boolean,
  restart: boolean,
): Promise<boolean> => {
  const id = transactionOf(connection);
  if (id === null) {
    return true;
  }
  if (isTransactionPending(connection)) {
    return false;
  }
  // The running statement holds the session; ending under it would wait for it, and a Commit
  // must not take in a statement whose result the user has not seen
  if (isConnectionRunning(connection)) {
    toast.warning("A query is running on this connection. Wait for it or cancel it first.");
    return false;
  }
  setTransactionPending(connection, true);
  let ok = true;
  // Whether the transaction ended. The backend ends it even when COMMIT / ROLLBACK fails, but
  // a failed call may not have reached it: then ask, and keep it if it is (or may be) open
  let ended = true;
  try {
    await api.endTransaction(connection, id, commit);
  } catch (e) {
    ok = false;
    toast.error(commit ? "Commit failed" : "Rollback failed", {
      description: toErrorMessage(e),
    });
    const open = await api.listTransactions().catch(() => null);
    ended = open !== null && !open.some((t) => t.connection === connection && t.id === id);
  }
  if (ended) {
    setTransaction(connection, null);
  }
  setTransactionPending(connection, false);
  if (schemaChangedInTransaction.delete(connection) && commit && ok) {
    refreshSchemaAfterStatement(connection, "ALTER");
  }
  if (ok) {
    toast.success(commit ? `Committed (${connection})` : `Rolled back (${connection})`);
    if (restart) {
      await startTransaction(connection);
    }
  }
  maybeDisconnectIfIdle(connection);
  return ok;
};

/// Switch the connection between Auto and Manual. Leaving Manual rolls the open transaction
/// back, after asking
const setManualTransaction = async (connection: string, manual: boolean): Promise<boolean> => {
  if (manual) {
    return startTransaction(connection);
  }
  if (transactionOf(connection) === null) {
    return true;
  }
  if (
    !(await confirmRollback(
      `Switching ${connection} back to Auto rolls back the open transaction.`,
      "Roll Back",
    ))
  ) {
    return false;
  }
  return finishTransaction(connection, false, false);
};

/// Return whether any tab is running a query on the given connection.
/// The backend's cancel registry manages only the last execution per connection,
/// so parallel execution on the same connection is suppressed on the frontend side
/// (allowing it would mix up or miss cancel targets).
/// Cell-edit application (applyingConnections) is also treated as running.
const isConnectionRunning = (connection: string): boolean =>
  // Between ending a transaction and the next BEGIN, a statement would run auto-committed
  isTransactionPending(connection) ||
  isReconnecting(connection) ||
  resultTabs.some((t) => t.running && t.connection === connection) ||
  applyingConnections.has(connection) ||
  // AI chat tool execution also uses this connection's pool. If it is cut during execution,
  // the in-flight connection breaks and the next tool round trip would reopen an
  // untracked tunnel
  chatRunningConnections.has(connection);

/// Number of database switches (setActiveSchema) in flight per connection. A count, because two
/// switches can overlap and the first to finish must not lift the guard for the other
const schemaSwitchingConnections = new SvelteMap<string, number>();

/// How often the user switched the database per connection. Run and Log compares it to notice a
/// switch away and back, which the name of the active database does not show
const schemaSwitches = new Map<string, number>();
const schemaSwitchesOf = (connection: string | null): number =>
  (connection !== null && schemaSwitches.get(connection)) || 0;

/// Reconnects in flight, with a number: a forced one can start while another runs, and the older
/// must not clear the mark of the newer
const reconnectingConnections = new SvelteMap<string, number>();
let reconnectSeq = 0;
/// Counts the forced reconnects. The TABLES / KEYS panes load again when it changes: a load that
/// was in flight failed with the old connection
let forcedReconnects = $state(0);
const outputFetches = new SvelteMap<string, number>();

const isReconnecting = (connection: string) => reconnectingConnections.has(connection);

/// Why the connection cannot be reconnected now (null = it can). The user's Reconnect (force) ends
/// whatever is running, because work that never answers is the usual reason to press it; only a
/// config reload is waited for, which drops every connection by itself
const reconnectBlocker = (connection: string, force = true): string | null => {
  if (reloadsInProgress > 0) {
    return "Wait for the connection settings to finish updating.";
  }
  if (force) {
    return null;
  }
  if (schemaSwitchingConnections.has(connection)) {
    return "Wait for the connection settings to finish updating.";
  }
  if (isConnectionRunning(connection) || outputFetches.has(connection)) {
    return "Wait for the current operation to finish before reconnecting.";
  }
  return null;
};

const reconnect = async (connection: string, mode: api.ReconnectMode = "manual") => {
  const hasEditorTab = editorTabs.some((tab) => tab.connection === connection);
  if (
    reconnectBlocker(connection, mode === "manual") ||
    (!hasEditorTab && (mode !== "manual" || selectedConnection !== connection))
  ) {
    return;
  }
  const seq = ++reconnectSeq;
  reconnectingConnections.set(connection, seq);
  const resetGen = connectionsResetGen;
  if (mode === "manual") {
    // A batch waiting between two statements has nothing the backend could end
    for (const tab of resultTabs) {
      if (tab.running && tab.batch !== null && tab.connection === connection) {
        batchCancelRequests.add(tab.id);
        stopBatchErrorPrompts((prompt) => prompt.tabId === tab.id);
      }
    }
    // The backend drops the transaction with its connection (the toolbar asked first)
    if (transactionOf(connection) !== null) {
      setTransaction(connection, null);
    }
    resourcesLoaded.delete(connection);
    bumpConnectionLifecycle(connection);
  }
  try {
    if (
      await api.reconnect(connection, mode) &&
      resetGen === connectionsResetGen &&
      selectedConnection === connection
    ) {
      void ensureConnectionResources(connection);
    }
  } catch (e) {
    if (resetGen === connectionsResetGen && reloadsInProgress === 0) {
      resourcesLoaded.delete(connection);
      toast.error(`Could not reconnect to ${connection}`, {
        description: toErrorMessage(e),
      });
    }
  } finally {
    const latest = reconnectingConnections.get(connection) === seq;
    if (latest) {
      reconnectingConnections.delete(connection);
    }
    if (mode === "manual") {
      void syncTransactions();
      if (latest) {
        forcedReconnects += 1;
      }
    }
    if (
      latest &&
      resetGen === connectionsResetGen &&
      (hasEditorTab || selectedConnection !== connection)
    ) {
      maybeDisconnectIfIdle(connection);
    }
  }
};

const recoverAfterCancellation = (connection: string, phase: api.QueryPhase | null) =>
  reconnect(connection, phase === "connecting" ? "cancelled_while_connecting" : "after_cancellation");

/// Why a batch / Submit cannot start on the connection right now (null = it can). Checked
/// synchronously right before executeBatchInTab marks the tab running (Submit: before it
/// registers in applyingConnections), so nothing can slip in between. retry = what to do again
const batchStartBlocker = (
  connection: string,
  retry = "Run the statements again",
): string | null => {
  if (reloadsInProgress > 0) {
    return `The config is reloading. ${retry} once it finishes.`;
  }
  if (schemaSwitchingConnections.has(connection)) {
    return `The database is being switched. ${retry} once it finishes.`;
  }
  return null;
};

/// Whether a batch of selected statements is running on the connection
const isBatchRunning = (connection: string): boolean =>
  resultTabs.some(
    (t) => t.running && t.batch !== null && t.connection === connection,
  );

/// Decide the tab to write the execution result to.
/// If there is an active non-pinned tab that is not running, reuse it; otherwise create a new tab.
/// On reaching the limit, discard the oldest non-pinned tab that is not running.
/// A tab with pending changes is neither reused nor discarded: checking a value with another
/// SELECT before Submit must not lose the edits (CYBERNEURA-DEV-1657).
/// Returns null when no room can be made (already notified by toast).
const prepareTargetTab = (newTab = false): ResultTab | null => {
  const current = resultTabs.find((t) => t.id === activeTabId);
  // A running tab is not reused: queries on different connections run in parallel, so
  // the active tab may still be running another connection's query. Reusing it would
  // overwrite that query's result, so the new query gets its own tab.
  // newTab: always open a new tab (following a foreign key keeps the result it came from)
  if (
    !newTab &&
    current &&
    !current.pinned &&
    !current.running &&
    pendingChangesOf(current.id) === 0
  ) {
    return current;
  }
  if (resultTabs.length >= MAX_RESULT_TABS) {
    // A running tab is not discarded either (its result would be thrown away on completion).
    // With newTab the active tab is the result being navigated from, so it stays too
    const oldest = resultTabs
      .filter(
        (t) =>
          !t.pinned &&
          !t.running &&
          pendingChangesOf(t.id) === 0 &&
          !(newTab && t.id === activeTabId),
      )
      .reduce<ResultTab | null>(
        (acc, t) => (acc === null || t.executedAt < acc.executedAt ? t : acc),
        null,
      );
    // Tab management notifications use toast so they do not cover the results pane
    if (!oldest) {
      toast.warning(
        "All result tabs are pinned, running or holding pending changes. " +
          "Unpin or close a tab, or submit or cancel its changes, to run a new query.",
      );
      return null;
    }
    resultTabs = resultTabs.filter((t) => t.id !== oldest.id);
  }
  const tab: ResultTab = {
    id: nextTabId++,
    pinned: false,
    sql: "",
    connection: "",
    schema: null,
    executedAt: Date.now(),
    result: null,
    error: null,
    cancelled: false,
    cancelMessage: null,
    running: false,
    phase: null,
    fixing: false,
    fixSuggestion: null,
    batch: null,
  };
  resultTabs = [...resultTabs, tab];
  // Return a reference via the $state proxy, not the raw object
  // (rewriting a raw reference is not reflected reactively)
  return resultTabs[resultTabs.length - 1];
};

/// Run a query with the connection / SQL recorded in the tab and write the result to the tab.
/// On success returns that result (null on error, cancel, or tab discard).
/// Used by the caller to post-process the result (writing back the 📝 marker log etc.)
///
/// afterRun runs after a successful query **while the tab is still running**, so that work the
/// run depends on (the Run and Log re-fetch) keeps the connection marked as running and can be
/// stopped by Cancel. It must handle its own errors (a throw would be taken for a query failure)
///
/// rerun: the database a re-run was agreed to run on (the backend refuses any other). Any other
/// run is tied to `tab.schema` the same way (CYBERNEURA-DEV-1718): the tab is labelled with that
/// database, and a switch while the run is getting a connection would otherwise put another
/// database's rows under its name — cell edits made on them would then be submitted to it
///
/// onError receives the message when the run failed (not when it was cancelled or its tab was
/// discarded)
const executeTab = async (
  tab: ResultTab,
  afterRun?: (result: QueryResult, setPhase: api.QueryPhaseListener) => Promise<void>,
  rerun?: { expectedSchema: string | null },
  onError?: (message: string) => void,
): Promise<QueryResult | null> => {
  tab.running = true;
  tab.phase = "connecting";
  // Clear before running so a failure does not lead to mistaking or wrongly exporting the previous result
  tab.result = null;
  tab.error = null;
  tab.cancelled = false;
  // A fix suggestion for the previous error becomes stale on re-run, so discard it
  tab.fixSuggestion = null;
  tab.executedAt = Date.now();
  // Monotonic, for the elapsed time of the notification (the wall clock can jump)
  const startedAt = performance.now();
  activeTabId = tab.id;
  let result: QueryResult | null = null;
  let error: string | null = null;
  let cancelled = false;
  let cancelMessage: string | null = null;
  const setPhase: api.QueryPhaseListener = (phase) => {
    tab.phase = phase;
  };
  const transaction = transactionOf(tab.connection);
  try {
    result = await api.runQuery(
      tab.connection,
      tab.sql,
      undefined,
      effectiveWritable(tab.connection),
      undefined,
      undefined,
      transaction,
      undefined,
      setPhase,
      rerun,
      rerun ? undefined : { expectedSchema: tab.schema },
    );
    if (afterRun) {
      await afterRun(result, setPhase);
    }
  } catch (e) {
    const message = toErrorMessage(e);
    // An abort by cancel is not an error; show it as "Query cancelled"
    if (api.isStoppedByUser(message)) {
      cancelled = true;
      cancelMessage = message;
    } else {
      error = message;
    }
  }
  const stoppedPhase = tab.phase;
  tab.running = false;
  tab.phase = null;
  queryCompletions += 1;
  // A cancel that could not stop the statement discards the pool, and the transaction with it
  if (transaction !== null) {
    void syncTransactions();
  }
  // If the tab was discarded during execution (settings reload etc.),
  // discard the result instead of writing to a nonexistent tab (a detached object)
  if (!resultTabs.some((t) => t.id === tab.id)) {
    return null;
  }
  tab.result = result;
  tab.error = error;
  tab.cancelled = cancelled;
  tab.cancelMessage = cancelMessage;
  if (error !== null) {
    onError?.(error);
    // A displayed run refused because another database is active: the screen may be the one
    // out of step (switches that overlapped). Take the backend's value, or every run from
    // this screen would be refused the same way
    if (!rerun && isSchemaChangedError(error)) {
      void resyncActiveSchema(tab.connection);
    }
  }
  reportFinishedRun(
    tab.id,
    singleRunReport(tab.connection, performance.now() - startedAt, result, error, cancelled),
  );
  if (result) {
    refreshSchemaAfterStatement(tab.connection, tab.sql);
    if (transaction !== null && changesSchema(tab.sql)) {
      schemaChangedInTransaction.add(tab.connection);
    }
  }
  // If `\c` switched the active schema, make the display follow
  // (the switch itself is already done in the backend)
  if (result?.switched_schema) {
    // The check query ran on the post-switch database,
    // so align the schema recorded in the tab with it too
    tab.schema = result.switched_schema;
    applySwitchedSchema(tab.connection, result.switched_schema);
  }
  if (cancelled) {
    void recoverAfterCancellation(tab.connection, stoppedPhase);
  }
  // The tunnel cannot be cut while a query is running, so if only the query kept running after
  // all editor tabs were closed, re-evaluate the disconnect at this point, when it completes.
  maybeDisconnectIfIdle(tab.connection);
  return result;
};

/// Result tab whose end was handed to the OS as a notification and that the user has not come
/// back to yet. When the window gets the focus again it is selected (a click on the notification
/// brings the app to the front; selecting the tab finishes the job). The plugin does not report
/// whether the OS actually showed it (notifications may be off), so this is "requested".
let notifiedTabId: number | null = null;

/// Tell the backend that a run finished (it decides whether to show an OS notification:
/// long enough and the window in the background; CYBERNEURA-DEV-1480). Fire and forget: a
/// notification is a convenience, so a failure is only logged.
const reportFinishedRun = (tabId: number, report: FinishedQuery | null) => {
  if (!report) {
    return;
  }
  api
    .notifyQueryFinished(report)
    .then((shown) => {
      if (!shown) {
        return;
      }
      // Already back in the window while the answer was on its way: select it now, instead of
      // leaving it for the next time the window gets the focus (which would then be a surprise)
      if (document.hasFocus()) {
        selectResultTab(tabId);
      } else {
        notifiedTabId = tabId;
      }
    })
    .catch((e) => console.warn("[notify] failed to report a finished query:", e));
};

/// Called when the window gets the focus: select the result tab of the last notification.
const revealNotifiedTab = () => {
  const id = notifiedTabId;
  notifiedTabId = null;
  if (id !== null && resultTabs.some((t) => t.id === id)) {
    activeTabId = id;
  }
};

/// Reflect a schema switch via `\c` into the frontend state.
/// The schema browser subscribes to changes of activeSchema so it follows automatically, and
/// the SQL completion schema map is re-fetched here.
/// Align the shown database with the backend's active one, after a run was refused because
/// they differ. Left alone while a switch of the connection is in flight (it sets the value
/// itself when it ends) or when another connection is selected by then
const resyncActiveSchema = async (connection: string) => {
  if (schemaSwitchingConnections.has(connection) || selectedConnection !== connection) {
    return;
  }
  // A switch that completes while the backend is being asked changes the value; the answer
  // is then older than the screen and is dropped
  const shown = activeSchema;
  let schema: string | null;
  try {
    // The backend's value is final (null = no database), unlike the config's default
    schema = await api.getActiveSchema(connection);
  } catch {
    return;
  }
  if (
    selectedConnection !== connection ||
    schemaSwitchingConnections.has(connection) ||
    activeSchema !== shown ||
    activeSchema === schema
  ) {
    return;
  }
  activeSchema = schema;
  // Same as a switch: the chat's system prompt and the completion candidates follow the database
  clearChat();
  void loadSchemaMap();
  toast.warning(`The active database is ${schema ?? "(none)"}. Run the statement again.`);
};

const applySwitchedSchema = (connection: string, schema: string) => {
  // If we moved to another connection during execution, do not apply that schema display to the new connection
  if (selectedConnection !== connection || activeSchema === schema) {
    return;
  }
  activeSchema = schema;
  // Discard the AI chat conversation for the same reason as changeActiveSchema.
  // However, with `\c` the query execution itself is the switch, so we cannot abort before the
  // switch (we learn of it as a result after execution). In the short time until the abort request arrives,
  // an agent awaiting a response may read the post-switch schema
  clearChat();
  // Re-fetch the completion candidates of the switch target (do not wait)
  void loadSchemaMap();
  toast.success(`Switched to ${schema}`);
};

/// Request cancellation of the query running in a tab.
/// The backend does the actual abort, and when the running runQuery returns with
/// "Query cancelled", executeTab reflects it in the tab.
const cancelQuery = async (id: number) => {
  const tab = resultTabs.find((t) => t.id === id);
  if (!tab || !tab.running) {
    return;
  }
  if (tab.batch) {
    batchCancelRequests.add(tab.id);
    stopBatchErrorPrompts((prompt) => prompt.tabId === tab.id);
  }
  try {
    const requested = await api.cancelQuery(tab.connection);
    // Notification for when there was no cancel target, e.g. execution had just completed.
    // A batch between two statements has none either, and stops before the next one
    if (!requested && !tab.batch) {
      toast.info("No running query to cancel. It may have just finished.");
    }
  } catch (e) {
    toast.error("Failed to cancel the query", {
      description: toErrorMessage(e),
    });
  }
};

/// Ask for confirmation to run a dangerous statement and wait for the user's response (true = run).
/// If an unanswered earlier confirmation remains, reject it and then replace it
const requestDangerousConfirm = (reason: string): Promise<boolean> =>
  new Promise((resolve) => {
    if (dangerousConfirm) {
      dangerousConfirm.resolve(false);
    }
    dangerousConfirm = { reason, resolve };
  });

/// Response of the confirmation dialog (called from the modal). ok=true continues the execution
const resolveDangerousConfirm = (ok: boolean) => {
  if (!dangerousConfirm) {
    return;
  }
  const { resolve } = dangerousConfirm;
  dangerousConfirm = null;
  resolve(ok);
};

/// Show a confirmation before executing a dangerous statement that is allowed, by the connection's
/// allow_dangerous_statements or by the marker above the statement (the backend decides which).
/// Returns true if it may run, false if cancelled.
/// Also returns true for a statement the backend's run_query rejects.
const confirmIfDangerous = async (
  connection: string,
  sql: string,
): Promise<boolean> => {
  const info = connections.find((c) => c.name === connection);
  // While read-only is in effect (config readonly, or the effective Writable for this connection
  // is OFF), the backend rejects write statements as Read-only.
  // A confirmation for destructive operations only makes sense for statements that can actually run, so here we
  // show no confirmation and leave it to execution (the backend returns a clear Read-only error). Since the effective
  // Writable is used, a re-run of a tab on another connection (always treated as read-only) also shows no needless confirmation.
  if (info?.readonly || !effectiveWritable(connection)) {
    return true;
  }
  let reason: string | null = null;
  try {
    reason = await api.checkDangerousStatement(connection, sql);
  } catch (e) {
    // Without the setting, only the marker allows the statement, and the marker relies on this
    // confirmation: do not run unasked
    if (!info?.allow_dangerous_statements) {
      toast.error("Could not check the statement — not run.", {
        description: toErrorMessage(e),
      });
      return false;
    }
    // With the setting, leave it to execution (allow is the intent). But so as not to
    // swallow a real bug, leave the failure itself in the console
    console.warn("checkDangerousStatement failed; running without confirm", e);
    return true;
  }
  if (!reason) {
    return true;
  }
  return await requestDangerousConfirm(reason);
};

/// Row limit when re-fetching everything for Copy / Export.
/// The config's default_limit is ignored, but reading without limit would exhaust memory, so
/// a client-side safety net remains. When cut off, truncated is set.
const EXPORT_MAX_ROWS = 1_000_000;

/// For Copy / Export, re-run the active tab's SQL without default_limit.
///
/// Re-fetch only when the displayed result is narrowed:
/// - `applied_limit` is present (default_limit was added to a SELECT without LIMIT)
/// - `truncated` is set (the SQL's own LIMIT is large and was cut by the display row limit)
///
/// **Statements involving writes are not re-run.** The decision is left to the backend's
/// `can_rerun_for_output` (the same strict read-only check as the AI agent path).
/// `truncated` can be set even for write statements such as INSERT ... RETURNING, so
/// the presence of applied_limit alone cannot guarantee safety.
///
/// **The rows must come from the database the result tab ran on** (CYBERNEURA-DEV-1572): the
/// backend refuses the re-fetch when the connection's active schema is no longer `tab.schema`
/// (switched in SCHEMAS after the run), and SCHEMA_CHANGED is returned.
///
/// Returns null when re-fetching is unnecessary or impossible, and the caller uses the displayed result
/// (in that case the caller warns about the cutoff with a toast). SCHEMA_CHANGED: the same, with
/// a warning that the database was switched.
const fetchResultWithoutDefaultLimit = async (
  tab: ResultTab,
): Promise<QueryResult | null | typeof SCHEMA_CHANGED> => {
  // Take the tab's run before awaiting: a new run can reuse the tab meanwhile, and the
  // statement re-fetched has to be the one judged safe to run again, against its database
  const { result, connection, sql, schema } = tab;
  if (!result || (result.applied_limit == null && !result.truncated)) {
    return null;
  }
  if (!(await api.canRerunForOutput(connection, sql))) {
    return null;
  }
  if (isReconnecting(connection)) {
    throw new Error("Wait for the reconnection to finish before fetching the full result.");
  }
  outputFetches.set(connection, (outputFetches.get(connection) ?? 0) + 1);
  try {
    return await api.runQuery(
      connection,
      sql,
      EXPORT_MAX_ROWS,
      // Run with the same privileges as the original execution (judged read-only, so no writes happen)
      effectiveWritable(connection),
      false,
      undefined,
      // Inside a manual transaction, on its session: the rows have to include its own changes
      transactionOf(connection),
      { expectedSchema: schema },
    );
  } catch (e) {
    if (isSchemaChangedError(toErrorMessage(e))) {
      return SCHEMA_CHANGED;
    }
    throw e;
  } finally {
    const remaining = (outputFetches.get(connection) ?? 1) - 1;
    if (remaining > 0) {
      outputFetches.set(connection, remaining);
    } else {
      outputFetches.delete(connection);
      maybeDisconnectIfIdle(connection);
    }
  }
};

/// fetchResultWithoutDefaultLimit: the active database changed after the result ran
const SCHEMA_CHANGED = "schema-changed" as const;

/// Run SQL from the editor. Returns its result on success
/// (null if not run, failed, or cancelled).
/// The caller looks at the return value to decide on writing back the 📝 marker log
const runQuery = (sql: string): Promise<QueryResult | null> =>
  runQueryInTab(sql);

/// Run SQL in a new result tab, keeping the active one (CYBERNEURA-DEV-1319: following a
/// foreign key from a result cell). Same guards and history as runQuery
const runQueryInNewTab = (sql: string): Promise<QueryResult | null> =>
  runQueryInTab(sql, undefined, true);

/// What the Run and Log re-fetch produced (see runQueryForLog).
/// shown = the displayed result is the whole result, or the statement is not safe to run again
/// (log the displayed one) / full = the result fetched without default_limit /
/// file = the backend ran it again and wrote the output file / cancelled = Cancel stopped the
/// re-fetch (log nothing) / failed = the re-fetch failed
export type RunLogFetch =
  | { kind: "shown" }
  | { kind: "full"; result: QueryResult }
  | { kind: "file"; file: api.RunLogFile }
  | { kind: "cancelled" }
  | { kind: "failed"; error: string };

/// Run SQL from the editor for Run and Log (a statement with a 📝 marker). Same as runQuery, plus:
/// when the displayed result was cut by default_limit, the statement is run once more without it
/// so that the log can carry every row while the table keeps showing the cut result
/// (CYBERNEURA-DEV-1167). With an output file (`out=`) that second run happens in the backend,
/// which writes the file itself (`run_log_to_file`); otherwise the rows come back here (up to
/// `RUN_LOG_FETCH_MAX_ROWS`).
///
/// The re-fetch is part of the run: the result tab stays running and Cancel stops it. The backend
/// runs it read-only under the agent guard whatever the Writable switch says (a statement whose
/// SELECT has side effects must not repeat them) and refuses it when the active schema changed
/// after the displayed run. Like the Copy / Export re-fetch, a statement that is not safe to run
/// again (`can_rerun_for_output`) is not, and the displayed result is logged.
///
/// Returns `{ error }` when the run failed, and null when there is nothing to log (not run,
/// cancelled, or the result tab was discarded)
const runQueryForLog = async (
  sql: string,
  output: string | null,
): Promise<{ result: QueryResult; logFetch: RunLogFetch } | { error: string } | null> => {
  let runError: string | null = null;
  let logFetch: RunLogFetch = { kind: "shown" };
  let cancelledConnection: string | null = null;
  let refetchPhase: api.QueryPhase = "connecting";
  const afterRun = async (
    result: QueryResult,
    connection: string,
    schema: string | null,
    setPhase: api.QueryPhaseListener,
  ) => {
    if (!runLogNeedsFullFetch(result)) {
      return;
    }
    // The re-fetch runs in a read-only transaction of its own, which cannot nest in a manual
    // transaction (the backend refuses it): log the displayed result
    if (transactionOf(connection) !== null) {
      return;
    }
    try {
      if (!(await api.canRerunForOutput(connection, sql))) {
        return;
      }
      setPhase("connecting");
      const onPhase: api.QueryPhaseListener = (phase) => {
        refetchPhase = phase;
        setPhase(phase);
      };
      logFetch =
        output !== null
          ? {
              kind: "file",
              file: await api.runLogToFile(connection, sql, output, schema, onPhase),
            }
          : {
              kind: "full",
              result: await api.runQuery(
                connection,
                sql,
                RUN_LOG_FETCH_MAX_ROWS,
                undefined,
                false,
                { expectedSchema: schema },
                undefined,
                undefined,
                onPhase,
              ),
            };
    } catch (e) {
      const message = toErrorMessage(e);
      if (api.isStoppedByUser(message)) {
        logFetch = { kind: "cancelled" };
        cancelledConnection = connection;
      } else {
        logFetch = { kind: "failed", error: message };
      }
    }
  };
  const result = await runQueryInTab(sql, afterRun, false, (message) => {
    runError = message;
  });
  if (runError !== null) {
    return { error: runError };
  }
  if (result && cancelledConnection !== null) {
    void recoverAfterCancellation(cancelledConnection, refetchPhase);
  }
  return result ? { result, logFetch } : null;
};

/// runQuery / runQueryForLog: the guards, the result tab, and the run (afterRun / onError: see
/// executeTab)
const runQueryInTab = async (
  sql: string,
  afterRun?: (
    result: QueryResult,
    connection: string,
    schema: string | null,
    setPhase: api.QueryPhaseListener,
  ) => Promise<void>,
  newTab = false,
  onError?: (message: string) => void,
): Promise<QueryResult | null> => {
  // Fix the target connection before the await. Even if the connection switches during later awaits (save,
  // dangerous-statement confirmation modal), the confirmed connection and the executing connection must not diverge
  // (prevents the accident of running old SQL on the new DB).
  const connection = selectedConnection;
  // Notifications from pre-execution guards use toast so they do not cover existing result tabs
  if (!connection) {
    toast.warning("Select a connection first");
    return null;
  }
  if (!sql.trim()) {
    toast.warning("There is no SQL statement to run");
    return null;
  }
  // Suppress parallel execution on the same connection (rejected even if running in another tab)
  if (isConnectionRunning(connection)) {
    toast.warning(
      "A query is already running on this connection. Cancel it or wait for it to finish.",
    );
    return null;
  }
  // The transaction the run was asked for (checked again after the awaits)
  const transaction = transactionOf(connection);
  // Likewise the database: the statement was written and confirmed against this one
  const schema = activeSchema;
  // Save unsaved tabs best-effort (a failure does not stop execution. The SQL is the in-memory value)
  await flushPendingSave();
  // Dangerous statements (UPDATE/DELETE without WHERE, DROP/TRUNCATE) are confirmed before execution even on
  // a connection that allows execution. If cancelled, do nothing
  if (!(await confirmIfDangerous(connection, sql))) {
    return null;
  }
  // If the connection switched during the confirmation modal, abort so as not to run on another DB
  if (selectedConnection !== connection) {
    return null;
  }
  // Check again after the awaits: a second Cmd+Enter pressed while the first was saving /
  // confirming passes the check above too, and would otherwise run in parallel on this connection
  if (isConnectionRunning(connection)) {
    toast.warning(
      "A query is already running on this connection. Cancel it or wait for it to finish.",
    );
    return null;
  }
  if (transactionChangedSince(connection, transaction)) {
    return null;
  }
  // The database was switched, or is being switched, during the awaits: not run on another
  // database than the one it was confirmed for (CYBERNEURA-DEV-1718)
  if (activeSchema !== schema || schemaSwitchingConnections.has(connection)) {
    toast.warning("The database was switched while the run was being prepared. Run it again.");
    return null;
  }
  errorMessage = null;
  const tab = prepareTargetTab(newTab);
  if (!tab) {
    return null;
  }
  tab.sql = sql;
  tab.connection = connection;
  tab.batch = null;
  tab.schema = schema;
  return await executeTab(
    tab,
    afterRun && ((result, setPhase) => afterRun(result, connection, schema, setPhase)),
    undefined,
    onError,
  );
};

/// Ask whether to go on after a statement of a batch failed (true = ignore errors and run the rest)
const requestBatchErrorDecision = (
  tab: ResultTab,
  index: number,
  total: number,
  statement: string,
  error: string,
): Promise<boolean> =>
  new Promise((resolve) => {
    batchErrorPrompts = [
      ...batchErrorPrompts,
      { tabId: tab.id, connection: tab.connection, index, total, statement, error, resolve },
    ];
  });

/// Answer the prompt shown (the head of the queue)
const resolveBatchErrorPrompt = (continueRunning: boolean) => {
  const [head, ...rest] = batchErrorPrompts;
  batchErrorPrompts = rest;
  head?.resolve(continueRunning);
};

/// Answer "stop" to every queued prompt matching the predicate
const stopBatchErrorPrompts = (
  matches: (prompt: { tabId: number }) => boolean,
) => {
  const stopped = batchErrorPrompts.filter(matches);
  batchErrorPrompts = batchErrorPrompts.filter((p) => !matches(p));
  for (const prompt of stopped) {
    prompt.resolve(false);
  }
};

type BatchStatus = "ok" | "error" | "cancelled" | "running" | "not run";

interface BatchOutcome {
  status: BatchStatus;
  rows: number | null;
  elapsedMs: number | null;
  message: string;
}

/// Build the per-statement summary shown in a batch tab. It is rebuilt after every statement so
/// the table fills in while the batch runs, and lists the statements that never ran so it is
/// visible where the batch stopped and which errors were ignored
const batchSummary = (
  statements: string[],
  outcomes: BatchOutcome[],
): QueryResult => ({
  columns: ["#", "status", "rows", "elapsed_ms", "statement", "message"],
  rows: statements.map((statement, i) => {
    const outcome = outcomes[i] ?? {
      status: "not run",
      rows: null,
      elapsedMs: null,
      message: "",
    };
    return [
      i + 1,
      outcome.status,
      outcome.rows,
      outcome.elapsedMs,
      statement.trim(),
      outcome.message,
    ];
  }),
  row_count: statements.length,
  affected_rows: null,
  truncated: false,
  applied_limit: null,
  elapsed_ms: outcomes.reduce((sum, o) => sum + (o.elapsedMs ?? 0), 0),
  switched_schema: null,
});

/// Result tabs whose batch was asked to stop. The backend cancel only reaches the statement
/// running at that moment, so a cancel that lands between two statements is picked up here
const batchCancelRequests = new Set<number>();

/// Run the statements of a batch one by one, filling the tab's summary as each one finishes.
/// The tab stays `running` for the whole batch (including while waiting on the error prompt),
/// which keeps other runs off the connection and the tunnel open between statements.
/// A failed statement stops the batch until the user chooses to ignore errors (after which later
/// failures no longer stop it); a cancel or a declined dangerous-statement confirmation stops it.
/// rerun: see executeTab. Checked with the first statement only: the database cannot be switched
/// from the toolbar while a batch runs, and a `USE` in the batch itself moves the rest on purpose
const executeBatchInTab = async (
  tab: ResultTab,
  statements: string[],
  rerun?: { expectedSchema: string | null },
) => {
  const tabExists = () => resultTabs.some((t) => t.id === tab.id);
  const connection = tab.connection;
  // Every statement is sent with the transaction the batch started in: if it ends meanwhile,
  // the rest fail (TransactionEnded) instead of running auto-committed
  const batchTransaction = transactionOf(connection);
  const outcomes: BatchOutcome[] = [];
  const publish = () => {
    tab.result = batchSummary(statements, outcomes);
  };
  batchCancelRequests.delete(tab.id);
  tab.batch = statements;
  tab.sql = statements.map((s) => s.trim()).join("\n");
  tab.error = null;
  tab.cancelled = false;
  tab.fixSuggestion = null;
  tab.executedAt = Date.now();
  const startedAt = performance.now();
  tab.running = true;
  tab.phase = null;
  activeTabId = tab.id;
  publish();
  // Writes are only allowed on the selected connection, and selecting another one turns Writable
  // off. A batch started writable would then send its remaining statements read-only and fail
  // each of them, so stop it instead (writes do not move to a connection the user is not on)
  const writableAtStart = effectiveWritable(connection);
  let lostWritable = false;
  // A cancel that stopped the batch between two statements leaves no "cancelled" outcome
  let cancelRequested = false;
  let stoppedPhase: api.QueryPhase | null = null;
  let statementCancelled = false;
  let ignoreErrors = false;
  try {
    for (let i = 0; i < statements.length; i++) {
      const statement = statements[i];
      if (batchCancelRequests.has(tab.id)) {
        break;
      }
      if (!(await confirmIfDangerous(connection, statement))) {
        break;
      }
      if (!tabExists() || batchCancelRequests.has(tab.id)) {
        break;
      }
      // Checked after the confirmation, which may have been open while the user switched
      if (writableAtStart && !effectiveWritable(connection)) {
        lostWritable = true;
        break;
      }
      outcomes[i] = { status: "running", rows: null, elapsedMs: null, message: "" };
      publish();
      let result: QueryResult | null = null;
      let error: string | null = null;
      tab.phase = "connecting";
      try {
        result = await api.runQuery(
          connection,
          statement,
          undefined,
          effectiveWritable(connection),
          undefined,
          undefined,
          batchTransaction,
          undefined,
          (phase) => {
            tab.phase = phase;
          },
          i === 0 ? rerun : undefined,
        );
      } catch (e) {
        error = toErrorMessage(e);
      }
      stoppedPhase = tab.phase;
      tab.phase = null;
      queryCompletions += 1;
      // The tab was discarded during execution (settings reload): nowhere to report to
      if (!tabExists()) {
        return;
      }
      if (error !== null && api.isStoppedByUser(error)) {
        statementCancelled = true;
        outcomes[i] = {
          status: "cancelled",
          rows: null,
          elapsedMs: null,
          message: error === api.CANCELLED_ERROR_MESSAGE ? "" : error,
        };
        break;
      }
      if (error !== null) {
        outcomes[i] = { status: "error", rows: null, elapsedMs: null, message: error };
        publish();
        // A statement cancelled just as it failed reports the error; the cancel still stops the
        // batch, without asking first
        if (batchCancelRequests.has(tab.id)) {
          break;
        }
        // Not an error of the statement: the rest would run on a database nobody agreed to
        if (rerun && isSchemaChangedError(error)) {
          break;
        }
        // No prompt after the last statement: there is nothing left to decide
        if (!ignoreErrors && i < statements.length - 1) {
          ignoreErrors = await requestBatchErrorDecision(
            tab,
            i + 1,
            statements.length,
            statement,
            error,
          );
          if (!ignoreErrors) {
            break;
          }
        }
        continue;
      }
      if (result?.switched_schema) {
        tab.schema = result.switched_schema;
        applySwitchedSchema(connection, result.switched_schema);
      }
      refreshSchemaAfterStatement(connection, statement);
      if (batchTransaction !== null && changesSchema(statement)) {
        schemaChangedInTransaction.add(connection);
      }
      outcomes[i] = {
        status: "ok",
        rows: result ? (result.affected_rows ?? result.row_count) : null,
        elapsedMs: result?.elapsed_ms ?? null,
        message: "",
      };
      publish();
    }
  } finally {
    cancelRequested = batchCancelRequests.has(tab.id);
    batchCancelRequests.delete(tab.id);
    tab.running = false;
    tab.phase = null;
    if (batchTransaction !== null) {
      void syncTransactions();
    }
  }
  if (!tabExists()) {
    return;
  }
  publish();
  reportFinishedRun(
    tab.id,
    batchRunReport(
      connection,
      performance.now() - startedAt,
      statements.map((_, i) => outcomes[i]?.status ?? "not run"),
      lostWritable,
      cancelRequested,
    ),
  );
  if (statementCancelled || (cancelRequested && outcomes.length > 0)) {
    void recoverAfterCancellation(connection, stoppedPhase);
  }
  maybeDisconnectIfIdle(connection);
  const failed = outcomes.filter((o) => o.status === "error").length;
  const succeeded = outcomes.filter((o) => o.status === "ok").length;
  if (lostWritable) {
    toast.warning(
      `Stopped after ${succeeded} of ${statements.length} statements: Writable was turned off ` +
        "(switching connections turns it off)",
    );
  } else if (succeeded === statements.length) {
    toast.success(`Ran ${statements.length} statements`);
  } else {
    toast.warning(
      `Ran ${succeeded} of ${statements.length} statements` +
        (failed > 0 ? ` (${failed} failed)` : ""),
    );
  }
};

/// Run the statements of a selection one by one on the selected connection
const runBatch = async (statements: string[]) => {
  const connection = selectedConnection;
  if (!connection) {
    toast.warning("Select a connection first");
    return;
  }
  if (statements.length === 0) {
    return;
  }
  // Each statement takes its own pooled connection, so a transaction or session setting would
  // not carry over to the next one (BEGIN; UPDATE; ROLLBACK; would commit the UPDATE)
  const info = connections.find((c) => c.name === connection);
  const isMssql = /^(mssql|sqlserver)$/i.test(info?.engine ?? "");
  // In a manual transaction every statement runs on its session, so session settings carry
  // over (the backend still refuses COMMIT / ROLLBACK / BEGIN there)
  for (const statement of transactionOf(connection) === null ? statements : []) {
    const reason = sessionStatementReason(statement, isMssql);
    if (reason) {
      toast.warning(
        `A multi-statement run cannot include ${reason}: each statement runs on its own ` +
          "connection, so transactions and session settings do not carry over." +
          (info?.capabilities.supports_manual_transaction
            ? " Switch the connection to Manual to run them in one transaction."
            : ""),
      );
      return;
    }
  }
  if (isConnectionRunning(connection)) {
    toast.warning(
      "A query is already running on this connection. Cancel it or wait for it to finish.",
    );
    return;
  }
  const transaction = transactionOf(connection);
  await flushPendingSave();
  // Same post-await checks as runQuery
  if (selectedConnection !== connection) {
    return;
  }
  if (isConnectionRunning(connection)) {
    toast.warning(
      "A query is already running on this connection. Cancel it or wait for it to finish.",
    );
    return;
  }
  if (transactionChangedSince(connection, transaction)) {
    return;
  }
  const blocker = batchStartBlocker(connection);
  if (blocker) {
    toast.warning(blocker);
    return;
  }
  errorMessage = null;
  const tab = prepareTargetTab();
  if (!tab) {
    return;
  }
  tab.connection = connection;
  tab.schema = activeSchema;
  await executeBatchInTab(tab, statements);
};

/// Run the statement at the cursor with an engine-specific EXPLAIN prefix.
/// Building the prefix and the target decision (SELECT / WITH only) are done by the backend's
/// build_explain_sql, and statements out of scope are declined with a toast.
const explainQuery = async (sql: string) => {
  if (!selectedConnection) {
    toast.warning("Select a connection first");
    return;
  }
  if (!sql.trim()) {
    toast.warning("There is no SQL statement to explain");
    return;
  }
  // Use a different name so it does not clash with the module-level explainSql action
  let explainStatement: string;
  try {
    explainStatement = await api.buildExplainSql(selectedConnection, sql);
  } catch (e) {
    // A statement out of scope (DML etc.) or unknown engine. It is a refusal before execution, so make it a warning
    toast.warning(toErrorMessage(e));
    return;
  }
  await runQuery(explainStatement);
};

/// Format the EXPLAIN result into text to hand to the AI. A JSON plan (PostgreSQL / MySQL) goes
/// as the indented text of its plan tree, which carries the same figures in a fraction of the
/// tokens of the JSON; anything else as header + tab-separated rows.
/// Only the execution plan text is passed (it is EXPLAIN output, not result data)
const formatPlanText = (result: QueryResult): string => {
  // Only called for EXPLAIN tabs (canAnalyzePlan), like the tree view
  const tree = parsePlanTree(result);
  if (tree) {
    return planTreeToText(tree);
  }
  const cellText = (value: unknown): string =>
    value === null || value === undefined
      ? "NULL"
      : typeof value === "object"
        ? JSON.stringify(value)
        : String(value);
  const lines = result.rows.map((row) => row.map(cellText).join("\t"));
  return [result.columns.join("\t"), ...lines].join("\n");
};

/// Have the AI explain the EXPLAIN result tab and show the Markdown in a modal
const analyzeExplainTab = async (id: number) => {
  const tab = resultTabs.find((t) => t.id === id);
  if (!tab || !tab.result || aiAnalyzing) {
    return;
  }
  aiAnalyzing = true;
  try {
    const text = await api.aiExplainPlan(
      tab.connection,
      tab.sql,
      formatPlanText(tab.result),
    );
    if (!text.trim()) {
      toast.warning("The AI returned an empty response");
      return;
    }
    aiAnalysis = text;
  } catch (e) {
    toast.error("Failed to analyze the execution plan", {
      description: toErrorMessage(e),
    });
  } finally {
    aiAnalyzing = false;
  }
};

/// Close the AI explanation modal
const closeAiAnalysis = () => {
  aiAnalysis = null;
};

/// Have the AI explain the SQL statement at the cursor in plain terms and show the Markdown in a modal
/// (does not execute). Only the SQL and schema info are sent to the LLM;
/// query result data is not sent (see the backend's ai_explain_sql)
const explainSql = async (sql: string) => {
  if (!selectedConnection) {
    toast.warning("Select a connection first");
    return;
  }
  if (!sql.trim()) {
    toast.warning("There is no SQL statement to explain");
    return;
  }
  // Prevent double execution (the button is disabled too, but guard defensively)
  if (aiExplaining) {
    return;
  }
  aiExplaining = true;
  try {
    const text = await api.aiExplainSql(selectedConnection, sql);
    if (!text.trim()) {
      toast.warning("The AI returned an empty response");
      return;
    }
    aiExplanation = text;
  } catch (e) {
    toast.error("Failed to explain the SQL statement", {
      description: toErrorMessage(e),
    });
  } finally {
    aiExplaining = false;
  }
};

/// Close the modal of the AI explanation of the selected SQL
const closeAiExplanation = () => {
  aiExplanation = null;
};

/// Numbering of chat message IDs (a key for display. Not sent to the backend)
let nextChatMessageId = 1;

/// Chat generation. Advanced every time the conversation is discarded
/// (connection switch, schema switch, Clear, settings reload).
/// Whether the conversation was discarded while awaiting a response is checked with this generation, not just by comparing connection names:
/// a settings reload recreates a connection of the same name, so the name alone cannot reject "a response of an
/// old connection across a reload" (the backend returns the response still with the pre-reload connection config and schema).
/// A schema switch does not change the connection name either, so likewise.
let chatGeneration = $state(0);

/// Record the start of a chat round trip.
const retainChatRequest = (connection: string, requestId: string) => {
  const next = new Map(chatRunningConnections);
  next.set(connection, new Set(next.get(connection)).add(requestId));
  chatRunningConnections = next;
};

/// Record the end of a chat round trip.
/// Returns true only if it was the last one running on that connection
/// (the disconnect re-evaluation is done only when the last one completes).
const releaseChatRequest = (connection: string, requestId: string): boolean => {
  const next = new Map(chatRunningConnections);
  const ids = new Set(next.get(connection));
  ids.delete(requestId);
  if (ids.size > 0) {
    next.set(connection, ids);
  } else {
    next.delete(connection);
  }
  chatRunningConnections = next;
  return ids.size === 0;
};

/// Add the user's message to the AI chat (right pane) and get one round trip of response.
/// The entire conversation history is sent to the backend each time (the frontend holds the conversation state).
const sendChatMessage = async (text: string) => {
  const message = text.trim();
  if (!message) {
    return;
  }
  if (!selectedConnection) {
    toast.warning("Select a connection first");
    return;
  }
  // Prevent double sending (the send button is disabled too, but guard defensively).
  // Sending is allowed while discarded round trips remain (do not make the new conversation wait)
  if (chatSendingGen !== null && chatSendingGen === chatGeneration) {
    return;
  }
  // Not accepted during a connection / schema switch or settings reload transition
  if (chatTransitions > 0) {
    return;
  }
  const connection = selectedConnection;
  if (isReconnecting(connection)) {
    toast.info("Wait for the reconnection to finish before sending a message.");
    return;
  }
  const generation = chatGeneration;
  chatMessages = [
    ...chatMessages,
    { id: nextChatMessageId++, role: "user", content: message },
  ];
  // Keep a failed response in the history but do not send it to the LLM (so the error text
  // is not mistaken for part of the conversation)
  const history: ChatTurn[] = chatMessages
    .filter((m) => !m.failed)
    .map((m) => ({ role: m.role, content: m.content }));
  // Pass engine-specific writing conventions to the model (CYBERNEURA-DEV-407). Same text as the help pane.
  // It is not shown on screen and goes only into the send payload, so it is not put in chatMessages.
  // Attach it to the **last message**. The backend truncates the history to the most recent N entries,
  // so placing it at the head would drop it once the conversation grows.
  const helpContext = buildEngineHelpContext(
    connections.find((c) => c.name === connection)?.engine,
  );
  if (helpContext && history.length > 0) {
    const last = history[history.length - 1];
    history[history.length - 1] = {
      ...last,
      content: `${helpContext}\n\n${last.content}`,
    };
  }
  chatSendingGen = generation;
  // Abort by specifying this ID (several round trips can run on the same connection)
  const requestId = `chat-${nextChatRequestSeq++}`;
  // While the agent is running tools, treat this connection as "running" so that the tunnel / pool
  // is not cut merely because there is no editor tab
  retainChatRequest(connection, requestId);
  try {
    const reply = await api.aiChat(connection, history, requestId);
    // If the conversation was discarded while awaiting the response, discard it (connection switch, Clear, settings
    // reload). A settings reload recreates a connection of the same name, so comparing connection
    // names alone cannot reject it
    if (selectedConnection !== connection || chatGeneration !== generation) {
      return;
    }
    // A failed round trip also returns (not as a reject) with an error. The queries that were run
    // are displayed just as on success
    chatMessages = [
      ...chatMessages,
      {
        id: nextChatMessageId++,
        role: "assistant",
        content: reply.error ?? reply.content,
        toolCalls: reply.tool_calls,
        failed: reply.error !== null,
      },
    ];
  } catch (e) {
    if (selectedConnection !== connection || chatGeneration !== generation) {
      return;
    }
    chatMessages = [
      ...chatMessages,
      {
        id: nextChatMessageId++,
        role: "assistant",
        content: toErrorMessage(e),
        failed: true,
      },
    ];
  } finally {
    // If a newer round trip has started, do not clear its waiting state
    if (chatSendingGen === generation) {
      chatSendingGen = null;
    }
    // As with query execution, re-evaluate the disconnect when the run finishes
    // (it cannot be cut while running, so the tunnel remains even after moving to another connection).
    // Do not evaluate if another round trip is still running on the same connection
    if (releaseChatRequest(connection, requestId)) {
      maybeDisconnectIfIdle(connection);
    }
  }
};

/// Request the running agents to abort, and wait until the request reaches the backend.
/// A failure of the abort request does not stop the caller's processing (the run will end eventually).
const requestChatCancel = async () => {
  await Promise.all(
    [...chatRunningConnections.entries()].map(([connection, ids]) =>
      api.cancelAiChat(connection, [...ids]).catch(() => {}),
    ),
  );
};

/// Stop the agent awaiting a response (Stop button). The conversation is kept, so
/// the abort appears in the conversation as a failure message.
const stopChat = () => {
  void requestChatCancel();
};

/// Discard the AI chat conversation
/// (Clear button / connection switch / schema switch / settings reload).
/// Advance the generation to prevent round trips awaiting a response from writing into the post-discard conversation.
/// The waiting display (chatSending) is also judged by the generation, so it disappears at the same time as the discard.
///
/// Merely discarding the response would let the backend agent keep running, and heavy queries or
/// the next tool round trip (which would read the post-switch schema) would be executed as is, so
/// an abort is also requested for the running connections.
const clearChat = () => {
  chatGeneration++;
  chatMessages = [];
  void requestChatCancel();
};

/// Discard the conversation and wait until the abort request reaches the backend.
/// Use **before** operations that rewrite backend state (schema switch / settings reload):
/// if fire-and-forget, the switch could precede the abort counter advancing, and an old agent
/// could keep running tools on the new schema / pool.
const clearChatAndWait = async () => {
  chatGeneration++;
  chatMessages = [];
  // Do not let a new round trip start while waiting for the abort to arrive (if one started,
  // it would use the post-switch pool without being included in the abort targets).
  // The caller calls endChatTransition() after the switch completes
  chatTransitions++;
  await requestChatCancel();
};

/// End of a transition started with clearChatAndWait (call exactly once regardless of success).
const endChatTransition = () => {
  chatTransitions = Math.max(0, chatTransitions - 1);
};

/// Re-run the SQL recorded in the tab on the same connection. Asks first when the tab has pending
/// changes or the connection's database is no longer the one the result came from, except for the
/// re-fetch after Submit (afterSubmit): the changes were just applied, on the database Submit checked
const rerunTab = async (id: number, afterSubmit = false) => {
  const tab = resultTabs.find((t) => t.id === id);
  if (!tab || tab.running || !tab.sql.trim()) {
    return;
  }
  // Suppress parallel execution on the same connection (rejected even if running in another tab)
  if (isConnectionRunning(tab.connection)) {
    toast.warning(
      "A query is already running on this connection. Cancel it or wait for it to finish.",
    );
    return;
  }
  const transaction = transactionOf(tab.connection);
  const { sql, executedAt } = tab;
  errorMessage = null;
  // The connection's active schema may have changed since the time of execution, so
  // re-fetch it so the display does not diverge from the actual target (continue the run even on failure)
  let schema = tab.schema;
  if (!afterSubmit) {
    try {
      schema = await api.getActiveSchema(tab.connection);
    } catch {
      // Keep the recorded one: the backend refuses the run if it is not the active one
    }
  }
  const pending = pendingChangesOf(id);
  const question = afterSubmit ? null : rerunQuestion(pending, tab.schema, schema);
  if (
    question &&
    !(await confirmForTab(id, () =>
      confirmDiscard(question.message, question.okLabel, question.title),
    ))
  ) {
    return;
  }
  // The last await before the run: the confirmation is skipped while Writable is off, so Writable
  // must not be able to turn on between it and the run.
  // A batch confirms each statement as it reaches it (executeBatchInTab)
  if (!tab.batch && !(await confirmIfDangerous(tab.connection, tab.sql))) {
    return;
  }
  // Closed or discarded (settings reload) while a confirmation was open
  if (!resultTabs.some((t) => t.id === id)) {
    return;
  }
  // Check again after the awaits (another run may have started on this connection meanwhile)
  if (tab.running || isConnectionRunning(tab.connection)) {
    toast.warning(
      "A query is already running on this connection. Cancel it or wait for it to finish.",
    );
    return;
  }
  if (transactionChangedSince(tab.connection, transaction)) {
    return;
  }
  // Another run took the tab over and finished during the awaits: not the result that was re-run
  if (tab.sql !== sql || tab.executedAt !== executedAt) {
    return;
  }
  // Edited during the awaits: not what was agreed to be discarded
  if (!afterSubmit && pendingChangesOf(id) !== pending) {
    toast.warning("The result was edited while the re-run was being prepared. Re-run it again.");
    return;
  }
  if (tab.batch) {
    const blocker = batchStartBlocker(tab.connection);
    if (blocker) {
      toast.warning(blocker);
      return;
    }
    tab.schema = schema;
    await executeBatchInTab(tab, tab.batch, { expectedSchema: schema });
    return;
  }
  tab.schema = schema;
  await executeTab(tab, undefined, { expectedSchema: schema });
};

const SUBMIT_SCHEMA_CHANGED_WARNING =
  "The active schema changed since these edits were made. Cancel them and re-run the query.";

/// Apply the result grid's pending changes (DELETE / UPDATE / INSERT) in one transaction.
/// Applied only when "the active connection and Writable ON" (also suppressed in the UI, but guarded here too to
/// prevent mistaken application on another connection's tab and wasted round trips). On success,
/// re-run to align the displayed values with the actual DB state, and return true.
const submitCellEdits = async (
  tabId: number,
  statements: string[],
): Promise<boolean> => {
  const tab = resultTabs.find((t) => t.id === tabId);
  if (!tab || statements.length === 0) {
    return false;
  }
  if (!effectiveWritable(tab.connection)) {
    toast.warning(
      "Turn on the Writable switch for this connection to apply edits.",
    );
    return false;
  }
  // The generated UPDATE is schema-unqualified and runs on "the connection's current active schema", so
  // if the schema was switched after editing, it could update a same-named table in another schema.
  // Do not apply if the tab's execution-time schema differs from the current active schema
  // (the UI's canEditActiveConnection suppresses only new edits, so guard on the Submit side too).
  if (tab.schema !== activeSchema) {
    toast.warning(SUBMIT_SCHEMA_CHANGED_WARNING);
    return false;
  }
  // activeSchema still names the old database until the switch in flight answers
  const blocker = batchStartBlocker(tab.connection, "Submit the changes again");
  if (blocker) {
    toast.warning(blocker);
    return false;
  }
  // Do not apply if running on the same connection (a query or another apply)
  // (prevents mixing up cancel targets and repeated Submit presses. Same invariant as runQuery)
  if (isConnectionRunning(tab.connection)) {
    toast.warning(
      "A query is already running on this connection. Wait for it to finish.",
    );
    return false;
  }
  const { connection, schema } = tab;
  // While applying, register the connection as "running" to suppress parallel execution and double Submit
  applyingConnections = new Set(applyingConnections).add(connection);
  let affected: number;
  try {
    affected = await api.runStatements(
      connection,
      statements,
      effectiveWritable(connection),
      schema,
    );
  } catch (e) {
    // Nothing was applied, and the pending changes stay in the grid
    if (isSchemaChangedError(toErrorMessage(e))) {
      toast.warning(SUBMIT_SCHEMA_CHANGED_WARNING);
      return false;
    }
    toast.error("Failed to apply the changes", {
      description: toErrorMessage(e),
    });
    return false;
  } finally {
    // rerunTab returns early by looking at isConnectionRunning, so remove it before re-fetching
    const next = new Set(applyingConnections);
    next.delete(connection);
    applyingConnections = next;
  }
  toast.success(`Applied ${affected} row change${affected === 1 ? "" : "s"}`);
  // Re-fetch to align the display with the DB's actual values (the apply itself has already succeeded)
  await rerunTab(tabId, true);
  return true;
};

const selectResultTab = (id: number) => {
  if (resultTabs.some((t) => t.id === id)) {
    activeTabId = id;
  }
};

const closeResultTab = async (id: number) => {
  const pending = pendingChangesOf(id);
  if (
    pending > 0 &&
    !resultTabs.find((t) => t.id === id)?.running &&
    !(await confirmForTab(id, () =>
      confirmDiscard(`${pendingChangesLabel(pending)} will be discarded.`, "Discard and Close"),
    ))
  ) {
    return;
  }
  // Looked up after the confirmation: the tabs may have changed meanwhile
  const index = resultTabs.findIndex((t) => t.id === id);
  if (index < 0) {
    return;
  }
  // Closing a running tab would make the in-flight query state vanish from the UI, so reject it
  // (the close button is disabled too, but guard defensively here as well)
  if (resultTabs[index].running) {
    toast.warning("Cannot close a tab while its query is running.");
    return;
  }
  resultTabs = resultTabs.filter((t) => t.id !== id);
  if (activeTabId === id) {
    // Activate the right neighbor of the closed tab (or the left one if none)
    const neighbor = resultTabs[index] ?? resultTabs[index - 1] ?? null;
    activeTabId = neighbor?.id ?? null;
  }
};

const toggleResultTabPin = (id: number) => {
  const tab = resultTabs.find((t) => t.id === id);
  if (tab) {
    tab.pinned = !tab.pinned;
  }
};

/// ===== Watcher for external file changes =====
/// When an open query file is changed outside the app (another editor, git, another process),
/// auto-reload it if unedited, try a 3-way merge if being edited, and warn on conflict.
/// Reading query files is local FS only (does not touch the DB / SSH tunnel), so
/// re-reading periodically in the background never opens a connection.

let fileWatchTimer: ReturnType<typeof setInterval> | null = null;
/// Prevent overlapping ticks (file reading is async).
let fileWatchTicking = false;
/// Remember per tab "the disk content for which a conflict was already warned", so the same state does not
/// repeat the warning on every tick. The entry is removed on resolution / tab close.
const conflictNotified = new Map<number, string>();

/// Cancel this tab's pending autosave schedule (to prevent re-saving over the disk
/// with the old editor content after taking in an external change).
const cancelPendingSaveFor = (tabId: number) => {
  if (autoSavePendingTabId === tabId) {
    if (autoSaveTimer) {
      clearTimeout(autoSaveTimer);
      autoSaveTimer = null;
    }
    autoSavePendingTabId = null;
  }
};

/// Check one editor tab for external changes and reflect them.
const checkTabForExternalChange = async (tabId: number) => {
  const before = editorTabs.find((t) => t.id === tabId);
  if (!before) {
    return;
  }
  const { connection, file } = before;
  // Remember the base before reading. If an autosave completes during the read and diskContent advances,
  // the old read result could be mistaken for an external change to the new base, so if
  // the base changed after reading, skip this tick (the next tick sees the latest state).
  const baseAtStart = before.diskContent;
  let disk: string;
  try {
    disk = await api.readQueryFile(connection, file);
  } catch {
    // If it cannot be read (deleted externally, etc.), do nothing. Leave it to the next opportunity.
    return;
  }
  // The tab may have been closed / the file name changed during the await, so re-obtain it.
  const tab = editorTabs.find((t) => t.id === tabId);
  if (!tab || tab.connection !== connection || tab.file !== file) {
    return;
  }
  // If a save slipped in during the read and the base (diskContent) changed, this read may be
  // stale, so make no decision.
  if (tab.diskContent !== baseAtStart) {
    return;
  }

  const base = tab.diskContent;
  if (disk === base) {
    // No external change. Clear any past conflict warning that remains.
    conflictNotified.delete(tabId);
    // If the external change that caused the conflict was reverted and the disk matches the base, the conflict is resolved.
    // Leaving conflicted set would keep a dirty tab treated as conflicted although there is no external change,
    // and local edits would be discarded on close / reload. Lower the flag, and if still dirty
    // re-arm the normal debounced autosave to persist the edits reliably
    // (cancelPendingSaveFor removed the schedule when the conflict was detected, so without re-arming
    //  they would not be autosaved until the next edit).
    if (tab.conflicted) {
      tab.conflicted = false;
      if (tab.dirty) {
        scheduleAutoSave(tabId);
      }
    }
    return;
  }
  // Reaching here = the disk differs from the last known content (there is an external change).
  if (tab.content === base) {
    // No unsaved local edits -> adopt the external content as is and reload.
    tab.content = disk;
    tab.diskContent = disk;
    tab.dirty = false;
    tab.conflicted = false;
    cancelPendingSaveFor(tabId);
    conflictNotified.delete(tabId);
    toast.info(`Reloaded "${file}" (changed on disk)`);
    refreshFileEntries(connection);
    return;
  }
  if (tab.content === disk) {
    // The local edits happen to match the disk (a save slipped in, etc.). Do not change the display; only update the base.
    tab.diskContent = disk;
    tab.dirty = false;
    tab.conflicted = false;
    conflictNotified.delete(tabId);
    // Even if the content is the same, the modified time has changed if it was rewritten
    refreshFileEntries(connection);
    return;
  }
  // base / local / remote are all different -> try a 3-way merge.
  // Remember the local content used for the merge (so that if the user types more during the write await,
  // that new edit is not silently overwritten by merged).
  const localSnapshot = tab.content;
  const { merged, conflict } = merge3(base, localSnapshot, disk);
  if (!conflict) {
    // The changes are to separate places, so they can be auto-merged. Write the result back to the disk.
    // But writing unconditionally with force would, if another process saved between this tick's read (disk) and the write
    // completing, silently overwrite that newer external save with merged based on the old disk.
    // So use a CAS that writes only when the disk snapshot the merge was based on still matches the disk
    // (expectedBase=disk). If they differ, do not write, and have the next tick
    // redo the merge / conflict decision against the latest content.
    let wrote = false;
    try {
      wrote = await api.writeQueryFileIfUnchanged(connection, file, merged, disk);
    } catch (e) {
      errorMessage = `Failed to save the file: ${toErrorMessage(e)}`;
    }
    // If the tab was closed / became another file / the base advanced during the write await,
    // do not reflect this result (the next tick sees the latest state).
    const t2 = editorTabs.find((t) => t.id === tabId);
    if (
      !t2 ||
      t2.connection !== connection ||
      t2.file !== file ||
      t2.diskContent !== base
    ) {
      return;
    }
    if (wrote) {
      // The merge result could be reflected to the disk. The disk is now merged.
      refreshFileEntries(connection);
      t2.diskContent = merged;
      t2.conflicted = false;
      conflictNotified.delete(tabId);
      if (t2.content === localSnapshot) {
        // No additional edits during the write -> settle the editor on the merge result too.
        t2.content = merged;
        t2.dirty = false;
        cancelPendingSaveFor(tabId);
        toast.info(`Merged external changes into "${file}"`);
      } else {
        // Typed more during the await -> do not discard that new edit; leave it dirty.
        // The base (diskContent) has advanced to merged, so the next tick / the scheduled autosave
        // saves / merges the new edit with merged as the base (the schedule is kept as is).
      }
    } else {
      // Another external write came in during the merge. Do not reflect this time (local edits stay as they are),
      // and clear the dedup key to have the next tick re-decide against the latest disk content.
      conflictNotified.delete(tabId);
    }
    return;
  }
  // Both sides changed the same place -> cannot auto-merge. Keep the unsaved edits and warn.
  // Cancel the pending autosave (leaving it could let a debounced save run on a conflicted tab).
  cancelPendingSaveFor(tabId);
  // During a conflict, suppress autosave (close, quitting the app, reloadConnections) to prevent local edits from
  // silently overwriting the external change. Resolution is left to the user's explicit action (toolbar
  // Overwrite to overwrite / Discard to discard). Implicit autosave itself is also doubly protected by
  // the CAS in saveEditorTab so it does not overwrite external changes.
  tab.conflicted = true;
  // Record that we have notified, so we do not warn on every tick for the same disk state.
  if (conflictNotified.get(tabId) !== disk) {
    conflictNotified.set(tabId, disk);
    toast.warning(`"${file}" was changed on disk, but you have unsaved edits`, {
      description:
        "Your edits are kept. Use Overwrite or Discard in the editor toolbar to resolve.",
    });
  }
};

let lastFileListRefreshAt = 0;

const fileWatchTick = async () => {
  if (fileWatchTicking) {
    return;
  }
  fileWatchTicking = true;
  try {
    // Iterate over a snapshot of ids at the start (safe even if the array changes during processing).
    const ids = editorTabs.map((t) => t.id);
    for (const id of ids) {
      await checkTabForExternalChange(id);
    }
    if (
      selectedConnection &&
      Date.now() - lastFileListRefreshAt >= FILE_LIST_REFRESH_INTERVAL_MS
    ) {
      lastFileListRefreshAt = Date.now();
      refreshFileEntries(selectedConnection);
    }
    // Clean up the notification records of closed tabs.
    const alive = new Set(editorTabs.map((t) => t.id));
    for (const id of [...conflictNotified.keys()]) {
      if (!alive.has(id)) {
        conflictNotified.delete(id);
      }
    }
  } finally {
    fileWatchTicking = false;
  }
};

/// Start polling for external file changes (called from +page's onMount).
const startFileWatcher = () => {
  if (fileWatchTimer) {
    return;
  }
  fileWatchTimer = setInterval(
    () => void fileWatchTick(),
    FILE_WATCH_INTERVAL_MS,
  );
};

/// Stop polling (called from +page's onDestroy).
const stopFileWatcher = () => {
  if (fileWatchTimer) {
    clearInterval(fileWatchTimer);
    fileWatchTimer = null;
  }
  conflictNotified.clear();
};

export default {
  get connections() {
    return connections;
  },
  get selectedConnection() {
    return selectedConnection;
  },
  /// State of the Writable switch. While false, write statements cannot be run
  get writable() {
    return writable;
  },
  /// The validated color of a connection (see ConnectionInfo.color), null if none / unknown
  connectionColorOf(name: string | null): string | null {
    if (!name) return null;
    return connections.find((c) => c.name === name)?.color ?? null;
  },
  /// Whether the selected connection is readonly: true in config (cannot be lifted by the switch).
  /// false if no connection is selected. Used for the toggle's lock display
  get selectedConnectionReadonly() {
    return (
      connections.find((c) => c.name === selectedConnection)?.readonly ?? false
    );
  },
  /// Manual transactions (CYBERNEURA-DEV-1398): connection → open transaction id
  get transactions() {
    return transactions;
  },
  isTransactionPending,
  transactionOf,
  setManualTransaction,
  /// Commit and stay in Manual with a new transaction
  commitTransaction(connection: string) {
    return finishTransaction(connection, true, true);
  },
  /// Roll back and stay in Manual with a new transaction
  rollbackTransaction(connection: string) {
    return finishTransaction(connection, false, true);
  },
  /// Set the Writable switch. For a config-readonly connection the backend rejects writes,
  /// but the state itself is kept as a session setting across connections
  setWritable(value: boolean) {
    writable = value;
  },
  /// The selected connection's engine capability declaration (null if none selected).
  /// Used to decide whether to show the TABLES pane and the query file extension
  get selectedCapabilities() {
    return (
      connections.find((c) => c.name === selectedConnection)?.capabilities ??
      null
    );
  },
  /// Whether the TABLES pane shows the database list (SCHEMAS) instead of the tables:
  /// the engine needs a database to list tables, and none is chosen yet (not in the config
  /// and not switched to). Choosing one sets activeSchema, which turns the pane back to TABLES
  get tablesPaneListsSchemas() {
    const capabilities = this.selectedCapabilities;
    return (
      !!capabilities?.supports_schemas &&
      !!capabilities.tables_need_schema &&
      !activeSchema?.trim()
    );
  },
  /// The selected connection's query file extension (without dot; "sql" if none selected)
  get selectedFileExtension() {
    return this.selectedCapabilities?.file_extension ?? "sql";
  },
  get files() {
    return files;
  },
  get fileEntries() {
    return fileEntries;
  },
  /// Open editor tabs (across all connections, multi-row display)
  get editorTabs() {
    return editorTabs;
  },
  get activeEditorTabId() {
    return activeEditorTabId;
  },
  /// Whether the tabs of the last session are reopened at launch (this machine only)
  get restoreTabsOnLaunch() {
    return restoreTabsOnLaunch;
  },
  setRestoreTabsOnLaunch,
  restoreSessionTabs,
  persistSessionTabs,
  /// File name of the active editor tab (null if none)
  get selectedFile() {
    return getActiveEditorTab()?.file ?? null;
  },
  /// Content of the active editor tab (empty string if none)
  get editorContent() {
    return getActiveEditorTab()?.content ?? "";
  },
  get resultTabs() {
    return resultTabs;
  },
  get activeTabId() {
    return activeTabId;
  },
  /// The active result tab (null if none)
  get activeResultTab() {
    return resultTabs.find((t) => t.id === activeTabId) ?? null;
  },
  get errorMessage() {
    return errorMessage;
  },
  /// Number of finished query executions (the history reload trigger)
  get queryCompletions() {
    return queryCompletions;
  },
  /// The result tab running a query on the selected connection (null if none).
  /// Queries on different connections run in parallel, so the Run / Cancel button and
  /// Explain look only at the selected connection
  get selectedConnectionRunningTab() {
    return (
      resultTabs.find(
        (t) => t.running && t.connection === selectedConnection,
      ) ?? null
    );
  },
  /// Close the error shown over the results pane
  dismissErrorMessage: () => {
    errorMessage = null;
  },
  get loadingConnections() {
    return loadingConnections;
  },
  /// A config reload is running (the connection list and folders may be about to change)
  get reloadingConnections() {
    return reloadsInProgress > 0;
  },
  /// Whether the active editor tab has unsaved edits
  get dirty() {
    return getActiveEditorTab()?.dirty ?? false;
  },
  /// Whether the active editor tab is in conflict with an external change (used to show the toolbar's resolution UI)
  get activeFileConflicted() {
    return getActiveEditorTab()?.conflicted ?? false;
  },
  get schemas() {
    return schemas;
  },
  /// The table list the TABLES pane fetched last (see loadedTables)
  get loadedTables() {
    return loadedTables;
  },
  /// Published by TablesPane after list_tables (null when it shows SCHEMAS, failed or has no
  /// connection). Cleared on config reload because the connection set changes
  setLoadedTables(value: LoadedTables | null) {
    loadedTables = value;
  },
  get tableRevealRequest() {
    return tableRevealRequest;
  },
  /// Ask the TABLES pane to expand the table and scroll to it (the search modal's table item).
  /// The pane handles it only for the same connection + database, and consumes it when done
  revealTable(connection: string, database: string | null, qualifiedName: string) {
    tableRevealRequest = {
      connection,
      database,
      qualifiedName,
      seq: ++tableRevealSeq,
    };
  },
  /// Drop the request once handled (or found impossible), so re-mounting the pane does not
  /// expand / scroll again
  consumeTableReveal(seq: number) {
    if (tableRevealRequest?.seq === seq) {
      tableRevealRequest = null;
    }
  },
  get activeSchema() {
    return activeSchema;
  },
  get aiInfo() {
    return aiInfo;
  },
  get aiError() {
    return aiError;
  },
  get aiGenerating() {
    return aiGenerating;
  },
  get agentInfo() {
    return agentInfo;
  },
  get agentError() {
    return agentError;
  },
  /// Whether a one-shot agent run (inline AI field) is in progress and can be stopped
  get agentRunning() {
    return agentRunId !== null;
  },
  get aiAnalyzing() {
    return aiAnalyzing;
  },
  /// Markdown of the AI execution plan explanation (non-null only while the modal is shown)
  get aiAnalysis() {
    return aiAnalysis;
  },
  get aiExplaining() {
    return aiExplaining;
  },
  /// Markdown of the AI explanation of the selected SQL (non-null only while the modal is shown)
  get aiExplanation() {
    return aiExplanation;
  },
  /// Messages currently shown in the AI chat (right pane)
  get chatMessages() {
    return chatMessages;
  },
  /// Waiting for the AI chat's response (discarded round trips are not treated as waiting).
  /// Set to true during a switch transition too, to block input
  get chatSending() {
    return (
      chatTransitions > 0 ||
      (chatSendingGen !== null && chatSendingGen === chatGeneration)
    );
  },
  /// Map of table name -> column name list for SQL completion (null if not fetched)
  get schemaMap() {
    return schemaMap;
  },
  /// Reason shown in the confirmation dialog before running a dangerous statement (null when hidden)
  get dangerousConfirmReason() {
    return dangerousConfirm?.reason ?? null;
  },
  /// "Run" was chosen in the confirmation dialog
  confirmDangerous: () => resolveDangerousConfirm(true),
  /// A statement of a batch failed and the batch waits for a decision (null when hidden)
  get batchErrorPrompt() {
    const head = batchErrorPrompts[0];
    return head === undefined
      ? null
      : {
          connection: head.connection,
          index: head.index,
          total: head.total,
          statement: head.statement,
          error: head.error,
        };
  },
  /// A batch is running on the selected connection (the Database selector is locked meanwhile)
  get selectedConnectionBatchRunning() {
    return selectedConnection !== null && isBatchRunning(selectedConnection);
  },
  /// true = ignore errors and run the rest of the batch, false = stop it
  resolveBatchErrorPrompt,
  /// "Cancel" was chosen in the confirmation dialog
  cancelDangerous: () => resolveDangerousConfirm(false),
  loadConnections,
  loadAiInfo,
  generateSql,
  runAgentOnce,
  cancelAgentOnce,
  agentEditorContext,
  /// Check the open query files for changes made outside the editor right now (an agent
  /// finished a turn) instead of waiting for the next watcher tick
  checkOpenFilesForExternalChanges: () => fileWatchTick(),
  loadSchemaMap,
  ensureConnectionResources,
  isReconnecting,
  schemaSwitchesOf,
  reconnectBlocker,
  reconnect,
  get forcedReconnects() {
    return forcedReconnects;
  },
  reloadConnections,
  selectConnection,
  changeActiveSchema,
  selectFile,
  openFileByTarget,
  activateEditorTab,
  cycleEditorTab,
  endEditorTabCycle,
  closeEditorTab,
  createFile,
  deleteFile,
  renameFile,
  moveFileToConnection,
  copyFilePath,
  saveCurrentFile,
  saveAllBeforeLeaving,
  keepEditorState,
  editorStateOf,
  discardActiveFileConflict,
  overwriteActiveFileConflict,
  updateEditorContent,
  writeRunLogToInactiveTab,
  runQueryForLog,
  currentSchemaOf,
  insertSqlSnippet,
  fixSqlWithAi,
  applyFixSuggestion,
  dismissFixSuggestion,
  isConnectionRunning,
  runQuery,
  runQueryInNewTab,
  runBatch,
  fetchResultWithoutDefaultLimit,
  explainQuery,
  analyzeExplainTab,
  closeAiAnalysis,
  explainSql,
  closeAiExplanation,
  sendChatMessage,
  clearChat,
  stopChat,
  cancelQuery,
  rerunTab,
  submitCellEdits,
  setPendingChangeSource,
  selectResultTab,
  revealNotifiedTab,
  closeResultTab,
  toggleResultTabPin,
  startFileWatcher,
  stopFileWatcher,
};
