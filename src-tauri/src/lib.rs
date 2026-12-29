mod about;
mod agent;
mod agent_process;
mod ai;
mod cli;
mod cli_install;
mod color;
mod config;
mod connections;
mod db;
mod dump;
mod engines;
pub mod exec_disclaimed;
mod history;
mod history_stats;
mod meta_commands;
mod notify;
mod process_list;
mod error;
mod folder_meta;
mod query_files;
#[cfg(target_os = "macos")]
mod quit;
mod router;
mod run_log_output;
mod schema_info;
mod settings;
mod skill_files;
mod third_party_notices;
mod tunnel;
mod update;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use config::{AppConfig, ConfigInfo, ConnectionInfo, ServerConfig};
use db::{CancelRegistry, DbManager, DbPool, QueryResult, QueryRuns, DEFAULT_MAX_ROWS};
use error::AppError;

/// State for handing "targets to open" that arrive while running over to the frontend.
/// The frontend listener is registered in onMount (after the webview is ready), so a
/// deep link / CLI that arrives earlier would miss the `open-query-file` event. Until
/// ready, targets are queued and handed over together by frontend_ready (a single Mutex
/// serializes the ready check and push/drain, preventing misses and double delivery).
#[derive(Default)]
struct LiveDelivery {
    /// Whether the frontend listener is ready (becomes true in frontend_ready).
    ready: bool,
    /// Targets to open that arrived before ready (drained and handed over by frontend_ready).
    pending: Vec<router::OpenTarget>,
    /// Resolution-failure messages that arrived before ready (drained and handed over by frontend_ready).
    /// Like successful targets, emitting before the listener is ready would be missed, so they are queued.
    pending_errors: Vec<String>,
}

/// Shared state of the whole app.
#[derive(Default)]
struct AppState {
    /// Session cache of the merged config (after config_override_command is applied).
    /// The fetch command runs an external process, so it is not run every time
    /// (cleared by reset_connections and fetched again).
    config: tokio::sync::Mutex<Option<Arc<AppConfig>>>,
    /// Cache of connection configs. Updated by get_connections.
    /// It contains secrets such as passwords, so it is not passed to the frontend.
    servers: tokio::sync::Mutex<Option<Vec<ServerConfig>>>,
    db: DbManager,
    /// Cancel registry for running queries (per connection name).
    query_cancels: CancelRegistry,
    /// Every run_query in flight (the fallback of cancel_query, see QueryRuns)
    query_runs: QueryRuns,
    /// Query execution history recording (holds a per-connection line count cache).
    history: history::HistoryManager,
    /// Cache of schema information (tables and columns).
    /// Shared by the schema browser and SQL completion (get_schema_map).
    schema_cache: schema_info::SchemaCache,
    /// Session cache of the AI config (cleared by reset_connections).
    /// The outer None means unresolved. It contains the api_key, so it is not passed to the
    /// frontend; get_ai_info returns only configured / model.
    ai: tokio::sync::Mutex<Option<Option<ai::AiConfig>>>,
    /// The route to open that was specified at startup via a `queryfolio://` deep link / CLI
    /// subcommand (None if none). The frontend takes it out exactly once after startup via
    /// frontend_ready (it disappears once taken). Routes opened while running are delivered
    /// to the frontend via live (event / queue), so they are not stored here.
    launch_route: std::sync::Mutex<Option<router::Route>>,
    /// Handing over targets to open that arrive while running (guards against misses before the listener is ready).
    live: std::sync::Mutex<LiveDelivery>,
    /// AI chat abort requests (per connection name).
    chat_cancels: ChatCancels,
    /// Running dumps (dump ID numbered by the frontend -> its cancel token)
    dumps: std::sync::Mutex<std::collections::HashMap<String, tokio_util::sync::CancellationToken>>,
    /// Changes of the result grid waiting for Submit, as last reported by the frontend
    /// (CYBERNEURA-DEV-1657)
    pending_changes: std::sync::atomic::AtomicU32,
    /// Quitting with open manual transactions (CYBERNEURA-DEV-1398) or pending changes: set once
    /// the user chose to give them up and quit, so the exit that follows is not held again
    exit_confirmed: std::sync::atomic::AtomicBool,
    /// The quit confirmation is showing (a second Cmd+Q / close does not open another)
    exit_prompt_open: std::sync::atomic::AtomicBool,
    /// The newest query file search id seen (numbered by the frontend). A search runs only
    /// while it is the newest, so a new search or `cancel_query_file_search` stops the older one.
    /// Arc because the search loop runs in spawn_blocking
    file_search_latest: Arc<std::sync::atomic::AtomicU64>,
}

/// Upper limit of IDs for which abort requests are remembered (they are kept to guard against
/// missed requests that never started, so old ones are dropped to keep it from growing without bound).
const CHAT_CANCEL_HISTORY_MAX: usize = 256;

/// Interval (ms) at which an agent's query execution checks for an abort request.
/// An abort that arrives before run_query_cancellable registers with the cancel registry
/// does not take effect via the registry, so it is watched for separately.
const CHAT_CANCEL_POLL_INTERVAL_MS: u64 = 200;

/// Holds AI chat (agent) abort requests **per request**.
///
/// Query cancellation (CancelRegistry) only stops "the one that is running"; it cannot stop
/// waiting for the model's response or the next tool round trip, so a mechanism to stop
/// the round trips themselves is needed. With a per-connection counter, (1) when two
/// requests run at once on the same connection, you cannot tell which to stop, and (2) an
/// abort that arrives right after starting is absorbed into the "baseline value at start",
/// so the request ID numbered by the frontend is used as is. If the ID is remembered, an
/// abort that arrived before the command started running is also caught by the entry check.
#[derive(Default)]
struct ChatCancels {
    inner: tokio::sync::Mutex<ChatCancelState>,
}

#[derive(Default)]
struct ChatCancelState {
    cancelled: std::collections::HashSet<String>,
    /// Insertion order (old ones are dropped first when the limit is exceeded)
    order: std::collections::VecDeque<String>,
}

impl ChatCancels {
    /// Requests an abort of the request (records it even if it has not started yet).
    async fn request(&self, request_id: &str) {
        let mut state = self.inner.lock().await;
        if state.cancelled.insert(request_id.to_string()) {
            state.order.push_back(request_id.to_string());
            while state.order.len() > CHAT_CANCEL_HISTORY_MAX {
                if let Some(old) = state.order.pop_front() {
                    state.cancelled.remove(&old);
                }
            }
        }
    }

    /// Whether an abort has been requested for this request.
    async fn is_cancelled(&self, request_id: &str) -> bool {
        self.inner.lock().await.cancelled.contains(request_id)
    }

    /// Discards the record of finished requests.
    async fn finish(&self, request_id: &str) {
        let mut state = self.inner.lock().await;
        if state.cancelled.remove(request_id) {
            state.order.retain(|id| id != request_id);
        }
    }
}

/// Key for the cancel registry in which AI chat tool executions are registered.
/// It includes the request ID so that it does not collide with user queries (keyed by
/// connection name) and so that, even when multiple round trips run on the same
/// connection, they do not overwrite each other's entries (CancelRegistry replaces a registration with the same key).
fn chat_cancel_key(connection: &str, request_id: &str) -> String {
    format!("{connection}\u{1}ai-chat\u{1}{request_id}")
}

impl AppState {
    /// Resolves the merged config (with a session cache).
    /// config_override_command is an external command such as 1Password that takes several
    /// seconds and may demand Touch ID, so it is not run on every query execution.
    /// Cleared by reset_connections.
    /// Builds the state with the merged config cached, when the pre-startup CLI write
    /// (`apply_cli_write_route`) has already resolved it.
    ///
    /// `config_override_command` spawns an external process such as 1Password, so it must not
    /// run twice in one CLI launch: besides being slow / showing Touch ID twice, if the fetched
    /// result changes, **the write and the read would use different snapshots**, and the file
    /// that was written could not be opened (sqlfiles_dir and the connection list would disagree).
    fn with_config(config: Option<Arc<AppConfig>>) -> Self {
        Self {
            config: tokio::sync::Mutex::new(config),
            ..Default::default()
        }
    }

    async fn resolve_config(&self) -> Result<Arc<AppConfig>, AppError> {
        let mut cached = self.config.lock().await;
        if let Some(config) = cached.as_ref() {
            return Ok(config.clone());
        }
        let config = Arc::new(AppConfig::load_merged().await?);
        *cached = Some(config.clone());
        Ok(config)
    }

    async fn resolve_default_limit(&self) -> Result<u64, AppError> {
        Ok(self.resolve_config().await?.default_limit())
    }

    /// Resolves the query file storage directory.
    /// config.yml is edited by hand, so if sqlfiles_dir changes while saving an open file,
    /// unsaved content would be written to the new directory. The merged config cache is fixed
    /// until reload (reset_connections), so the save destination of dirty files is also
    /// fixed to the directory at load time.
    async fn resolve_sqlfiles_dir(&self) -> Result<PathBuf, AppError> {
        self.resolve_config().await?.resolve_sqlfiles_dir()
    }

    /// Builds the table of query file storage folder name -> connection name (in config order).
    /// Used to resolve which connection a file belongs to from a path specified via
    /// `queryfolio://open/<path>` / CLI (router::resolve_open_target).
    async fn folder_connection_map(&self) -> Result<Vec<(String, String)>, AppError> {
        let servers = self.resolve_config().await?.resolve_servers()?;
        Ok(servers
            .iter()
            .map(|s| (s.sqlfiles_folder_name(), s.name.clone()))
            .collect())
    }

    /// Resolves a route (deep link / CLI) to the query file to open (connection + file name).
    /// It is an error unless it is a query file with the connection engine's extension in a
    /// connection folder under the storage directory.
    /// Known limitation: the validation here and the actual load (read_query_file) are
    /// separate calls, and if a config reload happens in between, the folder / extension
    /// resolution results can diverge (a narrow TOCTOU between the validated config and the
    /// config at load time). Reload is an explicit user action, and both resolutions stay
    /// inside the storage area derived from the config, so this is accepted.
    /// `cwd` is the base directory for resolving relative paths. When a running instance
    /// receives a deep link / CLI, pass the "launch origin directory" (the callback cwd of
    /// single-instance). When None, the current directory of this process is used.
    async fn resolve_route_targets(
        &self,
        route: &router::Route,
        cwd: Option<PathBuf>,
    ) -> Vec<Result<router::OpenTarget, String>> {
        match route {
            // Each path is resolved on its own, in the given order: one bad path does not stop
            // the others (the caller opens the good ones and reports each failure). The error
            // names the path, since several may fail in one call.
            router::Route::OpenFiles { paths } => {
                // The storage directory and the folder table are read once for the whole call
                // (reading the config can run config_override_command, which may take long).
                let base = match self.open_path_base().await {
                    Ok(base) => base,
                    Err(e) => {
                        return paths.iter().map(|p| Err(format!("{e} ({p})"))).collect();
                    }
                };
                // Only the relative resolution of the raw input path is against cwd (the launch origin for a running instance).
                let raw_cwd = cwd.or_else(|| std::env::current_dir().ok());
                let mut results = Vec::with_capacity(paths.len());
                for path in paths {
                    let result = self.resolve_open_path(&base, path, raw_cwd.as_deref()).await;
                    results.push(result.map_err(|e| format!("{e} ({path})")));
                }
                results
            }
            // Specified by connection name + file name (CLI `write`). **Nothing is written here** —
            // the launching process finished the write before starting Tauri
            // (see the documentation of router::Route::WriteFile). This only performs the
            // resolution of "open that file of that connection".
            router::Route::WriteFile {
                connection,
                file_name,
                ..
            } => vec![self
                .resolve_write_target(connection, file_name)
                .await
                .map_err(|e| e.to_string())],
        }
    }

    /// The storage directory and the folder -> connection table that every path of one
    /// `Route::OpenFiles` is validated against.
    async fn open_path_base(&self) -> Result<OpenPathBase, AppError> {
        // resolve_sqlfiles_dir returns a path made absolute against the config directory for
        // relative settings, so making it absolute here is essentially a no-op. It is kept
        // because if the base for path validation stayed relative, the strip_prefix comparison
        // would disagree with the real I/O, so the premise "base is always absolute" is
        // guaranteed right here (std::path::absolute is lexical absolutization that does not touch the FS).
        let sqlfiles_dir = self.resolve_sqlfiles_dir().await?;
        let sqlfiles_dir = std::path::absolute(&sqlfiles_dir).unwrap_or(sqlfiles_dir);
        let folders = self.folder_connection_map().await?;
        Ok(OpenPathBase {
            sqlfiles_dir,
            folders,
        })
    }

    /// Resolves one raw path of `Route::OpenFiles` (see `resolve_route_targets`).
    async fn resolve_open_path(
        &self,
        base: &OpenPathBase,
        raw_path: &str,
        raw_cwd: Option<&Path>,
    ) -> Result<router::OpenTarget, AppError> {
        let sqlfiles_dir = &base.sqlfiles_dir;
        let home = dirs::home_dir();
        let target = router::resolve_open_target(
            sqlfiles_dir,
            &base.folders,
            raw_path,
            home.as_deref(),
            raw_cwd,
        )
        .map_err(|e| AppError::QueryFile(e.to_string()))?;
        let server = self.find_server(&target.connection).await?;
        // Verify that the extension matches the connection engine's. If it does not, "the path
        // validated by router / verify_within_dir" and "the path query_files actually opens after
        // re-attaching the extension" diverge, and the symlink defense no longer applies to the
        // real I/O target (e.g. passing foo.redis to a SQL connection is validated as foo.redis,
        // but the real I/O is foo.redis.sql).
        let ext = engines::capabilities_for_name(&server.engine).file_extension;
        if !target
            .file_name
            .to_ascii_lowercase()
            .ends_with(&format!(".{ext}"))
        {
            return Err(AppError::QueryFile(format!(
                "The file extension does not match the connection's engine \
                 (expected .{ext}): {}",
                target.file_name
            )));
        }
        // Defense in depth: even after passing the lexical validation (router), the connection
        // folder or file may be a symbolic link pointing to something outside the storage area.
        // Canonicalize the path that is actually opened (sqlfiles_dir/<folder>/<file>) and confirm
        // it still stays under the storage directory after resolving links (guaranteeing the
        // requirement "only queryfolio's data storage path is a target" at the entity level).
        let folder = server.sqlfiles_folder_name();
        let concrete = sqlfiles_dir.join(&folder).join(&target.file_name);
        query_files::verify_within_dir(sqlfiles_dir, &concrete)?;
        // Only regular files (after following links). A directory named `x.sql` would fail
        // later with an unclear error, and reading a named pipe with no writer would block
        // the frontend's serial open queue, so the files after it would never open either.
        if !concrete.is_file() {
            return Err(AppError::QueryFile(format!(
                "Not a regular file: {}",
                target.file_name
            )));
        }
        Ok(target)
    }

    /// Resolves the file of `Route::WriteFile` (see `resolve_route_targets`).
    async fn resolve_write_target(
        &self,
        connection: &str,
        file_name: &str,
    ) -> Result<router::OpenTarget, AppError> {
        let server = self.find_server(connection).await?;
        let ext = engines::capabilities_for_name(&server.engine).file_extension;
        // Go through the same normalization as the launching side's write (extension completion /
        // name validation). Using the same function guarantees that "the validated name" and
        // "the name actually written" always match.
        let file_name = query_files::normalize_file_name(file_name, ext)?;
        let sqlfiles_dir = self.resolve_sqlfiles_dir().await?;
        let sqlfiles_dir =
            std::path::absolute(&sqlfiles_dir).unwrap_or(sqlfiles_dir);
        let concrete = sqlfiles_dir
            .join(server.sqlfiles_folder_name())
            .join(&file_name);
        // If the write failed (the file does not exist), return an easy-to-understand message
        // instead of the generic I/O error from canonicalize.
        if !concrete.exists() {
            return Err(AppError::QueryFile(format!(
                "File not found: {}",
                concrete.display()
            )));
        }
        // The same defense in depth as OpenFiles (whether a symlink points
        // outside the storage area).
        query_files::verify_within_dir(&sqlfiles_dir, &concrete)?;
        Ok(router::OpenTarget {
            connection: server.name.clone(),
            file_name,
        })
    }

    async fn find_server(&self, connection: &str) -> Result<ServerConfig, AppError> {
        let mut servers = self.servers.lock().await;
        if servers.is_none() {
            *servers = Some(self.resolve_config().await?.resolve_servers()?);
        }
        servers
            .as_ref()
            .unwrap()
            .iter()
            .find(|s| s.name == connection)
            .cloned()
            .ok_or_else(|| {
                AppError::Config(format!("Connection '{connection}' is not defined in the config"))
            })
    }

    /// Resolves the context required for query file operations:
    /// the storage directory, the connection folder name, and the per-engine file extension.
    /// The folder name is decided in the order folder_name -> <host>_<engine>_<schema>_<user>
    /// (the connection name is not used for the folder name).
    async fn resolve_files_ctx(
        &self,
        connection: &str,
    ) -> Result<(PathBuf, String, &'static str), AppError> {
        let server = self.find_server(connection).await?;
        Ok((
            self.resolve_sqlfiles_dir().await?,
            server.sqlfiles_folder_name(),
            engines::capabilities_for_name(&server.engine).file_extension,
        ))
    }

    /// Writes a meta file describing the connection into the connection's query file folder.
    /// Does nothing if the folder has not been created (does not create an empty folder just for the meta).
    /// Used when creating / saving query files and when refreshing on listing.
    async fn refresh_folder_meta(&self, server: &ServerConfig) -> Result<(), AppError> {
        let dir = query_files::connection_dir(
            &self.resolve_sqlfiles_dir().await?,
            &server.sqlfiles_folder_name(),
        )?;
        folder_meta::write_folder_meta(&dir, server)
    }

    /// Returns the active schema name that becomes the schema cache key
    /// (override > config default > empty string).
    async fn active_schema_key(&self, server: &ServerConfig) -> String {
        match self.db.schema_override(&server.name).await {
            Some(schema) => schema,
            None => server.schema.clone().unwrap_or_default(),
        }
    }

    /// Resolves the AI config (with cache). Ok(None) if not configured.
    /// Looks at the top-level `ai:` of the merged config (the `ai` on the YAML side fetched
    /// by config_override_command takes precedence over the local one as a result of the merge).
    /// Resolution errors (unknown provider etc.) are not cached and are returned every time
    /// (so they can be fixed by editing the config + reloading).
    async fn resolve_ai_config(&self) -> Result<Option<ai::AiConfig>, AppError> {
        let mut cached = self.ai.lock().await;
        if let Some(ai_config) = cached.as_ref() {
            return Ok(ai_config.clone());
        }
        let ai_config = ai::resolve_ai_config(self.resolve_config().await?.ai().as_ref())?;
        *cached = Some(ai_config.clone());
        Ok(ai_config)
    }

    /// Resolves the table -> column name list map (with cache).
    /// Shared by SQL completion (get_schema_map) and the AI SQL generation context.
    async fn resolve_schema_map(
        &self,
        server: &ServerConfig,
        schema_key: &str,
    ) -> Result<std::collections::BTreeMap<String, Vec<String>>, AppError> {
        if let Some(map) = self
            .schema_cache
            .get_schema_map(&server.name, schema_key)
            .await
        {
            return Ok(map);
        }
        if mysql_without_database(server, schema_key) {
            return Ok(Default::default());
        }
        let epoch = self.schema_cache.epoch();
        let all = self
            .db
            .with_pool(server, db::PasswordRetry::Idempotent, |pool| async move {
                schema_info::fetch_all_columns(&pool).await
            })
            .await?;
        let map = all
            .iter()
            .map(|(table, columns)| {
                (
                    table.clone(),
                    columns.iter().map(|c| c.name.clone()).collect(),
                )
            })
            .collect();
        self.schema_cache
            .put_all_columns_if_current(&server.name, schema_key, all, epoch)
            .await;
        Ok(map)
    }

    /// Resolves the coding agent settings (None: no `agent:` provider, the built-in assistant
    /// is used). Parsed from the merged config every time: it is cheap, and a separate cache
    /// would be one more thing reset_connections has to clear.
    async fn resolve_agent_config(&self) -> Result<Option<agent::AgentConfig>, AppError> {
        agent::AgentConfig::from_value(self.resolve_config().await?.agent().as_ref())
    }

