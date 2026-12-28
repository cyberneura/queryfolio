# Run and Log — get results back from the user

**This is how an agent obtains real query results from a database it cannot reach.** It is
the SQL-editor counterpart of the `runandlog` skill, with the same idea: you write the query,
the user runs it, the result is written back into the same file, you read the file again.

Put `📝` in a line comment immediately above a statement. When the user runs that statement,
the result is written back as a block comment right below it. Only a single-statement run
writes back: selecting several statements runs them one by one and writes nothing, so ask
the user to run each marked statement on its own (cursor in it, Cmd+Enter).

What you write:

```sql
-- 📝 Orders per day, last 7 days
SELECT date(created_at) AS d, count(*) FROM orders
WHERE created_at >= now() - interval '7 days'
GROUP BY 1 ORDER BY 1;
```

The file after the user runs it in Queryfolio:

```sql
-- 📝 Orders per day, last 7 days
SELECT date(created_at) AS d, count(*) FROM orders
WHERE created_at >= now() - interval '7 days'
GROUP BY 1 ORDER BY 1;

/* 🗒️ Orders per day, last 7 days 2026-08-16 14:03:21
d	count
2026-08-10	128
2026-08-11	141
*/
```

## Writing the marker

- `📝` goes **directly after the dashes** (`-- 📝 label`). A 📝 in the middle of comment text
  is not a marker. Extra dashes (`--- 📝`) are fine.
- The label is optional (`-- 📝` alone works) and is truncated to 200 characters.
- Only line comments **immediately above** the statement are considered; another statement in
  between makes the marker belong to that one. A blank line breaks the chain too, but only
  outside the range the editor executes — inside it blank lines are skipped. Put the marker
  directly above the SQL and it always works. With several markers in one comment block, the
  one closest to the SQL wins.
- One marker per statement. To collect several results in one round trip, mark each statement
  separately (the user runs them one at a time).
- **SQL engines only** (`.sql`). `.redis` and `.es` use different comment syntax and are not
  supported.

## Sending a large result to a file (`out=`)

Add `out=<file name>` to the marker label to have the full result written to a file next to the
query file, with only a pointer below the statement — use it when the result will not fit (or
should not sit) in the `.sql` file:

```sql
-- 📝 All orders this month out=orders-2026-10.tsv
SELECT * FROM orders WHERE created_at >= '2026-10-01';

/* 🗒️ All orders this month 2026-10-29 14:03:21
(12345 rows written to orders-2026-10.tsv)
*/
```

- The file goes into **the same folder as the query file** (the connection's folder under
  `sqlfiles_dir`). Read it from there: `<sqlfiles_dir>/<folder>/<file name>`.
- The name must be a plain file name: no `/`, not starting with `.`, no spaces, and not a query
  file extension (`.sql` / `.redis` / `.es`) or `_queryfolio.md`. Anything else is refused and
  nothing is written (the user sees an error).
- The format follows the extension: `.csv` is CSV, `.json` is a JSON array of objects, anything
  else is TSV with a header row. The same formula guard as the inline body applies to TSV / CSV.
  No character caps and no confirmation dialog; the second run (same read-only rules as above)
  goes up to 1,000,000 rows and is written by Queryfolio's backend without passing through the
  editor. JSON has one object per line, keys in column order.
- `out=…` is removed from the heading. Re-running overwrites the file and replaces the block.
- The file is written when the run finishes, even if the write-back below the statement is then
  skipped (see the next section). It is **not** written — the previous file stays — when the
  second run fails or is cancelled, or the active database changed during the run. A failure
  is written below the statement as an `(output error)` block.
- A statement without a result set (INSERT etc.) writes no file, only `(N rows affected)`.

## How the write-back behaves

- **Re-running replaces the existing `/* 🗒️ … */` block** — there is never more than one.
  Notes added inside the block are lost on the next run.
- **A run that failed is written back too**, in place of the previous result: the first line of
  the body is `(error)`, then the message shown in the app (from the database, a connection
  failure, or a Queryfolio guard such as Read-only), up to 10,000 characters:

  ```sql
  /* 🗒️ Orders per day, last 7 days 2026-08-16 14:03:21
  (error)
  Database error: error returned from database: 1146 (42S02): Table 'shop.order' doesn't exist
  */
  ```

  With `out=`, `(<file name> was not written)` follows: a file of that name holds the rows of an
  earlier run. A first line of `(output error)` instead means that **the statement itself ran** and
  only its file failed (a bad name, the second run): do not run an INSERT / UPDATE again for it. A run the user cancelled writes nothing, so the previous block stays.
- Conversely, **do not delete existing log blocks when you edit a file**. They are recorded
  results; remove them only when you say you are doing so.
