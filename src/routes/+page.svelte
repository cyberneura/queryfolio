<script lang="ts">
  import { onMount, untrack } from "svelte";
  import { listen } from "@tauri-apps/api/event";
  import { toast } from "svelte-sonner";
  import { answerLeaveRequest, ensureConfigFile, frontendReady, writeRunLogOutput } from "$lib/api";
  import type { OpenTarget, RunLogFile } from "$lib/api";
  import {
    RUN_LOG_CONFIRM_ROWS,
    formatRunLogBlock,
    formatRunLogTimestamp,
    parseRunLogLabel,
    runLogBody,
    runLogErrorBody,
    runLogFileBody,
  } from "$lib/runLog";
  import type { RunLogChoice, RunLogOutcome, RunTarget } from "$lib/runLog";
  import appStore from "$lib/stores/app.svelte";
  import Toolbar from "$lib/components/Toolbar.svelte";
  import EditorToolbar from "$lib/components/EditorToolbar.svelte";
  import ConnectionsPane from "$lib/components/ConnectionsPane.svelte";
  import FilesPane from "$lib/components/FilesPane.svelte";
  import HistoryPane from "$lib/components/HistoryPane.svelte";
  import TablesPane from "$lib/components/TablesPane.svelte";
  import RedisKeysPane from "$lib/components/RedisKeysPane.svelte";
  import SqlEditor from "$lib/components/SqlEditor.svelte";
  import EditorTabs from "$lib/components/EditorTabs.svelte";
  import ReplaceMultilinePane from "$lib/components/ReplaceMultilinePane.svelte";
  import ResultsPane from "$lib/components/ResultsPane.svelte";
  import SettingsModal from "$lib/components/SettingsModal.svelte";
  import ConnectionsModal from "$lib/components/ConnectionsModal.svelte";
  import ConfigEditorModal from "$lib/components/ConfigEditorModal.svelte";
  import LicensesModal from "$lib/components/LicensesModal.svelte";
  import AboutModal from "$lib/components/AboutModal.svelte";
  import AiAnalysisModal from "$lib/components/AiAnalysisModal.svelte";
  import { withDangerousMarker } from "$lib/dangerousMarker";
  import DangerousConfirmModal from "$lib/components/DangerousConfirmModal.svelte";
  import BatchErrorModal from "$lib/components/BatchErrorModal.svelte";
  import RunLogConfirmModal from "$lib/components/RunLogConfirmModal.svelte";
  import QueryParamsModal from "$lib/components/QueryParamsModal.svelte";
  import {
    definitionFor,
    fillParams,
    findParams,
    paramEngineOf,
    paramInputSql,
    paramNames,
    parseDefinitions,
    sqlBodyOffset,
    type ParamInput,
  } from "$lib/queryParams";
  import SearchModal from "$lib/components/SearchModal.svelte";
  import ChatPane from "$lib/components/ChatPane.svelte";
  import AgentChatPane from "$lib/components/AgentChatPane.svelte";
  import { setPromptBuilder } from "$lib/agentChat/conversations.svelte";
  import { chatPrompt } from "$lib/agentChat/context";
  import { QUERYFOLIO_SKILL } from "$lib/agentChat/skill";
  import ProcessListPane from "$lib/components/ProcessListPane.svelte";
  import HelpPane from "$lib/components/HelpPane.svelte";
  import PaneDivider from "$lib/components/PaneDivider.svelte";

  let showSettings = $state(false);
  /// Connection editor (CYBERNEURA-DEV-1299). undefined = closed; a name = open on that connection
  let connectionsEditor = $state<{ name: string | null } | null>(null);
  let showSearch = $state(false);
  /// License list opened from the Third-Party Licenses menu item
  let showLicenses = $state(false);
  /// Version and build time opened from the About menu item (CYBERNEURA-DEV-1461)
  let showAbout = $state(false);
  /// Settings editor. null = closed
  let configEditorMode = $state<"config" | "source" | null>(null);
  /// Whether the settings editor has unsaved changes (so a mode switch does not discard them)
  let configEditorDirty = $state(false);

  /// Open the settings editor from the menu. Switching to a different mode while the visible editor has unsaved changes
  /// would lose the edits because the #key rebuilds it, so refuse that.
  function openConfigEditor(mode: "config" | "source") {
    if (configEditorMode !== null && configEditorMode !== mode && configEditorDirty) {
      // source mode has a Save only with config_override_write_command, so do not promise one
      toast.warning(
        configEditorMode === "config"
          ? "Save or discard your changes first"
          : "Finish or discard your edits first",
      );
      return;
    }
    configEditorMode = mode;
  }

  /// Whether any modal is open (the keyboard is considered to belong to the modal).
  /// aiAnalysis (the AI explanation of EXPLAIN) is rendered by ResultsPane rather than this file,
  /// but it covers the screen the same way, so it is checked here.
  const isModalOpen = () =>
    queryParamsPrompt !== null ||
    showSearch ||
    showSettings ||
    connectionsEditor !== null ||
    showLicenses ||
    showAbout ||
    configEditorMode !== null ||
    appStore.aiAnalysis !== null ||
    appStore.aiExplanation !== null ||
    appStore.dangerousConfirmReason !== null ||
    appStore.batchErrorPrompt !== null ||
    runLogConfirm !== null;

  /// Global shortcuts.
  /// - Cmd+K (mac) / Ctrl+K toggles the search modal
  /// - Ctrl+Tab / Ctrl+Shift+Tab switches editor tabs in history order
  function handleGlobalKeydown(e: KeyboardEvent) {
    if ((e.metaKey || e.ctrlKey) && e.key.toLowerCase() === "k") {
      e.preventDefault();
      showSearch = !showSearch;
      return;
    }
    // Ctrl+Tab is handled only when Ctrl is the sole modifier (Cmd+Tab is the OS app switcher and
    // Alt+Tab is the Windows window switcher, so do not interfere once more modifiers are held).
    // preventDefault is needed: the default is to move focus, so each press would take the focus
    // away from the editor.
    // Ignore it while a modal is open (so we never end up with the tab having moved unseen behind
    // it and a different file showing once it closes).
    if (e.key === "Tab" && e.ctrlKey && !e.metaKey && !e.altKey && !isModalOpen()) {
      e.preventDefault();
      void appStore.cycleEditorTab(e.shiftKey ? -1 : 1);
    }
  }

  /// End the cycling when Ctrl is released (only then does the chosen tab become the head of the history).
  function handleGlobalKeyup(e: KeyboardEvent) {
    if (e.key === "Control") {
      void appStore.endEditorTabCycle();
    }
  }

  /// When the window loses focus, the Ctrl keyup never arrives (e.g. when switching apps with
  /// Cmd+Tab). Carrying the cycling state over would make the next Ctrl+Tab continue from the old
  /// cycle, so end it here as well.
  function handleWindowBlur() {
    void appStore.endEditorTabCycle();
  }
  let editor: SqlEditor | undefined = $state();

  /// Confirmation dialog before writing a large number of rows back into the editor. null = not shown
  let runLogConfirm = $state<{
    rows: number;
    resolve: (choice: RunLogChoice) => void;
  } | null>(null);

  /// Ask whether to write back and wait for the choice.
  /// If an unanswered one remains, reject it before replacing it (same as the dangerous-statement confirmation)
  const confirmRunLog = (rows: number): Promise<RunLogChoice> =>
    new Promise((resolve) => {
      runLogConfirm?.resolve("cancel");
      runLogConfirm = { rows, resolve };
    });

  function resolveRunLogConfirm(choice: RunLogChoice) {
    const pending = runLogConfirm;
    runLogConfirm = null;
    pending?.resolve(choice);
  }

  /// Run from the editor. For a statement carrying `-- 📝 <label>`, after execution the result is
  /// written back below it as a TSV block comment (Run and Log).
  /// Display in the results table happens as usual regardless of whether anything is written back.
  // --- Named parameters (`:name`, CYBERNEURA-DEV-1400) ---
  //
  // Filled in right before running, from `-- @set name = value` lines of the query file and, for the
  // rest, the dialog. Only the text sent to run_query changes: the editor keeps the placeholders,
  // and Run and Log still matches the target range against the editor's text (`target`).

  /// The dialog waiting for an answer
  let queryParamsPrompt = $state<{
    names: string[];
    initial: Map<string, ParamInput>;
    defined: { name: string; value: string }[];
    resolve: (answer: { values: [string, ParamInput][]; remember: boolean } | null) => void;
  } | null>(null);

  const QUERY_PARAMS_KEY = "queryfolio.queryParams";

  /// Values typed last time, per connection + query file (so re-running asks with the same values).
  /// Stored as `[name, value]` pairs and read into a Map: a parameter may be named `__proto__`
  function loadParamValues(fileKey: string): Map<string, ParamInput> {
    const out = new Map<string, ParamInput>();
    try {
      const all = JSON.parse(localStorage.getItem(QUERY_PARAMS_KEY) ?? "{}");
      const saved: unknown = all && Object.hasOwn(all, fileKey) ? all[fileKey] : null;
      if (!Array.isArray(saved)) return out;
      for (const entry of saved) {
        if (!Array.isArray(entry) || typeof entry[0] !== "string") continue;
        const r = entry[1] as { value?: unknown; raw?: unknown } | null;
        if (typeof r?.value === "string") out.set(entry[0], { value: r.value, raw: r.raw === true });
      }
    } catch {
      // Unreadable storage: start empty
    }
    return out;
  }

  function saveParamValues(fileKey: string, values: [string, ParamInput][]) {
    try {
      const all = JSON.parse(localStorage.getItem(QUERY_PARAMS_KEY) ?? "{}") ?? {};
      const merged = loadParamValues(fileKey);
      for (const [name, v] of values) merged.set(name, v);
      // The key always contains \u0001, so it is never a special property name
      all[fileKey] = [...merged];
      localStorage.setItem(QUERY_PARAMS_KEY, JSON.stringify(all));
    } catch {
      // The run itself does not depend on remembering the values
    }
  }

  /**
   * Returns the statements with their `:name` parameters filled in (unchanged when there are none
   * or the engine has no parameters), or null when the dialog was cancelled.
   * `starts` are the statements' offsets in the active editor tab (for `-- @set` lookup).
   */
  async function fillQueryParams(statements: string[], starts: number[]): Promise<string[] | null> {
    // One dialog at a time (a second run started from behind the dialog would orphan the first)
    if (queryParamsPrompt !== null) return null;
    const connection = appStore.selectedConnection;
    const engine = paramEngineOf(
      appStore.connections.find((c) => c.name === connection)?.engine ?? "",
    );
    if (engine === null) return statements;
    const uses = statements.map((sql) => findParams(sql, engine));
    if (uses.every((u) => u.length === 0)) return statements;
    const tab = appStore.editorTabs.find((t) => t.id === appStore.activeEditorTabId);
    // The statement offsets come from the editor, which normalizes line endings to LF; an
    // unedited CRLF file still has CRLF in `content`, so normalize the same way before counting
    const defs = parseDefinitions((tab?.content ?? "").replace(/\r\n?/g, "\n"), engine);
    // Per statement: names the file defines (the definition above that statement wins)
    // Maps, not objects: a parameter may be named `__proto__`
    const fromFile = uses.map((u, i) => {
      const values = new Map<string, string>();
      for (const name of paramNames(u)) {
        // Measured from the SQL body: leading comment lines of the range (with a `-- @set`) still
        // come before the statement
        const d = definitionFor(defs, name, (starts[i] ?? 0) + sqlBodyOffset(statements[i], engine));
        if (d) values.set(name, d.value);
      }
      return values;
    });
    const ask = [
      ...new Set(
        uses.flatMap((u, i) => paramNames(u).filter((n) => !fromFile[i].has(n))),
      ),
    ];
    let typed = new Map<string, ParamInput>();
    if (ask.length > 0) {
      const fileKey = `${connection ?? ""}\u0001${tab?.file ?? ""}`;
      const defined = [
        ...new Map(
          uses.flatMap((u, i) =>
            paramNames(u)
              .filter((n) => fromFile[i].has(n))
              .map((n) => [n, { name: n, value: fromFile[i].get(n) ?? "" }] as const),
          ),
        ).values(),
      ];
      const answer = await new Promise<{
        values: [string, ParamInput][];
        remember: boolean;
      } | null>((resolve) => {
        queryParamsPrompt = { names: ask, initial: loadParamValues(fileKey), defined, resolve };
      });
      queryParamsPrompt = null;
      if (answer === null) return null;
      if (answer.remember) saveParamValues(fileKey, answer.values);
      typed = new Map(answer.values);
    }
    const filled: string[] = [];
    for (let i = 0; i < statements.length; i++) {
      const values = new Map(fromFile[i]);
      for (const name of paramNames(uses[i])) {
        const input = typed.get(name);
        if (!values.has(name) && input) values.set(name, paramInputSql(engine, input));
      }
      const result = fillParams(statements[i], uses[i], values);
      if (!result.ok) {
        toast.warning(`No value for :${result.missing.join(", :")}`);
        return null;
      }
      filled.push(result.sql);
    }
    return filled;
  }

  /// Where a run was started: the dialog can stay open for a while, and the run must not go to
  /// another tab, connection or database chosen in the meantime
  const runContext = () =>
    `${appStore.activeEditorTabId}\u0001${appStore.selectedConnection}\u0001${appStore.activeSchema}`;

  async function runStatements(
    statements: string[],
    starts: number[],
    allowDangerous: boolean[],
  ) {
    const context = runContext();
    const filled = await fillQueryParams(statements, starts);
    if (filled === null) return;
    if (runContext() !== context) {
      toast.info("The tab, connection or database changed while entering parameters — not run.");
      return;
    }
    await appStore.runBatch(
      filled.map((sql, i) => withDangerousMarker(sql, allowDangerous[i])),
    );
  }

  async function runStatement(target: RunTarget) {
    // Remember the editor tab where the run started. SqlEditor is rebuilt on every tab switch by
    // {#key appStore.activeEditorTabId}, so the editor reference always points at "the file open now".
    // Matching only the target's range could write into a different file that happens to have the
    // same SQL at the same position
    const tabId = appStore.activeEditorTabId;
    // Also remember the active schema (database). If the Database field is switched during
    // execution, the result for the pre-switch schema would stay in the file while neither the tab
    // nor the SQL changed, and a later reader would take it for a result of the current schema
    const schema = appStore.activeSchema;
    // Coming back to the same database is a switch too: the run may have used the other one
    const schemaSwitches = appStore.schemaSwitchesOf(appStore.selectedConnection);
    // Also remember the connection used for the run (when writing to a tab that has become
    // inactive, check that the tab has not moved to a different connection)
    const connection = appStore.selectedConnection;
    // The SQL that is run (parameters filled in). `target` stays as the editor's text: Run and Log
    // checks the range against it before writing back
    const filled = await fillQueryParams([target.sql], [target.from]);
    if (filled === null) {
      return;
    }
    // The dialog may have been open for a while: do not run on another tab / connection / database
    if (
      appStore.activeEditorTabId !== tabId ||
      appStore.selectedConnection !== connection ||
      appStore.activeSchema !== schema
    ) {
      toast.info("The tab, connection or database changed while entering parameters — not run.");
      return;
    }
    const sql = withDangerousMarker(filled[0], target.allowDangerous);
    if (target.logLabel === null) {
      await appStore.runQuery(sql);
      return;
    }
    // `out=<name>` in the label sends the whole result to a file next to the query file and
    // writes only a pointer to it below the statement (same idea as runandlog's `out=`)
    const output = parseRunLogLabel(target.logLabel).output;
    // The table shows only up to default_limit rows, but the log carries the whole result
    // (CYBERNEURA-DEV-1167): if the displayed result was cut, the run fetches it again without the
    // limit. A statement involving writes is not run again, and the displayed result is logged with
    // its "limited" note, as before
    const ran = await appStore.runQueryForLog(sql, output);
    if (!ran) {
      return;
    }
    // The heading uses the time when the execution finished. If the confirmation dialog below were
    // left open, it would become the approval time, so take it before waiting
    const executedAt = formatRunLogTimestamp(new Date());
    const source = { tabId, connection, target, schemaSwitches };
    // A failure replaces the previous block too: an old result left under the statement would be
    // read as the result of this run
    const writeError = (error: string, expectedSchema: string | null, statementRan = false) =>
      writeRunLogBlock(source, expectedSchema, (label) =>
        formatRunLogBlock(
          parseRunLogLabel(label).label,
          executedAt,
          runLogErrorBody(error, output, statementRan),
        ),
      );
    if ("error" in ran) {
      await writeError(ran.error, schema);
      return;
    }
    const { result, logFetch } = ran;
    // `\c` / `USE` is itself a switch by execution, so the schema that statement switched to
    // is considered "unchanged" (this result belongs to the post-switch schema)
    const expectedSchema = result.switched_schema ?? schema;
    let logged = result;
    let writtenFile: RunLogFile | null = null;
    switch (logFetch.kind) {
      case "full":
        logged = logFetch.result;
        break;
      case "file":
        writtenFile = logFetch.file;
        break;
      case "cancelled":
        toast.info("Cancelled while fetching every row — the log was not written.");
        return;
      case "failed":
        // An output file would be replaced by the cut rows; keep the previous one instead
        if (output !== null) {
          toast.error(`Could not fetch every row — ${output} was not written.`, {
            description: logFetch.error,
          });
          await writeError(
            `Could not fetch every row: ${logFetch.error}`,
            expectedSchema,
            true,
          );
          return;
        }
        toast.warning("Could not fetch every row — logging the rows shown.", {
          description: logFetch.error,
        });
        break;
    }
    let buildBlock: (label: string) => string;
    // A statement without a result set (INSERT etc.) has nothing to put in a file: its affected
    // row count goes inline as usual
    if (output !== null && logged.columns.length > 0) {
      if (connection === null) {
        return;
      }
      // The file gets every row, so there is nothing to confirm. When the displayed result was
      // complete (or cannot be run again) it is the one written; the backend serializes it.
      // The file is written before the block (a block pointing at a file that failed to be
      // written would be a false record), so the schema check the block gets when it is written
      // is done here too: a result of another database must not replace the file. A file the
      // re-fetch wrote has been checked by the backend already
      let file = writtenFile;
      if (file === null) {
        if (
          (await appStore.currentSchemaOf(connection)) !== expectedSchema ||
          appStore.schemaSwitchesOf(connection) !== schemaSwitches
        ) {
          toast.warning(
            `The database changed while the query was running — ${output} was not written.`,
          );
          return;
        }
        try {
          file = await writeRunLogOutput(connection, output, logged);
        } catch (e) {
          const message = e instanceof Error ? e.message : String(e);
          toast.error(`Could not write the log file ${output}`, { description: message });
          await writeError(message, expectedSchema, true);
          return;
        }
      }
      // The automatic LIMIT cut the rows written only when the displayed result went to the file
      const limitedTo =
        writtenFile === null &&
        logged.applied_limit !== null &&
        logged.rows.length >= logged.applied_limit
          ? logged.applied_limit
          : null;
      const written = file;
      buildBlock = (label: string) =>
        formatRunLogBlock(
          parseRunLogLabel(label).label,
          executedAt,
          runLogFileBody(written, limitedTo),
        );
    } else {
      // A large number of rows would fill the editor, so before writing back let the user choose
      // "write all / write only the head / do not write". A result exactly at the limit is the same
      // amount even if written in full, so do not ask
      let maxRows: number | undefined;
      if (logged.rows.length > RUN_LOG_CONFIRM_ROWS) {
        const choice = await confirmRunLog(logged.rows.length);
        if (choice === "cancel") {
          return;
        }
        maxRows = choice === "limited" ? RUN_LOG_CONFIRM_ROWS : undefined;
      }
      // Use a label re-read from the body right before writing back (passed by SqlEditor)
      buildBlock = (label: string) =>
        formatRunLogBlock(
          parseRunLogLabel(label).label,
          executedAt,
          runLogBody(logged, maxRows),
        );
    }
    await writeRunLogBlock(source, expectedSchema, buildBlock);
  }

  /// Write a Run and Log block below the statement that was run, and tell the user when it could
  /// not be written. expectedSchema: the active schema the run belongs to
  async function writeRunLogBlock(
    source: {
      tabId: number | null;
      connection: string | null;
      target: RunTarget;
      schemaSwitches: number;
    },
    expectedSchema: string | null,
    buildBlock: (label: string) => string,
  ) {
    const { tabId, connection, target } = source;
    // If the user moved to another tab during execution, write directly into that tab's body
    // (CYBERNEURA-DEV-858). The matching conditions are the same as the editor path, and if the
    // user returns to the tab while waiting, "active" is returned and it is written via the editor path
    let outcome: RunLogOutcome | "active" =
      appStore.schemaSwitchesOf(connection) === source.schemaSwitches ? "active" : "stale";
    if (outcome === "active" && tabId !== null && connection !== null && appStore.activeEditorTabId !== tabId) {
      outcome = await appStore.writeRunLogToInactiveTab(
        tabId,
        connection,
        expectedSchema,
        target,
        buildBlock,
      );
    }
    if (outcome === "active") {
      outcome =
        appStore.activeEditorTabId === tabId &&
        appStore.activeSchema === expectedSchema
          ? (editor?.writeRunLog(target, buildBlock) ?? "stale")
          : "stale";
    }
    switch (outcome) {
      case "stale":
        // The target drifted because of an edit, a tab close, or a schema switch during execution.
        // Notifying without writing is safer than writing to an unrelated position
        toast.warning(
          "The editor changed while the query was running — the log was not written.",
        );
        break;
      case "unmarked":
        // Removing the marker during execution = cancelling the write-back, so silently comply
        break;
      case "broken":
        toast.warning(
          "The existing log block is missing its closing */ — the log was not written.",
        );
        break;
      case "conflicted":
        toast.warning(
          "The file has unresolved external changes — the log was not written.",
        );
        break;
    }
  }

  // Replace Multiline: the editor's multi-line selection state and the display of the replace pane on the right.
  // Snapshot the selection when the pane is opened, and on insertion check that the range has not drifted
  // before replacing (prevents wrong insertion after a file switch or edit)
  let hasMultilineSelection = $state(false);
  let showReplacePane = $state(false);
  let replaceInitialLines = $state("");
  let replaceSnapshot: { from: number; to: number; text: string } | null = null;
  // Incremented every time the pane is reopened; remounts via #key to rebuild Lines
  let replaceOpenToken = $state(0);

  function openReplacePane() {
    const snap = editor?.getMainSelection();
    if (!snap) {
      return;
    }
    replaceSnapshot = snap;
    replaceInitialLines = snap.text;
    replaceOpenToken += 1;
    showReplacePane = true;
  }

  function applyReplace(result: string) {
    const snap = replaceSnapshot;
    const ok =
      snap != null &&
      (editor?.replaceRangeIfMatches(
        snap.from,
        snap.to,
        snap.text,
        result,
      ) ??
        false);
    if (ok) {
      showReplacePane = false;
    } else {
      // If the selection range has drifted (file switch or edit), notify without destroying anything
      toast.error("The editor selection changed — nothing was replaced.", {
        description: "Use Copy to grab the result instead.",
      });
    }
  }

  // Remember which query files are open so the next launch can reopen them (the store decides
  // whether anything is written; it reads the tab list and the active tab, not the SQL).
  $effect(() => {
    appStore.persistSessionTabs();
  });

  // Reset the selection tracking state and the replace pane on tab switch / close.
  // Depend on the active tab ID: when a same-named file is opened under a different connection,
  // only the tab can switch while selectedFile (the file name) stays the same, so depending on
  // selectedFile would leave a stale snapshot that gets wrongly applied to the new tab
  $effect(() => {
    // An editor that is shown reports its own (restored) selection when it is set up
    if (appStore.activeEditorTabId === null) {
      hasMultilineSelection = false;
    }
    showReplacePane = false;
    replaceSnapshot = null;
  });
  /// Tabs of the 2nd column of the left pane (query file list / query history / table list)
  let leftPaneTab = $state<"files" | "history" | "tables">("files");

  // Pane layout. Changed by dragging the dividers and saved to localStorage
  const LAYOUT_PREFIX = "queryfolio.layout.";
  const SIDEBAR_MIN = 140;
  const SIDEBAR_MAX = 500;
  /// The AI chat pane has long content, so allow a wider range than the sidebar
  const CHAT_MIN = 240;
  const CHAT_MAX = 720;
  const PROCESS_MIN = 240;
  const PROCESS_MAX = 900;
  const HELP_MIN = 260;
  const HELP_MAX = 720;
  const EDITOR_FRAC_MIN = 0.15;
  const EDITOR_FRAC_MAX = 0.85;

  function loadLayoutValue(key: string, fallback: number): number {
    try {
      const raw = localStorage.getItem(LAYOUT_PREFIX + key);
      if (raw === null) return fallback;
      const n = Number(raw);
      return Number.isFinite(n) ? n : fallback;
    } catch {
      return fallback;
    }
  }

  function saveLayoutValue(key: string, value: number) {
    try {
      localStorage.setItem(LAYOUT_PREFIX + key, String(value));
    } catch {
      // Keep the layout change itself working even when localStorage is unavailable
    }
  }

  function clamp(value: number, min: number, max: number): number {
    return Math.min(max, Math.max(min, value));
  }

  function setChatOpen(open: boolean) {
    showChat = open;
    saveLayoutValue("chatOpen", open ? 1 : 0);
    if (open && showProcessList) {
      setProcessListOpen(false);
    }
  }

  function setProcessListOpen(open: boolean, connection?: string | null) {
    if (open) {
      processConnection = connection ?? appStore.selectedConnection;
    }
    showProcessList = open;
    saveLayoutValue("processOpen", open ? 1 : 0);
    if (open && showChat) {
      setChatOpen(false);
    }
  }

  // Follow the selected connection (opening from the results pane can point it elsewhere
  // until the selection changes again)
  $effect(() => {
    const selected = appStore.selectedConnection;
    untrack(() => {
      processConnection = selected;
    });
  });

  /// Width of the connection list pane (px). The default is the previous w-56 = 224px
  let connectionsWidth = $state(
    clamp(loadLayoutValue("connectionsWidth", 224), SIDEBAR_MIN, SIDEBAR_MAX),
  );
  /// Width of the 2nd column (Files / History / Tables) pane (px)
  let sidebarWidth = $state(
    clamp(loadLayoutValue("sidebarWidth", 224), SIDEBAR_MIN, SIDEBAR_MAX),
  );
  /// Vertical fraction occupied by the editor. The default is the previous flex 3:2 = 0.6
  let editorFrac = $state(
    clamp(loadLayoutValue("editorFrac", 0.6), EDITOR_FRAC_MIN, EDITOR_FRAC_MAX),
  );
  // For converting editorFrac to px. Using the sum of the actual heights of the 2 panes being split,
  // not the whole column (including the toolbar), makes the drag follow the cursor exactly
  let editorPaneEl: HTMLDivElement | undefined = $state();
  let resultsPaneEl: HTMLDivElement | undefined = $state();

  /// Width of the AI chat pane (right) (px)
  let chatWidth = $state(
    clamp(loadLayoutValue("chatWidth", 360), CHAT_MIN, CHAT_MAX),
  );
  /// Whether the AI chat pane is open (the visibility is also carried over to the next launch)
  const initialChatOpen = loadLayoutValue("chatOpen", 0) === 1;
  let showChat = $state(initialChatOpen);
  /// Width of the process list pane (px). Kept apart from chatWidth: resizing one pane does
  /// not resize the other
  let processWidth = $state(
    clamp(loadLayoutValue("processWidth", 420), PROCESS_MIN, PROCESS_MAX),
  );
  /// The process list pane takes the chat pane's place: the two are exclusive
  let showProcessList = $state(
    !initialChatOpen && loadLayoutValue("processOpen", 0) === 1,
  );
  /// Connection whose processes are listed. Opening from the results pane picks the tab's
  /// connection; otherwise it follows the selected connection
  let processConnection = $state<string | null>(appStore.selectedConnection);
  let helpWidth = $state(
    clamp(loadLayoutValue("helpWidth", 380), HELP_MIN, HELP_MAX),
  );
  let showHelp = $state(loadLayoutValue("helpOpen", 0) === 1);

  // Base sizes at drag start. PaneDivider passes the cumulative delta from the start position, so
  // computing base + delta keeps in sync with the pointer even after clamp saturation
  let dragBaseConnections = 0;
  let dragBaseSidebar = 0;
  let dragBaseEditorFrac = 0;
  let dragBaseChat = 0;
  let dragBaseProcess = 0;
  let dragBaseHelp = 0;

  const selectedConnectionInfo = $derived(
    appStore.connections.find((c) => c.name === appStore.selectedConnection) ??
      null,
  );
  const selectedEngine = $derived(selectedConnectionInfo?.engine ?? null);
  const selectedCapabilities = $derived(
    selectedConnectionInfo?.capabilities ?? null,
  );

  // If the connection is switched to an engine without table support (redis, etc.) while the TABLES pane
  // is open, go back to FILES (so TablesPane does not call listTables)
  $effect(() => {
    if (
      leftPaneTab === "tables" &&
      selectedCapabilities &&
      !selectedCapabilities.supports_tables &&
      !selectedCapabilities.supports_key_browser
    ) {
      leftPaneTab = "files";
    }
  });

  onMount(() => {
    // Auto-reload / merge when an open query file is changed externally
    appStore.startFileWatcher();

    // What the agent chat sends with each message: the request plus the editor context (the
    // connection, the open query file, the statement at the cursor; the table list and the
    // Queryfolio skill with the first message). Built when the message is actually sent, which
    // can be later than when it was typed (queued messages)
    setPromptBuilder(async (connection, request, first, skillDir) => {
      const snapshot = await appStore.agentEditorContext(
        connection,
        editor?.getCurrentStatement() ?? "",
      );
      // The connection is not the selected one any more: send the request without the editor
      // context of another connection
      const info = appStore.connections.find((c) => c.name === connection);
      return chatPrompt(request, snapshot?.context ?? null, {
        schema: first ? snapshot?.schema : "",
        skill: first ? QUERYFOLIO_SKILL : "",
        skillDir,
        runLog: info?.capabilities.editor_language === "sql",
      });
    });

    // Reload on notification from the Reload config file menu item
    const unlistenPromise = listen("menu-reload-config", async () => {
      if (await appStore.reloadConnections()) {
        toast.success("Config reloaded");
      } else {
        toast.error("Failed to reload the config", {
          description: appStore.errorMessage ?? undefined,
        });
      }
    });

    // Notifications from the Edit config.yml / View override config yaml menu items
    const unlistenEditPromise = listen("menu-edit-config", () => {
      openConfigEditor("config");
    });
    const unlistenEditSourcePromise = listen("menu-view-override-config", () => {
      openConfigEditor("source");
    });
    // Third-Party Licenses menu item (app menu on macOS, directly under About in Help elsewhere)
    // Config > Settings… (Cmd+, / Ctrl+,): the form for the general settings
    const unlistenSettingsPromise = listen("menu-open-settings", () => {
      // The text editor would be covered by the form; let it finish first
      if (configEditorMode !== null) {
        toast.warning("Close the config editor first");
        return;
      }
      showSettings = true;
    });
    // About and Third-Party Licenses replace each other rather than stack (both are menu
    // dialogs at the same z-index, and each closes on Escape in the capture phase)
    const unlistenLicensesPromise = listen("menu-show-licenses", () => {
      showAbout = false;
      showLicenses = true;
    });
    // About menu item (app menu on macOS, Help elsewhere): our own dialog, since the standard
    // panel cannot show the build time line
    const unlistenAboutPromise = listen("menu-show-about", () => {
      showLicenses = false;
      showAbout = true;
    });

    // Close Tab menu item (Cmd+W / Ctrl+W). Does not close the window; closes only the active
    // editor tab. Does nothing if there is no tab. Also does nothing while a modal is open (so a tab
    // never closes unseen behind it; same treatment as Ctrl+Tab).
    // isModalOpen only knows modals whose state this page holds, so modals that individual components
    // open themselves (e.g. the cell edit preview of ResultsPane) are detected by the data-modal
    // attribute on the modal's root element
    const unlistenCloseTabPromise = listen("menu-close-editor-tab", () => {
      const id = appStore.activeEditorTabId;
      if (id === null || isModalOpen() || document.querySelector("[data-modal]")) {
        return;
      }
      appStore.closeEditorTab(id);
    });

    // A queue that processes open requests serially. openFileByTarget calls selectConnection, and the
    // store's generation guard cancels the earlier one when a later connection switch arrives, so
    // running several concurrently could silently drop a file of another connection. Open them one at
    // a time in order via a Promise chain (catch so one failure does not stop the chain; individual
    // failures are shown by openFileByTarget through errorMessage).
    let openQueue: Promise<void> = Promise.resolve();
    const enqueueOpen = (connection: string, fileName: string) => {
      openQueue = openQueue
        .then(() => appStore.openFileByTarget(connection, fileName))
        .catch(() => {});
    };

    // Notification when a request to open arrives via a queryfolio:// deep link / CLI while running.
    // Delivers the connection / file name whose location under the storage area the backend has
    // already verified. Even with multiple URLs in one event or several launches in quick succession, open them serially.
    const unlistenOpenFilePromise = listen<OpenTarget>(
      "open-query-file",
      (event) => {
        enqueueOpen(event.payload.connection, event.payload.fileName);
      },
    );
    const unlistenOpenFileErrPromise = listen<string>(
      "open-query-file-error",
      (event) => {
        toast.error("Failed to open the file", {
          description: event.payload,
        });
      },
    );

    // The app is about to quit or restart (leave.rs): save the query files and answer with those
    // that could not be saved
    const unlistenLeavePromise = listen<number>("save-before-leaving", async (event) => {
      const unsaved = await appStore.saveAllBeforeLeaving();
      await answerLeaveRequest(event.payload, unsaved);
    });

    void (async () => {
      // Calling frontend_ready makes the backend set ready=true and switch to sending events directly.
      // Before that, wait until the open-query-file / -error listeners are actually installed (the
      // listen Promise resolves); otherwise a request arriving in between would be dropped.
      await unlistenOpenFilePromise;
      await unlistenOpenFileErrPromise;
      // From then on the backend also waits for this page's answer before quitting
      await unlistenLeavePromise;
      try {
        const createdPath = await ensureConfigFile();
        if (createdPath) {
          toast.info("Created a config file", {
            description: `Edit ${createdPath} to add your connections`,
            action: {
              label: "Edit config.yml",
              onClick: () => openConfigEditor("config"),
            },
          });
        }
      } catch (e) {
        toast.error("Failed to create the config file", {
          description: String(e),
        });
      }
      await appStore.loadConnections();
      // Now that the listeners are installed, call frontend_ready to signal "ready", and receive and open
      // the launch-time targets plus those accumulated during startup all at once.
      // Later requests arrive directly via the open-query-file event (nothing is dropped).
      try {
        const { targets, errors } = await frontendReady();
        // Reopen the tabs of the last session first, on the same queue as the open requests. When
        // the launch names files to open, those end up active and the saved active tab is not
        // shown (its connection is then not opened either).
        const activateSaved = targets.length === 0;
        openQueue = openQueue
          .then(() => appStore.restoreSessionTabs(activateSaved))
          .catch(() => {});
        // Put them on the same queue as live events and open them serially (avoids running concurrently
        // with live events that arrive right after ready).
        for (const target of targets) {
          enqueueOpen(target.connection, target.fileName);
        }
        // Notify failures to resolve launch-time targets with a toast (in a GUI launch stderr is
        // invisible, and swallowing them would leave the user's explicit request with no response).
        for (const message of errors) {
          toast.error("Failed to open the requested file", {
            description: message,
          });
        }
      } catch (e) {
        toast.error("Failed to open the requested file", {
          description: String(e),
        });
        // The restore was not queued if frontend_ready itself failed (a second call is a no-op)
        openQueue = openQueue.then(() => appStore.restoreSessionTabs()).catch(() => {});
      }
    })();

    return () => {
      appStore.stopFileWatcher();
      void unlistenPromise.then((unlisten) => unlisten());
      void unlistenEditPromise.then((unlisten) => unlisten());
      void unlistenEditSourcePromise.then((unlisten) => unlisten());
      void unlistenLicensesPromise.then((unlisten) => unlisten());
      void unlistenAboutPromise.then((unlisten) => unlisten());
      void unlistenSettingsPromise.then((unlisten) => unlisten());
      void unlistenCloseTabPromise.then((unlisten) => unlisten());
      void unlistenOpenFilePromise.then((unlisten) => unlisten());
      void unlistenOpenFileErrPromise.then((unlisten) => unlisten());
      void unlistenLeavePromise.then((unlisten) => unlisten());
    };
  });