    /// Resolves what is needed to start the agent of a connection: the settings and the
    /// directories. The connection's query file folder is created if it does not exist (the
    /// agent runs there by default) and gets its `_queryfolio.md`, which tells the agent which
    /// database the folder is for.
    async fn resolve_agent_launch(
        &self,
        connection: &str,
        chosen_directory: Option<&str>,
    ) -> Result<(agent::AgentConfig, agent::AgentDirectories), AppError> {
        let config = self.resolve_agent_config().await?.ok_or_else(|| {
            AppError::Agent(
                "No agent is configured. Add an 'agent:' section (provider: claude or codex) \
                 to config.yml"
                    .into(),
            )
        })?;
        let server = self.find_server(connection).await?;
        let query_dir = query_files::ensure_connection_dir(
            &self.resolve_sqlfiles_dir().await?,
            &server.sqlfiles_folder_name(),
        )?;
        let query_dir = std::path::absolute(&query_dir).unwrap_or(query_dir);
        // Best effort: a failure to write the meta file does not stop the agent
        let _ = self.refresh_folder_meta(&server).await;
        let dirs = agent::resolve_directories(&config, connection, &query_dir, chosen_directory)?;
        Ok((config, dirs))
    }

    /// Resolves the context common to AI commands (SQL generation / error fixing):
    /// AI config, connection config, active schema name for the prompt, and the schema map.
    /// Returns an error with a guidance message when AI is not configured.
    async fn resolve_ai_context(
        &self,
        connection: &str,
    ) -> Result<
        (
            ai::AiConfig,
            ServerConfig,
            Option<String>,
            std::collections::BTreeMap<String, Vec<String>>,
        ),
        AppError,
    > {
        let ai_config = self.resolve_ai_config().await?.ok_or_else(|| {
            AppError::Ai(
                "AI is not configured. Add an 'ai:' section (provider / api_key) \
                 to config.yml or the YAML fetched by config_override_command"
                    .into(),
            )
        })?;
        let server = self.find_server(connection).await?;
        let schema_key = self.active_schema_key(&server).await;
        let schema_map = self.resolve_schema_map(&server, &schema_key).await?;
        // The schema of sqlite / duckdb is a local DB file path, so it is not included in the prompt
        let is_file_db = matches!(
            server.engine.to_ascii_lowercase().as_str(),
            "sqlite" | "sqlite3" | "duckdb"
        );
        let active_schema =
            (!is_file_db && !schema_key.trim().is_empty()).then_some(schema_key);
        Ok((ai_config, server, active_schema, schema_map))
    }
}

#[tauri::command]
async fn get_connections(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<ConnectionInfo>, AppError> {
    let config = state.resolve_config().await?;
    let servers = config.resolve_servers()?;
    let infos = servers.iter().map(ConnectionInfo::from).collect();
    // Also resolve the AI config from the same merged config and cache it. A resolution error
    // does not break the connection list here; it is returned by the re-resolution in get_ai_info / ai_generate_sql.
    match ai::resolve_ai_config(config.ai().as_ref()) {
        Ok(ai_config) => *state.ai.lock().await = Some(ai_config),
        Err(_) => *state.ai.lock().await = None,
    }
    *state.servers.lock().await = Some(servers);
    Ok(infos)
}

/// Discards the connection config cache, pools and SSH tunnels.
/// Called on reload after the config has been changed.
#[tauri::command]
async fn reset_connections(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
) -> Result<(), AppError> {
    *state.config.lock().await = None;
    *state.servers.lock().await = None;
    *state.ai.lock().await = None;
    state.db.reset().await;
    state.schema_cache.clear().await;
    // The agent provider, its directories and the connections may all have changed: end the
    // running chat agents (the frontend drops its conversations on reload too)
    agent_process::stop_all_chats(&app);
    // Editing the config can change whether config_override_command and
    // config_override_write_command exist, so re-determine the menu item of the override YAML
    rebuild_menu(&app);
    Ok(())
}

// Each argument is an independent option of the frontend's invoke call
#[allow(clippy::too_many_arguments)]
#[tauri::command]
async fn run_query(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
    max_rows: Option<usize>,
    // State of the toolbar's Writable switch. Omitted / false means read-only
    // (the safe default). The config's readonly: true takes precedence over this.
    writable: Option<bool>,
    // Whether to auto-apply the config's default_limit. Applied when omitted (as before).
    // Copy / Export want all rows rather than the display for the result table, so they call with false.
    apply_default_limit: Option<bool>,
    // The Run and Log re-fetch (CYBERNEURA-DEV-1167): see QueryMode::LogRefetch
    log_refetch: Option<Refetch>,
    // The Copy / Export re-fetch (CYBERNEURA-DEV-1572): see QueryMode::FullFetch. Required
    // together with apply_default_limit = false
    full_fetch: Option<Refetch>,
    // Re-run of a result tab (CYBERNEURA-DEV-1658): see QueryMode::Rerun
    rerun: Option<Refetch>,
    // The database the screen showed when the run started (CYBERNEURA-DEV-1718): see
    // QueryMode::Display. Omitted = not checked
    display: Option<Refetch>,
    // The id of the manual transaction the frontend believes is open on the connection
    // (CYBERNEURA-DEV-1398). When it is no longer the open one, nothing runs (see run_query_in_mode)
    transaction: Option<u64>,
    on_phase: Option<tauri::ipc::JavaScriptChannelId>,
) -> Result<QueryResult, AppError> {
    let mode = if let Some(Refetch { expected_schema }) = log_refetch {
        QueryMode::LogRefetch { expected_schema }
    } else if apply_default_limit.unwrap_or(true) {
        match rerun {
            Some(Refetch { expected_schema }) => QueryMode::Rerun { expected_schema },
            None => QueryMode::Display {
                expected_schema: display.map(|d| d.expected_schema),
            },
        }
    } else if let Some(Refetch { expected_schema }) = full_fetch {
        QueryMode::FullFetch { expected_schema }
    } else {
        // A re-fetch that cannot say which database its rows came from could read another one
        return Err(AppError::Config(
            "A full re-fetch needs the database the displayed result came from".into(),
        ));
    };
    with_query_progress(
        webview,
        on_phase,
        run_query_in_mode(&state, connection, sql, max_rows, writable, mode, transaction),
    )
    .await
}

async fn with_query_progress<T>(
    webview: tauri::Webview,
    on_phase: Option<tauri::ipc::JavaScriptChannelId>,
    run: impl std::future::Future<Output = T>,
) -> T {
    match on_phase {
        Some(channel) => {
            db::QUERY_PROGRESS
                .scope(channel.channel_on(webview), run)
                .await
        }
        None => run.await,
    }
}

fn full_fetch_key(connection: &str) -> String {
    format!("{connection}\u{1}full-fetch")
}

/// run_query's log_refetch / full_fetch / rerun argument
#[derive(serde::Deserialize)]
#[serde(rename_all = "camelCase")]
struct Refetch {
    /// The active schema the displayed run used (rerun: the one the user agreed to run on)
    expected_schema: Option<String>,
}

/// How run_query runs a statement
#[derive(Clone, PartialEq, Eq)]
enum QueryMode {
    /// The run shown in the result table: default_limit applies, and it is registered as the
    /// connection's running query (what Cancel stops). With expected_schema (the database the
    /// screen showed when the run started; the outer None = not given), refused when another
    /// database is active (CYBERNEURA-DEV-1718): the result tab is labelled with that database,
    /// so a switch while connecting would put another database's rows under its name, and cell
    /// edits made on them would be applied to it
    Display {
        expected_schema: Option<Option<String>>,
    },
    /// Re-run of a result tab: like Display, but refused when the active schema is no longer
    /// expected_schema. The frontend asks when the database differs from the result's; this
    /// catches a switch between that check and the run (the statement may be a write)
    Rerun { expected_schema: Option<String> },
    /// Copy / Export re-fetching every row: no default_limit, and not registered — it can run
    /// alongside the displayed run, so a Cancel must not abort it or drop the tunnel it uses.
    /// Refused when the active schema is no longer expected_schema (CYBERNEURA-DEV-1572): the
    /// output would hold another database's rows instead of the result on screen
    FullFetch { expected_schema: Option<String> },
    /// Run and Log re-running a marked statement whose displayed result was cut, to log every
    /// row. No default_limit, registered (the frontend shows it as part of the run and Cancel has
    /// to stop it), and **always under the agent's read-only guard** (statement whitelist + a
    /// read-only transaction / query_only), whatever the Writable switch says: unlike Copy /
    /// Export it happens without another user action, so a side-effecting function in a SELECT
    /// (`nextval`) must not run a second time. Refused when the active schema is no longer
    /// expected_schema (switched after the displayed run): the log would hold another database's
    /// result
    LogRefetch { expected_schema: Option<String> },
}

impl QueryMode {
    fn is_log_refetch(&self) -> bool {
        matches!(self, QueryMode::LogRefetch { .. })
    }

    fn is_full_fetch(&self) -> bool {
        matches!(self, QueryMode::FullFetch { .. })
    }

    /// A re-fetch reads the rows of a result already on screen, so it has to run against the
    /// same database: refused when the active schema changed after the displayed run. The same
    /// goes for a re-run and the database it was asked for
    fn check_schema(&self, schema: &Option<String>) -> Result<(), AppError> {
        match self.expected_schema() {
            Some(expected_schema) => check_expected_schema(schema, expected_schema),
            None => Ok(()),
        }
    }

    /// The check before the run. A displayed `\c <db>` / `USE <db>` is not checked: it does
    /// not read the database it starts from, and it has to stay usable to get back in step
    /// when the screen shows another database than the active one
    fn check_schema_before_run(
        &self,
        schema: &Option<String>,
        switches_database: bool,
    ) -> Result<(), AppError> {
        if switches_database && matches!(self, QueryMode::Display { .. }) {
            return Ok(());
        }
        self.check_schema(schema)
    }

    /// The database the run was asked for, if it was (None = not checked)
    fn expected_schema(&self) -> Option<&Option<String>> {
        match self {
            QueryMode::LogRefetch { expected_schema }
            | QueryMode::FullFetch { expected_schema }
            | QueryMode::Rerun { expected_schema } => Some(expected_schema),
            QueryMode::Display { expected_schema } => expected_schema.as_ref(),
        }
    }

    /// Whether the pool in hand belongs to another database than the one asked for. The
    /// active schema alone misses a switch away and back while the pool was being fetched:
    /// it reads as unchanged while the pool is the other database's (same as apply_statements).
    /// Only the engines DbPool::is_of_another_database can judge, and only when a database was
    /// asked for (see there)
    fn check_pool(&self, pool: &DbPool) -> Result<(), AppError> {
        match self.expected_schema() {
            Some(expected) if pool.is_of_another_database(expected.as_deref()) => {
                Err(AppError::SchemaChanged)
            }
            _ => Ok(()),
        }
    }
}

/// Refuses a run asked for one database (None = none selected) when another one is active
fn check_expected_schema(
    active: &Option<String>,
    expected: &Option<String>,
) -> Result<(), AppError> {
    if active == expected {
        Ok(())
    } else {
        Err(AppError::SchemaChanged)
    }
}

/// The active schema of a connection, in the form the frontend knows (get_active_schema)
async fn current_active_schema(state: &AppState, server: &ServerConfig) -> Option<String> {
    let schema = state.db.schema_override(&server.name).await;
    db::resolve_active_schema(&server.engine, schema.as_deref().or(server.schema.as_deref()))
}

async fn run_query_in_mode(
    state: &AppState,
    connection: String,
    sql: String,
    max_rows: Option<usize>,
    writable: Option<bool>,
    mode: QueryMode,
    expected_transaction: Option<u64>,
) -> Result<QueryResult, AppError> {
    // Row handling is separated between the display for the result table (apply_default_limit)
    // and the fetch of all rows (Copy / Export, Run and Log)
    let apply_default_limit =
        matches!(mode, QueryMode::Display { .. } | QueryMode::Rerun { .. });
    // Only executions the frontend shows as running are registered.
    // Registered before anything can wait, so that cancel_query reaches this run even while it
    // is still getting a connection
    let registered = !mode.is_full_fetch();
    let run_guard = registered.then(|| state.query_runs.start(&connection));
    // Keep the connection alive for Copy / Export without exposing it to the editor's Cancel.
    let _full_fetch = (!registered).then(|| state.query_runs.start(&full_fetch_key(&connection)));
    let run = run_guard.as_ref();
    db::report_query_phase(db::QueryPhase::Connecting);
    let prepared = db::abortable(run, async {
        let server = state.find_server(&connection).await?;
        // Note the active schema at execution time for history recording
        let schema = match state.db.schema_override(&connection).await {
            Some(schema) => Some(schema),
            None => server.schema.clone(),
        };
        let default_limit = if apply_default_limit {
            state.resolve_default_limit().await?
        } else {
            0
        };
        // Compared in the form the frontend knows (get_active_schema): Redis without a database
        // in the config is "0" there
        let switches_database = db::parse_engine(&server.engine)
            .ok()
            .and_then(|engine| meta_commands::translate(engine, &sql).ok().flatten())
            .is_some_and(|command| matches!(command, meta_commands::MetaCommand::Connect(_)));
        mode.check_schema_before_run(
            &db::resolve_active_schema(&server.engine, schema.as_deref()),
            switches_database,
        )?;
        Ok((server, schema, default_limit))
    })
    .await;
    let (server, schema, default_limit) = match prepared {
        Ok(prepared) => prepared,
        Err(e) => return db::finish_run(run_guard, Err(e)).await,
    };
    // The Run and Log re-fetch is read-only whatever the config / switch say (QueryMode).
    // Otherwise the config's readonly is the highest-priority hard lock. Next is the switch.
    let readonly_guard = if mode.is_log_refetch() {
        db::ReadonlyGuard::Agent
    } else if server.readonly {
        db::ReadonlyGuard::Config
    } else if writable.unwrap_or(false) {
        db::ReadonlyGuard::Off
    } else {
        db::ReadonlyGuard::Switch
    };
    let auto_limit = match default_limit {
        0 => None,
        limit => Some(limit),
    };
    // For display execution, even when the SQL itself has a LIMIT and auto_limit cannot be
    // applied (LIMIT 10000 etc.), the result table shows only up to default_limit rows
    // (truncation is shown in the UI via truncated).
    //
    // Statements that get an auto_limit (a SELECT without LIMIT) are not trimmed here. If
    // trimmed, truncated would always be set when "500 rows came back with LIMIT 500", and a
    // truncation indicator would appear for every ordinary query.
    let max_rows = max_rows.unwrap_or(DEFAULT_MAX_ROWS);
    // For statements that auto_limit narrows on the SQL side, the client-side limit is not touched.
    // If the engine name is invalid, this falls back to false instead of failing here (the
    // async block below returns the same error at execution time and it is recorded in the history as a failure).
    let sql_gets_auto_limit = auto_limit.is_some()
        && db::parse_engine(&server.engine)
            .map(|engine| db::should_auto_limit(&sql, engine))
            .unwrap_or(false);
    let max_rows = if default_limit > 0 && !sql_gets_auto_limit {
        max_rows.min(default_limit as usize)
    } else {
        max_rows
    };
    let started = std::time::Instant::now();

    let result = async {
        // `\c <database>` and `USE <database>` are not SQL execution but changes to the
        // connection state, so they are handled here before acquiring the pool.
        // (Reporting meta command parse errors here as well records them in the history as failures)
        // The Run and Log re-fetch never switches: under the agent guard run_query_on rejects it
        let engine = db::parse_engine(&server.engine)?;
        // Manual transactions (CYBERNEURA-DEV-1398). The backend's state is what counts: an
        // open transaction takes every statement of the connection, even when the frontend
        // did not pass its id (running it on the pool would auto-commit behind the user's
        // back). A passed id that is not the open transaction means the frontend still shows a
        // transaction that ended: run nothing, or the statement would auto-commit while the
        // user expects a Rollback to undo it
        let session = state.db.session(&connection);
        let transaction = state.db.transaction(&connection).await;
        if let Some(expected) = expected_transaction {
            if transaction.as_ref().map(|tx| tx.id) != Some(expected) {
                return Err(AppError::TransactionEnded);
            }
        }
        let switch_to = match meta_commands::translate(engine, &sql)? {
            Some(meta_commands::MetaCommand::Connect(schema)) => Some(schema),
            _ => None,
        };
        if transaction.is_some() {
            if switch_to.is_some() {
                // Switching rebuilds the pool, which would roll the transaction back
                return Err(AppError::Session(
                    "Commit or roll back the manual transaction before switching the database. \
                     Statement was not executed."
                        .into(),
                ));
            }
            if mode.is_log_refetch() {
                // The re-fetch runs under the agent's read-only transaction, which cannot nest
                return Err(AppError::Session(
                    "Not run again for the log during a manual transaction".into(),
                ));
            }
            // The session checks look at the first statement only, and a later `COMMIT` would
            // end the transaction behind Queryfolio's back (the multi-statement guard is off
            // when Writable and allow_dangerous_statements both are)
            if db::contains_multiple_statements(&sql, engine) {
                return Err(AppError::Session(
                    "Run one statement at a time in a manual transaction (select several \
                     statements to run them one by one). Statement was not executed."
                        .into(),
                ));
            }
        }
        if db::supports_manual_transaction(engine) {
            if let Some(reason) =
                db::session_statement_rejection(&sql, engine, transaction.is_some())
            {
                return Err(AppError::Session(reason));
            }
        }
        if let Some(schema) = switch_to {
            if !mode.is_log_refetch() {
                return switch_active_schema(state, &server, schema, started, run).await;
            }
        }
        // Copy / Export get their own key: the registry keeps one query per key, so sharing
        // the connection's would hide the result-table query from Cancel (which would then
        // take it for one not sent yet and drop the connection without stopping it on the server)
        let cancel_key = if registered {
            connection.clone()
        } else {
            full_fetch_key(&connection)
        };
        let (cancels, connection, sql) = (&state.query_cancels, &cancel_key, &sql);
        let allow_dangerous = server.allow_dangerous_statements;
        if let Some(tx) = &transaction {
            // The transaction's session is fixed to the database it began on; checked again
            // here because the database can be switched (and a transaction begun on the new
            // one) between the first check and taking the transaction
            mode.check_schema(&current_active_schema(state, &server).await)?;
            // And the session itself: taken on another database, which was then switched back
            mode.check_pool(tx.pool())?;
            let work = db::run_query_in_transaction(
                tx,
                cancels,
                connection,
                sql,
                max_rows,
                auto_limit,
                readonly_guard,
                allow_dangerous,
            );
            return db::abortable(run, session.run(work)).await;
        }
        let (mode, server_ref) = (&mode, &server);
        let work = state
            .db
            .with_pool(&server, db::PasswordRetry::BeforeStatement, |pool: DbPool| async move {
                // Again now that the pool is in hand: the database can be switched while
                // connecting, and the pool is then one of the new database
                mode.check_schema(&current_active_schema(state, server_ref).await)?;
                mode.check_pool(&pool)?;
                db::run_query_cancellable(
                    &pool,
                    cancels,
                    connection,
                    sql,
                    max_rows,
                    auto_limit,
                    readonly_guard,
                    allow_dangerous,
                )
                .await
            });
        db::abortable(run, work).await
    }
    .await;
    // Before the history write: a Cancel arriving during it would find no server-side target
    // and abort this already finished run, dropping a healthy pool
    let result = db::finish_run(run_guard, result).await;

    // Record the execution history regardless of success or failure.
    // Recording failures only go to the log so that they do not spoil the query result.
    // (The append is small synchronous I/O, so it is done as is in the async context.
    //  Only on rotation does a full read and rewrite run, but with the 10,000-line limit =
    //  at most a few MB, so this is accepted)
    let entry = history_entry(
        chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, false),
        sql,
        schema,
        &result,
        started.elapsed().as_millis() as u64,
    );
    match history::default_history_dir() {
        Ok(dir) => {
            if let Err(e) = state.history.append(&dir, &connection, &entry) {
                eprintln!("[history] failed to record the query history: {e}");
            }
        }
        Err(e) => eprintln!("[history] {e}"),
    }

    result
}

/// Builds the history record of one execution from its result.
/// A guard stop (read-only / dangerous statement) is marked in `blocked` so that
/// `queryfolio --stats` can count it apart from other failures.
fn history_entry(
    time: String,
    sql: String,
    schema: Option<String>,
    result: &Result<QueryResult, AppError>,
    elapsed_ms: u64,
) -> history::HistoryEntry {
    history::HistoryEntry {
        time,
        sql,
        schema,
        row_count: result.as_ref().ok().map(|r| match r.affected_rows {
            Some(affected) => affected,
            None => r.row_count as u64,
        }),
        elapsed_ms,
        success: result.is_ok(),
        blocked: result
            .as_ref()
            .err()
            .and_then(history::blocked_kind)
            .map(str::to_string),
    }
}

