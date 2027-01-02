# Queryfolio

SQL client desktop app. A lightweight, multi-purpose SQL GUI client.

Website: https://www.cyberneura.com/app/queryfolio

One app for several database engines: **MySQL / PostgreSQL / SQLite / DuckDB / Microsoft SQL Server** on the SQL side,
plus **Redis / Elasticsearch / DynamoDB**. The editor language and the unit of execution switch
per engine, and each engine declares what it supports, so features it lacks are hidden from the
UI rather than left as dead buttons.

https://github.com/user-attachments/assets/90439816-49c8-4ebd-a068-b102cfe9c7aa

![Running a query with a parameter, following a foreign key and opening a row as a list](docs/images/demo.gif)

## What it can do

**[See every feature with screenshots →](docs/features.md)**

- **Eight kinds of databases in one app.** MySQL, PostgreSQL, SQLite, DuckDB and SQL Server in the SQL editor;
  Redis, Elasticsearch and DynamoDB with their own editors. Connections live in one YAML file, and passwords can
  come from 1Password.
- **Writing is off until you turn it on.** Every launch starts in Read-only. `DROP`, `TRUNCATE` and `UPDATE` /
  `DELETE` without `WHERE` need a per-connection setting or a marker comment above the statement, and always ask
  first. `SELECT`s get an automatic `LIMIT`.
- **Queries are plain .sql files**, one folder per connection, saved as you type. `queryfolio write` / `open` let
  other tools hand you a query.
- **`:name` parameters** filled from `-- @set` lines or asked for in a dialog.
- **Manual transactions.** Switch to Manual, run your changes, then Commit or Rollback.
- **Change rows in the grid** (edit, add, delete, duplicate), see the SQL first, and submit it in one transaction.
- **Follow a foreign key** from a cell, and **see one row as a list**.
- **Copy as a Markdown table or SQL `INSERT`** statements.
- **Run and Log.** Mark a query with `-- 📝` and its result is written back into the file, so an AI agent can read it.
- **Claude Code or Codex in the chat pane** (off until you set it up), and OpenAI-based SQL help.

## Who it's for / goal

Queryfolio is built as its developer's own everyday SQL client: one app for the MySQL /
PostgreSQL / SQLite / DuckDB / SQL Server / Redis / Elasticsearch / DynamoDB connections used
at work, with guards that make it hard to change data by accident. **The goal is to make that
personal workflow comfortable**, not to grow a user base. Others are welcome to use it, but
features are added when they help this workflow.

What this means in practice:

- A feature request is judged by "does it make the developer's own day-to-day database work
  faster or safer?", not by what other SQL clients offer or by what might attract users.
- Work that mainly serves new users (the Windows build, the product page, wider distribution)
  is low priority. The Windows build is kept because it is cheap to keep building.
