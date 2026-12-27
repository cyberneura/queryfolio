/**
 * What to ask before Re-run replaces a result (CYBERNEURA-DEV-1657 / DEV-1658).
 *
 * Re-run sends the tab's SQL to the connection's active database, which may have been switched
 * since the result was fetched: the same statement would then read, or with Writable on change,
 * a table of the same name in another database.
 */

import { pendingChangesLabel } from "./pendingChanges.ts";

export interface RerunQuestion {
  title: string;
  message: string;
  okLabel: string;
}

/// The question, or null when there is nothing to ask. `from` / `to` are the database the
/// result came from and the active one now (null = none selected; both null is a match)
export const rerunQuestion = (
  pending: number,
  from: string | null,
  to: string | null,
): RerunQuestion | null => {
  const parts: string[] = [];
  if (from !== to) {
    parts.push(
      (!from
        ? "This result was fetched with no database selected."
        : `This result came from "${from}".`) +
        (!to
          ? " The connection has no database selected now."
          : ` The connection is now on "${to}".`),
    );
  }
  if (pending > 0) {
    parts.push(`${pendingChangesLabel(pending)} will be discarded.`);
  }
  if (parts.length === 0) {
    return null;
  }
  return {
    title: from !== to ? "The database was switched" : "Pending changes",
    message: parts.join("\n\n"),
    okLabel:
      from === to
        ? "Discard and Re-run"
        : !to
          ? "Run without a Database"
          : `Run on ${to}`,
  };
};