/// Actual processing of `\c <database>` / `USE <database>`. Switches the active schema and
/// runs a confirmation query on the switched connection and returns it as the result (an empty result would make success hard to see).
///
/// If the switch fails (a nonexistent database, etc.), return to the original schema.
/// If not restored, all subsequent queries would be left in a state where they cannot connect.
async fn switch_active_schema(
    state: &AppState,
    server: &ServerConfig,
    schema: String,
    started: std::time::Instant,
    run: Option<&db::QueryRunGuard<'_>>,
) -> Result<QueryResult, AppError> {
    let previous = state.db.schema_override(&server.name).await;
    state.db.set_schema_override(&server.name, schema.clone()).await?;

    // Confirm that it can actually connect with the switched connection. If it fails here, roll back.
    // Only this part is abortable: an abort that dropped the whole function would skip the
    // rollback and leave the backend on the new database while the frontend shows the old one
    let session = state.db.session(&server.name);
    let confirm = db::abortable(run, session.run(async {
        let pool: DbPool = state.db.get_pool(server).await?;
        let sql = match db::parse_engine(&server.engine)? {
            db::Engine::MySql => "SELECT DATABASE() AS `database`",
            db::Engine::Postgres => "SELECT current_database() AS database",
            db::Engine::MsSql => "SELECT DB_NAME() AS [database]",
            // sqlite / duckdb / redis are rejected on the meta_commands side, so they never reach here
            db::Engine::Sqlite => {
                return Err(AppError::Config(
                    "\\c is not supported for SQLite".into(),
                ));
            }
            db::Engine::DuckDb => {
                return Err(AppError::Config(
                    "\\c is not supported for DuckDB".into(),
                ));
            }
            db::Engine::Redis | db::Engine::Elasticsearch | db::Engine::DynamoDb => {
                return Err(AppError::Config(
                    "\\c is not supported for this engine".into(),
                ));
            }
        };
        db::run_query_cancellable(
            &pool,
            &state.query_cancels,
            &server.name,
            sql,
            DEFAULT_MAX_ROWS,
            None,
            // This is a confirmation SELECT, so it passes even on a readonly connection
            db::ReadonlyGuard::Config,
            false,
        )
        .await
    }))
    .await;

    match confirm {
        Ok(mut result) => {
            // If, while the confirmation query was running, the user changed to another database via
            // schema selection, reporting our switch destination to the frontend would make the
            // display disagree with the actual connection target, so it is not reported
            // (that switch has already discarded caches and updated the display by itself)
            let still_ours =
                state.db.schema_override(&server.name).await.as_deref() == Some(schema.as_str());
            if still_ours {
                // After switching, do not return the table list / columns of the old schema
                state.schema_cache.invalidate_connection(&server.name).await;
                result.switched_schema = Some(schema);
            }
            result.elapsed_ms = started.elapsed().as_millis() as u64;
            Ok(result)
        }
        Err(e) => {
            // If, during the switch, the user changed to another database via schema selection,
            // do not roll back (respect that selection)
            state
                .db
                .rollback_schema_override(&server.name, &schema, previous)
                .await;
            // The frontend determines cancellation by an exact match on the message and
            // shows a dedicated display, so the reason is returned as is without wrapping
            if matches!(e, AppError::Cancelled | AppError::ConnectionReset) {
                return Err(e);
            }
            Err(AppError::Config(format!(
                "Failed to switch to {schema}: {e}"
            )))
        }
    }
}

/// Requests cancellation of the query running on a connection.
/// Does nothing and returns false if no query is running.
/// The cancelled execution is returned by run_query as AppError::Cancelled
/// ("Query cancelled").
#[tauri::command]
async fn cancel_query(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<bool, AppError> {
    let runs = state.query_runs.active(&connection);
    // The cancel goes through the same tunnel / server as the query, so it can stall the same way
    let server_side = tokio::time::timeout(
        SERVER_CANCEL_TIMEOUT,
        cancel_with_password_refresh(&state, &connection, &connection),
    )
    .await
    .unwrap_or_else(|_| {
        Err(AppError::Config(
            "The cancel request did not get a response from the server".into(),
        ))
    });
    if runs.is_empty() {
        return server_side;
    }
    match server_side {
        // Give the server-side cancel time to end the query normally (its connection goes back
        // to the pool intact). Still running after that means the connection is not answering
        Ok(true) => {
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(STUCK_RUN_GRACE).await;
                use tauri::Manager;
                let state = app.state::<AppState>();
                abort_runs(&state, &connection, &runs, true).await;
            });
        }
        // Nothing to cancel on the server: the run has not sent its query yet. That is not
        // evidence of a dead connection, since it may just be queued behind healthy work on the
        // same connection (a full pool, the SQL Server client lock), so only the run is dropped
        // and the connection is left alone. Its waits for a connection are bounded anyway
        Ok(false) => abort_runs(&state, &connection, &runs, false).await,
        // The cancel itself got no answer from the server through this connection
        Err(e) => {
            eprintln!("[cancel] '{connection}': server-side cancel failed: {e}");
            abort_runs(&state, &connection, &runs, true).await;
        }
    }
    Ok(true)
}

/// How long cancel_query waits for the server-side cancel (KILL QUERY etc.) itself
const SERVER_CANCEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// How long a run may keep going after a successful server-side cancel before it is aborted
const STUCK_RUN_GRACE: std::time::Duration = std::time::Duration::from_secs(5);

/// Aborts the runs still in flight; with `disconnect`, first drops the connection's pool and
/// tunnel. That is for a connection that stopped answering (typically a tunnel whose SSH
/// session went silent): the pool would hand the same connections to the next query, and
/// dropping the tunnel also closes its local sockets, which ends the pool's own on-release ping
/// of the aborted connection instead of leaving it waiting forever
async fn abort_runs(state: &AppState, connection: &str, runs: &[u64], disconnect: bool) {
    if !state.query_runs.claim_abort(connection, runs) {
        return;
    }
    // An independent Copy / Export may still use this tunnel. A full fetch waiting for
    // the same manual transaction would inherit the stuck session, so retire it as usual.
    if disconnect
        && (state.query_runs.active(&full_fetch_key(connection)).is_empty()
            || state.db.transaction(connection).await.is_some())
    {
        eprintln!("[cancel] '{connection}': aborting a query that did not stop, reconnecting");
        // Disconnect before waking the run: once it returns, the frontend can start the next
        // query on this connection, and a disconnect after that would cut the new query's pool
        state.db.disconnect(connection).await;
    }
    state.query_runs.abort(connection, runs);
}

/// Cancels the query registered under `key` on `connection`. Postgres / MySQL cancel from another
/// connection of the pool, which a token that expired while the query ran would get rejected,
/// so a password_command connection refreshes the password of that query's pool and tries
/// again. The retry is pinned to the same registration: the helper can take a while (a prompt),
/// and a query started meanwhile must not be cancelled by it
async fn cancel_with_password_refresh(
    state: &AppState,
    connection: &str,
    key: &str,
) -> Result<bool, AppError> {
    let Some((id, pool)) = state.query_cancels.registration(key) else {
        return Ok(false);
    };
    let cancel = |_: DbPool| state.query_cancels.cancel_registration(key, id);
    match (pool, state.find_server(connection).await) {
        (Some(pool), Ok(server)) => {
            state
                .db
                .run_with_password_refresh(&server, pool, db::PasswordRetry::Idempotent, cancel)
                .await
        }
        _ => state.query_cancels.cancel_registration(key, id).await,
    }
}

/// Aborts the agent round trip of the AI chat.
/// request_ids are the IDs of running requests numbered by the frontend
/// (multiple round trips can run on the same connection, so they are passed together).
///
/// Besides stopping the running query (CancelRegistry), it remembers the IDs so that the
/// next model call and tool execution are not performed either. IDs of requests for which
/// ai_chat has not started running yet are also remembered, so aborting right after sending works.
/// The return value is "whether a running query was actually stopped".
#[tauri::command]
async fn cancel_ai_chat(
    state: tauri::State<'_, AppState>,
    connection: String,
    request_ids: Vec<String>,
) -> Result<bool, AppError> {
    // First **record all the IDs**. Cancelling a query asks the DB and can fail, but if we
    // stopped there, the remaining round trips would not be aborted and would keep running
    // against the backend after the switch
    for request_id in &request_ids {
        state.chat_cancels.request(request_id).await;
    }
    let mut cancelled_query = false;
    let mut first_error: Option<AppError> = None;
    for request_id in &request_ids {
        match cancel_with_password_refresh(
            &state,
            &connection,
            &chat_cancel_key(&connection, request_id),
        )
        .await
        {
            Ok(true) => cancelled_query = true,
            Ok(false) => {}
            // A failure of one does not stop the cancellation of the rest (the record is already made, so
            // the round trip itself stops at the next check). Only the first error is returned
            Err(e) => {
                first_error.get_or_insert(e);
            }
        }
    }
    match first_error {
        Some(e) => Err(e),
        None => Ok(cancelled_query),
    }
}

