<script lang="ts">
  import { onDestroy, onMount, untrack } from "svelte";
  import { EditorState, Compartment, StateEffect } from "@codemirror/state";
  import {
    EditorView,
    Decoration,
    ViewPlugin,
    ViewUpdate,
    keymap,
    lineNumbers,
    drawSelection,
    highlightActiveLineGutter,
  } from "@codemirror/view";
  import type { DecorationSet } from "@codemirror/view";
  import {
    defaultKeymap,
    history,
    historyKeymap,
    indentWithTab,
    isolateHistory,
  } from "@codemirror/commands";
  import { search, searchKeymap } from "@codemirror/search";
  import {
    ensureSyntaxTree,
    syntaxTree,
    HighlightStyle,
    syntaxHighlighting,
  } from "@codemirror/language";
  import { toast } from "svelte-sonner";
  import { tags as t } from "@lezer/highlight";
  import { acceptCompletion, autocompletion, completionKeymap } from "@codemirror/autocomplete";
  import type { CompletionContext, CompletionResult } from "@codemirror/autocomplete";
  import { sql, MSSQL, MySQL, PostgreSQL, SQLite } from "@codemirror/lang-sql";
  import {
    buildCompletionModel,
    completeSql,
    completionWindow,
    dialectForEngine,
    SQL_COMPLETION_VALID_FOR,
  } from "$lib/editor/sqlCompletion";
  import { oneDark } from "@codemirror/theme-one-dark";
  import { formatSql } from "$lib/sqlFormat";
  import { vscodeMultiSelection } from "$lib/editor/vscodeEditing";
  import { redisLanguage } from "$lib/editor/redisLanguage";
  import { esLanguage } from "$lib/editor/esLanguage";
  import { hasDangerousMarkerAbove } from "$lib/dangerousMarker";
  import { findRunLogLabel, planRunLogWrite } from "$lib/runLog";
  import type { RunLogOutcome, RunTarget } from "$lib/runLog";
  import {
    captureTabState,
    minimalChange,
    restoreTabState,
    toEditorText,
  } from "$lib/editor/tabState";
  import appStore from "$lib/stores/app.svelte";

  interface Props {
    /// The editor tab shown. The component is rebuilt when it changes
    tabId: number | null;
    content: string;
    engine: string | null;
    /// Editor language (capabilities.editor_language). null is treated as "sql"
    editorLanguage: string | null;
    /// Table name -> column name list for schema-based completion (null if not fetched yet)
    schemaMap: Record<string, string[]> | null;
    onChange: (content: string) => void;
    /// Passes the execution target (the SQL, its range in the editor, and whether there is a 📝 marker).
    /// After the result comes back, the caller returns the same target via writeRunLog()
    onRun: (target: RunTarget) => void;
    /// Called instead of onRun when the selection spans two or more SQL statements.
    /// The statements are passed in document order and run one by one
    /// `starts` are the statements' offsets in the document (for `-- @set` parameter definitions)
    onRunBatch: (statements: string[], starts: number[], allowDangerous: boolean[]) => void;
    /// Called every time the selection changes. Notifies whether it spans multiple lines (the display
    /// condition of the Replace Multiline button). The selected text itself is snapshotted with
    /// getMainSelection() at the time the dialog opens, so it is not passed here
    onSelectionChange?: (info: { hasMultilineSelection: boolean }) => void;
  }

  let {
    tabId,
    content,
    engine,
    editorLanguage,
    schemaMap,
    onChange,
    onRun,
    onRunBatch,
    onSelectionChange,
  }: Props = $props();

  /// Whether the language executes line by line (redis: 1 line = 1 command).
  /// SQL executes per Statement of the syntax tree
  const isLineBased = () => editorLanguage === "redis";

  /// Whether the language executes per request block (es: method line + JSON body)
  const isBlockBased = () => editorLanguage === "es";

  /// Whether it is the SQL language (a target of SQL-only processing such as Format). null is treated as "sql"
  const isSqlLanguage = () =>
    editorLanguage === null || editorLanguage === "sql";

  let editorElement: HTMLDivElement;
  let view: EditorView | null = null;
  /// The tab this editor was made for: when the component is destroyed by a tab switch, the prop
  /// already names the next one
  const ownTabId = untrack(() => tabId);
  /// The scroll position, kept up to date because it cannot be read any more in onDestroy (the
  /// element has left the page by then). null = never scrolled
  let scrollPosition: StateEffect<unknown> | null = null;
  const languageCompartment = new Compartment();

  /// How long a multi-statement run may block to finish parsing the document before splitting it
  const PARSE_BEFORE_RUN_TIMEOUT_MS = 1000;

  const dialectFor = (engineName: string | null) => {
    switch ((engineName ?? "").toLowerCase()) {
      case "mysql":
      case "mariadb":
        return MySQL;
      case "postgres":
      case "postgresql":
        return PostgreSQL;
      case "sqlite":
      case "sqlite3":
        return SQLite;
      case "mssql":
      case "sqlserver":
        return MSSQL;
      default:
        return PostgreSQL;
    }
  };

  // Schema completion (tables / columns / aliases) is our own source ($lib/editor/sqlCompletion)
  // instead of the `schema` option of lang-sql: that one offers columns only after `table.`,
  // resolves names case-sensitively and cannot read SQL Server's bracketed keys
  // (CYBERNEURA-DEV-1355). The model is built once per schema map; columns are looked up per
  // completion, so a huge schema costs nothing until its tables are referenced.
  const schemaCompletionSource = (
    engineName: string | null,
    map: Record<string, string[]> | null,
  ) => {
    const model = buildCompletionModel(map, dialectForEngine(engineName));
    return (context: CompletionContext): CompletionResult | null => {
      if (!model) {
        return null;
      }
      // Only the text around the cursor is read: the source runs while typing, and a query file
      // can carry megabytes of Run and Log comments
      const window = completionWindow(context.state.doc.length, context.pos);
      const result = completeSql(
        model,
        context.state.sliceDoc(window.from, window.to),
        context.pos - window.from,
        context.explicit,
      );
      return (
        result && {
          from: result.from + window.from,
          options: result.options,
          validFor: SQL_COMPLETION_VALID_FOR,
        }
      );
    };
  };

  // The language extension put into languageCompartment. Switched by the engine's editor_language
  // (sql: dialect + schema completion. Reserved-word completion is inserted in uppercase, following SQL convention).
  // When adding a new editor language, add a branch here
  const languageExtension = (
    language: string | null,
    engineName: string | null,
    map: Record<string, string[]> | null,
  ) => {
    if (language === "redis") {
      return redisLanguage;
    }
    if (language === "es") {
      return esLanguage;
    }
    const dialect = dialectFor(engineName);
    return [
      sql({ dialect, upperCaseKeywords: true }),
      dialect.language.data.of({
        autocomplete: schemaCompletionSource(engineName, map),
      }),
    ];
  };

  // Return the range of the Statement node that contains the cursor.
  // If the cursor is between two statements, return the previous one (same behavior as common SQL editors).
  const statementRangeAt = (
    state: EditorState,
    pos: number,
  ): { from: number; to: number } | null => {
    const top = syntaxTree(state).topNode;
    let previous: { from: number; to: number } | null = null;
    for (
      let node = top.firstChild;
      node !== null;
      node = node.nextSibling
    ) {
      if (node.name !== "Statement") {
        continue;
      }
      if (pos >= node.from && pos <= node.to) {
        return { from: node.from, to: node.to };
      }
      if (node.to < pos) {
        previous = { from: node.from, to: node.to };
      }
    }
    return previous;
  };

  // Whether it is an ES method line (the first line of a request block).
  // Same rule as the backend (leading_method in elasticsearch.rs):
  // if the first token of the line is an HTTP method, it is a method line (a line of the JSON body
  // never starts with a method name)
  const ES_METHOD_LINE = /^(GET|POST|PUT|DELETE|HEAD|PATCH)(\s|$)/i;

  // Return the range of the ES request block that contains the cursor.
  // Search upward from the cursor line for the first method line, then downward from there
  // up to just before the next method line (or EOF). If there is no method line
  // upward, null (no execution target).
  const esBlockRange = (
    state: EditorState,
    pos: number,
  ): { from: number; to: number } | null => {
    const doc = state.doc;
    const cursorLine = doc.lineAt(pos).number;
    let startLine: number | null = null;
    for (let n = cursorLine; n >= 1; n--) {
      if (ES_METHOD_LINE.test(doc.line(n).text.trimStart())) {
        startLine = n;
        break;
      }
    }
    if (startLine === null) {
      return null;
    }
    let endLine = doc.lines;
    for (let n = startLine + 1; n <= doc.lines; n++) {
      if (ES_METHOD_LINE.test(doc.line(n).text.trimStart())) {
        endLine = n - 1;
        break;
      }
    }
    // Do not include trailing blank lines in the block (so the highlight does not stretch)
    while (endLine > startLine && doc.line(endLine).text.trim() === "") {
      endLine--;
    }
    const first = trimmedLineRange(state, doc.line(startLine).from);
    const last = trimmedLineRange(state, doc.line(endLine).from);
    if (!first || !last) {
      return null;
    }
    return { from: first.from, to: last.to };
  };

  // Return the range of the trimmed text of a line (null for a blank line)
  const trimmedLineRange = (
    state: EditorState,
    pos: number,
  ): { from: number; to: number } | null => {
    const line = state.doc.lineAt(pos);
    const text = state.sliceDoc(line.from, line.to);
    const leading = text.length - text.trimStart().length;
    const trailing = text.length - text.trimEnd().length;
    if (leading + trailing >= text.length) {
      return null;
    }
    return { from: line.from + leading, to: line.to - trailing };
  };

  // Return the range of the execution target. **Always use this same range for both highlighting and execution**
  // (using separate logic would cause a bug where the displayed and the executed SQL diverge).
  //
  // Note: lezer's error recovery parses "\d" as ⚠(backslash) + Statement("d"),
  // so using the Statement range as is would execute SQL with the backslash
  // missing. Correct it with the following rules:
  // - If the cursor line starts with \ and there is no Statement containing the cursor, or
  //   that Statement's start line also starts with \ (a misparse caused by a meta line), use the
  //   trimmed range of the cursor line as the execution target
  // - Otherwise use the Statement range, but if what precedes the range (from the line start to
  //   the Statement start) is only whitespace and backslashes, extend the range toward the line
  //   start to include the backslash (when the previous-statement fallback returns a meta line)
  const executionTargetRange = (
    state: EditorState,
    pos: number,
  ): { from: number; to: number } | null => {
    // Line-based language (redis): if there is a selection, use it (batch execution of multiple
    // lines); otherwise use the cursor line. If the cursor line is empty, fall back to the previous
    // non-empty line (same behavior as the SQL "previous statement")
    if (isLineBased()) {
      const sel = state.selection.main;
      if (!sel.empty) {
        return { from: sel.from, to: sel.to };
      }
      const current = trimmedLineRange(state, pos);
      if (current) {
        return current;
      }
      for (
        let n = state.doc.lineAt(pos).number - 1;
        n >= 1;
        n--
      ) {
        const range = trimmedLineRange(state, state.doc.line(n).from);
        if (range) {
          return range;
        }
      }
      return null;
    }
    // Block-based language (es): if there is a selection, use it; otherwise use the request block
    // containing the cursor (method line + body)
    if (isBlockBased()) {
      const sel = state.selection.main;
      if (!sel.empty) {
        return { from: sel.from, to: sel.to };
      }
      return esBlockRange(state, pos);
    }
    const range = statementRangeAt(state, pos);
    const cursorLine = trimmedLineRange(state, pos);
    const cursorLineText = cursorLine
      ? state.sliceDoc(cursorLine.from, cursorLine.to)
      : "";

    if (cursorLineText.startsWith("\\")) {
      const inStatement =
        range !== null && pos >= range.from && pos <= range.to;
      if (!inStatement) {
        return cursorLine;
      }
      const firstLine = trimmedLineRange(state, range.from);
      const firstLineText = firstLine
        ? state.sliceDoc(firstLine.from, firstLine.to)
        : "";
      if (firstLineText.startsWith("\\")) {
        return cursorLine;
      }
    }

    if (!range) {
      return null;
    }

    // Include the backslash (error token) just before the Statement in the range
    const startLine = state.doc.lineAt(range.from);
    const beforeStatement = state.sliceDoc(startLine.from, range.from);
    const match = beforeStatement.match(/^(\s*)\\+$/);
    if (match) {
      return { from: startLine.from + match[1].length, to: range.to };
    }
    return range;
  };

  // Return the statements touched by a non-empty selection, as whole statements (a selection that
  // starts or ends inside a statement still runs that statement entirely, so what runs is what
  // is highlighted). null unless it covers two or more statements: a selection inside one
  // statement keeps the usual "statement at the cursor" behavior.
  // SQL only: redis / es already send a selection as is and the backend splits it.
  //
  // `tree` must reach the end of the selection when the result is run: the parser works in the
  // background, and a statement past the parsed part would be dropped or cut off. The highlight
  // passes the current tree (it only draws)
  const batchTargetRanges = (
    state: EditorState,
    tree: ReturnType<typeof syntaxTree>,
  ): { from: number; to: number }[] | null => {
    if (!isSqlLanguage()) {
      return null;
    }
    const sel = state.selection.main;
    if (sel.empty) {
      return null;
    }
    // Strict comparison: selecting whole lines ends the selection at the start of the next
    // line, which must not pull in the statement that starts there
    const touchesSelection = (range: { from: number; to: number }) =>
      range.to > sel.from && range.from < sel.to;
    const ranges: { from: number; to: number }[] = [];
    for (
      let node = tree.topNode.firstChild;
      node !== null;
      node = node.nextSibling
    ) {
      if (node.name !== "Statement" || !touchesSelection(node)) {
        continue;
      }
      // Same backslash correction as executionTargetRange (lezer splits "\d" off the statement)
      const startLine = state.doc.lineAt(node.from);
      const match = state
        .sliceDoc(startLine.from, node.from)
        .match(/^(\s*)\\+$/);
      let from = match ? startLine.from + match[1].length : node.from;
      // A meta command has no `;`, so lezer folds it into the statement on the following lines
      // (`\c db` + `SELECT 1;` would run as one broken statement). A meta command is always one
      // line: split each one off
      while (
        state.sliceDoc(from, from + 1) === "\\" &&
        state.doc.lineAt(from).to < node.to
      ) {
        const meta = trimmedLineRange(state, from);
        if (meta && touchesSelection(meta)) {
          ranges.push(meta);
        }
        // Move to the next line holding something other than whitespace or a line comment
        // (a comment between two meta commands must not end the splitting)
        let next = state.doc.lineAt(from).to;
        while (next < node.to) {
          const rest = state.sliceDoc(next, node.to);
          next += rest.length - rest.trimStart().length;
          if (next >= node.to || state.sliceDoc(next, next + 2) !== "--") {
            break;
          }
          next = state.doc.lineAt(next).to;
        }
        from = next;
      }
      const range = { from, to: node.to };
      if (state.sliceDoc(range.from, range.to).trim() && touchesSelection(range)) {
        ranges.push(range);
      }
    }
    return ranges.length >= 2 ? ranges : null;
  };

  // Notify whether the current main selection spans multiple lines
  const emitSelectionChange = (state: EditorState) => {
    if (!onSelectionChange) {
      return;
    }
    const sel = state.selection.main;
    const startLine = state.doc.lineAt(sel.from).number;
    const endLine = state.doc.lineAt(sel.to).number;
    onSelectionChange({
      hasMultilineSelection: !sel.empty && endLine > startLine,
    });
  };

  // Snapshot of the current main selection (taken when Replace Multiline is opened).
  // Later, verify by text that the range has not shifted due to document edits
  export function getMainSelection(): {
    from: number;
    to: number;
    text: string;
  } {
    if (!view) {
      return { from: 0, to: 0, text: "" };
    }
    const sel = view.state.selection.main;
    return {
      from: sel.from,
      to: sel.to,
      text: view.state.sliceDoc(sel.from, sel.to),
    };
  }

  // Public method that replaces the snapshotted range [from, to) with text.
  // It runs only when the current text of that range matches expected; if the range has shifted
  // because of a file switch or edit, it does nothing and returns false (prevents inserting into
  // or destroying an unrelated place). After replacing, the whole inserted text is selected
  export function replaceRangeIfMatches(
    from: number,
    to: number,
    expected: string,
    text: string,
  ): boolean {
    if (!view) {
      return false;
    }
    const docLength = view.state.doc.length;
    if (from < 0 || to < from || to > docLength) {
      return false;
    }
    if (view.state.sliceDoc(from, to) !== expected) {
      return false;
    }
    view.dispatch({
      changes: { from, to, insert: text },
      selection: { anchor: from, head: from + text.length },
    });
    view.focus();
    return true;
  }

  const currentStatementText = (state: EditorState): string => {
    const range = executionTargetRange(state, state.selection.main.head);
    if (!range) {
      return "";
    }
    return state.sliceDoc(range.from, range.to);
  };

  /// Extract the execution target together with the information needed for writing back (range and 📝 label).
  /// null if there is no execution target / it is only whitespace.
  ///
  /// The log write-back uses a SQL block comment (`/* ... */`), so
  /// the marker is looked at only in SQL-language editors (redis / es differ in both the line
  /// comment syntax and the block comment)
  const runTargetAt = (state: EditorState): RunTarget | null => {
    const range = executionTargetRange(state, state.selection.main.head);
    if (!range) {
      return null;
    }
    const sql = state.sliceDoc(range.from, range.to);
    if (!sql.trim()) {
      return null;
    }
    return {
      sql,
      from: range.from,
      to: range.to,
      logLabel: isSqlLanguage()
        ? findRunLogLabel(state.doc.toString(), range.from, range.to)
        : null,
      allowDangerous:
        isSqlLanguage() && hasDangerousMarkerAbove(state.doc.toString(), range.from),
    };
  };

  /// Public method that writes the result-log block comment back right after the executed statement.
  /// For deciding whether it can be written (range verification and re-fetching the label),
  /// see planRunLogWrite (runLog.ts).
  ///
  /// The cursor position and focus are not moved — the write-back is an asynchronous insertion
  /// after execution completes, and the user may be editing another place in the meantime.
  export function writeRunLog(
    target: RunTarget,
    buildBlock: (label: string) => string,
  ): RunLogOutcome {
    if (!view) {
      return "stale";
    }
    const write = planRunLogWrite(view.state.doc.toString(), target, buildBlock);
    if (typeof write === "string") {
      return write;
    }
    view.dispatch({
      changes: { from: write.from, to: write.to, insert: write.insert },
    });
    return "written";
  }

  // Highlight plugin that adds a border and background to the line of the statement at the cursor
  const statementHighlight = ViewPlugin.fromClass(
    class {
      decorations: DecorationSet;

      constructor(view: EditorView) {
        this.decorations = this.build(view);
      }

      update(update: ViewUpdate) {
        if (update.docChanged || update.selectionSet) {
          this.decorations = this.build(update.view);
        }
      }

      build(view: EditorView): DecorationSet {
        // Highlight the same ranges as the execution target (prevents display and execution from diverging)
        const single = executionTargetRange(
          view.state,
          view.state.selection.main.head,
        );
        const ranges =
          batchTargetRanges(view.state, syntaxTree(view.state)) ??
          (single ? [single] : []);
        const decorations = [];
        // Two statements can share a line (`KILL 1; KILL 2;`); a line decoration is added once
        let lastDecorated = 0;
        for (const range of ranges) {
          const firstLine = view.state.doc.lineAt(range.from);
          const lastLine = view.state.doc.lineAt(range.to);
          for (
            let n = Math.max(firstLine.number, lastDecorated + 1);
            n <= lastLine.number;
            n++
          ) {
            const line = view.state.doc.line(n);
            let className = "cm-active-statement";
            if (n === firstLine.number) {
              className += " cm-active-statement-first";
            }
            if (n === lastLine.number) {
              className += " cm-active-statement-last";
            }
            decorations.push(
              Decoration.line({ class: className }).range(line.from),
            );
          }
          lastDecorated = Math.max(lastDecorated, lastLine.number);
        }
        return Decoration.set(decorations);
      }
    },
    { decorations: (plugin) => plugin.decorations },
  );

  // Run the selected statements one by one if the selection spans several, otherwise the
  // statement at the cursor
  const runFromState = (state: EditorState) => {
    let batch: { from: number; to: number }[] | null = null;
    if (isSqlLanguage() && !state.selection.main.empty) {
      const tree = ensureSyntaxTree(
        state,
        state.doc.length,
        PARSE_BEFORE_RUN_TIMEOUT_MS,
      );
      if (!tree) {
        toast.warning(
          "The selection is too large to split into statements. Select fewer statements.",
        );
        return;
      }
      batch = batchTargetRanges(state, tree);
    }
    if (batch) {
      const doc = state.doc.toString();
      onRunBatch(
        batch.map((range) => state.sliceDoc(range.from, range.to)),
        batch.map((range) => range.from),
        batch.map((range) => hasDangerousMarkerAbove(doc, range.from)),
      );
      return;
    }
    const target = runTargetAt(state);
    if (target) {
      onRun(target);
    }
  };

  // Public method to be called from the toolbar's Run button
  export function runCurrentStatement() {
    if (view) {
      runFromState(view.state);
    }
  }

  // Public method that returns the statement at the cursor (the same range as the execution target).
  // Used by the toolbar's Explain button to get the statement for EXPLAIN
  export function getCurrentStatement(): string {
    return view ? currentStatementText(view.state) : "";
  }

  // Public method that formats the statement at the cursor and replaces its range with the result.
  // When it cannot be formatted (unsupported syntax, risk of breaking it), formatSql returns the
  // original text, so nothing changes and nothing is done.
  export function formatCurrentStatement() {
    // The SQL formatter is SQL-only (the Format button itself is also hidden by capability)
    if (!view || !isSqlLanguage()) {
      return;
    }
    const state = view.state;
    const range = executionTargetRange(state, state.selection.main.head);
    if (!range) {
      return;
    }
    const original = state.sliceDoc(range.from, range.to);
    // T-SQL breaks unless the formatter lexes bracket identifiers and #temp (sqlFormat.ts)
    const dialect = /^(mssql|sqlserver)$/i.test(engine ?? "") ? "mssql" : undefined;
    const formatted = formatSql(original, dialect);
    if (formatted === original) {
      return;
    }
    view.dispatch({
      changes: { from: range.from, to: range.to, insert: formatted },
      selection: { anchor: range.from + formatted.length },
    });
    view.focus();
  }

  const runKeymap = keymap.of([
    {
      key: "Mod-Enter",
      run: (editorView) => {
        runFromState(editorView.state);
        return true;
      },
    },
  ]);

  const editorTheme = EditorView.theme({
    "&": {
      height: "100%",
      fontSize: "13px",
    },
    // Base text (identifiers, table/column names) is brighter than oneDark's default.
    ".cm-content": {
      color: "#f3f5f9",
    },
    ".cm-cursor, .cm-dropCursor": {
      borderLeftColor: "#f3f5f9",
    },
    ".cm-scroller": {
      fontFamily:
        "ui-monospace, SFMono-Regular, Menlo, Monaco, monospace",
    },
    // The frame is drawn with inset box-shadows, not borders: borders take up layout space,
    // so the text would shift by 1-2px whenever the highlighted statement changes.
    // The top / bottom edges are layers set per line through custom properties because
    // box-shadow does not combine across classes.
    // Forced-colors mode (Windows high contrast) drops box-shadow; the transparent outline
    // takes no layout space either and is repainted in a system color there.
    ".cm-active-statement": {
      "--qf-statement-top": "0 0 transparent",
      "--qf-statement-bottom": "0 0 transparent",
      backgroundColor: "rgba(96, 165, 250, 0.08)",
      boxShadow:
        "inset 2px 0 0 rgba(96, 165, 250, 0.6), inset -1px 0 0 rgba(96, 165, 250, 0.25), var(--qf-statement-top), var(--qf-statement-bottom)",
      outline: "1px solid transparent",
      outlineOffset: "-1px",
    },
    ".cm-active-statement-first": {
      "--qf-statement-top": "inset 0 1px 0 rgba(96, 165, 250, 0.25)",
    },
    ".cm-active-statement-last": {
      "--qf-statement-bottom": "inset 0 -1px 0 rgba(96, 165, 250, 0.25)",
    },
  });

  // Brighter variants of oneDark's syntax palette (overrides oneDark's HighlightStyle).
  const brightHighlightStyle = HighlightStyle.define([
    { tag: [t.keyword, t.operatorKeyword, t.modifier], color: "#eac6ff" },
    { tag: [t.string, t.special(t.string)], color: "#d8f5b0" },
    { tag: [t.number, t.bool, t.null], color: "#ffd7a3" },
    { tag: [t.function(t.variableName), t.function(t.propertyName)], color: "#b3ddff" },
    { tag: [t.name, t.propertyName, t.variableName], color: "#f3f5f9" },
    { tag: [t.comment], color: "#c0c7da", fontStyle: "italic" },
    { tag: [t.operator, t.punctuation, t.separator], color: "#e2e7f0" },
    { tag: [t.typeName, t.className], color: "#ffeab0" },
  ]);

  onMount(() => {
    const restored = restoreTabState(
      ownTabId === null ? null : appStore.editorStateOf(ownTabId),
      content,
      [
        lineNumbers(),
        highlightActiveLineGutter(),
        drawSelection(),
        history(),
        autocompletion(),
        // Show the search panel at the top of the editor (aligned with ConfigEditorModal)
        search({ top: true }),
        // VSCode-compatible multi-cursor / multiple selections (Alt+click, Shift+Alt+drag,
        // Mod-l). Mod-d / Mod-Shift-l are in the searchKeymap below
        vscodeMultiSelection,
        // Evaluate Mod-Enter before defaultKeymap
        runKeymap,
        // Put searchKeymap before defaultKeymap. Escape is in both, and
        // while the search panel is open we want "close the panel" to win
        // (if there is no panel to close it returns false and falls through to defaultKeymap's
        // simplifySelection)
        keymap.of(searchKeymap),
        keymap.of([
          ...defaultKeymap,
          ...historyKeymap,
          ...completionKeymap,
          // While completion candidates are shown, Tab confirms the candidate (same as VSCode). Added because completionKeymap
          // confirms only with Enter. With no candidates, acceptCompletion
          // returns false and the next indentWithTab indents
          { key: "Tab", run: acceptCompletion },
          indentWithTab,
        ]),
        languageCompartment.of(
          languageExtension(editorLanguage, engine, schemaMap),
        ),
        oneDark,
        syntaxHighlighting(brightHighlightStyle),
        editorTheme,
        statementHighlight,
        EditorView.updateListener.of((update) => {
          if (update.docChanged) {
            scrollPosition = scrollPosition?.map(update.changes) ?? null;
            onChange(update.state.doc.toString());
          }
          // Notify of selection changes (including shifts caused by document changes)
          if (update.selectionSet || update.docChanged) {
            emitSelectionChange(update.state);
          }
        }),
      ],
    );
    const editorView = new EditorView({
      state: restored.state,
      scrollTo: restored.scroll ?? undefined,
      parent: editorElement,
    });
    view = editorView;
    scrollPosition = restored.scroll;
    editorView.scrollDOM.addEventListener(
      "scroll",
      () => {
        scrollPosition = editorView.scrollSnapshot();
      },
      { passive: true },
    );
    emitSelectionChange(editorView.state);
  });

  onDestroy(() => {
    if (view && ownTabId !== null) {
      const { state } = view;
      appStore.keepEditorState(ownTabId, () => captureTabState(state, scrollPosition));
    }
    view?.destroy();
    view = null;
  });

  // Reflect it in the editor when content is changed externally, e.g. by switching files
  $effect(() => {
    const nextContent = content;
    if (!view) {
      return;
    }
    const currentDoc = view.state.doc.toString();
    if (nextContent !== currentDoc) {
      const change = minimalChange(currentDoc, toEditorText(nextContent));
      if (change) {
        // An undo step of its own, not merged with what was typed just before (as in tabState.ts)
        view.dispatch({ changes: change, annotations: isolateHistory.of("full") });
      } else {
        // Only the line breaks differ (a CRLF file): the editor's text is what gets saved
        onChange(currentDoc);
      }
    }
  });

  // Swap the editor language and the completion schema when the engine or schema map changes
  $effect(() => {
    // Evaluate before the view guard so the dependencies are tracked as reactive dependencies
    const extension = languageExtension(editorLanguage, engine, schemaMap);
    if (!view) {
      return;
    }
    view.dispatch({
      effects: languageCompartment.reconfigure(extension),
    });
  });
</script>

<div
  bind:this={editorElement}
  class="sql-editor-host h-full min-h-0 overflow-hidden"
  data-annotate="editor-sql"
></div>

<style>
  /* oneDark theme background rules can win over the EditorView.theme override
     due to CodeMirror's theme precedence, so override reliably with CSS */
  .sql-editor-host :global(.cm-editor),
  .sql-editor-host :global(.cm-gutters) {
    background-color: #111111 !important;
  }
</style>
