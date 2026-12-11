<script lang="ts">
  import "../app.css";
  import { onMount } from "svelte";
  import { Toaster } from "svelte-sonner";
  import { isReloadShortcut } from "$lib/reloadGuard";
  import { isExternalFileDrag } from "$lib/fileDrag";
  import { imeGuard } from "$lib/imeGuard";

  let { children } = $props();

  /// Disable the reload shortcuts (CYBERNEURA-DEV-648).
  ///
  /// Attach to window in the capture phase. Unlike the bubble-phase
  /// `<svelte:window onkeydown>` (+page.svelte's in-app shortcuts), this always runs first
  /// even if an intermediate component calls stopPropagation, so it is not missed
  /// when a modal or CodeMirror has focus.
  onMount(() => {
    const suppressReload = (e: KeyboardEvent) => {
      if (isReloadShortcut(e)) {
        e.preventDefault();
      }
    };
    window.addEventListener("keydown", suppressReload, { capture: true });
    return () => {
      window.removeEventListener("keydown", suppressReload, { capture: true });
    };
  });

  /// Keys the IME is processing (the Enter that confirms a Japanese conversion) never reach the
  /// app's handlers: one place covers every text field, including ones added later. The capture
  /// listener on window runs before element handlers and the bubble-phase `<svelte:window>`
  /// handlers; keys for a CodeMirror editor pass on to it and stop at document afterwards.
  onMount(() => {
    const onCompositionEnd = (e: CompositionEvent) => imeGuard.compositionEnd(e);
    const blockKeydown = (e: KeyboardEvent) => imeGuard.blockKeydown(e);
    const stopAfterEditor = (e: KeyboardEvent) => imeGuard.stopKeydownAfterEditor(e);
    window.addEventListener("compositionend", onCompositionEnd, { capture: true });
    window.addEventListener("keydown", blockKeydown, { capture: true });
    document.addEventListener("keydown", stopAfterEditor);
    return () => {
      window.removeEventListener("compositionend", onCompositionEnd, { capture: true });
      window.removeEventListener("keydown", blockKeydown, { capture: true });
      document.removeEventListener("keydown", stopAfterEditor);
    };
  });

  /// Disable dropping of files brought in from the OS (CYBERNEURA-DEV-977).
  ///
  /// To make FILES -> CONNECTIONS drag & drop work, tauri.conf.json sets
  /// `dragDropEnabled: false` (if left true, Tauri's native handler steals the drop and
  /// HTML drop events do not fire on macOS).
  /// As a result, dropping an external file falls through to the WebView's default behavior
  /// (navigating to that file), so we stop it here. Stopping it in the capture phase also keeps
  /// it from reaching the path where CodeMirror inserts the file contents (as before, "nothing happens").
  onMount(() => {
    const blockExternalFileDrop = (e: DragEvent) => {
      if (!isExternalFileDrag(e.dataTransfer)) {
        return;
      }
      e.preventDefault();
      e.stopPropagation();
      if (e.dataTransfer) {
        e.dataTransfer.dropEffect = "none";
      }
    };
    for (const type of ["dragover", "drop"] as const) {
      window.addEventListener(type, blockExternalFileDrop, { capture: true });
    }
    return () => {
      for (const type of ["dragover", "drop"] as const) {
        window.removeEventListener(type, blockExternalFileDrop, {
          capture: true,
        });
      }
    };
  });
</script>

{@render children()}

<Toaster
  richColors
  theme="dark"
  duration={10000}
  toastOptions={{
    classes: {
      title: "text-base font-bold!",
      description: "text-base",
    },
  }}
/>