/// Returns the connection's query execution history newest first.
/// If search is given, filters by substring match on the SQL (case-insensitive).
#[tauri::command]
fn list_query_history(
    connection: String,
    search: Option<String>,
    schema: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<history::HistoryEntry>, AppError> {
    history::list_history(
        &history::default_history_dir()?,
        &connection,
        search.as_deref(),
        schema.as_deref(),
        limit.unwrap_or(history::DEFAULT_LIST_LIMIT),
    )
}

#[tauri::command]
async fn list_query_files(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<Vec<query_files::QueryFileEntry>, AppError> {
    let server = state.find_server(&connection).await?;
    let ext = engines::capabilities_for_name(&server.engine).file_extension;
    let files = query_files::list_query_file_entries(
        &state.resolve_sqlfiles_dir().await?,
        &server.sqlfiles_folder_name(),
        ext,
    )?;
    // When a folder is opened, refresh the connection's description meta file (best effort:
    // a failure to write the meta does not break listing). Does nothing if the folder has not been created.
    let _ = state.refresh_folder_meta(&server).await;
    Ok(files)
}

/// A message of `search_all_query_files`, in the order it was sent
#[derive(serde::Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum FileSearchMessage {
    Hits { hits: Vec<query_files::FileSearchHit> },
    /// The search ran to the end (not sent when it was superseded or cancelled). Sent on the
    /// channel rather than signalled by the command's return so it cannot overtake the last hits
    Done,
}

/// Searches the query files of every connection by file name and content (case-insensitive
/// substring match), sending hits on `on_message` as they are found: all file name matches
/// first, then content matches (see `query_files::search_query_files`).
/// `first_connection` (the selected one) is searched first. `search_id` must grow with every
/// search: an older id than one already seen does nothing, and a newer search or
/// `cancel_query_file_search` stops this one.
#[tauri::command]
async fn search_all_query_files(
    state: tauri::State<'_, AppState>,
    search_id: u64,
    query: String,
    first_connection: Option<String>,
    on_message: tauri::ipc::Channel<FileSearchMessage>,
) -> Result<(), AppError> {
    use std::sync::atomic::Ordering;
    let latest = state.file_search_latest.clone();
    if latest.fetch_max(search_id, Ordering::SeqCst) > search_id {
        return Ok(());
    }
    let config = state.resolve_config().await?;
    let sqlfiles_dir = config.resolve_sqlfiles_dir()?;
    let folders = query_files::order_search_folders(
        config
            .resolve_servers()?
            .iter()
            .map(|s| query_files::SearchFolder {
                connection: s.name.clone(),
                folder: s.sqlfiles_folder_name(),
                ext: engines::capabilities_for_name(&s.engine).file_extension,
            })
            .collect(),
        first_connection.as_deref(),
    );
    tokio::task::spawn_blocking(move || {
        // A failed send means the webview no longer listens (reloaded or gone): stop reading
        let send_failed = std::cell::Cell::new(false);
        let completed = query_files::search_query_files(
            &sqlfiles_dir,
            &folders,
            &query,
            || send_failed.get() || latest.load(Ordering::SeqCst) != search_id,
            |hits| {
                if on_message.send(FileSearchMessage::Hits { hits }).is_err() {
                    send_failed.set(true);
                }
            },
        );
        if completed {
            let _ = on_message.send(FileSearchMessage::Done);
        }
    })
    .await
    .map_err(|e| AppError::QueryFile(format!("Searching query files failed: {e}")))
}

/// Stops the running query file search (`search_id` is a new id, newer than the search's)
#[tauri::command]
fn cancel_query_file_search(state: tauri::State<'_, AppState>, search_id: u64) {
    state
        .file_search_latest
        .fetch_max(search_id, std::sync::atomic::Ordering::SeqCst);
}

#[tauri::command]
async fn read_query_file(
    state: tauri::State<'_, AppState>,
    connection: String,
    file_name: String,
) -> Result<String, AppError> {
    let (dir, folder, ext) = state.resolve_files_ctx(&connection).await?;
    query_files::read_query_file(&dir, &folder, &file_name, ext)
}

/// Returns the absolute path of a query file (for "Copy full path" in FilesPane).
#[tauri::command]
async fn query_file_path(
    state: tauri::State<'_, AppState>,
    connection: String,
    file_name: String,
) -> Result<String, AppError> {
    let (dir, folder, ext) = state.resolve_files_ctx(&connection).await?;
    query_files::query_file_path(&dir, &folder, &file_name, ext)
}

#[tauri::command]
async fn write_query_file(
    state: tauri::State<'_, AppState>,
    connection: String,
    file_name: String,
    content: String,
) -> Result<(), AppError> {
    let server = state.find_server(&connection).await?;
    let ext = engines::capabilities_for_name(&server.engine).file_extension;
    query_files::write_query_file(
        &state.resolve_sqlfiles_dir().await?,
        &server.sqlfiles_folder_name(),
        &file_name,
        &content,
        ext,
    )?;
    // At the timing when saving guarantees the folder exists, refresh the description meta file
    // (best effort: a failure to write the meta does not break saving).
    let _ = state.refresh_folder_meta(&server).await;
    Ok(())
}

/// Row cap when the output file of a Run and Log statement (`out=<name>`) is filled by running the
/// statement again (`run_log_to_file`). Same as the Copy / Export re-fetch: a file is where a large
/// result is meant to go
const RUN_LOG_FILE_MAX_ROWS: usize = 1_000_000;

/// Serialize rows for a Run and Log output file and write it into the connection's query folder
/// (next to the query files). Serializing a million rows takes a while, so it is done off the
/// async runtime
async fn write_run_log_rows(
    state: &AppState,
    connection: &str,
    file_name: &str,
    rows: run_log_output::RunLogRows,
) -> Result<run_log_output::RunLogFile, AppError> {
    let server = state.find_server(connection).await?;
    let sqlfiles_dir = state.resolve_sqlfiles_dir().await?;
    let folder = server.sqlfiles_folder_name();
    let file_name = query_files::run_log_output_name(file_name)?.to_string();
    let written = tokio::task::spawn_blocking(move || {
        let content = run_log_output::serialize(&rows, &file_name);
        let file_name =
            query_files::write_run_log_output(&sqlfiles_dir, &folder, &file_name, &content)?;
        Ok::<_, AppError>(run_log_output::RunLogFile {
            file_name,
            row_count: rows.rows.len(),
            truncated: rows.truncated,
        })
    })
    .await
    .map_err(|e| AppError::QueryFile(format!("Writing the log file failed: {e}")))??;
    let _ = state.refresh_folder_meta(&server).await;
    Ok(written)
}

/// Write the output file of a Run and Log statement from the result the frontend already has
/// (the displayed result was complete, or the statement is not safe to run again).
/// The rules for the name are in `query_files::write_run_log_output`
#[tauri::command]
async fn write_run_log_output(
    state: tauri::State<'_, AppState>,
    connection: String,
    file_name: String,
    rows: run_log_output::RunLogRows,
) -> Result<run_log_output::RunLogFile, AppError> {
    write_run_log_rows(&state, &connection, &file_name, rows).await
}

/// Run a Run and Log statement again without default_limit and write the whole result into its
/// output file, without sending the rows to the frontend (CYBERNEURA-DEV-1167). The run is
/// QueryMode::LogRefetch: read-only under the agent guard, registered so that Cancel stops it,
/// and refused if the active schema is no longer the one the displayed run used
#[tauri::command]
async fn run_log_to_file(
    webview: tauri::Webview,
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
    file_name: String,
    expected_schema: Option<String>,
    on_phase: Option<tauri::ipc::JavaScriptChannelId>,
) -> Result<run_log_output::RunLogFile, AppError> {
    // A bad name is refused before the statement runs
    query_files::run_log_output_name(&file_name)?;
    let result = with_query_progress(
        webview,
        on_phase,
        run_query_in_mode(
            &state,
            connection.clone(),
            sql,
            Some(RUN_LOG_FILE_MAX_ROWS),
            None,
            QueryMode::LogRefetch { expected_schema },
            None,
        ),
    )
    .await?;
    let rows = run_log_output::RunLogRows {
        columns: result.columns,
        rows: result.rows,
        truncated: result.truncated,
    };
    write_run_log_rows(&state, &connection, &file_name, rows).await
}

/// Save with optimistic locking. Writes only when expected_base matches the current content on disk.
/// Returns true if written, false if not written because it was changed outside the app
/// (the frontend routes to merge / conflict handling). Used for implicit saves (autosave /
/// save before closing), as an atomic-leaning CAS so that external changes are not silently overwritten.
#[tauri::command]
async fn write_query_file_if_unchanged(
    state: tauri::State<'_, AppState>,
    connection: String,
    file_name: String,
    content: String,
    expected_base: String,
) -> Result<bool, AppError> {
    let server = state.find_server(&connection).await?;
    let ext = engines::capabilities_for_name(&server.engine).file_extension;
    let wrote = query_files::write_query_file_if_unchanged(
        &state.resolve_sqlfiles_dir().await?,
        &server.sqlfiles_folder_name(),
        &file_name,
        &content,
        &expected_base,
        ext,
    )?;
    if wrote {
        let _ = state.refresh_folder_meta(&server).await;
    }
    Ok(wrote)
}

#[tauri::command]
async fn create_query_file(
    state: tauri::State<'_, AppState>,
    connection: String,
    file_name: String,
) -> Result<String, AppError> {
    let server = state.find_server(&connection).await?;
    let ext = engines::capabilities_for_name(&server.engine).file_extension;
    let normalized = query_files::create_query_file(
        &state.resolve_sqlfiles_dir().await?,
        &server.sqlfiles_folder_name(),
        &file_name,
        ext,
    )?;
    // At the timing when a folder is newly created, write the connection's description meta file
    // (best effort: a failure to write the meta does not break creation).
    let _ = state.refresh_folder_meta(&server).await;
    Ok(normalized)
}

#[tauri::command]
async fn delete_query_file(
    state: tauri::State<'_, AppState>,
    connection: String,
    file_name: String,
) -> Result<(), AppError> {
    let (dir, folder, ext) = state.resolve_files_ctx(&connection).await?;
    query_files::delete_query_file(&dir, &folder, &file_name, ext)
}

#[tauri::command]
async fn rename_query_file(
    state: tauri::State<'_, AppState>,
    connection: String,
    old_name: String,
    new_name: String,
) -> Result<String, AppError> {
    let (dir, folder, ext) = state.resolve_files_ctx(&connection).await?;
    query_files::rename_query_file(&dir, &folder, &old_name, &new_name, ext)
}

/// Moves a query file to another connection's folder (drag & drop from FILES to
/// CONNECTIONS). Returns the normalized file name after the move.
#[tauri::command]
async fn move_query_file(
    state: tauri::State<'_, AppState>,
    from_connection: String,
    to_connection: String,
    file_name: String,
) -> Result<String, AppError> {
    let from = state.find_server(&from_connection).await?;
    let to = state.find_server(&to_connection).await?;
    let from_ext = engines::capabilities_for_name(&from.engine).file_extension;
    let to_ext = engines::capabilities_for_name(&to.engine).file_extension;
    // The extension of query files differs per engine (.sql / .redis / .es).
    // A move that changes the extension only creates a file that does not appear in the
    // destination's list, so it is not accepted (changing the extension on our own would disagree with the content).
    if from_ext != to_ext {
        return Err(AppError::QueryFile(format!(
            "Cannot move a .{from_ext} file to \"{to_connection}\": it uses .{to_ext} files"
        )));
    }
    // Even different connections can have the same query file storage folder
    // (an explicit folder_name, or the same host/engine/schema/user).
    // The move would land in the same place, so we report that here instead of returning
    // success. If it returned success, the frontend would close the tab and show "Moved",
    // but the file would remain in the source's list.
    if from.sqlfiles_folder_name() == to.sqlfiles_folder_name() {
        return Err(AppError::QueryFile(format!(
            "\"{to_connection}\" shares the same query file folder as \"{from_connection}\": the file is already there"
        )));
    }
    let moved = query_files::move_query_file(
        &state.resolve_sqlfiles_dir().await?,
        &from.sqlfiles_folder_name(),
        &to.sqlfiles_folder_name(),
        &file_name,
        from_ext,
    )?;
    // The destination folder may have been newly created, so write the connection's
    // description meta file (best effort: a failure to write the meta does not break the move).
    let _ = state.refresh_folder_meta(&to).await;
    Ok(moved)
}

/// Returns the list of databases (schemas) on the connection's server.
#[tauri::command]
async fn list_schemas(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<Vec<String>, AppError> {
    let server = state.find_server(&connection).await?;
    let server = &server;
    state
        .db
        .with_pool(server, db::PasswordRetry::Idempotent, |pool| async move {
            db::list_schemas(&pool, server).await
        })
        .await
}

/// Switches the connection's active schema (database).
/// The pool is rebuilt, and subsequent queries connect to the new database.
#[tauri::command]
async fn set_active_schema(
    state: tauri::State<'_, AppState>,
    connection: String,
    schema: String,
) -> Result<(), AppError> {
    if schema.trim().is_empty() {
        return Err(AppError::Config("The schema name is empty".into()));
    }
    // Confirm the connection name exists (prevents accumulating overrides for nonexistent connections)
    state.find_server(&connection).await?;
    // Refused while a manual transaction is open (rebuilding the pool would roll it back)
    state.db.set_schema_override(&connection, schema).await?;
    // Discard the cache per connection so that old schema information is not returned after the switch
    state.schema_cache.invalidate_connection(&connection).await;
    Ok(())
}

/// Returns the connection's active schema (the config default if there is no override).
#[tauri::command]
async fn get_active_schema(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<Option<String>, AppError> {
    if let Some(schema) = state.db.schema_override(&connection).await {
        return Ok(Some(schema));
    }
    let server = state.find_server(&connection).await?;
    Ok(db::resolve_active_schema(
        &server.engine,
        server.schema.as_deref(),
    ))
}

/// Discards the pool and SSH tunnel of the specified connection.
/// Called from the frontend when all editor tabs of this connection have been closed.
/// The connection config and the active schema selection remain, so it is re-established
/// automatically the next time it is needed (opening a file / opening the schema browser / running a query).
#[tauri::command]
async fn disconnect(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<(), AppError> {
    state.db.disconnect(&connection).await;
    Ok(())
}

#[tauri::command]
async fn connection_status(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<db::ConnectionStatus, AppError> {
    let idle = !connection_has_queries(&state, &connection);
    Ok(state.db.connection_status(&connection, idle).await)
}

fn connection_has_queries(state: &AppState, connection: &str) -> bool {
    !state.query_runs.active(connection).is_empty()
        || !state.query_runs.active(&full_fetch_key(connection)).is_empty()
}

#[tauri::command]
async fn reconnect(
    state: tauri::State<'_, AppState>,
    connection: String,
    mode: db::ReconnectMode,
) -> Result<bool, AppError> {
    let config_epoch = state.db.config_epoch().await;
    let server = state.find_server(&connection).await?;
    if mode == db::ReconnectMode::Manual {
        state.schema_cache.invalidate_connection(&connection).await;
        let stop = state.query_cancels.stop_all(&connection);
        return state.db.force_reconnect(&server, config_epoch, stop).await;
    }
    if connection_has_queries(&state, &connection) {
        return Err(AppError::Session(
            "Wait for the running query to finish or cancel it before reconnecting".into(),
        ));
    }
    state.db.reconnect(&server, mode, config_epoch).await
}

/// Starts a manual transaction on the connection and returns its id (CYBERNEURA-DEV-1398,
/// DbManager::begin_transaction). Returns the open one's id if there already is one
#[tauri::command]
async fn begin_transaction(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<u64, AppError> {
    let server = state.find_server(&connection).await?;
    state.db.begin_transaction(&server).await
}

/// Commits or rolls back the connection's manual transaction `transaction`
#[tauri::command]
async fn end_transaction(
    state: tauri::State<'_, AppState>,
    connection: String,
    transaction: u64,
    commit: bool,
) -> Result<(), AppError> {
    state.db.end_transaction(&connection, transaction, commit).await
}

/// One open manual transaction, for the frontend to resynchronize its state
#[derive(serde::Serialize)]
struct OpenTransaction {
    connection: String,
    id: u64,
}

/// Every open manual transaction (the frontend checks after runs and cancels: a cancel that
/// could not stop the statement discards the pool, and the transaction with it)
#[tauri::command]
async fn list_transactions(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<OpenTransaction>, AppError> {
    Ok(state
        .db
        .open_transactions()
        .await
        .into_iter()
        .map(|(connection, id)| OpenTransaction { connection, id })
        .collect())
}

/// The frontend's count of result grid changes waiting for Submit (quitting asks first)
#[tauri::command]
fn set_pending_change_count(state: tauri::State<'_, AppState>, count: u32) {
    state
        .pending_changes
        .store(count, std::sync::atomic::Ordering::SeqCst);
}

/// Whether this is a MySQL connection with no database selected (neither in the config nor
/// by a schema switch). The schema browser queries filter on `TABLE_SCHEMA = DATABASE()`,
/// which matches nothing then, yet on some servers it still walks information_schema for
/// every database and takes long enough that the TABLES pane never leaves "Loading...".
/// The answer is known to be empty, so do not ask the server at all
fn mysql_without_database(server: &ServerConfig, schema_key: &str) -> bool {
    matches!(db::parse_engine(&server.engine), Ok(db::Engine::MySql))
        && schema_key.trim().is_empty()
}

/// Returns the list of tables / views on the connection (with cache).
/// With refresh = true, discards the cache and fetches again (for the reload button).
#[tauri::command]
async fn list_tables(
    state: tauri::State<'_, AppState>,
    connection: String,
    refresh: Option<bool>,
) -> Result<Vec<schema_info::TableInfo>, AppError> {
    let server = state.find_server(&connection).await?;
    let schema_key = state.active_schema_key(&server).await;
    if refresh.unwrap_or(false) {
        // The column cache may be stale too, so discard it wholesale per schema
        state
            .schema_cache
            .invalidate_schema(&connection, &schema_key)
            .await;
    } else if let Some(tables) = state.schema_cache.get_tables(&connection, &schema_key).await {
        return Ok(tables);
    }
    if mysql_without_database(&server, &schema_key) {
        return Ok(vec![]);
    }
    let tables = state
        .db
        .with_pool(&server, db::PasswordRetry::Idempotent, |pool| async move {
            schema_info::fetch_tables(&pool).await
        })
        .await?;
    state
        .schema_cache
        .put_tables(&connection, &schema_key, &tables)
        .await;
    Ok(tables)
}

/// One page of the Redis KEYS pane (CYBERNEURA-DEV-1587): keys matching `pattern` from
/// `cursor` ("0" = the start), with type and TTL. Reads the database the connection is on now
/// (the pool follows the database switch). Not cached: keys come and go.
#[tauri::command]
async fn scan_redis_keys(
    state: tauri::State<'_, AppState>,
    connection: String,
    cursor: String,
    pattern: String,
) -> Result<engines::redis::RedisKeyPage, AppError> {
    let server = state.find_server(&connection).await?;
    state
        .db
        .with_pool(&server, db::PasswordRetry::Idempotent, |pool| {
            let cursor = cursor.clone();
            let pattern = pattern.clone();
            async move {
                match pool {
                    DbPool::Redis(client) => {
                        engines::redis::scan_keys(&client, &cursor, &pattern).await
                    }
                    _ => Err(AppError::Config(
                        "The key browser is only available for Redis connections".into(),
                    )),
                }
            }
        })
        .await
}

/// Returns the list of columns of a table (with cache. For lazy loading when expanding the tree).
/// For table, pass the qualified_name returned by list_tables.
#[tauri::command]
async fn list_columns(
    state: tauri::State<'_, AppState>,
    connection: String,
    table: String,
) -> Result<Vec<schema_info::ColumnInfo>, AppError> {
    let server = state.find_server(&connection).await?;
    let schema_key = state.active_schema_key(&server).await;
    if let Some(columns) = state
        .schema_cache
        .get_columns(&connection, &schema_key, &table)
        .await
    {
        return Ok(columns);
    }
    let table_name = &table;
    let columns = state
        .db
        .with_pool(&server, db::PasswordRetry::Idempotent, |pool| async move {
            schema_info::fetch_columns(&pool, table_name).await
        })
        .await?;
    state
        .schema_cache
        .put_columns(&connection, &schema_key, &table, &columns)
        .await;
    Ok(columns)
}

/// Returns a map of table name -> column name list (to enhance SQL completion).
/// If the cache lacks columns for all tables, fetches them in bulk and caches them.
/// With refresh = true, discards the cache of the active schema and fetches again.
#[tauri::command]
async fn get_schema_map(
    state: tauri::State<'_, AppState>,
    connection: String,
    refresh: Option<bool>,
) -> Result<std::collections::BTreeMap<String, Vec<String>>, AppError> {
    let server = state.find_server(&connection).await?;
    let schema_key = state.active_schema_key(&server).await;
    if refresh.unwrap_or(false) {
        // A statement that changed the schema just ran: the cached tables / columns are stale
        state
            .schema_cache
            .invalidate_schema(&connection, &schema_key)
            .await;
    }
    state.resolve_schema_map(&server, &schema_key).await
}

/// Returns the server's process list, busiest first (the PROCESS LIST pane).
/// Not registered with QueryRuns: it runs on another pooled connection, so it works while a
/// query is running on the same connection.
#[tauri::command]
async fn list_processes(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<Vec<process_list::ProcessInfo>, AppError> {
    let server = state.find_server(&connection).await?;
    state
        .db
        .with_pool(&server, db::PasswordRetry::Idempotent, |pool| async move {
            process_list::fetch_processes(&pool).await
        })
        .await
}

/// Cancels another session's statement or closes its connection (the PROCESS LIST pane,
/// CYBERNEURA-DEV-1399). It changes the server's state, so it follows the same rule as writes:
/// refused on a config `readonly: true` connection and while the Writable switch is OFF.
/// Returns false when PostgreSQL did not signal the process (it was already gone).
#[tauri::command]
async fn signal_process(
    state: tauri::State<'_, AppState>,
    connection: String,
    id: String,
    action: process_list::ProcessAction,
    writable: Option<bool>,
) -> Result<bool, AppError> {
    let server = state.find_server(&connection).await?;
    if server.readonly {
        return Err(AppError::Readonly(
            "This connection is readonly in the config; it cannot cancel or kill processes".into(),
        ));
    }
    if !writable.unwrap_or(false) {
        return Err(AppError::Readonly(
            "Turn on the Writable switch to cancel or kill processes".into(),
        ));
    }
    let id = &id;
    state
        .db
        // Cancelling / killing runs no user code and is safe to send again (PasswordRetry docs)
        .with_pool(&server, db::PasswordRetry::Idempotent, |pool| async move {
            process_list::signal_process(&pool, id, action).await
        })
        .await
}

/// Returns the column names that make up the table's primary key (for cell editing in the result grid).
/// Returns empty for a table with no primary key.
#[tauri::command]
async fn get_primary_keys(
    state: tauri::State<'_, AppState>,
    connection: String,
    table: String,
) -> Result<Vec<String>, AppError> {
    let server = state.find_server(&connection).await?;
    let table = &table;
    state
        .db
        .with_pool(&server, db::PasswordRetry::Idempotent, |pool| async move {
            schema_info::fetch_primary_keys(&pool, table).await
        })
        .await
}

/// Returns the single-column foreign keys of a table (for following a reference from a result
/// cell to the referenced row, CYBERNEURA-DEV-1319). Empty for engines without them.
#[tauri::command]
async fn get_foreign_keys(
    state: tauri::State<'_, AppState>,
    connection: String,
    table: String,
) -> Result<Vec<schema_info::ForeignKeyInfo>, AppError> {
    let server = state.find_server(&connection).await?;
    let table = &table;
    state
        .db
        .with_pool(&server, db::PasswordRetry::Idempotent, |pool| async move {
            schema_info::fetch_foreign_keys(&pool, table).await
        })
        .await
}

/// Applies the pending changes of the result grid (UPDATE / DELETE / INSERT) in one transaction.
/// The resolution of writable is the same as run_query (config readonly takes precedence, then the switch).
/// Returns the total number of affected rows.
/// The statements do not name the database, so they are refused with AppError::SchemaChanged,
/// running none of them, when the active schema is no longer `expected_schema`, the one the
/// edited result came from (CYBERNEURA-DEV-1692).
#[tauri::command]
async fn run_statements(
    state: tauri::State<'_, AppState>,
    connection: String,
    statements: Vec<String>,
    writable: Option<bool>,
    expected_schema: Option<String>,
) -> Result<u64, AppError> {
    apply_statements(&state, connection, statements, writable, expected_schema).await
}

async fn apply_statements(
    state: &AppState,
    connection: String,
    statements: Vec<String>,
    writable: Option<bool>,
    expected_schema: Option<String>,
) -> Result<u64, AppError> {
    let server = state.find_server(&connection).await?;
    // Cell edits apply in their own transaction on another pooled connection: they would
    // commit apart from the manual transaction and wait on the rows it has locked
    if state.db.transaction(&connection).await.is_some() {
        return Err(AppError::Session(
            "Commit or roll back the manual transaction before applying cell edits".into(),
        ));
    }
    let readonly_guard = if server.readonly {
        db::ReadonlyGuard::Config
    } else if writable.unwrap_or(false) {
        db::ReadonlyGuard::Off
    } else {
        db::ReadonlyGuard::Switch
    };
    let (statements, allow_dangerous) = (&statements, server.allow_dangerous_statements);
    let (server_ref, expected_schema) = (&server, &expected_schema);
    // Before connecting: a mismatch known now does not need a connection
    check_expected_schema(&current_active_schema(state, server_ref).await, expected_schema)?;
    state
        .db
        .with_pool(&server, db::PasswordRetry::BeforeStatement, |pool| async move {
            // Again now that the pool is in hand (same as run_query_in_mode): the database can be
            // switched while connecting
            check_expected_schema(&current_active_schema(state, server_ref).await, expected_schema)?;
            // Switched away and back meanwhile, the active schema matches but the pool does not
            if pool.is_of_another_database(expected_schema.as_deref()) {
                return Err(AppError::SchemaChanged);
            }
            db::run_statements(&pool, statements, readonly_guard, allow_dangerous).await
        })
        .await
}

/// Returns the coding agent settings the frontend needs (which provider, if any).
/// If the `agent:` section is invalid (unknown provider etc.), an error is returned.
#[tauri::command]
async fn get_agent_info(state: tauri::State<'_, AppState>) -> Result<agent::AgentInfo, AppError> {
    Ok(agent::AgentInfo::from_config(
        state.resolve_agent_config().await?.as_ref(),
    ))
}

/// Returns information on the AI config (configured / model). Does not include the api_key.
/// If there is no `ai:` section, it is configured: false rather than an error.
/// If the section exists but is invalid (unknown provider etc.), an error is returned.
#[tauri::command]
async fn get_ai_info(state: tauri::State<'_, AppState>) -> Result<ai::AiInfo, AppError> {
    Ok(match state.resolve_ai_config().await? {
        Some(config) => ai::AiInfo {
            configured: true,
            model: config.model().to_string(),
        },
        None => ai::AiInfo {
            configured: false,
            model: String::new(),
        },
    })
}

/// Reports a finished run of the result-tab path (CYBERNEURA-DEV-1480). Shows an OS
/// notification when the run took at least `notify_long_query_seconds` and the main window does
/// not have the focus; does nothing otherwise. The text carries only the connection name, the
/// outcome, the row count and the elapsed time (never the SQL or result values; see notify.rs).
/// Failures to show it are only logged: a notification is a convenience, not a result.
/// Returns whether a notification was handed to the OS (the frontend then selects that result
/// tab when the window comes back to the front). The plugin does not tell whether the OS showed
/// it (notifications can be turned off for the app).
#[tauri::command]
async fn notify_query_finished(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    query: notify::FinishedQuery,
) -> Result<bool, AppError> {
    use tauri::Manager;
    use tauri_plugin_notification::NotificationExt;
    let threshold = state.resolve_config().await?.notify_long_query_seconds();
    // Minimized or behind another app's window both count as "not focused"
    let focused = app
        .get_webview_window("main")
        .and_then(|w| w.is_focused().ok())
        .unwrap_or(false);
    if !notify::should_notify(threshold, query.elapsed_ms, focused) {
        return Ok(false);
    }
    let (title, body) = notify::notification_text(&query);
    if let Err(e) = app.notification().builder().title(title).body(body).show() {
        eprintln!("[notify] failed to show the notification: {e}");
        return Ok(false);
    }
    Ok(true)
}

/// Generates SQL from a natural language instruction and returns it. It does not execute
/// it, and leaves inserting it into the editor to the frontend (the user confirms before running).
/// What is sent to the LLM is only the schema information (table and column names), the
/// engine dialect, the active schema name and the user's instruction. Query result data
/// and connection information (host, credentials) are not sent.
#[tauri::command]
async fn ai_generate_sql(
    state: tauri::State<'_, AppState>,
    connection: String,
    instruction: String,
) -> Result<String, AppError> {
    if instruction.trim().is_empty() {
        return Err(AppError::Ai("The instruction is empty".into()));
    }
    let (ai_config, server, active_schema, schema_map) =
        state.resolve_ai_context(&connection).await?;
    let system_prompt =
        ai::build_sql_system_prompt(&server.engine, active_schema.as_deref(), &schema_map);
    let response = ai::chat_complete(&ai_config, &system_prompt, &instruction).await?;
    Ok(ai::strip_sql_fences(&response))
}

/// Explains the error of a failed statement and, if changing the SQL solves it, returns the fixed SQL.
/// It does not execute it, and leaves reflecting it in the editor to the user's confirmation (Apply).
/// What is sent to the LLM is only the failed SQL, the error message, the schema information
/// (table and column names), the engine dialect, the active schema name, the guard state of the
/// connection (`writable` = the Writable switch as it applies to it) and the app's manual.
/// Query result data and connection information (host, credentials) are not sent.
/// Note: the DB error message itself may contain values (e.g. the conflicting key value is
/// in the DETAIL of a unique constraint violation). Since it is information needed for the
/// fix, it is designed to be sent without processing, and the frontend button tooltip states what is sent.
#[tauri::command]
async fn ai_fix_sql(
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
    error_message: String,
    writable: bool,
) -> Result<ai::SqlFix, AppError> {
    if sql.trim().is_empty() {
        return Err(AppError::Ai("The SQL statement is empty".into()));
    }
    if error_message.trim().is_empty() {
        return Err(AppError::Ai("The error message is empty".into()));
    }
    let (ai_config, server, active_schema, schema_map) =
        state.resolve_ai_context(&connection).await?;
    let system_prompt = ai::build_fix_sql_system_prompt(
        &server.engine,
        active_schema.as_deref(),
        &schema_map,
        ai::GuardState {
            readonly: server.readonly,
            writable: writable && !server.readonly,
            allow_dangerous: server.allow_dangerous_statements,
        },
    );
    let user_prompt = ai::build_fix_sql_user_prompt(&sql, &error_message);
    let response = ai::chat_complete(&ai_config, &system_prompt, &user_prompt).await?;
    Ok(ai::parse_sql_fix(&response))
}

/// Builds and returns SQL with the engine-specific EXPLAIN prefix.
/// It does not execute it (the frontend runs it through the normal run_query path).
/// Only SELECT / WITH are targeted (Postgres EXPLAIN ANALYZE actually executes the
/// target statement, so adding it to DML is rejected with an error).
#[tauri::command]
async fn build_explain_sql(
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
) -> Result<String, AppError> {
    let server = state.find_server(&connection).await?;
    db::build_explain_sql(&server.engine, &sql)
}

/// Returns the reason if the statement is dangerous (UPDATE/DELETE without WHERE, DROP/TRUNCATE)
/// and allowed by allow_dangerous_statements or by the marker above it, so that the frontend asks
/// before execution. None when run_query rejects it anyway. It does not execute it.
#[tauri::command]
async fn check_dangerous_statement(
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
) -> Result<Option<String>, AppError> {
    let server = state.find_server(&connection).await?;
    db::dangerous_statement_reason(&server.engine, &sql, server.allow_dangerous_statements)
}

/// Returns whether that SQL may be executed again to re-fetch all rows for Copy / Export.
///
/// The result table is truncated by default_limit, so showing all rows requires running
/// the same SQL again. But running a statement that writes twice would be an accident,
/// so only statements that pass the same strict read-only check as the AI agent path
/// (which also rejects multiple statements, EXPLAIN ANALYZE and CALL / PRAGMA) are allowed.
#[tauri::command]
async fn can_rerun_for_output(
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
) -> Result<bool, AppError> {
    let server = state.find_server(&connection).await?;
    let engine = db::parse_engine(&server.engine)?;
    Ok(db::is_safe_to_rerun(&sql, engine))
}

/// Has the AI explain an EXPLAIN execution plan, and returns Markdown identifying
/// bottlenecks, suggesting indexes and proposing rewrites. What is sent to the LLM is only
/// the schema information (table and column names), the engine dialect, the active schema
/// name, the SQL and the plan text (the plan is planner output, not query result data, so
/// it is accepted). Connection information (host, credentials) is not sent.
#[tauri::command]
async fn ai_explain_plan(
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
    plan_text: String,
) -> Result<String, AppError> {
    if sql.trim().is_empty() {
        return Err(AppError::Ai("The SQL statement is empty".into()));
    }
    if plan_text.trim().is_empty() {
        return Err(AppError::Ai("The execution plan is empty".into()));
    }
    let ai_config = state.resolve_ai_config().await?.ok_or_else(|| {
        AppError::Ai(
            "AI is not configured. Add an 'ai:' section (provider / api_key) \
             to config.yml or the YAML fetched by config_override_command"
                .into(),
        )
    })?;
    let server = state.find_server(&connection).await?;
    let schema_key = state.active_schema_key(&server).await;
    let schema_map = state.resolve_schema_map(&server, &schema_key).await?;
    // The schema of sqlite is a local DB file path, so it is not included in the prompt
    let is_sqlite = matches!(
        server.engine.to_ascii_lowercase().as_str(),
        "sqlite" | "sqlite3"
    );
    let active_schema =
        (!is_sqlite && !schema_key.trim().is_empty()).then_some(schema_key.as_str());
    let system_prompt =
        ai::build_explain_system_prompt(&server.engine, active_schema, &schema_map);
    let user_message = ai::build_explain_user_message(&sql, &plan_text);
    let response = ai::chat_complete(&ai_config, &system_prompt, &user_message).await?;
    Ok(response.trim().to_string())
}

/// Has the AI explain the SQL statement at the cursor (selected) in plain terms, and returns Markdown.
/// It does not execute it. What is sent to the LLM is only the SQL, the schema information
/// (table and column names), the engine dialect and the active schema name. Query result
/// data and connection information (host, credentials) are not sent.
#[tauri::command]
async fn ai_explain_sql(
    state: tauri::State<'_, AppState>,
    connection: String,
    sql: String,
) -> Result<String, AppError> {
    if sql.trim().is_empty() {
        return Err(AppError::Ai("The SQL statement is empty".into()));
    }
    let (ai_config, server, active_schema, schema_map) =
        state.resolve_ai_context(&connection).await?;
    let system_prompt = ai::build_explain_sql_system_prompt(
        &server.engine,
        active_schema.as_deref(),
        &schema_map,
    );
    let user_message = ai::build_explain_sql_user_message(&sql);
    let response = ai::chat_complete(&ai_config, &system_prompt, &user_message).await?;
    Ok(response.trim().to_string())
}

/// Formats the result of the agent's run_sql into text for the LLM.
/// States the row count explicitly and passes the column names + each row as one line of
/// JSON (balancing token efficiency and ease of parsing).
fn format_chat_tool_result(result: &QueryResult) -> String {
    let mut text = format!(
        "{} row(s){}",
        result.row_count,
        if result.truncated {
            " (truncated)"
        } else {
            ""
        }
    );
    if let Some(affected) = result.affected_rows {
        text.push_str(&format!(", {affected} affected"));
    }
    text.push_str(&format!("\ncolumns: {}\n", result.columns.join(", ")));
    for row in &result.rows {
        let line = serde_json::to_string(row).unwrap_or_else(|_| "[unserializable row]".into());
        text.push_str(&line);
        text.push('\n');
    }
    ai::truncate_tool_result(&text)
}

/// Runs one round trip of the AI chat (agent).
/// The frontend passes the conversation history as is every time, and the backend is
/// responsible for building the system prompt and the tool execution loop.
///
/// The only tool is the read-only `run_sql`, and execution is **always read-only**
/// (writes are not permitted even if the toolbar's Writable switch is ON).
/// This is to structurally prevent accidents where the agent writes on its own judgment.
/// What is sent to the LLM is only the schema information, dialect, active schema name,
/// conversation history, and the results of read queries the agent itself executed.
/// Connection information (host, credentials) is not sent.
#[tauri::command]
async fn ai_chat(
    state: tauri::State<'_, AppState>,
    connection: String,
    history: Vec<ai::ChatTurn>,
    request_id: String,
) -> Result<ai::ChatReply, AppError> {
    // Tool calls that were executed are returned on failure as well (do not hide queries that
    // were executed partway; aborts and timeouts in particular tend to happen after tool execution)
    let mut tool_calls: Vec<ai::ChatToolCall> = Vec::new();
    let result =
        run_ai_chat(&state, &connection, &history, &request_id, &mut tool_calls).await;
    // Clean up the abort record at the end of the round trip (even if left it would be dropped
    // by the limit, but the same ID is never reused, so there is no point in keeping it)
    state.chat_cancels.finish(&request_id).await;
    Ok(match result {
        Ok(content) => ai::ChatReply {
            content,
            tool_calls,
            error: None,
        },
        Err(e) => ai::ChatReply {
            content: String::new(),
            tool_calls,
            error: Some(e.to_string()),
        },
    })
}

/// The body of ai_chat. Returns the assistant's final message, and pushes the tool calls
/// that were executed into the argument Vec (so the caller can pick them up even on failure).
async fn run_ai_chat(
    state: &AppState,
    connection: &str,
    history: &[ai::ChatTurn],
    request_id: &str,
    tool_calls: &mut Vec<ai::ChatToolCall>,
) -> Result<String, AppError> {
    let connection = connection.to_string();
    let mut messages = ai::chat_history_messages(history);
    if messages.is_empty() {
        return Err(AppError::Ai("The chat history is empty".into()));
    }
    // Abort is determined by request ID. With a per-connection counter, two requests running
    // on the same connection cannot be distinguished, and an abort that arrives right after
    // starting would be absorbed into the "baseline value at start". With an ID, an abort that
    // arrived before this command started running is also caught here
    let cancelled = || async { state.chat_cancels.is_cancelled(&request_id).await };
    if cancelled().await {
        return Err(AppError::Cancelled);
    }

    let (ai_config, server, active_schema, schema_map) =
        state.resolve_ai_context(&connection).await?;
    // If aborted during context resolution, cut off here
    // (the schema_map / prompt at this point may already be stale)
    if cancelled().await {
        return Err(AppError::Cancelled);
    }
    // Engines without AI support (redis / elasticsearch / dynamodb) have their input blocked
    // in the frontend too, but the command rejects them as well (the prompt assumes SQL)
    if !engines::capabilities_for_name(&server.engine).supports_ai {
        return Err(AppError::Ai(format!(
            "The AI features are not available for the '{}' engine",
            server.engine
        )));
    }
    let engine = db::parse_engine(&server.engine)?;
    // DuckDB gets no run_sql tool: its table functions read local files (ai::chat_tools_allowed)
    let tools_allowed = ai::chat_tools_allowed(engine);
    let system_prompt = ai::build_chat_system_prompt(
        &server.engine,
        active_schema.as_deref(),
        &schema_map,
        tools_allowed,
    );
    messages.insert(
        0,
        serde_json::json!({ "role": "system", "content": system_prompt }),
    );

    // Agent execution is fixed to Agent regardless of the Writable switch or config.
    // In addition to the statement-level guard, DB-level read-only (read-only
    // transaction / PRAGMA query_only) is also enforced.
    let readonly_guard = db::ReadonlyGuard::Agent;
    // Use a key that collides neither with the user's query cancellation (keyed by connection
    // name) nor with another round trip on the same connection
    let cancel_key = chat_cancel_key(&connection, &request_id);

    // Cumulative count of tool executions. One response can list multiple tool_calls, so a
    // cumulative limit is imposed separately from the number of round trips (rounds)
    let mut executed_calls = 0usize;
    for _ in 0..ai::CHAT_MAX_TOOL_ROUNDS {
        // When the cumulative limit is reached, have it write the final answer without passing tools
        // (do not make exceeding the limit an error; have it answer with what it could read so far)
        let allow_tools = tools_allowed && executed_calls < ai::CHAT_MAX_TOOL_CALLS;
        // If the conversation was discarded (connection / schema switch, Clear, Stop), cut off
        // without making the next model call or running tools
        if cancelled().await {
            return Err(AppError::Cancelled);
        }
        let message = ai::chat_step(&ai_config, &messages, allow_tools, &cancelled).await?;
        // If aborted while waiting for the model's response, that response is not adopted
        // (a round trip ending with a response that has no tools is the most common, so if this
        // is overlooked, an ordinary answer still comes back after pressing Stop)
        if cancelled().await {
            return Err(AppError::Cancelled);
        }
        let requested = ai::parse_tool_calls(&message);
        if requested.is_empty() {
            let content = ai::message_content(&message);
            if content.is_empty() {
                return Err(AppError::Ai(
                    "The AI returned an empty message".into(),
                ));
            }
            return Ok(content);
        }
        // An assistant message that contains tool calls is pushed to the history as is
        // (tool messages must correspond to the preceding tool_calls)
        messages.push(message);
        for (id, name, arguments) in requested {
            // One response can list multiple tool_calls, so also cut off by the cumulative limit.
            // A tool message is also returned for the cut-off ones (if the tool message corresponding
            // to a tool_call is missing, the API returns an error)
            if executed_calls >= ai::CHAT_MAX_TOOL_CALLS {
                messages.push(serde_json::json!({
                    "role": "tool",
                    "tool_call_id": id,
                    "content": format!(
                        "Error: the tool call budget ({}) for this reply is exhausted. \
                         Answer with what you have.",
                        ai::CHAT_MAX_TOOL_CALLS
                    ),
                }));
                continue;
            }
            if cancelled().await {
                return Err(AppError::Cancelled);
            }
            executed_calls += 1;
            let (ok, argument, result_text) = if !tools_allowed {
                // No tools were offered on this engine, so a tool call here is not followed
                // (a model can still emit one); nothing is sent to the DB
                (
                    false,
                    arguments.clone(),
                    format!(
                        "Error: queries cannot be run on a {} connection from the chat.",
                        server.engine
                    ),
                )
            } else if name == "run_sql" {
                match ai::parse_run_sql_argument(&arguments) {
                    Ok(sql) => {
                        // Whether it was actually sent to the DB (a marker so that an abort
                        // that did not send it is not recorded as "executed")
                        let mut started = false;
                        let session = state.db.session(&server.name);
                        let outcome = session.run(async {
                            // The agent path imposes a narrower whitelist than the usual
                            // readonly guard (rejecting CALL / PRAGMA / multiple statements)
                            if let Some(reason) = db::agent_rejection_reason(&sql, engine) {
                                return Err(AppError::Readonly(reason));
                            }
                            // Acquiring the pool (including establishing the SSH tunnel) can wait a long time. An
                            // abort that arrives in the meantime does not reach the CancelRegistry
                            // (run_query_cancellable has not registered yet), so check once more right before execution
                            let pool = state.db.get_pool(&server).await?;
                            // The pool is cached by connection name: a config reload during this
                            // round trip could have turned the name into a DuckDB connection, so
                            // check the pool itself as well (ai::chat_tools_allowed)
                            if matches!(pool, db::DbPool::DuckDb(_)) {
                                return Err(AppError::Readonly(
                                    "Queries cannot be run on a DuckDB connection from the chat"
                                        .into(),
                                ));
                            }
                            if cancelled().await {
                                return Err(AppError::Cancelled);
                            }
                            started = true;
                            // run_query_cancellable does not appear in the cancel registry until it registers
                            // internally (connection acquisition, session ID lookup), so an abort that arrives then
                            // has no effect. Watch for it ourselves by polling, and when aborted, drop the query's
                            // future and stop waiting (the server side stops if it is registered, and if not it is
                            // a client-side cutoff)
                            let (cancels, cancel_key, sql) =
                                (&state.query_cancels, &cancel_key, &sql);
                            let query = state.db.run_with_password_refresh(
                                &server,
                                pool,
                                db::PasswordRetry::BeforeStatement,
                                |pool| async move {
                                    db::run_query_cancellable(
                                        &pool,
                                        cancels,
                                        cancel_key,
                                        sql,
                                        ai::CHAT_TOOL_MAX_ROWS,
                                        None,
                                        readonly_guard,
                                        // Do not permit dangerous statements for the agent either
                                        false,
                                    )
                                    .await
                                },
                            );
                            tokio::pin!(query);
                            loop {
                                tokio::select! {
                                    biased;
                                    result = &mut query => break result,
                                    _ = tokio::time::sleep(
                                        std::time::Duration::from_millis(
                                            CHAT_CANCEL_POLL_INTERVAL_MS,
                                        ),
                                    ) => {
                                        if cancelled().await {
                                            // Merely dropping the future does not stop engines that run via spawn_blocking
                                            // (DuckDB). At this point registration should be done, so request the
                                            // engine-specific cancellation (DuckDB's InterruptHandle etc.)
                                            // again and then stop waiting. Through the password refresh:
                                            // dropping the future does not stop a Postgres / MySQL
                                            // query either, and an expired token would reject the
                                            // cancellation's connection
                                            let _ = cancel_with_password_refresh(
                                                &state,
                                                &server.name,
                                                cancel_key,
                                            )
                                            .await;
                                            break Err(AppError::Cancelled);
                                        }
                                    }
                                }
                            }
                        })
                        .await;
                        // Even when ending with an abort, SQL that was sent to the DB is kept in the record
                        // (the result is not shown to the model or the user, but "what was executed" is not
                        // hidden). The aim of the abort is "not to send data to the AI provider after the
                        // conversation has been discarded or the connection / schema has been switched", so only
                        // the result is discarded and the whole round trip ends
                        let cancelled_now = cancelled().await;
                        if cancelled_now || matches!(outcome, Err(AppError::Cancelled)) {
                            // Do not record one aborted before being sent to the DB as "executed"
                            // (listing a query that was not executed would be rather misleading as an audit)
                            if started {
                                tool_calls.push(ai::ChatToolCall {
                                    name: name.clone(),
                                    argument: sql,
                                    ok: false,
                                    // It is known that execution was entered, but it may have stopped partway through
                                    // connection acquisition, so do not assert that it was "executed"
                                    summary: "Cancelled (may not have run)".to_string(),
                                });
                            }
                            return Err(AppError::Cancelled);
                        }
                        match outcome {
                            Ok(result) => (true, sql, format_chat_tool_result(&result)),
                            Err(e) => (false, sql, format!("Error: {e}")),
                        }
                    }
                    Err(e) => (false, arguments.clone(), format!("Error: {e}")),
                }
            } else {
                (
                    false,
                    arguments.clone(),
                    format!("Error: unknown tool '{name}'"),
                )
            };
            tool_calls.push(ai::ChatToolCall {
                name: name.clone(),
                argument,
                ok,
                // Keep the summary to one line (for the frontend's tooltip display)
                summary: result_text.lines().next().unwrap_or("").to_string(),
            });
            messages.push(serde_json::json!({
                "role": "tool",
                "tool_call_id": id,
                "content": result_text,
            }));
        }
    }
    // Also when the round trip limit is reached, have it write the answer in one last call
    // without passing tools (the tool results so far are in the history, so what was investigated is not wasted)
    if cancelled().await {
        return Err(AppError::Cancelled);
    }
    let message = ai::chat_step(&ai_config, &messages, false, &cancelled).await?;
    if cancelled().await {
        return Err(AppError::Cancelled);
    }
    let content = ai::message_content(&message);
    if content.is_empty() {
        return Err(AppError::Ai(format!(
            "The AI kept calling tools without answering (stopped after {} rounds)",
            ai::CHAT_MAX_TOOL_ROUNDS
        )));
    }
    Ok(content)
}

/// Returns the resolved config (for information display; contains no secrets).
/// It is built from the merged config (cache), so values actually in use, such as
/// sqlfiles_dir overridden by config_override_command, are displayed.
/// Because it goes through the cache, the fetch command does not run every time the modal is opened.
#[tauri::command]
async fn get_config_info(state: tauri::State<'_, AppState>) -> Result<ConfigInfo, AppError> {
    Ok(match state.resolve_config().await {
        Ok(config) => config
            .info()
            .unwrap_or_else(|e| config::config_info_error(&e)),
        Err(e) => config::config_info_error(&e),
    })
}

/// Creates a template if config.yml does not exist. If created, returns its path.
#[tauri::command]
fn ensure_config_file() -> Result<Option<String>, AppError> {
    config::ensure_config_file()
}

/// Returns the contents of config.yml for the config editor (creates the template first if it does not exist, then reads).
#[tauri::command]
fn read_config_file() -> Result<String, AppError> {
    config::read_config_file()
}

/// Save from the config editor. Returns the path of the file written.
#[tauri::command]
fn write_config_file(content: String) -> Result<String, AppError> {
    config::write_config_file(&content)
}

/// From the screen with 0 connections, appends the connection for the SQLite / DuckDB file
/// chosen in the file selection dialog to the servers of config.yml (text append that preserves comments; config.rs).
/// The frontend performs the reload after the append and the selection of the connection.
#[tauri::command]
fn add_file_connection(path: String) -> Result<config::FileConnection, AppError> {
    config::add_file_connection(&path)
}

/// The Settings window's view of the general settings (CYBERNEURA-DEV-1298, settings.rs).
/// Which keys the override provides comes from the cached merged config, so opening the window
/// does not run config_override_command again.
#[tauri::command]
async fn get_general_settings(
    state: tauri::State<'_, AppState>,
) -> Result<config::GeneralSettingsView, AppError> {
    let merged = state.resolve_config().await;
    config::general_settings_view(merged.as_deref())
}

/// Saves the Settings window's changes to the local config file. Keys the override provides
/// are rejected (they are never written locally). The frontend reloads the config afterwards.
#[tauri::command]
async fn save_general_settings(
    state: tauri::State<'_, AppState>,
    patch: settings::SettingsPatch,
    allow_drop_comments: bool,
) -> Result<settings::SaveOutcome, AppError> {
    // One save at a time from deciding the override keys to writing: otherwise a save that
    // changes config_override_command could land between another save's decision and its
    // write, which would then write a key with the stale decision
    static SAVE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _save = SAVE_LOCK.lock().await;
    // If the merged config cannot be built while the file has config_override_command, which
    // keys it provides is unknown, and everything but the command is treated as overridden
    // (config::settings_override_keys)
    let merged = state.resolve_config().await;
    let override_keys = config::settings_override_keys(merged.as_deref());
    config::save_general_settings(&patch, &override_keys, allow_drop_comments)
}

/// The connection editor's view (CYBERNEURA-DEV-1299, connections.rs). No secrets.
#[derive(serde::Serialize)]
struct ConnectionsEditorView {
    config_path: String,
    editable: bool,
    readonly_reason: Option<String>,
    /// config_override_command provides `servers` (the list is replaced wholesale), so the local
    /// list has no effect
    servers_overridden: bool,
    override_error: Option<String>,
    has_comments: bool,
    backup_path: String,
    backup_exists: bool,
    local: Option<connections::LocalServers>,
    /// Connection templates (local + override): name and engine, so the form can show the
    /// fields of an engine inherited from a template
    templates: Vec<TemplateRef>,
    /// Engine names the form offers
    engines: Vec<&'static str>,
}

#[derive(serde::Serialize)]
struct TemplateRef {
    name: String,
    engine: Option<String>,
}

/// Connection templates for validation: from the merged config when it could be built
/// (templates can live in the override), else from the local file.
fn editor_templates(
    merged: Result<&AppConfig, &AppError>,
    local: &serde_yaml::Mapping,
) -> Vec<serde_yaml::Value> {
    let from = |doc: Option<&serde_yaml::Value>| {
        doc.and_then(|v| v.as_sequence())
            .cloned()
            .unwrap_or_default()
    };
    match merged {
        Ok(config) => from(config.raw("server_templates")),
        Err(_) => from(local.get("server_templates")),
    }
}

#[tauri::command]
async fn get_connections_editor(
    state: tauri::State<'_, AppState>,
) -> Result<ConnectionsEditorView, AppError> {
    let merged = state.resolve_config().await;
    let override_keys = config::settings_override_keys(merged.as_deref());
    let (path, text) = config::local_config_text()?;
    let target = settings::resolve_write_target(&path).unwrap_or_else(|_| path.clone());
    let backup = settings::backup_path_for(&target);
    let mut view = ConnectionsEditorView {
        config_path: path.display().to_string(),
        editable: false,
        readonly_reason: None,
        servers_overridden: settings::is_overridden(&override_keys, "servers"),
        override_error: merged.as_ref().err().map(|e| e.to_string()),
        has_comments: settings::has_comments(&text),
        backup_exists: backup.exists(),
        backup_path: backup.display().to_string(),
        local: None,
        templates: Vec::new(),
        engines: vec![
            "postgres",
            "mysql",
            "mssql",
            "sqlite",
            "duckdb",
            "redis",
            "elasticsearch",
            "dynamodb",
        ],
    };
    match settings::parse_local(&text).and_then(|doc| {
        let local = connections::read_local_servers(&doc)?;
        Ok((doc, local))
    }) {
        Ok((doc, local)) => {
            view.templates = editor_templates(merged.as_deref(), &doc)
                .iter()
                .filter_map(|t| {
                    Some(TemplateRef {
                        name: t.get("name")?.as_str()?.to_string(),
                        engine: t.get("engine").and_then(|e| e.as_str()).map(str::to_string),
                    })
                })
                .collect();
            view.local = Some(local);
            view.editable = !view.servers_overridden;
            if view.servers_overridden {
                view.readonly_reason = Some(
                    "config_override_command provides servers, which replaces the whole list, so connections saved here would have no effect".into(),
                );
            }
        }
        Err(e) => view.readonly_reason = Some(e.to_string()),
    }
    Ok(view)
}

/// Saves the connection editor's list (replaces `servers`). The frontend reloads afterwards.
#[tauri::command]
async fn save_connections(
    state: tauri::State<'_, AppState>,
    patch: connections::ConnectionsPatch,
    allow_drop_comments: bool,
) -> Result<settings::SaveOutcome, AppError> {
    static SAVE_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
    let _save = SAVE_LOCK.lock().await;
    let merged = state.resolve_config().await;
    let override_keys = config::settings_override_keys(merged.as_deref());
    if settings::is_overridden(&override_keys, "servers") {
        return Err(AppError::Config(
            "config_override_command provides servers, so connections cannot be saved here".into(),
        ));
    }
    let (path, _) = config::local_config_text()?;
    let merged_ref = merged.as_deref();
    settings::save_doc_change(&path, allow_drop_comments, |doc| {
        let templates = editor_templates(merged_ref, doc);
        connections::apply_connections(doc, &patch, &templates)
    })
}

/// "Test connection": connects with the edited (unsaved) entry and returns only whether it
/// worked. Secrets of the entry it was read from are filled in on this side.
#[tauri::command]
async fn test_connection(
    state: tauri::State<'_, AppState>,
    server: connections::ServerEdit,
    revision: String,
) -> Result<String, AppError> {
    let merged = state.resolve_config().await;
    let (_, text) = config::local_config_text()?;
    let doc = settings::parse_local(&text)?;
    let templates = editor_templates(merged.as_deref(), &doc);
    let server = connections::server_for_test(&server, &revision, &doc, &templates)?;
    db::test_connection(&server).await?;
    Ok(format!("Connected to {}", server.name))
}

/// "Show config file" in the Settings window: the same as Config > Reveal config folder.
#[tauri::command]
fn reveal_config_file() -> Result<(), AppError> {
    reveal_config_folder()
}

/// Runs a config_override_command from the Settings window and returns only how many values it
/// would override (never the values).
#[tauri::command]
async fn test_config_override_command(command: String) -> Result<usize, AppError> {
    config::test_override_command(&command).await
}

/// Returns the raw YAML fetched by running config_override_command, for the override editor,
/// and whether it can be saved (`save_override_config_yaml`).
#[tauri::command]
async fn read_override_config_yaml() -> Result<config::OverrideConfig, AppError> {
    config::fetch_override_config().await
}

/// Stores the edited override YAML through config_override_write_command. `read_command` and
/// `original` are what the editor was opened with. The frontend reloads the config afterwards.
#[tauri::command]
async fn save_override_config_yaml(
    read_command: String,
    original: String,
    content: String,
) -> Result<(), AppError> {
    config::save_override_config(&read_command, &original, &content).await
}

/// In the result table's Export, writes text to the path the user chose in the native save
/// dialog (the frontend's plugin-dialog save).
/// The path passed in is the one the user chose in the dialog at runtime.
///
/// Note that the backend does not validate the path (it can write to any path). This
/// follows this app's trust model: the frontend loads only its own bundled code and no
/// remote content, and arbitrary SQL execution via `run_query` and config writes via
/// `write_config_file` are already possible, so the damage if the frontend were
/// compromised is already broad. The additional risk of adding a new file write here is judged to be limited.
/// Character encoding used on export.
///
/// The default is UTF-8. CP932 / EUC-JP can be chosen for tools such as Excel that do not assume UTF-8.
/// The encoding name is passed from the frontend as a string.
fn encode_export_contents(contents: &str, encoding: &str) -> Result<Vec<u8>, AppError> {
    let encoder = match encoding {
        // Empty or unspecified is treated as the default UTF-8
        "" | "utf-8" | "utf8" => return Ok(contents.as_bytes().to_vec()),
        // By the Encoding Standard's definition, encoding_rs's SHIFT_JIS is Windows-31J (CP932)
        "cp932" | "shift_jis" | "sjis" => encoding_rs::SHIFT_JIS,
        "euc-jp" | "eucjp" => encoding_rs::EUC_JP,
        other => {
            return Err(AppError::Export(format!(
                "Unsupported export encoding: {other}"
            )));
        }
    };

    let (encoded, _, had_unmappable) = encoder.encode(contents);
    if had_unmappable {
        // Characters that cannot be converted are replaced by encoding_rs with numeric character references (&#12345;).
        // Silently writing broken output would lead to data mix-ups, so it is returned as a failure.
        return Err(AppError::Export(format!(
            "The result contains characters that cannot be represented in {encoding}. \
             Export as UTF-8 instead, or remove those characters."
        )));
    }
    Ok(encoded.into_owned())
}

/// What the dump dialog shows for a connection: the detected mysqldump / pg_dump binaries
/// (the recommended one first) and the database dumped by default
#[tauri::command]
async fn get_dump_info(
    state: tauri::State<'_, AppState>,
    connection: String,
) -> Result<dump::DumpInfo, AppError> {
    let server = state.find_server(&connection).await?;
    let tool = dump::tool_for_server(&server)?;
    let active = state.active_schema_key(&server).await;
    Ok(dump::DumpInfo {
        tool,
        tools: dump::detect_tools(tool).await,
        default_database: Some(active).filter(|s| !s.is_empty()),
        via_ssh_tunnel: server.ssh_tunnel.is_some(),
    })
}

/// The command line the dump would run, for display (contains no password)
#[tauri::command]
async fn preview_dump_command(
    state: tauri::State<'_, AppState>,
    connection: String,
    request: dump::DumpRequest,
) -> Result<String, AppError> {
    let server = state.find_server(&connection).await?;
    let active = state.active_schema_key(&server).await;
    // The TLS options differ for MariaDB's client; decided the same way as run_dump
    let mariadb = dump::tool_for_server(&server)? == dump::DumpTool::Mysqldump
        && dump::is_mariadb_client(&config::expand_tilde(request.tool_path.trim())).await;
    dump::preview_command(&server, &request, Some(active.as_str()), mariadb)
}

#[derive(Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct DumpProgress {
    dump_id: String,
    bytes: u64,
}

/// Runs mysqldump / pg_dump for the connection and writes the dump to request.output_path.
/// Progress (bytes written) is emitted as `dump-progress` events; cancel with cancel_dump.
#[tauri::command]
async fn run_dump(
    app: tauri::AppHandle,
    state: tauri::State<'_, AppState>,
    connection: String,
    dump_id: String,
    request: dump::DumpRequest,
) -> Result<dump::DumpOutcome, AppError> {
    use tauri::Emitter;
    // Registered before the first await, so a cancel sent right after starting is not lost
    let cancel = tokio_util::sync::CancellationToken::new();
    {
        let mut dumps = state.dumps.lock().unwrap();
        if dumps.contains_key(&dump_id) {
            return Err(AppError::Dump(format!(
                "Dump '{dump_id}' is already running"
            )));
        }
        dumps.insert(dump_id.clone(), cancel.clone());
    }
    let result = async {
        let server = state.find_server(&connection).await?;
        let active = state.active_schema_key(&server).await;
        dump::run_dump(&server, &request, Some(active.as_str()), cancel, |bytes| {
            let _ = app.emit(
                "dump-progress",
                DumpProgress {
                    dump_id: dump_id.clone(),
                    bytes,
                },
            );
        })
        .await
    }
    .await;
    state.dumps.lock().unwrap().remove(&dump_id);
    result
}

/// Stops a running dump (the tool is killed and the partial file removed).
/// Returns false if no dump with that ID is running.
#[tauri::command]
fn cancel_dump(state: tauri::State<'_, AppState>, dump_id: String) -> bool {
    match state.dumps.lock().unwrap().get(&dump_id) {
        Some(cancel) => {
            cancel.cancel();
            true
        }
        None => false,
    }
}

#[tauri::command]
async fn write_export_file(
    path: String,
    contents: String,
    encoding: Option<String>,
) -> Result<(), AppError> {
    let encoding = encoding.unwrap_or_default();
    let bytes = encode_export_contents(&contents, &encoding)?;
    std::fs::write(&path, bytes)?;
    Ok(())
}

/// See `AppState::open_path_base`.
struct OpenPathBase {
    sqlfiles_dir: PathBuf,
    folders: Vec<(String, String)>,
}

/// Return value of frontend_ready. The targets to open, and the error messages for failures to resolve the startup specification.
/// Stderr is not visible when launched as a GUI, so failures are returned to the frontend and shown in a toast.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct LaunchResult {
    /// Targets to open (the startup specification + those queued while starting).
    targets: Vec<router::OpenTarget>,
    /// The reason the startup specification (launch route) failed to resolve (empty if none).
    errors: Vec<String>,
}

/// Notifies that the frontend's listener registration is done, and receives together the
/// "targets to open" accumulated until then. The frontend calls this right after
/// registering the listener in onMount, selects the connection and opens the file for each
/// returned target, and shows errors in a toast.
/// The breakdown of targets is the following two:
/// (1) the launch route specified by deep link / CLI at startup (resolved and then returned),
/// (2) the resolved targets of running routes that arrived and were queued during startup (before ready).
/// After the call, ready = true, and subsequent running routes arrive directly via the
/// `open-query-file` event (the listener already exists, so nothing is missed).
#[tauri::command]
async fn frontend_ready(
    state: tauri::State<'_, AppState>,
) -> Result<LaunchResult, AppError> {
    let mut targets = Vec::new();
    let mut errors = Vec::new();
    // (1) The startup specification (launch route). Resolved against this process's cwd (None).
    //     The std Mutex is not held across an await (just take and release immediately).
    let launch = state.launch_route.lock().unwrap().take();
    if let Some(route) = launch {
        for result in state.resolve_route_targets(&route, None).await {
            match result {
                Ok(target) => targets.push(target),
                // If the startup specification fails, stderr is not visible when launched as a GUI, so
                // return it to the frontend and show it in a toast (do not swallow it). Other targets and startup are not stopped.
                Err(e) => errors.push(e),
            }
        }
    }
    // (2) Set ready and drain the targets queued until then.
    //     Doing the ready setting and drain under one lock serializes with dispatch_route's
    //     "ready check -> push/emit" (preventing misses and double delivery).
    let (mut queued, mut queued_errors) = {
        let mut live = state.live.lock().unwrap();
        live.ready = true;
        (
            std::mem::take(&mut live.pending),
            std::mem::take(&mut live.pending_errors),
        )
    };
    targets.append(&mut queued);
    errors.append(&mut queued_errors);
    Ok(LaunchResult { targets, errors })
}

/// Resolves a route received while running (deep link / CLI subcommand) and delivers it to
/// the frontend by event. Resolution involves reading the config and is async, so it is done in a separate task.
/// On success, puts the OpenTarget on `open-query-file`; on failure, puts the
/// error message on `open-query-file-error`.
fn dispatch_route(app: &tauri::AppHandle, route: router::Route, cwd: Option<PathBuf>) {
    use tauri::{Emitter, Manager};
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        let state = app.state::<AppState>();
        // All targets of one route (several paths of one `open`) are resolved first and then
        // delivered together, in order, so the frontend receives them in the given order and
        // the last path ends up as the active tab.
        let results = state.resolve_route_targets(&route, cwd).await;
        // If the frontend listener is not registered yet (during startup), events would be missed,
        // so if not ready, push everything to the queue (frontend_ready drains it). The decision is
        // made once for the whole route under one lock, serialized with frontend_ready's ready
        // setting + drain: deciding per target could queue the first paths and emit the later ones,
        // and the emitted ones would then be opened before the queued ones.
        {
            let mut live = state.live.lock().unwrap();
            if !live.ready {
                for result in results {
                    match result {
                        Ok(target) => live.pending.push(target),
                        Err(message) => live.pending_errors.push(message),
                    }
                }
                return;
            }
        }
        // ready never goes back to false, so emitting after releasing the lock keeps the order.
        for result in results {
            match result {
                Ok(target) => {
                    if let Err(e) = app.emit("open-query-file", target) {
                        eprintln!("[router] failed to emit open-query-file: {e}");
                    }
                }
                Err(message) => {
                    if let Err(emit_err) = app.emit("open-query-file-error", message) {
                        eprintln!("[router] failed to emit open-query-file-error: {emit_err}");
                    }
                }
            }
        }
    });
}

/// List of licenses of dependency libraries bundled with the distribution (Third-Party Licenses modal).
#[tauri::command]
fn third_party_notices() -> &'static str {
    third_party_notices::NOTICES
}

/// Builds the app's menu bar.
///
/// The macOS app menu (Queryfolio) is fixed by NSApplication with the content at the time
/// the main menu is installed, so inserting items later has no effect. Therefore, tauri's
/// default menu is not reused; the whole menu including the app menu is built ourselves and
/// passed to Builder::menu from the first installation. On config change, it is rebuilt by this function.
///
/// The item for the override YAML is shown only when config_override_command is set, and is
/// "Edit" instead of "View ... (Copy only)" when config_override_write_command is set too.
///
/// The structure follows tauri's `Menu::default` (the app menu / View are macOS only, and
/// File's quit is non-macOS only). However, Close Window is not placed; Close Tab
/// (CmdOrCtrl+W) is placed in File instead (CYBERNEURA-DEV-773). Config-related items are
/// grouped in the Config submenu regardless of platform
/// (they are hard to find when scattered between the app menu and Config).
fn build_menu(app: &tauri::AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{MenuBuilder, MenuItemBuilder, SubmenuBuilder};

    // The form for the general settings (CYBERNEURA-DEV-1298). Cmd+, is the platform's
    // usual Settings shortcut; nothing else in the app uses it
    let settings_item = MenuItemBuilder::with_id("open_settings", "Settings…")
        .accelerator("CmdOrCtrl+,")
        .build(app)?;
    let edit_config_item =
        MenuItemBuilder::with_id("edit_config_file", "Edit config.yml").build(app)?;
    let edit_source_item = MenuItemBuilder::with_id(
        "view_override_config",
        if config::has_config_override_write_command() {
            "Edit override config yaml"
        } else {
            "View override config yaml (Copy only)"
        },
    )
    .build(app)?;
    let show_source_item = config::has_config_override_command();
    // Our own About instead of the predefined one: the standard panel shows the version on a
    // single line and has no room for the build time (CYBERNEURA-DEV-1461, about.rs).
    // The app menu on macOS, the Help menu elsewhere
    let about_item =
        MenuItemBuilder::with_id("show_about", format!("About {}", app.package_info().name))
            .build(app)?;
    // Place it right under About (the app menu on macOS, the Help menu elsewhere)
    let licenses_item =
        MenuItemBuilder::with_id("show_licenses", "Third-Party Licenses").build(app)?;
    // Next to them (update.rs)
    let update_item = update::menu_item(app)?;
    // Quit / Exit as an app item rather than the predefined one, so that it asks first when a
    // manual transaction is open (hold_exit_for_transactions; CYBERNEURA-DEV-1398)
    let quit_label = if cfg!(target_os = "macos") {
        format!("Quit {}", app.package_info().name)
    } else {
        "Exit".to_string()
    };
    // On macOS the item has no shortcut: ⌘Q is caught before the menu by quit::watch_command_q,
    // which asks first. A ⌘Q the monitor does not see (a menu being tracked, a monitor that
    // failed to install) then does nothing instead of quitting without asking, and a click on
    // the item still quits at once (only the transaction confirmation above applies)
    #[cfg(target_os = "macos")]
    let quit_item = MenuItemBuilder::with_id("quit_app", quit_label).build(app)?;
    #[cfg(not(target_os = "macos"))]
    let quit_item = MenuItemBuilder::with_id("quit_app", quit_label)
        .accelerator("CmdOrCtrl+Q")
        .build(app)?;

    #[cfg(target_os = "macos")]
    let app_menu = {
        let install_cli_item =
            MenuItemBuilder::with_id("install_cli", "Install Command Line Tools…").build(app)?;
        let package_info = app.package_info();
        SubmenuBuilder::new(app, package_info.name.clone())
            .item(&about_item)
            .item(&licenses_item)
            .item(&update_item)
            .item(&install_cli_item)
            .separator()
            .services()
            .separator()
            .hide()
            .hide_others()
            .separator()
            .item(&quit_item)
            .build()?
    };

    // CmdOrCtrl+W closes the active editor tab, not the window.
    // The predefined Close Window has Cmd+W on macOS, and in this app with a single window,
    // pressing it would close the whole app. So it is placed in neither File nor Window
    // (menu key bindings are processed by NSApp before the WebView, so they cannot be stopped
    // by preventDefault in the frontend's keydown). The decision of what to close is left to
    // the frontend, which knows the editor tabs and open modals
    let close_tab_item = MenuItemBuilder::with_id("close_editor_tab", "Close Tab")
        .accelerator("CmdOrCtrl+W")
        .build(app)?;
    let file_menu = {
        let builder = SubmenuBuilder::new(app, "File").item(&close_tab_item);
        #[cfg(not(target_os = "macos"))]
        let builder = builder.item(&quit_item);
        builder.build()?
    };
    let edit_menu = SubmenuBuilder::new(app, "Edit")
        .undo()
        .redo()
        .separator()
        .cut()
        .copy()
        .paste()
        .select_all()
        .build()?;
    #[cfg(target_os = "macos")]
    let view_menu = SubmenuBuilder::new(app, "View").fullscreen().build()?;
    // Window / Help are created with the same fixed IDs as tauri. macOS's init_app_menu looks
    // up menus by these IDs and registers them to NSApp's windowsMenu / helpMenu, so without
    // the IDs the window list and help search would not be attached
    let window_menu = SubmenuBuilder::with_id(app, tauri::menu::WINDOW_SUBMENU_ID, "Window")
        .minimize()
        .maximize()
        .build()?;
    // Like tauri's default menu, it has no contents on macOS
    // (About is in the app menu, and the system adds help search)
    let help_menu = {
        let builder = SubmenuBuilder::with_id(app, tauri::menu::HELP_SUBMENU_ID, "Help");
        #[cfg(not(target_os = "macos"))]
        let builder = builder
            .item(&about_item)
            .item(&licenses_item)
            .item(&update_item);
        builder.build()?
    };

    // No accelerator is attached. It used to be assigned CmdOrCtrl+R, but although it is the
    // same key as the browser's reload, what actually happens is reload_config_file = discarding
    // all editor tabs, re-establishing connections and aborting chats, so pressing it intending
    // a page reload would return the whole app to its initial state (CYBERNEURA-DEV-648).
    // It is destructive and cannot be undone, so only an explicit selection from the Config menu is allowed
    let reload_item =
        MenuItemBuilder::with_id("reload_config_file", "Reload config file").build(app)?;
    let reveal_item =
        MenuItemBuilder::with_id("reveal_config_folder", "Reveal config folder").build(app)?;
    let config_menu = {
        let mut builder = SubmenuBuilder::new(app, "Config")
            .item(&settings_item)
            .item(&edit_config_item);
        if show_source_item {
            builder = builder.item(&edit_source_item);
        }
        builder
            .separator()
            .item(&reload_item)
            .item(&reveal_item)
            .build()?
    };

    #[allow(unused_mut)]
    let mut menu = MenuBuilder::new(app);
    #[cfg(target_os = "macos")]
    {
        menu = menu.item(&app_menu);
    }
    menu = menu.item(&file_menu).item(&edit_menu);
    #[cfg(target_os = "macos")]
    {
        menu = menu.item(&view_menu);
    }
    menu.item(&window_menu)
        .item(&help_menu)
        .item(&config_menu)
        .build()
}

/// Rebuilds the menu after the config is re-read.
/// This is because the item for the override YAML depends on config_override_command and
/// config_override_write_command.
fn rebuild_menu(app: &tauri::AppHandle) {
    match build_menu(app).and_then(|menu| app.set_menu(menu)) {
        Ok(_) => update::refresh_menu(app),
        Err(e) => eprintln!("[menu] failed to rebuild the menu: {e}"),
    }
}

/// Shows config.yml (or the config folder if absent) in a file manager such as Finder.
fn reveal_config_folder() -> Result<(), AppError> {
    let target = match config::existing_config_path()? {
        Some(path) => path,
        None => config::app_config_dir()?,
    };
    tauri_plugin_opener::reveal_item_in_dir(&target)
        .map_err(|e| AppError::Config(format!("Failed to reveal {}: {e}", target.display())))
}

/// Upper limit (bytes) of the content received from stdin by the CLI `write` subcommand.
/// Large enough for a query file, yet a size that prevents loading a huge file into memory
/// whole through a wrongly connected pipe. Exceeding it is an error rather than being
/// truncated (writing partway would save a broken query).
const MAX_STDIN_CONTENT_BYTES: usize = 10 * 1024 * 1024;

/// Decides the content of the CLI `write` subcommand.
///
/// If given as an argument, use it; otherwise read from stdin. In the following cases it is
/// treated as "no content specified" = `Ok(None)` (= the existing file is not clobbered):
///
/// - stdin is a terminal (content was not passed in an interactive shell; reading would hang waiting for input)
/// - stdin is empty (for a GUI launch `open -a Queryfolio --args write ...`, stdin is
///   /dev/null and immediately hits EOF. Interpreting this as "write it empty" would
///   silently empty an existing query file)
///
/// A read failure and exceeding the limit are `Err` (do not overwrite with unknown content /
/// a partial one. The caller aborts here and exits non-zero).
fn resolve_write_content(arg_content: Option<String>) -> Result<Option<String>, AppError> {
    use std::io::{IsTerminal, Read};

    if let Some(content) = arg_content {
        return Ok(Some(content));
    }
    let stdin = std::io::stdin();
    if stdin.is_terminal() {
        return Ok(None);
    }
    // Read up to the limit + 1 byte, and judge "limit exceeded" if it goes over
    // (cutting exactly at the limit would not tell whether it was truncated or was exactly the limit to begin with).
    let mut buf = String::new();
    stdin
        .take(MAX_STDIN_CONTENT_BYTES as u64 + 1)
        .read_to_string(&mut buf)
        .map_err(|e| {
            AppError::QueryFile(format!("Failed to read the content from stdin: {e}"))
        })?;
    if buf.len() > MAX_STDIN_CONTENT_BYTES {
        return Err(AppError::QueryFile(format!(
            "The content from stdin is larger than the {MAX_STDIN_CONTENT_BYTES} byte limit"
        )));
    }
    Ok(if buf.is_empty() { None } else { Some(buf) })
}

/// Handles the CLI `write <connection> <file-name> [content]` and writes the query file
/// (if no content is specified, it only creates an empty file. An existing one is not changed).
///
/// **The launching process itself does this, before starting Tauri.** When a running
/// instance exists, the single-instance plugin forwards only argv and cwd, and stdin is not
/// passed, so leaving the write to the running instance would lose the content passed via a
/// pipe. The write is completed on the launching side, and the running instance
/// (or itself) is left only with "open".
///
/// On failure, returns `Err`. The caller (run) does not continue startup and **exits non-zero**:
/// if it continued and just did "open", the old content would be opened as is even though
/// the write failed, and it would look like a success to the agent that requested it
/// (the failure could not be told from the exit status either).
///
/// Returns the resolved merged config (`None` if no write was performed).
/// The caller puts this into the `AppState` cache so that `config_override_command` is not
/// run twice in one launch (see `AppState::with_config`).
fn apply_cli_write_route(
    route: &router::Route,
) -> Result<Option<Arc<AppConfig>>, AppError> {
    let router::Route::WriteFile {
        connection,
        file_name,
        content,
    } = route
    else {
        return Ok(None);
    };
    let content = resolve_write_content(content.clone())?;
    tauri::async_runtime::block_on(async {
        let config = Arc::new(AppConfig::load_merged().await?);
        let servers = config.resolve_servers()?;
        let server = servers
            .iter()
            .find(|s| &s.name == connection)
            .ok_or_else(|| {
                AppError::Config(format!(
                    "Connection '{connection}' is not defined in the config"
                ))
            })?;
        let sqlfiles_dir = config.resolve_sqlfiles_dir()?;
        let folder = server.sqlfiles_folder_name();
        let ext = engines::capabilities_for_name(&server.engine).file_extension;
        match &content {
            // Overwrite only when content is specified.
            Some(text) => {
                let name = query_files::normalize_file_name(file_name, ext)?;
                query_files::write_query_file(
                    &sqlfiles_dir,
                    &folder,
                    &name,
                    text,
                    ext,
                )?;
            }
            // If not specified, only "create if absent" (leave existing content).
            None => {
                query_files::ensure_query_file(
                    &sqlfiles_dir,
                    &folder,
                    file_name,
                    ext,
                )?;
            }
        }
        // When a folder is newly created, place the connection's description meta file
        // (same handling as create / save within the app. Best effort).
        let dir = query_files::connection_dir(&sqlfiles_dir, &folder)?;
        let _ = folder_meta::write_folder_meta(&dir, server);
        Ok::<Option<Arc<AppConfig>>, AppError>(Some(config))
    })
}

/// Handles CLI options that do not launch the GUI and returns the process exit code.
///
/// Building the display is left to the pure functions of [`crate::cli`]; this only does
/// reading the config and output. `--list-servers` reads the config, so it can fail. In that
/// case it writes to stderr and ends with 1 (so the calling script can tell the failure).
fn run_info_command(command: cli::InfoCommand) -> i32 {
    // Windows release builds have no console, so reattach before writing
    // (see cli::attach_parent_console for details). Does nothing on other OSes
    cli::attach_parent_console();

    match command {
        cli::InfoCommand::Help => {
            print!("{}", cli::help_text());
            0
        }
        cli::InfoCommand::Version => {
            println!("{}", cli::version_text());
            0
        }
        cli::InfoCommand::License => {
            print!("{}", third_party_notices::NOTICES);
            0
        }
        cli::InfoCommand::ListServers => {
            let result = tauri::async_runtime::block_on(async {
                let config = AppConfig::load_merged().await?;
                let servers = config.resolve_servers()?;
                let sqlfiles_dir = config.resolve_sqlfiles_dir()?;
                // Environment variables that override endpoints are resolved here
                // (keep the table building in cli.rs a pure function that does not depend on the process environment)
                let aws_endpoint = cli::aws_endpoint_override_from_env();
                Ok::<String, AppError>(cli::format_server_list(
                    &servers,
                    &sqlfiles_dir,
                    aws_endpoint.as_deref(),
                ))
            });
            match result {
                Ok(text) => {
                    print!("{text}");
                    0
                }
                Err(e) => {
                    eprintln!("[cli] failed to read the config: {e}");
                    1
                }
            }
        }
        cli::InfoCommand::Stats { weeks } => match run_stats(weeks) {
            Ok(text) => {
                print!("{text}");
                0
            }
            Err(e) => {
                eprintln!("[cli] failed to read the query history: {e}");
                1
            }
        },
        cli::InfoCommand::Invalid(message) => {
            eprintln!("[cli] {message}");
            2
        }
    }
}

/// Reads the history and the config for `--stats` (the counting itself is pure, in history_stats.rs).
///
/// The config is read only to map connection names to engines. If it cannot be read (an
/// override command that fails, a broken file), the numbers are still printed with the
/// engines as `unknown` and a warning on stderr -- the history is what is being measured.
fn run_stats(weeks: u32) -> Result<String, AppError> {
    let dir = history::default_history_dir()?;
    let entries = history::read_all_history(&dir)?;
    let engines: std::collections::HashMap<String, String> =
        match tauri::async_runtime::block_on(async {
            let config = AppConfig::load_merged().await?;
            config.resolve_servers()
        }) {
            Ok(servers) => servers
                .iter()
                .map(|s| (s.name.trim().to_string(), s.engine.clone()))
                .collect(),
            // The error is not printed: an override command's error carries its command line
            // and stderr, and this output is meant to be pasted. --list-servers shows it.
            Err(_) => {
                eprintln!(
                    "[cli] could not read the config, so engines are shown as unknown \
                     (run queryfolio --list-servers to see why)"
                );
                Default::default()
            }
        };
    let (weeks, total) =
        history_stats::weekly_stats(&entries, &engines, chrono::Local::now().date_naive(), weeks);
    Ok(history_stats::format_stats(&weeks, &total))
}

/// The menu's Install Command Line Tools…. It may wait for the administrator password, so it
/// does not block the thread that handles menu events
#[cfg(target_os = "macos")]
fn install_cli(app: tauri::AppHandle) {
    use tauri_plugin_dialog::{DialogExt, MessageDialogKind};
    std::thread::spawn(move || {
        let (kind, title, message) = match cli_install::install() {
            Ok(installed) => (
                MessageDialogKind::Info,
                "Installed the queryfolio command",
                installed,
            ),
            Err(e) => (
                MessageDialogKind::Error,
                "Failed to install the queryfolio command",
                e,
            ),
        };
        app.dialog()
            .message(message)
            .title(title)
            .kind(kind)
            .show(|_| {});
    });
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use tauri::Emitter;

    // sqlx 0.9's `PgConnectOptions::new()` reads `PGHOSTADDR` into a separate `hostaddr` that
    // wins over `.host()` for the TCP connection and cannot be unset (0.8 treated it as an
    // alias of host, which db.rs overrode). A stray `PGHOSTADDR` would then send every
    // PostgreSQL connection — the password included — to that address instead of the
    // configured host or the SSH tunnel's local endpoint. The connection settings in the
    // config are the only source of the target, so drop it from this process's environment.
    // This runs first, before any thread is started (removing an environment variable while
    // other threads read the environment is not sound). pg_dump already gets it removed
    // (dump.rs), and child processes (the agent CLIs) no longer inherit it either.
    std::env::remove_var("PGHOSTADDR");

    // The CLI `write` is written out by this process before starting Tauri
    // (the single-instance plugin) (see the documentation of apply_cli_write_route).
    // Only the startup arguments are looked at: on the path where a running instance
    // processes the argv forwarded to it (the single-instance callback), that argv belongs to
    // another process, so the write has already been done.
    //
    // The merged config resolved here is carried over to the AppState cache
    // (do not run config_override_command twice per launch).
    let preflight_config = {
        let argv: Vec<String> = std::env::args().skip(1).collect();
        // --help / --version / --license / --list-servers / --stats only display and exit
        // (neither the GUI nor a window is launched). Look at them before the write.
        if let Some(command) = cli::info_command_from_args(&argv) {
            std::process::exit(run_info_command(command));
        }
        let route = router::route_from_cli_args(&argv);
        let config = match &route {
            Some(route) if !cli_install::write_already_done(&argv) => {
                match apply_cli_write_route(route) {
                    Ok(config) => config,
                    Err(e) => {
                        // Do not go to open something that could not be written. Make it possible for the
                        // caller of the CLI to tell the failure from the exit status.
                        eprintln!("[cli] failed to write the query file: {e}");
                        std::process::exit(1);
                    }
                }
            }
            _ => None,
        };
        // Started from the terminal through the installed command: hand the launch to
        // LaunchServices after the write (see cli_install.rs)
        #[cfg(target_os = "macos")]
        if cli_install::invoked_via_symlink() {
            let cwd = std::env::current_dir().ok();
            let args = cli_install::relaunch_args(route.as_ref(), cwd.as_deref());
            std::process::exit(match cli_install::launch_app(&args) {
                Ok(()) => 0,
                Err(e) => {
                    eprintln!("queryfolio: {e}");
                    1
                }
            });
        }
        config
    };

    tauri::Builder::default()
        // single-instance is registered first (plugins run in registration order).
        // With the deep-link feature enabled: a queryfolio:// URL in the argv of a second launch
        // is forwarded to the running instance's deep-link plugin and on_open_url fires.
        // Here, additionally (1) bring the window to the front and (2) process the CLI subcommand
        // (queryfolio open <path>) (URL arguments were already processed above, so they are ignored).
        .plugin(tauri_plugin_single_instance::init(|app, argv, cwd| {
            use tauri::Manager;
            if let Some(window) = app.get_webview_window("main") {
                let _ = window.set_focus();
            }
            // cwd is the directory the second launch came from. Relative CLI paths are resolved against it.
            if let Some(route) = router::route_from_cli_args(&argv) {
                dispatch_route(app, route, Some(PathBuf::from(cwd)));
            }
        }))
        // Deep link for the queryfolio:// scheme. macOS receives the URL natively;
        // Linux/Windows receive it via the single-instance above (deep-link feature).
        .plugin(tauri_plugin_deep_link::init())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        // OS notification when a long query finishes in the background (notify_query_finished)
        .plugin(tauri_plugin_notification::init())
        // Used to open the native save dialog in the result table's Export
        .plugin(tauri_plugin_dialog::init())
        // Save the window size and position on exit and restore them at startup
        .plugin(tauri_plugin_window_state::Builder::default().build())
        // Used only from Rust (update.rs); the webview gets no updater permission
        .plugin(tauri_plugin_updater::Builder::new().build())
        // If set_menu is done in setup, the macOS app menu gets fixed by tauri's default menu
        // installed before that, so it is passed here
        .menu(build_menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            // Quit goes through the confirmation of hold_exit_for_transactions (the predefined Quit
            // terminates the app without ExitRequested on macOS)
            "quit_app" => {
                if !hold_exit_for_transactions(app) {
                    app.exit(0);
                }
            }
            "reload_config_file" => {
                // Reload is tied to the frontend's state (selection / unsaved edits), so
                // notify by event and leave it to the frontend's reloadConnections
                if let Err(e) = app.emit("menu-reload-config", ()) {
                    eprintln!("[menu] failed to emit reload event: {e}");
                }
            }
            "reveal_config_folder" => {
                if let Err(e) = reveal_config_folder() {
                    eprintln!("[menu] {e}");
                }
            }
            "open_settings" => {
                if let Err(e) = app.emit("menu-open-settings", ()) {
                    eprintln!("[menu] failed to emit open settings event: {e}");
                }
            }
            "edit_config_file" => {
                if let Err(e) = app.emit("menu-edit-config", ()) {
                    eprintln!("[menu] failed to emit edit config event: {e}");
                }
            }
            "close_editor_tab" => {
                if let Err(e) = app.emit("menu-close-editor-tab", ()) {
                    eprintln!("[menu] failed to emit close editor tab event: {e}");
                }
            }
            "show_about" => {
                // The standard panel was a window of its own; this dialog lives in the main
                // window, so bring that back first in case it is minimized or hidden
                use tauri::Manager;
                if let Some(window) = app.get_webview_window("main") {
                    let _ = window.unminimize();
                    let _ = window.show();
                    let _ = window.set_focus();
                }
                if let Err(e) = app.emit("menu-show-about", ()) {
                    eprintln!("[menu] failed to emit show about event: {e}");
                }
            }
            "show_licenses" => {
                if let Err(e) = app.emit("menu-show-licenses", ()) {
                    eprintln!("[menu] failed to emit show licenses event: {e}");
                }
            }
            update::MENU_ID => update::check(app),
            #[cfg(target_os = "macos")]
            "install_cli" => install_cli(app.clone()),
            "view_override_config" => {
                if let Err(e) = app.emit("menu-view-override-config", ()) {
                    eprintln!("[menu] failed to emit view override config event: {e}");
                }
            }
            _ => {}
        })
        .manage(AppState::with_config(preflight_config))
        .manage(agent_process::AgentState::default())
        .setup(|app| {
            use tauri::Manager;
            // ⌘Q asks before quitting (quit.rs). setup runs on the main thread, as the monitor needs
            #[cfg(target_os = "macos")]
            quit::watch_command_q(app.handle());
            use tauri_plugin_deep_link::DeepLinkExt;
            // Register the scheme at runtime for dev / Linux runs (on macOS it is registered in
            // Info.plist at bundle time). Best effort: startup continues even if it fails.
            if let Err(e) = app.deep_link().register_all() {
                eprintln!("[router] failed to register deep link schemes: {e}");
            }
            // Handler for when a URL is opened while running (macOS native / Linux forwarding).
            let handle = app.handle().clone();
            app.deep_link().on_open_url(move |event| {
                for url in event.urls() {
                    match router::parse_uri(url.as_str()) {
                        // A deep link URL is assumed to be an absolute path, so cwd is not needed (None)
                        Ok(route) => dispatch_route(&handle, route, None),
                        Err(e) => eprintln!("[router] ignoring URL {url}: {e}"),
                    }
                }
            });
            // Note the route specified at startup (the frontend takes it out in frontend_ready).
            // Priority: deep link launch (macOS: get_current returns the URL) -> CLI subcommand.
            let mut launch: Option<router::Route> = None;
            if let Ok(Some(urls)) = app.deep_link().get_current() {
                for url in urls {
                    if let Ok(route) = router::parse_uri(url.as_str()) {
                        launch = Some(route);
                        break;
                    }
                }
            }
            if launch.is_none() {
                let argv: Vec<String> = std::env::args().skip(1).collect();
                launch = router::route_from_cli_args(&argv);
            }
            if launch.is_some() {
                *app.state::<AppState>().launch_route.lock().unwrap() = launch;
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            get_connections,
            reset_connections,
            notify_query_finished,
            run_query,
            cancel_query,
            list_query_history,
            list_query_files,
            search_all_query_files,
            cancel_query_file_search,
            read_query_file,
            query_file_path,
            write_query_file,
            write_query_file_if_unchanged,
            create_query_file,
            delete_query_file,
            rename_query_file,
            move_query_file,
            list_schemas,
            set_active_schema,
            get_active_schema,
            disconnect,
            connection_status,
            reconnect,
            list_tables,
            scan_redis_keys,
            list_columns,
            get_schema_map,
            get_primary_keys,
            get_foreign_keys,
            list_processes,
            signal_process,
            run_statements,
            get_ai_info,
            ai_generate_sql,
            build_explain_sql,
            check_dangerous_statement,
            can_rerun_for_output,
            write_run_log_output,
            run_log_to_file,
            ai_explain_plan,
            ai_explain_sql,
            ai_fix_sql,
            ai_chat,
            cancel_ai_chat,
            get_agent_info,
            agent_process::agent_reset,
            agent_process::agent_start,
            agent_process::agent_write,
            agent_process::agent_stop,
            agent_process::agent_run_once,
            agent_process::agent_cancel_once,
            get_config_info,
            third_party_notices,
            about::about_info,
            ensure_config_file,
            read_config_file,
            write_config_file,
            add_file_connection,
            read_override_config_yaml,
            save_override_config_yaml,
            get_general_settings,
            save_general_settings,
            test_config_override_command,
            reveal_config_file,
            get_connections_editor,
            save_connections,
            test_connection,
            write_export_file,
            get_dump_info,
            preview_dump_command,
            run_dump,
            cancel_dump,
            frontend_ready,
            begin_transaction,
            end_transaction,
            list_transactions,
            set_pending_change_count,
        ])
        .build(tauri::generate_context!())
        .expect("error while running tauri application")
        .run(|app, event| match event {
            // Quitting (Cmd+Q, closing the last window) with an open manual transaction or
            // pending changes in the result grid asks first. code: None = asked by the user /
            // the OS; app.exit() (Some) is not held
            tauri::RunEvent::ExitRequested { code: None, api, .. } => {
                if hold_exit_for_transactions(app) {
                    api.prevent_exit();
                }
            }
            tauri::RunEvent::WindowEvent {
                label,
                event: tauri::WindowEvent::CloseRequested { api, .. },
                ..
            } if label == "main" => {
                if hold_exit_for_transactions(app) {
                    api.prevent_close();
                }
            }
            // End the chat agents with the app. Waits (bounded) for them to exit, so that the
            // SIGKILL fallback has run and no agent process outlives Queryfolio. Then start the
            // new version if Check for Updates… installed one
            tauri::RunEvent::Exit => {
                agent_process::stop_all_and_wait(app);
                update::relaunch_if_installed(app);
            }
            _ => {}
        });
}

/// Why an update must not restart the app now, or None. Restarting drops the connections, which
/// rolls open manual transactions back, and the pending changes of the result grid, without the
/// confirmation that quitting shows
async fn transactions_blocking_update(app: &tauri::AppHandle) -> Option<String> {
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    let state = app.state::<AppState>();
    if state.exit_confirmed.load(Ordering::SeqCst) || state.exit_prompt_open.load(Ordering::SeqCst)
    {
        return Some(
            "Queryfolio is quitting, or asking whether to quit. Choose Check for Updates… again \
             if it stays open."
                .into(),
        );
    }
    let open = state.db.open_transactions().await;
    if !open.is_empty() {
        let names: Vec<String> = open.into_iter().map(|(name, _)| name).collect();
        return Some(format!(
            "A manual transaction is open on: {}. Commit or roll it back from the editor toolbar, \
             then choose Check for Updates… again.",
            names.join(", ")
        ));
    }
    if state.db.transaction_ending() {
        return Some(
            "A COMMIT or ROLLBACK is still running. Choose Check for Updates… again once it has \
             finished."
                .into(),
        );
    }
    let pending = state.pending_changes.load(Ordering::SeqCst);
    if pending > 0 {
        return Some(format!(
            "{} in the results pane. Submit or cancel them, then choose Check for Updates… again.",
            pending_changes_phrase(pending)
        ));
    }
    None
}

/// "1 change is waiting for Submit" / "3 changes are waiting for Submit"
fn pending_changes_phrase(count: u32) -> String {
    if count == 1 {
        "1 change is waiting for Submit".into()
    } else {
        format!("{count} changes are waiting for Submit")
    }
}

/// Text and quit button of the quit confirmation for the connections with an open manual
/// transaction and the number of pending changes in the result grid (at least one of them)
fn quit_question(open: &[String], pending: u32) -> (String, &'static str) {
    let mut parts = Vec::new();
    if !open.is_empty() {
        parts.push(format!(
            "A manual transaction is open on: {}.\n\nQuitting rolls it back. Commit it from \
             the editor toolbar first to keep the changes.",
            open.join(", ")
        ));
    }
    if pending > 0 {
        parts.push(format!(
            "{} in the results pane.\n\nQuitting discards them.",
            pending_changes_phrase(pending)
        ));
    }
    let button = if open.is_empty() {
        "Discard and Quit"
    } else {
        "Roll Back and Quit"
    };
    (parts.join("\n\n"), button)
}

/// Whether quitting has to wait because manual transactions are open (CYBERNEURA-DEV-1398) or
/// changes of the result grid have not been submitted (CYBERNEURA-DEV-1657).
/// When it does, shows the confirmation (`quit_question`): its button rolls every transaction
/// back, gives up the pending changes and quits, Cancel keeps the app (and the transactions)
/// open. Rolling back is the only way out: a commit nobody looked at is not something to do on
/// the way out. If the confirmation cannot be shown the app stays open, and if the process dies
/// anyway the server rolls back when the connections drop.
///
/// Also holds, without a dialog, for the moment an update replaces the installed app (update.rs)
fn hold_exit_for_transactions(app: &tauri::AppHandle) -> bool {
    use std::sync::atomic::Ordering;
    use tauri::Manager;
    if update::installing(app) {
        return true;
    }
    let state = app.state::<AppState>();
    if state.exit_confirmed.load(Ordering::SeqCst) {
        return false;
    }
    let open = tauri::async_runtime::block_on(state.db.open_transactions());
    let ending = state.db.transaction_ending();
    let pending = state.pending_changes.load(Ordering::SeqCst);
    if open.is_empty() && !ending && pending == 0 {
        return false;
    }
    if state.exit_prompt_open.swap(true, Ordering::SeqCst) {
        return true;
    }
    if open.is_empty() && ending {
        // A COMMIT / ROLLBACK in flight: let it finish, so its outcome is shown
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
            let dialog_app = app.clone();
            let _ = tauri::async_runtime::spawn_blocking(move || {
                dialog_app
                    .dialog()
                    .message(
                        "A COMMIT or ROLLBACK is still running. Quit again once it has finished.",
                    )
                    .title("Quit Queryfolio")
                    .kind(MessageDialogKind::Info)
                    .buttons(MessageDialogButtons::Ok)
                    .blocking_show_with_result()
            })
            .await;
            app.state::<AppState>().exit_prompt_open.store(false, Ordering::SeqCst);
        });
        return true;
    }
    let names: Vec<String> = open.into_iter().map(|(name, _)| name).collect();
    let app = app.clone();
    tauri::async_runtime::spawn(async move {
        use tauri_plugin_dialog::{
            DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult,
        };
        let (text, quit_button) = quit_question(&names, pending);
        let dialog_app = app.clone();
        let choice = tauri::async_runtime::spawn_blocking(move || {
            dialog_app
                .dialog()
                .message(text)
                .title("Quit Queryfolio")
                .kind(MessageDialogKind::Warning)
                .buttons(MessageDialogButtons::OkCancelCustom(
                    quit_button.into(),
                    "Cancel".into(),
                ))
                .blocking_show_with_result()
        })
        .await
        .unwrap_or_default();
        let state = app.state::<AppState>();
        let quit = matches!(&choice, MessageDialogResult::Custom(label) if label == quit_button);
        if quit {
            // Before the transactions are taken out: an update that finishes its download now
            // must see either them or this (transactions_blocking_update), or it would start
            // replacing the app while this quits. A second quit during the rollback then quits at
            // once, and the server rolls back when the connections drop
            state.exit_confirmed.store(true, Ordering::SeqCst);
        }
        state.exit_prompt_open.store(false, Ordering::SeqCst);
        if quit {
            state.db.rollback_all_transactions().await;
            app.exit(0);
        }
    });
    true
}

#[cfg(test)]
mod quit_question_tests {
    use super::quit_question;

    #[test]
    fn test_quit_question_names_what_is_lost() {
        let open = vec!["shop".to_string(), "log".to_string()];
        let (text, button) = quit_question(&open, 0);
        assert!(text.contains("open on: shop, log."), "{text}");
        assert!(!text.contains("Submit"), "{text}");
        assert_eq!(button, "Roll Back and Quit");

        let (text, button) = quit_question(&[], 1);
        assert!(text.starts_with("1 change is waiting for Submit"), "{text}");
        assert!(!text.contains("transaction"), "{text}");
        assert_eq!(button, "Discard and Quit");

        let (text, button) = quit_question(&open, 3);
        assert!(text.contains("open on: shop, log."), "{text}");
        assert!(text.contains("3 changes are waiting for Submit"), "{text}");
        assert_eq!(button, "Roll Back and Quit");
    }
}

#[cfg(test)]
mod history_entry_tests {
    use super::*;
    use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions};

    async fn memory_pool() -> DbPool {
        // :memory: is a separate DB per connection, so pin the pool to 1 connection
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .in_memory(true),
            )
            .await
            .unwrap();
        let pool = DbPool::Sqlite(pool);
        db::run_query(&pool, "CREATE TABLE t (id INTEGER)", 10, None, false, false)
            .await
            .unwrap();
        pool
    }

    fn record(sql: &str, result: &Result<QueryResult, AppError>) -> history::HistoryEntry {
        history_entry(
            "2026-10-21T10:00:00+09:00".into(),
            sql.into(),
            None,
            result,
            1,
        )
    }

    #[tokio::test]
    async fn readonly_stop_is_recorded_as_blocked() {
        let pool = memory_pool().await;
        let sql = "INSERT INTO t VALUES (1)";
        let result = db::run_query(&pool, sql, 10, None, true, false).await;
        let entry = record(sql, &result);
        assert!(!entry.success);
        assert_eq!(entry.blocked.as_deref(), Some("readonly"));
    }

    #[tokio::test]
    async fn dangerous_stop_is_recorded_as_blocked() {
        let pool = memory_pool().await;
        let sql = "DELETE FROM t";
        let result = db::run_query(&pool, sql, 10, None, false, false).await;
        let entry = record(sql, &result);
        assert!(!entry.success);
        assert_eq!(entry.blocked.as_deref(), Some("dangerous"));
    }

    #[tokio::test]
    async fn other_results_are_not_blocked() {
        let pool = memory_pool().await;
        let ok = db::run_query(&pool, "SELECT * FROM t", 10, None, true, false).await;
        let entry = record("SELECT * FROM t", &ok);
        assert!(entry.success);
        assert_eq!(entry.blocked, None);

        let sql = "SELECT * FROM no_such_table";
        let failed = db::run_query(&pool, sql, 10, None, true, false).await;
        let entry = record(sql, &failed);
        assert!(!entry.success);
        assert_eq!(entry.blocked, None);
    }
}

