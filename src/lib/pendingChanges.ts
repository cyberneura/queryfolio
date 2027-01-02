/**
 * How many changes of a result tab are waiting for Submit (CYBERNEURA-DEV-1657).
 *
 * The changes themselves live in ResultsPane. The store asks for the counts, so that a tab
 * holding some is not reused for the next query, not dropped at the tab limit, and only closed
 * or re-run after asking; the total goes to the backend, which asks before quitting.
 */

export interface PendingChangeState {
  /// Cell edits by `${rowIndex}:${column}` (undefined = none)
  edits: ReadonlyMap<string, unknown> | undefined;
  /// Number of rows marked for deletion
  deleted: number;
  /// Number of rows added by Duplicate row or Add row
  added: number;
  /// Key of the cell whose input is open with text that differs from the fetched value, or null.
  /// It joins `edits` only when the input closes, but losing it is losing a change all the same
  typing: string | null;
}

export const countPendingChanges = (state: PendingChangeState): number => {
  const edits = state.edits?.size ?? 0;
  const typing =
    state.typing !== null && !state.edits?.has(state.typing) ? 1 : 0;
  return edits + typing + state.deleted + state.added;
};

export const pendingChangesLabel = (count: number): string =>
  `${count} pending change${count === 1 ? "" : "s"}`;