- `*/` and `/*` inside the result are mangled into `* /` and `/ *` (an unescaped `*/` would
  close the comment and leave the following data rows to be executed as SQL; PostgreSQL nests
  block comments, so a stray `/*` would swallow the rest of the file). Do not treat the text
  inside a log block as a verbatim value.
- **The log carries the whole result, not just the rows in the table.** The table stops at the
  automatic `LIMIT` (`default_limit`, 500 by default); when a marked statement hits it, Queryfolio
  runs the statement again without the limit (up to 20,000 rows inline; use `out=` below for
  more) and logs that. The second run is **read-only** whatever the Writable switch says (a
  read-only transaction; on SQL Server a transaction that is rolled back) and only happens for statements judged read-only — otherwise, or
  when it fails (a `SELECT nextval(...)` is refused), the rows shown are logged with the
  `(the query was limited to N rows)` note. The table itself keeps showing at most 500 rows.
  **While the connection is in a manual transaction (Manual in the editor toolbar) there is no
  second run**: the read-only re-run cannot nest in the open transaction, so the rows shown are
  logged with the same note. A log with that note is not the whole result — switch the
  connection back to Auto when you need every row (a `LIMIT` of your own does not help: without the
  second run, the log has only the rows of the table).
- Results larger than **200 rows** trigger a confirmation dialog first: write everything /
  write only the first 200 rows / write nothing (the dialog counts the re-fetched rows, so a
  2,000-row result offers "Write all 2,000 rows"). On top of that the body is capped at roughly
  **1,000,000 characters total and 2,000 characters per cell** (both are checked per cell, so
  the last one can overshoot a little).
- Four different notes can appear at the end of the body, and they mean different things:
  - `(limited to N rows)` — the user chose "write only part of it" in the dialog.
  - `(the query was limited to N rows)` — the result reached the automatic `LIMIT`
    (`default_limit`, 500 by default). It is written whenever the row count hits the limit,
    so a result that happened to be exactly N rows gets it too.
  - `(the result itself was truncated)` — the backend truncated the result.
  - `(this log was truncated — …)` — the log body hit the character cap.

  **A result carrying any of these may not be the complete answer.**
- A statement with no result set (INSERT / UPDATE / DELETE) writes `(N rows affected)` when
  the engine reports a count.
- **On the SQL engines, a SELECT that matched nothing writes a header row and no data rows** —
  column names are filled in even at zero rows, so a nearly empty block is a real, empty result
  rather than a failed write-back.
- `(no rows)` is written when neither column names nor an affected count could be determined.
  DynamoDB lands here for both of the cases above: PartiQL writes get no count back from the
  API, and an empty PartiQL SELECT has no items to take column names from.
- The body is TSV with a header row, but it is not a faithful dump of the values: tabs and
  newlines inside a cell become spaces, and a **string** cell starting with `=` `+` `-` `@`
  gets a leading `'` (spreadsheet formula guard; numbers are left alone). Split on tabs, but
  do not strip a leading `'` unconditionally — a value that really starts with `'` is written
  unchanged. Drop it only when the character after it is `=` `+` `-` or `@`.
- The write-back happens **asynchronously after the run**, and is skipped (with a toast to the
  user, nothing written) when the tab was closed, the active schema changed, the file has
  unresolved external changes, or the text of the executed range no longer matches. Switching
  to another tab while the query runs is fine — the log is written into the tab that ran it
  and saved. Editing the file from outside while the user is
  running it is the usual way to lose the result. If the marker itself was deleted during the
  run, that is treated as a cancellation and nothing is written.
- **If the log block directly below the statement is missing its closing `*/`, nothing is
  written** (adding another block in front of a broken comment only makes the nesting worse).
  Do not break the closing delimiter when editing near a log block.
- Results sit in the `.sql` file in plaintext afterwards. Delete the log block once you have
  read what you needed if it contains personal data or credentials.

## The loop, in practice

1. Write the statement with its marker — one command with the CLI. **Passing content replaces
   the whole file**, so use a name you have not used yet, or read the existing file first and
   pass it back with your statement appended; an earlier round's queries and log blocks live
   in there:

   ```bash
   queryfolio write <connection> investigate-orders.sql "$(cat <<'SQL'
   -- 📝 Orders per day, last 7 days
   SELECT ...;
   SQL
   )"
   ```

2. `queryfolio open <path>` hands the file to the running window, refreshing the FILES list on
   the way in. (With no window open, both start the app.)
3. Tell the user to put the cursor on the statement and run it.
4. Read the file again and parse the `/* 🗒️ …` block.

When the user is busy, mark several statements at once and get all the results in one round
trip.
