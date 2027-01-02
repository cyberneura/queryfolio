# Using the app

Cmd is Ctrl on Windows. Which engine has what is in the table in [SKILL.md](../SKILL.md).

## Window

Connections on the left, next to them FILES / TABLES / HISTORY of the selected connection, the editor
and the results in the middle. Toolbar: search, the **Read-only | Writable** switch, **Run** / Cancel, process list, chat,
help, settings. The panes can be resized by dragging their borders.

- The help pane explains how to query the selected engine.
- **Processes** (MySQL / PostgreSQL) lists running queries and lock waits; right-click a row to cancel
  a query or kill a connection (needs Writable on).
- The tabs of the last session come back at the next launch.
- Each tab keeps its undo history, selection and scroll position while another one is shown (until it is closed).
- Edited files are saved automatically, also when the app is quit. If one cannot be saved (an error, or it was
  changed on disk meanwhile), quitting asks first and names it.

## Shortcuts

| Keys | Action |
|---|---|
| Cmd+Enter | Run the statement at the cursor, or each selected statement in turn |
| Cmd+K | Search connections, the query files of every connection, and loaded tables |
| Cmd+W | Close the editor tab |
| Ctrl+Tab / Ctrl+Shift+Tab | Switch editor tabs, last used first |
| Cmd+, | Settings |
| Cmd+F | Find in the editor, or filter the rows when the results have the focus |
| Cmd+D, Cmd+Shift+L, Cmd+L | Editor: add next match, select all matches, select line |
| Alt+click, Shift+Alt+drag | Editor: add a cursor, select a rectangle |
| Space | Results: show the selected row as a vertical list |
| Cmd+C | Results: copy the selected cells in the chosen format |
| Delete, Cmd+D | Results: mark rows for deletion, duplicate rows |

There is no save shortcut to remember: query files are saved automatically.

## Running queries

- The dot above the editor shows the selected connection's status. Click it to see the status
  and choose **Reconnect**. It works at any time: it ends everything running on the connection
  (queries, exports, a connection attempt that hangs), drops the session and the SSH tunnel and
  connects again. A statement that was writing may or may not have completed. It asks first when
  an open manual transaction would be rolled back, and always on DuckDB and SQL Server, where a
  transaction started in SQL may be open. When a query is cancelled, Queryfolio tests the connection and
  reconnects if needed. Cancelling the first connection attempt leaves it stopped so a new login
  prompt does not immediately appear. Engines that open connections per request show
  **Last seen connected** after a successful connection.
- A query shows **Connecting...** while it waits for a database connection, then **Running...**
  when it proceeds to execution.
- The **Read-only | Writable** switch in the toolbar is set to Read-only at every launch and after
  switching to another connection: only reading statements run. Click **Writable** to allow writes. On a
  `readonly: true` connection there is a lock on it and Writable cannot be clicked.
- `DROP`, `TRUNCATE`, and `UPDATE` / `DELETE` without `WHERE` are also stopped by a second guard, and
  ask before they run. Two ways to allow them (SQL engines; Redis and Elasticsearch only have the second):
  - **One statement**: write `-- @allow_dangerous_statements` on the line directly above it (no blank
    line in between) and run it with Writable on. It covers only that statement, and it does not lift
    Read-only. Whether to use it is the user's decision.
  - **The whole connection**: `allow_dangerous_statements: true`. The pencil button in CONNECTIONS,
    select the connection, check **Allow dangerous statements**, save. Saving reloads the config,
    which closes all editor tabs (the files are saved) and sets the switch back to Read-only: open
    the file again and click **Writable** before running.
- A `SELECT` without `LIMIT` gets 500 rows (`default_limit`); the result header says so. With a larger `LIMIT` of
  your own, the table still shows only that many. Copy and Export
  fetch all rows again when the statement only reads.
- Several selected statements run one after the other, with one summary line each. Run a single
  statement to see its rows.
- Queries on different connections run at the same time, on one connection one at a time.
- **Change the database**: the Database field above the editor (MySQL, PostgreSQL, SQL Server, and the
  database number of Redis), or `\c name` / `USE name` (not Redis).

## Transactions (MySQL / PostgreSQL / SQLite)

**Auto** (default): every statement commits by itself, and a typed `BEGIN` / `COMMIT` / `ROLLBACK` is
refused, because each statement may use another connection. Click **Auto** above the editor to switch to
**Manual**: a transaction starts, all statements of this connection run in it, and **Commit** /
**Rollback** buttons appear. Clicking **Manual** goes back to Auto and rolls back. MySQL commits by
itself on `CREATE` / `ALTER` / `DROP`.

## Parameters

