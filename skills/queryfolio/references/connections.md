# Connections

## Where they are defined

`~/.config/queryfolio/config.yml` (`config.yaml` is read when `config.yml` does not exist), in
the top-level list `servers`. Ways to add one:

- **In a form:** the pencil button in the CONNECTIONS header. It shows only the fields the chosen
  engine uses, and **Test connection** connects once without saving. Recommended when the user
  has to enter a password. Saving rewrites the file and removes comments (it asks first).
- **A SQLite / DuckDB file:** while there are no connections, **Open SQLite / DuckDB file…** in
  the CONNECTIONS pane.
- **As text:** Config → Edit config.yml. Saving there reloads the connections. After editing
  the file with another editor, use Config → Reload config file (this closes the open tabs).

When `config_override_command` provides `servers`, that list replaces the local one completely: a
connection added to `config.yml` does not appear, and the form is read-only. Edit the source (for
example the 1Password item) instead.

## Keys

| Key | Meaning |
|---|---|
| `name` | Required. Name in the list |
| `engine` | Required. See the engines below |
| `description` | Free text |
| `host`, `port` | Server. Default `localhost` and the engine's port. With an SSH tunnel: as seen from the SSH host |
| `schema` | Database to open. **Means something else for some engines**, see below |
| `user`, `password` | Login |
| `password_command` | Command that prints the password. Not together with `password`. See [secrets-tls-ssh.md](secrets-tls-ssh.md) |
| `ssl_mode`, `ssl_root_cert` | TLS of MySQL / PostgreSQL / SQL Server. See [secrets-tls-ssh.md](secrets-tls-ssh.md) |
| `tls` | `true`: `https` for Elasticsearch and a DynamoDB endpoint override, TLS for Redis, and `verify-full` for MySQL / PostgreSQL / SQL Server unless `ssl_mode` is set |
| `ssh_tunnel` | See [secrets-tls-ssh.md](secrets-tls-ssh.md) |
| `aws_profile` | DynamoDB only |
| `readonly` | `true`: refuses writes; the toolbar switch cannot allow them |
| `allow_dangerous_statements` | `true`: allows `DROP` / `TRUNCATE` and `UPDATE` / `DELETE` without `WHERE`, after a confirmation. For a single statement, `-- @allow_dangerous_statements` above it does the same |
| `color` | CSS color name or `#rrggbb` / `#rgb` shown on the connection |
| `folder_name` | Fixed name of the query file folder |
| `template` | Name of a `server_templates` entry to inherit from |

There is no `database`, `region`, `url`, `dsn`, `ssl` or `type` key. An unknown key in a
connection is ignored without an error.

## PostgreSQL

Default port 5432.

```yaml
servers:
  - name: dev-postgres
    engine: postgres
    host: localhost
    port: 5432
    schema: development_db
    user: dev_user
    password: your_password
```

`schema` is the **database**, not a PostgreSQL schema such as `public`. Without it, the TABLES
pane lists the databases first.

## MySQL / MariaDB

Default port 3306. `engine: mysql` for both.

```yaml
servers:
  - name: dev-mysql
    engine: mysql
    host: localhost
    port: 3306
    schema: shop
    user: shop_user
    password: your_password
```

## SQLite

Put the path of the file in `schema` (`~` is expanded). The file must exist already; Queryfolio does
not create it. No host, port, user or password.

```yaml
servers:
  - name: local-sqlite
    engine: sqlite
    schema: ~/data/example.sqlite3
```

## DuckDB

Like SQLite.

```yaml
servers:
  - name: local-duckdb
    engine: duckdb
    schema: ~/data/example.duckdb
```

## Microsoft SQL Server

