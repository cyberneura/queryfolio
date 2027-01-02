/// What a query file's tab keeps of its editor while another tab is shown: the undo history, the
/// selection and the scroll position (CYBERNEURA-DEV-1764). The editor itself is rebuilt on every
/// tab switch, so nothing of one file can end up in another.

import { historyField, isolateHistory } from "@codemirror/commands";
import { EditorState, type Extension, type StateEffect } from "@codemirror/state";

export interface TabEditorState {
  /// Plain data (`EditorState.toJSON`), not the state itself: that one is tied to the extensions
  /// of the editor it came from, whose callbacks and compartment belong to a component that is gone
  json: unknown;
  /// `EditorView.scrollSnapshot()` for the document in `json`. null = not scrolled
  scroll: StateEffect<unknown> | null;
}

const fields = { history: historyField };

export const captureTabState = (
  state: EditorState,
  scroll: StateEffect<unknown> | null,
): TabEditorState => ({ json: state.toJSON(fields), scroll });

/// The one change that turns `before` into `after`, leaving out what both start and end with, so
/// that a cursor and a scroll position outside it stay where they are. null if they are equal
export const minimalChange = (
  before: string,
  after: string,
): { from: number; to: number; insert: string } | null => {
  if (before === after) {
    return null;
  }
  const shorter = Math.min(before.length, after.length);
  let start = 0;
  while (start < shorter && before[start] === after[start]) {
    start++;
  }
  let end = 0;
  while (
    end < shorter - start &&
    before[before.length - 1 - end] === after[after.length - 1 - end]
  ) {
    end++;
  }
  // Not between the halves of a surrogate pair (two emoji often share one of them)
  const splits = (text: string, pos: number) =>
    pos > 0 &&
    pos < text.length &&
    /[\uD800-\uDBFF]/.test(text[pos - 1]) &&
    /[\uDC00-\uDFFF]/.test(text[pos]);
  if (splits(before, start) || splits(after, start)) {
    start--;
  }
  if (splits(before, before.length - end) || splits(after, after.length - end)) {
    end--;
  }
  return {
    from: start,
    to: before.length - end,
    insert: after.slice(start, after.length - end),
  };
};

/// CodeMirror's document text has "\n" line breaks whatever the file uses
export const toEditorText = (content: string): string => content.replace(/\r\n?/g, "\n");

/// The state (and scroll position) for an editor that shows `content`, continuing from what the
/// tab had. When the file changed meanwhile (on disk, by the AI chat, by Run and Log), the change
/// is applied as an undo step of its own, as it is while the tab is shown. Starts afresh when the
/// saved state cannot be used
export const restoreTabState = (
  saved: TabEditorState | null,
  content: string,
  extensions: Extension,
): { state: EditorState; scroll: StateEffect<unknown> | null } => {
  if (saved) {
    try {
      const state = EditorState.fromJSON(saved.json, { extensions }, fields);
      const change = minimalChange(state.doc.toString(), toEditorText(content));
      if (!change) {
        return { state, scroll: saved.scroll };
      }
      const transaction = state.update({
        changes: change,
        annotations: isolateHistory.of("full"),
      });
      return {
        state: transaction.state,
        scroll: saved.scroll?.map(transaction.changes) ?? null,
      };
    } catch (e) {
      console.error("[editor] could not restore the state of a tab", e);
    }
  }
  return { state: EditorState.create({ doc: content, extensions }), scroll: null };
};