#[cfg(test)]
mod export_encoding_tests {
    use super::*;

    #[test]
    fn utf8_is_the_default() {
        assert_eq!(
            encode_export_contents("あa", "").unwrap(),
            "あa".as_bytes()
        );
        assert_eq!(
            encode_export_contents("あa", "utf-8").unwrap(),
            "あa".as_bytes()
        );
    }

    #[test]
    fn encodes_cp932_and_euc_jp() {
        // "あ" (hiragana "a") is 0x82 0xA0 in CP932 and 0xA4 0xA2 in EUC-JP
        assert_eq!(
            encode_export_contents("あa", "cp932").unwrap(),
            vec![0x82, 0xA0, 0x61]
        );
        assert_eq!(
            encode_export_contents("あa", "euc-jp").unwrap(),
            vec![0xA4, 0xA2, 0x61]
        );
    }

    #[test]
    fn rejects_unknown_encoding() {
        assert!(encode_export_contents("a", "utf-16").is_err());
    }

    #[test]
    fn rejects_unmappable_characters() {
        // Characters that cannot be converted turn into numeric character references, so return an error instead of silently writing
        assert!(encode_export_contents("a🍣b", "cp932").is_err());
        assert!(encode_export_contents("🍣", "euc-jp").is_err());
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    #[test]
    fn test_full_fetch_blocks_reconnect_without_joining_editor_cancel_targets() {
        let state = AppState::default();
        let full_fetch = state.query_runs.start(&full_fetch_key("export"));
        assert!(connection_has_queries(&state, "export"));
        assert!(state.query_runs.active("export").is_empty());
        drop(full_fetch);
        assert!(!connection_has_queries(&state, "export"));
    }

    #[tokio::test]
    async fn test_failed_cancel_preserves_independent_export_but_retires_shared_session() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("export.db");
        std::fs::File::create(&file).unwrap();
        let server: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: export, engine: sqlite, schema: {}}}",
            serde_json::to_string(&file.to_string_lossy()).unwrap()
        ))
        .unwrap();
        let state = AppState::default();
        state.db.get_pool(&server).await.unwrap();
        let _full_fetch = state.query_runs.start(&full_fetch_key("export"));

        {
            let _run = state.query_runs.start("export");
            let ids = state.query_runs.active("export");
            abort_runs(&state, "export", &ids, true).await;
            assert_eq!(
                state.db.connection_status("export", false).await,
                db::ConnectionStatus::Connected
            );
        }

        state.db.begin_transaction(&server).await.unwrap();
        let _run = state.query_runs.start("export");
        let ids = state.query_runs.active("export");
        abort_runs(&state, "export", &ids, true).await;
        assert!(state.db.transaction("export").await.is_none());
        assert_eq!(
            state.db.connection_status("export", false).await,
            db::ConnectionStatus::Disconnected
        );
    }

    /// Aborting `\c` while it connects to the new database must restore the previous one:
    /// the frontend never hears of the switch, so a backend left on the new database would
    /// send the next query somewhere other than what the UI shows
    #[tokio::test]
    async fn test_aborted_schema_switch_rolls_back() {
        // Arrange: a server that accepts TCP but never answers the handshake
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let server: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: stuck, engine: mysql, host: 127.0.0.1, port: {port}, ssl_mode: disable}}"
        ))
        .unwrap();
        let state = AppState::default();
        state.db.set_schema_override("stuck", "previous".into()).await.unwrap();
        let run = state.query_runs.start("stuck");
        let ids = state.query_runs.active("stuck");

        // Act
        let switch = switch_active_schema(
            &state,
            &server,
            "next".into(),
            std::time::Instant::now(),
            Some(&run),
        );
        let abort = async {
            tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            abort_runs(&state, "stuck", &ids, false).await;
        };
        let (result, ()) = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            async { tokio::join!(switch, abort) },
        )
        .await
        .expect("the abort did not end the switch");

        // Assert
        assert!(matches!(result, Err(AppError::Cancelled)));
        assert_eq!(
            state.db.schema_override("stuck").await.as_deref(),
            Some("previous")
        );
        accept.abort();
    }
}

