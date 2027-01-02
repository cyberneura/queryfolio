import { EditorState } from "@codemirror/state";
import type { StateCommand } from "@codemirror/state";
import { Decoration, EditorView, ViewPlugin, WidgetType } from "@codemirror/view";
import type { DecorationSet, ViewUpdate } from "@codemirror/view";

class LineEnd extends WidgetType {
  toDOM(): HTMLElement {
    const mark = document.createElement("span");
    mark.textContent = "↵";
    mark.className = "cm-cell-line-end";
    mark.setAttribute("aria-hidden", "true");
    return mark;
  }
}

// Keep CR characters in the document instead of normalizing CRLF or mixed line endings.
// The markers are decorations: copying and saving always use the original characters.
export const cellLineSeparator = EditorState.lineSeparator.of("\n");

// These are data cells, so Enter must not trim adjacent spaces or reindent the value.
const insertCellText = (text: string): StateCommand => ({ state, dispatch }) => {
  if (state.readOnly) return false;
  dispatch(state.update(state.replaceSelection(text), {
    scrollIntoView: true,
    userEvent: "input",
  }));
  return true;
};
const insertCellNewline = insertCellText("\n");
export const cellTextInputKeys = [
  { key: "Enter", run: insertCellNewline },
  { key: "Shift-Enter", run: insertCellNewline },
  { key: "Tab", run: insertCellText("\t") },
];

export const cellLineEnds = ViewPlugin.fromClass(class {
  decorations: DecorationSet;
  constructor(view: EditorView) {
    this.decorations = this.build(view);
  }
  update(update: ViewUpdate) {
    if (update.docChanged || update.viewportChanged) {
      this.decorations = this.build(update.view);
    }
  }
  build(view: EditorView): DecorationSet {
    const marks = [];
    const seen = new Set<number>();
    for (const { from, to } of view.visibleRanges) {
      let line = view.state.doc.lineAt(from);
      while (line.from <= to) {
        if (line.number < view.state.doc.lines && !seen.has(line.to)) {
          marks.push(Decoration.widget({ widget: new LineEnd(), side: 1 }).range(line.to));
          seen.add(line.to);
        }
        if (line.number === view.state.doc.lines) break;
        line = view.state.doc.line(line.number + 1);
      }
    }
    return Decoration.set(marks, true);
  }
}, { decorations: (plugin) => plugin.decorations });
