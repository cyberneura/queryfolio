# Agent chat (Claude Code / Codex)

With an `agent:` section in the config, the **Chat** pane and the **AI** field
above the editor talk to a coding agent — [Claude Code](https://claude.com/claude-code)
or [Codex](https://developers.openai.com/codex) — instead of the built-in
assistant. Queryfolio starts the `claude` / `codex` command installed on your
machine as a child process and uses the login that command already has (your
subscription). No API key is configured in Queryfolio. See
[settings.md](settings.md#coding-agent-agent) for the keys.

## What the agent gets

- **A working directory.** By default the query file folder of the selected
  connection (it holds your `.sql` files and `_queryfolio.md`, which describes
  the connection without secrets). `agent.directory`, or
  `agent.directories.<connection>`, points it somewhere else — typically a
  clone of the application's repository, so that the agent can read the models
  and migrations while it writes queries. The query file folder then stays
  reachable (`--add-dir` for Claude Code, a writable root for Codex). The
  directory can also be changed for one chat in the pane's header.
- **The editor context, with every message**: the connection name and engine,
  the active database, the absolute path of the query file that is open, and
  the statement at the cursor. The first message of a chat also carries the
  table and column names (up to 8,000 characters). The open file is saved
  before the message is sent, so the agent reads what the editor shows.
- **The Queryfolio skill**, built into the app, so it matches the app version
  and does not have to be installed. The first message of a chat carries the
  body of [`skills/queryfolio/SKILL.md`](../skills/queryfolio/SKILL.md). Its
  reference files (how to connect to each engine, TLS, SSH, settings, how to use
  the app, what to write per engine) are written to
  `~/.config/queryfolio/skill/` when an agent starts, and the agent opens the
  one a question needs, so you can ask it about Queryfolio too. Edits to that
  copy are overwritten. On SQL connections every message also repeats the short rule for
  **Run and Log**: the agent puts a `-- 📝 <label>` marker above the statements
  it writes, you run them one at a time, and it reads the result that Queryfolio writes below
  them. (The AI field above the editor gets neither.)
- It does **not** get passwords, and it has no database connection: it edits
  files, and you run the SQL in Queryfolio. **Query results reach it only
  through files**: what Run and Log wrote into a query file (or an `out=` file)
  is readable by the agent, and what it reads is sent to its AI provider. Remove
  the marker before you run a statement whose result must not go there. (An agent that
  is allowed to run commands could of course start a database client itself;
  that goes through the approval described below.)
- Host and user names are not put into the prompt as such, but the agent can see
  them: the default query folder name is built from host, engine, database and
  user (set `folder_name` on the connection to choose another), and
  `_queryfolio.md` in that folder lists host, port, user and the SSH tunnel
  endpoint.

When the agent edits the open query file, the change appears in the editor: the
external-change watcher reloads the file when a turn ends (unsaved edits made in
the meantime are merged, or flagged as a conflict).

## The working directory must be one you trust

Starting an agent in a directory is the same as running `claude` / `codex` there
in a terminal and answering "yes, I trust this folder": Claude Code loads the
settings, hooks and MCP servers that the directory's project configuration
declares, before any tool approval is asked. The default (your own query file
folder) is safe by construction; point `agent.directory` only at repositories
you would open with the agent anyway.

## Approvals

Approvals are never bypassed (`--dangerously-skip-permissions` and the like are
not used, and a test keeps them out of the command lines).

- **Claude Code** routes its permission prompts to the Chat pane
  (`--permission-prompt-tool stdio`), where each request is shown with
  **Allow** / **Deny**. With `agent.auto_accept_edits` (the default) it runs in
  `acceptEdits` mode: file edits inside the working directory and the query
  file folder are applied without asking. Everything else — commands, network
  access — still asks.
- **Codex** keeps the sandbox and approval policy of your `~/.codex/config.toml`
  and asks through the same pane.
- The **AI field above the editor** runs the agent once, without a
  conversation, and nobody is there to answer a prompt, so edits are applied
  directly whatever `auto_accept_edits` says (the instruction is the request to
  edit). Claude Code is given only its file tools (`--tools
  Read,Edit,Write,Glob,Grep`: no shell, no web access) and no MCP servers.
  Codex runs with `--sandbox workspace-write`: what it does, commands included,
  is confined to writes inside the working directory and the query file folder,
  without network access. The prompt is passed on stdin, not on the command
  line. The agent's final message is shown as a notification, and **Stop** ends
  the run (edits already made stay). The run is refused while the open file has
  changes that could not be saved.

These approvals guard against what the *agent* decides to do. They are not a
boundary against Queryfolio's own window: like every other action of the app
(running SQL with Writable on, editing the config), the approval buttons are
part of its UI.

## Conversations

One conversation per connection. Switching connections shows that connection's
conversation; the agents keep running until **New chat**, a config reload, or
quitting Queryfolio. The agent is not started when the pane opens but by the
first message. Each agent runs in its own process group: stopping it sends
SIGTERM to the group (so the agent can stop its own tools), then SIGKILL, which
also ends commands the agent left running — except ones that detached
themselves on purpose. (Process groups are a Unix mechanism; on Windows only the
agent process itself is ended.) Messages sent while the agent is answering are
queued and sent in order; **Stop** holds the queue until **Resume**.

## Where the code comes from

The protocol engines (Claude Code stream-json, Codex app-server JSON-RPC, the
common chat items, questions, sanitized Markdown, code copying) come from the
shared chat engine [cyberneura/beckwell-ai-chat](https://github.com/cyberneura/beckwell-ai-chat)
(MIT, started as Cyberneura's Beckwell), a git submodule at `vendor/beckwell-ai-chat`
imported as `$ai-chat/...`. Run `git submodule update --init` after cloning.
Beckwell, Astragal and Kayoiji use the same engine. `src/lib/agentChat/agents.ts`
picks the protocol and makes Codex identify the client as Queryfolio.
`queue.ts` and `scroll.ts` were ported from Astragal, and
`src-tauri/src/agent_process.rs` adapts Astragal's process supervision.

Queryfolio's own parts: the process layer resolves the working
directory and the command line in the backend from the connection (the webview
does not pass a command line), goes through the user's login shell on every
launch, puts each agent in its own process group, and adds the one-shot run. Astragal's DOM renderer (`pane.ts`) is
replaced by `src/lib/agentChat/conversations.svelte.ts` (state) and
`src/lib/components/AgentChatPane.svelte`. History selection and model
switching are not exposed.

Change the engine in its own repository and push it first, then bump the
submodule here; run `pnpm test` and `pnpm check`, and exercise both providers in
the app.
