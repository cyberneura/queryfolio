<script lang="ts">
  /// KEYS pane of a Redis connection, shown in the TABLES slot (CYBERNEURA-DEV-1587).
  /// Reads keys with SCAN (never KEYS) one page at a time, shows each key's type and TTL, and
  /// inserts a read command for the key into the editor on click (does not run it). Only
  /// SCAN / TYPE / TTL are sent, so it works with Writable off.
  import * as api from "$lib/api";
  import type { RedisKeyInfo } from "$lib/api";
  import appStore from "$lib/stores/app.svelte";
  import { formatTtl, mergeKeyPage, readCommandFor, scanPattern } from "$lib/redisKeys";

  interface Props {
    /// Switch to the FILES / HISTORY tab (tab state is held by +page.svelte)
    onShowFiles: () => void;
    onShowHistory: () => void;
  }

  let { onShowFiles, onShowHistory }: Props = $props();

  /// Debounce time that coalesces consecutive connection / database changes
  const RELOAD_DEBOUNCE_MS = 150;

  /// What is typed in the pattern box; applied with Enter (each SCAN walks the keyspace, so
  /// it is not re-run on every keystroke)
  let patternInput = $state("*");
  /// The pattern the shown keys were read with
  let pattern = $state("*");

  let keys = $state<RedisKeyInfo[]>([]);
  /// Where the next page starts; "0" = everything has been read
  let cursor = $state("0");
  /// Connection and database the keys were read from. The list is only shown while both are
  /// still the selection: a command inserted from a row of another database would read the
  /// current one, where the key may not exist or be something else
  let keysConnection = $state<string | null>(null);
  let keysDatabase = $state<string | null>(null);
  /// The pattern the keys and the cursor belong to: a cursor only means something for the
  /// pattern it was read with
  let keysPattern = $state<string | null>(null);
  let loading = $state(false);
  let loadError = $state<string | null>(null);

  const currentDatabase = () => appStore.activeSchema || null;
  /// Whether the keys on hand belong to the selected connection and database
  const listCurrent = $derived(
    keysConnection !== null &&
      keysConnection === appStore.selectedConnection &&
      keysDatabase === (appStore.activeSchema || null) &&
      keysPattern === pattern,
  );
  const shownKeys = $derived(listCurrent ? keys : []);
  const hasMore = $derived(listCurrent && cursor !== "0");

  /// Generation of the running load: only the latest one's result is applied (a slow page of
  /// the previous connection / database / pattern must not land in the new list)
  let loadGeneration = 0;

  const toErrorMessage = (e: unknown): string => (typeof e === "string" ? e : String(e));

  /// more = false starts over from cursor 0 (new connection / database / pattern, reload);
  /// more = true reads the next page and adds it
  const load = async (connection: string | null, more: boolean) => {
    const generation = ++loadGeneration;
    if (!connection) {
      keys = [];
      cursor = "0";
      keysConnection = null;
      loadError = null;
      loading = false;
      return;
    }
    const database = currentDatabase();
    // Load more continues the list on hand; it is only offered while that list is current
    // (listCurrent), so its cursor belongs to this connection, database and pattern
    if (more && !listCurrent) {
      return;
    }
    const from = more ? cursor : "0";
    const usedPattern = pattern;
    loading = true;
    try {
      const page = await api.scanRedisKeys(connection, from, usedPattern);
      if (generation !== loadGeneration) {
        return;
      }
      keys = more ? mergeKeyPage(keys, page.keys) : mergeKeyPage([], page.keys);
      cursor = page.cursor;
      keysConnection = connection;
      keysDatabase = database;
      keysPattern = usedPattern;
      loadError = null;
      // Same as the TABLES pane: opening it is a moment to use the connection
      void appStore.ensureConnectionResources(connection);
    } catch (e) {
      if (generation !== loadGeneration) {
        return;
      }
      loadError = toErrorMessage(e);
      if (!more) {
        keys = [];
        cursor = "0";
        keysConnection = null;
      }
    } finally {
      if (generation === loadGeneration) {
        loading = false;
      }
    }
  };

  // Start over when the connection, the database (SELECT via the toolbar) or the pattern
  // changes (also runs on first mount)
  $effect(() => {
    const connection = appStore.selectedConnection;
    void appStore.activeSchema;
    void pattern;
    const timer = setTimeout(() => {
      void load(connection, false);
    }, RELOAD_DEBOUNCE_MS);
    return () => clearTimeout(timer);
  });

  const applyPattern = () => {
    const next = scanPattern(patternInput);
    patternInput = next;
    if (next === pattern) {
      // Same pattern: Enter reads it again
      void load(appStore.selectedConnection, false);
    } else {
      pattern = next;
    }
  };

  const insertKey = (k: RedisKeyInfo) => {
    appStore.insertSqlSnippet(readCommandFor(k.type, k.arg));
  };

  /// Badge colour per type (module types get the neutral one)
  const typeClass = (type: string): string => {
    switch (type) {
      case "string":
        return "bg-sky-900/60 text-sky-300";
      case "hash":
        return "bg-violet-900/60 text-violet-300";
      case "list":
        return "bg-emerald-900/60 text-emerald-300";
      case "set":
        return "bg-amber-900/60 text-amber-300";
      case "zset":
        return "bg-orange-900/60 text-orange-300";
      case "stream":
        return "bg-pink-900/60 text-pink-300";
      default:
        return "bg-zinc-700 text-zinc-300";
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
    <button
      class="text-xs font-semibold tracking-wide text-zinc-600 hover:text-zinc-300"
      title="Show query history"
      data-annotate="tab-history"
      onclick={onShowHistory}
    >
      HISTORY
    </button>
    <span class="text-xs font-semibold tracking-wide text-zinc-400">KEYS</span>
    <button
      class="ml-auto rounded px-1.5 py-0.5 text-xs text-zinc-400 hover:bg-zinc-700 hover:text-zinc-200 disabled:opacity-40"
      title="Reload keys"
      aria-label="Reload keys"
      data-annotate="button-reload-keys"
      disabled={!appStore.selectedConnection || loading}
      onclick={() => void load(appStore.selectedConnection, false)}
    >
      <i class="bi bi-arrow-clockwise" aria-hidden="true"></i>
    </button>
  </div>
  <div class="border-b border-zinc-700 px-2 py-1.5">
    <div class="relative">
      <i
        class="bi bi-key pointer-events-none absolute left-1.5 top-1/2 -translate-y-1/2 text-[10px] text-zinc-500"
        aria-hidden="true"
      ></i>
      <input
        bind:value={patternInput}
        class="w-full rounded border border-zinc-600 bg-zinc-800 py-0.5 pl-5 pr-1.5 font-mono text-xs text-zinc-200 outline-none placeholder:text-zinc-500 focus:border-blue-400"
        type="text"
        spellcheck="false"
        autocomplete="off"
        aria-label="Key pattern"
        title="SCAN MATCH pattern (* any, ? one character, [abc] a set). Enter to apply"
        placeholder="Key pattern, e.g. user:*"
        data-annotate="input-key-pattern"
        disabled={!appStore.selectedConnection}
        onkeydown={(e) => {
          // WebKit can deliver the Enter that commits an IME composition after compositionend,
          // with isComposing already false; keyCode 229 still marks it as an IME key
          if (e.isComposing || e.keyCode === 229) {
            return;
          }
          if (e.key === "Enter") {
            e.preventDefault();
            applyPattern();
          } else if (e.key === "Escape" && patternInput !== pattern) {
            e.preventDefault();
            patternInput = pattern;
          }
        }}
      />
    </div>
  </div>
  <div class="min-h-0 flex-1 overflow-y-auto">
    {#if !appStore.selectedConnection}
      <p class="px-3 py-2 text-xs text-zinc-500">Select a connection</p>
    {:else if loadError && (!listCurrent || shownKeys.length === 0)}
      <p class="px-3 py-2 text-xs text-red-400">{loadError}</p>
    {:else if shownKeys.length === 0}
      <p class="px-3 py-2 text-xs text-zinc-500">
        {#if loading || !listCurrent}
          Loading...
        {:else if cursor !== "0"}
          No matching keys in this part of the database yet.
        {:else}
          No matching keys
        {/if}
      </p>
    {:else}
      {#each shownKeys as k (k.arg)}
        <button
          class="flex w-full min-w-0 items-center gap-1.5 px-3 py-1 text-left text-sm text-zinc-200 hover:bg-zinc-800"
          title="Insert {readCommandFor(k.type, k.arg)}"
          data-annotate="button-key-{k.arg}"
          onclick={() => insertKey(k)}
        >
          <span
            class="shrink-0 rounded px-1 font-mono text-[10px] leading-4 {typeClass(k.type)}"
            >{k.type}</span
          >
          <span class="min-w-0 flex-1 truncate font-mono text-xs">{k.key}</span>
          {#if k.ttl !== null}
            <span
              class="shrink-0 text-[10px] text-zinc-500"
              title="Expires in {k.ttl} s">{formatTtl(k.ttl)}</span
            >
          {/if}
        </button>
      {/each}
      {#if loadError}
        <p class="px-3 py-2 text-xs text-red-400">{loadError}</p>
      {/if}
    {/if}
    {#if hasMore}
      <button
        class="m-2 rounded border border-zinc-700 px-2 py-0.5 text-xs text-zinc-300 hover:bg-zinc-800 disabled:opacity-40"
        data-annotate="button-keys-load-more"
        disabled={loading}
        onclick={() => void load(appStore.selectedConnection, true)}
      >
        {loading ? "Loading..." : "Load more"}
      </button>
    {/if}
  </div>
</div>
