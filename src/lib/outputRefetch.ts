/**
 * The Copy / Export re-fetch of a result cut by default_limit (CYBERNEURA-DEV-1572).
 *
 * The re-fetch runs the result tab's SQL again without default_limit. The backend refuses it
 * when the connection's active database is no longer the one the result tab ran on (the rows
 * would come from another database, silently when it has a table of the same name). Copy /
 * Export then output the displayed rows and say so, as when the statement cannot be run again.
 */

/// The backend's AppError::SchemaChanged
export const SCHEMA_CHANGED_ERROR_MESSAGE =
  "The active database changed after the query ran, so it was not run again.";

/// Whether a re-fetch error is the backend refusing it because the active database changed
export const isSchemaChangedError = (message: string): boolean =>
  message === SCHEMA_CHANGED_ERROR_MESSAGE;

/// The warning Copy / Export show when they output the displayed rows instead of the full result
/// because the active database changed (no row count: the filter applies after this)
export const SCHEMA_CHANGED_OUTPUT_WARNING =
  "The database was switched after this result ran, so it was not fetched again: only the displayed rows were output.";
