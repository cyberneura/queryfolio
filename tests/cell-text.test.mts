import { test } from "node:test";
import assert from "node:assert/strict";
import { prettyCellJson } from "../src/lib/cellPreview.ts";
import { EditorState } from "@codemirror/state";
import { cellLineSeparator, cellTextInputKeys } from "../src/lib/editor/cellText.ts";
import { buildUpdateStatements } from "../src/lib/editableResult.ts";

test("the cell editor preserves tabs, blank lines and mixed CRLF/LF exactly", () => {
  const text = "  first\tvalue\r\n\nlast\r\n";
  let state = EditorState.create({ doc: text, extensions: [cellLineSeparator] });
  assert.equal(state.doc.toString(), text);
  state = state.update({ changes: { from: 2, to: 7, insert: "changed" } }).state;
  assert.equal(state.doc.toString(), "  changed\tvalue\r\n\nlast\r\n");
  assert.equal(state.doc.lines, 4);
});

test("multiline cell text reaches SQL without visible whitespace markers", () => {
  const input = "first\n\tsecond 'quoted'\r\n";
  for (const engine of ["sqlite", "postgres", "mysql"] as const) {
    const statements = buildUpdateStatements(engine, "notes", ["id"], ["id", "body"], [[1, "old"]], [
      { rowIndex: 0, column: "body", original: "old", input },
    ]);
    assert.equal(statements.length, 1);
    assert.ok(statements[0].includes("WHERE"));
    assert.ok(!statements[0].includes("↵"));
    assert.ok(!statements[0].includes("⇥"));
    if (engine === "sqlite") assert.ok(statements[0].includes("first\n\tsecond ''quoted''\r\n"));
  }
});

test("Enter and Tab preserve adjacent whitespace instead of applying code indentation", () => {
  let state = EditorState.create({ doc: "a  b\r\nlast", selection: { anchor: 1 }, extensions: [cellLineSeparator] });
  const target = { get state() { return state; }, dispatch: (tr: ReturnType<EditorState["update"]>) => { state = tr.state; } };
  cellTextInputKeys[0].run(target);
  assert.equal(state.doc.toString(), "a\n  b\r\nlast");
  cellTextInputKeys[2].run(target);
  assert.equal(state.doc.toString(), "a\n\t  b\r\nlast");
});

test("Shift+Enter also inserts without changing CRLF or adjacent spaces", () => {
  let state = EditorState.create({ doc: "a  b\r\nlast", selection: { anchor: 1 }, extensions: [cellLineSeparator] });
  cellTextInputKeys[1].run({ state, dispatch: (tr) => { state = tr.state; } });
  assert.equal(state.doc.toString(), "a\n  b\r\nlast");
});

test("optional JSON formatting has bounded depth, nodes and output size", () => {
  assert.equal(prettyCellJson('{"a":1}'), '{\n  "a": 1\n}');
  assert.equal(prettyCellJson('not json'), null);
  assert.equal(prettyCellJson('['.repeat(2500) + '0' + ']'.repeat(2500)), null);
  assert.equal(prettyCellJson(JSON.stringify(Array(6000).fill(0))), null);
  assert.equal(prettyCellJson(JSON.stringify({ a: "x".repeat(200000) })), null);
});

test("Tab replaces selected data with one literal tab instead of indenting lines", () => {
  let state = EditorState.create({ doc: "a\nb", selection: { anchor: 0, head: 3 }, extensions: [cellLineSeparator] });
  cellTextInputKeys[2].run({ state, dispatch: (tr) => { state = tr.state; } });
  assert.equal(state.doc.toString(), "\t");
});

test("cell input commands never change a read-only preview", () => {
  const state = EditorState.create({ doc: "a\n\tb", extensions: [cellLineSeparator, EditorState.readOnly.of(true)] });
  for (const binding of cellTextInputKeys) {
    assert.equal(binding.run({ state, dispatch: () => assert.fail("read-only document changed") }), false);
  }
});