#[cfg(test)]
mod apply_statements_tests {
    use super::*;

    async fn name_of_row_1(server: &ServerConfig) -> String {
        let db = DbManager::default();
        let DbPool::Sqlite(pool) = db.get_pool(server).await.unwrap() else {
            panic!("not a SQLite pool");
        };
        sqlx::query_scalar("SELECT name FROM t WHERE id = 1")
            .fetch_one(&pool)
            .await
            .unwrap()
    }

    /// Submit after the database was switched must not write to the same-named table of the
    /// new database (CYBERNEURA-DEV-1692)
    #[tokio::test]
    async fn pending_changes_are_applied_only_to_the_expected_schema() {
        // Arrange: two databases with the same table
        let dir = tempfile::tempdir().unwrap();
        let mut servers = Vec::new();
        for file in ["edited.db", "other.db"] {
            let path = dir.path().join(file);
            std::fs::File::create(&path).unwrap();
            let server: ServerConfig = serde_yaml::from_str(&format!(
                "{{name: grid, engine: sqlite, schema: {}}}",
                serde_json::to_string(&path.to_string_lossy()).unwrap()
            ))
            .unwrap();
            let db = DbManager::default();
            let DbPool::Sqlite(pool) = db.get_pool(&server).await.unwrap() else {
                panic!("not a SQLite pool");
            };
            sqlx::raw_sql("CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT); INSERT INTO t VALUES (1, 'old')")
                .execute(&pool)
                .await
                .unwrap();
            servers.push(server);
        }
        let (edited, other) = (servers[0].clone(), servers[1].clone());
        let state = AppState::default();
        *state.servers.lock().await = Some(vec![edited.clone()]);
        let submit = |expected: Option<String>| {
            apply_statements(
                &state,
                "grid".into(),
                vec!["UPDATE t SET name = 'new' WHERE id = 1".into()],
                Some(true),
                expected,
            )
        };

        // Act / Assert: the active database is not the one the result came from
        state
            .db
            .set_schema_override("grid", other.schema.clone().unwrap())
            .await
            .unwrap();
        for expected in [edited.schema.clone(), None] {
            let err = submit(expected).await.unwrap_err();
            assert!(matches!(err, AppError::SchemaChanged));
        }
        assert_eq!(name_of_row_1(&edited).await, "old");
        assert_eq!(name_of_row_1(&other).await, "old");

        // Back on the database the result came from
        state
            .db
            .set_schema_override("grid", edited.schema.clone().unwrap())
            .await
            .unwrap();
        assert_eq!(submit(edited.schema.clone()).await.unwrap(), 1);
        assert_eq!(name_of_row_1(&edited).await, "new");
        assert_eq!(name_of_row_1(&other).await, "old");
    }

