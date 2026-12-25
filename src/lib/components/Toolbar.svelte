<script lang="ts">
  import appStore from "$lib/stores/app.svelte";

  interface Props {
    onRunCurrent: () => void;
    onOpenSearch: () => void;
    onOpenSettings: () => void;
    /// Visibility state and toggle of the AI chat pane (right)
    chatOpen: boolean;
    onToggleChat: () => void;
    /// Visibility state and toggle of the process list pane (right, exclusive with the chat)
    processListOpen: boolean;
    onToggleProcessList: () => void;
    /// Visibility state and toggle of the help pane (rightmost)
    helpOpen: boolean;
    onToggleHelp: () => void;
  }

  let {
    onRunCurrent,
    onOpenSearch,
    onOpenSettings,
    chatOpen,
    onToggleChat,
    processListOpen,
    onToggleProcessList,
    helpOpen,
    onToggleHelp,
  }: Props = $props();

  const readonlyByConfig = $derived(appStore.selectedConnectionReadonly);
  const writable = $derived(appStore.writable && !readonlyByConfig);
  const reconnecting = $derived(
    appStore.selectedConnection !== null && appStore.isReconnecting(appStore.selectedConnection),
  );

  // While running, switch the Run button to a Cancel button,
  // which cancels the query of the running tab (one per connection)
  const cancelRunningQuery = () => {
    const running = appStore.selectedConnectionRunningTab;
    if (running) {
      void appStore.cancelQuery(running.id);
    }
  };
</script>

<div
  class="flex shrink-0 items-center gap-2 border-b border-zinc-700 bg-zinc-900 px-3 py-1.5"
