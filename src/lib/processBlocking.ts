// Who waits on whom in the PROCESS LIST pane (CYBERNEURA-DEV-1539).
//
// Pure helpers for ProcessListPane.svelte (tests/process-blocking.test.mts). The server reports,
// per session, the ids it is waiting on (`blocked_by`); the other direction is derived here.

import type { ProcessInfo } from "./api";

/** Ids of the listed sessions each session is blocking, keyed by the blocker's id. */
export function blockingMap(processes: readonly ProcessInfo[]): Map<string, string[]> {
  const map = new Map<string, string[]>();
  for (const p of processes) {
    for (const blocker of p.blocked_by ?? []) {
      const waiting = map.get(blocker);
      if (!waiting) map.set(blocker, [p.id]);
      else if (!waiting.includes(p.id)) waiting.push(p.id);
    }
  }
  return map;
}

/**
 * The rows to show. Idle sessions are hidden unless asked for, except the ones that block someone:
 * a MySQL session holding a lock in an open transaction is "Sleep", and it is the row one is
 * looking for.
 */
export function visibleProcesses(
  processes: readonly ProcessInfo[],
  showIdle: boolean,
  blocking: ReadonlyMap<string, readonly string[]>,
): ProcessInfo[] {
  return showIdle ? [...processes] : processes.filter((p) => !p.idle || blocking.has(p.id));
}

/** PostgreSQL reports a prepared transaction (no session) as pid 0. */
export const PREPARED_TRANSACTION_ID = "0";

/** How a blocker id reads: "#101", or "prepared transaction" for PostgreSQL's 0. */
export function blockerText(id: string): string {
  return id === PREPARED_TRANSACTION_ID ? "prepared transaction" : `#${id}`;
}

/**
 * The row badge: "blocked by #101", "blocked by #101 +2" (the row is narrow; the details list them
 * all); null when the session is not waiting.
 */
export function blockedByLabel(p: ProcessInfo): string | null {
  const ids = p.blocked_by ?? [];
  if (ids.length === 0) return null;
  const more = ids.length > 1 ? ` +${ids.length - 1}` : "";
  return `blocked by ${blockerText(ids[0])}${more}`;
}