- Release download counts, stars and product-page traffic are not tracked as success numbers.
  The measure is whether the developer keeps reaching for Queryfolio instead of other clients,
  and whether the safety guards (readonly / Writable, dangerous-statement checks) keep doing
  their job. Check both with `queryfolio --stats`, which counts the local query history
  (see [Usage numbers from the query history](#usage-numbers-from-the-query-history)).

## Features

- MySQL / PostgreSQL / SQLite support (via sqlx)
- Redis support (`engine: redis`): one command per line (`GET my-key`, `MGET a b c`) with syntax highlighting, a read-only command whitelist while the Writable switch is off, and guards for destructive commands (`FLUSHALL` etc.)
- Elasticsearch support (`engine: elasticsearch`): Kibana-Console-style request blocks (`GET /index/_search` + JSON body, NDJSON `_bulk`), hits rendered as a table, an index browser with mapping fields, and guards for destructive requests (index deletion, `_delete_by_query` etc.)
- DuckDB support (`engine: duckdb`): a local-file SQL engine (like the SQLite support) with the full SQL feature set (meta commands, EXPLAIN, auto LIMIT incl. `FROM`-first queries)
- DynamoDB support (`engine: dynamodb`): PartiQL statements in the SQL editor, a table browser with key attributes, AWS credentials via static keys / `aws_profile` / the default chain, and the same read-only / dangerous guards
- Microsoft SQL Server support (`engine: mssql`, via tiberius): T-SQL with the same meta commands, schema browser and guards; auto LIMIT becomes `TOP (n)`, `EXPLAIN` becomes the estimated plan (`SET SHOWPLAN_ALL`), `ssl_mode` / `tls` / `ssl_root_cert` work as for MySQL / PostgreSQL
- SSH tunnel with known_hosts verification
- Connection config in YAML, compatible with the sql-agent-mcp-server format
  - Secrets can stay in 1Password: the config YAML is fetched lazily via a getter command like `op document get` or `op read "op://..."`, and can be edited in the app and saved back ([setup](#keeping-the-config-in-1password))
  - Per-connection `password_command`: fetch a password when that connection is opened (e.g. AWS RDS IAM auth tokens), refreshed automatically when an expired token is rejected (PostgreSQL / MySQL)
- Settings window (Config → Settings…, Cmd/Ctrl+,): edit `default_limit`, `sqlfiles_dir`, `config_override_command` and the AI settings in a form. Values that `config_override_command` provides (for example an API key kept in 1Password) are read-only there and are never written into config.yml, and API keys are never displayed. Saving rewrites the file (comments are removed after you confirm; the previous file is kept as `config.yml.bak`), so **Edit config.yml** stays available for hand-written YAML
- Connection editor (pencil button in CONNECTIONS, or right-click a connection): add / edit / duplicate / delete connections and groups in a form that shows only the fields of the chosen engine, with **Test connection** (connects without saving). Passwords are never displayed; use `password_command` (e.g. 1Password `op read`) or enter one directly. Read-only when `config_override_command` provides `servers`
- Query files per connection, auto-saved (`~/.config/queryfolio/sqlfiles/<folder>/*.sql`, where `<folder>` is `folder_name` or `<host>_<engine>_<schema>_<user>`). Files are saved a second after you stop typing, and before the app quits or restarts for an update; when one cannot be saved, or was changed outside Queryfolio at the same place, quitting names it and asks first
- CodeMirror 6 SQL editor with per-engine dialect, statement highlighting, Cmd+Enter to run the statement under the cursor (or each selected statement in turn), and schema-based autocompletion (Tab or Enter accepts a suggestion): table names after `FROM` / `JOIN` / `UPDATE` / `INTO`, the columns of the tables the statement references without typing a qualifier, and columns after `alias.` / `table.` / `schema.table.` (names resolve case-insensitively). The candidates of a connection you have used before are available as soon as you switch back to it, and they are re-fetched after a `CREATE` / `ALTER` / `DROP` / `RENAME` you run (for changes made elsewhere, use the reload button of the TABLES pane)
- Each editor tab keeps its undo history, cursor, selection and scroll position while you work in another one (until the tab is closed or the app quits)
- **Manual transactions** (MySQL / PostgreSQL / SQLite): switch a connection from **Auto** to **Manual** in the editor toolbar and Queryfolio sends BEGIN on one connection it keeps for you. Every statement you run on that connection (single statements, multi-statement runs, Copy / Export re-fetches) then runs in that transaction, so you can `UPDATE`, check the result with `SELECT`, and **Commit** or **Rollback** from the toolbar (a new transaction starts right away; click **Manual** to go back to Auto, which rolls back). Other sessions — including Queryfolio's own process list, completion and AI chat — do not see the changes until you commit. Closing the connection's last tab, reloading the config or quitting asks first and rolls back by default; while a transaction is open, switching the database and cell edits are refused. In **Auto**, a single `BEGIN` / `START TRANSACTION` / `COMMIT` / `ROLLBACK` / `SAVEPOINT` / session `SET` / `LOCK` is not run (each statement takes a pooled connection of its own, so it would only affect whichever connection it landed on) and you are pointed to Manual instead; `SET GLOBAL` / `SET PERSIST` still run. Inside Manual, end the transaction with the toolbar buttons rather than a typed `COMMIT` / `ROLLBACK` (`SAVEPOINT` / `ROLLBACK TO` are fine). Run one statement at a time inside Manual (selecting several runs them one by one). Engine notes: MySQL commits implicitly on DDL and `LOCK TABLES` (what came before is committed; later statements go into a new transaction), SQLite's `INSERT OR ROLLBACK` / `RAISE(ROLLBACK)` roll the whole transaction back (the error says so and a new one starts), and on PostgreSQL a failed statement fails the transaction until you roll back (to a savepoint) — Commit then reports "Not committed"
- Named query parameters (MySQL / PostgreSQL / SQLite / DuckDB / SQL Server): write `:name` in a statement and its value is filled in when it runs. Define values in the query file with a comment line `-- @set name = <SQL>` (inserted as written, e.g. `-- @set since = '2026-01-01'`, `-- @set user_id = 42`; the last definition above the statement wins, otherwise the first one in the file), and anything not defined is asked for in a dialog when you run — **typed values are inserted as string literals** (quoted and escaped for the engine); check **raw** to insert the text as written (a number, `NULL`, an expression). The dialog remembers the last values per query file. Placeholders inside strings, comments and quoted identifiers, `::type` casts and `:=` are left alone. The filled-in statement is what runs (the readonly / dangerous guards and auto LIMIT apply to it) and what the history records; the editor keeps `:name`
- The tabs of the last session are reopened at launch: the query files that were open when the app quit come back in the same order, with the same tab active. Only the files are opened — only the connection of the tab that is shown connects (none when the launch names a file to open: that file is shown instead), the others wait until you use one of their tabs, and Writable, manual transactions and result tabs are not restored. Tabs whose file or connection no longer exists are skipped. The list (connection names and file names only) is kept on this machine, not in `config.yml`; turn it off in Settings > Startup
- SQL formatting for SELECT, WITH (CTEs), UPDATE, DELETE and INSERT statements (conservative: unsupported or unfinished statements, statements with `--` line comments, and text it cannot lay out safely — backslashes in strings, dollar-quoted strings, `:name` parameters, prefixed literals such as `X'..'` — are left untouched; keywords are uppercased, names are never changed)
- Schema browser (TABLES pane) with lazy-loaded columns. Right-click a table > Show definition runs `\d+` for it and puts its indexes, foreign keys and CREATE statement in a result tab (read-only, works with Writable off). When a MySQL / PostgreSQL / SQL Server connection has no database set, the pane lists the databases (SCHEMAS) first and shows the tables of the one you pick
- Dump a database or a table (MySQL / PostgreSQL): right-click a table or database in the TABLES pane (or use the download button in its header). Queryfolio runs your `mysqldump` / `pg_dump` with the connection's host, user, TLS settings and SSH tunnel filled in, finds the binary for you (PATH, Homebrew's keg-only `mysql-client` / `libpq`, Postgres.app, MySQL Workbench; the newest `pg_dump` first, since it must not be older than the server), and offers the common options (structure / data, `--single-transaction`, routines, DROP statements, owners, plain or custom archive) plus free-form extra arguments. The password is never put on the command line (an option file readable only by you for mysqldump, `PGPASSWORD` in the child's environment for pg_dump), and a failed or cancelled dump leaves no half-written file
- Results in tabs with pinning, a cell inspector, and copy / export as CSV / TSV / JSON (formula-injection safe) or as a Markdown table (GitHub Flavored Markdown, for pasting into GitHub, Taskshoot, Slack or an AI chat: `|`, line breaks and `<` in a cell are escaped so the table does not break, numeric columns are right-aligned, and a cell selection copied with Cmd+C becomes a table of just those cells)
- Add, delete and duplicate rows from the result grid (MySQL / PostgreSQL / SQLite, the same results as cell editing: a single-table SELECT that includes the primary key, with Writable on). Select rows and press Delete (or right-click > Delete rows) to mark them for deletion (struck through in red; press again or Restore to unmark), or press Cmd+D / Ctrl+D (right-click > Duplicate rows) to add a copy of each at the end of the grid (green). A duplicated row starts with its primary key empty — left empty, the column is not inserted so auto-increment / defaults fill it — and every cell can be typed into. The **+** button of the result toolbar (or right-click a row > Add row) adds an empty row instead, also to a result without any rows: a column you do not touch shows `(default)` and is left out of the `INSERT`, so the database fills it in (a row without any value is not submitted; right-click a cell > **Use the column's default** takes a value back). To write a NULL, right-click a cell (or a selection of cells) > **Set to NULL**; an emptied cell is an empty string, and the typed text `NULL` stays text. Deletions, new rows and cell edits share the pending bar: **Preview** shows the `DELETE ... WHERE <primary key> = ...` / `UPDATE` / `INSERT INTO ... (...) VALUES (...)` statements, **Edit** pastes them into the editor, **Submit** runs them in one transaction (deletions first, then updates, then inserts) and re-runs the query. A row marked for deletion cannot be edited, and its pending cell edits are dropped. A deletion that would remove more than one row rolls the whole Submit back (except on MySQL tables without transactions, such as MyISAM, which keep what already ran). On SQLite the copy is inserted with `INSERT OR ABORT`, so a table's `ON CONFLICT REPLACE` cannot replace the original row. Up to 100 new rows can be pending. A result tab with pending changes is not reused by the next query (its result opens in a new tab), and closing the tab, Re-run, reloading the config and quitting ask before the changes are discarded. Known limits: rows whose primary key is binary (shown as `base64:` text) cannot be deleted or edited, and a copied binary value or a PostgreSQL array has to be typed in before the row can be inserted; a JSON column holding a bare scalar is copied as the plain value; results that contain only primary key columns are not editable. While a manual transaction is open, Submit is refused like cell edits
- Follow a foreign key from a result cell (MySQL / PostgreSQL / SQLite): in the result of a single-table SELECT, the cells of single-column foreign keys get a small arrow (or Cmd+click / Ctrl+click the cell) that runs `SELECT * FROM <referenced table> WHERE <referenced column> = <value>` in a new result tab. The statement is also pasted into the editor and kept in the history, it is a plain SELECT (works with Writable off, auto LIMIT applies), and the foreign keys are read from the catalog once per table. Composite foreign keys, NULL cells, DuckDB and SQL Server get no arrow
- Copy / export the rows of a single-table SELECT as **SQL INSERT** statements (MySQL / PostgreSQL / SQLite): pick `SQL INSERT` in the format selector, and Copy, Export (`.sql`) or Cmd+C of a cell selection write one `INSERT INTO <table> (...) VALUES (...);` per row, with identifiers and values quoted for the engine (NULL, numbers, booleans, strings with quotes, dates as strings, JSON as its text). Only the rows shown (after filtering) and, for Cmd+C, only the selected columns are written. The statements are never executed. The format is disabled for results the table cannot be told from (JOIN, aggregates, aliases, expressions) and not offered for other engines. Known limits (the result carries values, not column types): binary values that are not UTF-8 are written as their `base64:` text, a JSON column holding a bare scalar (`"hello"`, `123`, JSON `null`) is written as the plain value or `NULL` rather than as JSON, generated columns are included like any other column, and on PostgreSQL a result with an array value (an ARRAY column or a JSON array — they cannot be told apart) is refused with the column named — edit the statements before running them where that matters
- Filter the fetched rows of a result without re-running the query: the magnifier button in the result toolbar or Cmd+F (Ctrl+F) while the result has the focus. Every word you type has to appear in some cell of the row (case-insensitive); the count becomes "N of M rows", and sorting, cell selection, cell edits, Copy and Export work on the rows shown. Esc or a re-run clears it
- Row detail panel: select a row (or a cell) and press Space, or right-click a row > Show row, to see that row as a vertical `column : value` list beside the result. ↑ / ↓ move to the previous / next row in the order on screen (after sorting and filtering), the panel can be narrowed by column name (handy for tables with dozens of columns), every value has a copy button, **Copy TSV** copies the columns shown as `column<TAB>value` lines, and JSON values are pretty-printed. Display only — edit cells in the grid. Esc or Space closes it
- Execution plan tree for **Explain** (PostgreSQL / MySQL): the plan opens as a folding tree instead of one JSON cell. Each node shows the operation, table / index, estimated and actual rows (× loops), time and buffers on PostgreSQL (`EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)`), and access type, key, rows examined and cost on MySQL (`EXPLAIN FORMAT=JSON`). The node with the largest self time (PostgreSQL) / own cost (MySQL) is marked `heaviest`, and nodes whose row estimate is off by 10x or more are marked `estimate off 10x+`. **Tree / Table** in the result toolbar switches back to the raw result. A hand-typed `EXPLAIN (FORMAT JSON) ...` gets the tree too; text plans and other engines keep the table
- Query cancellation while running
- Per-connection query history (searchable, stored locally with restrictive file permissions)
- psql-style meta commands (`\l` `\dt` `\dv` `\dn` `\du` `\d [table]`) translated to catalog queries, with MySQL / SQLite equivalents where possible. `\d+ <table>` shows a table's definition (MySQL / PostgreSQL / SQLite / DuckDB): the indexes and foreign keys, and the CREATE statement where the engine has one (PostgreSQL lists each index and constraint with its definition instead)
- `\c <database>` (or `USE <database>`) switches the active database of the connection (MySQL / PostgreSQL). The pool is rebuilt, and the database selector, schema browser, and SQL completion follow. Both are connection state changes rather than statements, so they work with the Writable switch off
- `readonly: true` per connection rejects write statements (INSERT / UPDATE / DELETE / DDL, including CTE-wrapped DML) as a safety guard
- TLS for MySQL / PostgreSQL: `tls: true` requires an encrypted connection **and verifies the server certificate** (`verify-full`); `ssl_mode` (`disable` / `prefer` / `require` / `verify-ca` / `verify-full`) and `ssl_root_cert` give finer control. **Without either, the driver default (`prefer`) applies: it falls back to plaintext when TLS cannot be negotiated and does not verify the certificate** — hover a connection to see its `TLS` value in the details tooltip
- Auto `LIMIT` for SELECTs without one (`default_limit`, default 500)
- OS notification when a long query finishes while Queryfolio is in the background (`notify_long_query_seconds`, default 20 seconds, 0 = off; also in Settings). The notification shows only the connection name, the outcome, the row count and the time — never the SQL or result values. Coming back to the window selects that result tab
- AI features (OpenAI): SQL generation from natural language, Fix with AI on query errors, EXPLAIN plan analysis with index suggestions, and explanation of selected SQL. Generated SQL is inserted into the editor, never auto-executed. Only the schema (table / column names), engine dialect, statements, and plans are sent — never query results
- AI chat pane (right side, toggled from the toolbar): ask about your data in a conversation. The assistant can run SQL itself to look things up, through a **read-only guard** that ignores the Writable switch (`CALL`, `PRAGMA`, multi-statement input, and anything but read statements are rejected), and every query it ran is shown with the answer. **On DuckDB connections the assistant does not run queries** (DuckDB's table functions such as `read_text` / `read_csv` read any local file, and the rows would go to the AI provider), so it answers from the schema and gives you SQL to run. On top of that check, the database enforces read-only itself (`BEGIN READ ONLY` on PostgreSQL / MySQL, `PRAGMA query_only` on SQLite), so a `SELECT` that calls a side-effecting function such as `nextval()` is refused by the server too. Enforcement covers non-temporary objects; temp tables are exempt on both PostgreSQL and MySQL, MySQL DDL escapes the transaction via implicit commit (the statement whitelist is what stops it there), writes to *other* systems (`dblink` and the like) are out of reach, and the assistant can read everything the connection can — use read-only credentials when that matters. Code blocks have Copy / Insert buttons; rows it read are sent back to the model as tool results, so keep the pane closed when that is not acceptable
- **Agent chat** (Claude Code / Codex, optional): with `agent: { provider: claude }` (or `codex`) in the config, the Chat pane talks to the coding agent you already have installed, using its own login (your subscription — no API key in Queryfolio). The agent runs in the connection's query file folder (or a directory you set, such as a clone of your application's repository), is told which query file is open and the statement at the cursor, and edits the file directly; the editor picks the change up. It knows the [Queryfolio skill](#agent-skill) without installing it, so you can ask it how to connect to a database or how to use the app, and it marks the queries it writes for Run and Log and reads the results you get by running them. Tool approvals appear in the pane (file edits are accepted automatically by default, commands always ask), messages sent while it works are queued, and code blocks have Copy / Insert buttons. The **AI** field above the editor hands its instruction to the same agent (file edits only) and shows the reply as a notification. Details: [docs/agent-chat.md](docs/agent-chat.md)
- Process list pane (MySQL / PostgreSQL; **Processes** button left of Chat in the toolbar, or right of Re-run in the results pane): shows `SHOW FULL PROCESSLIST` / `pg_stat_activity` with the longest-running active processes on top. Idle connections (MySQL `Sleep`, PostgreSQL `idle` and background processes) are hidden unless "Show idle" is checked; click a row to see all of its columns and the full statement. A session waiting for a lock shows **blocked by** with the ids of the sessions it waits behind (the holders; on PostgreSQL also sessions queued ahead of it, and a prepared transaction is named as such), and those show **blocking N** (PostgreSQL: `pg_blocking_pids`; MySQL 8.0+: InnoDB row locks from `performance_schema.data_lock_waits` when it can be read — not on MariaDB / 5.7, and not metadata locks); the details link to the other end, and an idle session that blocks someone is listed even when idle ones are hidden. It uses another pooled connection, so it can be opened while a query is still running on the same connection. Right-click a row (or use the buttons in its details) to **Cancel query** (MySQL `KILL QUERY` / PostgreSQL `pg_cancel_backend`) or **Kill** the connection (`KILL` / `pg_terminate_backend`) of another session, after a confirmation that shows its user, host, database, elapsed time and statement. These need the Writable switch and are not available on `readonly: true` connections; permission errors from the server are shown as they are. It shares the chat pane's place (opening one closes the other) but keeps its own width
- Filter the CONNECTIONS and FILES panes: click the magnifier in the pane header and type. Connections match by name, description, group, or engine; files by name. Space-separated words must all match (case-insensitive). Enter opens the first match, Esc closes the filter
- Resizable panes: drag the dividers between the sidebars, editor, and results; sizes are persisted across restarts
- Window size / position restored across restarts
- Open a saved query file by path from a `queryfolio://open/<path>` URL or the `queryfolio open <path> [<path> ...]` CLI subcommand (several files at once, each in its own tab) (restricted to files under the query files directory; reuses the running window)
- Write and open a query file from the CLI with `queryfolio write <connection> <file-name> [content]` (content can also be piped in on stdin) — for AI agents that prepare a query for review
- **Check for Updates…** (application menu on macOS, Help menu on Windows): downloads the new version, verifies its signature, installs it and restarts, only when you choose it and agree
- Inspect the configuration without launching the app: `queryfolio --help`, `queryfolio --version`, `queryfolio --list-servers` (`queryfolio --license` prints the third-party licenses)

## Setup

```shell
git submodule update --init   # the shared chat engine (vendor/beckwell-ai-chat)
pnpm install
pnpm tauri dev
```

## Configuration

Everything lives in one file: `~/.config/queryfolio/config.yml` (see `config.example.yaml`). Connections are written under `servers`, and any key can be overridden from an external source with `config_override_command`:

> 📖 **See [docs/settings.md](docs/settings.md) for the full settings reference** — every key, SSH tunnel modes, groups, templates, `config_override_command`, AI, and more.

```yaml
# Inline (entry format is sql-agent-mcp-server compatible)
servers:
  - name: dev-postgres
    engine: postgres
    host: localhost
    readonly: true   # optional: reject write statements on this connection
    ...

# Servers can be grouped for the connections list (queryfolio extension).
# Group entries and plain servers can be mixed; order is preserved.
# servers:
#   - group_name: production
#     servers:
#       - name: prod-main
#         ...
#   - name: ungrouped-db
#     ...

# Optional: run a command whose stdout is YAML, and merge it over this file.
# Mappings are merged recursively; scalars and lists (including servers)
# are replaced wholesale. Any key can be overridden this way.
# config_override_command: op document get queryfolio-config --vault development
# Optional: save that YAML back from the app (the command gets it on stdin).
# config_override_write_command: op document edit queryfolio-config --vault development -

# Optional
sqlfiles_dir: ~/queries
default_limit: 500   # auto-appended to SELECTs without LIMIT (0 = disabled)
notify_long_query_seconds: 20   # OS notification for queries this long, only while the window is in the background (0 = off)

# Optional: AI SQL generation (OpenAI)
ai:
  provider: openai   # only openai is supported for now
  api_key: sk-your-api-key
  model: gpt-6-luna     # optional (default: gpt-6-luna)
  base_url: https://api.openai.com/v1  # optional (for OpenAI-compatible APIs)
```

### Keeping the config in 1Password

Put your connections and API keys in a 1Password Document item, and Queryfolio reads them at launch and can save your edits back:

```shell
# Once: store your YAML (servers:, ai:, ...) as a Document item
op document create override.yaml --title queryfolio-config --vault development
rm override.yaml   # it holds your secrets in plain text
```

```yaml
# ~/.config/queryfolio/config.yml
config_override_command: op document get queryfolio-config --vault development
config_override_write_command: op document edit queryfolio-config --vault development -
```

Then edit it with **Config → Edit override config yaml**. Without `config_override_write_command`, the same window is copy only.

If the YAML is in a *field* that you read with `op read "op://..."`, saving needs a small script, because the 1Password CLI has no command that writes a field from stdin. A ready-to-copy script is in [docs/settings.md](docs/settings.md#saving-the-override-yaml-from-the-app-config_override_write_command).

The `ai:` section can live at the top level of the local config file, or at the top level of the YAML fetched by `config_override_command`. The fetched YAML wins (that is just the merge result) — so the API key can stay in 1Password together with the connection secrets.

The `QUERYFOLIO_CONFIG_YAML` environment variable overrides the whole config file (for development; GUI apps launched from Finder do not inherit shell env vars).

## Opening files by URL / CLI

A saved query file can be opened by path, from either a URL scheme or a CLI subcommand. Both go through the same router and reuse the already-running window.

```shell
# URL scheme (absolute path; the leading slash of the path doubles the slash after the scheme)
open "queryfolio://open//Users/me/.config/queryfolio/sqlfiles/reporting/monthly.sql"

# CLI subcommand
queryfolio open /Users/me/.config/queryfolio/sqlfiles/reporting/monthly.sql

# several files in one call (they may belong to different connections)
queryfolio open /Users/me/.config/queryfolio/sqlfiles/prod/a.sql \
  /Users/me/.config/queryfolio/sqlfiles/prod/b.sql \
  /Users/me/.config/queryfolio/sqlfiles/reporting/c.sql
```

`queryfolio open` takes any number of paths. They open as tabs in the given order and the last one becomes the active tab. Each path is validated on its own: the valid ones open, and each rejected one is reported with a toast that names the path (one bad path does not stop the rest).

Only files directly under a connection folder inside the query files directory (`sqlfiles_dir`) can be opened. Paths outside that directory, unknown folders, files without the connection engine's query file extension (`.sql`, or `.redis` / `.es` for those engines), anything that is not a regular file, and `..` traversal are rejected. The connection that owns the folder is selected automatically and the file is opened in a new editor tab.

### Installing the `queryfolio` command (macOS)

Choose **Queryfolio › Install Command Line Tools…** in the menu bar. It links
`/usr/local/bin/queryfolio` to the executable inside the app (asking for an administrator
password when `/usr/local/bin` is not writable), so `queryfolio` works from any terminal.
Run it again after moving the app; an existing file at that path that is not a symlink is
left alone and reported.

Launched through that link, `queryfolio` does what was asked (printing, or writing the file)
in the terminal and then hands the window part to macOS, so the app does not stay tied to
the terminal. Without the link, call the executable inside the bundle:
`/Applications/Queryfolio.app/Contents/MacOS/queryfolio`.

### Writing a query file from the CLI

`write` takes a connection name and a file name instead of a path, so the query files directory and the connection's folder name do not have to be known by the caller. The content can be given as the third argument or piped in on stdin. This is mainly meant for AI agents that prepare a query for a human to review and run.

```shell
# Content as an argument
queryfolio write reporting monthly.sql "SELECT * FROM orders LIMIT 10;"

# Content on stdin
echo "SELECT * FROM orders LIMIT 10;" | queryfolio write reporting monthly.sql

# No content: create the file if it does not exist yet, then open it
queryfolio write reporting monthly.sql
```

- The connection name is the `name` of a server in the config; the file gets the connection engine's extension (`.sql` / `.redis` / `.es`) if it is missing, and the connection's folder is created if needed.
- Content is written only when it is actually given. An **empty** stdin is treated as "no content" so that a GUI launch (`open -a Queryfolio --args write ...`, whose stdin is `/dev/null`) cannot silently blank an existing file. Existing content is otherwise overwritten.
- The file is written by the process you launch, before the running window is asked to open it — stdin cannot be forwarded to an already-running instance. If writing fails (unknown connection, invalid name, stdin larger than 10 MiB, I/O error), the reason is printed to stderr and the command exits non-zero without opening anything.
- `write` is **CLI-only**: there is no `queryfolio://write/...` URL. A web page can make the browser open a `queryfolio://` URL, and dropping arbitrary SQL into the query files directory that way would be a trap waiting for the next person who runs it.

### Inspecting the configuration from the CLI

These options print to stdout and exit without launching the app or touching an already-running window.

```shell
queryfolio --help           # usage, including the open / write subcommands
queryfolio --version
queryfolio --license        # licenses of the bundled third-party libraries
queryfolio --list-servers   # the configured connections
queryfolio --stats          # weekly usage numbers from the query history
```

`--list-servers` prints the resolved query files directory, then one row per connection: name, engine, host, port, user, database, TLS, whether an SSH tunnel is used, and the query file folder. **Passwords and SSH keys or passphrases are never printed** — the row is built from the same non-secret projection (`ConnectionInfo`) that is handed to the frontend.

The TLS column shows the effective mode for mysql / postgres / redis (`disable` / `prefer` / `require` / `verify-ca` / `verify-full`) rather than a yes/no, because the default `prefer` falls back to plaintext without verifying the certificate; collapsing it into "enabled" would hide that. Other engines show the `tls` flag as `on` / `off`. A connection shows `invalid` when it cannot connect at all with the setting it has: an unresolvable `engine`, an unsupported `ssl_mode` on mysql / postgres, or an `ssl_root_cert` combined with a mode that does not verify it (`disable` / `prefer` / `require`, including the `prefer` you get by leaving `ssl_mode` out) — that combination is rejected rather than silently ignored. Whether the certificate file exists is not checked here. An unsupported `ssl_mode` on an engine that never reads it (elasticsearch / sqlite / duckdb / dynamodb) is not reported as `invalid`, because those connections work — `invalid` means "this will not connect", not "there is a stray value in the config". A dynamodb connection without a `host` shows the scheme the AWS SDK will actually use: `host` / `port` / `tls` there override the endpoint for dynamodb-local, and without that override the SDK resolves the regional endpoint over HTTPS unless `AWS_ENDPOINT_URL_DYNAMODB` / `AWS_ENDPOINT_URL` point somewhere else (both are honoured here, as is `AWS_IGNORE_CONFIGURED_ENDPOINT_URLS`). An `endpoint_url` set in `~/.aws/config` rather than in the environment is not read, so such a connection is shown as `on`.

### Usage numbers from the query history

`queryfolio --stats [--weeks N]` reads the local query history (`~/.config/queryfolio/history/*.jsonl`) and prints one row per week (Monday to Sunday, newest first, 8 weeks unless `--weeks` says otherwise, up to 520) and a total:

```text
WEEK OF     RUNS  FAILED  READONLY STOPS  DANGEROUS STOPS  DAYS  CONNECTIONS
2026-10-19    42       3               2                1     4  3 (mysql 1, postgres 2)
```

- RUNS counts every execution; FAILED excludes the statements that a guard stopped.
- READONLY STOPS / DANGEROUS STOPS count the statements the read-only guard (config `readonly`, the Writable switch) and the dangerous-statement guard refused to run. These are recorded from 0.12.0 on; earlier stops are in FAILED.
- The numbers cover what is in the query history, that is the statements run from the editor. Queries the AI assistant runs in the chat pane (and the ones its guard refuses) are shown in the chat but not written to the history, so they are not counted.
- DAYS and CONNECTIONS count the days and connections with at least one execution; connections are broken down by engine (`unknown` for a history file whose connection is no longer configured).

Only numbers are printed — no SQL, no connection names, no hosts — so the output can be pasted as is. Nothing is sent anywhere; the history stays on the machine.

The USER column shows `(hidden)` for dynamodb, because that `user` is the AWS access key ID rather than a database user name. It is deliberately not the same as `-` (not configured): a connection using static keys and one falling back to `aws_profile` or the default credential chain are different things to know about.

The config is read the same way the app reads it, including `config_override_command`, so this also works when the connections come from an external command rather than from `config.yml`.

On Windows the release build is linked as a GUI application and has no console of its own, so these commands attach to the console of the process that started them before printing. Redirecting to a file or a pipe works as usual.

Two consequences of that remain, and they are deliberate rather than oversights: because the shell does not wait for a GUI-subsystem program, in an interactive `cmd.exe` or PowerShell session the output can arrive after the prompt has already been redrawn, and `%ERRORLEVEL%` / `$LASTEXITCODE` will not carry the exit code of the option you ran. Removing them would mean shipping a second, console-subsystem executable in the installer, which puts a console window on every GUI launch. Use `Start-Process -Wait queryfolio -ArgumentList '--list-servers'` when you need the shell to wait.

On macOS, use the installed `queryfolio` command (see above) or call the binary inside the bundle — `open -a Queryfolio --args --list-servers` does not give you the output back:

```shell
/Applications/Queryfolio.app/Contents/MacOS/queryfolio --list-servers
```

An option is only recognised before a subcommand, so `queryfolio write conn a.sql "-- help"` writes that content instead of printing the help.

## Agent skill

The repository ships a skill that teaches an AI coding agent how to use and configure
Queryfolio — connecting to each engine, TLS and SSH tunnels, what the app can do, what to write
per engine, the files on disk, the CLI above, and the `-- 📝` **Run and Log** marker, which is how an agent gets the result of a
query it cannot run itself: it writes the marked SQL, you run it in Queryfolio, and the result
is written back into the same file as a block comment for the agent to read.

| Skill | What it covers |
|---|---|
| [`queryfolio`](skills/queryfolio/SKILL.md) | A short entry page (Run and Log, rules for agents) and `references/` by topic: connections, secrets / TLS / SSH, settings, using the app, files and CLI, one page per engine |

It is a plain `skills/<name>/SKILL.md` directory, so any tool that reads that layout can
install it.

### With `npx skills` (Claude Code, Codex, Cursor, OpenCode, …)

```shell
npx skills add cyberneura/queryfolio --list                # see what the repo offers
npx skills add cyberneura/queryfolio --skill queryfolio    # into ./<agent>/skills (this project)
npx skills add cyberneura/queryfolio --skill queryfolio -g # into ~/<agent>/skills (all projects)
```

Use `--skill queryfolio` to install just this one: the repository also carries an internal
release-workflow skill under `.claude/skills/`, which the CLI lists as well but which is only
useful when working on Queryfolio itself.

Installing the skill does not install Queryfolio; see [Install](#install) for that.

## Development

```shell
pnpm check                   # svelte-check
cd src-tauri && cargo test   # Rust unit tests
pnpm tauri build             # release build (macOS: signed with Developer ID via the tauri script)
```

See `AGENTS.md` for architecture details.

## Install

### Homebrew (macOS)

```shell
brew install --cask cyberneura/tap/queryfolio
```

### Manual download

Grab the latest installer from the [Releases page](https://github.com/cyberneura/queryfolio/releases/latest):

- **macOS**: `Queryfolio_<version>_universal.dmg` (Apple Silicon + Intel). Signed with a
  Developer ID certificate and notarized by Apple, so it opens without a Gatekeeper warning.
- **Windows**: `Queryfolio_<version>_x64-setup.exe` (NSIS installer). It is *not* code signed,
  so SmartScreen shows "Windows protected your PC" — choose **More info › Run anyway**.

### Updating

**Check for Updates…** (in the application menu on macOS, the Help menu on Windows) reads
`latest.json` of the latest GitHub Release and tells you whether a newer version is out. If there
is one, **Install and Restart** downloads it, checks its signature against the key built into the
app, installs it and restarts Queryfolio; the tabs that were open come back. Nothing is checked or
downloaded in the background: Queryfolio contacts GitHub only when you pick the menu item.

While a manual transaction is open, the update waits: commit or roll it back first, because
restarting would roll it back without asking.

This works the same however Queryfolio was installed (dmg, installer or Homebrew). Versions up to
1.33 do not have it: update those once by hand (the dmg / installer from the Releases page, or
`brew upgrade --cask queryfolio`).

## Release

Releases are built on GitHub Actions (`.github/workflows/release.yml`) and published as a
GitHub Release. A push to `main` releases the version in `src-tauri/tauri.conf.json` if it is
not published yet and is newer than the latest release; otherwise nothing happens. Bump the
version and push it with one command:

```shell
pnpm release                 # 0.1.0 -> 0.1.1 (patch)
pnpm release minor           # 0.1.0 -> 0.2.0
pnpm release major           # 0.1.0 -> 1.0.0
fab release                  # same thing via Fabric (fab release:minor / fab release:major)
fab -l                       # list all tasks (dev / check / unittest / build_local / release / releases)
```

The script requires a clean `main` in sync with `origin/main`. It bumps the version in
`src-tauri/tauri.conf.json` and `package.json`, pushes the bump commit, follows the run that
push started, and checks that the Release was actually published. The workflow creates one
**draft** Release, builds the macOS universal dmg (the app and the dmg are both Developer ID signed, notarized and stapled)
and the Windows NSIS installer in parallel, uploads both to that draft, and publishes it only
after every platform succeeded (a missing signing
secret fails the macOS job up front, so an unsigned or un-notarized build is never
published). See the `publish-macos-release` skill (`.claude/skills/publish-macos-release/`)
for the full runbook, including how to verify the published dmg and the one-time
signing-secrets setup.

The cask in [cyberneura/homebrew-tap](https://github.com/cyberneura/homebrew-tap)
(`Casks/queryfolio.rb`) follows the latest Release on its own; the tap checks every hour.

## License

MIT. See [LICENSE](LICENSE).

## Third-party licenses

[`THIRD-PARTY-NOTICES.txt`](THIRD-PARTY-NOTICES.txt) lists the licenses of the libraries
bundled into the app: every Rust crate compiled into the macOS and Windows binaries, the C / C++
libraries some of those crates build from source and link statically (OpenSSL, libssh2,
zlib, SQLite, and the libraries DuckDB vendors in its `third_party/`), and the npm packages bundled into the web view (`dependencies` in
`package.json` with their dependencies, plus the Svelte / SvelteKit runtime, svelte-sonner,
Tailwind CSS and Bootstrap Icons). It is compiled into the app and shown by
"Third-Party Licenses" in the application menu on macOS (the Help menu on Windows), and by
`queryfolio --license`. Regenerate it after adding or updating a dependency; the Rust tests
fail if a direct dependency is missing from it or a listed version is not in the lock files.

```shell
cargo install cargo-about --locked --features cli   # once
pnpm notices
```

The script needs network access: cargo-about fetches license files for some crates, and the
licenses of DuckDB's vendored libraries are downloaded from the DuckDB repository at the tag
of the bundled DuckDB version.
