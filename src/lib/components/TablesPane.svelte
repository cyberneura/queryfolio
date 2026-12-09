<script lang="ts">
  import { tick } from "svelte";
  import * as api from "$lib/api";
  import type { ColumnInfo, DumpTable, TableInfo } from "$lib/api";
  import appStore from "$lib/stores/app.svelte";
  import { filterTerms, matchesFilter } from "$lib/paneFilter";
  import { snippetTableName } from "$lib/tableSnippet";
  import DumpModal from "./DumpModal.svelte";
  import PaneFilterInput from "./PaneFilterInput.svelte";

  interface Props {
    /// Switch to the FILES / HISTORY tab (tab state is held by +page.svelte)
    onShowFiles: () => void;
    onShowHistory: () => void;
  }

  let { onShowFiles, onShowHistory }: Props = $props();

  /// Debounce time that coalesces consecutive connection / schema changes
  const RELOAD_DEBOUNCE_MS = 150;
  /// Time to distinguish a single click (insert name) from a double click (insert SELECT).
  /// If shorter than the OS double-click interval (about 500ms by default on macOS),
  /// a double click would insert both the name and the SELECT,
  /// so use a value with some margin
  const CLICK_DELAY_MS = 500;

  /// Engine of the selected connection (as written in the config)
  const selectedEngine = (): string | undefined =>
    appStore.connections.find((c) => c.name === appStore.selectedConnection)?.engine;

  /// Column fetch state of expanded tables (key is qualified_name)
  interface ExpandedEntry {
    /// null until fetching completes (shows Loading)
    columns: ColumnInfo[] | null;
    error: string | null;
  }

  let tables = $state<TableInfo[]>([]);
  /// Connection and database the `tables` were loaded from. The list stays on screen while the
  /// next one loads, so a dump started from a row must use these, not the current selection
  let tablesConnection = $state<string | null>(null);
  let tablesDatabase = $state<string | null>(null);
  /// Database list shown instead of the tables while no database is chosen
  /// (appStore.tablesPaneListsSchemas)
  let schemaNames = $state<string[]>([]);
  /// Connection the schemaNames were fetched from. The list stays on screen while the next
  /// connection's list loads, and choosing from it then would apply the old connection's
  /// database name to the new connection, so only the current connection's list is shown
  let schemaNamesConnection = $state<string | null>(null);
  const currentSchemaNames = $derived(
    schemaNamesConnection === appStore.selectedConnection ? schemaNames : [],
  );
  /// Name of the schema being switched to from the list (disables the list meanwhile)
  let choosingSchema = $state<string | null>(null);
  let loading = $state(false);
  let loadError = $state<string | null>(null);
  let expanded = $state<Record<string, ExpandedEntry>>({});

  let clickTimer: ReturnType<typeof setTimeout> | null = null;

  /// The filter input under the header (opened by the magnifier button), same as the
  /// CONNECTIONS / FILES panes (CYBERNEURA-DEV-1208). It only hides rows: the expanded
  /// column lists are keyed by qualified_name and survive the filtering
  let filterOpen = $state(false);
  let filterQuery = $state("");
  const filterTermsOf = $derived(filterTerms(filterQuery));

  const closeFilter = () => {
    filterOpen = false;
    filterQuery = "";
  };

  // The filter belongs to one list: when the pane switches between SCHEMAS and TABLES (a database
  // was chosen, or the connection changed), a query typed for the other list would hide
  // everything ("shop" typed to find the database would then filter the tables), so drop it
  $effect(() => {
    void appStore.tablesPaneListsSchemas;
    void appStore.selectedConnection;
    closeFilter();
  });

  /// Tables matching the filter (TABLES mode): qualified name, bare name and schema
  const visibleTables = $derived(
    tables.filter((t) =>
      matchesFilter(filterTermsOf, [t.qualified_name, t.name, t.schema]),
    ),
  );
  /// Databases matching the filter (SCHEMAS mode)
  const visibleSchemaNames = $derived(
    currentSchemaNames.filter((s) => matchesFilter(filterTermsOf, [s])),
  );

  /// Enter in the filter = the click action on the first match: insert the table name
  /// (TABLES) or choose the database (SCHEMAS)
  const submitFilter = () => {
    if (appStore.tablesPaneListsSchemas) {
      const schema = visibleSchemaNames[0];
      if (schema !== undefined) {
        void chooseSchema(schema);
      }
      return;
    }
    const table = visibleTables[0];
    if (table) {
      appStore.insertSqlSnippet(snippetTableName(selectedEngine(), table));
    }
  };

  /// Right-click menu of a table / database row (only for engines that can dump or show a
  /// table definition)
  interface ContextMenu {
    x: number;
    y: number;
    connection: string;
    /// null = the active schema
    database: string | null;
    table: DumpTable | null;
    /// The table's name for `\d+`: always `schema.table` when the engine reports a schema;
    /// null for a database row
    definitionName: string | null;
  }
  let contextMenu = $state<ContextMenu | null>(null);
  /// Open dump dialog (the connection is fixed when it opens)
  let dumpTarget = $state<{
    connection: string;
    database: string | null;
    table: DumpTable | null;
  } | null>(null);

  const canDump = $derived(appStore.selectedCapabilities?.supports_dump === true);
  const canShowDefinition = $derived(
    appStore.selectedCapabilities?.supports_table_definition === true,
  );

  /// Right-click on a database row (SCHEMAS mode; only the current connection's list is shown)
  const openSchemaMenu = (event: MouseEvent, schema: string) => {
    const connection = appStore.selectedConnection;
    if (!canDump || !connection) {
      return;
    }
    event.preventDefault();
    contextMenu = {
      x: event.clientX,
      y: event.clientY,
      connection,
      database: schema,
      table: null,
      definitionName: null,
    };
  };

  /// Right-click on a table row. The row may still belong to the previous connection / database
  /// while the next list loads, so the dump targets where the list came from, and is not offered
  /// at all when that is no longer the selection
  const openTableMenu = (event: MouseEvent, table: TableInfo) => {
    if (!canDump && !canShowDefinition) {
      return;
    }
    event.preventDefault();
    if (
      !tablesConnection ||
      tablesConnection !== appStore.selectedConnection ||
      tablesDatabase !== (appStore.activeSchema || null)
    ) {
      return;
    }
    contextMenu = {
      x: event.clientX,
      y: event.clientY,
      connection: tablesConnection,
      database: tablesDatabase,
      table: { schema: table.schema, name: table.name },
      definitionName: definitionNameOf(table),
    };
  };

  /// The name "Show definition" asks for. Not `qualified_name`: that one is made for inserting
  /// into SQL and leaves the default schema out (`public` on PostgreSQL), so on a connection
  /// whose search_path puts another schema first, `users` would resolve to a different table
  /// than the `public.users` row that was clicked. The schema the row actually has is kept
  const definitionNameOf = (table: TableInfo): string =>
    table.schema ? `${table.schema}.${table.name}` : table.name;

  /// Whether a table name can be given to a meta command. Same shape as the backend's
  /// validate_relation_name (simple identifiers, at most `schema.table`): names with spaces,
  /// hyphens or quotes are rejected there, so "Show definition" is disabled for them
  /// (`\w` without the u flag is exactly the ASCII letters, digits and `_`; `[^\W\d]` is
  /// therefore an ASCII letter or `_`)
  const isMetaCommandName = (name: string): boolean =>
    /^[^\W\d][\w$]*(\.[^\W\d][\w$]*)?$/.test(name);

  /// "Show definition": run the meta command `\d+ <table>` like a statement typed in the editor
  /// (same guards, a normal result tab, an entry in the history). The editor is not touched.
  /// The menu was opened for the selected connection and database; if either changed while it
  /// was open, do nothing rather than show a table of the same name in another database
  const showDefinition = (menu: ContextMenu) => {
    contextMenu = null;
    if (
      !menu.definitionName ||
      !isMetaCommandName(menu.definitionName) ||
      menu.connection !== appStore.selectedConnection ||
      menu.database !== (appStore.activeSchema || null)
    ) {
      return;
    }
    void appStore.runQuery(`\\d+ ${menu.definitionName}`);
  };

  const openDump = (
    connection: string | null,
    database: string | null,
    table: DumpTable | null,
  ) => {
    contextMenu = null;
    if (connection) {
      dumpTarget = { connection, database, table };
    }
  };

  /// Generation number of the running load. Used so that only the result of the latest load
  /// is applied even if an old response resolves later, during consecutive connection /
  /// schema switches or repeated reloads
  let loadGeneration = 0;

  const toErrorMessage = (e: unknown): string =>
    typeof e === "string" ? e : String(e);

  /// listSchemas = true loads the database list (SCHEMAS) instead of the tables
  const load = async (
    connection: string | null,
    listSchemas: boolean,
    refresh = false,
  ) => {
    const generation = ++loadGeneration;
    // When the connection or schema changes, the expanded state loses meaning, so reset it
    expanded = {};
    if (!connection) {
      tables = [];
      schemaNames = [];
      loadError = null;
      // An in-flight load is now stale and will not clear the flag itself
      loading = false;
      return;
    }
    loading = true;
    const databaseAtLoad = appStore.activeSchema || null;
    try {
      if (listSchemas) {
        const result = await api.listSchemas(connection);
        // If a newer load has started, discard the old response
        if (generation !== loadGeneration) {
          return;
        }
        schemaNames = result;
        schemaNamesConnection = connection;
        tables = [];
      } else {
        const result = await api.listTables(connection, refresh);
        if (generation !== loadGeneration) {
          return;
        }
        tables = result;
        tablesConnection = connection;
        tablesDatabase = databaseAtLoad;
        schemaNames = [];
        // Let the Cmd+K search offer these tables (only this connection + database; the
        // search itself never calls list_tables)
        appStore.setLoadedTables({
          connection,
          database: databaseAtLoad,
          tables: result,
        });
      }
      loadError = null;
      // Opening the schema browser = a moment to use the connection. The tunnel is already
      // open from listTables, so also load the schema list and completion map now
      // (not fetched at connection selection time, since we do not connect on selection alone).
      void appStore.ensureConnectionResources(connection);
    } catch (e) {
      if (generation !== loadGeneration) {
        return;
      }
      loadError = toErrorMessage(e);
      tables = [];
      schemaNames = [];
      appStore.setLoadedTables(null);
    } finally {
      if (generation === loadGeneration) {
        loading = false;
      }
    }
  };

  /// Reload button: discards the cache and re-fetches the table list, and also
  /// updates the schema map for SQL completion (the refresh of list_tables also discards
  /// the backend column cache, so the re-fetch reflects it)
  const reload = async () => {
    await load(
      appStore.selectedConnection,
      appStore.tablesPaneListsSchemas,
      true,
    );
    void appStore.loadSchemaMap();
  };

  // Reload when the connection or active schema changes (also runs on first mount).
  // The tree update after a schema switch (changeActiveSchema) is also done via this subscription,
  // and so is the move from SCHEMAS to TABLES once a database is chosen.
  // activeSchema changes several times right after a connection is selected, so debounce.
  $effect(() => {
    const connection = appStore.selectedConnection;
    const listSchemas = appStore.tablesPaneListsSchemas;
    void appStore.activeSchema;
    const timer = setTimeout(() => {
      void load(connection, listSchemas);
    }, RELOAD_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  });

  /// Choosing a database in SCHEMAS mode makes it the active schema (same as the toolbar's
  /// schema selector). The pane then follows activeSchema and shows its tables
  const chooseSchema = async (schema: string) => {
    if (
      choosingSchema ||
      schemaNamesConnection !== appStore.selectedConnection
    ) {
      return;
    }
    choosingSchema = schema;
    try {
      await appStore.changeActiveSchema(schema);
    } finally {
      choosingSchema = null;
    }
  };

  /// Lazy loading of tree expansion: fetch columns for the first time when expanded
  const toggleExpand = async (table: TableInfo) => {
    const key = table.qualified_name;
    const connection = appStore.selectedConnection;
    if (expanded[key]) {
      delete expanded[key];
      return;
    }
    if (!connection) {
      return;
    }
    expanded[key] = { columns: null, error: null };
    try {
      const columns = await api.listColumns(connection, key);
      // Do not apply if it was collapsed or the connection changed while fetching
      if (expanded[key] && appStore.selectedConnection === connection) {
        expanded[key] = { columns, error: null };
      }
    } catch (e) {
      if (expanded[key] && appStore.selectedConnection === connection) {
        expanded[key] = { columns: null, error: toErrorMessage(e) };
      }
    }
  };

  /// A table chosen in the Cmd+K search: expand it and scroll it into view. The request is
  /// consumed in the store once handled, so re-mounting the pane does not repeat it. The list
  /// may still be loading when the request arrives (the pane is mounted by the search), so
  /// this re-runs as `tables` / `loading` change until the list of the same connection and
  /// database is on screen
  $effect(() => {
    const request = appStore.tableRevealRequest;
    if (!request) {
      return;
    }
    if (
      loading ||
      tablesConnection !== request.connection ||
      tablesDatabase !== request.database ||
      appStore.selectedConnection !== request.connection
    ) {
      return;
    }
    const table = tables.find((t) => t.qualified_name === request.qualifiedName);
    if (!table) {
      // Not in the list (the list is unfiltered, so the filter cannot hide it). Drop the request
      appStore.consumeTableReveal(request.seq);
      return;
    }
    appStore.consumeTableReveal(request.seq);
    // The filter would hide the revealed row, so clear it
    closeFilter();
    if (!expanded[table.qualified_name]) {
      void toggleExpand(table);
    }
    void tick().then(() => {
      document
        .querySelector<HTMLElement>(
          `[data-annotate="button-table-${CSS.escape(table.qualified_name)}"]`,
        )
        ?.scrollIntoView({ block: "center" });
    });
  });

  /// Single click: insert the table name into the editor.
  /// Wait a little before committing to distinguish it from a double click.
  const onTableClick = (table: TableInfo, event: MouseEvent) => {
    // Do not re-arm the timer on the 2nd click of a double click (detail > 1)
    // (the dblclick handler right after cancels the 1st click's timer and handles it)
    if (event.detail > 1) {
      return;
    }
    if (clickTimer) {
      clearTimeout(clickTimer);
    }
    clickTimer = setTimeout(() => {
      clickTimer = null;
      appStore.insertSqlSnippet(snippetTableName(selectedEngine(), table));
    }, CLICK_DELAY_MS);
  };

  /// Double click: insert a query snippet into the editor (does not run it).
  /// The snippet matches the editor language / engine (a search request block for es,
  /// PartiQL without a LIMIT clause for dynamodb, TOP for mssql, and a SELECT statement
  /// with LIMIT otherwise)
  const onTableDblClick = (table: TableInfo) => {
    if (clickTimer) {
      clearTimeout(clickTimer);
      clickTimer = null;
    }
    if (appStore.selectedCapabilities?.editor_language === "es") {
      appStore.insertSqlSnippet(
        `GET /${table.qualified_name}/_search\n` +
          `{\n  "query": { "match_all": {} },\n  "size": 100\n}`,
      );
      return;
    }
    const engine = selectedEngine()?.toLowerCase();
    // Case-insensitive, same as the backend's parse_engine
    if (engine === "dynamodb") {
      // PartiQL has no LIMIT clause (the row count is limited by the backend's max_rows).
      // Table names may contain hyphens etc., so wrap them in double quotes
      appStore.insertSqlSnippet(`SELECT * FROM "${table.qualified_name}";`);
      return;
    }
    if (engine === "mssql" || engine === "sqlserver") {
      // T-SQL has no LIMIT clause (use TOP). The backend (qualified_name in engines/mssql.rs)
      // returns names containing spaces or dots wrapped in square brackets,
      // so they can be embedded as is
      appStore.insertSqlSnippet(`SELECT TOP 100 * FROM ${table.qualified_name};`);
      return;
    }
    appStore.insertSqlSnippet(
      `SELECT * FROM ${snippetTableName(engine, table)} LIMIT 100;`,
    );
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
    <button
      class="text-xs font-semibold tracking-wide text-zinc-600 hover:text-zinc-300"
      title="Show query history"
      data-annotate="tab-history"
      onclick={onShowHistory}
    >
      HISTORY
    </button>
    <span class="text-xs font-semibold tracking-wide text-zinc-400">
      {appStore.tablesPaneListsSchemas ? "SCHEMAS" : "TABLES"}
    </span>
    <button
      class="ml-auto rounded px-1.5 py-0.5 text-xs hover:bg-zinc-700 hover:text-zinc-200 disabled:opacity-40 {filterOpen
        ? 'bg-zinc-700 text-zinc-200'
        : 'text-zinc-400'}"
      title={appStore.tablesPaneListsSchemas ? "Filter schemas" : "Filter tables"}
      aria-label={appStore.tablesPaneListsSchemas
        ? "Filter schemas"
        : "Filter tables"}
      aria-pressed={filterOpen}
      data-annotate="button-filter-tables"
      disabled={!appStore.selectedConnection}
      onclick={() => (filterOpen ? closeFilter() : (filterOpen = true))}
    >
      <i class="bi bi-search" aria-hidden="true"></i>
    </button>
    {#if canDump && !appStore.tablesPaneListsSchemas}
      <button
        class="rounded px-1.5 py-0.5 text-xs text-zinc-400 hover:bg-zinc-700 hover:text-zinc-200 disabled:opacity-40"
        title="Dump this database (right-click a table to dump only that table)"
        aria-label="Dump database"
        data-annotate="button-dump-database"
        disabled={!appStore.selectedConnection}
        onclick={() => openDump(appStore.selectedConnection, null, null)}
      >
        <i class="bi bi-download" aria-hidden="true"></i>
      </button>
    {/if}
    <button
      class="rounded px-1.5 py-0.5 text-xs text-zinc-400 hover:bg-zinc-700 hover:text-zinc-200 disabled:opacity-40"
      title={appStore.tablesPaneListsSchemas ? "Reload schemas" : "Reload tables"}
      aria-label={appStore.tablesPaneListsSchemas
        ? "Reload schemas"
        : "Reload tables"}
      data-annotate="button-reload-tables"
      disabled={!appStore.selectedConnection || loading}
      onclick={() => void reload()}
    >
      <i class="bi bi-arrow-clockwise" aria-hidden="true"></i>
    </button>
  </div>
  {#if filterOpen}
    <PaneFilterInput
      bind:value={filterQuery}
      placeholder={appStore.tablesPaneListsSchemas
        ? "Filter schemas"
        : "Filter tables"}
      annotate="input-filter-tables"
      onClose={closeFilter}
      onSubmit={submitFilter}
    />
  {/if}
  <div class="min-h-0 flex-1 overflow-y-auto">
    {#if !appStore.selectedConnection}
      <p class="px-3 py-2 text-xs text-zinc-500">Select a connection</p>
    {:else if loadError}
      <p class="px-3 py-2 text-xs text-red-400">{loadError}</p>
    {:else if appStore.tablesPaneListsSchemas}
      {#if currentSchemaNames.length === 0}
        <p class="px-3 py-2 text-xs text-zinc-500">
          {loading ? "Loading..." : "No schemas found"}
        </p>
      {:else}
        <p class="px-3 pb-1 pt-2 text-[10px] text-zinc-500">
          No database is set for this connection. Choose one to show its tables.
        </p>
        {#if visibleSchemaNames.length === 0}
          <p class="px-3 py-2 text-xs text-zinc-500">No matching schemas</p>
        {/if}
        {#each visibleSchemaNames as schema (schema)}
          <button
            class="flex w-full min-w-0 items-center gap-1.5 px-3 py-1 text-left text-sm text-zinc-200 hover:bg-zinc-800 disabled:opacity-40"
            title="Use this schema and show its tables"
            data-annotate="button-schema-{schema}"
            disabled={choosingSchema !== null}
            onclick={() => void chooseSchema(schema)}
            oncontextmenu={(e) => openSchemaMenu(e, schema)}
          >
            <i class="bi bi-database shrink-0 text-xs text-zinc-500" aria-hidden="true"
            ></i>
            <span class="truncate">{schema}</span>
          </button>
        {/each}
      {/if}
    {:else if tables.length === 0}
      <p class="px-3 py-2 text-xs text-zinc-500">
        {loading ? "Loading..." : "No tables found"}
      </p>
    {:else}
      {#if visibleTables.length === 0}
        <p class="px-3 py-2 text-xs text-zinc-500">No matching tables</p>
      {/if}
      {#each visibleTables as table (table.qualified_name)}
        <div
          class="group flex items-center hover:bg-zinc-800"
          role="presentation"
          oncontextmenu={(e) => openTableMenu(e, table)}
        >
          <button
            class="shrink-0 px-1.5 py-1 text-[10px] text-zinc-500 hover:text-zinc-200"
            title={expanded[table.qualified_name]
              ? "Collapse columns"
              : "Expand columns"}
            aria-label={expanded[table.qualified_name]
              ? "Collapse columns"
              : "Expand columns"}
            data-annotate="button-toggle-table-{table.qualified_name}"
            onclick={() => void toggleExpand(table)}
          >
            <i
              class="bi {expanded[table.qualified_name]
                ? 'bi-chevron-down'
                : 'bi-chevron-right'}"
              aria-hidden="true"
            ></i>
          </button>
          <button
            class="flex min-w-0 flex-1 items-center gap-1 py-1 pr-2 text-left text-sm text-zinc-200"
            title="Click: insert the name / Double-click: insert a query snippet"
            data-annotate="button-table-{table.qualified_name}"
            onclick={(e) => onTableClick(table, e)}
            ondblclick={() => onTableDblClick(table)}
          >
            <span class="truncate">{table.qualified_name}</span>
            {#if table.kind !== "table"}
              <span
                class="shrink-0 rounded bg-purple-500/15 px-1 text-[9px] uppercase tracking-wide text-purple-400"
              >
                {table.kind}
              </span>
            {/if}
          </button>
        </div>
        {#if expanded[table.qualified_name]}
          {@const entry = expanded[table.qualified_name]}
          {#if entry.error}
            <p class="py-0.5 pl-6 pr-2 text-xs text-red-400">{entry.error}</p>
          {:else if !entry.columns}
            <p class="py-0.5 pl-6 pr-2 text-xs text-zinc-500">Loading...</p>
          {:else}
            {#each entry.columns as column (column.name)}
              <div
                class="flex items-baseline gap-1 py-0.5 pl-6 pr-2 text-xs"
                data-annotate="row-column-{table.qualified_name}-{column.name}"
              >
                <span class="truncate text-zinc-300">{column.name}</span>
                <span class="ml-auto shrink-0 text-[10px] text-zinc-500">
                  {column.data_type}{column.nullable ? "" : " NOT NULL"}
                </span>
              </div>
            {/each}
          {/if}
        {/if}
      {/each}
    {/if}
  </div>
</div>

<svelte:window
  onkeydown={(e) => {
    if (contextMenu && e.key === "Escape") {
      contextMenu = null;
    }
  }}
/>

{#if contextMenu}
  {@const menu = contextMenu}
  <!-- Full-screen layer: any click or right-click outside the menu closes it -->
  <div
    class="fixed inset-0 z-20"
    role="presentation"
    onclick={() => (contextMenu = null)}
    oncontextmenu={(e) => {
      e.preventDefault();
      contextMenu = null;
    }}
  >
    <div
      class="fixed min-w-44 rounded border border-zinc-700 bg-zinc-800 py-1 text-xs text-zinc-200 shadow-xl"
      style="left: {Math.min(menu.x, window.innerWidth - 300)}px; top: {Math.min(menu.y, window.innerHeight - 96)}px"
      role="menu"
    >
      {#if menu.table && canShowDefinition}
        {@const supportedName = isMetaCommandName(menu.definitionName ?? "")}
        <button
          class="flex w-full items-center gap-2 px-3 py-1 text-left hover:bg-zinc-700 disabled:cursor-default disabled:opacity-40 disabled:hover:bg-transparent"
          role="menuitem"
          title={supportedName
            ? `Indexes, foreign keys and the CREATE statement (runs \\d+ ${menu.definitionName})`
            : "Not available for this table: \\d+ only takes simple names (letters, digits, _ and $)"}
          disabled={!supportedName}
          data-annotate="menu-show-definition"
          onclick={(e) => {
            e.stopPropagation();
            showDefinition(menu);
          }}
        >
          <i class="bi bi-diagram-3" aria-hidden="true"></i>
          Show definition of "{menu.table.name}"
        </button>
      {/if}
      {#if menu.table && canDump}
        <button
          class="flex w-full items-center gap-2 px-3 py-1 text-left hover:bg-zinc-700"
          role="menuitem"
          data-annotate="menu-dump-table"
          onclick={(e) => {
            e.stopPropagation();
            openDump(menu.connection, menu.database, menu.table);
          }}
        >
          <i class="bi bi-download" aria-hidden="true"></i>
          Dump table "{menu.table.name}"...
        </button>
      {/if}
      {#if canDump}
        <button
          class="flex w-full items-center gap-2 px-3 py-1 text-left hover:bg-zinc-700"
          role="menuitem"
          data-annotate="menu-dump-database"
          onclick={(e) => {
            e.stopPropagation();
            openDump(menu.connection, menu.database, null);
          }}
        >
          <i class="bi bi-database-down" aria-hidden="true"></i>
          Dump database{menu.database
            ? ` "${menu.database}"`
            : appStore.activeSchema
              ? ` "${appStore.activeSchema}"`
              : ""}...
        </button>
      {/if}
    </div>
  </div>
{/if}

{#if dumpTarget}
  <DumpModal
    connection={dumpTarget.connection}
    database={dumpTarget.database}
    table={dumpTarget.table}
    onClose={() => (dumpTarget = null)}
  />
{/if}
