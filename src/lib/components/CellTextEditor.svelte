<script lang="ts">
  import { onMount } from "svelte";
  import { EditorState } from "@codemirror/state";
  import { EditorView, drawSelection, highlightSpecialChars, highlightWhitespace, keymap } from "@codemirror/view";
  import { defaultKeymap, history, historyKeymap } from "@codemirror/commands";
  import { oneDark } from "@codemirror/theme-one-dark";
  import { yaml } from "@codemirror/lang-yaml";
  import { cellLineEnds, cellLineSeparator, cellTextInputKeys } from "$lib/editor/cellText";
  import { imeGuard } from "$lib/imeGuard";

  interface Props {
    value: string;
    readonly?: boolean;
    json?: boolean;
    onchange?: (value: string) => void;
    onstage?: () => void;
    oncancel?: () => void;
  }
  let { value, readonly = false, json = false, onchange, onstage, oncancel }: Props = $props();
  let element: HTMLDivElement;

  onMount(() => {
    const view = new EditorView({
      parent: element,
      state: EditorState.create({
        doc: value,
        extensions: [
          cellLineSeparator,
          EditorState.readOnly.of(readonly),
          EditorView.editable.of(!readonly),
          EditorView.contentAttributes.of({ "aria-label": readonly ? "Cell value" : "Edit cell value", "data-annotate": "input-cell-text" }),
          drawSelection(), history(), oneDark,
          highlightSpecialChars(), highlightWhitespace(), cellLineEnds,
          EditorView.lineWrapping,
          ...(json ? [yaml()] : []),
          keymap.of([
            { key: "Mod-Enter", stopPropagation: true, run: () => { if (!readonly) onstage?.(); return true; } },
            { key: "Escape", stopPropagation: true, run: () => { oncancel?.(); return true; } },
            ...cellTextInputKeys, ...defaultKeymap, ...historyKeymap,
          ]),
          EditorView.updateListener.of((update) => {
            if (update.docChanged && !readonly) onchange?.(update.state.doc.toString());
          }),
          EditorView.theme({
            "&": { height: "100%", fontSize: "12px", backgroundColor: "transparent" },
            ".cm-scroller": { overflow: "auto", fontFamily: "ui-monospace, SFMono-Regular, Menlo, monospace" },
            ".cm-content": { padding: "8px 12px" },
            ".cm-cell-line-end": { color: "#a1a1aa", paddingLeft: "2px" },
            ".cm-highlightSpace, .cm-highlightTab": { opacity: "0.7" },
          }),
        ],
      }),
    });
    // Stop only the app shortcuts before CodeMirror's keymap, without preventDefault:
    // native IME confirmation/cancellation must still run.
    const guardCompositionShortcut = (event: KeyboardEvent) => {
      if ((event.key === "Escape" ||
        (event.key === "Enter" && (event.metaKey || event.ctrlKey))) &&
        imeGuard.isImeKey(event)) event.stopImmediatePropagation();
    };
    view.contentDOM.addEventListener("keydown", guardCompositionShortcut, true);
    if (!readonly) view.focus();
    return () => {
      view.contentDOM.removeEventListener("keydown", guardCompositionShortcut, true);
      view.destroy();
    };
  });
</script>

<div class="min-h-0 flex-1 overflow-hidden" bind:this={element} data-annotate="editor-cell-text"></div>
