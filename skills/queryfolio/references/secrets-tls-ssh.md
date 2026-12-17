# Passwords, TLS and SSH tunnels

## Passwords

Three ways, from the safest:

1. **`password_command`** on the connection. Its output is the password, fetched when the
   connection opens:

   ```yaml
   servers:
     - name: prod
       engine: postgres
       host: db.example.com
       schema: app
       user: app
       password_command: op read "op://<vault>/<item>/password"
   ```

2. **`config_override_command`** at the top level. Its output is YAML that is merged over
   `config.yml`, so whole connection lists and API keys can live in 1Password:

   ```yaml
   config_override_command: op read "op://<vault>/<item>/config-yaml"
   ```

   Mappings are merged key by key; lists (also `servers`) and single values are replaced. The
   result is kept until the config is reloaded. Config → View override config yaml shows it.

   To edit that YAML in the app and save it back, add `config_override_write_command`, which gets
   the edited YAML on stdin. The menu item is then Config → Edit override config yaml. It works
   only in the local `config.yml`. With a 1Password Document item:

   ```yaml
   config_override_command: op document get <item> --vault <vault>
   config_override_write_command: op document edit <item> --vault <vault> -
   ```

   There is no `op write`, and `op item edit` takes only JSON on stdin, so a field read with
   `op read` needs a small script:
   [docs/settings.md](https://github.com/cyberneura/queryfolio/blob/main/docs/settings.md#saving-the-override-yaml-from-the-app-config_override_write_command)

3. **`password`** in plain text. The app keeps `config.yml` readable only by the owner.

Both commands run **without a shell**: no pipes, redirects or `$VARIABLES`; put those in a script.
`/opt/homebrew/bin` and `/usr/local/bin` are added to the PATH, and there is a 60-second limit.
Whoever can change the source of these commands can run commands on the user's machine.

`password` and `password_command` together are an error, also when one comes from a template
(`password: null` removes the template's). SQLite and DuckDB have no password.

### Short-lived passwords (AWS RDS IAM)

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
```

On PostgreSQL and MySQL, an expired password is fetched again and the connection is retried. On
the other engines, close the connection's tabs or reload the config to fetch a new one.

## TLS for MySQL / PostgreSQL / SQL Server

| `ssl_mode` | Encrypted | Certificate verified | Host name verified |
|---|---|---|---|
| `disable` | no | – | – |
| `prefer` (default) | if the server can, else **plain text** (SQL Server: see below) | no | no |
| `require` | yes | no | no |
| `verify-ca` | yes | yes | no (SQL Server: yes) |
| `verify-full` | yes | yes | yes |

- `tls: true` means `verify-full` when `ssl_mode` is not set; a set `ssl_mode` wins. Recommend it for anything that is
  reached over the internet without a tunnel: the default does not protect the connection.
- `ssl_root_cert` is the path of a CA certificate (PEM) for a private CA, for example the RDS
  bundle. It only works with `verify-ca` / `verify-full`; with another mode it is an error.
- SQL Server with `prefer`: the login is always encrypted, but queries and results only when the
  server asks for encryption, even if it supports TLS. Use `require` or stricter to be sure. With
  `disable`, the server can still insist on encryption.

```yaml
servers:
  - name: prod-postgres
    engine: postgres
    host: db.example.com
    schema: production_db
    user: readonly_user
    password_command: op read "op://<vault>/<item>/password"
    ssl_mode: verify-full
    ssl_root_cert: ~/.config/queryfolio/certs/rds-ca.pem
    readonly: true
```

**Through an SSH tunnel** the app connects to `127.0.0.1`:

- MySQL / PostgreSQL: `verify-full` (and `tls: true`) fails on the host name. Use `require`, or leave
  TLS unset. SSH encrypts only up to the SSH host; on the way from there to a database on another
  machine, `require` still encrypts.
- Redis: `tls: true` fails on the host name.
- SQL Server and Elasticsearch compare the certificate with the configured `host`, so they work.

## SSH tunnels

Available for every engine except SQLite, DuckDB and DynamoDB. `host` and `port` of the connection
are then the database **as seen from the SSH host** (often `localhost`).

**Simple: host, user and one way to log in**

```yaml
servers:
  - name: remote-db
    engine: postgres
    host: localhost
    schema: remote_db
    user: remote_user
    password: your_password
    ssh_tunnel:
      host: ssh.example.com
      port: 22
      user: ssh_user
      private_key_path: ~/.ssh/id_ed25519
      # private_key_passphrase: …
      # or: password: …
      # or neither: the SSH agent is used
```

With the SSH agent, the socket comes from `identity_agent` in `ssh_tunnel`, then `IdentityAgent` in
`~/.ssh/config`, then `SSH_AUTH_SOCK`. For the 1Password agent:
`identity_agent: ~/Library/Group Containers/2BUA8C4S2C.com.1password/t/agent.sock`.

**Several hops (bastion, ProxyJump): use a `Host` of `~/.ssh/config`**

```yaml
servers:
  - name: behind-bastion
    engine: mysql
    host: db.internal
    schema: shop
    user: shop_user
    password: your_password
    ssh_tunnel:
      ssh_config: my-bastion-alias
```

The system `ssh` opens the tunnel, so everything in `~/.ssh/config` works. The other `ssh_tunnel`
keys are ignored. `ssh` cannot ask anything here: if it fails on an unknown host key or a
passphrase, connect once with `ssh my-bastion-alias` in a terminal and load the key into the agent.
