/**
 * What the result-tab path reports to the backend when a run finishes, for the OS notification
 * of long queries in the background (CYBERNEURA-DEV-1480; the decision and the text are in
 * src-tauri/src/notify.rs).
 *
 * Only the connection name, the outcome, the row count and the elapsed time are sent — never
 * the SQL or result values (the notification stays in the OS notification center).
 */

import type { QueryResult } from "./api";

/// The threshold is a whole number of seconds and at least 1 when on, so a shorter run never
/// needs the round trip to the backend.
export const MIN_REPORTED_MS = 1000;

export type QueryOutcome = "succeeded" | "failed" | "cancelled";

/// Payload of the `notify_query_finished` command (notify.rs FinishedQuery).
export interface FinishedQuery {
  connection: string;
  outcome: QueryOutcome;
  rows: number | null;
  elapsedMs: number;
  statements: number | null;
}

/// The report of a single statement run, or null when it was too short to matter.
export function singleRunReport(
  connection: string,
  elapsedMs: number,
  result: QueryResult | null,
  error: string | null,
  cancelled: boolean,
): FinishedQuery | null {
  if (!(elapsedMs >= MIN_REPORTED_MS)) {
    return null;
  }
  const outcome: QueryOutcome = cancelled ? "cancelled" : error !== null || !result ? "failed" : "succeeded";
  return {
    connection,
    outcome,
    // Fetched rows for a SELECT, affected rows for a statement that returns none
    rows: outcome === "succeeded" && result ? (result.affected_rows ?? result.row_count) : null,
    elapsedMs: Math.round(elapsedMs),
    statements: null,
  };
}

/// The report of a batch (several selected statements run one by one), or null when too short.
/// Any failure makes the batch failed, a cancel (without failures) makes it cancelled. `stopped`
/// is a batch that ended early for another reason (Writable turned off): reported as failed.
/// `cancelRequested`: the user cancelled, possibly between two statements (no "cancelled" status).
export function batchRunReport(
  connection: string,
  elapsedMs: number,
  statuses: string[],
  stopped: boolean,
  cancelRequested = false,
): FinishedQuery | null {
  if (!(elapsedMs >= MIN_REPORTED_MS)) {
    return null;
  }
  let outcome: QueryOutcome = "succeeded";
  if (stopped || statuses.includes("error")) {
    outcome = "failed";
  } else if (cancelRequested || statuses.includes("cancelled")) {
    outcome = "cancelled";
  } else if (statuses.some((s) => s !== "ok")) {
    // Statements that never ran without an error or a cancel: the batch did not finish
    outcome = "failed";
  }
  return {
    connection,
    outcome,
    rows: null,
    elapsedMs: Math.round(elapsedMs),
    statements: statuses.length,
  };
}
