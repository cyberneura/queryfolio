/// Keeps key presses that an input method (Japanese / Chinese / Korean IME) is processing away from
/// the app's own key handlers, so the Enter that confirms a conversion does not also send a chat
/// message, commit a cell edit or open a search result, and Escape / arrow keys used inside the
/// IME do not close a modal or move a selection. Shortcuts pressed during a conversion are held
/// back too.
///
/// `isComposing` alone is not enough: WebKit (WKWebView on macOS) fires the keydown of the
/// confirming Enter after `compositionend`, with `isComposing` already false and `keyCode` 229.
/// `keyCode` 229 alone is too much: some IMEs (Doubao in its English mode) send every plain key
/// with 229 while nothing is being composed. So 229 counts only during a composition or right
/// after one ends, and only for the first such keydown.

/// How long after `compositionend` a keydown with keyCode 229 still belongs to the conversion.
/// WebKit sends the late Enter in the same burst of events; this only has to be longer than that.
export const LATE_KEY_WINDOW_MS = 500;

/// The editing surface of a CodeMirror editor. CodeMirror tracks composition there itself
/// (including WebKit's late Enter) and needs to see these keydowns. Its search panel inputs are
/// plain inputs with their own Enter / Escape handling, so they are not included.
const CODE_EDITOR_CONTENT = ".cm-content";

const inCodeEditorContent = (target: EventTarget | null): boolean =>
  target instanceof Element && target.closest(CODE_EDITOR_CONTENT) !== null;

type KeyFields = Pick<KeyboardEvent, "isComposing" | "keyCode" | "timeStamp">;

export function createImeGuard() {
  // Only the end time is kept, never a "composing" flag: a compositionend that never comes (the
  // field removed mid-conversion) would leave such a flag set and block every key.
  let endedAt = Number.NEGATIVE_INFINITY;
  // Only the first 229 keydown after a compositionend is the late confirming key; a later one
  // within the window is a new key press. The event is remembered because the listeners and the
  // modals ask about the same event more than once.
  let lateKey: object | null = null;

  const isImeKey = (e: KeyFields): boolean => {
    if (e.isComposing || e === lateKey) {
      return true;
    }
    if (e.keyCode === 229 && e.timeStamp - endedAt <= LATE_KEY_WINDOW_MS) {
      endedAt = Number.NEGATIVE_INFINITY;
      lateKey = e;
      return true;
    }
    return false;
  };

  return {
    isImeKey,
    compositionEnd(e: Pick<CompositionEvent, "timeStamp">): void {
      endedAt = e.timeStamp;
    },
    /// Window capture-phase keydown listener: stops IME keys before any element or bubble-phase
    /// window handler sees them, except keys aimed at a CodeMirror editing surface, which go on
    /// to CodeMirror. Only propagation is stopped; the default action is left to the browser
    /// and the IME.
    blockKeydown(e: KeyboardEvent): void {
      if (isImeKey(e) && !inCodeEditorContent(e.target)) {
        e.stopImmediatePropagation();
      }
    },
    /// Document bubble-phase keydown listener: the IME keys let through to CodeMirror stop here,
    /// after CodeMirror has handled them and before the window handlers (a modal's Escape, the
    /// page's shortcuts) run.
    stopKeydownAfterEditor(e: KeyboardEvent): void {
      if (isImeKey(e)) {
        e.stopPropagation();
      }
    },
  };
}

/// The app's guard, registered by +layout.svelte. Window capture-phase handlers registered after
/// it (AboutModal, LicensesModal) see keys aimed at CodeMirror and ask `imeGuard.isImeKey`.
export const imeGuard = createImeGuard();
