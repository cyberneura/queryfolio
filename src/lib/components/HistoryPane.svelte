<script lang="ts">
  import { withoutDangerousMarker } from "$lib/dangerousMarker";
  import * as api from "$lib/api";
  import type { QueryHistoryEntry } from "$lib/api";
  import appStore from "$lib/stores/app.svelte";
  import { toast } from "svelte-sonner";
  import {
    databaseLabel,
    formatElapsed,
    parseHistorySearch,
    ranOnOtherDatabase,
  } from "$lib/historyView";

  interface Props {
    /// Switch to the FILES / TABLES tab (+page.svelte owns the tab state)
    onShowFiles: () => void;
    onShowTables: () => void;
  }

  let { onShowFiles, onShowTables }: Props = $props();

  /// Redis shows its key browser in the TABLES slot (CYBERNEURA-DEV-1587)
  const keysTab = $derived(appStore.selectedCapabilities?.supports_key_browser === true);

  /// Debounce time for incremental search
  const SEARCH_DEBOUNCE_MS = 250;
  /// Number of history entries fetched at once
  const FETCH_LIMIT = 200;

  let search = $state("");
  let entries = $state<QueryHistoryEntry[]>([]);
  /// The connection `entries` belong to. Rows are shown (and inserted) only while it is the
  /// selected one, so the previous connection's rows cannot be clicked during the debounce
  let entriesConnection = $state<string | null>(null);
  /// Numbers each load so a late response cannot replace a newer one
  let loadSeq = 0;
  let loading = $state(false);
  let loadError = $state<string | null>(null);

  const load = async (connection: string | null, searchText: string) => {
    const seq = ++loadSeq;
    if (!connection) {
      entries = [];
      entriesConnection = null;
      loadError = null;
      return;
    }
    loading = true;
    try {
      // `db:<name>` in the search box filters by the database the statement ran on
      const query = parseHistorySearch(searchText);
      const result = await api.listQueryHistory(
        connection,
        query.text || undefined,
        FETCH_LIMIT,
        query.db ?? undefined,
      );
      if (seq !== loadSeq) return;
      entries = result;
      entriesConnection = connection;
      loadError = null;
    } catch (e) {
      if (seq !== loadSeq) return;
      loadError = typeof e === "string" ? e : String(e);
      entries = [];
      entriesConnection = connection;
    } finally {
      if (seq === loadSeq) loading = false;
    }
  };

  // Reload when the connection or search term changes (also runs on first mount).
  // Also subscribe to query execution completion (queryCompletions) to pick up the history just after execution.
  // Search is incremental, so debounce it to limit the number of calls.
  $effect(() => {
    const connection = appStore.selectedConnection;
    const searchText = search.trim();
    void appStore.queryCompletions;
    const timer = setTimeout(() => {
      void load(connection, searchText);
    }, SEARCH_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  });

  /// Turn a history timestamp (ISO 8601) into a short local format
  const formatTime = (iso: string): string => {
    const date = new Date(iso);
    if (Number.isNaN(date.getTime())) {
      return iso;
    }
    const pad = (n: number) => String(n).padStart(2, "0");
    return (
      `${date.getFullYear()}-${pad(date.getMonth() + 1)}-${pad(date.getDate())}` +
      ` ${pad(date.getHours())}:${pad(date.getMinutes())}`
    );
  };

  /// Return the first line of the SQL for list display
  const firstLine = (sql: string): string =>
    withoutDangerousMarker(sql).trimStart().split("\n")[0];

  /// Rows of the selected connection only (see entriesConnection)
  const shownEntries = $derived(
    entriesConnection === appStore.selectedConnection ? entries : [],
  );

  /// Engine of the selected connection (as written in the config), for databaseLabel
  const selectedEngine = $derived(
    appStore.connections.find((c) => c.name === appStore.selectedConnection)?.engine,
  );

  /// Insert the statement; the database is not switched, so say so when it ran on another one
  const insertEntry = (entry: QueryHistoryEntry) => {
    // insertSqlSnippet warns and returns false when there is no editor to insert into
    if (!appStore.insertSqlSnippet(entry.sql)) return;
    const current = appStore.activeSchema;
    if (ranOnOtherDatabase(entry.schema, current)) {
      toast.info(`This statement ran on ${entry.schema} (now ${current})`);
    }
  };
</script>

<div class="flex h-full w-full flex-col border-r border-zinc-700 bg-zinc-900">
  <div class="flex items-center gap-2 border-b border-zinc-700 px-3 py-2">
    <button
      class="text-xs font-semibold tracking-wide text-zinc-600 hover:text-zinc-300"
      title="Show query files"
      data-annotate="tab-files"
      onclick={onShowFiles}
    >
      FILES
    </button>
    <span class="text-xs font-semibold tracking-wide text-zinc-400">HISTORY</span>
    <!-- Engines with no table concept do not show TABLES (redis shows KEYS instead) -->
    {#if keysTab || (appStore.selectedCapabilities?.supports_tables ?? true)}
      <button
        class="text-xs font-semibold tracking-wide text-zinc-600 hover:text-zinc-300"
        title={keysTab ? "Show keys" : appStore.tablesPaneListsSchemas ? "Show schemas" : "Show tables"}
        data-annotate="tab-tables"
        onclick={onShowTables}
      >
        {keysTab ? "KEYS" : appStore.tablesPaneListsSchemas ? "SCHEMAS" : "TABLES"}
      </button>
    {/if}
    <button
      class="ml-auto rounded px-1.5 py-0.5 text-xs text-zinc-400 hover:bg-zinc-700 hover:text-zinc-200 disabled:opacity-40"
      title="Reload history"
      aria-label="Reload history"
      data-annotate="button-reload-history"
      disabled={!appStore.selectedConnection || loading}
      onclick={() => void load(appStore.selectedConnection, search.trim())}
    >
      <i class="bi bi-arrow-clockwise" aria-hidden="true"></i>
    </button>
  </div>
  <div class="border-b border-zinc-700 px-2 py-1.5">
    <input
      class="w-full rounded border border-zinc-600 bg-zinc-800 px-1.5 py-0.5 text-xs text-zinc-200 outline-none focus:border-blue-400"
      placeholder="Search history (db:name for a database)"
      title="Words match the SQL; db:name keeps statements run on a matching database (db:&quot;a b&quot; for spaces)"
      data-annotate="input-history-search"
      bind:value={search}
    />
  </div>
  <div class="min-h-0 flex-1 overflow-y-auto">
    {#if !appStore.selectedConnection}
      <p class="px-3 py-2 text-xs text-zinc-500">Select a connection</p>
    {:else if loadError && entriesConnection === appStore.selectedConnection}
      <p class="px-3 py-2 text-xs text-red-400">{loadError}</p>
    {:else if shownEntries.length === 0}
      <p class="px-3 py-2 text-xs text-zinc-500">
        {loading || entriesConnection !== appStore.selectedConnection
          ? "Loading..."
          : search.trim()
            ? "No matching history"
            : "No query history yet"}
      </p>
    {:else}
      {#each shownEntries as entry, index (index)}
        {@const otherDb = ranOnOtherDatabase(entry.schema, appStore.activeSchema)}
        <button
          class="block w-full border-b border-zinc-800 px-3 py-1.5 text-left hover:bg-zinc-800"
          title={entry.sql}
          data-annotate="button-history-entry-{index}"
          onclick={() => insertEntry(entry)}
        >
          <!-- Wraps in a narrow pane so the database label keeps room instead of shrinking to nothing -->
          <span class="flex flex-wrap items-center gap-x-1 text-[10px] text-zinc-500">
            <span
              class={entry.success ? "text-green-500" : "text-red-500"}
              title={entry.success ? "Succeeded" : "Failed"}
            >
              ●
            </span>
            <span class="shrink-0">{formatTime(entry.time)}</span>
            {#if entry.schema}
              <!-- A database other than the current one stands out (the statement is not re-run there) -->
              <span
                class="min-w-0 max-w-full truncate {otherDb ? 'rounded bg-amber-900/60 px-1 text-amber-300' : 'text-zinc-400'}"
                title={otherDb
                  ? `Ran on ${entry.schema} (now ${appStore.activeSchema})`
                  : `Ran on ${entry.schema}`}
                data-annotate="history-entry-db-{index}"
              >
                {databaseLabel(entry.schema, selectedEngine)}
              </span>
            {/if}
            <span class="ml-auto shrink-0">{formatElapsed(entry.elapsed_ms)}</span>
            <span class="shrink-0">
              {entry.row_count !== null ? `${entry.row_count} rows` : "error"}
            </span>
          </span>
          <span class="block truncate text-xs text-zinc-300">
            {firstLine(entry.sql)}
          </span>
        </button>
      {/each}
    {/if}
  </div>
</div>