    #[test]
    fn no_database_selected_on_both_sides_is_a_match() {
        assert!(check_expected_schema(&None, &None).is_ok());
        assert!(check_expected_schema(&Some("app".into()), &None).is_err());
        assert!(check_expected_schema(&None, &Some("app".into())).is_err());
    }
}

#[cfg(test)]
mod refetch_schema_tests {
    use super::*;

    /// A re-fetch of a displayed result runs only against the database the result came from
    /// (CYBERNEURA-DEV-1572: Copy / Export after switching the database in SCHEMAS)
    #[test]
    fn refetch_is_refused_after_the_active_schema_changed() {
        let shown = Some("app".to_string());
        let other = Some("other".to_string());
        for mode in [
            QueryMode::FullFetch { expected_schema: shown.clone() },
            QueryMode::LogRefetch { expected_schema: shown.clone() },
            QueryMode::Rerun { expected_schema: shown.clone() },
        ] {
            assert!(mode.check_schema(&shown).is_ok());
            let err = mode.check_schema(&other).unwrap_err();
            assert!(matches!(err, AppError::SchemaChanged));
            // No database selected at the displayed run, one selected now, and the reverse
            assert!(mode.check_schema(&None).is_err());
        }
        let unselected = QueryMode::FullFetch { expected_schema: None };
        assert!(unselected.check_schema(&None).is_ok());
        assert!(unselected.check_schema(&shown).is_err());
        // A displayed run that did not say which database it was for is not checked
        assert!(QueryMode::Display { expected_schema: None }.check_schema(&other).is_ok());
    }