Default port 1433. `schema` is the database (`master` when omitted). Only SQL Server
authentication (`user` / `password`) works: no Windows authentication, no Azure AD, no named
instances (use the instance's port).

```yaml
servers:
  - name: dev-mssql
    engine: mssql
    host: localhost
    port: 1433
    schema: AdventureWorks
    user: app_user
    password: your_password
```

## Redis / Valkey

Default port 6379. `schema` is the database number (default `0`). `user` is only needed for ACL
users. `tls: true` verifies the certificate against the system's trusted CAs; a private CA cannot
be given.

```yaml
servers:
  - name: local-redis
    engine: redis
    host: localhost
    port: 6379
    schema: "0"
```

## Elasticsearch / OpenSearch

Default port 9200. `user` / `password` are HTTP Basic authentication; API keys are not supported.
`tls: true` switches to `https`. `schema` is not used.

```yaml
servers:
  - name: local-elasticsearch
    engine: elasticsearch
    host: localhost
    port: 9200
    # tls: true
    # user: elastic
    # password: your_password
```

## DynamoDB

`schema` is the **AWS region** and is required. Leave `host` out to use the AWS endpoint.

```yaml
servers:
  - name: aws-dynamodb
    engine: dynamodb
    schema: ap-northeast-1
    aws_profile: my-profile
```

Credentials, first match wins:

1. `user` = access key ID and `password` = secret access key (both or neither),
2. `aws_profile` = a profile in `~/.aws`: static keys, `credential_process`, `role_arn`, or one
   signed in with `aws login` / `aws sso login` (an SSO profile needs `sso_account_id` and
   `sso_role_name`). When the session has ended, connecting fails until the user signs in again
   with the AWS CLI,
3. the default AWS chain: environment variables, the `AWS_PROFILE` or `default` profile, web
   identity, ECS, instance metadata. An app started from Finder / Dock does not see variables
   exported in a shell.

Temporary keys with a session token cannot be written into `user` / `password`; put them in a
profile. The IAM identity needs `dynamodb:PartiQLSelect` (and `PartiQLInsert` / `PartiQLUpdate` /
`PartiQLDelete` to write), and `ListTables` / `DescribeTable` for the TABLES pane.

For [dynamodb-local](https://docs.aws.amazon.com/amazondynamodb/latest/developerguide/DynamoDBLocal.html),
`host` / `port` (default 8000) override the endpoint. A region and letters-and-digits dummy keys
are still needed:

```yaml
servers:
  - name: local-dynamodb
    engine: dynamodb
    schema: us-east-1
    host: 127.0.0.1
    port: 8000
    user: dummyAccessKey
    password: dummySecretKey
```

## Groups and templates

A group is an entry with `group_name` and its own `servers` list. It may only have those two keys
and `color`, and groups cannot be nested. A template under `server_templates` holds shared keys;
keys on the connection win.

```yaml
server_templates:
  - name: shop-db
    engine: mysql
    host: db.example.com
    user: reader
    password: your_password

servers:
  - group_name: production
    color: "#b91c1c"
    servers:
      - name: shop
        template: shop-db
        schema: shop
        readonly: true
      - name: reporting
        template: shop-db
        schema: reporting
        readonly: true
  - name: local-sqlite
    engine: sqlite
    schema: ~/data/example.sqlite3
```

## When it does not connect

- Selecting a connection does not connect. It connects when a file is opened, a query runs or the
  TABLES pane is opened, so that is when the error appears.
- **`'sql_servers' … was renamed to 'servers'`**: use `servers` / `server_templates`.
- **The new connection is not in the list**: the config was not reloaded, or
  `config_override_command` provides `servers`.
- **`set schema to the AWS region`** (DynamoDB): `schema` is missing, often because `region:` was
  written instead.
- **A setting seems to have no effect**: check the spelling against the table above.
- **`Host key for … does not match known_hosts`**: the SSH host's key changed. Check that this
  was expected before removing the old line from `~/.ssh/known_hosts`.
- **The certificate is rejected through an SSH tunnel**: see the TLS part of
  [secrets-tls-ssh.md](secrets-tls-ssh.md).
- Hover a connection to see what it really uses (host, TLS mode, tunnel), or run
  `queryfolio --list-servers`. `invalid` in its `SSL` column means the connection cannot connect
  with these settings.
