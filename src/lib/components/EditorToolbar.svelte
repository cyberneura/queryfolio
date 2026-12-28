<script lang="ts">
  import { toast } from "svelte-sonner";
  import { ask } from "@tauri-apps/plugin-dialog";
  import appStore from "$lib/stores/app.svelte";
  import { connectionStatus, type ConnectionStatus } from "$lib/api";
  import type { EngineCapabilities } from "$lib/api";

  interface Props {
    engine: string | null;
    /// Engine capability declaration (used to decide which UI to show). null means SQL-equivalent
    capabilities: EngineCapabilities | null;
    readonly: boolean;
    /// Handler for pressing the Explain button (+page.svelte extracts the statement at the
    /// editor cursor position and passes it to appStore.explainQuery)
    onExplain: () => void;
    /// Handler for pressing the Explain SQL button (+page.svelte extracts the statement at the
    /// editor cursor position and passes it to appStore.explainSql)
    onExplainSql: () => void;
    /// Handler for pressing the Format button (+page.svelte calls
    /// SqlEditor.formatCurrentStatement)
    onFormat: () => void;
    /// Whether multiple lines are selected. When true, the Replace Multiline button is shown
    showReplaceMultiline: boolean;
    /// Handler for pressing the Replace Multiline button (+page.svelte opens the pane)
    onReplaceMultiline: () => void;
    /// The statement at the editor cursor (or the selection). Given to the coding agent as
    /// context when the inline AI field is handled by an agent
    getStatement: () => string;
  }

  let {
    engine,
    capabilities,
    readonly,
    onExplain,
    onExplainSql,
    onFormat,
    showReplaceMultiline,
    onReplaceMultiline,
    getStatement,
  }: Props = $props();

  const isSqlite = $derived(
    ["sqlite", "sqlite3"].includes((engine ?? "").toLowerCase()),
  );

  /// Decide which capabilities to show (not yet fetched = null is treated as SQL-equivalent and shows everything)
  const supportsSchemas = $derived(capabilities?.supports_schemas ?? true);
  const supportsExplain = $derived(capabilities?.supports_explain ?? true);
  const supportsFormat = $derived(capabilities?.supports_format ?? true);
  const supportsAi = $derived(capabilities?.supports_ai ?? true);
  /// Manual transactions (CYBERNEURA-DEV-1398). Not offered until the capabilities are known
  const supportsManualTransaction = $derived(
    capabilities?.supports_manual_transaction ?? false,
  );
  const txConnection = $derived(appStore.selectedConnection);
  const reconnecting = $derived(
    txConnection !== null && appStore.isReconnecting(txConnection),
  );
  const reconnectBlocker = $derived(
    txConnection === null ? null : appStore.reconnectBlocker(txConnection),
  );
  let status = $state<ConnectionStatus | null>(null);
  let connectionMenuOpen = $state(false);
  let connectionMenu: HTMLDivElement | undefined = $state();
  let connectionButton: HTMLButtonElement | undefined = $state();

  const connectionStates = {
    connecting: { label: "Connecting…", color: "bg-amber-400" },
    connected: { label: "Connected", color: "bg-emerald-400" },
    disconnected: { label: "Disconnected", color: "bg-red-400" },
    last_connected: { label: "Last seen connected", color: "bg-zinc-500" },
    unknown: { label: "Unknown", color: "bg-zinc-500" },
  };
  const waitingForConnection = $derived(
    reconnecting || appStore.selectedConnectionRunningTab?.phase === "connecting",
  );
  const indicator = $derived(
    connectionStates[waitingForConnection ? "connecting" : status ?? "unknown"],
  );

  $effect(() => {
    // Reset the disclosure when its connection changes.
    if (txConnection !== null) {
      status = null;
    }
    connectionMenuOpen = false;
  });

  $effect(() => {
    const connection = txConnection;
    if (!connection || reconnecting) {
      return;
    }
    let stopped = false;
    let timer: ReturnType<typeof setTimeout>;
    const refresh = async () => {
      const next = await connectionStatus(connection).catch(() => null);
      if (!stopped) {
        status = next;
        timer = setTimeout(refresh, next === "connecting" ? 1_000 : 5_000);
      }
    };
    void refresh();
    return () => {
      stopped = true;
      clearTimeout(timer);
    };
  });

  const dismissConnectionMenu = (event: PointerEvent) => {
    if (connectionMenuOpen && !connectionMenu?.contains(event.target as Node)) {
      connectionMenuOpen = false;
    }
  };
  const onConnectionMenuKeydown = (event: KeyboardEvent) => {
    if (connectionMenuOpen && event.key === "Escape") {
      connectionMenuOpen = false;
      connectionButton?.focus();
    }
  };

  const reconnectSelected = async () => {
    const connection = txConnection;
    connectionMenuOpen = false;
    connectionButton?.focus();
    if (!connection) {
      return;
    }
    // Reconnecting waits for nothing, so ask only when it can lose uncommitted changes: a manual
    // transaction, or an engine that keeps SQL-started transactions on one session.
    if (
      appStore.transactionOf(connection) !== null ||
      appStore.isTransactionPending(connection) ||
      /^(duckdb|mssql|sqlserver)$/i.test(engine ?? "")
    ) {
      const confirmed = await ask(
        "Reconnecting ends this database session and rolls back any uncommitted changes.",
        { title: "Reconnect", kind: "warning", okLabel: "Reconnect", cancelLabel: "Cancel" },
      ).catch(() => false);
      if (!confirmed || txConnection !== connection) {
        return;
      }
    }
    void appStore.reconnect(connection);
  };

  const txOpen = $derived(
    txConnection !== null && appStore.transactionOf(txConnection) !== null,
  );
  const txBusy = $derived(
    txConnection === null ||
      reconnecting ||
      appStore.isTransactionPending(txConnection) ||
      appStore.selectedConnectionRunningTab !== null,
  );

  /// Visibility state and input content of the inline input field for AI generation
  let showAiInput = $state(false);
  let aiInstruction = $state("");
  let aiInputEl: HTMLInputElement | undefined = $state();

  const aiConfigured = $derived(appStore.aiInfo?.configured ?? false);

  /// The coding agent configured in `agent:` (CYBERNEURA-DEV-1354). When there is one, the
  /// inline AI field hands the instruction to it instead of the built-in SQL generation: the
  /// agent edits the open query file and its reply is shown in a toast. It works on files, so
  /// it is offered for every engine (the built-in generation needs supports_ai)
  const agentName = $derived(
    appStore.agentInfo?.provider ? (appStore.agentInfo.provider_name ?? "Agent") : null,
  );
  /// Whether the inline AI field can be used at all
  const aiFieldAvailable = $derived(agentName !== null || (supportsAi && aiConfigured));

  /// Title of the AI button (explains how to configure when unset or on error)
  const aiButtonTitle = $derived(
    agentName
      ? `Ask ${agentName} to change this query file. It edits the file directly, ` +
          "and its reply is shown as a notification."
      : appStore.agentError
        ? `The agent is unavailable: ${appStore.agentError}`
        : aiConfigured
      ? `Generate SQL with AI (${appStore.aiInfo?.model})`
      : appStore.aiError
        ? `AI is unavailable: ${appStore.aiError}`
        : "AI is not configured. Add an 'ai:' section (provider: openai, " +
          "api_key: ...) to config.yml or the override YAML.",
  );

  /// Title of the Explain SQL button (explains how to configure when unset or on error)
  const explainSqlButtonTitle = $derived(
    aiConfigured
      ? "Explain the SQL statement under the cursor with AI " +
          `(${appStore.aiInfo?.model}). Sends the SQL and schema info ` +
          "(table/column names), not your data."
      : appStore.aiError
        ? `AI is unavailable: ${appStore.aiError}`
        : "AI is not configured. Add an 'ai:' section (provider: openai, " +
          "api_key: ...) to config.yml or the override YAML.",
  );

  // Focus the input field once it is opened
  $effect(() => {
    if (showAiInput) {
      aiInputEl?.focus();
    }
  });

  const submitAiInstruction = async (e: SubmitEvent) => {
    e.preventDefault();
    if (appStore.aiGenerating) {
      return;
    }
    const done = agentName
      ? await appStore.runAgentOnce(aiInstruction, getStatement())
      : await appStore.generateSql(aiInstruction);
    if (done) {
      aiInstruction = "";
      showAiInput = false;
    }
  };

  const onAiInputKeydown = (e: KeyboardEvent) => {
    if (e.key === "Escape" && !appStore.aiGenerating) {
      showAiInput = false;
    }
  };

  /// Resolve a conflicted tab: overwrite the disk with the local edits (force)
  const onOverwriteConflict = async () => {
    if (await appStore.overwriteActiveFileConflict()) {
      toast.success("Saved (overwrote the external change)");
    } else {
      toast.error("Failed to save the file", {
        description: appStore.errorMessage ?? undefined,
      });
    }
  };

  /// Resolve a conflicted tab: discard the local edits and reload the disk contents
  const onDiscardConflict = async () => {
    await appStore.discardActiveFileConflict();
  };

  const onSchemaChange = async (e: Event) => {
    const select = e.currentTarget as HTMLSelectElement;
    const schema = select.value;
    const previous = appStore.activeSchema;
    if (await appStore.changeActiveSchema(schema)) {
      if (schema !== previous) {
        toast.success(`Switched to ${schema}`);
      }
    } else {
      toast.error("Failed to switch the database", {
        description: appStore.errorMessage ?? undefined,
      });
      // If it fails, restore the display
      select.value = previous ?? "";
    }
  };