    /// A displayed run is refused when the database is no longer the one the screen showed
    /// when it started (CYBERNEURA-DEV-1718: switched while the run was getting a connection)
    #[test]
    fn displayed_run_is_refused_on_another_database() {
        let shown = Some("app".to_string());
        let other = Some("other".to_string());
        let display = QueryMode::Display { expected_schema: Some(shown.clone()) };
        assert!(display.check_schema(&shown).is_ok());
        assert!(matches!(display.check_schema(&other), Err(AppError::SchemaChanged)));
        assert!(display.check_schema(&None).is_err());
        let unselected = QueryMode::Display { expected_schema: Some(None) };
        assert!(unselected.check_schema(&None).is_ok());
        assert!(unselected.check_schema(&shown).is_err());
    }

    /// Switched away and back while the pool was being fetched, the active schema matches but
    /// the pool in hand is the other database's: every mode that names a database refuses it
    #[tokio::test]
    async fn a_pool_of_another_database_is_refused() {
        use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions};
        let pool_of = |database: &str| {
            DbPool::MySql(
                MySqlPoolOptions::new().connect_lazy_with(MySqlConnectOptions::new().database(database)),
            )
        };
        let shown = Some("app".to_string());
        for mode in [
            QueryMode::Display { expected_schema: Some(shown.clone()) },
            QueryMode::Rerun { expected_schema: shown.clone() },
            QueryMode::FullFetch { expected_schema: shown.clone() },
            QueryMode::LogRefetch { expected_schema: shown.clone() },
        ] {
            assert!(mode.check_pool(&pool_of("app")).is_ok());
            assert!(matches!(mode.check_pool(&pool_of("other")), Err(AppError::SchemaChanged)));
        }
        // Not checked when the run did not name a database
        let unchecked = QueryMode::Display { expected_schema: None };
        assert!(unchecked.check_pool(&pool_of("other")).is_ok());
    }

    /// A displayed `\c <db>` / `USE <db>` is not refused for the database it starts from,
    /// so the screen can get back in step with the active database; everything else is
    #[test]
    fn a_displayed_database_switch_is_not_checked_before_it_runs() {
        let shown = Some("app".to_string());
        let other = Some("other".to_string());
        let display = QueryMode::Display { expected_schema: Some(shown.clone()) };
        assert!(display.check_schema_before_run(&other, true).is_ok());
        assert!(display.check_schema_before_run(&other, false).is_err());
        assert!(display.check_schema_before_run(&shown, false).is_ok());
        // A re-run or a re-fetch of a `\c` is still tied to its database
        for mode in [
            QueryMode::Rerun { expected_schema: shown.clone() },
            QueryMode::FullFetch { expected_schema: shown.clone() },
            QueryMode::LogRefetch { expected_schema: shown.clone() },
        ] {
            assert!(mode.check_schema_before_run(&other, true).is_err());
        }
    }
}