>
  <span class="text-sm font-semibold text-zinc-200">Queryfolio</span>
  {#if appStore.selectedConnection}
    {@const color = appStore.connectionColorOf(appStore.selectedConnection)}
    <!-- A colored connection tints the name (25% of its color) and, while Writable is ON, frames it
         in the same color: "Writable on production" is meant to be hard to miss (CYBERNEURA-DEV-1207) -->
    <span
      class="rounded px-1.5 py-0.5 text-xs {color ? 'text-zinc-100' : 'text-zinc-500'}"
      style:background-color={color ? `color-mix(in srgb, ${color} 25%, transparent)` : undefined}
      style:box-shadow={color && appStore.writable ? `inset 0 0 0 1px ${color}` : undefined}
      data-annotate="toolbar-connection-name"
    >
      {appStore.selectedConnection}
      {#if appStore.selectedFile}
        / {appStore.selectedFile}
      {/if}
    </span>
  {/if}

  <span class="ml-auto flex items-center gap-2">
    <!-- Search (connections / query files). Also opens with Cmd+K -->
    <button
      class="flex items-center gap-1 rounded border border-zinc-600 px-2 py-1 text-xs text-zinc-400 hover:bg-zinc-800"
      title="Search connections and query files (Cmd+K)"
      aria-label="Search"
      data-annotate="button-open-search"
      onclick={onOpenSearch}
    >
      <i class="bi bi-search" aria-hidden="true"></i>
      <span class="text-zinc-500">⌘K</span>
    </button>
    <!--
      Writable switch, as two segments so that the current mode is the highlighted one. A single
      button labelled with the current mode reads as the action it performs.
      In Read-only (default), only side-effect-free statements such as SELECT/SHOW can be run
      (enforced by the backend). A connection with readonly: true in the config stays there:
      the lock and the disabled Writable segment tell it apart from the switch being off.
    -->
    <span
      class="inline-flex overflow-hidden rounded border text-xs {writable
        ? 'border-amber-500'
        : 'border-zinc-600'}"
      role="group"
      aria-label="Write mode"
      title={readonlyByConfig
        ? "This connection is read-only (readonly: true in config)"
        : undefined}
      data-annotate="toggle-writable"
    >
      <button
        class="flex items-center gap-1 px-2 py-1 transition-colors {writable
          ? 'text-zinc-400 hover:bg-zinc-800 hover:text-zinc-200'
          : 'bg-zinc-600 text-zinc-100'}"
        title={readonlyByConfig
          ? undefined
          : "Only SELECT/SHOW and other side-effect-free statements run"}
        aria-pressed={!writable}
        data-annotate="button-mode-readonly"
        onclick={() => appStore.setWritable(false)}
      >
        {#if readonlyByConfig}
          <i class="bi bi-lock-fill" aria-hidden="true"></i>
        {/if}
        Read-only
      </button>
      <button
        class="border-l px-2 py-1 transition-colors disabled:cursor-not-allowed disabled:text-zinc-600 {writable
          ? 'border-amber-500 bg-amber-600/30 text-amber-200'
          : 'border-zinc-600 text-zinc-400 enabled:hover:bg-zinc-800 enabled:hover:text-zinc-200'}"
        title={readonlyByConfig
          ? undefined
          : "Write statements (INSERT/UPDATE/DELETE etc.) are allowed too"}
        aria-pressed={writable}
        disabled={readonlyByConfig}
        data-annotate="button-mode-writable"
        onclick={() => appStore.setWritable(true)}
      >
        Writable
      </button>
    </span>
    {#if appStore.selectedConnectionRunningTab}
      <button
        class="rounded bg-red-800 px-3 py-1 text-xs text-white hover:bg-red-700"
        title="Cancel the running query"
        aria-label="Cancel the running query"
        data-annotate="button-cancel-query-toolbar"
        onclick={cancelRunningQuery}
      >
        <i class="bi bi-stop-fill" aria-hidden="true"></i> Cancel
      </button>
    {:else}
      <button
        class="rounded bg-green-700 px-3 py-1 text-xs text-white hover:bg-green-600 disabled:opacity-40"
        title={reconnecting
          ? "Wait for the reconnection to finish"
          : "Run the statement under the cursor (Cmd+Enter)"}
        data-annotate="button-run-query"
        disabled={!appStore.selectedConnection || reconnecting}
        onclick={onRunCurrent}
      >
        <i class="bi bi-play-fill" aria-hidden="true"></i> Run
      </button>
    {/if}
    <!-- Toggle the process list pane (right). Enabled while a query is running too: the list
         is fetched on another pooled connection -->
    <button
      class="flex items-center gap-1 rounded border px-2 py-1 text-xs transition-colors disabled:opacity-40 {processListOpen
        ? 'border-blue-500 bg-blue-600/20 text-blue-300 hover:bg-blue-600/30'
        : 'border-zinc-600 text-zinc-400 hover:bg-zinc-800'}"
      title="Toggle the process list pane (running server processes)"
      aria-label="Toggle the process list pane"
      aria-pressed={processListOpen}
      data-annotate="toggle-process-list-pane"
      disabled={!processListOpen &&
        appStore.selectedCapabilities?.supports_process_list !== true}
      onclick={onToggleProcessList}
    >
      <i class="bi bi-activity" aria-hidden="true"></i> Processes
    </button>
    <!-- Toggle the AI chat pane (right) -->
    <button
      class="flex items-center gap-1 rounded border px-2 py-1 text-xs transition-colors {chatOpen
        ? 'border-blue-500 bg-blue-600/20 text-blue-300 hover:bg-blue-600/30'
        : 'border-zinc-600 text-zinc-400 hover:bg-zinc-800'}"
      title="Toggle the AI chat pane"
      aria-label="Toggle the AI chat pane"
      aria-pressed={chatOpen}
      data-annotate="toggle-chat-pane"
      onclick={onToggleChat}
    >
      <i class="bi bi-chat-dots" aria-hidden="true"></i> Chat
    </button>
    <!-- Toggle the help pane (rightmost) -->
    <button
      class="flex items-center gap-1 rounded border px-2 py-1 text-xs transition-colors {helpOpen
        ? 'border-blue-500 bg-blue-600/20 text-blue-300 hover:bg-blue-600/30'
        : 'border-zinc-600 text-zinc-400 hover:bg-zinc-800'}"
      title="Toggle the help pane"
      aria-label="Toggle the help pane"
      aria-pressed={helpOpen}
      data-annotate="toggle-help-pane"
      onclick={onToggleHelp}
    >
      <i class="bi bi-question-lg" aria-hidden="true"></i>
    </button>
    <button
      class="rounded border border-zinc-600 px-2 py-1 text-xs text-zinc-300 hover:bg-zinc-800"
      title="Settings"
      aria-label="Settings"
      data-annotate="button-open-settings"
      onclick={onOpenSettings}
    >
      <i class="bi bi-gear" aria-hidden="true"></i>
    </button>
  </span>
</div>
