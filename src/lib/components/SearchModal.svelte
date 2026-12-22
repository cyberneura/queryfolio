<script lang="ts">
  import appStore from "$lib/stores/app.svelte";
  import * as api from "$lib/api";
  import type { FileSearchHit, TableInfo } from "$lib/api";
  import { untrack } from "svelte";
  import {
    buildSearchItems,
    fileHitKey,
    matchConnections,
    matchLoadedTables,
    searchItemKey,
    type SearchItem,
  } from "$lib/searchItems";

  interface Props {
    onClose: () => void;
    /// Show the TABLES pane (the left pane tab is held by +page.svelte). Called when a
    /// table candidate is chosen, so the revealed table is visible
    onOpenTable?: () => void;
  }

  let { onClose, onOpenTable }: Props = $props();

  let query = $state("");
  let fileHits = $state<FileSearchHit[]>([]);
  /// The file search for the current query has not finished yet
  let searchingFiles = $state(false);
  /// Why the file search for the current query failed (null when it did not)
  let fileSearchError = $state<string | null>(null);
  /// The candidate selected with the keyboard (a flat index into items)
  let activeIndex = $state(0);
  let inputEl: HTMLInputElement | undefined = $state();
  /// Generation number of the async search. Used so an old response does not overwrite newer results
  let searchGeneration = 0;

  /// Connection filtering (see $lib/searchItems.ts)
  const connMatches = $derived(matchConnections(appStore.connections, query));

  /// Tables already loaded by the TABLES pane for the selected connection + database
  /// (CYBERNEURA-DEV-1208). Nothing is fetched for the search: a connection whose TABLES pane
  /// has not been opened simply has no table candidates
  const tableMatches = $derived<TableInfo[]>(
    matchLoadedTables(
      appStore.loadedTables,
      appStore.selectedConnection,
      appStore.activeSchema,
      query,
    ),
  );

  /// Flat candidate list for keyboard navigation (connections, then files, then tables).
  /// The display grouping and indices correspond to this order.
  const items = $derived<SearchItem[]>(
    buildSearchItems(connMatches, fileHits, tableMatches),
  );

  /// Run the file search debounced on query change. Every connection's folder is searched
  /// (the selected connection first), and hits are appended as the backend sends them: file
  /// name matches arrive quickly, content matches later, so connections and names are usable
  /// without waiting for the whole search.
  $effect(() => {
    const q = query.trim();
    // Only the order of the search depends on the selection; a change of selection while the
    // modal is open does not need a new search
    const first = untrack(() => appStore.selectedConnection);
    // A config reload can move a connection's folder: hits found under the old folders could
    // name a file that now resolves to another folder, so they are dropped while it runs and
    // searched again once the new list is in
    void appStore.connections;
    const reloading = appStore.reloadingConnections;
    const gen = ++searchGeneration;
    // Reset the selection to the top on every query change
    activeIndex = 0;
    // The moment the search term changes, clear the old file results. While waiting for
    // debounce + the search, this prevents showing or selecting (Enter/click) stale files that do
    // not match the current search term. Connection candidates are filtered synchronously, so they can stay.
    fileHits = [];
    fileSearchError = null;
    searchingFiles = !!q && !reloading;
    if (!q || reloading) {
      return;
    }
    let started = false;
    const timer = setTimeout(() => {
      started = true;
      const onMessage = (message: api.FileSearchMessage) => {
        if (gen !== searchGeneration) return;
        if (message.kind === "done") {
          searchingFiles = false;
          return;
        }
        // Files are inserted before the (synchronous) table candidates, so keep the
        // highlighted candidate by identity rather than by index: a table chosen with the
        // arrow keys must not turn into a file when more files arrive
        const current = items[activeIndex];
        fileHits = [...fileHits, ...message.hits];
        if (current) {
          const index = items.findIndex((item) => searchItemKey(item) === searchItemKey(current));
          if (index >= 0) activeIndex = index;
        }
      };
      api
        .searchAllQueryFiles(api.nextFileSearchId(), q, first, onMessage)
        .catch((e) => {
          // Keep what arrived (the modal stays open)
          if (gen !== searchGeneration) return;
          searchingFiles = false;
          fileSearchError = e instanceof Error ? e.message : String(e);
        });
    }, 150);
    return () => {
      clearTimeout(timer);
      // A new query or closing the modal: stop reading files for this one
      if (started) void api.cancelQueryFileSearch(api.nextFileSearchId()).catch(() => {});
    };
  });

  // Focus the input on mount
  $effect(() => {
    inputEl?.focus();
  });

  /// This modal was closed (Esc, backdrop) while a choice was still opening
  let closed = false;
  /// A choice is opening (a second Enter / click while it does is ignored)
  let opening = false;
  $effect(() => () => {
    closed = true;
  });

  const activate = async (item: SearchItem) => {
    if (opening) return;
    opening = true;
    if (item.kind === "connection") {
      await appStore.selectConnection(item.name);
    } else if (item.kind === "file") {
      if (appStore.reloadingConnections) {
        opening = false;
        return;
      }
      // Switches to the file's connection when it is not the selected one
      await appStore.openFileByTarget(item.hit.connection, item.hit.file_name);
    } else {
      // Insert the name into the editor of the selected connection and show the table in the
      // TABLES pane (expanded). Same connection as the loaded list by construction of tableMatches
      const connection = appStore.selectedConnection;
      appStore.insertSqlSnippet(item.table.qualified_name);
      if (connection) {
        appStore.revealTable(
          connection,
          appStore.activeSchema || null,
          item.table.qualified_name,
        );
        onOpenTable?.();
      }
    }
    // Opening another connection's file can take a while: if this modal was closed meanwhile and
    // the user opened it again, closing now would close that one
    if (!closed) onClose();
  };

  const onKeydown = (e: KeyboardEvent) => {
    if (e.key === "Escape") {
      e.preventDefault();
      onClose();
    } else if (e.key === "ArrowDown") {
      e.preventDefault();
      if (items.length) {
        activeIndex = (activeIndex + 1) % items.length;
      }
    } else if (e.key === "ArrowUp") {
      e.preventDefault();
      if (items.length) {
        activeIndex = (activeIndex - 1 + items.length) % items.length;
      }
    } else if (e.key === "Enter") {
      e.preventDefault();
      const item = items[activeIndex];
      if (item) {
        void activate(item);
      }
    }
  };
