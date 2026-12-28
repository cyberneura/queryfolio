# SQL

Cmd+Enter (Ctrl+Enter) runs the statement under the cursor. Select several
statements to run them one by one, in order — every statement the selection
touches runs in full:

```
KILL 1382992;
KILL 1383560;
KILL 1383088;
```

The result tab lists each statement with its status (`ok` / `error` /
`cancelled` / `running` / `not run`), row count and error message, filling in as
each one finishes. If one fails, the run stops and asks whether to stop there or
ignore errors and run the rest. A run that started with Writable on stops if
Writable goes off — including by switching to another connection. Each
statement runs on its own connection, so a selection containing transaction or
session statements (`BEGIN`, `COMMIT`, `ROLLBACK`, `SET`, `LOCK`, temporary
tables) is refused: a `ROLLBACK` would not undo the statements before it. To run
statements in one transaction, switch the connection from **Auto** to **Manual**
above the editor and use its Commit / Rollback buttons. The `📝` Run and Log marker is not written back
for a multi-statement run.

`SELECT` without a `LIMIT` gets one appended automatically — 500 rows unless the
config sets `default_limit`. The result header says when that happened.

## Meta commands

psql-style shortcuts, translated to whichever catalog the engine uses:

```
\l          -- databases
\dt         -- tables
\dv         -- views
\d users    -- one table's columns and types
\d+ users   -- its definition: indexes, foreign keys, CREATE statement
```

`\d+` shows what the engine can tell about the table as it is defined. MySQL
returns the `SHOW CREATE TABLE` statement (indexes and foreign keys are in it).
SQLite returns the CREATE statements of the table, its indexes and triggers,
and one row per foreign key. PostgreSQL has no CREATE TABLE to return, so you
get one row per index and constraint (primary key, unique, foreign key, check)
with its definition, plus the foreign keys of other tables that point here.
For a view it is the view's query. The same thing is on the right-click menu of
a table in the TABLES pane ("Show definition"). It only reads the catalog, so
it works with Writable off.

Two more exist, but not everywhere: `\dn` (schemas) is PostgreSQL only, and
`\du` (roles) is PostgreSQL and MySQL. Asking an engine for one it does not
have returns an "unsupported meta command" error listing what it does support.

Switching database is `\c reporting` or `USE reporting` (MySQL and PostgreSQL).
Both rebuild the connection pool, so they take effect for every following
statement — sending `USE` as plain SQL would only affect one pooled connection
and would not stick.

## Reading

This page covers MySQL, PostgreSQL and SQLite, so the examples below stick to
syntax all three accept. Anything dialect-specific is marked as such.

```sql
SELECT * FROM users WHERE created_at >= '2026-08-01' ORDER BY created_at DESC;

SELECT status, count(*) AS n, sum(total) AS revenue
FROM orders
WHERE created_at >= '2026-08-01'
GROUP BY status
ORDER BY n DESC;

SELECT u.id, u.email, count(o.id) AS orders
FROM users u
LEFT JOIN orders o ON o.user_id = u.id
GROUP BY u.id, u.email
HAVING count(o.id) > 5
ORDER BY orders DESC;
```

Relative dates are where the three diverge:

```sql
-- PostgreSQL
SELECT * FROM users WHERE created_at >= now() - interval '7 days';
-- MySQL
SELECT * FROM users WHERE created_at >= now() - interval 7 day;
-- SQLite
SELECT * FROM users WHERE created_at >= datetime('now', '-7 days');
```

Window functions work on all three (MySQL 8, SQLite 3.25 and later):

```sql
-- Per-group ranking without a self-join
SELECT id, user_id, total,
       row_number() OVER (PARTITION BY user_id ORDER BY created_at DESC) AS n
FROM orders;

-- Latest row per group: rank first, filter outside
WITH ranked AS (
  SELECT *, row_number() OVER (PARTITION BY user_id ORDER BY created_at DESC) AS n
  FROM orders
)
SELECT * FROM ranked WHERE n = 1;
```

Counts per day. Truncating a timestamp to its date is dialect-specific, so the
grouping expression differs. Days with no rows are absent rather than zero;
filling them in needs a generated series, which each engine spells differently.

