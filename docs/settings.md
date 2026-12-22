# Settings

Queryfolio is configured through a single YAML file. This page explains where that
file lives and every key it accepts.

For a ready-to-copy starting point, see [`config.example.yaml`](../config.example.yaml)
in the repository root.

## Table of contents

- [File location](#file-location)
- [Editing the config](#editing-the-config)
- [Connections (`servers`)](#connections-servers)
  - [Common keys](#common-keys)
  - [Engines](#engines)
  - [Safety guards (`readonly`, `allow_dangerous_statements`)](#safety-guards)
  - [TLS for SQL engines (`tls`, `ssl_mode`, `ssl_root_cert`)](#tls-for-sql-engines)
  - [SSH tunnels (`ssh_tunnel`)](#ssh-tunnels-ssh_tunnel)
- [Connection groups](#connection-groups)
- [Connection templates](#connection-templates)
- [Overriding config from an external source (`config_override_command`)](#overriding-config-from-an-external-source-config_override_command)
- [Saving the override YAML from the app (`config_override_write_command`)](#saving-the-override-yaml-from-the-app-config_override_write_command)
- [Fetching a password at connect time (`password_command`)](#fetching-a-password-at-connect-time-password_command)
- [AI features (`ai`)](#ai-features-ai)
- [Coding agent (`agent`)](#coding-agent-agent)
- [Auto `LIMIT` (`default_limit`)](#auto-limit-default_limit)
- [Notification when a long query finishes (`notify_long_query_seconds`)](#notification-when-a-long-query-finishes-notify_long_query_seconds)
- [Query file storage (`sqlfiles_dir`, `folder_name`)](#query-file-storage-sqlfiles_dir-folder_name)
- [Environment variable override (`QUERYFOLIO_CONFIG_YAML`)](#environment-variable-override-queryfolio_config_yaml)
- [Full example](#full-example)

## File location

The config file lives at:

```
~/.config/queryfolio/config.yml
```

`config.yaml` (the `.yaml` spelling) is also accepted; `config.yml` takes
precedence when both exist. On first launch, if neither file is present,
Queryfolio creates a starter `config.yml` for you.

Because the file can contain plaintext passwords and other secrets, Queryfolio
writes it with `0600` permissions (owner read/write only) on macOS/Linux. If an
existing file has looser permissions, they are tightened to `0600` on load and on
save. (On Windows, the platform's default file permissions apply.)

## Editing the config

You can edit the file with any text editor, or from inside the app.

### Settings window

Menu bar **Config → Settings…** (Cmd/Ctrl+,) — also the gear button in the
toolbar — opens a form for the settings that are not connections:
`default_limit`, `notify_long_query_seconds`, `sqlfiles_dir`, `config_override_command`, the `ai:`
section and the `agent:` section (provider, working directory, accepting
edits; per-connection directories are edited in the YAML). It also lists your connection templates and the query file folder of
each connection (read-only; edit those in the YAML). Each field has a one-line
explanation and a **Reset to default** button (which removes the key from the
file), and invalid values are shown next to the field and are not saved.

- **It only writes your local config file.** Values that
  `config_override_command` provides (for example an API key kept in
  1Password) are shown as *Overridden by 1Password (config_override_command)*,
  cannot be edited here, and are never copied into config.yml.
- **API keys are never displayed.** For the AI API key you choose between
  *Get it from 1Password (recommended)* — the window shows the YAML to store in
  1Password and an `op read "op://<vault>/<item>/<field>"` command to put in
  `config_override_command`, both with a Copy button — and *Enter it here*,
  which stores it in config.yml as plain text.
- **Test** next to `config_override_command` runs the command and tells you
  how many values it would override. The values themselves are not shown.
- Saving rewrites the whole file from its structure, so **comments are
  removed**. If the file has comments, you are asked once before the first
  such save. Before the first overwrite, the previous file is kept next to it
  as `config.yml.bak`. Use **Edit as text** (or Config → Edit config.yml) if
  you want to keep your comments.
- If config.yml is a symlink (dotfiles), the file it points to is updated and
  the link is kept.
- While `QUERYFOLIO_CONFIG_YAML` is set, or the file cannot be parsed, the
  window is read-only.

### Connection editor

The pencil button in the CONNECTIONS header (or right-click a connection, or
**Add a connection…** when there are none) opens a list of your connections
with a form: add, edit, duplicate, delete, reorder, and put connections into
groups. The form shows only the fields the chosen engine uses.

- Passwords are never shown. Choose **Get it with a command — password_command
  (1Password recommended)**, e.g. `op read "op://<vault>/<item>/password"`, or
  **Enter it here** (stored as plain text in config.yml). The same warning as
  [below](#fetching-a-password-at-connect-time-password_command) applies: the
  command runs on your Mac.
- **Test connection** connects once with the settings in the form, without
  saving them.
- If `config_override_command` provides `servers`, that list replaces the local
  one, so the editor is read-only and points you to **View override YAML**.
- Saving rewrites config.yml like the Settings window does (comments are
  removed after you confirm; `config.yml.bak` is kept before the first
  overwrite). If config.yml changed while the editor was open, the save is
  refused; reopen the editor.

### Text editor

- Menu bar **Config → Edit config.yml** opens a built-in editor (with YAML
  syntax highlighting and lint errors shown inline). While there are no
  connections, the same editor is also one click away from the **Edit
  config.yml** button in the CONNECTIONS pane and from the "Created a config
  file" notification shown on first launch.
- Inside that editor, **Cmd/Ctrl+F** opens a find bar (Cmd/Ctrl+G or F3 jumps to
  the next match, Escape closes the find bar).
- Saving from the in-app editor validates that the content still parses as a YAML
  mapping, writes it atomically, and reloads all connections.

After editing the file directly, reload connections (reopen the app or use the
menu) to pick up the changes.

### Adding a SQLite / DuckDB file without writing YAML

While there are no connections, the CONNECTIONS pane shows **Open SQLite /
DuckDB file…**. Pick a `.sqlite`, `.sqlite3`, `.db` or `.duckdb` file and
Queryfolio appends one entry to `servers` and selects it:

```yaml
servers:
  - name: "example.sqlite3"
    engine: sqlite
    schema: "/Users/you/data/example.sqlite3"
```

- The entry is appended as text, so existing comments and key order are kept.
  A starter `servers: []` is turned into a block list; otherwise the entry goes
  after the last item of the top-level `servers` list (outside any group).
- `name` is the file name. If a connection with that name already exists, a
  number is added (`example.sqlite3 (2)`). Picking a file that is already
  registered with the same engine just selects the existing connection.
- If `servers` is written in a form that cannot be extended safely as text
  (a non-empty `[...]` flow list, an anchor, ...), nothing is written and you
  are asked to use **Edit config.yml** instead.
- If `config_override_command` replaces `servers`, the appended entry is saved
  but does not show up in the list.

## Connections (`servers`)

`servers` is a **list** of connection definitions. Each entry has the same
shape as `sql-agent-mcp-server` (where the top-level key is `sql_servers`).
Writing a mapping here (instead of a list) is an error.

> **Renamed:** this key used to be `sql_servers`, and `server_templates` used to
> be `sql_server_templates`. The old names are rejected with an error, so rename
> them in your config file.

```yaml
servers:
  - name: dev-postgres
    description: "Development PostgreSQL"
    engine: postgres
    host: localhost
    port: 5432
    schema: development_db
    user: dev_user
    password: your_password_here
```

### Common keys

| Key | Required | Description |
|-----|----------|-------------|
| `name` | yes | Display name shown in the connections list. |
| `engine` | yes | `postgres` (aliases: `postgresql`), `mysql` (aliases: `mariadb`), `sqlite` (aliases: `sqlite3`), `duckdb`, `mssql` (aliases: `sqlserver`), `redis` (aliases: `valkey`), `elasticsearch` (aliases: `es`, `opensearch`), or `dynamodb`. |
| `description` | no | Free-text note shown in the UI. |
| `host` | no | Database host. Defaults to `localhost` when omitted. Not needed for SQLite / DuckDB. For DynamoDB it is an **endpoint override** (dynamodb-local); omit it to use the standard AWS endpoint. When using an SSH tunnel, this is the DB host **as seen from the SSH endpoint** (often `localhost`). |
| `port` | no | Database port. Defaults per engine when omitted: `5432` (PostgreSQL) / `3306` (MySQL) / `1433` (SQL Server) / `6379` (Redis) / `9200` (Elasticsearch) / `8000` (DynamoDB endpoint override). |
| `schema` | depends | The database / schema to connect to. For SQLite / DuckDB, this is the **path to the database file** (queryfolio extension; `~` is expanded; if `schema` is omitted, `host` is used as the file path instead). For DynamoDB, this is the **AWS region** (required, e.g. `ap-northeast-1`). |
| `user` | no | Database user. For DynamoDB, a static **access key ID** (paired with `password` as the secret access key). |
| `password` | no | Database password. |
| `password_command` | no | A command whose stdout is the password, run when the connection is opened (queryfolio extension). Cannot be combined with `password`, and not allowed for SQLite / DuckDB. See [Fetching a password at connect time](#fetching-a-password-at-connect-time-password_command). |
| `tls` | no | For HTTP-based engines (Elasticsearch, and the DynamoDB endpoint override) use `https`. For SQL engines (MySQL / PostgreSQL / SQL Server) it makes the default `ssl_mode` `verify-full` — TLS is required and the certificate is verified. Default `false` (queryfolio extension). See [TLS for SQL engines](#tls-for-sql-engines). |
| `ssl_mode` | no | MySQL / PostgreSQL / SQL Server only (queryfolio extension): `disable` / `prefer` / `require` / `verify-ca` / `verify-full`. Takes precedence over `tls`. See [TLS for SQL engines](#tls-for-sql-engines). |
| `ssl_root_cert` | no | MySQL / PostgreSQL only (queryfolio extension): path to a root CA certificate (PEM) used for verification (`~` is expanded). |
| `aws_profile` | no | DynamoDB only (queryfolio extension): the AWS profile name (`~/.aws/config` / `credentials`) used for credentials. Ignored when `user` / `password` are set. Static keys, `credential_process`, `aws login` sessions, SSO (`aws sso login`) and `role_arn` profiles work; an expired session has to be renewed with the AWS CLI. |
| `readonly` | no | See [Safety guards](#safety-guards). Default `false`. |
| `allow_dangerous_statements` | no | See [Safety guards](#safety-guards). Default `false`. |
| `folder_name` | no | Override the query-file folder name. See [Query file storage](#query-file-storage-sqlfiles_dir-folder_name). |
| `color` | no | Marks the connection in the UI (queryfolio extension): a 3px bar at the left edge of its row in CONNECTIONS, a tint behind the connection name in the toolbar (framed in the same color while Writable is ON), and a dot on its editor / result tabs. A CSS color name (`red`, `orange`, …) or `#rrggbb` / `#rgb`. Anything else (including a list or number) is ignored with a warning on stderr (the connection stays uncolored; the config still loads). A [group](#connection-groups) can set a `color` for all its servers; a server's own `color` wins, and an invalid own `color` leaves that server uncolored rather than falling back to the group's. |
| `ssh_tunnel` | no | Connect through an SSH tunnel. See [SSH tunnels](#ssh-tunnels-ssh_tunnel). |
| `template` | no | Inherit keys from a named template. See [Connection templates](#connection-templates). |

### Engines

- **PostgreSQL** — `engine: postgres`. Standard host / port / schema / user /
  password.
- **MySQL / MariaDB** — `engine: mysql`. Standard host / port / schema / user /
  password.
- **SQLite** — `engine: sqlite`. Put the **file path** in `schema` (queryfolio
  extension; if `schema` is omitted, `host` is used as the file path instead).
  `port` / `user` / `password` are not used.

  ```yaml
  - name: local-sqlite
    engine: sqlite
    schema: ~/data/example.sqlite3
  ```

- **DuckDB** — `engine: duckdb` (queryfolio extension). A SQL engine, so the
  SQL editor, meta commands (`\l` `\dt` `\dv` `\dn` `\d [table]`), Explain,
  Format, auto LIMIT, AI features, and the TABLES pane all work as for the
  other SQL engines. Like SQLite, put the **file path** in `schema` (`~` is
  expanded; if `schema` is omitted, `host` is used as the file path instead).
  The file must already exist — Queryfolio does not create a new database
  file. `port` / `user` / `password` / `ssh_tunnel` are not used. Cell editing
  in the results grid is not available for DuckDB.

  ```yaml
  - name: local-duckdb
    engine: duckdb
    schema: ~/data/example.duckdb
  ```

- **Microsoft SQL Server** — `engine: mssql` (alias: `sqlserver`; queryfolio
  extension). T-SQL over the TDS protocol (the pure-Rust `tiberius` driver).
  `schema` is the **database** to open (`master` when omitted); `user` /
  `password` are **SQL Server authentication** and are required — Windows
  integrated authentication, Azure AD and named instances (SQL Browser) are
  not supported. The SQL editor, meta commands (`\l` `\dt` `\dv` `\dn` `\du`
  `\d [table]`), `\c` / `USE` (reconnects to the database), Format, AI
  features, the TABLES pane and SSH tunnels work as for the other SQL engines,
  with two translations: auto LIMIT inserts `TOP (n)` after `SELECT` (not when
  the statement already has `TOP` / `OFFSET` / `FETCH`, a set operator, `INTO`,
  `FOR XML` / `FOR JSON` or starts with `WITH`), and `EXPLAIN <select>` runs
  `SET SHOWPLAN_ALL ON` around the statement and returns the **estimated** plan
  without executing it (the login needs `SHOWPLAN` permission). `tls` /
  `ssl_mode` / `ssl_root_cert` work as described under
  [TLS for SQL engines](#tls-for-sql-engines), except that `verify-ca` behaves
  like `verify-full` (SQL Server's TLS cannot verify the chain without the host
  name); through an SSH tunnel the certificate is checked against the
  configured `host`. Cell editing in the results grid is not available. The AI
  assistant's queries run on a connection of their own, inside
  `BEGIN TRANSACTION ... ROLLBACK`, because SQL Server has no read-only
  transaction — writes that slip past the statement guard are undone (and a
  transaction you left open in the editor is not touched), but `NEXT VALUE FOR`
  and identity values are consumed.

  ```yaml
  - name: dev-mssql
    engine: mssql
    host: localhost
    schema: AdventureWorks
    user: sa
    password: your_password
    # tls: true
  ```

- **Redis** — `engine: redis` (alias: `valkey`; queryfolio extension). The
  editor runs **one command per line** (`GET my-key`, `MGET a b c`, ...). Run
  the line under the cursor with Cmd+Enter, or select multiple lines to run
  them in order. Lines starting with `#` are comments. Query files use the
  `.redis` extension. `schema` is the **database number** (default `0`).
  `user` / `password` are used for ACL / AUTH. SSH tunnels work the same way
  as for SQL engines. While the **Writable** switch is off, only known
  read-only commands (GET / MGET / HGETALL / SCAN / ZRANGE, ...) are allowed;
  `FLUSHALL` / `FLUSHDB` / `SHUTDOWN` / `DEBUG` additionally require
  `allow_dangerous_statements: true`. Schema browsing (TABLES), Explain,
  Format, cell editing, and AI features are not available for Redis.

  ```yaml
  - name: local-redis
    engine: redis
    host: localhost
    port: 6379
    schema: "0"
  ```

- **Elasticsearch** — `engine: elasticsearch` (aliases: `es`, `opensearch`;
  queryfolio extension). The editor works like the Kibana Console: write
  **request blocks** — a method line (`GET /books/_search`) optionally followed
  by a JSON body — and run the block under the cursor with Cmd+Enter, or select
  multiple blocks to run them in order (results are shown as a
  request / status / result table). Lines starting with `#` are comments. An
  NDJSON body (multiple JSON objects, for `_bulk`) is sent as-is. Query files
  use the `.es` extension. `user` / `password` are used for HTTP Basic auth,
  and `tls: true` switches to `https`. SSH tunnels work the same way as for
  SQL engines. The TABLES pane lists indices (system indices starting with `.`
  are hidden) and expands them into the flattened mapping fields. While the
  **Writable** switch is off, only `GET` / `HEAD` and a whitelist of search
  POST endpoints (`_search`, `_msearch`, `_count`, `_analyze`, `_mget`,
  `_field_caps`, `_validate`, `_explain`, `_termvectors`, `_pit`, `_sql`,
  `_render`) are allowed; deleting an index (`DELETE /<index>`) and
  `_delete_by_query` additionally require `allow_dangerous_statements: true`.
  Schemas, Explain, Format, cell editing, and AI features are not available
  for Elasticsearch.

  ```yaml
  - name: local-elasticsearch
    engine: elasticsearch
    host: localhost
    port: 9200
    # tls: true
    # user: elastic
    # password: your_es_password
  ```

- **DynamoDB** — `engine: dynamodb` (queryfolio extension). The editor runs
  **PartiQL** (DynamoDB's SQL-compatible language: `SELECT` / `INSERT` /
  `UPDATE` / `DELETE`) through the ExecuteStatement API, so the regular SQL
  editor, Format, and the `.sql` query-file extension are used. PartiQL has no
  `LIMIT` clause; Queryfolio bounds the result with the API's page limit and
  reports truncation instead (no auto LIMIT is appended). `schema` is the
  **AWS region** (required). Credentials are resolved in this order:
  1. `user` / `password` as a static access key ID / secret access key,
  2. `aws_profile` (queryfolio extension) naming a profile in `~/.aws`
     (static keys, `credential_process`, `role_arn`, and sessions started with
     `aws login` or `aws sso login`. Queryfolio refreshes the short-lived token
     of a session by itself; when the session ends, sign in again with the AWS
     CLI — Queryfolio does not open the sign-in page. SSO profiles need
     `sso_account_id` and `sso_role_name`, and only those with an `sso_session`
     are refreshed; the older form with `sso_start_url` in the profile itself
     needs a new `aws sso login` when its token expires),
  3. the default AWS credentials chain (environment variables → the profile in
     `AWS_PROFILE`, or `default` → web identity → ECS → IMDS).
  `host` / `port` override the endpoint for
  [dynamodb-local](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.html)
  (`tls: true` for https; dynamodb-local does not verify credentials, so
  alphanumeric dummy values are fine). The TABLES pane lists tables and
  expands them into the key schema (partition / sort key) and the indexed
  attribute definitions — DynamoDB is schemaless, so non-key attributes are
  not listed. While the **Writable** switch is off only `SELECT` runs, and
  `UPDATE` / `DELETE` without a `WHERE` clause require
  `allow_dangerous_statements: true`. Meta commands, schemas, Explain, cell
  editing, AI features, and SSH tunnels are not available for DynamoDB.

  ```yaml
  - name: aws-dynamodb
    engine: dynamodb
    schema: ap-northeast-1
    # aws_profile: my-profile

  - name: local-dynamodb
    engine: dynamodb
    schema: us-east-1
    host: 127.0.0.1
    port: 8000
    user: dummyAccessKey
    password: dummySecretKey
  ```

### Safety guards

Two per-connection flags help prevent accidents. They are independent of the
toolbar **Writable** switch (which is off by default each session and only lets
side-effect-free statements run until you turn it on).

- **`readonly: true`** — rejects write statements (INSERT / UPDATE / DELETE /
  DDL, CTE-wrapped DML, `SELECT INTO`, `EXPLAIN ANALYZE` of a DML, an assignment
  `PRAGMA` like `PRAGMA journal_mode = WAL`, etc.). The check is keyword-based:
  statements whose leading keyword is `SELECT` / `WITH` / `SHOW` / `DESCRIBE` /
  `DESC` / `EXPLAIN` / `VALUES` / `TABLE` / `CALL` / (non-assignment) `PRAGMA`,
  plus meta commands, are allowed. Switching the active database (`\c <database>`
  or `USE <database>`) is a connection state change rather than a statement, so
  it is allowed too. This is a guard, not a sandbox — it does **not** stop
  every side effect: a `CALL` to a stored procedure that writes, a SELECT that
  calls a side-effecting function (e.g. `nextval`), or a parenthesized settings
  `PRAGMA` are not blocked. A `readonly` connection shows a lock in the UI and
  cannot be unlocked with the Writable switch.

  ```yaml
  - name: production-replica
    engine: mysql
    host: replica.example.com
    schema: production_db
    user: replica_user
    password: replica_password
    readonly: true
  ```

- **`allow_dangerous_statements: true`** — by default (`false`), statements that
  can destroy a lot of data at once — `UPDATE` / `DELETE` with no `WHERE`, and
  `DROP` / `TRUNCATE` — are rejected. Set this to `true` to allow them; the app
  still shows a confirmation dialog before running such a statement. `readonly`
  is evaluated first, so a `readonly` connection never reaches this guard.

  To allow a single statement without changing the config, write
  `-- @allow_dangerous_statements` on the line directly above it (other `--`
  lines may be in between, a blank line may not):

  ```sql
  -- @allow_dangerous_statements
  DROP TABLE old_users;
  ```

  The confirmation dialog is always shown, and only that statement is allowed:
  several statements in one run are still rejected, and neither `readonly: true` nor
  the Read-only mode is lifted. It works for the SQL engines, not for Redis and
  Elasticsearch. Because of it, leaving `allow_dangerous_statements` out does not
  forbid such statements to somebody who wants to run them; use `readonly: true` or a
  restricted database user for that.

  The `WHERE` check is a simple word scan (after stripping literals and
  comments), so it is deliberately conservative: an `UPDATE` / `DELETE` whose
  only `WHERE` is inside a sub-query or an unrelated CTE is treated as "has a
  `WHERE`" and allowed through. It reliably catches the typical `WHERE`-less
  form; it is not a full parser.

  ```yaml
  - name: dev-db
    engine: postgres
    host: localhost
    schema: dev
    user: dev_user
    password: dev_password
    allow_dangerous_statements: true
  ```

### TLS for SQL engines

MySQL / PostgreSQL connections are made with sqlx, whose default SSL mode is
`prefer` / `Preferred`. **That default tries TLS, silently falls back to
plaintext when the handshake does not succeed, and does not verify the server
certificate.** An attacker on the path can therefore force the session down to
plaintext (exposing credentials, queries, and results) or present any
certificate and read or modify the traffic.

Two keys control this (queryfolio extensions):

- **`tls: true`** — the effective mode becomes `verify-full`: TLS is required,
  the certificate must chain to a trusted CA, and the host name must match.
- **`ssl_mode`** — set the mode explicitly. Takes precedence over `tls`.

| `ssl_mode` | TLS required | Certificate verified | Host name checked |
|-----------|--------------|----------------------|-------------------|
| `disable` | no (never) | – | – |
| `prefer` (default) | no (falls back) | no | no |
| `require` | yes | no | no |
| `verify-ca` | yes | yes | no |
| `verify-full` | yes | yes | yes |

`require` only prevents the plaintext fallback — **it never verifies the
certificate**, so it does not stop a man in the middle. (libpq treats
`require` + a root CA like `verify-ca`, but the driver used here, sqlx (0.8 and 0.9),
always accepts invalid certificates below `verify-ca`.) Because the root CA
would be silently ignored, **setting `ssl_root_cert` together with `disable` /
`prefer` / `require` is a configuration error** — pick `verify-ca` or
`verify-full` instead.

Use `ssl_root_cert` to point at a root CA certificate (PEM) when the server uses
a private CA (for example the RDS bundle); it must be a readable file. On MySQL,
`verify-full` maps to the driver's `VerifyIdentity`.

SQL Server (`engine: mssql`) takes the same keys, mapped onto the TDS
encryption negotiation: `disable` offers no TLS (the server can still insist),
`prefer` always encrypts the login packet and encrypts the rest only when the
server offers it, `require` insists on full encryption (neither `prefer` nor
`require` verifies the certificate), and `verify-ca` / `verify-full` both verify
the chain **and** the host name (the driver has no chain-only mode). SQL Server
installs commonly run with a self-signed certificate, which is why the default
`prefer` does not verify — set `tls: true` and `ssl_root_cert` once the server
has a certificate you trust. TLS is done with a statically linked OpenSSL
(`vendored-openssl`), the same one the SSH tunnel uses; the system TLS library
is not used because macOS's Security Framework does not work with SQL Server.

```yaml
- name: prod-postgres
  engine: postgres
  host: db.example.com
  schema: production_db
  user: readonly_user
  password: your_password
  tls: true                       # = ssl_mode: verify-full
  # ssl_mode: verify-full
  # ssl_root_cert: ~/.config/queryfolio/certs/rds-ca.pem
```

The default stays `prefer` for backward compatibility (raising it outright would
break connections that rely on self-signed certificates), which means a
connection can end up unencrypted without saying so (that is, `disable` /
`prefer` without an SSH tunnel). **Hovering a connection shows its `TLS` value**
in the details tooltip, so check there rather than expecting a warning in the
list. Set `tls: true` on anything that crosses an untrusted network — `require`
stops the plaintext fallback, but it still accepts any certificate, so it does
not protect against a man in the middle.

**Over an SSH tunnel**, the app connects to `127.0.0.1`, so `verify-full` fails
the host name check against the server certificate. The tunnel already encrypts
the path, so leave these keys unset (or use `require`) for tunneled connections.

### SSH tunnels (`ssh_tunnel`)

Add an `ssh_tunnel` block to connect through an SSH local port forward. There are
two modes.

**1. Built-in tunnel (libssh2).** Give it the SSH host / user and one of:
password, private key, or (by default) the SSH agent.

```yaml
- name: remote-db-with-ssh
  engine: postgres
  host: localhost      # DB host as seen from the SSH endpoint
  port: 5432
  schema: remote_db
  user: remote_user
  password: remote_password
  ssh_tunnel:
    host: ssh.example.com
    port: 22
    user: ssh_user
    # Pick ONE auth method:
    # password: ssh_password
    private_key_path: ~/.ssh/id_rsa
    # private_key_passphrase: key_passphrase
    # When no password/private_key_path is set, the SSH agent is used.
    # identity_agent: ~/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock
```

`ssh_tunnel` keys (built-in mode):

| Key | Description |
|-----|-------------|
| `host` | SSH host to connect to. |
| `port` | SSH port (default `22`). |
| `user` | SSH user. |
| `password` | SSH password (optional). |
| `private_key_path` | Path to a private key (optional; `~` expanded). |
| `private_key_passphrase` | Passphrase for the private key (optional). |
| `identity_agent` | ssh-agent socket to use (queryfolio extension, like OpenSSH's `IdentityAgent`). Use `none` to disable the agent. When omitted, it is resolved from `~/.ssh/config` (`IdentityAgent`) and then `$SSH_AUTH_SOCK`. Useful when the app is launched from Finder/Dock and does not inherit the right socket (e.g. the 1Password SSH agent). |

**2. Delegate to the system `ssh` client (`ssh_config`).** Set `ssh_config` to a
`Host` alias from your `~/.ssh/config`. Queryfolio then runs the system `ssh`
client (`ssh -N -L`) instead of libssh2, so **ProxyJump / multi-hop tunnels** and
full `HostName` / `User` / `Port` resolution are handled by OpenSSH.

```yaml
- name: remote-db-via-ssh-config
  engine: postgres
  host: localhost      # DB host as seen from the final SSH host
  port: 5432
  schema: remote_db
  user: remote_user
  password: remote_password
  ssh_tunnel:
    ssh_config: pop-three-ec2-staging
```

With a `~/.ssh/config` like:

```
Host pop-three-ec2-staging
    HostName 172.21.122.39
    User torico
    ProxyJump pop-three-bastion
```

naming the alias is enough. In this mode the built-in-mode keys (`host` / `user`
/ `password` / `private_key_*` / `identity_agent`) are **ignored** — authentication
and host-key checking are done entirely by OpenSSH (`BatchMode=yes`, so an unknown
host key or a passphrase prompt fails instead of blocking; agent auth still
works).

## Connection groups

Wrap servers in a `group_name` + nested `servers` entry to show them under a
group heading in the connections list (queryfolio extension). Grouped and plain
(ungrouped) servers can be mixed; the display order follows the config order.
Groups cannot be nested (a group inside a group is an error), and a group entry
may only contain `group_name`, `servers` and `color`.

A group `color` (same values as the per-server [`color`](#common-keys)) applies to
every server in the group that does not set its own, so one line marks all of
production in red:

```yaml
servers:
  - group_name: production
    color: "#b91c1c"         # applies to prod-main and prod-replica
    servers:
      - name: prod-main
        engine: mysql
        host: prod.example.com
        # ...
      - name: prod-replica
        engine: mysql
        host: replica.example.com
        # ...
  - name: ungrouped-db          # plain servers can be mixed in
    engine: sqlite
    schema: ~/data/example.sqlite3
```

Templates (see below) still work inside a group.

## Connection templates

Define reusable defaults under `server_templates`, then reference one with
`template: <name>` on a server. Keys set on the server override the same key in
the template (shallow merge).

```yaml
server_templates:
  - name: my-awesome-sql-host
    engine: mysql
    host: db.example.com
    port: 3306
    user: shared_user
    password: shared_password

servers:
  - name: reporting
    template: my-awesome-sql-host
    schema: reporting_db      # host/port/user/password inherited
```

## Overriding config from an external source (`config_override_command`)

`config_override_command` runs a command whose **stdout is YAML**, and merges
that YAML over your file. This lets you keep secrets (API keys, passwords, whole
connection lists) in a secrets manager like 1Password instead of in plaintext.

```yaml
config_override_command: op read "op://development/queryfolio/config-yaml"
```

Merge rules (`config.rs > merge_mapping`):

- **Mappings are merged recursively** — e.g. you can override just `ai.api_key`
  and keep the local `ai.model`.
- **Scalars and lists (including `servers`) are replaced wholesale** — lists
  are not merged element-by-element, because there is no reliable element
  identity.
- **Any key** can be overridden this way, not just `servers`.

Notes:

- A `config_override_command` inside the fetched YAML is **not** followed
  recursively; the key is dropped after merging.
- The command runs **without a shell** (arguments are split with shlex, so pipes
  and redirects do not work). The minimal GUI `PATH` is supplemented with
  `/opt/homebrew/bin` and `/usr/local/bin`. It has a 60-second timeout.
- The merged config is cached once per session (the getter can take a few seconds
  plus Touch ID), and cleared on reload.
- If the key exists but is not a non-empty string, that is an error (Queryfolio
  will not silently fall back to the local-only config).
- The fetched YAML can contain `password_command` entries, which Queryfolio
  runs. See the warning in
  [Fetching a password at connect time](#fetching-a-password-at-connect-time-password_command).
- Menu bar **Config → View override config yaml (Copy only)** appears when
  this key is set. It runs the command every time and shows the fetched YAML for
  inspection/copying. You can edit the text in the modal (handy for reformatting
  before copying it into 1Password), but those edits stay in memory only, unless
  you also set `config_override_write_command` (next section).

## Saving the override YAML from the app (`config_override_write_command`)

`config_override_write_command` is the other direction: a command that receives
the edited YAML on **stdin** and stores it where `config_override_command` reads
it. With both keys set, the menu item becomes **Config → Edit override config
yaml** and the window has a **Save** button.

### Example: 1Password Document item (recommended)

A Document item holds a whole file, and `op document edit` reads it from stdin,
so no script is needed.

1. Store your YAML as a Document item once:

   ```shell
   op document create override.yaml --title queryfolio-config --vault development
   rm override.yaml   # it holds your secrets in plain text
   ```

2. Put both commands in `~/.config/queryfolio/config.yml`:

   ```yaml
   config_override_command: op document get queryfolio-config --vault development
   config_override_write_command: op document edit queryfolio-config --vault development -
   ```

   The last `-` means "read from stdin".

3. **Config → Reload config file**, then **Config → Edit override config yaml**.

### Example: a field of a 1Password item (`op read`)

If the YAML is in a field that you read with `op read "op://..."`, the write side
needs a small script: `op item edit` accepts only the item's JSON on stdin, not
the plain field value. (There is no `op write`, and `op item edit 'field=value'`
would show your secrets to other processes on the machine.)

1. Save this as `~/.config/queryfolio/write-override.sh` and change the first
   three values. It needs `jq`, which comes with macOS 15 or later
   (`brew install jq` otherwise).

   ```sh
   #!/bin/sh
   # Reads YAML from stdin and stores it in one field of a 1Password item.
   set -eu
   vault=development
   item=queryfolio
   field=config-yaml

   exec 3<&0
   json=$(op item get "$item" --vault "$vault" --format json --reveal </dev/null)
   json=$(printf '%s' "$json" | jq --rawfile yaml /dev/fd/3 --arg field "$field" '
     if ([.fields[] | select(.label == $field)] | length) == 1
     then (.fields[] | select(.label == $field)).value = ($yaml | rtrimstr("\n"))
     else error("expected exactly one field named " + $field) end')
   printf '%s' "$json" | op item edit "$item" --vault "$vault" >/dev/null
   ```

2. Put both commands in `config.yml`. Write the script's full path, because `~`
   is not expanded:

   ```yaml
   config_override_command: op read "op://development/queryfolio/config-yaml"
   config_override_write_command: /bin/sh /Users/you/.config/queryfolio/write-override.sh
   ```

> **Use an item that holds only this YAML.** The script sends the whole item back
> as JSON, and 1Password
> [overwrites a passkey](https://developer.1password.com/docs/cli/item-edit)
> when an item is edited that way.

### Other tools

Any command that stores what it reads from stdin works. For example,
[pass](https://www.passwordstore.org/):

```yaml
config_override_command: pass show queryfolio/config
config_override_write_command: pass insert --multiline --force queryfolio/config
```

### What Save does

1. Checks that the text is a YAML mapping and that your connections still load
   with it. Otherwise nothing is written.
2. Runs `config_override_command` again. If the stored YAML is not the one you
   opened (for example, you edited it on another machine), nothing is written.
3. Runs `config_override_write_command` with the YAML on stdin.
4. Runs `config_override_command` once more and compares. If the saved text does
   not come back, you get an error: a command that ignores stdin, or writes to
   another item, would otherwise look like a success.
5. Reloads the config, like **Reload config file** (editor tabs are closed).

If a step fails, the window stays open with your text, so you can fix the problem
and save again, or copy it. If only step 5 fails, the YAML is already stored, and
saving again just retries the reload.

Notes:

- **Only the local `config.yml` can set this key.** A
  `config_override_write_command` in the fetched YAML is ignored; otherwise that
  YAML could choose where your secrets are sent.
- The command receives every secret in the YAML. Point it only at a place you
  trust.
- It runs like `config_override_command`: no shell, the same `PATH`, and a
  60-second timeout. After a timeout, the command and what it started are stopped
  (on macOS / Linux), but the app cannot know whether the YAML was stored, and
  says so. Saving again checks the stored text first.
- If the command fails, its stderr is shown in the window (its stdout never is).
- One save runs the read command three times (steps 2, 4 and 5), so 1Password may
  ask you to approve more than once.
- The check in step 2 is not a lock: an edit made elsewhere between steps 2 and 3
  is overwritten. `op` also caches items, so it can miss a very recent edit from
  another machine; add `--cache=false` to the read command if that matters to you.
- The text is sent with exactly one line break at the end. A last value whose
  trailing line breaks matter (a `|+` block) is refused.
- The Settings window and the connection editor still show overridden values as
  read-only. Edit them in this window.

## Fetching a password at connect time (`password_command`)

`password_command` fetches a connection's password by running a command **when
the connection is opened**, so the password never sits in `config.yml`. It suits
short-lived credentials such as AWS RDS IAM auth tokens, and passwords that a
script reads from somewhere else (Terraform state, a secrets manager).

```yaml
servers:
  - name: staging-iam
    engine: postgres
    host: mydb.example.com
    port: 5432
    schema: appdb
    user: iam_user
    password_command: aws rds generate-db-auth-token --hostname mydb.example.com --port 5432 --username iam_user --region us-east-1 --profile staging
    ssl_mode: require
    ssh_tunnel:
      host: bastion.example.com
      user: ec2-user
      private_key_path: ~/.ssh/id_rsa
```

When it runs:

- When Queryfolio opens a new connection pool for that connection: the first
  query, opening a file, or opening the TABLES pane. It does **not** run when the
  config is loaded, when you select the connection (selecting a connection does
  not connect), or for any other connection.
- Once per pool. The password is kept only in that pool's connect options. It is
  fetched again after the pool is dropped (all editor tabs of the connection
  closed, a schema switch, a config reload).
- For every dump (mysqldump / pg_dump connect on their own, not through the pool).
- When an expired password is detected (PostgreSQL / MySQL, below).

Output and errors:

- The password is stdout with the trailing `\r` / `\n` removed. Nothing else is
  changed, so tokens containing `&`, `=` or `%`, and passwords with leading or
  trailing spaces, work as-is.
- Empty output, output that is not UTF-8, and a non-zero exit are errors. Error
  messages show the command, the exit code and stderr, never stdout. Keep that in
  mind if your helper prints sensitive details to stderr.
- The command runs the same way as `config_override_command`: no shell (shlex
  split, so no pipes or redirects), the GUI `PATH` supplemented with
  `/opt/homebrew/bin` and `/usr/local/bin`, and a 60-second timeout. Use a
  wrapper script if you need a pipeline.
- The output never reaches the UI, logs, query history or the AI features. The
  connection's hover details show `Password: (command)`.

Expiring credentials (PostgreSQL / MySQL): an RDS IAM token is valid for 15
minutes and is checked only when a database connection is opened. Existing
connections keep working after it expires, but the connections the pool opens
later would be rejected. When the server rejects such a login (PostgreSQL
SQLSTATE `28P01` / `28000`, MySQL error `1045`), Queryfolio runs
`password_command` again, gives the new password to the existing pool and tries
the operation **once** more. Operations that hit the expiry at the same time
share one run of the command, so a helper that prompts (SSO, Touch ID) prompts
once, and a helper that fails is not run again for each of them. If the new
password is rejected too, you get that error. The SSH tunnel and the pool's
already authenticated connections are kept. Connections with a static
`password` are never refreshed.

Your queries, cell edits and AI tool calls are retried only when opening the
connection failed, before the statement was sent. A statement that fails is
never re-run, even with one of the codes above — a function can raise `28P01`
itself after it has already written something. Table listings, completion and
cancelling (which run no SQL of yours and are safe to repeat) are retried on any
of these codes.

For SQL Server, Redis, Elasticsearch and DynamoDB there is no automatic refresh:
the password is fetched when the pool is created and used until the pool is
dropped. If it expires, close the connection's editor tabs (this drops the pool)
or reload the config, and the next query fetches a new one. (SQL Server also
reconnects with the original password after a cancelled query and for AI tool
calls.)

Rules:

- `password` and `password_command` together are an error, including when one
  of them comes from a [template](#connection-templates). To drop a template's
  `password` in a server that uses `password_command`, write `password: null`.
- SQLite and DuckDB do not use a password, so `password_command` is an error
  there.
- These errors are reported when you connect, like the other per-connection
  setting errors. They do not hide the rest of the connection list.
- **Config → Edit / View override config yaml** runs only
  `config_override_command`, never `password_command`.

> [!WARNING]
> `password_command` can also come from the YAML that
> [`config_override_command`](#overriding-config-from-an-external-source-config_override_command)
> returns, and Queryfolio runs it. That means **whoever can change that YAML
> (for example, anyone who can edit the 1Password item) can run commands on
> your machine** with your user's permissions. Without `password_command`, that
> YAML could only change connection settings. Keep the source of
> `config_override_command` as trusted as the local `config.yml`.

## AI features (`ai`)

Configure natural-language → SQL generation and related AI helpers. The `ai`
section can live at the top level of the local config **or** in the YAML fetched
by `config_override_command`. When both exist, the fetched YAML wins (so the API
key can stay in 1Password). Because `ai` is a mapping, it is merged recursively —
putting just `api_key` in the fetched YAML keeps your local `model`.

```yaml
ai:
  provider: openai   # only "openai" is supported for now
  api_key: sk-your-api-key
  model: gpt-6-luna                     # optional (default: gpt-6-luna)
  base_url: https://api.openai.com/v1   # optional (for OpenAI-compatible APIs)
```

| Key | Required | Description |
|-----|----------|-------------|
| `provider` | no | Currently only `openai` (default). An unknown value is an error. |
| `api_key` | yes | The API key. It is not exposed through the app's AI status (which reports only whether AI is `configured` and the `model`), though the in-app config editor naturally shows the whole file, including this key. |
| `model` | no | Model name (default `gpt-6-luna`). |
| `base_url` | no | Base URL for OpenAI-compatible APIs (default `https://api.openai.com/v1`). |

What is sent to the AI: the schema (table / column names), the engine dialect,
your statements, your natural-language instructions, query plans (for EXPLAIN
analysis), and — for the "Fix with AI" helper — the **error message** of
the failed statement and the guard state of the connection (`readonly`, the
Writable switch, `allow_dangerous_statements`), together with Queryfolio's own user
guide. With these it can also explain an error that comes from Queryfolio, such as
a statement stopped by a safety guard; it then shows the steps instead of a
corrected statement. Query result rows are never sent. Note that a database error
message can itself embed data values (for example, a unique-constraint violation
often includes the conflicting key value), so it is not strictly free of row data.
Generated SQL is inserted into the editor, never auto-executed.

### AI chat pane

The toolbar's **Chat** button opens a chat pane on the right. Unlike the helpers
above, the assistant there can **run SQL itself** (a `run_sql` tool) to answer
questions about your data, so the rows it reads are sent back to the model as
tool results (not on DuckDB connections, see below). Everything else it receives is the same: schema, dialect, active
schema name, and your messages — never connection details.

Those queries go through a **read-only guard** that ignores the Writable switch.
The agent path is stricter than read-only mode itself: only `SELECT` / `WITH` /
`SHOW` / `DESCRIBE` / `DESC` / `EXPLAIN` / `VALUES` / `TABLE` statements are
accepted (`CALL` is refused because a stored procedure can write, and `PRAGMA`
because it can change database settings), `EXPLAIN ANALYZE` is refused (it
executes the statement it explains), multiple statements in one call are
refused, and `allow_dangerous_statements` is never applied. Results are capped
at 50 rows, and per reply the assistant may go at most 6 rounds and run at most
12 queries in total.

On top of that statement check, the agent's queries are **enforced read-only by
the database itself**, so a `SELECT` that calls a side-effecting function
(`nextval()`, a user-defined function that writes) is refused by the server
rather than slipping through the parser:

| Engine | Enforcement |
|---|---|
| PostgreSQL | run inside `BEGIN READ ONLY`, always rolled back |
| MySQL | run inside `START TRANSACTION READ ONLY`, always rolled back |
| SQLite | `PRAGMA query_only = 1` on the connection |
| DuckDB | **no queries at all** — see below |

If the read-only transaction cannot be started, the query fails instead of
running unprotected.

**DuckDB: the assistant does not run queries.** DuckDB's table functions read
files on your machine — `read_text('~/.ssh/id_ed25519')`, `read_csv(...)`,
`glob('~/**')`, or just `SELECT * FROM 'file.csv'` — and those are plain
`SELECT`s that a read-only transaction does not stop, while every row the
assistant reads goes to the AI provider. DuckDB can switch file access off,
but only for a whole database instance and never back on, so doing it on your
connection would take `read_csv` away from you too; opening the file a second
time just for the assistant is not safe either (it would drop DuckDB's lock on
the file when it closes, and Windows refuses it). So on DuckDB connections the
assistant gets no `run_sql` tool: it answers from the table and column names
and gives you SQL to run yourself.

> **What this still does not cover** (all of it measured against PostgreSQL 17
> and MySQL 8.4, not inferred):
>
> - **Temporary objects are exempt on both engines.** A read-only transaction
>   only protects non-temporary tables and sequences, so a write to a temp table
>   the session already holds still succeeds.
> - **On MySQL, DDL escapes the transaction.** `CREATE TABLE` performs an
>   implicit commit before it runs, so the read-only transaction does not refuse
>   it — what stops DDL there is the statement whitelist above, not the
>   database. (PostgreSQL refuses DDL properly.)
> - **Writes to other systems.** A function reaching out through `dblink` /
>   `postgres_fdw`, or writing a file, is outside what this can see.
> - **Reading is not limited at all.** Every row the assistant reads is sent to
>   the AI provider.
>
> If you need a hard guarantee, point the connection at **read-only
> credentials**; that is the only thing this client cannot talk its way around.

While the assistant is working, a **Stop** button cancels the query it is
running and ends the round trip. Switching connections or schemas, clearing the
conversation, and reloading the config cancel it too, so a discarded reply does
not leave a query running.

Every query it ran is listed above the answer,
so you can check what it looked at. The conversation is cleared when you switch
connections (the schema in the prompt changes) and is not persisted to disk.

## Coding agent (`agent`)

Use Claude Code or Codex for the **Chat** pane and the **AI** field above the
editor, instead of the built-in assistant of the `ai` section. Queryfolio starts
the `claude` / `codex` command you have installed and uses its own login (your
subscription); there is no API key to configure. How it works, what the agent is
told and how approvals are handled: [agent-chat.md](agent-chat.md).

```yaml
agent:
  provider: claude            # claude | codex
  directory: ~/repos/my-app   # optional
  directories:                # optional, by connection name
    reporting: ~/repos/reporting
  auto_accept_edits: true     # optional (default: true)
```

| Key | Required | Description |
|-----|----------|-------------|
| `provider` | yes | `claude` (Claude Code) or `codex`. Without it (or with `none`) no agent is used and the Chat pane stays the built-in assistant. An unknown value is an error. |
| `directory` | no | Working directory of the agent for every connection: an absolute path, `~` allowed. Default: the query file folder of the connection. Set it to a clone of the application's repository to let the agent read the code; the query file folder stays reachable. |
| `directories` | no | Working directory per connection name. Wins over `directory`. |
| `auto_accept_edits` | no | Default `true`: Claude Code applies file edits inside its directories without asking (its `acceptEdits` mode). Commands always ask for approval in the Chat pane. `false`: every edit asks too. Codex follows its own `~/.codex/config.toml`. |

The directory must exist when the agent starts. A relative path is an error.

On macOS / Linux `claude` / `codex` are started through your login shell (so the
PATH of your terminal applies, including what `.zshrc` adds). On Windows they are
looked up on PATH (`.exe` / `.cmd`); the Windows side has not been tried on a real
machine. The agent settings can also
come from `config_override_command`, like any other key.

With an agent configured, the other AI helpers (Explain SQL, Fix with AI,
EXPLAIN analysis) keep using the `ai` section.

## Auto `LIMIT` (`default_limit`)

`default_limit` appends `LIMIT n` to `SELECT` statements that do not already have
one, to avoid accidentally fetching huge result sets.

```yaml
default_limit: 500   # default: 500; set 0 to disable
```

Sub-query `LIMIT`s, `FOR UPDATE`, and similar cases are skipped conservatively.

## Notification when a long query finishes (`notify_long_query_seconds`)

When a query from the editor (a single statement, a selection run statement by statement, the
Run and Log re-fetch or Explain) takes at least this many seconds and the Queryfolio window is
**not** in front when it ends, Queryfolio shows an OS notification. Bringing the window back to
the front (clicking the notification does that) selects the result tab of that query.

```yaml
notify_long_query_seconds: 20   # default: 20; set 0 to turn it off
```

- The notification shows the connection name, whether the query finished / failed / was
  cancelled, the row count and the elapsed time — **never the SQL or any result value**
  (notifications stay in the OS notification center).
- Nothing is shown while the window has the focus, or for queries shorter than the threshold.
  Queries the AI chat runs are not notified.
- If notifications are turned off for Queryfolio in the OS settings (macOS: System Settings ›
  Notifications), nothing appears.

## Query file storage (`sqlfiles_dir`, `folder_name`)

Queryfolio auto-saves per-connection query files as
`<sqlfiles_dir>/<folder>/<name>.sql`.

```yaml
sqlfiles_dir: ~/queries   # default: ~/.config/queryfolio/sqlfiles
```

The `<folder>` name is chosen per connection:

- If the server sets `folder_name`, that is used.
- Otherwise it is built as `<host>_<engine>_<schema>_<user>` (the connection
  `name` is **not** used; path separators are sanitized).

For example, the `dev-postgres` connection above resolves to
`localhost_postgres_development_db_dev_user`. Set `folder_name` to pin the folder
so it does not move when you change `host`/`schema`/etc.:

```yaml
- name: dev-postgres
  folder_name: dev-pg
  engine: postgres
  # ...
```

> If you rename a connection's folder (or change the fields it is derived from),
> existing query files stay in the old folder.

Each folder also gets an auto-generated `_queryfolio.md` describing the connection
(non-secret info only). It is not a `.sql` file, so it never shows up in the
file list or search.

## Environment variable override (`QUERYFOLIO_CONFIG_YAML`)

Setting the `QUERYFOLIO_CONFIG_YAML` environment variable replaces the **entire**
config file with the variable's contents. This is a development / testing hook
(GUI apps launched from Finder/Dock do not inherit shell environment variables,
so this mainly applies when launching from a terminal). While it is set, the
in-app config editor has no file to write and returns an error.

## Full example

See [`config.example.yaml`](../config.example.yaml) for a complete, annotated
example covering every key above.
