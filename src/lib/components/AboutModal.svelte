<script lang="ts">
  import { imeGuard } from "$lib/imeGuard";
  import { onMount } from "svelte";
  import { getAboutInfo, type AboutInfo } from "$lib/api";
  import { builtLine } from "$lib/built";

  interface Props {
    onClose: () => void;
  }

  let { onClose }: Props = $props();

  let info = $state<AboutInfo | null>(null);
  let loadError = $state<string | null>(null);

  // The second line: the build time in this machine's local time zone (CYBERNEURA-DEV-1461).
  // A failure here (Intl throwing) must not hide the version line
  const built = $derived.by(() => {
    if (info === null) {
      return "";
    }
    try {
      return builtLine(new Date(info.built_at * 1000), info.zone);
    } catch (e) {
      console.error("queryfolio: could not show the build time", e);
      return "";
    }
  });

  let closeButton = $state<HTMLButtonElement | null>(null);

  // Take the focus away from what is behind (the SQL editor would still run Cmd+Enter under the
  // overlay) and give it back on close
  onMount(() => {
    const previous = document.activeElement;
    closeButton?.focus();
    void (async () => {
      try {
        info = await getAboutInfo();
      } catch (e) {
        loadError = String(e);
      }
    })();
    return () => {
      if (previous instanceof HTMLElement && previous.isConnected) {
        previous.focus();
      }
    };
  });

  // Opened from the native menu, so it can overlap another modal. Escape closes only this one
  // (same handling as LicensesModal)
  const onWindowKeydown = (e: KeyboardEvent) => {
    // A capture listener on window: Escape that cancels a conversion in the editor reaches it
    if (e.key === "Escape" && !imeGuard.isImeKey(e)) {
      e.preventDefault();
      e.stopPropagation();
      onClose();
    }
  };
</script>

<svelte:window onkeydowncapture={onWindowKeydown} />

<!-- Show above other modals (max z-50: the cell edit preview in ResultsPane) -->
<div
  class="fixed inset-0 z-[60] flex items-center justify-center bg-black/60"
  role="presentation"
  data-annotate="backdrop-about-modal"
  data-modal
  onclick={(e) => {
    if (e.target === e.currentTarget) {
      onClose();
    }
  }}
>
  <div
    class="flex w-[320px] max-w-[90vw] flex-col items-center gap-3 rounded-lg border border-zinc-700 bg-zinc-900 p-6 shadow-xl"
  >
    {#if loadError}
      <pre class="whitespace-pre-wrap font-mono text-xs text-red-400">{loadError}</pre>
    {:else if info !== null}
      <h2 class="text-base font-semibold text-zinc-100" data-annotate="text-about-name">
        {info.name}
      </h2>
      <!-- The two lines stay together, with nothing between them -->
      <div class="flex select-text flex-col items-center text-xs text-zinc-300">
        <span data-annotate="text-about-version">Version {info.version}</span>
        {#if built !== ""}
          <span class="text-zinc-400" data-annotate="text-about-built">{built}</span>
        {/if}
      </div>
    {:else}
      <p class="text-xs text-zinc-500">Loading...</p>
    {/if}

    <button
      class="mt-2 rounded bg-blue-600 px-3 py-1 text-xs text-white hover:bg-blue-500"
      data-annotate="button-about-close"
      bind:this={closeButton}
      onclick={onClose}
    >
      Close
    </button>
  </div>
</div>
