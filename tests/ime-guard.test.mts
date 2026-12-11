// imeGuard (src/lib/imeGuard.ts): IME-processed keydowns are kept from the app's handlers;
// keys for a CodeMirror editing surface reach CodeMirror first. Node has no DOM, so a minimal
// Element stands in for the target.
import { test } from "node:test";
import assert from "node:assert/strict";
import { createImeGuard, LATE_KEY_WINDOW_MS } from "../src/lib/imeGuard.ts";

class FakeElement {
  matches: string | null;
  constructor(matches: string | null) {
    this.matches = matches;
  }
  closest(selector: string) {
    return selector === this.matches ? this : null;
  }
}
(globalThis as { Element?: unknown }).Element = FakeElement;

const keydown = (init: {
  isComposing: boolean;
  keyCode: number;
  timeStamp?: number;
  inside?: string;
}) => ({
  timeStamp: 10_000,
  ...init,
  target: new FakeElement(init.inside ?? null),
  stoppedImmediate: false,
  stopped: false,
  prevented: false,
  stopImmediatePropagation() {
    this.stoppedImmediate = true;
  },
  stopPropagation() {
    this.stopped = true;
  },
  preventDefault() {
    this.prevented = true;
  },
});

const asKey = (e: object) => e as unknown as KeyboardEvent;

test("the Enter WebKit sends right after compositionend (isComposing false, keyCode 229) is blocked", () => {
  // Arrange
  const guard = createImeGuard();
  guard.compositionEnd({ timeStamp: 1_000 });
  const e = keydown({ isComposing: false, keyCode: 229, timeStamp: 1_005 });
  // Act
  guard.blockKeydown(asKey(e));
  // Assert
  assert.equal(e.stoppedImmediate, true);
  assert.equal(e.prevented, false, "the default action is left to the IME");
});

test("keyCode 229 with no conversion just ended reaches the app (IMEs that send 229 for plain keys)", () => {
  // Arrange
  const guard = createImeGuard();
  guard.compositionEnd({ timeStamp: 1_000 });
  const never = keydown({ isComposing: false, keyCode: 229 });
  const late = keydown({ isComposing: false, keyCode: 229, timeStamp: 1_000 + LATE_KEY_WINDOW_MS + 1 });
  // Act
  createImeGuard().blockKeydown(asKey(never));
  guard.blockKeydown(asKey(late));
  // Assert
  assert.equal(never.stoppedImmediate, false);
  assert.equal(late.stoppedImmediate, false);
});

test("only the first 229 keydown after a conversion is the late key, however often it is asked about", () => {
  // Arrange
  const guard = createImeGuard();
  guard.compositionEnd({ timeStamp: 1_000 });
  const late = keydown({ isComposing: false, keyCode: 229, timeStamp: 1_005, inside: ".cm-content" });
  const next = keydown({ isComposing: false, keyCode: 229, timeStamp: 1_200 });
  // Act
  guard.blockKeydown(asKey(late));
  guard.stopKeydownAfterEditor(asKey(late));
  const askedAgain = guard.isImeKey(late);
  guard.blockKeydown(asKey(next));
  // Assert
  assert.equal(late.stopped, true);
  assert.equal(askedAgain, true);
  assert.equal(next.stoppedImmediate, false, "a key pressed 200ms after the conversion is a new key");
});

test("keys during composition are blocked", () => {
  // Arrange
  const guard = createImeGuard();
  const e = keydown({ isComposing: true, keyCode: 27 });
  // Act
  guard.blockKeydown(asKey(e));
  // Assert
  assert.equal(e.stoppedImmediate, true);
});

test("a plain Enter reaches the app, even right after a conversion", () => {
  // Arrange
  const guard = createImeGuard();
  guard.compositionEnd({ timeStamp: 1_000 });
  const capture = keydown({ isComposing: false, keyCode: 13, timeStamp: 1_010 });
  const bubble = keydown({ isComposing: false, keyCode: 13, timeStamp: 1_010, inside: ".cm-content" });
  // Act
  guard.blockKeydown(asKey(capture));
  guard.stopKeydownAfterEditor(asKey(bubble));
  // Assert
  assert.equal(capture.stoppedImmediate, false);
  assert.equal(bubble.stopped, false, "the page's shortcuts and a modal's Escape still work");
});

test("IME keys for a CodeMirror editing surface reach CodeMirror, then stop before window", () => {
  // Arrange
  const guard = createImeGuard();
  const e = keydown({ isComposing: true, keyCode: 229, inside: ".cm-content" });
  // Act
  guard.blockKeydown(asKey(e));
  guard.stopKeydownAfterEditor(asKey(e));
  // Assert
  assert.equal(e.stoppedImmediate, false);
  assert.equal(e.stopped, true);
});

test("CodeMirror's search panel inputs (outside .cm-content) are blocked like other inputs", () => {
  // Arrange
  const guard = createImeGuard();
  const e = keydown({ isComposing: true, keyCode: 27, inside: ".cm-editor" });
  // Act
  guard.blockKeydown(asKey(e));
  // Assert
  assert.equal(e.stoppedImmediate, true);
});
