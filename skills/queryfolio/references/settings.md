# Other settings

Top-level keys of `config.yml`. Most are also in Config → Settings… (Cmd+, / Ctrl+,). For
connections see [connections.md](connections.md).

| Key | Default | Meaning |
|---|---|---|
| `default_limit` | `500` | `LIMIT` added to a `SELECT` without one (`TOP` on SQL Server). `0` turns it off |
| `notify_long_query_seconds` | `20` | OS notification when a query that took this long ends while the window is in the background. `0` turns it off |
| `sqlfiles_dir` | `~/.config/queryfolio/sqlfiles` | Where query files are kept. A relative path starts at `~/.config/queryfolio` |
| `config_override_command` | – | See [secrets-tls-ssh.md](secrets-tls-ssh.md) |
| `config_override_write_command` | – | See [secrets-tls-ssh.md](secrets-tls-ssh.md) |
| `server_templates` | – | See [connections.md](connections.md) |
| `ai` | – | Built-in AI features |
| `agent` | – | Claude Code / Codex in the chat pane |

Reopening the last session's tabs is turned on and off in Settings > Startup; it is not in the file.

## Built-in AI (`ai`)

SQL from a description, Fix with AI, explanation of a statement or a plan, and the chat pane when no
`agent` is set. Works with OpenAI or a server with the same API (`base_url`). `api_key` is always
required; for a local server that does not check it, write any value.

```yaml
ai:
  provider: openai
  api_key: sk-your-api-key
  # model: gpt-6-luna
  # base_url: https://api.openai.com/v1
```

The API key is better kept in the YAML of `config_override_command`. The helpers send table and
column names, statements, plans and error messages, not rows. The built-in **chat** runs read-only
queries itself and sends the rows it reads (on DuckDB it runs none).

## Coding agent (`agent`)

The chat pane and the AI field above the editor use the installed `claude` or `codex` command with its
own login. No API key is needed.

```yaml
agent:
  provider: claude            # claude | codex
  directory: ~/repos/my-app   # optional: where the agent works
  directories:                # optional: per connection name
    reporting: ~/repos/reporting
  auto_accept_edits: true     # optional, Claude Code: edit files without asking
```

Without `directory`, the agent works in the connection's query file folder. A directory must exist,
be an absolute path (`~` works), and be one the user trusts: the agent loads that project's settings.
Commands the agent wants to run ask for approval in the pane (Codex follows `~/.codex/config.toml`).
The agent has no database connection. It sees results only in files, for example through Run and Log.
