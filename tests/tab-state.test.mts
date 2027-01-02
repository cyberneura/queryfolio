// Run: node --experimental-strip-types tests/tab-state.test.mts
import assert from "node:assert/strict";
import { history, redo, undo } from "@codemirror/commands";
import { EditorSelection, EditorState, type Extension, type Transaction } from "@codemirror/state";
import { EditorView } from "@codemirror/view";
import {
  captureTabState,
  minimalChange,
  restoreTabState,
  toEditorText,
} from "../src/lib/editor/tabState.ts";

/// Runs a command without a DOM and returns the state it leads to
const run = (state: EditorState, command: typeof undo): EditorState => {
  let next = state;
  command({ state, dispatch: (tr: Transaction) => void (next = tr.state) });
  return next;
};
const extensions: Extension = [history(), EditorState.allowMultipleSelections.of(true)];
const type = (state: EditorState, at: number, insert: string): EditorState =>
  state.update({ changes: { from: at, insert }, selection: { anchor: at + insert.length } }).state;
const open = (doc: string) => restoreTabState(null, doc, extensions).state;

// minimalChange leads from one text to the other and touches only what differs
for (const [before, after, expected] of [
  ["abc", "abc", null],
  ["", "abc", { from: 0, to: 0, insert: "abc" }],
  ["abc", "", { from: 0, to: 3, insert: "" }],
  ["SELECT 1;\nSELECT 2;", "SELECT 1;\n-- note\nSELECT 2;", { from: 10, to: 10, insert: "-- note\n" }],
  ["aaa", "aa", { from: 2, to: 3, insert: "" }],
  ["aa", "aaa", { from: 2, to: 2, insert: "a" }],
  // Emoji that share a half are replaced whole
  ["x\u{1F600}y", "x\u{1F601}y", { from: 1, to: 3, insert: "\u{1F601}" }],
  ["x\u{1F600}y", "x\u{1FA00}y", { from: 1, to: 3, insert: "\u{1FA00}" }],
] as const) {
  const change = minimalChange(before, after);
  assert.deepEqual(change, expected);
  if (change) {
    assert.equal(before.slice(0, change.from) + change.insert + before.slice(change.to), after);
  }
}
assert.equal(toEditorText("a\r\nb\rc\n"), "a\nb\nc\n");

// Back on a tab: undo and redo go on, and the selections are where they were
{
  let state = type(open("SELECT 1;"), 9, "\nSELECT 2;");
  state = state.update({
    selection: EditorSelection.create([EditorSelection.range(0, 6), EditorSelection.cursor(9)], 1),
  }).state;
  // Plain data: nothing of the editor that is gone is needed
  const saved = { json: JSON.parse(JSON.stringify(captureTabState(state, null).json)), scroll: null };
  const { state: back } = restoreTabState(saved, "SELECT 1;\nSELECT 2;", extensions);
  assert.ok(back.selection.eq(state.selection));
  const undone = run(back, undo);
  assert.equal(undone.doc.toString(), "SELECT 1;");
  assert.equal(run(undone, redo).doc.toString(), "SELECT 1;\nSELECT 2;");

  // Another tab has its own history only
  assert.equal(run(open("B"), undo).doc.toString(), "B");
}

// Changed while it was not shown: the new text is there, and is an undo step of its own
{
  const state = type(open("SELECT 1;\n"), 10, "SELECT 2;\n");
  const saved = captureTabState(state, EditorView.scrollIntoView(10));
  const now = "-- by the agent\r\nSELECT 1;\r\nSELECT 2;\r\n";
  const { state: back, scroll } = restoreTabState(saved, now, extensions);
  assert.equal(back.doc.toString(), toEditorText(now));
  // The cursor and the scroll position stay at the text they were at
  assert.equal(back.selection.main.head, 20 + 16);
  assert.equal((scroll!.value as { range: { from: number } }).range.from, 10 + 16);
  const withoutAgent = run(back, undo);
  assert.equal(withoutAgent.doc.toString(), "SELECT 1;\nSELECT 2;\n");
  assert.equal(run(withoutAgent, undo).doc.toString(), "SELECT 1;\n");
}

// A state that cannot be read does not keep the file from being shown
{
  const error = console.error;
  console.error = () => {};
  const { state, scroll } = restoreTabState({ json: { doc: 1 }, scroll: null }, "B", extensions);
  console.error = error;
  assert.equal(state.doc.toString(), "B");
  assert.equal(scroll, null);
}

console.log("tab-state: ok");
