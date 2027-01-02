<script lang="ts">
  import { writeText } from "@tauri-apps/plugin-clipboard-manager";
  import CellTextEditor from "./CellTextEditor.svelte";
  import { prettyCellJson } from "$lib/cellPreview";
  import { imeGuard } from "$lib/imeGuard";

  interface Props {
    value: unknown;
    column: string;
    rowIndex: number;
    editable?: boolean;
    editing?: boolean;
    editValue?: string;
    busy?: boolean;
    onedit?: () => void;
    onchange?: (value: string) => void;
    onstage?: () => void;
    oncancel?: () => void;
    onpreview?: () => void;
    onsave?: () => void;
    onclose: () => void;
  }
  let { value, column, rowIndex, editable = false, editing = false, editValue = "", busy = false,
    onedit, onchange, onstage, oncancel, onpreview, onsave, onclose }: Props = $props();
  let copiedKind = $state<"raw" | "pretty" | null>(null);
  let showPretty = $state(false);
  let panel: HTMLDivElement;
  const rawText = $derived(value == null ? "NULL" : typeof value === "object" ? JSON.stringify(value) : String(value));
  const prettyText = $derived(prettyCellJson(rawText));
  const copy = async (kind: "raw" | "pretty") => {
    await writeText(kind === "pretty" ? (prettyText ?? rawText) : (editing ? editValue : rawText));
    copiedKind = kind;
    setTimeout(() => { copiedKind = null; }, 1500);
  };
  const onWindowKeydown = (event: KeyboardEvent) => {
    if (event.defaultPrevented || imeGuard.isImeKey(event) ||
      (editing && (!(event.target instanceof Node) || !panel.contains(event.target))) ||
      (event.target instanceof Element && event.target.closest(".cm-editor"))) return;
    if (event.key === "Escape") {
      if (editing) oncancel?.();
      else onclose();
    }
  };
</script>

<svelte:window onkeydown={onWindowKeydown} />

<div class="flex w-96 shrink-0 flex-col border-l border-zinc-700 bg-zinc-900" data-annotate="panel-cell-inspector" bind:this={panel}>
  <div class="flex shrink-0 items-center gap-2 border-b border-zinc-700 px-3 py-1.5 text-xs text-zinc-400">
    <span class="min-w-0 truncate font-mono font-semibold text-zinc-300" title={column} data-annotate="text-cell-inspector-column">{column}</span>
    <span class="shrink-0 text-zinc-500">Row {rowIndex + 1}</span>
    {#if prettyText !== null}<span class="rounded bg-zinc-700 px-1 text-[10px]">JSON</span>{/if}
    <button class="ml-auto shrink-0 rounded px-1 text-zinc-500 hover:bg-zinc-700 hover:text-zinc-200" title="Close the cell inspector (Esc)" aria-label="Close the cell inspector (Esc)" data-annotate="button-cell-inspector-close" onclick={onclose}><i class="bi bi-x" aria-hidden="true"></i></button>
  </div>
  <div class="flex shrink-0 flex-wrap items-center gap-1 border-b border-zinc-700 px-3 py-1 text-xs text-zinc-400">
    <button class="rounded border border-zinc-700 px-1.5 py-0.5 hover:bg-zinc-700 hover:text-zinc-200" title="Copy the raw cell value" data-annotate="button-cell-inspector-copy-raw" onclick={() => copy("raw")}>{copiedKind === "raw" ? "Copied!" : "Copy raw"}</button>
    {#if editable && !editing}
      <button class="rounded border border-amber-700 px-1.5 py-0.5 text-amber-200 hover:bg-zinc-700" data-annotate="button-cell-inspector-edit" onclick={onedit}>Edit cell</button>
    {/if}
    {#if prettyText !== null && !editing}
      <button class="rounded border border-zinc-700 px-1.5 py-0.5 hover:bg-zinc-700 hover:text-zinc-200" title="Copy the formatted JSON" data-annotate="button-cell-inspector-copy-pretty" onclick={() => copy("pretty")}>{copiedKind === "pretty" ? "Copied!" : "Copy pretty"}</button>
      {#if !editing}
        <button class="rounded border border-zinc-700 px-1.5 py-0.5 hover:bg-zinc-700" data-annotate="button-cell-inspector-format" onclick={() => (showPretty = !showPretty)}>{showPretty ? "Show raw" : "Show pretty"}</button>
      {/if}
    {/if}
  </div>
  {#key editing ? "editing" : `${showPretty}:${rawText}`}
    <CellTextEditor value={editing ? editValue : (showPretty ? (prettyText ?? rawText) : rawText)} readonly={!editing || !editable} json={!editing && prettyText !== null} {onchange} {onstage} oncancel={editing ? oncancel : onclose} />
  {/key}
  {#if editing && editable}
    <div class="shrink-0 space-y-2 border-t border-zinc-700 px-3 py-2 text-xs text-zinc-400">
      <p>Enter: new line · Tab: tab character · Cmd/Ctrl+Enter: stage · Esc: cancel</p>
      <p>Preview SQL and Save include all pending changes in this result.</p>
      <div class="flex flex-wrap gap-2">
        <button class="rounded border border-zinc-600 px-2 py-1" data-annotate="button-cell-inspector-stage" onclick={onstage}>Stage</button>
        <button class="rounded border border-zinc-600 px-2 py-1" data-annotate="button-cell-inspector-cancel" onclick={oncancel}>Cancel</button>
        <button class="rounded border border-zinc-600 px-2 py-1 disabled:opacity-40" data-annotate="button-cell-inspector-preview" disabled={busy} onclick={onpreview}>Preview SQL</button>
        <button class="rounded bg-amber-600 px-2 py-1 text-white disabled:opacity-40" data-annotate="button-cell-inspector-save" disabled={busy} onclick={onsave}>Save</button>
      </div>
    </div>
  {/if}
</div>
