---
name: queryfolio
description: Use and configure Queryfolio, a desktop client for MySQL, PostgreSQL, SQLite, DuckDB, SQL Server, Redis, Elasticsearch and DynamoDB. Covers how to connect to each engine (config.yml, TLS, SSH tunnels, passwords), what the app can do and where to find it, what to write in the editor per engine, the query files / history on disk, the CLI, and the `-- 📝` Run and Log marker that has a human run a query and hands the result back. Use when "Queryfolio", "~/.config/queryfolio", "sqlfiles", a Queryfolio connection, query file or query history is mentioned, when an agent should prepare SQL for the user to open in Queryfolio, or when an agent needs real data from a database it holds no credentials for. Not for editing SQL files unrelated to Queryfolio.
---

# Queryfolio

[Queryfolio](https://github.com/cyberneura/queryfolio) is a desktop client for several
database engines. Connections are entries in a YAML file, query files are plain text files in
a folder per connection, and the user runs them in the app.

## Read the reference for the question

This page has only the basics. Read the matching file before you answer in detail or write a
config; do not fill gaps from what other SQL clients do.

| Question | File |
|---|---|
| How do I connect to X? Which settings does it need? Connection errors, groups, templates | [references/connections.md](references/connections.md) |
| Passwords (1Password, RDS IAM), TLS / certificates, SSH tunnels and bastions | [references/secrets-tls-ssh.md](references/secrets-tls-ssh.md) |
| Other settings: auto LIMIT, notifications, folders, AI, coding agent | [references/settings.md](references/settings.md) |
| Can the app do X? Where is the button? Shortcuts, transactions, editing, export, dump | [references/app-guide.md](references/app-guide.md) |
| What to write for MySQL / PostgreSQL / SQLite | [references/engines/sql.md](references/engines/sql.md) |
| … for DuckDB | [references/engines/duckdb.md](references/engines/duckdb.md) |
| … for SQL Server | [references/engines/mssql.md](references/engines/mssql.md) |
| … for Redis / Valkey | [references/engines/redis.md](references/engines/redis.md) |
| … for Elasticsearch / OpenSearch | [references/engines/elasticsearch.md](references/engines/elasticsearch.md) |
| … for DynamoDB (PartiQL) | [references/engines/dynamodb.md](references/engines/dynamodb.md) |
| Run and Log in detail: `out=`, limits, notes in the log, why nothing was written | [references/run-and-log.md](references/run-and-log.md) |
| Files on disk, folder names, `queryfolio` CLI, query history | [references/files-and-cli.md](references/files-and-cli.md) |

## Engines at a glance

| `engine` (aliases) | `schema` means | Editor, file | Not available |
|---|---|---|---|
| `postgres` (`postgresql`) | database | SQL, `.sql` | – |
| `mysql` (`mariadb`) | database | SQL, `.sql` | – |
| `sqlite` (`sqlite3`) | **path of the file** (must exist) | SQL, `.sql` | `\c`, dump, process list, SSH tunnel |
| `duckdb` | **path of the file** (must exist) | SQL, `.sql` | `\c`, cell editing, Manual transactions, dump, process list, SSH tunnel |
| `mssql` (`sqlserver`) | database (default `master`) | T-SQL, `.sql` | cell editing, Manual transactions, `\d+`, dump, process list |
| `redis` (`valkey`) | database number | one command per line, `.redis` | the TABLES tree (a KEYS pane instead), `\` commands, Explain, Format, cell editing, Manual transactions, dump, process list, built-in AI, Run and Log |
| `elasticsearch` (`es`, `opensearch`) | not used | Kibana-Console requests, `.es` | switching the database, `\` commands, Explain, Format, cell editing, Manual transactions, dump, process list, built-in AI, Run and Log |
| `dynamodb` | **AWS region** (required) | PartiQL, `.sql` | switching the region, `\` commands, Explain, cell editing, Manual transactions, dump, process list, built-in AI, SSH tunnel |

The coding agent chat (Claude Code / Codex) works with every engine.

## Rules

- **Do not read `config.yml`.** It can hold passwords and API keys. `queryfolio --list-servers`
  prints the connections without secrets.
- **Do not ask for a password, and do not write one into the config.** Give the user YAML with a
  placeholder or a `password_command`, and let them enter it (pencil button in CONNECTIONS, or
  Config → Edit config.yml).
- **Only use keys from the references.** An unknown key in a connection is ignored without an
  error, so an invented one (`region:` for DynamoDB, `database:`) looks fine and does nothing.
- You cannot run the user's queries. Write them, and use Run and Log to get the result.
- Writing is off at every launch and after switching to another connection: the toolbar is set to
  **Read-only**, and only reading statements run. Tell the user to click **Writable** next to it
  when you give them a statement that writes.

## Run and Log

This is how you get real results from a database you cannot reach: you write the query, the
user runs it, Queryfolio writes the result into the same file, you read the file again.

Put `-- 📝 <label>` on the line directly above a statement:

```sql
-- 📝 Orders per day, last 7 days
SELECT date(created_at) AS d, count(*) FROM orders
WHERE created_at >= now() - interval '7 days'
GROUP BY 1 ORDER BY 1;
```

After the user runs it (cursor in the statement, Cmd+Enter / Ctrl+Enter):

```sql
/* 🗒️ Orders per day, last 7 days 2026-08-16 14:03:21
d	count
2026-08-10	128
2026-08-11	141
*/
```

- `📝` goes right after the dashes, one marker per statement, SQL editors only.
- **Marked statements are run one at a time.** Running a selection of several writes nothing.
- For a large result add `out=<name>.tsv` (or `.csv` / `.json`) to the label: the rows go to
  that file next to the query file, and the block only names it.
- Running again replaces the block. Do not delete existing blocks, and do not break their `*/`.
- When the statement failed, the first line of the block is `(error)` and the error message follows.
- A block that ends in a line such as `(the query was limited to N rows)` is not the complete
  result. See [references/run-and-log.md](references/run-and-log.md).
- The result stays in the file in plain text, and you (and your AI provider) see it. Select only
  the columns you need, and do not mark a query for credentials or personal data.

## Query files

Files are `~/.config/queryfolio/sqlfiles/<folder>/<name>.<ext>`, with one folder per connection
(`sqlfiles_dir` and `folder_name` can change that). `_queryfolio.md` in the folder describes the
connection. To hand a query to the user from outside the app:

```bash
queryfolio --list-servers                                   # names, engines, folders
queryfolio write <connection name> orders.sql "SELECT …;"   # replaces the file, then opens it
queryfolio open <path> [<path> …]                           # opens existing files
```

If the app is not running, both start it.
If the command is not found, see [references/files-and-cli.md](references/files-and-cli.md).