</script>

<svelte:window onpointerdowncapture={dismissConnectionMenu} onkeydown={onConnectionMenuKeydown} />

<!-- On a narrow window (e.g. when the chat pane is open), wrap the buttons that do not fit,
     to prevent the button row from overflowing and becoming invisible -->
<div
  class="flex shrink-0 flex-wrap items-center gap-x-2 gap-y-1 border-b border-zinc-700 bg-zinc-900 px-3 py-1"
>
  {#if txConnection}
    <div class="relative" bind:this={connectionMenu}>
      <button
        type="button"
        class="flex items-center gap-1.5 rounded px-1.5 py-1 text-[10px] text-zinc-400 hover:bg-zinc-800 hover:text-zinc-200"
        data-annotate="button-connection-status"
        aria-label={`Connection: ${indicator.label}`}
        title={`Connection: ${indicator.label}`}
        aria-expanded={connectionMenuOpen}
        aria-controls={connectionMenuOpen ? "editor-connection-menu" : undefined}
        bind:this={connectionButton}
        onclick={() => {
          connectionMenuOpen = !connectionMenuOpen;
        }}
      >
        <span class="size-2 rounded-full {indicator.color}" aria-hidden="true"></span>
        <i class="bi bi-chevron-down" aria-hidden="true"></i>
      </button>
      {#if connectionMenuOpen}
        <div
          id="editor-connection-menu"
          class="absolute top-full left-0 z-30 mt-1 min-w-max rounded border border-zinc-700 bg-zinc-900 p-1 text-xs shadow-lg"
        >
          <p class="px-2 py-1.5 text-zinc-400" role="status">Connection: {indicator.label}</p>
          <button
            type="button"
            class="flex w-full items-center gap-2 rounded px-2 py-1.5 text-zinc-200 enabled:hover:bg-zinc-800 disabled:text-zinc-500"
            data-annotate="button-reconnect"
            disabled={reconnectBlocker !== null}
            title={reconnectBlocker ?? undefined}
            onclick={reconnectSelected}
          >
            <i class="bi bi-arrow-clockwise" aria-hidden="true"></i> Reconnect
          </button>
        </div>
      {/if}
    </div>
  {/if}

  {#if engine}
    <span
      class="rounded bg-zinc-800 px-1.5 py-0.5 text-[10px] uppercase tracking-wide text-zinc-400"
      data-annotate="text-editor-engine"
    >
      {engine}
    </span>
  {/if}

  {#if readonly}
    <span
      class="rounded bg-yellow-500/15 px-1.5 py-0.5 text-[10px] tracking-wide text-yellow-400"
      title="Write statements are rejected (readonly: true in config)"
      data-annotate="badge-editor-readonly"
    >
      read-only
    </span>
  {/if}

  <!-- While in conflict with an external change, always show the resolution actions that can be reached (overwrite / discard).
         This is an escape hatch for the case where clicking the file list again becomes Rename and never reaches the reopen path. -->
  {#if appStore.activeFileConflicted}
    <span
      class="flex items-center gap-1 rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] tracking-wide text-amber-400"
      title="This file was changed on disk while you have unsaved edits"
      data-annotate="badge-editor-conflict"
    >
      <i class="bi bi-exclamation-triangle-fill" aria-hidden="true"></i> conflict
    </span>
    <button
      type="button"
      class="rounded border border-amber-500/50 bg-amber-500/15 px-2 py-0.5 text-xs text-amber-300 hover:bg-amber-500/25"
      data-annotate="button-conflict-overwrite"
      title="Save your edits, overwriting the external change on disk"
      onclick={onOverwriteConflict}
    >
      <i class="bi bi-save" aria-hidden="true"></i> Overwrite
    </button>
    <button
      type="button"
      class="rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-700"
      data-annotate="button-conflict-discard"
      title="Discard your unsaved edits and reload the file from disk"
      onclick={onDiscardConflict}
    >
      <i class="bi bi-arrow-counterclockwise" aria-hidden="true"></i> Discard
    </button>
  {/if}

  {#if supportsSchemas}
    <span class="text-xs text-zinc-500">Database:</span>
    {#if isSqlite || appStore.schemas.length <= 1}
      <span class="font-mono text-xs text-zinc-300" data-annotate="text-active-schema">
        {appStore.activeSchema ?? "(default)"}
      </span>
    {:else}
      <select
        class="max-w-64 rounded border border-zinc-600 bg-zinc-800 px-1.5 py-0.5 font-mono text-xs text-zinc-200 outline-none focus:border-blue-400 disabled:opacity-50"
        data-annotate="select-active-schema"
        value={appStore.activeSchema ?? ""}
        disabled={appStore.selectedConnectionBatchRunning || reconnecting}
        title={appStore.selectedConnectionBatchRunning
          ? "Locked while the selected statements run"
          : undefined}
        onchange={onSchemaChange}
      >
        {#if appStore.activeSchema && !appStore.schemas.includes(appStore.activeSchema)}
          <option value={appStore.activeSchema}>{appStore.activeSchema}</option>
        {/if}
        {#each appStore.schemas as schema (schema)}
          <option value={schema}>{schema}</option>
        {/each}
      </select>
    {/if}
  {/if}

  <!-- Manual transaction (CYBERNEURA-DEV-1398): one pooled connection held for the
       connection's statements until Commit / Rollback -->
  {#if supportsManualTransaction && txConnection}
    <button
      type="button"
      class="rounded border px-2 py-0.5 text-xs disabled:cursor-not-allowed disabled:opacity-50 {txOpen
        ? 'border-amber-500/60 bg-amber-500/15 text-amber-300 hover:bg-amber-500/25'
        : 'border-zinc-600 bg-zinc-800 text-zinc-300 hover:bg-zinc-700'}"
      data-annotate="toggle-manual-transaction"
      aria-pressed={txOpen}
      title={txOpen
        ? "Manual transaction: statements run on one session until Commit / Rollback. " +
          "Click to go back to Auto (rolls back)."
        : "Auto-commit: each statement commits on its own. Click for a manual transaction " +
          "(BEGIN now, then Commit / Rollback from here)."}
      disabled={txBusy}
      onclick={() => {
        if (txConnection) {
          void appStore.setManualTransaction(txConnection, !txOpen);
        }
      }}
    >
      <i class="bi {txOpen ? 'bi-lock-fill' : 'bi-unlock'}" aria-hidden="true"></i>
      {txOpen ? "Manual" : "Auto"}
    </button>
    {#if txOpen}
      <span
        class="rounded bg-amber-500/15 px-1.5 py-0.5 text-[10px] tracking-wide text-amber-400"
        title="Changes are not visible to other sessions until committed"
        data-annotate="badge-transaction-open"
      >
        transaction open
      </span>
      <button
        type="button"
        class="rounded border border-emerald-500/50 bg-emerald-500/15 px-2 py-0.5 text-xs text-emerald-300 hover:bg-emerald-500/25 disabled:cursor-not-allowed disabled:opacity-50"
        data-annotate="button-transaction-commit"
        title="COMMIT, then start a new transaction"
        disabled={txBusy}
        onclick={() => {
          if (txConnection) {
            void appStore.commitTransaction(txConnection);
          }
        }}
      >
        <i class="bi bi-check2" aria-hidden="true"></i> Commit
      </button>
      <button
        type="button"
        class="rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-700 disabled:cursor-not-allowed disabled:opacity-50"
        data-annotate="button-transaction-rollback"
        title="ROLLBACK, then start a new transaction"
        disabled={txBusy}
        onclick={() => {
          if (txConnection) {
            void appStore.rollbackTransaction(txConnection);
          }
        }}
      >
        <i class="bi bi-arrow-counterclockwise" aria-hidden="true"></i> Rollback
      </button>
    {/if}
  {/if}

  <div
    class="ml-auto flex min-w-0 flex-wrap items-center justify-end gap-x-2 gap-y-1"
  >
    <!-- Shown only while multiple lines are selected. Opens the line-by-line bulk replace pane -->
    {#if showReplaceMultiline}
      <button
        type="button"
        class="rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-700"
        data-annotate="button-replace-multiline"
        title="Replace the selected lines with a template (e.g. KILL %%%;)"
        aria-label="Replace the selected lines with a template"
        onclick={onReplaceMultiline}
      >
        <i class="bi bi-body-text" aria-hidden="true"></i> Replace Multiline
      </button>
    {/if}
    <!-- Format the statement at the cursor position (enabled only when a file is open) -->
    {#if supportsFormat}
      <button
        type="button"
        class="rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-700 disabled:cursor-not-allowed disabled:opacity-50"
        data-annotate="button-format"
        title="Format the SQL statement under the cursor"
        aria-label="Format the SQL statement under the cursor"
        disabled={!appStore.selectedFile}
        onclick={onFormat}
      >
        <i class="bi bi-braces" aria-hidden="true"></i> Format
      </button>
    {/if}
    <!-- Run the statement at the cursor position with the engine-specific EXPLAIN (standalone feature, no AI needed) -->
    {#if supportsExplain}
      <button
        type="button"
        class="rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-700 disabled:cursor-not-allowed disabled:opacity-50"
        data-annotate="button-explain"
        title="Run EXPLAIN for the SELECT statement under the cursor"
        aria-label="Run EXPLAIN for the SELECT statement under the cursor"
        disabled={appStore.selectedConnectionRunningTab !== null}
        onclick={onExplain}
      >
        <i class="bi bi-diagram-3" aria-hidden="true"></i> Explain
      </button>
    {/if}
    <!-- Have the AI explain the statement at the cursor position in plain language (enabled only when AI is configured) -->
    {#if supportsAi}
      <button
        type="button"
        class="flex items-center gap-1 rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-700 disabled:cursor-not-allowed disabled:opacity-50"
        data-annotate="button-ai-explain-sql"
        title={explainSqlButtonTitle}
        disabled={!aiConfigured || appStore.aiExplaining}
        onclick={onExplainSql}
      >
        {#if appStore.aiExplaining}
          <!-- Spinner while the explanation is being generated -->
          <span
            class="inline-block size-3 animate-spin rounded-full border-2 border-zinc-300 border-t-transparent"
            data-annotate="spinner-ai-explaining"
          ></span>
          Explaining...
        {:else}
          <i class="bi bi-info-circle" aria-hidden="true"></i> Explain SQL
        {/if}
      </button>
    {/if}
    {#if !supportsAi && agentName === null}
      <!-- The AI UI is not shown for this engine -->
    {:else if showAiInput}
      <form
        class="flex min-w-0 items-center gap-1"
        onsubmit={submitAiInstruction}
      >
        <input
          bind:this={aiInputEl}
          bind:value={aiInstruction}
          class="w-72 max-w-full rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-200 outline-none placeholder:text-zinc-500 focus:border-blue-400"
          data-annotate="input-ai-instruction"
          placeholder={agentName
            ? `Tell ${agentName} what to change in this file...`
            : "Describe the query in natural language..."}
          disabled={appStore.aiGenerating}
          onkeydown={onAiInputKeydown}
        />
        <button
          type="submit"
          class="flex items-center gap-1 rounded border border-blue-500/50 bg-blue-500/15 px-2 py-0.5 text-xs text-blue-300 hover:bg-blue-500/25 disabled:cursor-not-allowed disabled:opacity-50"
          data-annotate="button-ai-generate"
          disabled={appStore.aiGenerating || !aiInstruction.trim()}
        >
          {#if appStore.aiGenerating}
            <!-- Spinner while generating -->
            <span
              class="inline-block size-3 animate-spin rounded-full border-2 border-blue-300 border-t-transparent"
              data-annotate="spinner-ai-generating"
            ></span>
            {agentName ? "Working..." : "Generating..."}
          {:else}
            {agentName ? "Ask" : "Generate"}
          {/if}
        </button>
        {#if appStore.agentRunning}
          <!-- The agent can take a while; let the user stop it (edits it already made stay) -->
          <button
            type="button"
            class="flex items-center gap-1 rounded border border-zinc-600 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-800"
            data-annotate="button-ai-agent-stop"
            title="Stop the agent"
            onclick={() => appStore.cancelAgentOnce()}
          >
            <i class="bi bi-stop-fill" aria-hidden="true"></i> Stop
          </button>
        {/if}
        <button
          type="button"
          class="rounded px-1.5 py-0.5 text-xs text-zinc-400 hover:bg-zinc-800 hover:text-zinc-200 disabled:cursor-not-allowed disabled:opacity-50"
          data-annotate="button-ai-close"
          title="Close (Esc)"
          aria-label="Close (Esc)"
          disabled={appStore.aiGenerating}
          onclick={() => {
            showAiInput = false;
          }}
        >
          <i class="bi bi-x-lg" aria-hidden="true"></i>
        </button>
      </form>
    {:else}
      <button
        type="button"
        class="rounded border border-zinc-600 bg-zinc-800 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-700 disabled:cursor-not-allowed disabled:opacity-50"
        data-annotate="button-ai-toggle"
        title={aiButtonTitle}
        aria-label={agentName ? `Ask ${agentName}` : "Generate SQL with AI"}
        disabled={!aiFieldAvailable}
        onclick={() => {
          showAiInput = true;
        }}
      >
        <i class="bi bi-stars" aria-hidden="true"></i> AI
      </button>
    {/if}
  </div>
</div>
