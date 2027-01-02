# What Queryfolio can do

Queryfolio is a SQL client for macOS and Windows. One app connects to MySQL, PostgreSQL, SQLite, DuckDB, SQL Server,
Redis, Elasticsearch and DynamoDB. This page shows what you can do with it. The screenshots use a small demo SQLite
database.

![Running a query with a parameter, following a foreign key and opening a row as a list](images/demo.gif)

- [One app for eight kinds of databases](#one-app-for-eight-kinds-of-databases)
- [Writing is off until you turn it on](#writing-is-off-until-you-turn-it-on)
- [Your queries are plain .sql files](#your-queries-are-plain-sql-files)
- [Fill in values with :name](#fill-in-values-with-name)
- [Try changes in a transaction, then Commit or Rollback](#try-changes-in-a-transaction-then-commit-or-rollback)
- [Edit, add, delete and duplicate rows, and see the SQL first](#edit-add-delete-and-duplicate-rows-and-see-the-sql-first)
- [Follow a foreign key from a cell](#follow-a-foreign-key-from-a-cell)
- [See one row as a list](#see-one-row-as-a-list)
- [Copy a result as a Markdown table or INSERT statements](#copy-a-result-as-a-markdown-table-or-insert-statements)
- [Get the result of a query back into the file (Run and Log)](#get-the-result-of-a-query-back-into-the-file-run-and-log)
- [Read an execution plan as a tree](#read-an-execution-plan-as-a-tree)
- [Ask Claude Code or Codex in the chat pane](#ask-claude-code-or-codex-in-the-chat-pane)
- [Update from the menu](#update-from-the-menu)

## One app for eight kinds of databases

![Connections in groups on the left, and a Redis file with one command per line open next to the tabs of a SQLite connection](images/connections.png)

MySQL, PostgreSQL, SQLite, DuckDB and SQL Server use the SQL editor. Redis takes one command per line
(`GET my-key`), Elasticsearch takes Kibana-Console-style requests (`GET /index/_search` with a JSON body), and
DynamoDB takes PartiQL. The editor, the help pane and the buttons change with the engine, and a feature an engine
does not have is hidden instead of shown as a button that does nothing.

Connections are written in one YAML file (`~/.config/queryfolio/config.yml`) and can be put in groups. They can
also be added in a form in the app, with **Test connection**. Passwords can stay out of the file: a
`password_command` such as `op read "op://..."` gets the password when the connection opens, and the whole file can
come from 1Password with `config_override_command`. SSH tunnels check the host key against `known_hosts`.

```yaml
servers:
  - group_name: production
    servers:
      - name: prod-postgres
        engine: postgres
        host: db.example.com
        user: readonly_user
        password_command: op read "op://Private/prod-db/password"
        readonly: true
```

## Writing is off until you turn it on

![An UPDATE is refused with "Read-only mode is on" because the toolbar switch is on Read-only](images/read-only.png)

The **Read-only | Writable** switch in the toolbar is on Read-only every time the app starts and every time you
switch to another connection. In Read-only, only statements that read are run; an `INSERT`, `UPDATE`, `DELETE` or
DDL statement is refused, also when it is hidden inside a `WITH`. Click **Writable** when you mean to write.

On top of that:

- A connection with `readonly: true` never writes. The switch is locked.
- `DROP`, `TRUNCATE`, and `UPDATE` / `DELETE` without `WHERE` run only on connections with
  `allow_dangerous_statements: true`, or with the line `-- @allow_dangerous_statements` directly above the
  statement (SQL engines), and always ask you first. Redis (`FLUSHALL` and others) and Elasticsearch (index
  deletion, `_delete_by_query` and others) have the same kind of guard.
- A `SELECT` without `LIMIT` gets `LIMIT 500` (`default_limit`), so a big table does not flood the window.

## Your queries are plain .sql files

![The FILES pane listing the query files of the shop connection, with revenue.sql open and its result below](images/query-files.png)

Each connection has its own folder of query files (`~/.config/queryfolio/sqlfiles/<folder>/`, where `<folder>` is the
connection's `folder_name`, or `<host>_<engine>_<schema>_<user>` when it has none). What you type
is saved as you type; there is no save step. Because they are plain files, you can keep them in Git, open them in
another editor, or grep them. The tabs you had open come back the next time you start the app.

Press Cmd+Enter to run the statement under the cursor. The editor completes table names and the columns of the
tables in the statement, and HISTORY keeps every statement you ran on the connection.

Other programs can hand you a query. `queryfolio write` writes a file into the connection's folder and opens it,
and `queryfolio open` opens existing files. In this example the `shop` connection has `folder_name: shop`:

```shell
queryfolio write shop monthly.sql "SELECT * FROM orders LIMIT 10;"
queryfolio open ~/.config/queryfolio/sqlfiles/shop/monthly.sql
```

## Fill in values with :name

![Running a statement with :status opens a dialog that asks for its value and shows :since, which is set in the file](images/parameters.png)

Write `:name` in a statement and Queryfolio fills in the value when it runs. Set a value in the file with a comment
line, or leave it out and Queryfolio asks for it in a dialog. The dialog remembers the last values for each file.

```sql
-- @set since = '2026-09-15'
SELECT * FROM orders WHERE ordered_at >= :since AND status = :status;
```

A value typed in the dialog is put in as a string, quoted for the database. Check **raw** to put it in as written
(a number, `NULL`, an expression). The history records the statement with the values filled in.

## Try changes in a transaction, then Commit or Rollback

![The editor toolbar in Manual mode with "transaction open", Commit and Rollback after an UPDATE](images/manual-transaction.png)

On MySQL, PostgreSQL and SQLite, click **Auto** above the editor to switch to **Manual**. A transaction starts, and
every statement you run on that connection runs in it. You can `UPDATE`, check the result with a `SELECT`, and then
click **Commit** or **Rollback**. Other sessions do not see the changes until you commit. Closing the last tab or
quitting while a transaction is open asks first, and rolls back by default.

## Edit, add, delete and duplicate rows, and see the SQL first

When a result comes from a `SELECT` on one table that includes the primary key (MySQL, PostgreSQL, SQLite), you can
change it in the grid with Writable on: type into a cell, press Delete to mark rows for deletion, or press Cmd+D to
add a copy of a row. The **+** button above the result adds an empty row, also when the table has no rows yet:
columns you do not touch show `(default)` and are left to the database. Right-click a cell or a selection > **Set to NULL** writes NULL; emptying a cell writes an
empty string. Nothing is sent yet. **Preview** shows the `UPDATE`, `DELETE` and `INSERT` statements, **Edit**
puts them in the editor, and **Submit** runs them all in one transaction. If a deletion would remove more than one
row, the whole Submit is rolled back.

You can run another `SELECT` to check a value first: a result tab with pending changes keeps them, and the new
result opens in its own tab. Closing or re-running the tab, or quitting, asks before the changes are discarded.

**Re-run** also asks when the connection has been switched to another database since the result was fetched, and
names both databases.

## Follow a foreign key from a cell

![The arrow in a customer_id cell opened the matching customer in a new result tab, and the SELECT was added to the file](images/foreign-key.png)

In the result of a `SELECT` on one table, a cell of a foreign key has a small arrow (or Cmd+click the cell). It runs
`SELECT * FROM <table> WHERE <column> = <value>` for the row it points to, in a new result tab. The statement is a
normal `SELECT`, so it works in Read-only and is kept in the history. MySQL, PostgreSQL and SQLite.

## See one row as a list

![A customer row shown as a column : value list beside the result](images/row-detail.png)

Select a row and press Space (or right-click it and choose **Show row**) to see it as a `column : value` list beside the result. ↑ and ↓ move to the previous
and next row, a box narrows the list by column name (useful for tables with many columns), and each value has a
copy button. JSON values are shown formatted.

## Copy a result as a Markdown table or INSERT statements

![The format menu in the result toolbar: TSV, CSV, JSON, Markdown and SQL INSERT](images/copy-formats.png)

Copy or Export a result as TSV, CSV, JSON, a Markdown table or SQL `INSERT` statements. Cmd+C on selected cells
uses the same format, so you can paste just those cells.

- **Markdown** is for pasting into GitHub, Slack or an AI chat. `|`, line breaks and `<` in a cell are escaped so the
  table does not break, and number columns are right-aligned.
- **SQL INSERT** (MySQL, PostgreSQL, SQLite, from a `SELECT` on one table) writes one `INSERT INTO ... VALUES ...;`
  per row, with names and values quoted for the database. The statements are not run.
- CSV is safe to open in a spreadsheet: cells that start like a formula are escaped.

Copy and Export fetch all the rows again when the statement only reads, so they are not cut at the auto `LIMIT`.

## Get the result of a query back into the file (Run and Log)

![The result of a query marked with -- 📝 written back into the file as a block comment under it](images/run-and-log.png)

Put `-- 📝 <label>` on the line above a statement. When you run it, the result is written into the same file as a
block comment under the statement. Run it again and the block is replaced. If the statement fails, the error message
is written there instead. Add `out=<name>.tsv` to the label to
write a large result to a file next to the query file instead.

This is how an AI agent that cannot reach your database gets real numbers: it writes the marked query, you look at
it and run it, and the agent reads the result from the file. The repository includes a
[skill](../skills/queryfolio/SKILL.md) that teaches agents to do this (see [Agent skill](../README.md#agent-skill)).

```sql
-- 📝 Sales by category
SELECT p.category, sum(i.quantity * i.unit_price) AS sales
FROM order_items i JOIN products p ON p.id = i.product_id
GROUP BY p.category ORDER BY sales DESC;

/* 🗒️ Sales by category 2026-12-19 23:37:09
category	sales
apparel	326400
kitchen	187200
stationery	98100
*/
```

## Read an execution plan as a tree

On PostgreSQL and MySQL, **Explain** opens the plan of the statement under the cursor as a tree you can fold. Each
node shows the operation, the table and index, and the estimated and actual rows; on PostgreSQL also the time and
buffers (it uses `EXPLAIN ANALYZE`, so the `SELECT` really runs). The node that takes the most time (or cost on
MySQL) is marked `heaviest`, and nodes whose row estimate is off by 10 times or more are marked `estimate off 10x+`.

## Ask Claude Code or Codex in the chat pane

With `agent: { provider: claude }` (or `codex`) in the config, the chat pane talks to the Claude Code or Codex you
already use, with its own login (no API key in Queryfolio). The agent works in the connection's folder of query
files, knows which file is open and the statement at the cursor, and edits the file directly; the editor shows the
change. It also knows how Queryfolio works, so you can ask it how to set up a connection. It is off until you set it
up. See [agent-chat.md](agent-chat.md).

There are also built-in AI features that use the OpenAI API (an API key in the config): SQL from a sentence, **Fix
with AI** on an error, and explaining a plan or a statement. The SQL they write is put in the editor and never run
by itself. They are off until you add the key.

## Update from the menu

**Check for Updates…** (the application menu on macOS, Help on Windows) looks for a newer release only when you
choose it. If there is one, **Install and Restart** downloads it, checks its signature, installs it and restarts
Queryfolio with the tabs you had open. While a manual transaction is open the update waits, because restarting
would roll it back.