</script>

<svelte:window
  onkeydown={handleGlobalKeydown}
  onkeyup={handleGlobalKeyup}
  onblur={handleWindowBlur}
  onfocus={() => appStore.revealNotifiedTab()}
/>

<!-- overflow-hidden: even if an inner pane overflows, do not let it extend beyond the app frame
     (works as a pair with overflow: hidden on html/body. CYBERNEURA-DEV-421) -->
<div class="flex h-screen flex-col overflow-hidden bg-zinc-950 text-zinc-200">
  <Toolbar
    onRunCurrent={() => editor?.runCurrentStatement()}
    onOpenSearch={() => {
      showSearch = true;
    }}
    onOpenSettings={() => {
      showSettings = true;
    }}
    helpOpen={showHelp}
    onToggleHelp={() => {
      showHelp = !showHelp;
      saveLayoutValue("helpOpen", showHelp ? 1 : 0);
    }}
    chatOpen={showChat}
    onToggleChat={() => setChatOpen(!showChat)}
    processListOpen={showProcessList}
    onToggleProcessList={() => setProcessListOpen(!showProcessList)}
  />

  <!-- overflow-x-auto: the connection list / sidebar / chat are fixed-width with shrink-0, so
       when the window is narrowed, the right edge overflows after the central editor has been
       squashed to 0 width. Since the document is not made to scroll, this row must scroll
       horizontally by itself, otherwise the right-hand panes become unreachable
       (CYBERNEURA-DEV-421).
       Vertical overflow is suppressed because each pane has its own inner scroll area (specifying
       only one axis makes the other compute to auto, so hidden is set explicitly) -->
  <div class="flex min-h-0 flex-1 overflow-x-auto overflow-y-hidden">
    <div class="shrink-0" style="width: {connectionsWidth}px">
      <ConnectionsPane
        onEditConfig={() => openConfigEditor("config")}
        onManageConnections={(name) => {
          if (configEditorMode !== null) {
            toast.warning("Close the config editor first");
            return;
          }
          connectionsEditor = { name: name ?? null };
        }}
      />
    </div>
    <PaneDivider
      direction="vertical"
      annotate="pane-divider-connections"
      onDragStart={() => {
        dragBaseConnections = connectionsWidth;
      }}
      onDrag={(delta) => {
        connectionsWidth = clamp(
          dragBaseConnections + delta,
          SIDEBAR_MIN,
          SIDEBAR_MAX,
        );
      }}
      onDragEnd={() => saveLayoutValue("connectionsWidth", connectionsWidth)}
    />
    <div class="shrink-0" style="width: {sidebarWidth}px">
      {#if leftPaneTab === "files"}
        <FilesPane
          onShowHistory={() => {
            leftPaneTab = "history";
          }}
          onShowTables={() => {
            leftPaneTab = "tables";
          }}
        />
      {:else if leftPaneTab === "history"}
        <HistoryPane
          onShowFiles={() => {
            leftPaneTab = "files";
          }}
          onShowTables={() => {
            leftPaneTab = "tables";
          }}
        />
      {:else if selectedCapabilities?.supports_key_browser}
        <!-- Redis: the TABLES slot is the key browser (CYBERNEURA-DEV-1587) -->
        <RedisKeysPane
          onShowFiles={() => {
            leftPaneTab = "files";
          }}
          onShowHistory={() => {
            leftPaneTab = "history";
          }}
        />
      {:else}
        <TablesPane
          onShowFiles={() => {
            leftPaneTab = "files";
          }}
          onShowHistory={() => {
            leftPaneTab = "history";
          }}
        />
      {/if}
    </div>
    <PaneDivider
      direction="vertical"
      annotate="pane-divider-sidebar"
      onDragStart={() => {
        dragBaseSidebar = sidebarWidth;
      }}
      onDrag={(delta) => {
        sidebarWidth = clamp(dragBaseSidebar + delta, SIDEBAR_MIN, SIDEBAR_MAX);
      }}
      onDragEnd={() => saveLayoutValue("sidebarWidth", sidebarWidth)}
    />

    <div class="flex min-w-0 flex-1 flex-col">
      {#if appStore.selectedConnection}
        <EditorToolbar
          engine={selectedEngine}
          capabilities={selectedCapabilities}
          readonly={selectedConnectionInfo?.readonly ?? false}
          onExplain={() =>
            appStore.explainQuery(editor?.getCurrentStatement() ?? "")}
          onExplainSql={() =>
            appStore.explainSql(editor?.getCurrentStatement() ?? "")}
          onFormat={() => editor?.formatCurrentStatement()}
          showReplaceMultiline={hasMultilineSelection &&
            appStore.selectedFile !== null}
          onReplaceMultiline={openReplacePane}
          getStatement={() => editor?.getCurrentStatement() ?? ""}
        />
      {/if}
      <div
        class="flex min-h-0 basis-0 flex-col border-b border-zinc-700"
        style="flex-grow: {editorFrac}"
        bind:this={editorPaneEl}
      >
        {#if appStore.editorTabs.length > 0}
          <EditorTabs />
        {/if}
        <div class="min-h-0 flex-1">
          {#if appStore.selectedFile}
            <!-- Lay out the editor and the Replace Multiline pane side by side -->
            <div class="flex h-full min-h-0">
              <div class="min-w-0 flex-1">
                <!-- Rebuild the editor on tab switch so the undo history and
                     cursor are not mixed between tabs. Each tab's own are kept by the store
                     while it is not shown -->
                {#key appStore.activeEditorTabId}
                  <SqlEditor
                    bind:this={editor}
                    tabId={appStore.activeEditorTabId}
                    content={appStore.editorContent}
                    engine={selectedEngine}
                    editorLanguage={selectedCapabilities?.editor_language ?? null}
                    schemaMap={appStore.schemaMap}
                    onChange={(content) => appStore.updateEditorContent(content)}
                    onRun={(target) => void runStatement(target)}
                    onRunBatch={(statements, starts, allowDangerous) =>
                      void runStatements(statements, starts, allowDangerous)}
                    onSelectionChange={(info) => {
                      hasMultilineSelection = info.hasMultilineSelection;
                    }}
                  />
                {/key}
              </div>
              {#if showReplacePane}
                <div class="w-96 shrink-0 border-l border-zinc-700">
                  {#key replaceOpenToken}
                    <ReplaceMultilinePane
                      initialLines={replaceInitialLines}
                      onReplace={applyReplace}
                      onClose={() => {
                        showReplacePane = false;
                      }}
                    />
                  {/key}
                </div>
              {/if}
            </div>
          {:else}
            <div class="flex h-full items-center justify-center">
              <p class="text-sm text-zinc-600">
                Select or create a query file
              </p>
            </div>
          {/if}
        </div>
      </div>
      <PaneDivider
        direction="horizontal"
        annotate="pane-divider-results"
        onDragStart={() => {
          dragBaseEditorFrac = editorFrac;
        }}
        onDrag={(delta) => {
          const height =
            (editorPaneEl?.clientHeight ?? 0) +
            (resultsPaneEl?.clientHeight ?? 0);
          if (height <= 0) return;
          editorFrac = clamp(
            dragBaseEditorFrac + delta / height,
            EDITOR_FRAC_MIN,
            EDITOR_FRAC_MAX,
          );
        }}
        onDragEnd={() => saveLayoutValue("editorFrac", editorFrac)}
      />
      <div
        class="min-h-0 basis-0"
        style="flex-grow: {1 - editorFrac}"
        bind:this={resultsPaneEl}
      >
        <ResultsPane
          onOpenProcessList={(connection) =>
            setProcessListOpen(true, connection)}
        />
      </div>
    </div>

    <!-- AI chat pane. Sits to the right of the editor / results, spanning the full height -->
    {#if showChat}
      <PaneDivider
        direction="vertical"
        annotate="pane-divider-chat"
        onDragStart={() => {
          dragBaseChat = chatWidth;
        }}
        onDrag={(delta) => {
          // The pane is at the right edge, so the drag direction and the width change are inverted
          chatWidth = clamp(dragBaseChat - delta, CHAT_MIN, CHAT_MAX);
        }}
        onDragEnd={() => saveLayoutValue("chatWidth", chatWidth)}
      />
      <div class="shrink-0" style="width: {chatWidth}px">
        {#if appStore.agentInfo?.provider}
          <!-- A coding agent is configured (`agent:`): the pane talks to Claude Code / Codex -->
          <AgentChatPane
            onClose={() => setChatOpen(false)}
            onInsert={(sql) => appStore.insertSqlSnippet(sql)}
          />
        {:else}
          <ChatPane
            supportsAi={selectedCapabilities?.supports_ai ?? false}
            onClose={() => setChatOpen(false)}
            onInsert={(sql) => appStore.insertSqlSnippet(sql)}
          />
        {/if}
      </div>
    {/if}

    <!-- Process list pane. Takes the chat pane's place (the two are exclusive), with its own width -->
    {#if showProcessList}
      <PaneDivider
        direction="vertical"
        annotate="pane-divider-process-list"
        onDragStart={() => {
          dragBaseProcess = processWidth;
        }}
        onDrag={(delta) => {
          // The pane is at the right edge, so the drag direction and the width change are inverted
          processWidth = clamp(
            dragBaseProcess - delta,
            PROCESS_MIN,
            PROCESS_MAX,
          );
        }}
        onDragEnd={() => saveLayoutValue("processWidth", processWidth)}
      />
      <div class="shrink-0" style="width: {processWidth}px">
        <ProcessListPane
          connection={processConnection}
          onClose={() => setProcessListOpen(false)}
        />
      </div>
    {/if}

    <!-- Help pane. Sits further right of the chat pane (rightmost) -->
    {#if showHelp}
      <PaneDivider
        direction="vertical"
        annotate="pane-divider-help"
        onDragStart={() => {
          dragBaseHelp = helpWidth;
        }}
        onDrag={(delta) => {
          // The pane is at the right edge, so the drag direction and the width change are inverted
          helpWidth = clamp(dragBaseHelp - delta, HELP_MIN, HELP_MAX);
        }}
        onDragEnd={() => saveLayoutValue("helpWidth", helpWidth)}
      />
      <div class="shrink-0" style="width: {helpWidth}px">
        <HelpPane
          engine={selectedEngine}
          onClose={() => {
            showHelp = false;
            saveLayoutValue("helpOpen", 0);
          }}
          onInsert={(text) => appStore.insertSqlSnippet(text)}
        />
      </div>
    {/if}
  </div>
</div>

{#if showSearch}
  <SearchModal
    onClose={() => {
      showSearch = false;
    }}
    onOpenTable={() => {
      leftPaneTab = "tables";
    }}
  />
{/if}

{#if connectionsEditor !== null}
  <ConnectionsModal
    initialName={connectionsEditor.name}
    onClose={() => {
      connectionsEditor = null;
    }}
    onViewOverride={() => {
      connectionsEditor = null;
      openConfigEditor("source");
    }}
    onEditAsText={() => {
      connectionsEditor = null;
      openConfigEditor("config");
    }}
  />
{/if}

{#if showSettings}
  <SettingsModal
    onClose={() => {
      showSettings = false;
    }}
    onEditAsText={() => {
      showSettings = false;
      openConfigEditor("config");
    }}
  />
{/if}

<!-- Editor for the config file (opened from the menu). mode switches between config (config.yml)
     and source (the YAML of config_override_command).
     The native menu can be used even while a modal is shown, so rebuild with #key when mode
     changes (because the reload is settled at mount time) -->
{#if configEditorMode !== null}
  {#key configEditorMode}
    <ConfigEditorModal
      mode={configEditorMode}
      onDirtyChange={(dirty) => {
        configEditorDirty = dirty;
      }}
      onClose={() => {
        configEditorMode = null;
        configEditorDirty = false;
      }}
    />
  {/key}
{/if}

<!-- Modal for the AI explanation of the selected SQL (reuses the EXPLAIN explanation modal with a different heading) -->
{#if appStore.aiExplanation !== null}
  <AiAnalysisModal
    title="AI SQL Explanation"
    text={appStore.aiExplanation}
    onClose={() => appStore.closeAiExplanation()}
  />
{/if}

<!-- Pre-execution confirmation modal for dangerous statements (connections with allow_dangerous_statements enabled) -->
{#if appStore.dangerousConfirmReason !== null}
  <DangerousConfirmModal
    reason={appStore.dangerousConfirmReason}
    onConfirm={() => appStore.confirmDangerous()}
    onCancel={() => appStore.cancelDangerous()}
  />
{/if}

{#if appStore.batchErrorPrompt}
  <BatchErrorModal
    connection={appStore.batchErrorPrompt.connection}
    index={appStore.batchErrorPrompt.index}
    total={appStore.batchErrorPrompt.total}
    statement={appStore.batchErrorPrompt.statement}
    error={appStore.batchErrorPrompt.error}
    onStop={() => appStore.resolveBatchErrorPrompt(false)}
    onIgnoreErrors={() => appStore.resolveBatchErrorPrompt(true)}
  />
{/if}

{#if queryParamsPrompt}
  {@const prompt = queryParamsPrompt}
  <QueryParamsModal
    names={prompt.names}
    initial={prompt.initial}
    defined={prompt.defined}
    onSubmit={(values, remember) => prompt.resolve({ values, remember })}
    onCancel={() => prompt.resolve(null)}
  />
{/if}

<!-- Confirmation, for a statement with the 📝 marker, before writing a result with many rows back into the editor -->
{#if runLogConfirm !== null}
  <RunLogConfirmModal
    rows={runLogConfirm.rows}
    limit={RUN_LOG_CONFIRM_ROWS}
    onChoose={resolveRunLogConfirm}
  />
{/if}

<!-- Third-Party Licenses (opened from the menu). The native menu can be chosen even while a modal
     is shown, so place it after the other modals to put it on top (see also LicensesModal's z-index) -->
{#if showAbout}
  <AboutModal
    onClose={() => {
      showAbout = false;
    }}
  />
{/if}

{#if showLicenses}
  <LicensesModal
    onClose={() => {
      showLicenses = false;
    }}
  />
{/if}