```sql
-- PostgreSQL
SELECT date_trunc('day', created_at)::date AS day, count(*) AS orders
FROM orders
WHERE created_at >= '2026-08-01'
GROUP BY day
ORDER BY day;
-- MySQL
SELECT date(created_at) AS day, count(*) AS orders
FROM orders
WHERE created_at >= '2026-08-01'
GROUP BY day
ORDER BY day;
-- SQLite (created_at stored as an ISO-8601 string)
SELECT date(created_at) AS day, count(*) AS orders
FROM orders
WHERE created_at >= '2026-08-01'
GROUP BY day
ORDER BY day;
```

## Understanding a slow query

```sql
EXPLAIN SELECT * FROM orders WHERE user_id = 42;
```

The Explain button runs this for you and can hand the plan to the AI for a
reading.

`EXPLAIN ANALYZE` really runs the statement it is explaining, so with Writable
off it is allowed for a read (`EXPLAIN ANALYZE SELECT …`) and refused when the
analysed statement writes. The Explain button takes only `SELECT` / `WITH` that
read. On PostgreSQL it uses `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)`, so the
query really runs; MySQL (`EXPLAIN FORMAT=JSON`) and SQLite (`EXPLAIN QUERY
PLAN`) only plan it.

## Run and log

Put a 📝 at the start of a line comment above a statement and running it writes
the result back into the file, right under the statement:

```sql
-- 📝 Step 1
SELECT id, rating_count FROM comics ORDER BY id LIMIT 3;

/* 🗒️ Step 1 2026-08-14 23:19:21
id	rating_count
187	1
340	0
339	0
*/
```

The text after 📝 becomes the heading, so a file can carry several labelled
steps. The result still appears in the table below as usual — the comment is a
copy, kept in the file so the next reader (or an AI agent) sees the query and
its output together.

Running the same statement again rewrites that one block instead of stacking a
new one, so the file holds the latest result and nothing older. If the statement
fails, the block holds `(error)` and the error message instead. The marker has
to be the first thing in the comment (`-- 📝 …`), and it has to sit in the run
of line comments directly above the statement — further comment lines may
follow it, but a blank line in between detaches it.

The log carries the whole result even though the table stops at the automatic
`LIMIT` (500 rows by default): a read-only statement that reached it is run once
more without the limit (up to 20,000 rows), always in a read-only transaction,
for the log. Results of more than
200 rows ask for confirmation before the write, since a large paste fills the
file. Declining still leaves the result in the table.

Add `out=<file name>` to the label to send the full result to a file in the
same folder as the query file instead, leaving only a pointer under the
statement:

```sql
-- 📝 All orders out=orders.tsv
SELECT * FROM orders;
```

`.csv` and `.json` names get CSV and JSON; anything else is TSV. The file takes
up to 1,000,000 rows.

## Editing results

With Writable on, a cell in the result grid can be edited in place when the
result carries enough key information to identify its row; Queryfolio generates
the `UPDATE`. Engines without that support hide the affordance.

## What is blocked, and why

With **Writable off** (the default) the leading keyword has to be one of
`SELECT`, `WITH`, `SHOW`, `DESCRIBE`, `EXPLAIN`, `PRAGMA`, `VALUES`, `TABLE`.
`CALL` is refused, because a procedure can write. Write-shaped variants are rejected even when they start that way: a
`WITH` whose body is an `INSERT`/`UPDATE`/`DELETE`, `SELECT … INTO`,
`EXPLAIN ANALYZE` of a statement that writes, and assignment-form `PRAGMA`.

`readonly: true` on a connection outranks the Writable switch and cannot be
turned off from the toolbar: the switch then shows a lock, and its Writable side
cannot be clicked.

Without `allow_dangerous_statements`, an `UPDATE` or `DELETE` with no `WHERE`,
and any `DROP` or `TRUNCATE`, are refused. To allow a single statement, write
`-- @allow_dangerous_statements` on the line directly above it. Either way they
still raise a confirmation dialog first. A `WHERE` anywhere in the statement counts, also one in
a subquery, so such a statement can still change every row.

On top of these checks, a statement that runs with Writable off or on a
`readonly: true` connection is put in a read-only transaction (SQLite:
`query_only`), so the database refuses a `SELECT` that calls a writing function
such as `nextval()`. On MySQL this does not cover the
Writable switch inside a Manual transaction. It is
still a guard against accidents, not a security boundary: use a read-only
database user when it matters.