In SQL (not DynamoDB), `:name` is filled in when the statement runs. Define a value in the file, or
the app asks for it:

```sql
-- @set user_id = 42
-- @set since = '2026-01-01'
SELECT * FROM orders WHERE user_id = :user_id AND created_at >= :since;
```

The `@set` value is inserted as written, so quote strings. A value typed into the dialog becomes a
string unless **raw** is checked.

## Looking at the database

- **TABLES** pane: tables and columns; click a name to insert it. Right-click a table for **Show
  definition** (indexes, foreign keys, `CREATE` statement; not SQL Server) and **Dump** (MySQL /
  PostgreSQL).
- On Redis the pane is **KEYS**: keys read with `SCAN` (a page at a time, **Load more** for the rest) with
  their type and TTL, filtered by a `MATCH` pattern (Enter to apply). Click a key to insert a read command
  for it (`GET` / `HGETALL` / `LRANGE` …); it is not run. Works with Writable off.
- `\l` databases, `\dt` tables, `\dv` views, `\d users` columns, `\d+ users` definition.
- **Explain** shows the plan of the statement at the cursor, as a tree on PostgreSQL and MySQL. On
  PostgreSQL it uses `ANALYZE`, so the `SELECT` really runs.
- **HISTORY** pane: statements run on the connection, newest first, each with the database it ran on
  and how long it took. Click a row to insert the statement into the editor. A row whose database
  differs from the current one is shown in amber, and inserting it shows a toast naming both
  databases — **inserting does not switch the database**; switch it yourself before running. Type
  `db:name` in the search box (or `db:"a b"` for a name with spaces, `""` for a literal quote) to
  show only statements run on databases whose name contains it; the rest of the text still
  searches the SQL.
- Completion offers tables after `FROM` / `JOIN` and the columns of the tables in the statement. After
  changes made by another client, use the reload button of the TABLES pane.

## Results

- Click the arrow in a column header to sort, Cmd+F to filter. Both work on the fetched rows only.
- Copy / Export as TSV, CSV, JSON, Markdown or SQL `INSERT` (`INSERT`: MySQL / PostgreSQL / SQLite, from a
  `SELECT` on one table).
- **Edit cells, add, delete and duplicate rows** (MySQL / PostgreSQL / SQLite, Writable on): the result must come
  from a `SELECT` on one table that includes the primary key. Right-click a cell or a selection > **Set to NULL**
  for NULL (an emptied cell is `''`, typed `NULL` is text). The **+** above the result (or right-click a row >
  **Add row**) adds an empty row, also to a table without rows: a column left untouched shows `(default)` and is
  not in the `INSERT`, so the database fills it in; at least one value is needed. **Preview** shows the statements, **Submit**
  runs them in one transaction. A tab with pending changes (amber dot) is not reused by the next run;
  closing it, re-running it or quitting asks before the changes are discarded.
- Double-click a cell, or click **Edit cell** next to **Copy raw** in its inspector, to edit it with
  CodeMirror. Spaces, tabs and line endings are visible in both the preview and the editor. Enter
  inserts a line, Tab inserts a tab character, Cmd/Ctrl+Enter (or **Stage**) stages the change, and Esc cancels the
  open edit. **Preview SQL** and **Save** use all pending changes of the result and the same transaction
  as **Submit**. The preview shows raw whitespace by default; **Show pretty** formats JSON on request.
  SQL containing carriage returns must be saved with **Save** / **Submit** because the SQL editor normalizes line endings.
  Primary keys and other non-editable cells remain read-only.
- The arrow in a foreign key cell opens the referenced row (MySQL / PostgreSQL / SQLite).
- Pin a result tab to keep it; otherwise the next run reuses it.
- **Re-run** runs the tab's SQL on the connection's current database. If that is not the one the result came
  from, it asks first and names both.

## Dump (MySQL / PostgreSQL)

Right-click a table or database in TABLES, or the download button in its header. Queryfolio runs the
installed `mysqldump` / `pg_dump` with the connection's settings and tunnel. `pg_dump` must not be older
than the server. There is no restore function; use `mysql` / `psql` / `pg_restore`.

## Formatting

**Format** lays out `SELECT`, `WITH`, `UPDATE`, `DELETE` and `INSERT`. A statement it cannot handle
safely (for example with `--` comments inside) stays as it is.

## Install and update

macOS: `brew install --cask cyberneura/tap/queryfolio`, or the dmg from the
[releases](https://github.com/cyberneura/queryfolio/releases). Windows: the installer from the same page
(not signed). The menu item **Check for Updates…** looks for a new version.
**Install Command Line Tools…** (macOS) adds the `queryfolio` command.