</script>

<div
  class="fixed inset-0 z-20 flex items-start justify-center bg-black/60 pt-[15vh]"
  role="presentation"
  data-annotate="backdrop-search-modal"
  data-modal
  onclick={(e) => {
    if (e.target === e.currentTarget) {
      onClose();
    }
  }}
>
  <div
    class="flex max-h-[60vh] w-[560px] flex-col overflow-hidden rounded-lg border border-zinc-700 bg-zinc-900 shadow-xl"
  >
    <div class="flex items-center gap-2 border-b border-zinc-700 px-3 py-2">
      <i class="bi bi-search text-zinc-500" aria-hidden="true"></i>
      <input
        bind:this={inputEl}
        bind:value={query}
        onkeydown={onKeydown}
        type="text"
        placeholder="Search connections, query files of every connection and loaded tables…"
        class="w-full bg-transparent text-sm text-zinc-100 placeholder:text-zinc-500 focus:outline-none"
        data-annotate="search-input"
        autocomplete="off"
        spellcheck="false"
      />
    </div>

    <div class="min-h-0 flex-1 overflow-y-auto py-1">
      {#if items.length === 0}
        <p class="px-3 py-4 text-center text-xs text-zinc-500">
          {#if !query.trim()}
            Type to search
          {:else if appStore.reloadingConnections}
            Reloading config…
          {:else if searchingFiles}
            <i class="bi bi-arrow-repeat inline-block animate-spin" aria-hidden="true"></i>
            Searching query files…
          {:else if fileSearchError}
            <span class="text-red-400" data-annotate="search-files-error">
              File search failed: {fileSearchError}
            </span>
          {:else}
            No matches
          {/if}
        </p>
      {:else}
        {#if connMatches.length > 0}
          <p
            class="px-3 pt-1 pb-0.5 text-[10px] font-semibold tracking-wide text-zinc-500 uppercase"
          >
            Connections
          </p>
          {#each connMatches as conn, i (conn.name)}
            <button
              class="flex w-full items-center gap-2 px-3 py-1.5 text-left text-xs {activeIndex ===
              i
                ? 'bg-zinc-700/60'
                : 'hover:bg-zinc-800'}"
              data-annotate="search-result-connection-{conn.name}"
              onmouseenter={() => (activeIndex = i)}
              onclick={() => activate({ kind: "connection", name: conn.name, description: conn.description })}
            >
              <i class="bi bi-hdd-network text-zinc-400" aria-hidden="true"></i>
              <span class="text-zinc-100">{conn.name}</span>
              {#if conn.description}
                <span class="truncate text-zinc-500">{conn.description}</span>
              {/if}
            </button>
          {/each}
        {/if}

        {#if fileHits.length > 0 || (searchingFiles && query.trim())}
          <p
            class="flex items-center gap-1.5 px-3 pt-1.5 pb-0.5 text-[10px] font-semibold tracking-wide text-zinc-500 uppercase"
          >
            Files
            {#if searchingFiles}
              <span
                class="flex items-center gap-1 font-normal tracking-normal normal-case"
                data-annotate="search-files-in-progress"
              >
                <i class="bi bi-arrow-repeat inline-block animate-spin" aria-hidden="true"></i>
                searching…
              </span>
            {/if}
          </p>
          {#each fileHits as hit, j (fileHitKey(hit))}
            {@const idx = connMatches.length + j}
            {@const color = appStore.connectionColorOf(hit.connection)}
            <button
              class="flex w-full flex-col gap-0.5 px-3 py-1.5 text-left text-xs {activeIndex ===
              idx
                ? 'bg-zinc-700/60'
                : 'hover:bg-zinc-800'}"
              data-annotate="search-result-file-{hit.connection}/{hit.file_name}"
              onmouseenter={() => (activeIndex = idx)}
              onclick={() => activate({ kind: "file", hit })}
            >
              <span class="flex min-w-0 items-center gap-2">
                <i class="bi bi-file-earmark-code text-zinc-400" aria-hidden="true"
                ></i>
                <span class="truncate text-zinc-100">{hit.file_name}</span>
                <span
                  class="ml-auto flex shrink-0 items-center gap-1 text-[11px] {hit.connection ===
                  appStore.selectedConnection
                    ? 'text-zinc-400'
                    : 'text-zinc-500'}"
                >
                  {#if color}
                    <span
                      class="inline-block size-2 rounded-full"
                      style:background-color={color}
                      aria-hidden="true"
                    ></span>
                  {/if}
                  {hit.connection}
                </span>
              </span>
              {#if hit.content_preview}
                <span class="truncate pl-5 font-mono text-[11px] text-zinc-500">
                  {hit.content_preview}
                </span>
              {/if}
            </button>
          {/each}
        {/if}

        {#if fileSearchError}
          <p class="px-3 py-1.5 text-xs text-red-400" data-annotate="search-files-error">
            File search failed: {fileSearchError}
          </p>
        {/if}

        {#if tableMatches.length > 0}
          <p
            class="px-3 pt-1.5 pb-0.5 text-[10px] font-semibold tracking-wide text-zinc-500 uppercase"
          >
            Tables{appStore.selectedConnection
              ? ` · ${appStore.selectedConnection}`
              : ""}{appStore.activeSchema ? ` · ${appStore.activeSchema}` : ""}
          </p>
          {#each tableMatches as table, k (table.qualified_name)}
            {@const idx = connMatches.length + fileHits.length + k}
            <button
              class="flex w-full items-center gap-2 px-3 py-1.5 text-left text-xs {activeIndex ===
              idx
                ? 'bg-zinc-700/60'
                : 'hover:bg-zinc-800'}"
              title="Insert the name into the editor and show it in TABLES"
              data-annotate="search-result-table-{table.qualified_name}"
              onmouseenter={() => (activeIndex = idx)}
              onclick={() => activate({ kind: "table", table })}
            >
              <i class="bi bi-table text-zinc-400" aria-hidden="true"></i>
              <span class="text-zinc-100">{table.qualified_name}</span>
              {#if table.kind !== "table"}
                <span
                  class="shrink-0 rounded bg-purple-500/15 px-1 text-[9px] uppercase tracking-wide text-purple-400"
                >
                  {table.kind}
                </span>
              {/if}
            </button>
          {/each}
        {/if}
      {/if}
    </div>

    <div
      class="flex items-center gap-3 border-t border-zinc-800 px-3 py-1 text-[10px] text-zinc-600"
    >
      <span><kbd>↑</kbd> <kbd>↓</kbd> navigate</span>
      <span><kbd>↵</kbd> open / insert</span>
      <span><kbd>esc</kbd> close</span>
    </div>
  </div>
</div>
