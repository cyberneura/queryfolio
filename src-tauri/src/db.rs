use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Instant;

use base64::Engine as _;
use futures::TryStreamExt;
use serde::Serialize;
use sqlx::mysql::{MySqlConnectOptions, MySqlPoolOptions, MySqlRow, MySqlSslMode};
use sqlx::postgres::{
    PgConnectOptions, PgPoolOptions, PgRow, PgSslMode, PgTypeKind, PgValueFormat,
};
use sqlx::sqlite::{SqliteConnectOptions, SqlitePoolOptions, SqliteRow};
use sqlx::{
    AssertSqlSafe, Column, Connection as _, Executor, Row, SqlSafeStr, Statement as _, TypeInfo,
    ValueRef,
};

use crate::config::{ServerConfig, SqlSslMode};
use crate::error::AppError;
use crate::config::expand_tilde;
use crate::tunnel::SshTunnel;

/// Default upper limit on the number of rows fetched by a single query.
pub const DEFAULT_MAX_ROWS: usize = 1000;

const POOL_MAX_CONNECTIONS: u32 = 3;
const ACQUIRE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(15);
const CONNECTION_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(3);

/// Interval, in VM instructions, at which SQLite's progress handler is called.
/// Smaller values make cancellation more responsive but add execution overhead.
const SQLITE_PROGRESS_HANDLER_OPS: i32 = 1000;

#[derive(Clone)]
pub enum DbPool {
    MySql(sqlx::MySqlPool),
    Postgres(sqlx::PgPool),
    Sqlite(sqlx::SqlitePool),
    /// Redis does not use sqlx. The Client only holds connection info, and
    /// a multiplexed connection is opened on every execution (engines::redis).
    Redis(redis::Client),
    /// Elasticsearch does not use sqlx and calls the REST API via reqwest
    /// (engines::elasticsearch). EsClient only holds base_url and credentials.
    Elasticsearch(crate::engines::elasticsearch::EsClient),
    /// DuckDB does not use sqlx and is wired up with the duckdb crate (engines::duckdb).
    /// It is a SQL engine, but a single connection is kept behind a Mutex.
    DuckDb(crate::engines::duckdb::DuckDbHandle),
    /// DynamoDB does not use sqlx and runs PartiQL (ExecuteStatement) through
    /// the AWS SDK (engines::dynamodb). DynamoClient only holds the SDK client.
    DynamoDb(crate::engines::dynamodb::DynamoClient),
    /// SQL Server does not use sqlx and is wired up with tiberius (engines::mssql).
    /// It is a SQL engine, but a single connection is kept behind a Mutex.
    MsSql(crate::engines::mssql::MsSqlHandle),
}

impl DbPool {
    /// Whether the pool connects to another database than `schema` (the active schema in the
    /// form `resolve_active_schema` gives). The connection's active schema does not answer
    /// this: switched away and back while a pool was being fetched, it reads as unchanged while
    /// the pool in hand is the other database's (CYBERNEURA-DEV-1692 / 1718).
    /// Judged for the engines that switch databases (`\c` / `USE` / the database selector) by
    /// rebuilding the pool: MySQL / PostgreSQL / SQL Server by the database name the pool was
    /// opened with, Redis by its database number. The others either have no database to switch
    /// (Elasticsearch / DynamoDB) or open the file the schema names (SQLite / DuckDB) and are
    /// not judged. `schema` = None (none selected) is not judged either, as a switch cannot
    /// lead back to it
    pub fn is_of_another_database(&self, schema: Option<&str>) -> bool {
        let Some(schema) = schema else {
            return false;
        };
        match self {
            DbPool::MySql(pool) => pool.connect_options().get_database() != Some(schema),
            DbPool::Postgres(pool) => pool.connect_options().get_database() != Some(schema),
            // The handle keeps the name as it was sent to the server: trimmed, and none for an
            // empty or blank `schema` (the login's default database)
            DbPool::MsSql(handle) => {
                handle.database() != Some(schema.trim()).filter(|s| !s.is_empty())
            }
            DbPool::Redis(client) => {
                schema.trim().parse::<i64>().ok()
                    != Some(client.get_connection_info().redis_settings().db())
            }
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ConnectionStatus {
    Connecting,
    Connected,
    Disconnected,
    LastConnected,
    Unknown,
}

#[derive(Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReconnectMode {
    Manual,
    AfterCancellation,
    CancelledWhileConnecting,
}

#[derive(Clone, Copy, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum QueryPhase {
    Connecting,
    Running,
}

tokio::task_local! {
    // A progress channel belongs to one invoke, including its connection retries.
    pub(crate) static QUERY_PROGRESS: tauri::ipc::Channel<QueryPhase>;
}

pub(crate) fn report_query_phase(phase: QueryPhase) {
    let _ = QUERY_PROGRESS.try_with(|channel| channel.send(phase));
}

#[derive(Debug, Serialize)]
pub struct QueryResult {
    pub columns: Vec<String>,
    pub rows: Vec<Vec<serde_json::Value>>,
    pub row_count: usize,
    pub affected_rows: Option<u64>,
    pub truncated: bool,
    pub elapsed_ms: u64,
    /// The LIMIT value that was added automatically (None if none was added)
    pub applied_limit: Option<u64>,
    /// The active schema after switching with `\c` (None otherwise).
    /// Returned so that the frontend display, schema browser and completion follow along.
    #[serde(default)]
    pub switched_schema: Option<String>,
    /// Indexes of the columns holding binary data (PostgreSQL BYTEA, MySQL binary string
    /// types, and SQLite columns where some cell was a BLOB, since SQLite types each
    /// value). Filled for the sqlx engines only. Bytes that are valid UTF-8 are shown as a
    /// plain string, so the grid must not name such a row by that string in a WHERE (on
    /// SQLite it can match a TEXT row with the same spelling; on PostgreSQL the literal is
    /// parsed as bytea input syntax) or copy it into an INSERT as text.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binary_columns: Vec<usize>,
    /// Indexes of the columns whose shown value cannot name a row through a literal in a
    /// WHERE (a superset of the binary columns). Decided by an allowlist of types whose
    /// value round-trips exactly (integers, exact numerics, text, UUID, dates and times,
    /// booleans, enums); anything else is reported — JSON / JSONB (`'"123"'` and `'123'`
    /// are shown alike), arrays, floats, user-defined and undecodable types. The grid does
    /// not delete or edit a row whose primary key is in one of these columns.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub key_unsafe_columns: Vec<usize>,
}

/// Manager that holds the pool and SSH tunnel for each connection name.
///
/// The maps are guarded by one tokio Mutex (`inner`), but establishing a pool
/// (SSH tunnel + DB handshake, which can take seconds or hang until a timeout)
/// is done outside it, under a per-connection lock (`ConnectionSession::connecting`). Holding
/// `inner` across the connect would make a slow connection block queries on
/// every other connection. The per-connection lock still prevents creating the
/// same connection's pool / tunnel twice.
#[derive(Default)]
pub struct DbManager {
    inner: tokio::sync::Mutex<DbManagerInner>,
    /// The current session of each connection, replaced by a forced reconnect
    sessions: std::sync::Mutex<HashMap<String, Arc<ConnectionSession>>>,
    /// Per DuckDB connection, held for as long as its file is open (duckdb::connect_exclusive).
    /// Outside the session, because the file can stay open past the session's end
    duckdb_files: std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Failed password refreshes per pool, keyed by the pool's current connect options
    /// (ConnectOptionsSnapshot::key; see refresh_password)
    password_refresh_failures: std::sync::Mutex<HashMap<usize, u64>>,
    /// Numbers the manual transactions (ManualTransaction::id), so that a stale id held by the
    /// frontend never matches a later transaction of the same connection
    next_transaction_id: AtomicU64,
    /// COMMIT / ROLLBACKs in flight (end_transaction). The transaction has left the map by
    /// then, so quitting checks this too: the user has not seen whether the commit worked
    transactions_ending: AtomicU64,
}

#[derive(Default)]
struct DbManagerInner {
    pools: HashMap<String, DbPool>,
    tunnels: HashMap<String, SshTunnel>,
    /// Per-connection override of the active schema (database).
    /// Present only while switched to a database different from the schema in the config.
    schema_overrides: HashMap<String, String>,
    /// Bumped by reset(). Together with `generations` it tells get_pool that the
    /// state it read before connecting is stale (see still_current).
    reset_epoch: u64,
    /// Per-connection counter bumped whenever its pool / tunnel / schema override
    /// is dropped or replaced (disconnect, schema switch, rollback)
    generations: HashMap<String, u64>,
    /// Open manual transactions per connection (at most one each, CYBERNEURA-DEV-1398).
    /// Dropped together with the connection's pool: the held connection is set to close on
    /// drop, so the server rolls the transaction back
    transactions: HashMap<String, ManualTransaction>,
}

impl DbManagerInner {
    /// Forgets manual transactions whose session was closed after a statement
    /// (run_query_in_transaction: the database stopped answering), so that the connection is
    /// back in Auto for the frontend and Manual can start a new one. A session locked by a
    /// running statement is still open
    fn prune_closed_transactions(&mut self) {
        self.transactions
            .retain(|_, tx| tx.conn.try_lock().map(|conn| conn.is_some()).unwrap_or(true));
    }

    fn generation(&self, connection: &str) -> (u64, u64) {
        (
            self.reset_epoch,
            self.generations.get(connection).copied().unwrap_or(0),
        )
    }

    /// Whether a pool / tunnel established from the state read at `generation` can
    /// still be cached. Ok(false) = the connection was disconnected / its schema was
    /// switched meanwhile, so connect again from the current state. Err = the config
    /// was reloaded meanwhile: the caller's ServerConfig itself may be stale, so
    /// retrying with it would cache a pool built from the old host / credentials
    fn still_current(&self, connection: &str, generation: (u64, u64)) -> Result<bool, AppError> {
        let current = self.generation(connection);
        if current.0 != generation.0 {
            return Err(reloaded_while_connecting());
        }
        Ok(current == generation)
    }

    fn bump_generation(&mut self, connection: &str) {
        *self.generations.entry(connection.to_string()).or_insert(0) += 1;
    }

    fn discard_connection(&mut self, connection: &str) {
        self.pools.remove(connection);
        self.tunnels.remove(connection);
        self.transactions.remove(connection);
        self.bump_generation(connection);
    }

    fn has_live_tunnel(&mut self, connection: &str) -> bool {
        self.tunnels
            .get_mut(connection)
            .is_none_or(SshTunnel::is_alive)
    }
}

fn reloaded_while_connecting() -> AppError {
    AppError::Config("The configuration was reloaded while connecting. Run the query again.".into())
}

/// Everything done on a connection between two forced reconnects. Reconnect retires the session,
/// which ends its work at once instead of waiting for it: a tunnel or server that went silent
/// may never answer, and an attempt to connect can wait for a prompt nobody sees
#[derive(Default)]
pub struct ConnectionSession {
    /// Held while a pool / tunnel is being established, and while a password_command password is
    /// being refreshed. Part of the session so that a new one never queues behind a stuck attempt
    connecting: tokio::sync::Mutex<()>,
    retired: tokio_util::sync::CancellationToken,
}

impl ConnectionSession {
    /// Runs `work` unless the session is retired (then AppError::ConnectionReset). Take the
    /// session before the pool or transaction that `work` uses
    pub async fn run<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, AppError>>,
    ) -> Result<T, AppError> {
        if self.retired.is_cancelled() {
            return Err(AppError::ConnectionReset);
        }
        tokio::select! {
            // A result that is already there wins: a write that went through must not be
            // reported as unknown
            biased;
            result = work => match result {
                // Stopped by the same Reconnect (CancelRegistry::stop_all)
                Err(AppError::Cancelled) if self.retired.is_cancelled() => {
                    Err(AppError::ConnectionReset)
                }
                result => result,
            },
            _ = self.retired.cancelled() => Err(AppError::ConnectionReset),
        }
    }
}

/// How long a forced reconnect keeps the old pool and tunnel for stopping, in the background, the
/// queries that still run on the server
const RETIRED_CANCEL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(5);

impl DbManager {
    pub fn session(&self, connection: &str) -> Arc<ConnectionSession> {
        self.sessions
            .lock()
            .unwrap()
            .entry(connection.to_string())
            .or_default()
            .clone()
    }

    fn is_connecting(&self, connection: &str) -> bool {
        self.sessions
            .lock()
            .unwrap()
            .get(connection)
            .is_some_and(|session| session.connecting.try_lock().is_err())
    }

    /// The user's Reconnect: drops the connection's pool, tunnel and manual transaction, ends
    /// whatever is using or establishing them, and connects again. It waits for none of that
    /// work, so it also gets out of a connection that no longer answers.
    ///
    /// `stop` cancels the running queries on the server (CancelRegistry::stop_all). It runs in the
    /// background over the old connection, which may well be dead.
    ///
    /// Returns false when another forced reconnect took over meanwhile.
    pub async fn force_reconnect(
        &self,
        server: &ServerConfig,
        config_epoch: u64,
        stop: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> Result<bool, AppError> {
        let name = &server.name;
        let (session, pool, tunnel) = {
            let mut inner = self.inner.lock().await;
            if inner.reset_epoch != config_epoch {
                return Err(reloaded_while_connecting());
            }
            let session = Arc::new(ConnectionSession::default());
            let retired = self
                .sessions
                .lock()
                .unwrap()
                .insert(name.clone(), session.clone());
            // Under `inner`, so that `establish` sees either the old state or the retirement
            if let Some(retired) = retired {
                retired.retired.cancel();
            }
            let pool = inner.pools.remove(name);
            let tunnel = inner.tunnels.remove(name);
            inner.discard_connection(name);
            (session, pool, tunnel)
        };
        let pool = match pool {
            // Dropped at once: opening the file again waits for it to be closed
            Some(DbPool::DuckDb(handle)) => {
                handle.interrupt();
                None
            }
            pool => pool,
        };
        tokio::spawn(async move {
            let _ = tokio::time::timeout(RETIRED_CANCEL_TIMEOUT, stop).await;
            drop(pool);
            drop(tunnel);
        });
        let connect = Box::pin(self.establish(server, config_epoch, &session));
        tokio::select! {
            biased;
            _ = session.retired.cancelled() => Ok(false),
            result = connect => result.map(|_| true),
        }
    }

    fn cached_connection_status(
        &self,
        inner: &mut DbManagerInner,
        connection: &str,
    ) -> ConnectionStatus {
        if inner.has_live_tunnel(connection) {
            if let Some(pool) = inner.pools.get(connection) {
                return match pool {
                    DbPool::Redis(_) | DbPool::Elasticsearch(_) | DbPool::DynamoDb(_) => {
                        ConnectionStatus::LastConnected
                    }
                    _ => ConnectionStatus::Connected,
                };
            }
        }
        if self.is_connecting(connection) {
            ConnectionStatus::Connecting
        } else {
            ConnectionStatus::Disconnected
        }
    }

    pub async fn connection_status(&self, connection: &str, verify_idle: bool) -> ConnectionStatus {
        let (pool, generation) = {
            let mut inner = self.inner.lock().await;
            let status = self.cached_connection_status(&mut inner, connection);
            if status != ConnectionStatus::Connected || !verify_idle {
                return status;
            }
            (inner.pools[connection].clone(), inner.generation(connection))
        };
        let probe_status = match pool {
            DbPool::MySql(pool) => probe_idle_pool(&pool).await,
            DbPool::Postgres(pool) => probe_idle_pool(&pool).await,
            DbPool::Sqlite(pool) if pool.is_closed() => ConnectionStatus::Disconnected,
            DbPool::MsSql(handle) if !crate::engines::mssql::has_client(&handle) => {
                ConnectionStatus::Disconnected
            }
            _ => ConnectionStatus::Connected,
        };
        let mut inner = self.inner.lock().await;
        let status = self.cached_connection_status(&mut inner, connection);
        if status == ConnectionStatus::Connected && inner.generation(connection) == generation {
            return probe_status;
        }
        status
    }

    /// Recovers the connection after a cancelled query. Probes the existing connection first so
    /// cancelling a healthy query does not reopen its tunnel or ask for auth. (The user's
    /// Reconnect is force_reconnect.)
    pub async fn reconnect(
        &self,
        server: &ServerConfig,
        mode: ReconnectMode,
        config_epoch: u64,
    ) -> Result<bool, AppError> {
        let name = &server.name;
        let (generation, had_pool, pool_to_probe) = {
            let mut inner = self.inner.lock().await;
            if inner.reset_epoch != config_epoch {
                return Err(reloaded_while_connecting());
            }
            let had_pool = inner.pools.contains_key(name);
            if mode == ReconnectMode::CancelledWhileConnecting && inner.has_live_tunnel(name) {
                // A cancelled attempt without any established session may still have an SSH
                // agent prompt waiting on a blocking worker. This includes an empty cached pool.
                let has_session = match inner.pools.get(name) {
                    None => false,
                    Some(DbPool::MySql(pool)) => pool.size() > 0,
                    Some(DbPool::Postgres(pool)) => pool.size() > 0,
                    Some(DbPool::Redis(_)) => false,
                    Some(DbPool::MsSql(handle)) => crate::engines::mssql::has_client(handle),
                    Some(_) => true,
                };
                if !has_session {
                    return Ok(false);
                }
            }
            let pool = if inner.has_live_tunnel(name) {
                inner.pools.get(name).cloned()
            } else {
                None
            };
            (inner.generation(name), had_pool, pool)
        };
        let rebuild_mssql_session = matches!(pool_to_probe, Some(DbPool::MsSql(_)));
        if let Some(pool) = pool_to_probe {
            if pool_is_reachable(&pool).await {
                return Ok(false);
            }
        }

        {
            let mut inner = self.inner.lock().await;
            if !inner.still_current(name, generation)? {
                return Ok(false);
            }
            if !had_pool && inner.pools.contains_key(name) && inner.has_live_tunnel(name) {
                // Another caller finished connecting after we read the snapshot.
                return Ok(false);
            }
            inner.prune_closed_transactions();
            if inner.transactions.contains_key(name) {
                return Ok(false);
            }
            // Join a pending initial attempt when it has no cached pool or tunnel.
            // There may already be an SSH agent prompt waiting for the user.
            if rebuild_mssql_session && inner.has_live_tunnel(name) {
                // Attention retired the TDS session. Use the same forward and resolve the
                // current password again when get_pool builds the new SQL Server handle.
                inner.pools.remove(name);
                inner.bump_generation(name);
            } else if inner.pools.contains_key(name) || inner.tunnels.contains_key(name) {
                inner.discard_connection(name);
            }
        }
        self.get_pool_for_epoch(server, Some(config_epoch)).await?;
        Ok(true)
    }

    pub async fn get_pool(&self, server: &ServerConfig) -> Result<DbPool, AppError> {
        // Note the reset epoch the caller's ServerConfig belongs to before waiting
        // on the per-connection lock: a reload while waiting (e.g. behind another
        // caller that is connecting) must not let this stale config be cached
        self.get_pool_for_epoch(server, None).await
    }

    pub async fn config_epoch(&self) -> u64 {
        self.inner.lock().await.reset_epoch
    }

    async fn get_pool_for_epoch(
        &self,
        server: &ServerConfig,
        expected_epoch: Option<u64>,
    ) -> Result<DbPool, AppError> {
        let entry_epoch = {
            let inner = self.inner.lock().await;
            if expected_epoch.is_some_and(|epoch| epoch != inner.reset_epoch) {
                return Err(reloaded_while_connecting());
            }
            if let Some(pool) = inner.pools.get(&server.name) {
                return Ok(pool.clone());
            }
            inner.reset_epoch
        };
        loop {
            let session = self.session(&server.name);
            tokio::select! {
                biased;
                // A forced reconnect replaced the session: join its attempt
                _ = session.retired.cancelled() => {}
                // Boxed: the state of connecting is large, and every command that uses a pool
                // would carry it inline (debug builds overflowed the stack)
                result = Box::pin(self.establish(server, entry_epoch, &session)) => return result,
            }
        }
    }

    /// Connects and caches the pool / tunnel, or returns the pool another caller cached. Run it
    /// against `session.retired`: it does not finish once the session is retired
    async fn establish(
        &self,
        server: &ServerConfig,
        entry_epoch: u64,
        session: &ConnectionSession,
    ) -> Result<DbPool, AppError> {
        // Only one task establishes a given connection at a time. Others wait
        // here and then pick up the pool it cached
        let _connecting = session.connecting.lock().await;

        // The output of password_command, fetched at most once per get_pool even when the loop
        // connects again. It goes only into the cloned ServerConfig (so every engine that reads
        // server.password works unchanged) and from there into the new pool's connect options
        let mut password: Option<String> = None;
        loop {
            // Snapshot the state needed to connect, then release `inner` so that
            // other connections are not blocked while this one connects
            let (server, tunnel_port, generation) = {
                let inner = self.inner.lock().await;
                if session.retired.is_cancelled() {
                    // The new session has its own attempt; a second one would replace its tunnel
                    drop(inner);
                    return std::future::pending().await;
                }
                let generation = inner.generation(&server.name);
                if generation.0 != entry_epoch {
                    return Err(reloaded_while_connecting());
                }
                if let Some(pool) = inner.pools.get(&server.name) {
                    return Ok(pool.clone());
                }
                // If the active schema has been switched, replace the target database
                let mut server = server.clone();
                if let Some(schema) = inner.schema_overrides.get(&server.name) {
                    server.schema = Some(schema.clone());
                }
                let tunnel_port = inner.tunnels.get(&server.name).map(|t| t.local_port);
                (server, tunnel_port, generation)
            };
            let mut server = server;
            if let Some(command) = server.password_command()? {
                if password.is_none() {
                    password =
                        Some(crate::config::run_password_command(&server.name, command).await?);
                }
                server.password = password.clone();
            }
            let server = &server;

            let engine = parse_engine(&server.engine)?;

            // If an SSH tunnel is needed, establish it first and replace the target with the local port
            let (host, port) = match (&server.ssh_tunnel, engine) {
                // Tunnels are meaningless for file-based engines
                (Some(_), Engine::Sqlite) => {
                    return Err(AppError::Config(
                        "ssh_tunnel cannot be used with sqlite".into(),
                    ));
                }
                (Some(_), Engine::DuckDb) => {
                    return Err(AppError::Config(
                        "ssh_tunnel cannot be used with duckdb".into(),
                    ));
                }
                // DynamoDB connects directly to the HTTPS AWS endpoint (SigV4 signing
                // requires the regional endpoint). Tunnels are not supported
                (Some(_), Engine::DynamoDb) => {
                    return Err(AppError::Config(
                        "ssh_tunnel cannot be used with dynamodb".into(),
                    ));
                }
                (Some(tunnel_config), _) => {
                    // If only the pool was dropped (e.g. by a schema switch), the existing tunnel
                    // points to the same target host, so it is reused as is
                    let local_port = match tunnel_port {
                        Some(local_port) => local_port,
                        None => {
                            let target_host =
                                server.host.clone().unwrap_or_else(|| "localhost".into());
                            let target_port = server.port.unwrap_or(default_port(engine));
                            let tunnel_config = tunnel_config.clone();
                            // ssh2 is blocking, so run it with spawn_blocking
                            let tunnel = tokio::task::spawn_blocking(move || {
                                SshTunnel::start(&tunnel_config, &target_host, target_port)
                            })
                            .await
                            .map_err(|e| {
                                AppError::SshTunnel(format!("SSH tunnel task failed: {e}"))
                            })??;
                            let local_port = tunnel.local_port;
                            // Cache the tunnel right away (even if the DB connect below
                            // fails, the next attempt reuses it), unless the connection
                            // was disconnected / reset meanwhile
                            let mut inner = self.inner.lock().await;
                            if !inner.still_current(&server.name, generation)? {
                                continue;
                            }
                            inner.tunnels.insert(server.name.clone(), tunnel);
                            local_port
                        }
                    };
                    ("127.0.0.1".to_string(), local_port)
                }
                (None, _) => (
                    server.host.clone().unwrap_or_else(|| "localhost".into()),
                    server.port.unwrap_or(default_port(engine)),
                ),
            };

            let connected = if engine == Engine::DuckDb {
                let file = self
                    .duckdb_files
                    .lock()
                    .unwrap()
                    .entry(server.name.clone())
                    .or_default()
                    .clone();
                crate::engines::duckdb::connect_exclusive(server, file)
                    .await
                    .map(DbPool::DuckDb)
            } else {
                connect(server, engine, &host, port).await
            };
            let mut inner = self.inner.lock().await;
            // The handshake itself may fail *because* of the change (a disconnect
            // kills the tunnel it was using), so look at the generation before
            // reporting the error
            let pool = match connected {
                Ok(pool) => pool,
                Err(e) => {
                    if inner.still_current(&server.name, generation)? {
                        return Err(e);
                    }
                    continue;
                }
            };
            // A disconnect / schema switch happened while connecting: this pool may
            // point at a dropped tunnel or the old database, so discard it and
            // connect again from the current state (a reload is an error, see still_current)
            if !inner.still_current(&server.name, generation)? {
                continue;
            }
            inner.pools.insert(server.name.clone(), pool.clone());
            return Ok(pool);
        }
    }

    /// get_pool + run_with_password_refresh, ended by a forced reconnect (ConnectionSession).
    pub async fn with_pool<T, F, Fut>(
        &self,
        server: &ServerConfig,
        retry: PasswordRetry,
        op: F,
    ) -> Result<T, AppError>
    where
        F: Fn(DbPool) -> Fut,
        Fut: std::future::Future<Output = Result<T, AppError>>,
    {
        loop {
            let session = self.session(&server.name);
            let pool = self.get_pool(server).await?;
            if session.retired.is_cancelled() {
                // Reconnected while connecting: nothing was sent yet, so use the new session
                continue;
            }
            return session
                .run(self.run_with_password_refresh(server, pool, retry, &op))
                .await;
        }
    }

    /// Runs `op` on the pool. On a password_command connection (Postgres / MySQL), if it fails
    /// with an authentication error that `retry` allows, re-runs password_command, gives the new
    /// password to the pool and runs `op` once more.
    ///
    /// sqlx opens later connections with the options the pool was created with, so a pool built
    /// from a short-lived token (RDS IAM auth: 15 minutes) starts failing on new connections
    /// while the established ones keep working.
    ///
    /// The new password is applied with `Pool::set_connect_options` instead of rebuilding the
    /// pool, so every copy of the pool (e.g. the one a CancelTarget holds) sees it, established
    /// connections are kept, and the SSH tunnel is left alone.
    pub async fn run_with_password_refresh<T, F, Fut>(
        &self,
        server: &ServerConfig,
        pool: DbPool,
        retry: PasswordRetry,
        op: F,
    ) -> Result<T, AppError>
    where
        F: Fn(DbPool) -> Fut,
        Fut: std::future::Future<Output = Result<T, AppError>>,
    {
        let refreshable = matches!(pool, DbPool::Postgres(_) | DbPool::MySql(_));
        if server.password_command.is_none() || !refreshable {
            return op(pool).await;
        }
        let seen = self.refresh_state(&pool);
        match op(pool.clone()).await {
            Err(error) if should_refresh_password(retry, &error) => {
                self.refresh_password(server, &pool, seen, error).await?;
                op(pool).await
            }
            result => result,
        }
    }

    /// Re-runs password_command and applies its output to the pool.
    ///
    /// Single-flight per pool: operations that hit the expiry together (TABLES pane, completion,
    /// a query) wait on the connection lock, and only the first one runs the command, so a
    /// helper that prompts (SSO, Touch ID) prompts once. The others see that the pool was
    /// refreshed (its connect options were replaced), or that an attempt on it failed, since
    /// they started, and just retry. Failures count too: otherwise every waiter would run a
    /// failing helper again (one prompt or one 60-second timeout each).
    ///
    /// The state belongs to the pool, not the connection name: an operation can still hold an
    /// older pool of the connection (dropped by a schema switch / reload), and refreshing that
    /// one says nothing about the pool another operation is using
    async fn refresh_password(
        &self,
        server: &ServerConfig,
        pool: &DbPool,
        seen: RefreshState,
        auth_error: AppError,
    ) -> Result<(), AppError> {
        let session = self.session(&server.name);
        let _refreshing = session.connecting.lock().await;
        if self.refresh_state(pool) != seen {
            return Ok(());
        }
        let Some(command) = server.password_command()? else {
            return Err(auth_error);
        };
        eprintln!(
            "[db] '{}': authentication failed, re-running password_command",
            server.name
        );
        let fetched = crate::config::run_password_command(&server.name, command).await;
        let key = seen.options.key();
        let mut failures = self.password_refresh_failures.lock().unwrap();
        match fetched {
            Ok(password) => {
                set_pool_password(pool, &password);
                failures.remove(&key);
                Ok(())
            }
            Err(refresh_error) => {
                *failures.entry(key).or_insert(0) += 1;
                // Report the command's failure too: the auth error alone would hide a problem on
                // the token side (an expired SSO session etc.)
                Err(AppError::Config(format!(
                    "{auth_error}\nRe-running password_command failed: {refresh_error}"
                )))
            }
        }
    }

    fn refresh_state(&self, pool: &DbPool) -> RefreshState {
        let options = ConnectOptionsSnapshot::of(pool);
        let failures = self
            .password_refresh_failures
            .lock()
            .unwrap()
            .get(&options.key())
            .copied()
            .unwrap_or(0);
        RefreshState { options, failures }
    }

    /// Drops all pools and tunnels. Called when the config is reloaded.
    pub async fn reset(&self) {
        let mut inner = self.inner.lock().await;
        inner.pools.clear();
        inner.tunnels.clear();
        inner.schema_overrides.clear();
        inner.transactions.clear();
        inner.reset_epoch += 1;
        drop(inner);
        self.password_refresh_failures.lock().unwrap().clear();
    }

    /// Drops the pool and SSH tunnel of the given connection.
    /// Call this when the connection is judged to be no longer needed (e.g. when
    /// all editor tabs are closed). The tunnel and the pool must always be dropped
    /// together: if a pool kept holding connections to the dead local port of the
    /// tunnel, queries would fail the next time this connection is used.
    /// The active schema selection (schema_overrides) is UI state, so it is kept,
    /// so that the next reconnect uses the same schema.
    pub async fn disconnect(&self, connection: &str) {
        self.inner.lock().await.discard_connection(connection);
    }

    /// Switches the active schema (database) of a connection.
    /// Drops the pool and reconnects to the new database from the next query
    /// (switching by rebuilding the pool rather than SQL USE prevents session
    /// state from diverging between connections in the pool).
    /// The SSH tunnel is kept because the target host does not change.
    ///
    /// Refused while the connection has a manual transaction (dropping the pool would roll it
    /// back), checked under the same lock as the switch so a BEGIN cannot slip in between
    pub async fn set_schema_override(
        &self,
        connection: &str,
        schema: String,
    ) -> Result<(), AppError> {
        self.replace_schema_override(connection, Some(schema)).await
    }

    /// Sets or clears the active schema override.
    /// Passing None goes back to the schema in the config file.
    async fn replace_schema_override(
        &self,
        connection: &str,
        schema: Option<String>,
    ) -> Result<(), AppError> {
        let mut inner = self.inner.lock().await;
        if inner.transactions.contains_key(connection) {
            return Err(AppError::Session(
                "Commit or roll back the manual transaction before switching the database".into(),
            ));
        }
        match schema {
            Some(schema) => {
                inner.schema_overrides.insert(connection.to_string(), schema);
            }
            None => {
                inner.schema_overrides.remove(connection);
            }
        }
        inner.pools.remove(connection);
        inner.transactions.remove(connection);
        inner.bump_generation(connection);
        Ok(())
    }

    /// When switching fails (e.g. a nonexistent database was specified), restores
    /// the active schema to previous.
    ///
    /// This is a compare-and-swap that restores only if the current value equals
    /// expected (the value we set). It avoids rolling back a different value the
    /// user may have chosen (e.g. via schema selection) during the switch.
    /// Returns true if it restored.
    pub async fn rollback_schema_override(
        &self,
        connection: &str,
        expected: &str,
        previous: Option<String>,
    ) -> bool {
        // Do the check and write-back in the same lock scope so nothing can interleave
        let mut inner = self.inner.lock().await;
        if inner.schema_overrides.get(connection).map(String::as_str) != Some(expected) {
            return false;
        }
        match previous {
            Some(previous) => {
                inner
                    .schema_overrides
                    .insert(connection.to_string(), previous);
            }
            None => {
                inner.schema_overrides.remove(connection);
            }
        }
        inner.pools.remove(connection);
        inner.transactions.remove(connection);
        inner.bump_generation(connection);
        true
    }

    /// Returns the active schema override of a connection (None if there is none).
    pub async fn schema_override(&self, connection: &str) -> Option<String> {
        self.inner.lock().await.schema_overrides.get(connection).cloned()
    }

    /// Starts a manual transaction on the connection (CYBERNEURA-DEV-1398): takes one
    /// connection out of the pool for the transaction's whole life and sends BEGIN on it.
    /// Every statement of the connection then runs on that session (run_query routes it), so
    /// `UPDATE` → `SELECT` → Rollback sees and undoes its own changes. The other pool
    /// connections stay with the process list, completion and the AI chat, which never see the
    /// uncommitted changes.
    ///
    /// Returns the transaction's id. If the connection already has one, its id is returned
    /// (one per connection: holding more would starve the pool of 3).
    ///
    /// The connection is marked to close on drop instead of going back to the pool: whatever
    /// ends the transaction abnormally (disconnect, config reload, schema switch, a discarded
    /// pool after a failed cancel, app exit) closes the session, and the server rolls back.
    /// BEGIN goes through sqlx's TransactionManager so that sqlx knows the depth: a nested
    /// `begin` on this connection becomes a SAVEPOINT, and the agent guard's
    /// `begin_with("BEGIN READ ONLY")` fails instead of opening (and later rolling back) a
    /// second transaction.
    pub async fn begin_transaction(&self, server: &ServerConfig) -> Result<u64, AppError> {
        if !supports_manual_transaction(parse_engine(&server.engine)?) {
            return Err(AppError::Config(
                "Manual transactions are available for MySQL, PostgreSQL and SQLite connections"
                    .into(),
            ));
        }
        let generation = {
            let mut inner = self.inner.lock().await;
            inner.prune_closed_transactions();
            if let Some(existing) = inner.transactions.get(&server.name) {
                return Ok(existing.id);
            }
            inner.generation(&server.name)
        };
        let (conn, pool, session) = self
            .with_pool(server, PasswordRetry::BeforeStatement, |pool: DbPool| async move {
                let mut conn = DbConnection::acquire(&pool).await?;
                conn.close_on_drop();
                let session = conn.begin_manual(server.readonly).await?;
                Ok((conn, pool, session))
            })
            .await?;
        let mut inner = self.inner.lock().await;
        // A disconnect / schema switch / reload while connecting dropped the pool this
        // connection came from: do not keep a transaction the rest of the app no longer knows
        if inner.generation(&server.name) != generation {
            return Err(AppError::Config(
                "The connection was reset while the transaction was starting. Try again.".into(),
            ));
        }
        // Lost a race with another begin: keep that one (this connection closes on drop)
        inner.prune_closed_transactions();
        if let Some(existing) = inner.transactions.get(&server.name) {
            return Ok(existing.id);
        }
        let id = self.next_transaction_id.fetch_add(1, Ordering::SeqCst) + 1;
        inner.transactions.insert(
            server.name.clone(),
            ManualTransaction {
                id,
                conn: Arc::new(tokio::sync::Mutex::new(Some(conn))),
                pool,
                session,
            },
        );
        Ok(id)
    }

    /// Commits (commit = true) or rolls back the connection's manual transaction `id`.
    ///
    /// The transaction is taken out of the map first, so statements arriving meanwhile get
    /// "no longer open" instead of running on a session that is ending. It then waits for a
    /// statement still running on the session. Whatever the outcome, the session is closed
    /// afterwards (close on drop): a failed COMMIT / ROLLBACK leaves nothing open on the server.
    pub async fn end_transaction(
        &self,
        connection: &str,
        id: u64,
        commit: bool,
    ) -> Result<(), AppError> {
        let session = self.session(connection);
        let tx = {
            let mut inner = self.inner.lock().await;
            match inner.transactions.get(connection) {
                Some(tx) if tx.id == id => inner.transactions.remove(connection),
                _ => None,
            }
        };
        let Some(tx) = tx else {
            return Err(AppError::TransactionEnded);
        };
        self.transactions_ending.fetch_add(1, Ordering::SeqCst);
        let result = session.run(Self::finish(tx, commit)).await;
        self.transactions_ending.fetch_sub(1, Ordering::SeqCst);
        result
    }

    /// Whether a COMMIT / ROLLBACK is in flight
    pub fn transaction_ending(&self) -> bool {
        self.transactions_ending.load(Ordering::SeqCst) > 0
    }

    async fn finish(tx: ManualTransaction, commit: bool) -> Result<(), AppError> {
        // Taken out so that a statement that got hold of this transaction before it left the
        // map, and locks it after this, finds it ended instead of running auto-committed
        let Some(mut conn) = tx.conn.lock().await.take() else {
            return Err(AppError::TransactionEnded);
        };
        conn.end_manual(commit).await.map_err(|e| {
            if let AppError::Session(_) = e {
                return e;
            }
            let action = if commit { "COMMIT" } else { "ROLLBACK" };
            AppError::Config(format!(
                "{action} failed: {e}\nThe transaction's connection was closed, so the server \
                 rolls back whatever was not committed."
            ))
        })
    }

    /// Rolls back every open manual transaction (app exit). Each ROLLBACK is bounded so an
    /// unreachable server does not hold the exit; closing the connection rolls back anyway
    pub async fn rollback_all_transactions(&self) {
        let transactions: Vec<ManualTransaction> = {
            let mut inner = self.inner.lock().await;
            inner.transactions.drain().map(|(_, tx)| tx).collect()
        };
        for tx in transactions {
            let _ = tokio::time::timeout(std::time::Duration::from_secs(5), async {
                if let Some(mut conn) = tx.conn.lock().await.take() {
                    let _ = conn.end_manual(false).await;
                }
            })
            .await;
        }
    }

    /// The connection's open manual transaction, if any
    pub async fn transaction(&self, connection: &str) -> Option<ManualTransaction> {
        let mut inner = self.inner.lock().await;
        inner.prune_closed_transactions();
        inner.transactions.get(connection).cloned()
    }

    /// Every open manual transaction as (connection, id), sorted by connection name
    pub async fn open_transactions(&self) -> Vec<(String, u64)> {
        let mut inner = self.inner.lock().await;
        inner.prune_closed_transactions();
        let mut open: Vec<(String, u64)> = inner
            .transactions
            .iter()
            .map(|(name, tx)| (name.clone(), tx.id))
            .collect();
        open.sort();
        open
    }
}

#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Engine {
    MySql,
    Postgres,
    Sqlite,
    Redis,
    Elasticsearch,
    DuckDb,
    DynamoDb,
    MsSql,
}

/// A single connection acquired from the pool for exclusive use during execution.
/// The cancellation target (backend PID, etc.) is session-level information,
/// so queries run on this connection rather than directly on the pool.
enum DbConnection {
    MySql(sqlx::pool::PoolConnection<sqlx::MySql>),
    Postgres(sqlx::pool::PoolConnection<sqlx::Postgres>),
    Sqlite(sqlx::pool::PoolConnection<sqlx::Sqlite>),
}

impl DbConnection {
    async fn acquire(pool: &DbPool) -> Result<Self, AppError> {
        Ok(match pool {
            DbPool::MySql(p) => DbConnection::MySql(p.acquire().await.map_err(acquire_error)?),
            DbPool::Postgres(p) => {
                DbConnection::Postgres(p.acquire().await.map_err(acquire_error)?)
            }
            DbPool::Sqlite(p) => DbConnection::Sqlite(p.acquire().await.map_err(acquire_error)?),
            // Engines that do not use sqlx are delegated to their engine modules by
            // run_query_cancellable before acquire, so we never get here
            DbPool::Redis(_)
            | DbPool::Elasticsearch(_)
            | DbPool::DuckDb(_)
            | DbPool::DynamoDb(_)
            | DbPool::MsSql(_) => {
                return Err(AppError::Config(
                    "This engine does not use SQL connections".into(),
                ));
            }
        })
    }

    fn engine(&self) -> Engine {
        match self {
            DbConnection::MySql(_) => Engine::MySql,
            DbConnection::Postgres(_) => Engine::Postgres,
            DbConnection::Sqlite(_) => Engine::Sqlite,
        }
    }

    /// Close the connection when it is dropped instead of returning it to the pool
    fn close_on_drop(&mut self) {
        match self {
            DbConnection::MySql(c) => c.close_on_drop(),
            DbConnection::Postgres(c) => c.close_on_drop(),
            DbConnection::Sqlite(c) => c.close_on_drop(),
        }
    }

    /// BEGIN of a manual transaction, through sqlx's TransactionManager (see begin_transaction).
    /// Returns the session's id for cancelling (PostgreSQL backend PID / MySQL CONNECTION_ID),
    /// read once here: once a statement fails, PostgreSQL refuses every statement of the
    /// transaction, `SELECT pg_backend_pid()` included, so reading it per statement (as
    /// run_query_cancellable does) would also block the `ROLLBACK TO SAVEPOINT` that recovers.
    ///
    /// MySQL also gets `autocommit = 0`: DDL, LOCK TABLES and a deadlock end a MySQL
    /// transaction by themselves, and with autocommit on the statements after them would
    /// commit one by one while Queryfolio still shows the transaction. With it off, the next
    /// statement opens a new transaction that the toolbar's Commit / Rollback ends (the
    /// connection is closed afterwards, so the setting does not outlive it)
    async fn begin_manual(&mut self, readonly: bool) -> Result<Option<i64>, AppError> {
        use sqlx_core::transaction::TransactionManager;
        let session = match self {
            DbConnection::MySql(c) => {
                let row = sqlx::query("SELECT CONNECTION_ID()").fetch_one(&mut **c).await?;
                let id = match row.try_get::<u64, _>(0) {
                    Ok(id) => id as i64,
                    Err(_) => row.try_get::<i64, _>(0)?,
                };
                (&mut **c).execute("SET autocommit = 0").await?;
                // MySQL cannot make an open transaction read-only, so a config `readonly: true`
                // connection gets read-only transactions for the whole session (including the
                // ones autocommit = 0 opens after an implicit commit). The Writable switch can
                // change while the transaction is open, so it stays a statement-level guard
                // here (CYBERNEURA-DEV-1519)
                if readonly {
                    (&mut **c).execute("SET SESSION TRANSACTION READ ONLY").await?;
                }
                <sqlx::mysql::MySqlTransactionManager as TransactionManager>::begin(&mut **c, None)
                    .await?;
                Some(id)
            }
            DbConnection::Postgres(c) => {
                <sqlx::postgres::PgTransactionManager as TransactionManager>::begin(&mut **c, None)
                    .await?;
                // After BEGIN: behind a transaction-pooling PgBouncer the server session is
                // only pinned from here on
                let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
                    .fetch_one(&mut **c)
                    .await?;
                Some(i64::from(pid))
            }
            DbConnection::Sqlite(c) => {
                <sqlx::sqlite::SqliteTransactionManager as TransactionManager>::begin(
                    &mut **c, None,
                )
                .await?;
                None
            }
        };
        Ok(session)
    }

    /// COMMIT / ROLLBACK of a manual transaction.
    ///
    /// PostgreSQL answers COMMIT of a failed transaction (a statement raised an error and it
    /// was not rolled back to a savepoint) with a ROLLBACK, and sqlx reports success. So a
    /// statement is tried first: in a failed transaction it is refused, and the commit becomes
    /// an explicit rollback reported as not committed
    async fn end_manual(&mut self, commit: bool) -> Result<(), AppError> {
        use sqlx::mysql::MySqlTransactionManager as My;
        use sqlx::postgres::PgTransactionManager as Pg;
        use sqlx::sqlite::SqliteTransactionManager as Lite;
        use sqlx_core::transaction::TransactionManager;
        if let (DbConnection::Postgres(c), true) = (&mut *self, commit) {
            if let Err(e) = (&mut **c).execute("SELECT 1").await {
                <Pg as TransactionManager>::rollback(&mut **c).await?;
                return Err(AppError::Session(format!(
                    "Not committed: the transaction had failed ({e}), so it was rolled back. \
                     Roll back to a savepoint after an error to keep the earlier changes."
                )));
            }
        }
        match (self, commit) {
            (DbConnection::MySql(c), true) => <My as TransactionManager>::commit(&mut **c).await?,
            (DbConnection::MySql(c), false) => {
                <My as TransactionManager>::rollback(&mut **c).await?
            }
            (DbConnection::Postgres(c), true) => {
                <Pg as TransactionManager>::commit(&mut **c).await?
            }
            (DbConnection::Postgres(c), false) => {
                <Pg as TransactionManager>::rollback(&mut **c).await?
            }
            (DbConnection::Sqlite(c), true) => {
                <Lite as TransactionManager>::commit(&mut **c).await?
            }
            (DbConnection::Sqlite(c), false) => {
                <Lite as TransactionManager>::rollback(&mut **c).await?
            }
        }
        Ok(())
    }
}

/// The toolbar can observe existing sessions without opening a socket or requesting credentials.
async fn probe_idle_pool<DB: sqlx::Database>(pool: &sqlx::Pool<DB>) -> ConnectionStatus {
    let Some(mut conn) = pool.try_acquire() else {
        // With no idle session to ping, a nonempty pool may be busy with other work.
        return if pool.size() > 0 && !pool.is_closed() {
            ConnectionStatus::Connected
        } else {
            ConnectionStatus::Disconnected
        };
    };
    let response = tokio::time::timeout(CONNECTION_PROBE_TIMEOUT, conn.ping()).await;
    if matches!(response, Ok(Ok(()))) {
        return ConnectionStatus::Connected;
    }
    // A failed socket does not condemn other sessions. Some may be doing work that is
    // deliberately outside QueryRuns (such as Copy / Export) and must keep their tunnel.
    let other_sessions = pool.size() > 1;
    conn.close_on_drop();
    if other_sessions || response.is_err() {
        ConnectionStatus::Unknown
    } else {
        ConnectionStatus::Disconnected
    }
}

async fn service_is_reachable(
    probe: impl std::future::Future<Output = Result<(), AppError>>,
) -> bool {
    // An unanswered probe is inconclusive. An SSH agent may still be waiting for approval.
    !matches!(
        tokio::time::timeout(CONNECTION_PROBE_TIMEOUT, probe).await,
        Ok(Err(_))
    )
}

async fn pool_is_reachable(pool: &DbPool) -> bool {
    match pool {
        DbPool::MySql(pool) => probe_idle_pool(pool).await != ConnectionStatus::Disconnected,
        DbPool::Postgres(pool) => probe_idle_pool(pool).await != ConnectionStatus::Disconnected,
        DbPool::Sqlite(pool) => !pool.is_closed(),
        DbPool::DuckDb(_) => true,
        DbPool::Redis(client) => {
            service_is_reachable(crate::engines::redis::verify_connection(client)).await
        }
        DbPool::Elasticsearch(client) => {
            service_is_reachable(crate::engines::elasticsearch::verify_connection(client)).await
        }
        DbPool::DynamoDb(client) => {
            service_is_reachable(crate::engines::dynamodb::verify_connection(client)).await
        }
        DbPool::MsSql(handle) => crate::engines::mssql::has_client(handle),
    }
}

/// An open manual transaction (CYBERNEURA-DEV-1398, DbManager::begin_transaction): the
/// connection taken out of the pool for it, and that pool (cancellation sends
/// pg_cancel_backend / KILL QUERY from another of its connections)
#[derive(Clone)]
pub struct ManualTransaction {
    pub id: u64,
    /// None once end_transaction took it (see there)
    conn: Arc<tokio::sync::Mutex<Option<DbConnection>>>,
    pool: DbPool,
    /// The session's id for cancelling, read before BEGIN (begin_manual)
    session: Option<i64>,
}

impl ManualTransaction {
    /// The pool the transaction's connection was taken from (it tells the database the
    /// session is on: DbPool::is_of_another_database)
    pub fn pool(&self) -> &DbPool {
        &self.pool
    }
}

/// Engines with manual transactions: the pooled sqlx engines. SQL Server and DuckDB already
/// run every statement on their single connection, and the others have no transactions
pub(crate) fn supports_manual_transaction(engine: Engine) -> bool {
    matches!(engine, Engine::MySql | Engine::Postgres | Engine::Sqlite)
}

/// A rejected login while acquiring becomes AppError::ConnectAuth: nothing was sent yet, so
/// PasswordRetry::BeforeStatement may retry it
fn acquire_error(error: sqlx::Error) -> AppError {
    let error = AppError::Db(error);
    if !is_auth_failure(&error) {
        return error;
    }
    match error {
        AppError::Db(error) => AppError::ConnectAuth(error),
        other => other,
    }
}

/// How cancellation is issued (per engine).
/// Postgres / MySQL stop the statement running on the server from another
/// connection in the pool (the connection itself is not closed, so the
/// execution-side connection returns to the pool healthy). SQLite has its
/// progress handler watch the cancelled flag and abort the statement with SQLITE_INTERRUPT.
pub(crate) enum CancelTarget {
    /// Issues SELECT pg_cancel_backend($pid) from another connection
    Postgres { pid: i32, pool: sqlx::PgPool },
    /// Issues KILL QUERY <connection_id> from another connection
    MySql { connection_id: u64, pool: sqlx::MySqlPool },
    /// Only sets the cancelled flag (the progress handler aborts)
    Sqlite,
    /// Aborts the execution future on the client side (for engines with no way to
    /// stop a statement on the server, e.g. Redis). Wakes the execution-side select via notify
    ClientSide { notify: Arc<tokio::sync::Notify> },
    /// Interrupts the running statement with duckdb's InterruptHandle.
    /// Execution under spawn_blocking is not stopped by dropping the future, so
    /// an engine-side interrupt is required (no-op if no statement is running)
    DuckDb { interrupt: Arc<duckdb::InterruptHandle> },
}

/// Registration info for one running query
struct RunningQuery {
    /// Generation id of the registration (to check that a stale guard does not remove a newer registration)
    id: u64,
    target: CancelTarget,
    cancelled: Arc<AtomicBool>,
}

/// Registry of running queries (per connection name).
/// Parallel execution on the same connection is suppressed on the frontend
/// (the isConnectionRunning guard in app.svelte.ts), so it is enough to keep
/// only the most recently registered execution per connection as the cancellation target.
#[derive(Default)]
pub struct CancelRegistry {
    running: std::sync::Mutex<HashMap<String, RunningQuery>>,
    next_id: AtomicU64,
}

/// What has to be done to stop a query, copied out of the registry so that its lock is not held
/// across an await
enum CancelAction {
    Postgres { pid: i32, pool: sqlx::PgPool },
    MySql { connection_id: u64, pool: sqlx::MySqlPool },
    Notify { notify: Arc<tokio::sync::Notify> },
    DuckDbInterrupt { interrupt: Arc<duckdb::InterruptHandle> },
    None,
}

impl RunningQuery {
    /// Marks the query cancelled and returns what is left to do
    fn cancel(&self) -> CancelAction {
        self.cancelled.store(true, Ordering::SeqCst);
        match &self.target {
            CancelTarget::Postgres { pid, pool } => CancelAction::Postgres {
                pid: *pid,
                pool: pool.clone(),
            },
            CancelTarget::MySql {
                connection_id,
                pool,
            } => CancelAction::MySql {
                connection_id: *connection_id,
                pool: pool.clone(),
            },
            CancelTarget::Sqlite => CancelAction::None,
            CancelTarget::ClientSide { notify } => CancelAction::Notify {
                notify: notify.clone(),
            },
            CancelTarget::DuckDb { interrupt } => CancelAction::DuckDbInterrupt {
                interrupt: interrupt.clone(),
            },
        }
    }
}

impl CancelAction {
    async fn issue(self) -> Result<(), AppError> {
        match self {
            CancelAction::Postgres { pid, pool } => {
                sqlx::query("SELECT pg_cancel_backend($1)")
                    .bind(pid)
                    .execute(&pool)
                    .await?;
            }
            CancelAction::MySql {
                connection_id,
                pool,
            } => {
                // KILL cannot use placeholders, but connection_id is a number
                // returned by the server, so embedding it directly is fine
                sqlx::query(AssertSqlSafe(format!("KILL QUERY {connection_id}")))
                    .execute(&pool)
                    .await?;
            }
            CancelAction::Notify { notify } => notify.notify_waiters(),
            CancelAction::DuckDbInterrupt { interrupt } => interrupt.interrupt(),
            CancelAction::None => {}
        }
        Ok(())
    }
}

impl CancelRegistry {
    /// Marks every query of the connection cancelled, those under a key derived from its name
    /// (`<connection>\u{1}...`: Copy / Export, the AI chat) included. The returned future stops
    /// them on the server, best effort; it borrows nothing, so it can outlive the queries
    pub(crate) fn stop_all(
        &self,
        connection: &str,
    ) -> impl std::future::Future<Output = ()> + Send + 'static {
        let derived = format!("{connection}\u{1}");
        let actions: Vec<CancelAction> = self
            .running
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| *key == connection || key.starts_with(&derived))
            .map(|(_, query)| query.cancel())
            .collect();
        async move {
            for result in futures::future::join_all(
                actions.into_iter().map(CancelAction::issue),
            )
            .await
            {
                if let Err(e) = result {
                    eprintln!("[cancel] could not stop a query while reconnecting: {e}");
                }
            }
        }
    }

    /// Registers the start of an execution. The registration is released when the returned guard is dropped.
    pub(crate) fn register(
        &self,
        connection: &str,
        target: CancelTarget,
        cancelled: Arc<AtomicBool>,
    ) -> RunningQueryGuard<'_> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.running.lock().unwrap().insert(
            connection.to_string(),
            RunningQuery {
                id,
                target,
                cancelled: cancelled.clone(),
            },
        );
        RunningQueryGuard {
            registry: self,
            connection: connection.to_string(),
            id,
            cancelled,
        }
    }

    /// Requests cancellation of the query running on a connection.
    /// Does nothing and returns false if no query is running.
    /// Even if the query had just finished, pg_cancel_backend / KILL QUERY
    /// are no-ops against an idle session, so this is safe (KILL CONNECTION,
    /// which would break the connection, is not used).
    pub async fn cancel(&self, connection: &str) -> Result<bool, AppError> {
        self.cancel_matching(connection, None).await
    }

    /// The id of the registration running on a connection, and for Postgres / MySQL the pool
    /// its cancellation opens a connection from
    pub(crate) fn registration(&self, connection: &str) -> Option<(u64, Option<DbPool>)> {
        let running = self.running.lock().unwrap();
        let query = running.get(connection)?;
        let pool = match &query.target {
            CancelTarget::Postgres { pool, .. } => Some(DbPool::Postgres(pool.clone())),
            CancelTarget::MySql { pool, .. } => Some(DbPool::MySql(pool.clone())),
            _ => None,
        };
        Some((query.id, pool))
    }

    /// cancel, but only while the registration `id` is still the one running (returns false
    /// otherwise). For retrying a cancellation, which must not hit a query started meanwhile
    pub async fn cancel_registration(&self, connection: &str, id: u64) -> Result<bool, AppError> {
        self.cancel_matching(connection, Some(id)).await
    }

    async fn cancel_matching(&self, connection: &str, id: Option<u64>) -> Result<bool, AppError> {
        let action = {
            let running = self.running.lock().unwrap();
            let Some(query) = running.get(connection) else {
                return Ok(false);
            };
            if id.is_some_and(|id| id != query.id) {
                return Ok(false);
            }
            query.cancel()
        };
        action.issue().await?;
        Ok(true)
    }

    /// (For tests) Returns whether an execution is registered for the connection
    #[cfg(test)]
    fn is_running(&self, connection: &str) -> bool {
        self.running.lock().unwrap().contains_key(connection)
    }
}

/// Every result-table `run_query` in flight, registered on entry, with a token that aborts it
/// on the client.
///
/// CancelRegistry only learns of a query once it holds a connection and knows the server-side
/// id, so a query stuck before that (a connection through a stalled tunnel never answering
/// `SELECT CONNECTION_ID()`, say) could not be cancelled while the frontend still showed it
/// running and refused new queries on the connection. Cancel falls back to this token
#[derive(Default)]
pub struct QueryRuns {
    runs: std::sync::Mutex<HashMap<String, HashMap<u64, QueryRun>>>,
    next_id: AtomicU64,
}

struct QueryRun {
    /// Claimed by an abort (only one abort tears a run's connection down)
    aborting: bool,
    /// Wakes the run (it stops waiting and returns AppError::Cancelled). Cancelled only after
    /// the disconnect, so a claimed run that finished by itself waits on it in `finish`
    token: tokio_util::sync::CancellationToken,
}

impl QueryRuns {
    pub fn start(&self, connection: &str) -> QueryRunGuard<'_> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let token = tokio_util::sync::CancellationToken::new();
        self.runs
            .lock()
            .unwrap()
            .entry(connection.to_string())
            .or_default()
            .insert(
                id,
                QueryRun {
                    aborting: false,
                    token: token.clone(),
                },
            );
        QueryRunGuard {
            runs: self,
            connection: connection.to_string(),
            id,
            token,
        }
    }

    /// Ids of the runs in flight on the connection
    pub fn active(&self, connection: &str) -> Vec<u64> {
        self.runs
            .lock()
            .unwrap()
            .get(connection)
            .map(|runs| runs.keys().copied().collect())
            .unwrap_or_default()
    }

    /// First step of an abort: claims those of `ids` still in flight and not claimed by another
    /// abort. Returns whether it claimed any; the caller must then disconnect and call `abort`,
    /// since a claimed run does not return before that
    pub fn claim_abort(&self, connection: &str, ids: &[u64]) -> bool {
        let mut runs = self.runs.lock().unwrap();
        let Some(runs) = runs.get_mut(connection) else {
            return false;
        };
        let mut claimed = false;
        for id in ids {
            if let Some(run) = runs.get_mut(id) {
                if !run.aborting {
                    run.aborting = true;
                    claimed = true;
                }
            }
        }
        claimed
    }

    /// Wakes those of `ids` still in flight, which then return AppError::Cancelled
    pub fn abort(&self, connection: &str, ids: &[u64]) {
        let runs = self.runs.lock().unwrap();
        let Some(runs) = runs.get(connection) else {
            return;
        };
        for run in ids.iter().filter_map(|id| runs.get(id)) {
            run.token.cancel();
        }
    }
}

pub struct QueryRunGuard<'a> {
    runs: &'a QueryRuns,
    connection: String,
    id: u64,
    token: tokio_util::sync::CancellationToken,
}

impl QueryRunGuard<'_> {
    /// Runs `work` unless the run is aborted (then AppError::Cancelled). Called several times
    /// per run; an abort that came before a call applies to it without starting `work`
    pub async fn run<T>(
        &self,
        work: impl std::future::Future<Output = Result<T, AppError>>,
    ) -> Result<T, AppError> {
        if self.token.is_cancelled() {
            return Err(AppError::Cancelled);
        }
        tokio::select! {
            // A result that is already there wins: a write that went through must not be
            // reported as cancelled
            biased;
            result = work => result,
            _ = self.token.cancelled() => Err(AppError::Cancelled),
        }
    }

    fn unregister(&self) {
        let mut runs = self.runs.runs.lock().unwrap();
        if let Some(connection_runs) = runs.get_mut(&self.connection) {
            connection_runs.remove(&self.id);
            if connection_runs.is_empty() {
                runs.remove(&self.connection);
            }
        }
    }
}

impl Drop for QueryRunGuard<'_> {
    fn drop(&mut self) {
        self.unregister();
    }
}

/// `work` under `run`'s abort, or as is when there is no run (a Copy / Export fetch)
pub async fn abortable<T>(
    run: Option<&QueryRunGuard<'_>>,
    work: impl std::future::Future<Output = Result<T, AppError>>,
) -> Result<T, AppError> {
    match run {
        Some(run) => run.run(work).await,
        None => work.await,
    }
}

/// Ends a run with its result, before the frontend can start the next query on the connection.
///
/// Whether an abort claimed the run is decided and the run unregistered under the lock that
/// `claim_abort` takes, so either the run is gone before an abort can claim it (the abort
/// then leaves the connection alone), or the abort claimed it and this waits for its
/// disconnect. Returning while that disconnect is still to come would let it cut the pool of
/// the next query. The disconnect is also why a failure of a claimed run reads as cancelled
pub async fn finish_run<T>(
    run: Option<QueryRunGuard<'_>>,
    result: Result<T, AppError>,
) -> Result<T, AppError> {
    let Some(run) = run else {
        return result;
    };
    let claimed = {
        let mut runs = run.runs.runs.lock().unwrap();
        let claimed = runs
            .get(&run.connection)
            .and_then(|connection_runs| connection_runs.get(&run.id))
            .is_some_and(|entry| entry.aborting);
        if !claimed {
            if let Some(connection_runs) = runs.get_mut(&run.connection) {
                connection_runs.remove(&run.id);
                if connection_runs.is_empty() {
                    runs.remove(&run.connection);
                }
            }
        }
        claimed
    };
    if !claimed {
        return result;
    }
    run.token.cancelled().await;
    match result {
        Err(_) => Err(AppError::Cancelled),
        result => result,
    }
}

/// Guard that removes the registration from the registry when the execution ends.
/// If a new execution was registered again on the same connection after
/// registration (id mismatch), it does nothing so as not to remove the new registration.
pub(crate) struct RunningQueryGuard<'a> {
    registry: &'a CancelRegistry,
    connection: String,
    id: u64,
    cancelled: Arc<AtomicBool>,
}

impl RunningQueryGuard<'_> {
    /// Returns whether cancellation was requested for this execution
    pub(crate) fn was_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }
}

impl Drop for RunningQueryGuard<'_> {
    fn drop(&mut self) {
        let mut running = self.registry.running.lock().unwrap();
        if running
            .get(&self.connection)
            .is_some_and(|q| q.id == self.id)
        {
            running.remove(&self.connection);
        }
    }
}

/// Resolves the engine string in the config into an Engine.
pub fn parse_engine(engine: &str) -> Result<Engine, AppError> {
    match engine.to_ascii_lowercase().as_str() {
        "mysql" | "mariadb" => Ok(Engine::MySql),
        "postgres" | "postgresql" => Ok(Engine::Postgres),
        "sqlite" | "sqlite3" => Ok(Engine::Sqlite),
        "redis" | "valkey" => Ok(Engine::Redis),
        "elasticsearch" | "es" | "opensearch" => Ok(Engine::Elasticsearch),
        "duckdb" => Ok(Engine::DuckDb),
        "dynamodb" => Ok(Engine::DynamoDb),
        "mssql" | "sqlserver" => Ok(Engine::MsSql),
        other => Err(AppError::Config(format!(
            "Unsupported engine: {other} \
             (supported: mysql / postgres / sqlite / duckdb / mssql / redis / \
             elasticsearch / dynamodb)"
        ))),
    }
}

/// Which authentication failures of an operation may be retried after refreshing the password
/// (DbManager::run_with_password_refresh).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordRetry {
    /// Only a failure to open the connection the operation acquires first
    /// (`AppError::ConnectAuth`, see DbConnection::acquire). For user SQL: an error code alone
    /// cannot tell a failed login from a statement raising the same SQLSTATE (a PL/pgSQL
    /// `RAISE ... USING ERRCODE = '28P01'` after side effects would run twice)
    BeforeStatement,
    /// Any authentication failure. Only for operations that are safe to run twice and run no
    /// user code: catalog reads, and pg_cancel_backend / KILL QUERY
    Idempotent,
}

fn should_refresh_password(retry: PasswordRetry, error: &AppError) -> bool {
    match retry {
        PasswordRetry::BeforeStatement => matches!(error, AppError::ConnectAuth(_)),
        PasswordRetry::Idempotent => is_auth_failure(error),
    }
}

/// What refresh_password compares to tell whether the pool was refreshed, or a refresh of it
/// failed, since an operation started
#[derive(PartialEq)]
struct RefreshState {
    options: ConnectOptionsSnapshot,
    failures: u64,
}

/// The connect options a pool uses right now. set_connect_options replaces the Arc, so a
/// different Arc means the password was replaced. Holding the Arc keeps its address from being
/// reused by the replacement, which would make the comparison lie
enum ConnectOptionsSnapshot {
    Postgres(Arc<sqlx::postgres::PgConnectOptions>),
    MySql(Arc<sqlx::mysql::MySqlConnectOptions>),
    Other,
}

impl ConnectOptionsSnapshot {
    fn of(pool: &DbPool) -> Self {
        match pool {
            DbPool::Postgres(pool) => Self::Postgres(pool.connect_options()),
            DbPool::MySql(pool) => Self::MySql(pool.connect_options()),
            _ => Self::Other,
        }
    }

    /// Identifies the options while a pool uses them (the pool holds the Arc meanwhile)
    fn key(&self) -> usize {
        match self {
            Self::Postgres(options) => Arc::as_ptr(options) as usize,
            Self::MySql(options) => Arc::as_ptr(options) as usize,
            Self::Other => 0,
        }
    }
}

impl PartialEq for ConnectOptionsSnapshot {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Postgres(a), Self::Postgres(b)) => Arc::ptr_eq(a, b),
            (Self::MySql(a), Self::MySql(b)) => Arc::ptr_eq(a, b),
            (Self::Other, Self::Other) => true,
            _ => false,
        }
    }
}

/// Replaces the password the pool uses for the connections it opens from now on
fn set_pool_password(pool: &DbPool, password: &str) {
    match pool {
        DbPool::Postgres(pool) => {
            let options = (*pool.connect_options()).clone().password(password);
            pool.set_connect_options(options);
        }
        DbPool::MySql(pool) => {
            let options = (*pool.connect_options()).clone().password(password);
            pool.set_connect_options(options);
        }
        _ => {}
    }
}

/// Error code of a DB error (for detecting authentication failures).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DbErrorCode<'a> {
    /// Postgres SQLSTATE
    Postgres(&'a str),
    /// MySQL error number (finer-grained than its SQLSTATE)
    MySql(u16),
    /// Anything else (not a DB error, or another engine)
    Other,
}

/// Whether the code means the login was rejected.
/// - Postgres: 28P01 (invalid_password; an expired IAM token is this too) /
///   28000 (invalid_authorization_specification, e.g. rejected by pg_hba)
/// - MySQL: 1045 (ER_ACCESS_DENIED_ERROR)
pub(crate) fn is_auth_failure_code(code: DbErrorCode<'_>) -> bool {
    match code {
        DbErrorCode::Postgres(sqlstate) => matches!(sqlstate, "28P01" | "28000"),
        DbErrorCode::MySql(number) => number == 1045,
        DbErrorCode::Other => false,
    }
}

fn is_auth_failure(error: &AppError) -> bool {
    matches!(error, AppError::ConnectAuth(_)) || is_auth_failure_code(db_error_code(error))
}

fn db_error_code(error: &AppError) -> DbErrorCode<'_> {
    let (AppError::Db(sqlx::Error::Database(db_error))
    | AppError::ConnectAuth(sqlx::Error::Database(db_error))) = error
    else {
        return DbErrorCode::Other;
    };
    if let Some(pg) = db_error.try_downcast_ref::<sqlx::postgres::PgDatabaseError>() {
        return DbErrorCode::Postgres(pg.code());
    }
    if let Some(mysql) = db_error.try_downcast_ref::<sqlx::mysql::MySqlDatabaseError>() {
        return DbErrorCode::MySql(mysql.number());
    }
    DbErrorCode::Other
}

/// "Test connection" in the connection editor (CYBERNEURA-DEV-1299): connects once with
/// `server` and closes again. Nothing is cached (no pool, no tunnel in `DbManager`) and nothing
/// is saved. password_command runs like a real connect; the tunnel lives only for the attempt.
pub async fn test_connection(server: &ServerConfig) -> Result<(), AppError> {
    let mut server = server.clone();
    if let Some(command) = server.password_command()? {
        let command = command.to_string();
        server.password = Some(crate::config::run_password_command(&server.name, &command).await?);
    }
    let engine = parse_engine(&server.engine)?;
    let mut tunnel = None;
    let (host, port) = match (&server.ssh_tunnel, engine) {
        (Some(_), Engine::Sqlite | Engine::DuckDb | Engine::DynamoDb) => {
            return Err(AppError::Config(format!(
                "ssh_tunnel cannot be used with {}",
                server.engine
            )));
        }
        (Some(tunnel_config), _) => {
            let target_host = server.host.clone().unwrap_or_else(|| "localhost".into());
            let target_port = server.port.unwrap_or(default_port(engine));
            let tunnel_config = tunnel_config.clone();
            let started = tokio::task::spawn_blocking(move || {
                SshTunnel::start(&tunnel_config, &target_host, target_port)
            })
            .await
            .map_err(|e| AppError::SshTunnel(format!("SSH tunnel task failed: {e}")))??;
            let local_port = started.local_port;
            tunnel = Some(started);
            ("127.0.0.1".to_string(), local_port)
        }
        (None, _) => (
            server.host.clone().unwrap_or_else(|| "localhost".into()),
            server.port.unwrap_or(default_port(engine)),
        ),
    };
    let result = tokio::time::timeout(
        std::time::Duration::from_secs(30),
        connect(&server, engine, &host, port),
    )
    .await
    .map_err(|_| AppError::Config("The connection did not answer within 30 seconds".into()))?;
    drop(result?);
    drop(tunnel);
    Ok(())
}

pub(crate) fn default_port(engine: Engine) -> u16 {
    match engine {
        Engine::MySql => 3306,
        Engine::Postgres => 5432,
        // DynamoDb endpoint resolution is done by engines::dynamodb::connect
        Engine::Sqlite | Engine::DuckDb | Engine::DynamoDb => 0,
        Engine::Redis => crate::engines::redis::DEFAULT_PORT,
        Engine::Elasticsearch => crate::engines::elasticsearch::DEFAULT_PORT,
        Engine::MsSql => crate::engines::mssql::DEFAULT_PORT,
    }
}

/// Expands and returns the ssl_root_cert path (None if unset).
/// Validity of the value (empty string, combining with a no-verification mode) is checked on the ServerConfig side;
/// here we only check that it is in a form that can be opened as a file
/// (a nonexistent path is rejected before it turns into a confusing error at connect time).
pub(crate) fn ssl_root_cert_path(server: &ServerConfig) -> Result<Option<PathBuf>, AppError> {
    let Some(raw) = server.sql_ssl_root_cert()? else {
        return Ok(None);
    };
    let path = expand_tilde(raw);
    // If a directory is passed, sqlx gives a confusing read error, so
    // also check that it is a regular file
    if !path.is_file() {
        return Err(AppError::Config(format!(
            "Server '{}': ssl_root_cert is not a file: {}",
            server.name,
            path.display()
        )));
    }
    Ok(Some(path))
}

async fn connect(
    server: &ServerConfig,
    engine: Engine,
    host: &str,
    port: u16,
) -> Result<DbPool, AppError> {
    match engine {
        Engine::MySql => {
            let ssl_mode = match server.sql_ssl_mode()? {
                SqlSslMode::Disable => MySqlSslMode::Disabled,
                SqlSslMode::Prefer => MySqlSslMode::Preferred,
                SqlSslMode::Require => MySqlSslMode::Required,
                SqlSslMode::VerifyCa => MySqlSslMode::VerifyCa,
                // MySQL's VerifyIdentity is equivalent to libpq's verify-full
                SqlSslMode::VerifyFull => MySqlSslMode::VerifyIdentity,
            };
            // sqlx 0.8 sent `SET NAMES utf8mb4 COLLATE utf8mb4_unicode_ci`; 0.9 leaves the
            // collation to the server (utf8mb4_0900_ai_ci on MySQL 8), which changes the results
            // of string comparisons in saved queries (e.g. trailing spaces: 'x' = 'x '). Keep
            // the collation the app has always used.
            let mut options = MySqlConnectOptions::new()
                .host(host)
                .port(port)
                .ssl_mode(ssl_mode)
                .collation("utf8mb4_unicode_ci");
            if let Some(path) = ssl_root_cert_path(server)? {
                options = options.ssl_ca(path);
            }
            if let Some(user) = &server.user {
                options = options.username(user);
            }
            if let Some(password) = &server.password {
                options = options.password(password);
            }
            if let Some(schema) = &server.schema {
                options = options.database(schema);
            }
            let pool = MySqlPoolOptions::new()
                .max_connections(POOL_MAX_CONNECTIONS)
                .acquire_timeout(ACQUIRE_TIMEOUT)
                .connect_with(options)
                .await?;
            Ok(DbPool::MySql(pool))
        }
        Engine::Postgres => {
            let ssl_mode = match server.sql_ssl_mode()? {
                SqlSslMode::Disable => PgSslMode::Disable,
                SqlSslMode::Prefer => PgSslMode::Prefer,
                SqlSslMode::Require => PgSslMode::Require,
                SqlSslMode::VerifyCa => PgSslMode::VerifyCa,
                SqlSslMode::VerifyFull => PgSslMode::VerifyFull,
            };
            let mut options = PgConnectOptions::new()
                .host(host)
                .port(port)
                .ssl_mode(ssl_mode);
            if let Some(path) = ssl_root_cert_path(server)? {
                options = options.ssl_root_cert(path);
            }
            if let Some(user) = &server.user {
                options = options.username(user);
            }
            if let Some(password) = &server.password {
                options = options.password(password);
            }
            if let Some(schema) = &server.schema {
                options = options.database(schema);
            }
            let pool = PgPoolOptions::new()
                .max_connections(POOL_MAX_CONNECTIONS)
                .acquire_timeout(ACQUIRE_TIMEOUT)
                .connect_with(options)
                .await?;
            Ok(DbPool::Postgres(pool))
        }
        Engine::Sqlite => {
            // sqlite treats schema (or host if absent) as the DB file path
            let path = server
                .schema
                .as_deref()
                .or(server.host.as_deref())
                .ok_or_else(|| {
                    AppError::Config(
                        "For sqlite, set schema to the database file path".into(),
                    )
                })?;
            let file_path = expand_tilde(path);
            if !file_path.exists() {
                return Err(AppError::Config(format!(
                    "SQLite database file not found: {}",
                    file_path.display()
                )));
            }
            let options = SqliteConnectOptions::new().filename(&file_path);
            let pool = SqlitePoolOptions::new()
                .max_connections(POOL_MAX_CONNECTIONS)
                .acquire_timeout(ACQUIRE_TIMEOUT)
                .connect_with(options)
                .await?;
            Ok(DbPool::Sqlite(pool))
        }
        Engine::Redis => Ok(DbPool::Redis(
            crate::engines::redis::connect(server, host, port).await?,
        )),
        Engine::Elasticsearch => Ok(DbPool::Elasticsearch(
            crate::engines::elasticsearch::connect(server, host, port).await?,
        )),
        // duckdb is file-based like sqlite, so host / port are not used
        Engine::DuckDb => Ok(DbPool::DuckDb(
            crate::engines::duckdb::connect(server).await?,
        )),
        // dynamodb resolves the region (schema) and the endpoint override (host / port)
        // in the module, so the host / port computed here are not used
        Engine::DynamoDb => Ok(DbPool::DynamoDb(
            crate::engines::dynamodb::connect(server).await?,
        )),
        // mssql is TCP, so the host / port replaced by the SSH tunnel are used as is
        Engine::MsSql => Ok(DbPool::MsSql(
            crate::engines::mssql::connect(server, host, port).await?,
        )),
    }
}

/// Runs SQL and returns the result (a non-cancellable wrapper for tests).
/// The app itself uses the cancellation-aware run_query_cancellable.
#[cfg(test)]
pub(crate) async fn run_query(
    pool: &DbPool,
    sql: &str,
    max_rows: usize,
    auto_limit: Option<u64>,
    readonly: bool,
    allow_dangerous: bool,
) -> Result<QueryResult, AppError> {
    let mut conn = DbConnection::acquire(pool).await?;
    // Tests pass a bool equivalent to config readonly.
    let guard = if readonly {
        ReadonlyGuard::Config
    } else {
        ReadonlyGuard::Off
    };
    run_query_on(&mut conn, sql, max_rows, auto_limit, guard, allow_dangerous, false).await
}

/// Runs SQL and returns the result (cancellation-aware version).
/// Acquires a dedicated connection for execution from the pool and, before
/// executing, registers the engine-specific cancellation target (backend PID
/// for Postgres, CONNECTION_ID for MySQL, a progress handler with an abort
/// flag for SQLite) in the registry. If the query ends with an error after a
/// cancellation request, AppError::Cancelled is returned. Cancellation only
/// stops the statement on the server and does not close the connection, so
/// the connection returns to the pool healthy and the next query on the same
/// connection runs normally.
// readonly / allow_dangerous are independent execution guards, so they are passed as separate arguments
#[allow(clippy::too_many_arguments)]
pub async fn run_query_cancellable(
    pool: &DbPool,
    registry: &CancelRegistry,
    connection_name: &str,
    sql: &str,
    max_rows: usize,
    auto_limit: Option<u64>,
    readonly: ReadonlyGuard,
    allow_dangerous: bool,
) -> Result<QueryResult, AppError> {
    // Non-SQL engines are delegated to their engine modules (auto_limit is
    // SQL-specific, so it is not passed)
    if let DbPool::Redis(client) = pool {
        return crate::engines::redis::run_query_cancellable(
            client,
            registry,
            connection_name,
            sql,
            max_rows,
            readonly,
            allow_dangerous,
        )
        .await;
    }
    if let DbPool::Elasticsearch(client) = pool {
        report_query_phase(QueryPhase::Running);
        return crate::engines::elasticsearch::run_query_cancellable(
            client,
            registry,
            connection_name,
            sql,
            max_rows,
            readonly,
            allow_dangerous,
        )
        .await;
    }
    // DuckDB is a SQL engine but does not support sqlx, so it is delegated to its module
    // (common SQL guards, including auto_limit, are applied on the module side)
    if let DbPool::DuckDb(handle) = pool {
        return crate::engines::duckdb::run_query_cancellable(
            handle,
            registry,
            connection_name,
            sql,
            max_rows,
            auto_limit,
            readonly,
            allow_dangerous,
        )
        .await;
    }
    // DynamoDB (PartiQL) is also delegated to its module. PartiQL has no LIMIT clause,
    // so auto_limit is not passed; the row count is bounded by the
    // ExecuteStatement limit parameter + max_rows (on the module side)
    if let DbPool::DynamoDb(client) = pool {
        report_query_phase(QueryPhase::Running);
        return crate::engines::dynamodb::run_query_cancellable(
            client,
            registry,
            connection_name,
            sql,
            max_rows,
            readonly,
            allow_dangerous,
        )
        .await;
    }
    // SQL Server is also a SQL engine but does not support sqlx, so it is delegated to its module
    // (auto LIMIT is applied on the module side as T-SQL TOP)
    if let DbPool::MsSql(handle) = pool {
        return crate::engines::mssql::run_query_cancellable(
            handle,
            registry,
            connection_name,
            sql,
            max_rows,
            auto_limit,
            readonly,
            allow_dangerous,
        )
        .await;
    }

    let mut conn = DbConnection::acquire(pool).await?;
    run_on_connection_cancellable(
        &mut conn,
        pool,
        None,
        registry,
        connection_name,
        sql,
        max_rows,
        auto_limit,
        readonly,
        allow_dangerous,
        false,
    )
    .await
}

/// run_query_cancellable on the connection of an open manual transaction (CYBERNEURA-DEV-1398).
/// Waits for a statement still running on it (the frontend runs one at a time per connection,
/// so this only queues a Copy / Export re-fetch behind the displayed run)
#[allow(clippy::too_many_arguments)]
pub async fn run_query_in_transaction(
    tx: &ManualTransaction,
    registry: &CancelRegistry,
    connection_name: &str,
    sql: &str,
    max_rows: usize,
    auto_limit: Option<u64>,
    readonly: ReadonlyGuard,
    allow_dangerous: bool,
) -> Result<QueryResult, AppError> {
    // The agent guard wraps the statement in its own read-only transaction, which cannot nest
    // in this one (lib.rs refuses the Run and Log re-fetch first; this keeps it fail-closed)
    if readonly == ReadonlyGuard::Agent {
        return Err(AppError::Session(
            "Read-only re-runs are not available during a manual transaction".into(),
        ));
    }
    let mut guard = tx.conn.lock().await;
    let Some(conn) = guard.as_mut() else {
        return Err(AppError::TransactionEnded);
    };
    let result = run_on_connection_cancellable(
        conn,
        &tx.pool,
        tx.session,
        registry,
        connection_name,
        sql,
        max_rows,
        auto_limit,
        readonly,
        allow_dangerous,
        true,
    )
    .await;
    // InnoDB rolls the whole transaction back on a deadlock (1213) and, with
    // innodb_rollback_on_timeout, on a lock wait timeout (1205): the next Commit would only
    // keep what ran after it
    let result = result.map_err(|e| match &e {
        AppError::Db(sqlx::Error::Database(db))
            if matches!(conn, DbConnection::MySql(_))
                && matches!(db.code().as_deref(), Some("40001")) =>
        {
            AppError::Session(format!(
                "{e}\nMySQL rolled back the whole manual transaction (deadlock); the changes \
                 before this statement are gone."
            ))
        }
        _ => e,
    });
    match ensure_still_in_transaction(conn).await {
        Ok(None) => result,
        Ok(Some(note)) => match result {
            Err(e) => Err(AppError::Session(format!("{e}\n{note}"))),
            // The statement's result stands, but the user must learn that what came before
            // it is gone (or committed): report it as the error of this run
            Ok(_) => Err(AppError::Session(note)),
        },
        // The session cannot even answer: close it (end_transaction / the next run find it
        // gone) rather than risk a statement running outside the transaction
        Err(e) => {
            *guard = None;
            Err(AppError::Session(format!(
                "{}\nThe manual transaction's connection did not answer ({e}) and was closed; \
                 the server rolls back what was not committed.",
                match result {
                    Err(e) => e.to_string(),
                    Ok(_) => "The statement ran.".to_string(),
                }
            )))
        }
    }
}

/// After a statement of a manual transaction: confirms on the database that the session is
/// still inside a transaction, and if a statement ended it (MySQL: `SET autocommit = 1` in any
/// spelling; PostgreSQL: `PREPARE TRANSACTION`, `COMMIT` inside a function call; SQLite:
/// `INSERT OR ROLLBACK`, `RAISE(ROLLBACK)`), opens a new one at once so that nothing after it
/// commits on its own, and returns what to tell the user. The keyword checks in lib.rs only
/// stop the plain spellings; this is the part that does not depend on parsing SQL.
/// Ok(None) = still in the transaction
async fn ensure_still_in_transaction(conn: &mut DbConnection) -> Result<Option<String>, AppError> {
    use sqlx_core::transaction::TransactionManager;
    const ENDED: &str = "That ended the manual transaction (uncommitted changes before it may be \
                         committed or rolled back, depending on the statement); a new \
                         transaction was started.";
    match conn {
        DbConnection::Sqlite(c) => {
            // Inside a transaction BEGIN fails; outside it succeeds and opens a new one
            if (&mut **c).execute("BEGIN").await.is_ok() {
                return Ok(Some(
                    "SQLite rolled back the manual transaction (a conflict clause or \
                     RAISE(ROLLBACK)); a new transaction was started."
                        .into(),
                ));
            }
            Ok(None)
        }
        DbConnection::Postgres(c) => {
            // SAVEPOINT is refused outside a transaction block (25P01) and in a failed one
            // (25P02, which is still a transaction: the user rolls back to a savepoint)
            match (&mut **c).execute("SAVEPOINT queryfolio_probe").await {
                Ok(_) => {
                    (&mut **c).execute("RELEASE SAVEPOINT queryfolio_probe").await?;
                    Ok(None)
                }
                Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("25P01") => {
                    // sqlx still counts depth 1, so a raw BEGIN keeps its bookkeeping right
                    (&mut **c).execute("BEGIN").await?;
                    Ok(Some(ENDED.into()))
                }
                Err(sqlx::Error::Database(e)) if e.code().as_deref() == Some("25P02") => Ok(None),
                Err(e) => Err(e.into()),
            }
        }
        DbConnection::MySql(c) => {
            // With autocommit = 0 a transaction is always open; a statement that turned it on
            // committed, and every statement after it would commit on its own
            let autocommit: i64 = sqlx::query_scalar("SELECT @@autocommit")
                .fetch_one(&mut **c)
                .await?;
            if autocommit != 0 {
                (&mut **c).execute("SET autocommit = 0").await?;
                if <sqlx::mysql::MySqlTransactionManager as TransactionManager>::get_transaction_depth(&**c)
                    == 0
                {
                    <sqlx::mysql::MySqlTransactionManager as TransactionManager>::begin(&mut **c, None)
                        .await?;
                }
                return Ok(Some(
                    "autocommit was turned on, which committed the manual transaction; it is \
                     off again and a new transaction was started."
                        .into(),
                ));
            }
            Ok(None)
        }
    }
}

/// The sqlx part of run_query_cancellable, on an acquired connection: registers the
/// cancellation target, runs, and cleans up the SQLite progress handler
#[allow(clippy::too_many_arguments)]
async fn run_on_connection_cancellable(
    conn: &mut DbConnection,
    pool: &DbPool,
    // The session's cancel id when already known (a manual transaction's, see begin_manual)
    known_session: Option<i64>,
    registry: &CancelRegistry,
    connection_name: &str,
    sql: &str,
    max_rows: usize,
    auto_limit: Option<u64>,
    readonly: ReadonlyGuard,
    allow_dangerous: bool,
    in_manual_transaction: bool,
) -> Result<QueryResult, AppError> {
    let cancelled = Arc::new(AtomicBool::new(false));

    // Note the cancellation target before execution
    let target = match (&mut *conn, pool) {
        (DbConnection::Postgres(c), DbPool::Postgres(p)) => {
            let pid: i32 = match known_session.and_then(|id| i32::try_from(id).ok()) {
                Some(pid) => pid,
                None => {
                    sqlx::query_scalar("SELECT pg_backend_pid()")
                        .fetch_one(&mut **c)
                        .await?
                }
            };
            CancelTarget::Postgres {
                pid,
                pool: p.clone(),
            }
        }
        (DbConnection::MySql(c), DbPool::MySql(p)) => {
            // CONNECTION_ID() is BIGINT UNSIGNED, but fall back to decoding
            // as i64 as well to allow for implementation differences
            let connection_id: u64 = match known_session {
                Some(id) => id as u64,
                None => {
                    let row = sqlx::query("SELECT CONNECTION_ID()")
                        .fetch_one(&mut **c)
                        .await?;
                    match row.try_get::<u64, _>(0) {
                        Ok(id) => id,
                        Err(_) => row.try_get::<i64, _>(0)? as u64,
                    }
                }
            };
            CancelTarget::MySql {
                connection_id,
                pool: p.clone(),
            }
        }
        (DbConnection::Sqlite(c), _) => {
            // Once the flag is set, the progress handler returns false and
            // the running statement is aborted with SQLITE_INTERRUPT
            let flag = cancelled.clone();
            c.lock_handle().await?.set_progress_handler(
                SQLITE_PROGRESS_HANDLER_OPS,
                move || !flag.load(Ordering::SeqCst),
            );
            CancelTarget::Sqlite
        }
        // acquire only returns connections of the same engine as the pool
        _ => unreachable!("connection engine mismatch"),
    };

    let guard = registry.register(connection_name, target, cancelled);
    report_query_phase(QueryPhase::Running);
    let result = run_query_on(
        conn,
        sql,
        max_rows,
        auto_limit,
        readonly,
        allow_dangerous,
        in_manual_transaction,
    )
    .await;
    let was_cancelled = guard.was_cancelled();
    drop(guard);

    // SQLite: always remove the progress handler before returning the connection to the pool.
    // If it is left behind, a handler with its flag set remains and the next
    // query on this connection is aborted immediately.
    // (lock_handle fails only when the worker thread is dead, in which case
    //  the connection itself is unusable and is discarded on the pool side)
    if let DbConnection::Sqlite(c) = &mut *conn {
        if let Ok(mut handle) = c.lock_handle().await {
            handle.remove_progress_handler();
        }
    }

    // An error after a cancellation request is returned as "cancelled"
    // (if the query had already completed before the cancel took effect, the success result is returned)
    if was_cancelled && result.is_err() {
        return Err(AppError::Cancelled);
    }
    result
}

/// Error returned when blocking on the read-only guard (message depends on its origin).
/// Shared by run_query_on and run_statements.
pub(crate) fn readonly_block_error(readonly: ReadonlyGuard) -> AppError {
    let message = match readonly {
        ReadonlyGuard::Config => {
            "This connection is read-only (readonly: true in config). \
             Statement was not executed."
        }
        ReadonlyGuard::Switch => {
            "Read-only mode is on. Turn on the Writable switch in the \
             toolbar to run write statements. Statement was not executed."
        }
        ReadonlyGuard::Agent => {
            "The AI assistant can only run read-only statements. \
             Statement was not executed."
        }
        // Off does not block, so this error is never created
        ReadonlyGuard::Off => unreachable!(),
    };
    AppError::Readonly(message.into())
}

/// Error returned when blocking on a dangerous statement (UPDATE/DELETE without WHERE, etc.).
pub(crate) fn dangerous_block_error(reason: &str) -> AppError {
    AppError::Dangerous(format!(
        "{reason} Set \"allow_dangerous_statements: true\" for this connection \
         in config to run it. Statement was not executed."
    ))
}

/// Comment line above a statement that lets that one statement past the dangerous-statement guard
/// (`-- @allow_dangerous_statements`; SQL engines only). The editor sends the line together with
/// the statement (`src/lib/dangerousMarker.ts`), and the frontend asks before running it
/// ([`dangerous_statement_reason`]).
const ALLOW_DANGEROUS_MARKER: &str = "@allow_dangerous_statements";

/// Whether ALLOW_DANGEROUS_MARKER is among the line comments directly above the statement (a blank
/// line ends the sequence, as in dangerousMarker.ts). The text can hold more than those lines: in
/// MySQL a bare `--` line makes lang-sql fold every comment and blank line after it into the
/// statement, and a marker further up in there belongs to something else.
/// The space after `--` is required: MySQL does not read `--@...` as a comment.
pub(crate) fn has_allow_dangerous_marker(sql: &str) -> bool {
    let mut marked = false;
    for line in sql.lines().map(str::trim) {
        if line.is_empty() {
            marked = false;
        } else if let Some(comment) = line.strip_prefix("--") {
            marked |= comment.starts_with([' ', '\t']) && comment.trim() == ALLOW_DANGEROUS_MARKER;
        } else {
            // Another kind of comment ends the sequence too: a blank line may follow it
            return marked && !line.starts_with('#') && !line.starts_with("/*");
        }
    }
    false
}

/// The dangerous-statement guard of the SQL engines. The marker lifts only this check: the
/// read-only and multi-statement guards come before it and do not look at the marker.
pub(crate) fn guard_dangerous_sql(
    sql: &str,
    engine: Engine,
    allow_dangerous: bool,
) -> Result<(), AppError> {
    if allow_dangerous || has_allow_dangerous_marker(sql) {
        return Ok(());
    }
    match dangerous_reason(sql, engine) {
        Some(reason) => Err(AppError::Dangerous(format!(
            "{reason} To run it, write \"-- {ALLOW_DANGEROUS_MARKER}\" on the line above the \
             statement (you will be asked to confirm), or set \"allow_dangerous_statements: \
             true\" for this connection in config. Statement was not executed."
        ))),
        None => Ok(()),
    }
}

/// Runs one statement on an acquired connection and returns the affected row count (does not read the result set).
async fn execute_statement(conn: &mut DbConnection, sql: &str) -> Result<u64, AppError> {
    Ok(match conn {
        DbConnection::MySql(c) => (&mut **c)
            .execute(AssertSqlSafe(sql))
            .await?
            .rows_affected(),
        DbConnection::Postgres(c) => (&mut **c)
            .execute(AssertSqlSafe(sql))
            .await?
            .rows_affected(),
        DbConnection::Sqlite(c) => (&mut **c)
            .execute(AssertSqlSafe(sql))
            .await?
            .rows_affected(),
    })
}

/// Applies the pending changes of the result grid (cell edits = UPDATE, rows marked for
/// deletion = DELETE, duplicated rows = INSERT) in one transaction.
/// COMMIT if all statements succeed; if one fails, ROLLBACK and return the first error
/// (all-or-nothing; MySQL tables without transactions, such as MyISAM, keep what ran).
/// So that this path does not become a back door for general execution, every entry must
/// be a single UPDATE / DELETE / INSERT, the readonly / dangerous-statement guards apply
/// just as in run_query, and an UPDATE or DELETE that touches more than one row fails the group.
/// Returns the total affected row count.
pub async fn run_statements(
    pool: &DbPool,
    statements: &[String],
    readonly: ReadonlyGuard,
    allow_dangerous: bool,
) -> Result<u64, AppError> {
    if statements.is_empty() {
        return Err(AppError::Config("There are no changes to apply".into()));
    }
    // DuckDb / MsSql have no path for applying cell edits (sqlx transaction execution),
    // so reject them, consistent with capabilities.supports_editable_cells = false
    if matches!(
        pool,
        DbPool::Redis(_)
            | DbPool::Elasticsearch(_)
            | DbPool::DuckDb(_)
            | DbPool::DynamoDb(_)
            | DbPool::MsSql(_)
    ) {
        return Err(AppError::Config(
            "Cell editing is not supported for this engine".into(),
        ));
    }
    let mut conn = DbConnection::acquire(pool).await?;
    let engine = conn.engine();

    // Validate all statements before writing anything (to avoid only some being applied).
    for sql in statements {
        let sql = sql.trim();
        // The grid's pending changes are UPDATE (cell edits), DELETE (rows marked for deletion)
        // and INSERT (duplicated rows). Other statements are rejected on this path.
        if !matches!(leading_keyword(sql).as_str(), "update" | "delete" | "insert") {
            return Err(AppError::Config(
                "Only UPDATE, DELETE and INSERT statements can be applied from the results grid."
                    .into(),
            ));
        }
        // One statement per entry, whatever the guards: `UPDATE ... WHERE ...; DROP TABLE t;`
        // starts with update and has a where, so it would pass both guards, and the
        // statement-type check and the DELETE row count only see the first statement
        if contains_multiple_statements(sql, engine) {
            return Err(if readonly != ReadonlyGuard::Off || !allow_dangerous {
                multi_statement_block_error()
            } else {
                AppError::Config(
                    "Each change applied from the results grid must be a single statement."
                        .into(),
                )
            });
        }
        if readonly != ReadonlyGuard::Off && !is_readonly_allowed(sql, engine) {
            return Err(readonly_block_error(readonly));
        }
        if !allow_dangerous {
            if let Some(reason) = dangerous_reason(sql, engine) {
                return Err(dangerous_block_error(reason));
            }
        }
    }

    // Reset in case we pulled a connection on which PRAGMA query_only, set by the
    // agent path, remains (same reason as run_query_on. The setting is finalized
    // by "the calling code making it explicit every time")
    if let DbConnection::Sqlite(c) = &mut conn {
        set_sqlite_query_only(c, false).await?;
    }

    // Apply all statements in one transaction. DDL is not included (DML only), so
    // no implicit commit happens. Make sure it reaches COMMIT/ROLLBACK
    // before returning the connection to the pool.
    execute_statement(&mut conn, "BEGIN").await?;
    let mut total: u64 = 0;
    for sql in statements {
        let sql = sql.trim();
        let result = execute_statement(&mut conn, sql).await.and_then(|affected| {
            // A cell edit (UPDATE) and a row deletion (DELETE) from the grid each name one row
            // by its primary key. Touching more than one row means the WHERE did not identify a
            // single row, so nothing is applied: a hand-edited statement, a key the grid
            // misread, a SQLite non-INTEGER primary key holding NULL in several rows, or a
            // PostgreSQL inheritance child holding the same key as its parent (the parent's
            // key constraint does not cover children). `UPDATE ONLY` is not used for the last
            // case: on a partitioned table it matches no row at all. On MySQL, sqlx sets
            // CLIENT_FOUND_ROWS, so an UPDATE reports the rows matched (without it, the rows
            // changed, which never exceed them); either way > 1 is the right test
            match leading_keyword(sql).as_str() {
                "update" if affected > 1 => Err(AppError::Config(format!(
                    "A cell edit would update {affected} rows, not one. Nothing was applied."
                ))),
                "delete" if affected > 1 => Err(AppError::Config(format!(
                    "A row deletion would remove {affected} rows, not one. Nothing was applied."
                ))),
                _ => Ok(affected),
            }
        });
        match result {
            Ok(affected) => total += affected,
            Err(e) => {
                // Swallow a failure of the rollback itself and return the original error
                let _ = execute_statement(&mut conn, "ROLLBACK").await;
                return Err(e);
            }
        }
    }
    // Even if COMMIT fails (deferred constraint violation / SQLite busy, etc.), try ROLLBACK so
    // the connection is not returned to the pool in a transaction state.
    if let Err(e) = execute_statement(&mut conn, "COMMIT").await {
        let _ = execute_statement(&mut conn, "ROLLBACK").await;
        return Err(e);
    }
    Ok(total)
}

/// Origin of the read-only guard. Used to vary the block message
/// by origin (config readonly, or the toolbar's Writable switch).
/// Agent is both an origin and a strength level (it comes with DB-level enforcement).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum ReadonlyGuard {
    /// Writes allowed (no readonly guard)
    Off,
    /// Read-only via config `readonly: true` (cannot be lifted with the switch)
    Config,
    /// Read-only because the toolbar's Writable switch is OFF
    Switch,
    /// Execution by the AI chat agent. In addition to the statement-level check,
    /// read-only is also enforced at the DB level (run_query_readonly).
    /// This is because statement-level checks alone cannot stop calls to
    /// functions with side effects such as `SELECT nextval(...)`.
    Agent,
}

/// SQL that starts a DB-level read-only session (per engine).
/// Starts a read-only transaction and always ROLLBACKs after execution.
/// SQLite has no transaction attribute, so it uses PRAGMA query_only
/// (set_sqlite_query_only).
fn readonly_begin_sql(engine: Engine) -> Option<&'static str> {
    match engine {
        Engine::Postgres => Some("BEGIN READ ONLY"),
        Engine::MySql => Some("START TRANSACTION READ ONLY"),
        _ => None,
    }
}

/// Sets SQLite's DB-level read-only mode.
/// Instead of undoing it (back to 0), we make 0/1 explicit on every execution:
/// if the query future is dropped midway (chat abort), cleanup does not run
/// and a connection with query_only = 1 left over could return to the pool,
/// so the state is fixed on every execution rather than relying on cleanup.
async fn set_sqlite_query_only(
    conn: &mut sqlx::SqliteConnection,
    enabled: bool,
) -> Result<(), AppError> {
    let sql = if enabled {
        "PRAGMA query_only = 1"
    } else {
        "PRAGMA query_only = 0"
    };
    conn.execute(sql).await?;
    Ok(())
}

/// Body of run_query. Runs on an acquired connection.
#[allow(clippy::too_many_arguments)]
async fn run_query_on(
    conn: &mut DbConnection,
    sql: &str,
    max_rows: usize,
    auto_limit: Option<u64>,
    readonly: ReadonlyGuard,
    allow_dangerous: bool,
    // `conn` holds an open manual transaction (no read-only transaction can be nested)
    in_manual_transaction: bool,
) -> Result<QueryResult, AppError> {
    let engine = conn.engine();
    // psql-style meta commands (\l, \dt, etc.) are converted into catalog query SQL and executed.
    // \c / USE (schema switching) does not become SQL, so lib.rs's run_query
    // handles it before getting here. The agent path (ReadonlyGuard::Agent) does not go
    // through run_query, so the switch is rejected here (operations that
    // change connection state are not allowed for the agent)
    let translated = match crate::meta_commands::translate(engine, sql)? {
        Some(crate::meta_commands::MetaCommand::Sql(sql)) => Some(sql),
        Some(crate::meta_commands::MetaCommand::Connect(_)) => {
            return Err(AppError::Config(
                "Switching the active database (\\c / USE) is not available here".into(),
            ));
        }
        None => None,
    };
    let sql = translated.as_deref().unwrap_or(sql);

    if leading_keyword(sql).is_empty() {
        return Err(AppError::Config("The SQL statement is empty".into()));
    }

    // On a readonly connection, only read statements are allowed.
    // Meta commands are only converted into read-only catalog queries,
    // so the converted SQL always passes this check.
    // The agent path imposes a narrower whitelist than the normal readonly guard
    // (dropping multi-statements / CALL / PRAGMA / EXPLAIN ANALYZE). lib.rs applies the
    // same check before acquiring the pool, but imposing it here too lets
    // ReadonlyGuard::Agent alone establish the agent's execution policy
    // (without depending on the caller's implementation)
    if readonly == ReadonlyGuard::Agent {
        if let Some(reason) = agent_rejection_reason(sql, engine) {
            return Err(AppError::Readonly(reason));
        }
    }
    // Multiple statements (`;`-separated) slip past guards that only look at the first statement.
    // `SELECT 1; DELETE FROM t;` starts with select, so it passes is_readonly_allowed, and
    // `UPDATE t SET x=1 WHERE id=1; DROP TABLE t;` has a where, so it passes
    // dangerous_reason. Meanwhile the execution-path drivers run multiple statements
    // as is (SQLite even on the fetch path; Postgres / MySQL via the argument-less
    // execute path = the simple query protocol).
    // So on connections where a guard is enabled, multiple statements themselves are rejected. On connections with
    // both guards off, multiple statements are allowed as before, so pasting and running scripts is not broken.
    if (readonly != ReadonlyGuard::Off || !allow_dangerous)
        && contains_multiple_statements(sql, engine)
    {
        return Err(multi_statement_block_error());
    }

    if readonly != ReadonlyGuard::Off && !is_readonly_allowed(sql, engine) {
        return Err(readonly_block_error(readonly));
    }

    // Dangerous statements (UPDATE / DELETE without WHERE, DROP / TRUNCATE) are allowed
    // to run only on connections with allow_dangerous_statements enabled, or with the marker.
    // An accident-prevention guard against whole-table destruction or table loss from mistakes.
    guard_dangerous_sql(sql, engine, allow_dangerous)?;

    // Add a default LIMIT to a SELECT without a LIMIT
    // (not applied to SQL converted from meta commands)
    let mut applied_limit = None;
    let limited_sql;
    let sql = match auto_limit {
        Some(limit)
            if limit > 0
                && translated.is_none()
                && should_auto_limit(sql, engine) =>
        {
            // Add it right after the body, excluding trailing comments and semicolons
            // (appending after a comment would let the comment swallow the LIMIT)
            let body = &sql[..scan_sql(sql, engine).body_end];
            limited_sql = format!("{body} LIMIT {limit}");
            applied_limit = Some(limit);
            limited_sql.as_str()
        }
        _ => sql,
    };
    let started = Instant::now();

    // SQLite's DB-level read-only is PRAGMA query_only (a session setting),
    // so make it explicit on every execution even outside the agent path
    // (cleans up connections returned to the pool without the abort-time reset having run)
    if let DbConnection::Sqlite(c) = &mut *conn {
        set_sqlite_query_only(c, readonly != ReadonlyGuard::Off).await?;
    }

    // Every read-only guard (the agent, config `readonly: true`, the Writable switch) runs
    // inside a read-only transaction (CYBERNEURA-DEV-1519). Statement-level guards
    // (is_readonly_allowed / agent_rejection_reason) cannot detect calls to functions with side
    // effects such as `SELECT nextval(...)`, so the final rejection is left to the DB itself.
    // Inside a manual transaction a second transaction cannot be opened: PostgreSQL runs the
    // statement in a savepoint made read-only (run_query_readonly_savepoint), SQLite already has
    // query_only, and MySQL cannot change the access mode of an open transaction, so there only
    // the statement-level guard applies (a config `readonly: true` connection opens its manual
    // transactions read-only instead, begin_manual). The agent never runs in a manual
    // transaction (run_query_in_transaction refuses it)
    if readonly != ReadonlyGuard::Off {
        if !in_manual_transaction {
            return run_query_readonly(conn, sql, max_rows, applied_limit, started).await;
        }
        if let DbConnection::Postgres(c) = &mut *conn {
            return run_query_readonly_savepoint(c, sql, max_rows, applied_limit, started).await;
        }
    }

    let exec = match &mut *conn {
        DbConnection::MySql(c) => DbExec::MySql(c),
        DbConnection::Postgres(c) => DbExec::Postgres(c),
        DbConnection::Sqlite(c) => DbExec::Sqlite(c),
    };
    run_query_with(exec, sql, max_rows, applied_limit, started).await
}

/// Connection reference used for execution. Inserted so that the execution part is shared between a pool connection
/// and a read-only transaction (agent path).
enum DbExec<'a> {
    MySql(&'a mut sqlx::MySqlConnection),
    Postgres(&'a mut sqlx::PgConnection),
    Sqlite(&'a mut sqlx::SqliteConnection),
}

/// Runs a query with DB-level read-only (agent path).
/// Postgres / MySQL wrap it in a read-only transaction and ROLLBACK
/// regardless of the result (it only reads, so there is no need to COMMIT).
/// For SQLite, PRAGMA query_only has already been set by the caller.
async fn run_query_readonly(
    conn: &mut DbConnection,
    sql: &str,
    max_rows: usize,
    applied_limit: Option<u64>,
    started: Instant,
) -> Result<QueryResult, AppError> {
    // Engines that cannot be wrapped in a transaction (SQLite) have already had PRAGMA applied, so run as is
    let begin = match readonly_begin_sql(conn.engine()) {
        Some(begin) => begin,
        None => {
            let exec = match conn {
                DbConnection::Sqlite(c) => DbExec::Sqlite(c),
                // readonly_begin_sql returns None only for SQLite
                _ => unreachable!("engine without a read-only transaction"),
            };
            return run_query_with(exec, sql, max_rows, applied_limit, started).await;
        }
    };

    // sqlx's Transaction also queues a ROLLBACK on drop (even if this function's
    // future is dropped by an abort, the connection is not returned to the
    // pool with the transaction left open)
    match conn {
        DbConnection::Postgres(c) => {
            let mut tx = c.begin_with(begin).await?;
            let result =
                run_query_with(DbExec::Postgres(&mut tx), sql, max_rows, applied_limit, started)
                    .await;
            // Swallow a failure of the ROLLBACK itself (returning the result takes priority;
            // a failed connection fails ping and is discarded from the pool)
            let _ = tx.rollback().await;
            result
        }
        DbConnection::MySql(c) => {
            let mut tx = c.begin_with(begin).await?;
            let result =
                run_query_with(DbExec::MySql(&mut tx), sql, max_rows, applied_limit, started).await;
            let _ = tx.rollback().await;
            result
        }
        DbConnection::Sqlite(_) => unreachable!("sqlite has no read-only transaction"),
    }
}

/// Runs a guarded statement inside an open PostgreSQL manual transaction (CYBERNEURA-DEV-1519).
/// sqlx turns the nested begin into `SAVEPOINT`; `SET LOCAL transaction_read_only = on` makes the
/// rest of that savepoint read-only (switching to read-only is allowed at any point of a
/// transaction), and `ROLLBACK TO SAVEPOINT` afterwards restores the access mode, so the user's
/// transaction can still write once Writable is turned on again. The statement only reads, so
/// rolling it back loses nothing; a failed statement no longer aborts the user's transaction
async fn run_query_readonly_savepoint(
    c: &mut sqlx::PgConnection,
    sql: &str,
    max_rows: usize,
    applied_limit: Option<u64>,
    started: Instant,
) -> Result<QueryResult, AppError> {
    use sqlx_core::transaction::TransactionManager;
    // sqlx names the savepoint after the depth it starts at (`_sqlx_savepoint_<depth>`)
    let depth = <sqlx::postgres::PgTransactionManager as TransactionManager>::get_transaction_depth(c);
    let mut savepoint = c.begin().await?;
    // On failure the dropped Transaction queues the ROLLBACK TO SAVEPOINT
    (&mut *savepoint)
        .execute("SET LOCAL transaction_read_only = on")
        .await?;
    let result = run_query_with(
        DbExec::Postgres(&mut savepoint),
        sql,
        max_rows,
        applied_limit,
        started,
    )
    .await;
    // Unlike run_query_readonly, a failed rollback is reported: the user's transaction goes on
    // and must not be left read-only (or in an unknown state) without the user knowing
    let rolled_back = savepoint.rollback().await;
    // sqlx's rollback only sends ROLLBACK TO SAVEPOINT, which keeps the savepoint open on the
    // server; without a RELEASE every guarded statement would nest one more subtransaction
    // until the user's transaction ends. sqlx's depth is already back to `depth`, so releasing
    // it by name keeps the bookkeeping in step. (A dropped future only queues the rollback and
    // leaves that one savepoint behind; the setting it carried is undone either way.)
    let released = match rolled_back {
        Ok(()) => c
            .execute(AssertSqlSafe(format!("RELEASE SAVEPOINT _sqlx_savepoint_{depth}")))
            .await
            .map(|_| ())
            .map_err(AppError::from),
        Err(e) => Err(AppError::from(e)),
    };
    let result = result?;
    released?;
    Ok(result)
}

/// Runs one statement on an acquired target (connection or transaction).
/// Result of a statement that returned no rows: only the affected row count.
fn affected_rows_result(affected: u64, started: Instant) -> QueryResult {
    QueryResult {
        binary_columns: Vec::new(),
        key_unsafe_columns: Vec::new(),
        columns: vec![],
        rows: vec![],
        row_count: 0,
        affected_rows: Some(affected),
        truncated: false,
        elapsed_ms: started.elapsed().as_millis() as u64,
        applied_limit: None,
        switched_schema: None,
    }
}

async fn run_query_with(
    mut exec: DbExec<'_>,
    sql: &str,
    max_rows: usize,
    applied_limit: Option<u64>,
    started: Instant,
) -> Result<QueryResult, AppError> {
    // Statements whose leading keyword is not a read keyword (ALTER / CREATE / SET / CHECK TABLE
    // ...) are sent as raw SQL (MySQL text protocol / PostgreSQL simple query), since not
    // every statement can be prepared. They used to go through `execute()`, which keeps only
    // the affected row count and throws away any result set, so statements that return one
    // (MySQL `ALTER USER ... IDENTIFIED BY RANDOM PASSWORD` shows the generated password only
    // once, `CHECK TABLE`, `OPTIMIZE TABLE`, ...) showed nothing (CYBERNEURA-DEV-1537).
    // `fetch_many` is what `execute()` is built on, so the statement runs exactly as before;
    // the rows are just no longer dropped. Read statements keep the prepared path.
    let fetch = is_fetch_statement(sql) || contains_returning(sql);

    // PostgreSQL keeps `execute()`: rows of a simple query carry unresolved type OIDs for
    // non-built-in types (enum / domain / extension types), and `PgTypeInfo::kind()` panics
    // on those in pg_value_to_json / pg_column_is_key_unsafe; a BINARY cursor's FETCH would
    // also be decoded as text. PostgreSQL statements that return rows (`... RETURNING`) are
    // already on the fetch path.
    if !fetch {
        if let DbExec::Postgres(c) = &mut exec {
            let affected = (&mut **c)
                .execute(AssertSqlSafe(sql))
                .await?
                .rows_affected();
            return Ok(affected_rows_result(affected, started));
        }
    }

    // Collects rows from a `fetch_many` stream and sums the affected row counts.
    // The read path stops at max_rows (no need to read the rest of a large SELECT); the
    // execute path drains the stream so the statement completes and the count is whole.
    macro_rules! fetch_rows {
        ($pool:expr, $to_json:ident, $is_blob:expr, $is_key_unsafe:expr) => {{
            let mut stream = if fetch {
                $pool.fetch_many(sqlx::query(AssertSqlSafe(sql)))
            } else {
                $pool.fetch_many(AssertSqlSafe(sql))
            };
            let mut columns: Vec<String> = vec![];
            let mut rows: Vec<Vec<serde_json::Value>> = vec![];
            let mut truncated = false;
            let mut affected: u64 = 0;
            // Execute path only: a script (both guards off) can return several result sets
            // with different columns. Only the first one that has rows is shown (an empty
            // result set carries no columns here, so it cannot be told from a write); rows of
            // later ones would not line up with its columns. The affected row counts of the
            // script are not shown once rows are (QueryResult shows one or the other)
            let mut first_result_done = false;
            let mut binary_columns: Vec<usize> = vec![];
            let mut key_unsafe_columns: Vec<usize> = vec![];
            while let Some(step) = stream.try_next().await? {
                let row = match step {
                    sqlx::Either::Left(done) => {
                        affected += done.rows_affected();
                        if !columns.is_empty() {
                            first_result_done = true;
                        }
                        continue;
                    }
                    sqlx::Either::Right(_) if !fetch && first_result_done => continue,
                    sqlx::Either::Right(row) => row,
                };
                if columns.is_empty() {
                    columns = row
                        .columns()
                        .iter()
                        .map(|c| c.name().to_string())
                        .collect();
                }
                if rows.len() >= max_rows {
                    truncated = true;
                    if fetch {
                        break;
                    }
                    continue;
                }
                let values = (0..row.columns().len())
                    .map(|i| {
                        if !binary_columns.contains(&i) && ($is_blob)(&row, i) {
                            binary_columns.push(i);
                        }
                        if !key_unsafe_columns.contains(&i) && ($is_key_unsafe)(&row, i) {
                            key_unsafe_columns.push(i);
                        }
                        $to_json(&row, i)
                    })
                    .collect();
                rows.push(values);
            }
            binary_columns.sort_unstable();
            // Every binary column is key-unsafe as well
            for &i in &binary_columns {
                if !key_unsafe_columns.contains(&i) {
                    key_unsafe_columns.push(i);
                }
            }
            key_unsafe_columns.sort_unstable();
            (
                columns,
                rows,
                truncated,
                binary_columns,
                key_unsafe_columns,
                affected,
            )
        }};
    }

    let (mut columns, rows, truncated, binary_columns, key_unsafe_columns, affected) =
        match &mut exec {
            DbExec::MySql(c) => fetch_rows!(
                &mut **c,
                mysql_value_to_json,
                mysql_column_is_binary,
                mysql_column_is_key_unsafe
            ),
            DbExec::Postgres(c) => fetch_rows!(
                &mut **c,
                pg_value_to_json,
                pg_column_is_binary,
                pg_column_is_key_unsafe
            ),
            DbExec::Sqlite(c) => fetch_rows!(
                &mut **c,
                sqlite_value_to_json,
                sqlite_value_is_blob,
                sqlite_value_is_key_unsafe
            ),
        };

    // So that column headers can be shown even for 0-row results, supplement column info by
    // preparing the statement (sqlx 0.9 hides `describe` behind its macros-only `offline`
    // feature; a prepared statement carries the same column names).
    // MySQL / SQLite: sqlx caches prepared statements with their column metadata per
    // connection, and after DDL on the same connection (e.g. a renamed column) the cached entry
    // would still report the old names. The old `describe` always prepared a fresh statement,
    // so drop the connection's statement cache first. PostgreSQL's `describe` already went
    // through the cache, so it is unchanged.
    // A statement that returned no rows on the execute path is reported as the affected
    // row count, as before (it must not be prepared here: preparing DDL is pointless and
    // some statements cannot be prepared at all)
    if !fetch && columns.is_empty() {
        return Ok(affected_rows_result(affected, started));
    }

    // It can fail for statements that cannot be prepared, such as SHOW, so the error is ignored.
    if fetch && columns.is_empty() {
        let prepared: Result<Vec<String>, sqlx::Error> = match &mut exec {
            DbExec::MySql(c) => match c.clear_cached_statements().await {
                Ok(()) => (&mut **c)
                    .prepare(AssertSqlSafe(sql).into_sql_str())
                    .await
                    .map(|d| d.columns().iter().map(|c| c.name().to_string()).collect()),
                Err(e) => Err(e),
            },
            DbExec::Postgres(c) => (&mut **c)
                .prepare(AssertSqlSafe(sql).into_sql_str())
                .await
                .map(|d| d.columns().iter().map(|c| c.name().to_string()).collect()),
            DbExec::Sqlite(c) => match c.clear_cached_statements().await {
                Ok(()) => (&mut **c)
                    .prepare(AssertSqlSafe(sql).into_sql_str())
                    .await
                    .map(|d| d.columns().iter().map(|c| c.name().to_string()).collect()),
                Err(e) => Err(e),
            },
        };
        if let Ok(names) = prepared {
            columns = names;
        }
    }

    Ok(QueryResult {
        binary_columns,
        key_unsafe_columns,
        row_count: rows.len(),
        columns,
        rows,
        affected_rows: None,
        truncated,
        elapsed_ms: started.elapsed().as_millis() as u64,
        applied_limit,
        switched_schema: None,
    })
}

/// Returns the list of databases (schemas) on the target server.
/// For sqlite, the database concept is a single file, so the configured path is returned as is.
pub async fn list_schemas(
    pool: &DbPool,
    server: &ServerConfig,
) -> Result<Vec<String>, AppError> {
    match pool {
        DbPool::Postgres(p) => {
            let rows = sqlx::query(
                "SELECT datname FROM pg_catalog.pg_database \
                 WHERE datistemplate = false ORDER BY datname",
            )
            .fetch_all(p)
            .await?;
            Ok(rows
                .iter()
                .filter_map(|row| row.try_get::<String, _>(0).ok())
                .collect())
        }
        DbPool::MySql(p) => {
            let rows = sqlx::query("SHOW DATABASES").fetch_all(p).await?;
            Ok(rows
                .iter()
                .filter_map(|row| row.try_get::<String, _>(0).ok())
                .collect())
        }
        // duckdb also returns the file path as is, like sqlite
        DbPool::Sqlite(_) | DbPool::DuckDb(_) => {
            let path = server
                .schema
                .as_deref()
                .or(server.host.as_deref())
                .unwrap_or("main");
            Ok(vec![path.to_string()])
        }
        // A Redis "database" is a number (CYBERNEURA-DEV-408).
        // The count is a server setting, so it is queried on the module side
        DbPool::Redis(client) => crate::engines::redis::list_databases(client).await,
        DbPool::MsSql(handle) => crate::engines::mssql::list_databases(handle).await,
        // Elasticsearch / DynamoDB have no concept of a database list
        // (the frontend does not call this since capabilities.supports_schemas = false, but
        // return empty so that nothing breaks even if it is called directly)
        DbPool::Elasticsearch(_) | DbPool::DynamoDb(_) => Ok(vec![]),
    }
}

/// Returns the leading keyword of the SQL (excluding comments) in lowercase.
///
/// Since no dialect is passed in, `/*! ... */` is also skipped here as a normal block comment.
/// MySQL executes this on the server, but if dialect-dependent interpretation were put into
/// this common parser, then in other dialects where `/*!` really is a comment,
/// the leading keyword of `/*! SELECT 1 */ DROP TABLE t` would be misread as select,
/// and the readonly / dangerous-statement guards would miss the DROP (a hole in the opposite direction).
/// MySQL's executable comments are left in cleaned by scan_sql, so look at that
/// and the guard on the dangerous_reason side catches it.
pub(crate) fn leading_keyword(sql: &str) -> String {
    strip_leading_comments(sql)
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// The first `n` words of the statement, lowercased, with comments and literals skipped
/// (scan_sql's cleaned text: `START /* x */ TRANSACTION` is two words). A word is a run of
/// identifier characters plus `@` and `.` (so MySQL's `@@global.x` stays one word)
fn leading_words(sql: &str, engine: Engine, n: usize) -> Vec<String> {
    scan_sql(sql, engine)
        .cleaned
        .split(|c: char| !(c.is_ascii_alphanumeric() || matches!(c, '_' | '@' | '.')))
        .filter(|word| !word.is_empty())
        .take(n)
        .map(str::to_string)
        .collect()
}

/// Why a statement must not run on a pooled connection (MySQL / PostgreSQL / SQLite) in the
/// current transaction mode (None = it can run). CYBERNEURA-DEV-1398.
///
/// - Outside a manual transaction, every statement takes a pooled connection of its own, so a
///   statement whose effect lasts for the session (BEGIN, SAVEPOINT, a session SET, LOCK)
///   only changes the connection it happened to land on: after `BEGIN` the next `UPDATE`
///   may run (and auto-commit) on another connection, while the connection with the open
///   transaction goes back to the pool. Refused with a pointer to the manual mode.
///   `SET GLOBAL` / `SET PERSIST` / `SET PASSWORD` (MySQL) are server- or account-wide and
///   still run.
/// - Inside one, the transaction is ended only by the toolbar's Commit / Rollback, which
///   also gives the connection back: a typed COMMIT / ROLLBACK / BEGIN would leave the app
///   showing a transaction that is no longer there. `ROLLBACK TO [SAVEPOINT]`, SAVEPOINT and
///   RELEASE keep the transaction and are allowed, as is SET, except MySQL's `SET
///   autocommit`, which commits. (lib.rs also refuses several statements in one run there:
///   only the first is looked at here.)
pub(crate) fn session_statement_rejection(
    sql: &str,
    engine: Engine,
    in_transaction: bool,
) -> Option<String> {
    let words = leading_words(sql, engine, 3);
    let word = |i: usize| words.get(i).map(String::as_str).unwrap_or("");
    let rolls_back_to_savepoint = word(0) == "rollback"
        && (word(1) == "to" || (matches!(word(1), "work" | "transaction") && word(2) == "to"));
    let ends_or_starts = match word(0) {
        "begin" | "commit" | "end" | "abort" => true,
        "start" => word(1) == "transaction",
        // PostgreSQL: detaches the transaction from the session
        "prepare" => word(1) == "transaction",
        "rollback" => !rolls_back_to_savepoint,
        _ => false,
    };
    let keyword = match word(0) {
        "start" => "START TRANSACTION".to_string(),
        "prepare" if word(1) == "transaction" => "PREPARE TRANSACTION".to_string(),
        other => other.to_ascii_uppercase(),
    };
    if in_transaction {
        if ends_or_starts {
            return Some(format!(
                "{keyword} is not run inside a manual transaction: use Commit / Rollback in \
                 the editor toolbar (they also end the transaction in Queryfolio). Statement \
                 was not executed."
            ));
        }
        // Anywhere in the SET (`SET LOCAL autocommit`, `SET x = 1, autocommit = 1`), outside
        // strings and comments
        let sets_autocommit = word(0) == "set"
            && scan_sql(sql, engine)
                .cleaned
                .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
                .any(|word| word == "autocommit");
        if sets_autocommit {
            return Some(
                "SET autocommit would commit the manual transaction. Use Commit / Rollback in \
                 the editor toolbar. Statement was not executed."
                    .into(),
            );
        }
        return None;
    }
    let server_wide_set = word(0) == "set"
        && (matches!(word(1), "global" | "persist" | "persist_only" | "password")
            || word(1).starts_with("@@global.")
            || word(1).starts_with("@@persist"));
    let session_only = ends_or_starts
        || rolls_back_to_savepoint
        || matches!(word(0), "savepoint" | "release" | "lock" | "unlock" | "reset")
        || (word(0) == "set" && !server_wide_set);
    session_only.then(|| {
        format!(
            "{keyword} only affects the pooled connection it happens to run on: the next \
             statement may run on another connection (after BEGIN, outside the transaction and \
             committed at once). Switch this connection to a manual transaction (Manual in the \
             editor toolbar) to run statements on one session. Statement was not executed."
        )
    })
}

/// Returns the remainder after skipping leading whitespace and comments (`--` / `#` / `/* */`).
///
/// For how dialects are handled (skipping `/*! ... */` as a normal comment) and
/// the reason, see the comment on leading_keyword. It is used not only to determine
/// the leading keyword but also to slice out the part after the keyword
/// (`USE <database>` in meta_commands).
pub(crate) fn strip_leading_comments(sql: &str) -> &str {
    let mut rest = sql;
    loop {
        rest = rest.trim_start();
        if let Some(after) = rest.strip_prefix("--") {
            rest = after.split_once('\n').map(|(_, r)| r).unwrap_or("");
            continue;
        }
        if let Some(after) = rest.strip_prefix('#') {
            rest = after.split_once('\n').map(|(_, r)| r).unwrap_or("");
            continue;
        }
        if let Some(after) = rest.strip_prefix("/*") {
            rest = after.split_once("*/").map(|(_, r)| r).unwrap_or("");
            continue;
        }
        break;
    }
    rest
}

/// Result of scanning SQL. cleaned is for keyword detection (string literals and comments
/// are blanked out and lowercased); body_end is the insertion position for the auto LIMIT
/// (the end of the body, excluding trailing comments, semicolons and whitespace).
pub(crate) struct SqlScan {
    /// Body with literals and comments blanked out and lowercased (for word boundary detection)
    pub(crate) cleaned: String,
    pub(crate) body_end: usize,
}

/// Whether a `--` line comment starts at chars[i].
///
/// Only in MySQL does `--` become a line comment solely when it is immediately followed by
/// whitespace (including control characters and end of line). `SELECT 1--1` is "1 - (-1)", not a comment.
/// https://dev.mysql.com/doc/refman/8.4/en/ansi-diff-comments.html
///
/// If this were treated the same as other dialects, everything after the semicolon in `SELECT 1--1; DROP TABLE t;`
/// would be dropped as a comment, and the multi-statement check (contains_multiple_statements) and the
/// readonly / dangerous-statement guards would miss the second statement that MySQL actually executes.
fn is_dash_comment_start(chars: &[char], i: usize, mysql: bool) -> bool {
    if chars.get(i) != Some(&'-') || chars.get(i + 1) != Some(&'-') {
        return false;
    }
    if !mysql {
        return true;
    }
    chars
        .get(i + 2)
        .is_none_or(|next| next.is_whitespace() || next.is_control())
}

/// Scans SQL in one pass with per-engine comment and quote rules.
/// - String literals: ' " ` (doubled-quote escapes supported). Postgres also supports
///   dollar quoting ($tag$ ... $tag$) (# is the XOR operator in Postgres, so
///   it is not treated as a comment)
/// - Comments: -- and /* */. For MySQL, # line comments are also handled
///
/// **Backslash escapes (`'a\'b'`) are intentionally not interpreted.**
/// MySQL interprets them by default, but not in environments with NO_BACKSLASH_ESCAPES enabled.
/// Committing to either one gives:
/// - Leaning toward interpreting escapes -> in NO_BACKSLASH_ESCAPES environments,
///   `SELECT 'a\'; DROP TABLE t; --'` would swallow everything after the semicolon as a literal,
///   letting it slip past the multi-statement check and the readonly / dangerous-statement guards
/// - Leaning toward not interpreting (current) -> on default-setting MySQL, a legitimate query
///   containing a literal like `'a\'; b'` is judged to be "multiple statements" and rejected
/// The latter result is on the rejecting (safe) side of the guards, so we choose it
/// (to avoid it, escape the quote with `''`, or turn off the guards with Writable ON +
/// allow_dangerous_statements: true).
pub(crate) fn scan_sql(sql: &str, engine: Engine) -> SqlScan {
    let hash_comments = matches!(engine, Engine::MySql);
    // MySQL executable comments (`/*! ... */`) are interpreted and executed as SQL by the server
    let executable_comments = matches!(engine, Engine::MySql);
    // DuckDB supports dollar quoting, so its dialect is equivalent to Postgres
    let dollar_quotes = matches!(engine, Engine::Postgres | Engine::DuckDb);
    // T-SQL encloses identifiers in square brackets (`[name]`). `]]` escapes the closing bracket
    let bracket_quotes = matches!(engine, Engine::MsSql);
    let chars: Vec<char> = sql.chars().collect();
    let mut cleaned = String::with_capacity(sql.len());
    let mut body_end = 0;
    let mut byte_pos = 0;
    let mut i = 0;

    // Consume the i-th character and advance the byte position
    macro_rules! advance {
        () => {{
            byte_pos += chars[i].len_utf8();
            i += 1;
        }};
    }

    while i < chars.len() {
        let c = chars[i];
        if c == '\'' || c == '"' || c == '`' {
            advance!();
            while i < chars.len() {
                let inner = chars[i];
                advance!();
                if inner == c {
                    if i < chars.len() && chars[i] == c {
                        advance!();
                        continue;
                    }
                    break;
                }
            }
            cleaned.push(' ');
            body_end = byte_pos;
        } else if bracket_quotes && c == '[' {
            advance!();
            while i < chars.len() {
                let inner = chars[i];
                advance!();
                if inner == ']' {
                    if i < chars.len() && chars[i] == ']' {
                        advance!();
                        continue;
                    }
                    break;
                }
            }
            cleaned.push(' ');
            body_end = byte_pos;
        } else if dollar_quotes && c == '$' {
            // Detect $tag$ ... $tag$ dollar quoting
            let mut j = i + 1;
            while j < chars.len() && (chars[j].is_ascii_alphanumeric() || chars[j] == '_') {
                j += 1;
            }
            if j < chars.len() && chars[j] == '$' {
                let tag: String = chars[i..=j].iter().collect();
                let tag_chars = j - i + 1;
                for _ in 0..tag_chars {
                    advance!();
                }
                // Look for the closing tag
                loop {
                    if i >= chars.len() {
                        break;
                    }
                    if chars[i] == '$' && chars[i..].starts_with(&tag.chars().collect::<Vec<_>>()[..]) {
                        for _ in 0..tag_chars {
                            advance!();
                        }
                        break;
                    }
                    advance!();
                }
                cleaned.push(' ');
                body_end = byte_pos;
            } else {
                cleaned.push('$');
                advance!();
                body_end = byte_pos;
            }
        } else if is_dash_comment_start(&chars, i, hash_comments) {
            while i < chars.len() && chars[i] != '\n' {
                advance!();
            }
            cleaned.push(' ');
        } else if hash_comments && c == '#' {
            while i < chars.len() && chars[i] != '\n' {
                advance!();
            }
            cleaned.push(' ');
        } else if c == '/' && i + 1 < chars.len() && chars[i + 1] == '*' {
            // MySQL executable comments (`/*! ... */` / `/*!50110 ... */`) are interpreted
            // and executed by the server as SQL, not as comments.
            // If they were blanked out like other comments here,
            // the DROP in `UPDATE t SET x=1 WHERE id=1; /*! DROP TABLE t */` would vanish
            // from cleaned, and both the multi-statement check and the dangerous-statement guard would miss it.
            // Skip only the start marker (`/*!` and the version number) and
            // let the contents be scanned as normal SQL (the closing `*/` remains in
            // cleaned as symbols but does not affect word boundary detection).
            // MariaDB's own form `/*M! ... */` / `/*M!100100 ... */` is executed the same way
            // (only by MariaDB servers), so its contents are kept as code too
            let mariadb_marker = chars.get(i + 2) == Some(&'M') && chars.get(i + 3) == Some(&'!');
            if executable_comments && (chars.get(i + 2) == Some(&'!') || mariadb_marker) {
                advance!();
                advance!();
                advance!();
                if mariadb_marker {
                    advance!();
                }
                while i < chars.len() && chars[i].is_ascii_digit() {
                    advance!();
                }
                cleaned.push(' ');
                continue;
            }
            advance!();
            advance!();
            while i < chars.len() {
                if chars[i] == '*' && i + 1 < chars.len() && chars[i + 1] == '/' {
                    advance!();
                    advance!();
                    break;
                }
                advance!();
            }
            cleaned.push(' ');
        } else {
            let is_code = !c.is_whitespace() && c != ';';
            cleaned.push(c.to_ascii_lowercase());
            advance!();
            if is_code {
                body_end = byte_pos;
            }
        }
    }
    SqlScan { cleaned, body_end }
}

/// Determines whether a statement can safely get the default LIMIT.
/// Only SELECT-type statements are targeted. If it contains words such as LIMIT / FETCH / OFFSET /
/// FOR UPDATE / INTO / WITH ... INSERT, no LIMIT is added to avoid syntax errors or
/// changes in meaning (erring on the conservative side; even if skipped, the
/// client-side max_rows cutoff is the safety net).
pub(crate) fn should_auto_limit(sql: &str, engine: Engine) -> bool {
    // T-SQL gets TOP inserted instead of LIMIT. The decision of whether it is added must be the same as on the
    // inserting side (engines::mssql::apply_auto_top); otherwise lib.rs sees "LIMIT is added"
    // and leaves max_rows at its default, while TOP is actually not added and
    // default_limit has no effect (UNION / WITH / statements that already have TOP)
    if engine == Engine::MsSql {
        return crate::engines::mssql::apply_auto_top(sql, 1).is_some();
    }
    // VALUES (no LIMIT allowed in SQLite) and TABLE are not targeted;
    // limit it to SELECT / WITH only. DuckDB's FROM-first syntax
    // (`FROM t`) is the same query shape as SELECT, so it is targeted
    // (SUMMARIZE / PIVOT are not given one because whether a trailing LIMIT works depends on their shape)
    let kw = leading_keyword(sql);
    let applicable = matches!(kw.as_str(), "select" | "with")
        || (engine == Engine::DuckDb && kw == "from");
    if !applicable {
        return false;
    }
    let cleaned = scan_sql(sql, engine).cleaned;
    let veto_words = [
        "limit", "fetch", "offset", "for", "into", "insert", "update", "delete",
        "lock", "returning",
    ];
    !cleaned
        .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
        .any(|word| veto_words.contains(&word))
}

/// Builds SQL with the per-engine EXPLAIN prefix.
/// Only SELECT / WITH are targeted (same leading_keyword check as should_auto_limit).
/// Postgres's EXPLAIN ANALYZE actually executes the target statement, so putting it on DML
/// would run the write. Erring on the safe side, everything other than SELECT-type is an error.
///
/// MySQL uses EXPLAIN FORMAT=JSON. EXPLAIN ANALYZE (8.0.18+) actually executes
/// the target statement and is not supported on MariaDB, so FORMAT=JSON, which gives
/// cost and row estimates without executing, is safer and more widely compatible.
pub fn build_explain_sql(engine: &str, sql: &str) -> Result<String, AppError> {
    let engine = parse_engine(engine)?;
    // DynamoDB (PartiQL) has no EXPLAIN
    if matches!(
        engine,
        Engine::Redis | Engine::Elasticsearch | Engine::DynamoDb
    ) {
        return Err(AppError::Explain(
            "Explain is not available for this engine".into(),
        ));
    }
    if !matches!(leading_keyword(sql).as_str(), "select" | "with") {
        return Err(AppError::Explain(
            "Explain is available only for SELECT / WITH statements".into(),
        ));
    }
    // The EXPLAIN prefix only applies to the first statement, and the second and later statements
    // of `SELECT 1; DROP TABLE t;` are executed as is. There is no use case for passing multiple statements to EXPLAIN, so reject them.
    if contains_multiple_statements(sql, engine) {
        return Err(AppError::Explain(
            "Explain is available only for a single statement".into(),
        ));
    }
    // EXPLAIN ANALYZE actually executes the target statement, so even if it starts with SELECT / WITH,
    // statements that may write (SELECT INTO / DML with CTE) are excluded
    // (reusing the same conservative word check as is_readonly_allowed)
    if !is_readonly_allowed(sql, engine) {
        return Err(AppError::Explain(
            "Explain is not available for statements that may write data \
             (SELECT INTO / WITH ... INSERT / UPDATE / DELETE)"
                .into(),
        ));
    }
    let prefix = match engine {
        // ANALYZE gets measured time, and BUFFERS also gets buffer access statistics.
        // FORMAT JSON lets the results pane draw the plan as a tree (src/lib/planTree.ts);
        // the statement that runs is the same ANALYZE as with the text format
        Engine::Postgres => "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)",
        Engine::MySql => "EXPLAIN FORMAT=JSON",
        Engine::Sqlite => "EXPLAIN QUERY PLAN",
        // DuckDB's EXPLAIN ANALYZE actually executes the target statement, so it is not used
        Engine::DuckDb => "EXPLAIN",
        // T-SQL has no EXPLAIN. engines/mssql.rs receives it as queryfolio's pseudo statement
        // and turns it into estimated execution plan rows with SET SHOWPLAN_ALL ON (it is not executed)
        Engine::MsSql => "EXPLAIN",
        // Redis / Elasticsearch / DynamoDb are rejected by the early return at the top
        Engine::Redis | Engine::Elasticsearch | Engine::DynamoDb => unreachable!(),
    };
    Ok(format!("{prefix}\n{sql}"))
}

/// Determines at word boundaries whether it contains a RETURNING clause.
/// Used so as not to miss the result rows of INSERT / UPDATE / DELETE ... RETURNING
/// (Postgres / SQLite). It may also react to words inside string literals,
/// but even then the statement runs correctly on the fetch path (the affected
/// display just becomes a row count display), so that is tolerated.
pub(crate) fn contains_returning(sql: &str) -> bool {
    let lower = sql.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut start = 0;
    while let Some(pos) = lower[start..].find("returning") {
        let begin = start + pos;
        let end = begin + "returning".len();
        let before_ok = begin == 0
            || !(bytes[begin - 1].is_ascii_alphanumeric() || bytes[begin - 1] == b'_');
        let after_ok = end == bytes.len()
            || !(bytes[end].is_ascii_alphanumeric() || bytes[end] == b'_');
        if before_ok && after_ok {
            return true;
        }
        start = end;
    }
    false
}

/// Determines whether the statement is `;`-separated multiple statements.
///
/// Since it looks at cleaned, from which string literals and comments were already removed by scan_sql,
/// it does not react to semicolons inside literals such as `SELECT 'a;b'`.
/// A trailing semicolon (`SELECT 1;`) is treated as one statement.
pub(crate) fn contains_multiple_statements(sql: &str, engine: Engine) -> bool {
    let cleaned = scan_sql(sql, engine).cleaned;
    cleaned.trim_end().trim_end_matches(';').contains(';')
}

/// Error returned when multiple statements are passed on a connection with a guard enabled.
/// It also includes how to lift the guard (the caller knows which guard is in effect, but
/// multiple statements slip past both, so the decision is combined into one).
pub(crate) fn multi_statement_block_error() -> AppError {
    AppError::Readonly(
        "Multiple statements are not allowed while the read-only / safety guard is on. \
         Run one statement at a time, or turn Writable on and set \
         \"allow_dangerous_statements: true\" for this connection in config. \
         Statement was not executed."
            .into(),
    )
}

/// Determines whether a statement is allowed to run on a readonly connection.
/// In addition to the leading keyword being read-type (is_fetch_statement):
/// - WITH: to reject a CTE body that is DML (WITH ... DELETE, etc.) or `WITH ... SELECT INTO`,
///   reject if the cleaned text (string literals and comments removed) contains the words
///   insert / update / delete / merge / into
/// - SELECT: to reject SELECT INTO (table creation in Postgres, INTO OUTFILE
///   etc. in MySQL), reject if the word into is contained
/// - EXPLAIN: EXPLAIN ANALYZE (Postgres / MySQL 8.0.19+) actually
///   executes the target statement, so reject if both analyze and a DML / into word
///   are contained (because the table creation of SELECT INTO and the file
///   writing of INTO OUTFILE would also be executed). EXPLAIN without ANALYZE does not
///   execute anything, so it is allowed even for DML. `EXPLAIN PRAGMA ...` (SQLite) gets the
///   PRAGMA check below: some PRAGMAs take effect while the statement is prepared
/// - PRAGMA (SQLite / DuckDB): the assignment form (`PRAGMA user_version = 1`) and the call
///   form (`PRAGMA journal_mode(WAL)`) modify the DB, so a PRAGMA containing `=` is rejected and
///   one with an argument passes only when it is in READ_ONLY_PRAGMAS_WITH_ARGUMENT.
///   Argument-less reads (`PRAGMA user_version`) are allowed. A quoted PRAGMA name
///   (`PRAGMA "table_info"(t)`) is rejected (the cleaned text blanks it)
/// - CALL: rejected except on DuckDB (a stored procedure can run DML the check cannot see)
/// Words inside literals are removed by scan_sql, and partial matches against
/// column names and the like are not falsely detected thanks to word boundary splitting.
/// Weakness: it cannot stop side-effecting functions in SELECT (nextval, etc.); for those the
/// guard also runs inside a DB-level read-only transaction / `query_only` (run_query_on).
/// It is only an accident-prevention guard.
pub(crate) fn is_readonly_allowed(sql: &str, engine: Engine) -> bool {
    if !is_fetch_statement(sql) {
        return false;
    }
    let cleaned = scan_sql(sql, engine).cleaned;
    let has_word = |target: &str| {
        cleaned
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| word == target)
    };
    const DML_WORDS: &[&str] = &["insert", "update", "delete", "merge"];
    match leading_keyword(sql).as_str() {
        // `WITH x AS (...) SELECT * INTO new_table FROM x` creates a table (PostgreSQL)
        "with" => !DML_WORDS.iter().any(|w| has_word(w)) && !has_word("into"),
        "select" => !has_word("into"),
        "explain" => {
            !(has_word("analyze")
                && (has_word("into")
                    || has_word("replace")
                    || DML_WORDS.iter().any(|w| has_word(w))))
                // SQLite applies some PRAGMAs (`cache_size = 1`) while preparing, even under
                // EXPLAIN / EXPLAIN QUERY PLAN and with query_only on
                && (!has_word("pragma")
                    || (!cleaned.contains('=') && pragma_argument_is_read_only(&cleaned)))
        }
        // Assignment-form PRAGMA (`= value`) modifies the DB, so reject it. The call form
        // (`PRAGMA user_version(5)`, `PRAGMA query_only(0)`) assigns too, so a PRAGMA with an
        // argument passes only when it is one that reads (`PRAGMA table_info(t)`)
        "pragma" => !cleaned.contains('=') && pragma_argument_is_read_only(&cleaned),
        // A stored procedure can run any DML inside, and the statement-level check cannot see
        // it (MySQL / PostgreSQL). DuckDB's CALL invokes table functions
        // (`CALL pragma_table_info('t')`) and its read-only guard also runs inside a read-only
        // transaction, so it stays allowed there
        "call" => engine == Engine::DuckDb,
        _ => true,
    }
}

/// PRAGMAs (SQLite / DuckDB) that take an argument and only read. Any other PRAGMA written with an
/// argument is treated as an assignment
const READ_ONLY_PRAGMAS_WITH_ARGUMENT: &[&str] = &[
    "table_info",
    "table_xinfo",
    "table_list",
    "index_list",
    "index_info",
    "index_xinfo",
    "foreign_key_list",
    "foreign_key_check",
    "integrity_check",
    "quick_check",
    // DuckDB
    "storage_info",
    "show",
];

/// Whether a PRAGMA (in `scan_sql`'s cleaned text, comments and literals blanked) is either
/// written without an argument or is one of READ_ONLY_PRAGMAS_WITH_ARGUMENT
fn pragma_argument_is_read_only(cleaned: &str) -> bool {
    let Some(paren) = cleaned.find('(') else {
        return true;
    };
    let lower = cleaned[..paren].to_ascii_lowercase();
    let Some(start) = lower.find("pragma") else {
        return false;
    };
    // `PRAGMA main.table_info(t)`: the name is the part after the schema
    let name = lower[start + "pragma".len()..].trim();
    let name = name.rsplit('.').next().unwrap_or(name).trim();
    READ_ONLY_PRAGMAS_WITH_ARGUMENT.contains(&name)
}

/// Determines whether a statement is dangerous, i.e. could cause whole-table destruction or table loss by mistake, and if so
/// returns the reason (an English message shown on the frontend).
/// An accident-prevention guard that rejects these statements on connections where allow_dangerous_statements is off.
///
/// As with is_readonly_allowed, the decision is a word boundary check on cleaned, from which
/// string literals and comments were removed by scan_sql (it does not react to a where
/// inside a literal).
/// - UPDATE / DELETE: if there is no where word, it is considered "all rows" and dangerous
/// - TRUNCATE: always dangerous (deletes all rows)
/// - DROP: always dangerous (permanently deletes objects)
///
/// Not only the leading keyword but also the following wrapped forms that actually write are targeted:
/// - WITH ... DELETE / UPDATE (Postgres DML with CTE). Even though it starts with with, the body runs
///   an all-rows DELETE/UPDATE
/// - EXPLAIN ANALYZE / EXPLAIN (ANALYZE) ...: since the target statement is actually executed,
///   the DELETE/UPDATE/TRUNCATE/DROP inside is also targeted. EXPLAIN without ANALYZE does not
///   execute, so it is excluded
///
/// Weakness: for WITH, a where in an unrelated CTE / outer SELECT may be mistaken for "has WHERE"
/// and a DML without WHERE can be missed (the typical form containing no where at all is
/// caught). The same goes for a where only inside a subquery. It falls to the safe = allow side, so it is not
/// perfect; it is a guard that stops the representative accident patterns.
pub(crate) fn dangerous_reason(sql: &str, engine: Engine) -> Option<&'static str> {
    let cleaned = scan_sql(sql, engine).cleaned;
    let has_word = |target: &str| {
        cleaned
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| word == target)
    };
    let kw = leading_keyword(sql);
    // If it ends with only comments (leading_keyword is empty), the first word of cleaned is
    // treated as the leading keyword. MySQL executable comments (`/*! DROP TABLE t */`)
    // keep their contents in cleaned via scan_sql, so this picks up drop.
    // In dialects without executable comments, cleaned also keeps no contents, so this branch
    // stays empty for "comment-only input" and the decision does not change.
    let kw = if kw.is_empty() {
        cleaned
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .find(|word| !word.is_empty())
            .unwrap_or("")
            .to_string()
    } else {
        kw
    };

    // EXPLAIN ANALYZE / EXPLAIN (ANALYZE) actually executes the target statement,
    // so wrapped DML is also subject to the dangerous check. EXPLAIN without ANALYZE
    // does not execute, so it is excluded.
    let explain_executes = kw == "explain" && has_word("analyze");
    // Wrapped forms in which DML can run at execution time (DML with CTE / EXPLAIN ANALYZE).
    let wraps_dml = kw == "with" || explain_executes;

    let is_delete = kw == "delete" || (wraps_dml && has_word("delete"));
    let is_update = kw == "update" || (wraps_dml && has_word("update"));

    if is_delete && !has_word("where") {
        return Some("DELETE without a WHERE clause would remove every row.");
    }
    if is_update && !has_word("where") {
        return Some("UPDATE without a WHERE clause would modify every row.");
    }
    // TRUNCATE / DROP are always destructive. They cannot be written in WITH, so as a wrapped form
    // only the EXPLAIN ANALYZE route is considered.
    if kw == "truncate" || (explain_executes && has_word("truncate")) {
        return Some("TRUNCATE would remove every row from the table.");
    }
    if kw == "drop" || (explain_executes && has_word("drop")) {
        return Some("DROP would permanently destroy a database object.");
    }
    None
}

/// For the frontend's pre-execution confirmation dialog. Returns the reason if the statement is
/// dangerous and the guard would let it through (`allow_dangerous` = the connection's
/// allow_dangerous_statements, or the marker). None when it is refused anyway. It does not execute.
pub fn dangerous_statement_reason(
    engine: &str,
    sql: &str,
    allow_dangerous: bool,
) -> Result<Option<String>, AppError> {
    let engine = parse_engine(engine)?;
    if !allow_dangerous
        && (matches!(engine, Engine::Redis | Engine::Elasticsearch)
            || !has_allow_dangerous_marker(sql)
            || contains_multiple_statements(sql, engine))
    {
        return Ok(None);
    }
    if engine == Engine::Redis {
        return Ok(
            crate::engines::redis::dangerous_reason_for_input(sql).map(|s| s.to_string())
        );
    }
    if engine == Engine::Elasticsearch {
        return Ok(crate::engines::elasticsearch::dangerous_reason_for_input(sql));
    }
    Ok(dangerous_reason(sql, engine).map(|s| s.to_string()))
}

/// Determines by the leading keyword whether a statement returns rows.
/// Leading keywords of statements allowed for the AI agent (the chat's run_sql tool).
/// Intentionally narrower than the readonly guard for user operations (is_fetch_statement):
/// - `call`: a stored procedure can run DML inside (the readonly guard cannot
///   see inside, so it would pass)
/// - `pragma`: there are forms, such as the parenthesized one, that slip past assignment detection and can change DB settings
///
/// Since we want to structurally guarantee that the agent only reads, any entrance through which a write
/// could run is dropped (unlike human operations, the agent cannot fix it itself when rejected).
const AGENT_ALLOWED_KEYWORDS: &[&str] = &[
    "select",
    "with",
    "show",
    "describe",
    "desc",
    "explain",
    "values",
    "table",
];

/// Returns whether that SQL can be judged to have "no side effects even if executed again".
///
/// Copy / Export re-run the same SQL to avoid a truncated result table,
/// but running a statement that writes twice would be an accident. The check uses the same
/// strictness as the AI agent path (narrow whitelist + multiple statements forbidden + EXPLAIN ANALYZE forbidden +
/// readonly guard).
pub fn is_safe_to_rerun(sql: &str, engine: Engine) -> bool {
    // DynamoDB's `tables` is a read statement that just calls ListTables and does not fit the SQL-style
    // keyword check (AGENT_ALLOWED_KEYWORDS / is_fetch_statement)
    // (CYBERNEURA-DEV-406). If it is not picked up here, when the table count exceeds default_limit,
    // Copy / Export would output the truncated table as is.
    // This branch only affects the re-execution check for Copy / Export (the AI agent path
    // uses agent_rejection_reason directly)
    if engine == Engine::DynamoDb && crate::engines::dynamodb::is_tables_statement(sql) {
        return true;
    }
    agent_rejection_reason(sql, engine).is_none()
}

/// Returns the reason if the SQL the AI agent tried to run should be rejected.
/// In addition to the normal readonly guard, it imposes the narrow whitelist above and
/// a ban on multiple statements (`;`-separated).
pub(crate) fn agent_rejection_reason(sql: &str, engine: Engine) -> Option<String> {
    let keyword = leading_keyword(sql);
    if !AGENT_ALLOWED_KEYWORDS.contains(&keyword.as_str()) {
        return Some(format!(
            "The assistant may only run read-only statements ({}); rejected.",
            AGENT_ALLOWED_KEYWORDS.join(" / ").to_uppercase()
        ));
    }
    // Multiple statements may pass depending on the driver and can
    // slip past guards that only look at the first statement, so they are uniformly rejected on the agent path
    if contains_multiple_statements(sql, engine) {
        return Some("The assistant may only run one statement at a time; rejected.".to_string());
    }
    let cleaned = scan_sql(sql, engine).cleaned;
    // EXPLAIN ANALYZE actually executes the target statement. is_readonly_allowed only looks at the
    // DML / INTO inside, so DDL such as `EXPLAIN (ANALYZE) CREATE TABLE x AS SELECT ...`
    // slips through. The agent has no need for an EXPLAIN that executes
    // (ANALYZE-less is enough to just see the plan), so they are rejected together.
    let has_word = |target: &str| {
        cleaned
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .any(|word| word == target)
    };
    if keyword == "explain" && has_word("analyze") {
        return Some(
            "The assistant may not run EXPLAIN ANALYZE (it executes the statement); rejected."
                .to_string(),
        );
    }
    if !is_readonly_allowed(sql, engine) {
        return Some("The statement is not read-only; rejected.".to_string());
    }
    None
}

pub(crate) fn is_fetch_statement(sql: &str) -> bool {
    matches!(
        leading_keyword(sql).as_str(),
        "select"
            | "with"
            | "show"
            | "describe"
            | "desc"
            | "explain"
            | "pragma"
            | "values"
            | "table"
            | "call"
    )
}

pub(crate) fn bytes_to_json(bytes: Vec<u8>) -> serde_json::Value {
    match String::from_utf8(bytes) {
        Ok(s) => serde_json::Value::String(s),
        Err(e) => serde_json::Value::String(format!(
            "base64:{}",
            base64::engine::general_purpose::STANDARD.encode(e.as_bytes())
        )),
    }
}

/// Macro that tries decoding as the given type and, on success, returns it as JSON.
/// NULL becomes JSON null. A type mismatch falls through to the next candidate.
macro_rules! try_decode {
    ($row:expr, $i:expr, $t:ty, $conv:expr) => {
        match $row.try_get::<Option<$t>, _>($i) {
            Ok(Some(v)) => {
                #[allow(clippy::redundant_closure_call)]
                return ($conv)(v);
            }
            Ok(None) => return serde_json::Value::Null,
            Err(_) => {}
        }
    };
}

/// Final fallback when decoding is impossible with any type.
macro_rules! decode_fallback {
    ($row:expr, $i:expr) => {{
        try_decode!($row, $i, String, |v: String| serde_json::Value::String(v));
        try_decode!($row, $i, Vec<u8>, bytes_to_json);
        let type_name = $row.column($i).type_info().name().to_string();
        serde_json::Value::String(format!("<undecodable: {type_name}>"))
    }};
}

fn json_number_f64(v: f64) -> serde_json::Value {
    serde_json::Number::from_f64(v)
        .map(serde_json::Value::Number)
        .unwrap_or_else(|| serde_json::Value::String(v.to_string()))
}

/// JavaScript's Number cannot represent integers beyond 2^53-1 (MAX_SAFE_INTEGER),
/// and they would be rounded at Tauri's invoke boundary.
/// 64-bit integers beyond the safe range are returned as strings to preserve precision.
const JS_MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

pub(crate) fn json_i64(v: i64) -> serde_json::Value {
    if (-JS_MAX_SAFE_INTEGER..=JS_MAX_SAFE_INTEGER).contains(&v) {
        serde_json::json!(v)
    } else {
        serde_json::Value::String(v.to_string())
    }
}

pub(crate) fn json_u64(v: u64) -> serde_json::Value {
    if v <= JS_MAX_SAFE_INTEGER as u64 {
        serde_json::json!(v)
    } else {
        serde_json::Value::String(v.to_string())
    }
}

fn format_naive_datetime(v: chrono::NaiveDateTime) -> serde_json::Value {
    serde_json::Value::String(v.format("%Y-%m-%d %H:%M:%S%.f").to_string())
}

pub(crate) fn mysql_value_to_json(row: &MySqlRow, i: usize) -> serde_json::Value {
    let type_name = row.column(i).type_info().name().to_string();
    match type_name.as_str() {
        "BOOLEAN" => {
            try_decode!(row, i, bool, |v: bool| serde_json::Value::Bool(v));
        }
        "TINYINT" | "SMALLINT" | "MEDIUMINT" | "INT" | "BIGINT" => {
            try_decode!(row, i, i64, json_i64);
        }
        // YEAR carries the UNSIGNED flag inside sqlx, so decode it on the u64 side
        "TINYINT UNSIGNED" | "SMALLINT UNSIGNED" | "MEDIUMINT UNSIGNED"
        | "INT UNSIGNED" | "BIGINT UNSIGNED" | "YEAR" => {
            try_decode!(row, i, u64, json_u64);
        }
        "FLOAT" | "DOUBLE" => {
            try_decode!(row, i, f64, json_number_f64);
        }
        "DECIMAL" => {
            // Return as a string to preserve precision
            try_decode!(row, i, rust_decimal::Decimal, |v: rust_decimal::Decimal| {
                serde_json::Value::String(v.to_string())
            });
        }
        "DATE" => {
            try_decode!(row, i, chrono::NaiveDate, |v: chrono::NaiveDate| {
                serde_json::Value::String(v.format("%Y-%m-%d").to_string())
            });
        }
        "TIME" => {
            try_decode!(row, i, chrono::NaiveTime, |v: chrono::NaiveTime| {
                serde_json::Value::String(v.format("%H:%M:%S%.f").to_string())
            });
        }
        "DATETIME" => {
            try_decode!(row, i, chrono::NaiveDateTime, format_naive_datetime);
        }
        "TIMESTAMP" => {
            try_decode!(
                row,
                i,
                chrono::DateTime<chrono::Utc>,
                |v: chrono::DateTime<chrono::Utc>| serde_json::Value::String(
                    v.to_rfc3339()
                )
            );
        }
        "JSON" => {
            try_decode!(row, i, serde_json::Value, |v| v);
        }
        _ => {}
    }
    decode_fallback!(row, i)
}

/// Turns the Postgres array binary representation (array_send in arrayfuncs.c) into a JSON array.
/// Multidimensional arrays become nested arrays, and NULL elements become null. The contents of elements are
/// converted by `decode_element`. sqlx's `Vec<T>` decoder only accepts one-dimensional arrays whose
/// subscripts start at 1, so we read it ourselves (the lower bound of subscripts cannot be put in JSON, so it is discarded).
/// None if the format is broken (the caller falls back to `<undecodable>`).
fn pg_binary_array_to_json(
    buf: &[u8],
    decode_element: impl Fn(&[u8]) -> serde_json::Value,
) -> Option<serde_json::Value> {
    // Postgres's MAXDIM
    const MAX_DIMS: usize = 6;

    fn take<'a>(buf: &mut &'a [u8], n: usize) -> Option<&'a [u8]> {
        if buf.len() < n {
            return None;
        }
        let (head, rest) = buf.split_at(n);
        *buf = rest;
        Some(head)
    }
    fn take_i32(buf: &mut &[u8]) -> Option<i32> {
        take(buf, 4).map(|b| i32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    let mut buf = buf;
    let ndim = usize::try_from(take_i32(&mut buf)?).ok()?;
    // A has-null flag other than 0 / 1 is broken input (same check as array_recv).
    // The element type OID is not used (the element type is known from the column's type info)
    if !matches!(take_i32(&mut buf)?, 0 | 1) {
        return None;
    }
    take(&mut buf, 4)?;
    if ndim == 0 {
        return buf.is_empty().then(|| serde_json::Value::Array(Vec::new()));
    }
    if ndim > MAX_DIMS {
        return None;
    }
    let mut dims = Vec::with_capacity(ndim);
    for _ in 0..ndim {
        let len = usize::try_from(take_i32(&mut buf)?).ok()?;
        // Postgres normalizes an empty array to ndim = 0, so a zero-length dimension never arrives
        // (the exceptions int2vector / oidvector do not go through here = the enum array path).
        // If one arrives, reject it as broken input (if an inner dimension is 0, the outer loop keeps
        // spinning without reading a single byte of input, slipping past the element count check)
        if len == 0 {
            return None;
        }
        dims.push(len);
        // Lower bound of the subscript
        take(&mut buf, 4)?;
    }
    // Each element takes at least 4 bytes (the length), so input whose total element count cannot be
    // covered by the remaining bytes is rejected before any allocation or looping
    let total = dims.iter().try_fold(1usize, |acc, &d| acc.checked_mul(d))?;
    if total > buf.len() / 4 {
        return None;
    }

    // Elements are laid out in row-major order, so recurse per dimension to nest them
    fn build(
        dims: &[usize],
        buf: &mut &[u8],
        decode_element: &dyn Fn(&[u8]) -> serde_json::Value,
    ) -> Option<serde_json::Value> {
        let (&len, inner) = dims.split_first()?;
        let mut items = Vec::with_capacity(len);
        for _ in 0..len {
            if inner.is_empty() {
                let elem_len = take_i32(buf)?;
                // NULL is only -1. Any other negative length is broken input
                if elem_len == -1 {
                    items.push(serde_json::Value::Null);
                } else {
                    let elem_len = usize::try_from(elem_len).ok()?;
                    items.push(decode_element(take(buf, elem_len)?));
                }
            } else {
                items.push(build(inner, buf, decode_element)?);
            }
        }
        Some(serde_json::Value::Array(items))
    }
    let value = build(&dims, &mut buf, &decode_element)?;
    // If bytes are left over after reading the declared element count, the header and the contents disagree
    buf.is_empty().then_some(value)
}

pub(crate) fn pg_value_to_json(row: &PgRow, i: usize) -> serde_json::Value {
    // User-defined enum types (and their arrays) are not included in the types compatible with
    // sqlx's String decoder (TEXT / VARCHAR, etc.), so as is they would hit decode_fallback
    // `<undecodable>`. An enum value is the label's UTF-8 in both text and binary
    // formats, so read the raw value as a string as is
    let enum_value = match row.column(i).type_info().kind() {
        PgTypeKind::Enum(_) => Some(false),
        PgTypeKind::Array(elem) if matches!(elem.kind(), PgTypeKind::Enum(_)) => Some(true),
        _ => None,
    };
    if let (Some(is_array), Ok(raw)) = (enum_value, row.try_get_raw(i)) {
        if raw.is_null() {
            return serde_json::Value::Null;
        }
        let format = raw.format();
        let decoded = match (is_array, format) {
            (true, PgValueFormat::Binary) => raw.as_bytes().ok().and_then(|bytes| {
                pg_binary_array_to_json(bytes, |b| bytes_to_json(b.to_vec()))
            }),
            // Show a text-format array as the `{a,b}` literal as is
            _ => raw
                .as_str()
                .ok()
                .map(|label| serde_json::Value::String(label.to_string())),
        };
        if let Some(v) = decoded {
            return v;
        }
    }
    let type_name = row.column(i).type_info().name().to_string();
    match type_name.as_str() {
        "BOOL" => {
            try_decode!(row, i, bool, |v: bool| serde_json::Value::Bool(v));
        }
        // Postgres numeric types have strict type compatibility, so decode with the same width as the column type
        "INT2" => {
            try_decode!(row, i, i16, |v: i16| serde_json::json!(v));
        }
        "INT4" => {
            try_decode!(row, i, i32, |v: i32| serde_json::json!(v));
        }
        "INT8" => {
            try_decode!(row, i, i64, json_i64);
        }
        "FLOAT4" => {
            try_decode!(row, i, f32, |v: f32| json_number_f64(v as f64));
        }
        "FLOAT8" => {
            try_decode!(row, i, f64, json_number_f64);
        }
        "NUMERIC" => {
            try_decode!(row, i, rust_decimal::Decimal, |v: rust_decimal::Decimal| {
                serde_json::Value::String(v.to_string())
            });
        }
        "UUID" => {
            try_decode!(row, i, uuid::Uuid, |v: uuid::Uuid| {
                serde_json::Value::String(v.to_string())
            });
        }
        "DATE" => {
            try_decode!(row, i, chrono::NaiveDate, |v: chrono::NaiveDate| {
                serde_json::Value::String(v.format("%Y-%m-%d").to_string())
            });
        }
        "TIME" => {
            try_decode!(row, i, chrono::NaiveTime, |v: chrono::NaiveTime| {
                serde_json::Value::String(v.format("%H:%M:%S%.f").to_string())
            });
        }
        "TIMESTAMP" => {
            try_decode!(row, i, chrono::NaiveDateTime, format_naive_datetime);
        }
        "TIMESTAMPTZ" => {
            try_decode!(
                row,
                i,
                chrono::DateTime<chrono::Utc>,
                |v: chrono::DateTime<chrono::Utc>| serde_json::Value::String(
                    v.to_rfc3339()
                )
            );
        }
        "JSON" | "JSONB" => {
            try_decode!(row, i, serde_json::Value, |v| v);
        }
        "BYTEA" => {
            try_decode!(row, i, Vec<u8>, bytes_to_json);
        }
        _ => {}
    }
    decode_fallback!(row, i)
}

/// Whether a PostgreSQL column is BYTEA. Its bytes come back as a string when they are
/// valid UTF-8, and a string literal of that text is read back through bytea's input
/// syntax (`'\\x4142'` is the two bytes `AB`), so such a key must not name a row.
fn pg_column_is_binary(row: &PgRow, i: usize) -> bool {
    row.column(i).type_info().name().starts_with("BYTEA")
}

/// Whether a PostgreSQL column's shown value may fail to name its row through a literal
/// (see `QueryResult.key_unsafe_columns`). Enums (not enum arrays) are labels and safe.
fn pg_column_is_key_unsafe(row: &PgRow, i: usize) -> bool {
    let info = row.column(i).type_info();
    if matches!(info.kind(), PgTypeKind::Enum(_)) {
        return false;
    }
    !matches!(
        info.name(),
        "BOOL"
            | "INT2"
            | "INT4"
            | "INT8"
            | "NUMERIC"
            | "UUID"
            | "DATE"
            | "TIME"
            | "TIMESTAMP"
            | "TIMESTAMPTZ"
            | "TEXT"
            | "VARCHAR"
            | "BPCHAR"
            | "CHAR"
            | "NAME"
    )
}

/// Whether a MySQL column's shown value may fail to name its row through a literal
/// (see `QueryResult.key_unsafe_columns`).
fn mysql_column_is_key_unsafe(row: &MySqlRow, i: usize) -> bool {
    let name = row.column(i).type_info().name();
    let name = name.strip_suffix(" UNSIGNED").unwrap_or(name);
    !matches!(
        name,
        "BOOLEAN"
            | "TINYINT"
            | "SMALLINT"
            | "MEDIUMINT"
            | "INT"
            | "BIGINT"
            | "DECIMAL"
            | "YEAR"
            | "DATE"
            | "DATETIME"
            | "TIMESTAMP"
            | "CHAR"
            | "VARCHAR"
            | "TINYTEXT"
            | "TEXT"
            | "MEDIUMTEXT"
            | "LONGTEXT"
            | "ENUM"
    )
}

/// Whether a SQLite value may fail to name its row through a literal: SQLite types each
/// value, so only INTEGER and TEXT values (and NULL, which is never a usable key) are safe.
/// An INTEGER beyond JavaScript's safe range is shown as a string and would be written as a
/// TEXT literal, which can name a TEXT row with the same digits in a column without affinity.
/// Values of a column declared BOOLEAN are unsafe as well (shown as true / false).
fn sqlite_value_is_key_unsafe(row: &SqliteRow, i: usize) -> bool {
    use sqlx::{Row as _, TypeInfo as _, ValueRef as _};
    const MAX_SAFE: i64 = (1 << 53) - 1;
    let Ok(raw) = row.try_get_raw(i) else {
        return true;
    };
    if raw.is_null() {
        return false;
    }
    // A column declared BOOLEAN is shown as true / false whatever integer it stores
    // (keys 1 and 2 would both be `true`), so its values cannot name a row
    if row.column(i).type_info().name() == "BOOLEAN" {
        return true;
    }
    match raw.type_info().name() {
        "TEXT" => false,
        "INTEGER" => !matches!(
            row.try_get_unchecked::<i64, _>(i),
            Ok(v) if (-MAX_SAFE..=MAX_SAFE).contains(&v)
        ),
        _ => true,
    }
}

/// Whether a MySQL column has a binary string type (shown as text when valid UTF-8).
fn mysql_column_is_binary(row: &MySqlRow, i: usize) -> bool {
    matches!(
        row.column(i).type_info().name(),
        "BINARY" | "VARBINARY" | "TINYBLOB" | "BLOB" | "MEDIUMBLOB" | "LONGBLOB"
    )
}

/// Whether the value itself (not the declared column type) is a BLOB.
fn sqlite_value_is_blob(row: &SqliteRow, i: usize) -> bool {
    use sqlx::{Row as _, TypeInfo as _, ValueRef as _};
    row.try_get_raw(i)
        .map(|v| !v.is_null() && v.type_info().name() == "BLOB")
        .unwrap_or(false)
}

fn sqlite_value_to_json(row: &SqliteRow, i: usize) -> serde_json::Value {
    let type_name = row.column(i).type_info().name().to_string();
    match type_name.as_str() {
        "BOOLEAN" => {
            try_decode!(row, i, bool, |v: bool| serde_json::Value::Bool(v));
        }
        "INTEGER" | "INT" => {
            try_decode!(row, i, i64, json_i64);
        }
        "REAL" => {
            try_decode!(row, i, f64, json_number_f64);
        }
        "TEXT" | "DATE" | "DATETIME" | "TIME" => {
            try_decode!(row, i, String, |v: String| serde_json::Value::String(v));
        }
        "BLOB" => {
            try_decode!(row, i, Vec<u8>, bytes_to_json);
        }
        "NUMERIC" => {
            try_decode!(row, i, i64, json_i64);
            try_decode!(row, i, f64, json_number_f64);
        }
        _ => {}
    }
    // sqlite is dynamically typed, so the declared type and the actual value may not match
    try_decode!(row, i, i64, json_i64);
    try_decode!(row, i, f64, json_number_f64);
    decode_fallback!(row, i)
}

/// Decides the value to show as the "active schema" from the connection config's `schema`.
///
/// Only redis is handled differently. connect in `engines/redis.rs` trims schema before
/// looking at it, so **both unset and whitespace-only connect to database 0**. Unless both are
/// normalized to `Some("0")` here, the Database dropdown ends up "matching none of the
/// options", leaving a mismatch where the leading 0 appears selected on screen but the
/// app state is empty (CYBERNEURA-DEV-408).
pub fn resolve_active_schema(engine: &str, schema: Option<&str>) -> Option<String> {
    let is_redis = matches!(parse_engine(engine), Ok(Engine::Redis));
    match schema {
        Some(s) if !(is_redis && s.trim().is_empty()) => Some(s.to_string()),
        _ if is_redis => Some("0".to_string()),
        _ => None,
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn resolve_active_schema_keeps_explicit_values() {
        assert_eq!(
            super::resolve_active_schema("redis", Some("3")),
            Some("3".to_string())
        );
        assert_eq!(
            super::resolve_active_schema("postgres", Some("public")),
            Some("public".to_string())
        );
    }

    #[test]
    fn resolve_active_schema_defaults_redis_to_zero() {
        // Unset, empty and whitespace-only all make connect use database 0,
        // so treat them the same.
        for schema in [None, Some(""), Some("   ")] {
            assert_eq!(
                super::resolve_active_schema("redis", schema),
                Some("0".to_string()),
                "schema={schema:?}"
            );
        }
        // The same goes for aliases
        assert_eq!(
            super::resolve_active_schema("valkey", Some("")),
            Some("0".to_string())
        );
    }

    #[test]
    fn resolve_active_schema_leaves_other_engines_untouched() {
        assert_eq!(super::resolve_active_schema("postgres", None), None);
        // Except for redis, return an empty string as is (this normalization is redis-specific)
        assert_eq!(
            super::resolve_active_schema("postgres", Some("")),
            Some(String::new())
        );
    }

    use super::*;

    #[tokio::test]
    async fn test_pool_knows_the_database_it_connects_to() {
        let mysql = |options: MySqlConnectOptions| {
            DbPool::MySql(MySqlPoolOptions::new().connect_lazy_with(options))
        };
        let postgres = |options: PgConnectOptions| {
            DbPool::Postgres(PgPoolOptions::new().connect_lazy_with(options))
        };
        for pool in [
            mysql(MySqlConnectOptions::new().database("app")),
            postgres(PgConnectOptions::new().database("app")),
        ] {
            assert!(!pool.is_of_another_database(Some("app")));
            assert!(pool.is_of_another_database(Some("other")));
            assert!(!pool.is_of_another_database(None));
        }
        // Connected without a database, before one was selected
        assert!(mysql(MySqlConnectOptions::new()).is_of_another_database(Some("app")));

        // Redis: the database number of the client
        let redis_db = |db: i64| {
            use redis::IntoConnectionInfo;
            let info = "redis://127.0.0.1:6379/"
                .into_connection_info()
                .unwrap()
                .set_redis_settings(redis::RedisConnectionInfo::default().set_db(db));
            DbPool::Redis(redis::Client::open(info).unwrap())
        };
        assert!(!redis_db(3).is_of_another_database(Some("3")));
        assert!(redis_db(3).is_of_another_database(Some("0")));
        assert!(!redis_db(0).is_of_another_database(Some("0")));
    }

    #[test]
    fn test_leading_keyword() {
        assert_eq!(leading_keyword("SELECT 1"), "select");
        assert_eq!(leading_keyword("  \n\t select 1"), "select");
        assert_eq!(leading_keyword("-- comment\nSELECT 1"), "select");
        assert_eq!(leading_keyword("/* c1 */ /* c2 */ UPDATE t SET a=1"), "update");
        assert_eq!(leading_keyword("# mysql comment\nSHOW TABLES"), "show");
        assert_eq!(leading_keyword(""), "");
        assert_eq!(leading_keyword("-- only comment"), "");
    }

    #[test]
    fn test_is_fetch_statement() {
        assert!(is_fetch_statement("SELECT * FROM t"));
        assert!(is_fetch_statement("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(is_fetch_statement("SHOW TABLES"));
        assert!(is_fetch_statement("EXPLAIN SELECT 1"));
        assert!(is_fetch_statement("PRAGMA table_info(t)"));
        assert!(!is_fetch_statement("INSERT INTO t VALUES (1)"));
        assert!(!is_fetch_statement("UPDATE t SET a = 1"));
        assert!(!is_fetch_statement("DELETE FROM t"));
        assert!(!is_fetch_statement("CREATE TABLE t (a int)"));
    }

    #[test]
    fn test_agent_rejection_reason() {
        let f = |s: &str| agent_rejection_reason(s, Engine::Sqlite);
        // Read statements pass
        assert!(f("SELECT * FROM t").is_none());
        assert!(f("WITH x AS (SELECT 1) SELECT * FROM x").is_none());
        assert!(f("EXPLAIN SELECT 1").is_none());
        assert!(f("SHOW TABLES").is_none());
        // A single trailing semicolon is not multiple statements
        assert!(f("SELECT 1;").is_none());
        assert!(f("SELECT 1;  ").is_none());
        // CALL (a stored procedure can run DML inside) is rejected by the readonly guard too
        // (CYBERNEURA-DEV-1519); DuckDB's CALL runs table functions and stays allowed there
        assert!(!is_readonly_allowed("CALL do_something()", Engine::MySql));
        assert!(!is_readonly_allowed("CALL do_something()", Engine::Postgres));
        assert!(is_readonly_allowed("CALL pragma_table_info('t')", Engine::DuckDb));
        assert!(f("CALL do_something()").is_some());
        // The readonly guard also lets read-form PRAGMA through, but the agent does not need it
        assert!(is_readonly_allowed("PRAGMA user_version", Engine::Sqlite));
        assert!(f("PRAGMA user_version").is_some());
        // Write statements are rejected, of course
        assert!(f("UPDATE t SET a = 1").is_some());
        assert!(f("DROP TABLE t").is_some());
        // Multiple statements are rejected even if the first one is a read
        assert!(f("SELECT 1; DELETE FROM t").is_some());
        // EXPLAIN ANALYZE executes the target statement, so it is rejected. In particular,
        // EXPLAIN (ANALYZE) CREATE TABLE ... AS SELECT contains neither a DML word nor INTO,
        // so it passes is_readonly_allowed
        assert!(is_readonly_allowed(
            "EXPLAIN (ANALYZE) CREATE TABLE agent_tmp AS SELECT 1",
            Engine::Postgres
        ));
        assert!(agent_rejection_reason(
            "EXPLAIN (ANALYZE) CREATE TABLE agent_tmp AS SELECT 1",
            Engine::Postgres
        )
        .is_some());
        assert!(agent_rejection_reason("EXPLAIN ANALYZE SELECT 1", Engine::Postgres).is_some());
        // EXPLAIN without ANALYZE does not execute, so it is allowed
        assert!(agent_rejection_reason("EXPLAIN SELECT 1", Engine::Postgres).is_none());
        // A semicolon inside a literal is not multiple statements
        assert!(f("SELECT 'a; b' FROM t").is_none());
    }

    #[test]
    fn test_contains_multiple_statements() {
        let f = |s: &str| contains_multiple_statements(s, Engine::Sqlite);
        // One statement (with or without a trailing semicolon)
        assert!(!f("SELECT 1"));
        assert!(!f("SELECT 1;"));
        assert!(!f("SELECT 1;  "));
        assert!(!f("SELECT 1;\n"));
        // Multiple statements
        assert!(f("SELECT 1; DELETE FROM t"));
        assert!(f("SELECT 1; DELETE FROM t;"));
        assert!(f("UPDATE t SET x = 1 WHERE id = 1; DROP TABLE t;"));
        // Does not react to semicolons inside literals and comments
        assert!(!f("SELECT 'a; b' FROM t"));
        assert!(!f("SELECT 1 -- ; not a statement"));
        assert!(!f("/* ; */ SELECT 1"));
        // The contents of dollar quoting (Postgres) are also removed from cleaned
        assert!(!contains_multiple_statements(
            "SELECT $$a; b$$",
            Engine::Postgres
        ));
    }

    /// MySQL's `--` is a line comment only when immediately followed by whitespace.
    /// If this were treated like other dialects, the second statement of `SELECT 1--1; DROP TABLE t;`
    /// would vanish as a comment and slip past both the multi-statement check and the guards.
    #[test]
    fn test_mysql_dash_comment_requires_whitespace() {
        assert!(contains_multiple_statements(
            "SELECT 1--1; DROP TABLE t;",
            Engine::MySql
        ));
        // `--;` is also not followed by whitespace, so it is not a comment (safe side = detected as multiple statements)
        assert!(contains_multiple_statements(
            "SELECT 1 --; DROP TABLE t;",
            Engine::MySql
        ));
        // `--` followed by whitespace / at end of line is a comment as before
        assert!(!contains_multiple_statements(
            "SELECT 1 -- ; DROP TABLE t;",
            Engine::MySql
        ));
        assert!(!contains_multiple_statements("SELECT 1 --", Engine::MySql));
        assert!(is_readonly_allowed(
            "SELECT * FROM t -- delete\n",
            Engine::MySql
        ));
        // MySQL's # line comment works as before
        assert!(!contains_multiple_statements(
            "SELECT 1 # ; DROP TABLE t",
            Engine::MySql
        ));
        // Backslash escapes are not interpreted (see the comment on scan_sql).
        // On default-setting MySQL it is one statement, but in NO_BACKSLASH_ESCAPES environments
        // the second statement is executed, so lean toward rejection = the safe side
        assert!(contains_multiple_statements(
            r"SELECT 'a\'; DROP TABLE t; --'",
            Engine::MySql
        ));
        // Escaping by doubling is treated as one literal as before
        assert!(!contains_multiple_statements(
            "SELECT 'a''; still one literal'",
            Engine::MySql
        ));

        // In other dialects, `--` is a comment no matter what follows it
        assert!(!contains_multiple_statements(
            "SELECT 1--1; DROP TABLE t;",
            Engine::Postgres
        ));
        assert!(!contains_multiple_statements(
            "SELECT 1--1; DROP TABLE t;",
            Engine::Sqlite
        ));
    }

    /// MySQL executable comments (`/*! ... */`) are executed by the server as SQL,
    /// so dropping them as comments would hide them from the guards.
    #[test]
    fn test_mysql_executable_comments_are_code() {
        // The second statement of multiple statements cannot be hidden in an executable comment
        assert!(contains_multiple_statements(
            "UPDATE t SET x=1 WHERE id=1; /*! DROP TABLE t */",
            Engine::MySql
        ));
        // Picked up as a dangerous statement even if it starts with an executable comment (leading_keyword
        // does not receive a dialect and so returns empty, but dangerous_reason fills in from cleaned)
        assert_eq!(leading_keyword("/*! DROP TABLE t */"), "");
        assert!(dangerous_reason("/*! DROP TABLE t */", Engine::MySql).is_some());
        assert!(dangerous_reason("/*!50110 TRUNCATE TABLE t */", Engine::MySql).is_some());
        assert!(!is_readonly_allowed("/*! DELETE FROM t */", Engine::MySql));
        assert!(!is_readonly_allowed(
            "WITH x AS (SELECT 1) /*! DELETE FROM t */",
            Engine::MySql
        ));
        // Normal block comments are dropped as comments as before
        assert_eq!(leading_keyword("/* c */ SELECT 1"), "select");
        assert!(!contains_multiple_statements(
            "SELECT 1 /* ; DROP TABLE t */",
            Engine::MySql
        ));
        assert!(dangerous_reason("SELECT 1 /* DROP TABLE t */", Engine::MySql).is_none());
        // scan_sql treats executable comments as such only for MySQL, so in other dialects it is a comment as before.
        // Conversely, if leading_keyword were made dialect-independent and executable-comment-aware,
        // in other dialects the head of `/*! SELECT 1 */ DROP TABLE t` would be misread as select
        // and the DROP missed, so the common parser is left unchanged
        assert!(!contains_multiple_statements(
            "UPDATE t SET x=1 WHERE id=1; /*! DROP TABLE t */",
            Engine::Postgres
        ));
        assert_eq!(leading_keyword("/*! SELECT 1 */ DROP TABLE t"), "drop");
        assert!(dangerous_reason("/*! SELECT 1 */ DROP TABLE t", Engine::Sqlite).is_some());
        assert!(dangerous_reason("/*! SELECT 1 */ DROP TABLE t", Engine::Postgres).is_some());
        assert!(!is_readonly_allowed(
            "/*! SELECT 1 */ DROP TABLE t",
            Engine::Sqlite
        ));
        // Comment-only input is out of scope as before
        assert!(dangerous_reason("-- only comment", Engine::MySql).is_none());
        assert!(dangerous_reason("/* just a comment */", Engine::Postgres).is_none());
        // A LIMIT inside an executable comment is also visible, so no auto LIMIT is added
        assert!(!should_auto_limit(
            "SELECT * FROM t /*! LIMIT 5 */",
            Engine::MySql
        ));
    }

    /// Multiple statements must not be able to slip past the guards.
    ///
    /// is_readonly_allowed / dangerous_reason only look at the leading keyword, so
    /// these statements are judged "allowed" on their own. On connections where a guard is enabled,
    /// run_query_on / run_statements prevent this by rejecting at the multiple-statement stage.
    #[test]
    fn test_multi_statement_bypasses_keyword_guards() {
        // The readonly guard lets it pass because the first statement is a SELECT
        assert!(is_readonly_allowed(
            "SELECT 1; DELETE FROM t;",
            Engine::Sqlite
        ));
        assert!(contains_multiple_statements(
            "SELECT 1; DELETE FROM t;",
            Engine::Sqlite
        ));

        // The dangerous-statement guard lets it pass because the first statement has a WHERE
        assert!(dangerous_reason(
            "UPDATE t SET x = 1 WHERE id = 1; DROP TABLE t;",
            Engine::Sqlite
        )
        .is_none());
        assert!(contains_multiple_statements(
            "UPDATE t SET x = 1 WHERE id = 1; DROP TABLE t;",
            Engine::Sqlite
        ));

        // EXPLAIN only applies to the first statement, so reject at build time
        assert!(build_explain_sql("sqlite", "SELECT 1; DROP TABLE t;").is_err());
        assert!(build_explain_sql("sqlite", "SELECT 1;").is_ok());
    }

    #[test]
    fn test_is_readonly_allowed() {
        let f = |s: &str| is_readonly_allowed(s, Engine::Sqlite);
        // Read statements are allowed
        assert!(f("SELECT * FROM t"));
        assert!(f("WITH x AS (SELECT 1) SELECT * FROM x"));
        assert!(f("EXPLAIN SELECT 1"));
        assert!(f("SHOW TABLES"));
        assert!(f("PRAGMA table_info(t)"));
        // Read-form PRAGMA is allowed
        assert!(f("PRAGMA user_version"));
        assert!(f("PRAGMA journal_mode"));
        assert!(f("PRAGMA main.table_info(t)"));
        assert!(f("PRAGMA index_list('t')"));
        // The call form assigns too (CYBERNEURA-DEV-1519)
        assert!(!f("PRAGMA user_version(5)"));
        assert!(!f("PRAGMA journal_mode(WAL)"));
        assert!(!f("PRAGMA query_only(0)"));
        assert!(!f("PRAGMA main.foreign_keys (0)"));
        // SQLite applies some PRAGMAs while preparing EXPLAIN
        assert!(!f("EXPLAIN PRAGMA cache_size = 1"));
        assert!(!f("EXPLAIN QUERY PLAN PRAGMA journal_mode(WAL)"));
        assert!(f("EXPLAIN PRAGMA table_info(t)"));
        assert!(f("EXPLAIN QUERY PLAN SELECT * FROM t WHERE a = 1"));
        // WITH ... SELECT INTO creates a table (PostgreSQL)
        assert!(!is_readonly_allowed(
            "WITH x AS (SELECT 1) SELECT * INTO new_table FROM x",
            Engine::Postgres
        ));
        // MariaDB executable comments are read as code (CYBERNEURA-DEV-1519)
        assert!(!is_readonly_allowed(
            "SELECT * FROM t /*M! INTO OUTFILE '/tmp/x' */",
            Engine::MySql
        ));
        assert!(!is_readonly_allowed(
            "SELECT * FROM t /*M!100100 INTO OUTFILE '/tmp/x' */",
            Engine::MySql
        ));
        // A plain comment that only mentions INTO is still a comment
        assert!(is_readonly_allowed("SELECT * FROM t /* M! into */", Engine::MySql));
        // Assignment-form PRAGMA (modifies the DB) is rejected
        assert!(!f("PRAGMA user_version = 1"));
        assert!(!f("PRAGMA journal_mode = WAL"));
        assert!(!f("PRAGMA foreign_keys=ON"));
        // Write statements are rejected
        assert!(!f("UPDATE t SET a = 1"));
        assert!(!f("INSERT INTO t VALUES (1)"));
        assert!(!f("DROP TABLE t"));
        // DML with CTE is rejected even if it starts with with
        assert!(!f("WITH old AS (SELECT id FROM t) DELETE FROM t WHERE id IN (SELECT id FROM old)"));
        assert!(!f("WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x"));
        assert!(!f("WITH x AS (SELECT 1) UPDATE t SET a = 1"));
        assert!(!f("with x as (select 1)\nmerge into t using x on true"));
        // SELECT INTO (Postgres table creation / MySQL INTO OUTFILE) is rejected
        assert!(!is_readonly_allowed("SELECT * INTO new_table FROM t", Engine::Postgres));
        assert!(!is_readonly_allowed(
            "SELECT * FROM t INTO OUTFILE '/tmp/x'",
            Engine::MySql
        ));
        // Words inside literals are removed by scan_sql, so no false detection
        assert!(f("WITH x AS (SELECT 'delete') SELECT * FROM x"));
        assert!(f("SELECT 'into' FROM t"));
        // Word boundary: a partial match is not rejected
        assert!(f("WITH x AS (SELECT id FROM deleted_items) SELECT * FROM x"));
        assert!(f("SELECT * FROM intolerant"));
        // EXPLAIN ANALYZE is allowed if the target is SELECT-type
        assert!(is_readonly_allowed(
            "EXPLAIN (ANALYZE, BUFFERS) SELECT * FROM t",
            Engine::Postgres
        ));
        assert!(is_readonly_allowed(
            "EXPLAIN ANALYZE SELECT * FROM t",
            Engine::MySql
        ));
        // EXPLAIN ANALYZE actually executes the target DML, so it is rejected
        assert!(!is_readonly_allowed(
            "EXPLAIN ANALYZE DELETE FROM t",
            Engine::Postgres
        ));
        assert!(!is_readonly_allowed(
            "EXPLAIN (ANALYZE) UPDATE t SET a = 1",
            Engine::Postgres
        ));
        assert!(!is_readonly_allowed(
            "EXPLAIN ANALYZE INSERT INTO t VALUES (1)",
            Engine::Postgres
        ));
        assert!(!is_readonly_allowed(
            "explain analyze replace into t values (1)",
            Engine::MySql
        ));
        // EXPLAIN ANALYZE + SELECT INTO would run Postgres table creation or
        // the MySQL INTO OUTFILE file write, so it is rejected
        assert!(!is_readonly_allowed(
            "EXPLAIN (ANALYZE, BUFFERS) SELECT * INTO new_table FROM t",
            Engine::Postgres
        ));
        assert!(!is_readonly_allowed(
            "EXPLAIN ANALYZE SELECT * FROM t INTO OUTFILE '/tmp/x'",
            Engine::MySql
        ));
        // EXPLAIN without ANALYZE does not execute, so even DML is allowed
        assert!(is_readonly_allowed("EXPLAIN DELETE FROM t", Engine::Postgres));
        // No false detection for partial matches against table names or words inside literals
        assert!(is_readonly_allowed(
            "EXPLAIN ANALYZE SELECT * FROM delete_log",
            Engine::Postgres
        ));
        assert!(is_readonly_allowed(
            "EXPLAIN ANALYZE SELECT * FROM t WHERE op = 'delete'",
            Engine::Postgres
        ));
    }

    #[test]
    fn test_dangerous_reason() {
        let d = |s: &str| dangerous_reason(s, Engine::Sqlite).is_some();
        // UPDATE / DELETE without WHERE is dangerous
        assert!(d("UPDATE t SET a = 1"));
        assert!(d("DELETE FROM t"));
        assert!(d("delete from t"));
        // With WHERE it is safe
        assert!(!d("UPDATE t SET a = 1 WHERE id = 1"));
        assert!(!d("DELETE FROM t WHERE id = 1"));
        // Even with a leading comment, the decision is based on the leading keyword
        assert!(d("-- oops\nUPDATE t SET a = 1"));
        assert!(!d("/* c */ DELETE FROM t WHERE id = 1"));
        // DROP / TRUNCATE are always dangerous
        assert!(d("DROP TABLE t"));
        assert!(d("TRUNCATE TABLE t"));
        assert!(dangerous_reason("TRUNCATE t", Engine::Postgres).is_some());
        // Other statements (read statements, INSERT, DDL) are out of scope
        assert!(!d("SELECT * FROM t"));
        assert!(!d("INSERT INTO t VALUES (1)"));
        assert!(!d("CREATE TABLE t (id INTEGER)"));
        assert!(!d("ALTER TABLE t ADD COLUMN x TEXT"));
        // Does not react to where or drop in literals or column names (word boundary / literal removal)
        assert!(d("UPDATE t SET note = 'where is it'"));
        assert!(!d("UPDATE t SET a = 1 WHERE label = 'drop'"));
        // Stating the weakness: an all-rows UPDATE with where only inside a subquery is missed (falls to the allow side)
        assert!(!d("UPDATE t SET a = (SELECT max(b) FROM u WHERE u.id = 1)"));

        // DML without WHERE wrapped in a CTE (WITH) is also caught (Postgres)
        let p = |s: &str| dangerous_reason(s, Engine::Postgres).is_some();
        assert!(p("WITH d AS (DELETE FROM users RETURNING *) SELECT count(*) FROM d"));
        assert!(p("WITH x AS (SELECT 1) UPDATE t SET a = 1"));
        // If the DML inside the CTE has a WHERE, it is out of scope (scoped)
        assert!(!p("WITH d AS (DELETE FROM users WHERE id = 1 RETURNING *) SELECT count(*) FROM d"));
        // A pure read CTE is out of scope
        assert!(!p("WITH d AS (SELECT * FROM t) SELECT * FROM d"));
        assert!(!p("WITH d AS (SELECT deleted_at FROM t) SELECT * FROM d"));

        // EXPLAIN ANALYZE executes the target statement, so DML without WHERE inside it is caught
        assert!(p("EXPLAIN ANALYZE DELETE FROM users"));
        assert!(p("EXPLAIN (ANALYZE) UPDATE t SET a = 1"));
        assert!(dangerous_reason("EXPLAIN ANALYZE DELETE FROM users", Engine::MySql).is_some());
        // EXPLAIN without ANALYZE does not execute, so it is out of scope
        assert!(!p("EXPLAIN DELETE FROM users"));
        assert!(!p("EXPLAIN SELECT * FROM t"));
        // Even with EXPLAIN ANALYZE, it is out of scope if the inside is a read
        assert!(!p("EXPLAIN ANALYZE SELECT * FROM t"));

        // Public wrapper: an unknown engine is an error
        assert!(dangerous_statement_reason("mysql", "DROP TABLE t", true)
            .unwrap()
            .is_some());
        assert!(dangerous_statement_reason("mysql", "SELECT 1", true)
            .unwrap()
            .is_none());
        assert!(dangerous_statement_reason("bogus", "DROP TABLE t", true).is_err());
    }

    /// The rollback on a failed switch is a compare-and-swap,
    /// so a value changed by another path in the meantime is not rolled back.
    #[tokio::test]
    async fn test_rollback_schema_override_is_compare_and_swap() {
        let manager = DbManager::default();

        // Switch from the state where the original is None (config default) and fail -> cleared
        manager.set_schema_override("conn", "tried".to_string()).await.unwrap();
        assert!(manager.rollback_schema_override("conn", "tried", None).await);
        assert_eq!(manager.schema_override("conn").await, None);

        // Switch from the state where the original has a value and fail -> back to the original value
        manager.set_schema_override("conn", "before".to_string()).await.unwrap();
        manager.set_schema_override("conn", "tried".to_string()).await.unwrap();
        assert!(
            manager
                .rollback_schema_override("conn", "tried", Some("before".to_string()))
                .await
        );
        assert_eq!(
            manager.schema_override("conn").await,
            Some("before".to_string())
        );

        // If the user changed it to a different value during the switch, it is not rolled back
        manager.set_schema_override("conn", "tried".to_string()).await.unwrap();
        manager.set_schema_override("conn", "chosen".to_string()).await.unwrap();
        assert!(
            !manager
                .rollback_schema_override("conn", "tried", Some("before".to_string()))
                .await
        );
        assert_eq!(
            manager.schema_override("conn").await,
            Some("chosen".to_string())
        );
    }

    #[tokio::test]
    async fn test_disconnect_keeps_schema_override() {
        let manager = DbManager::default();
        // Even if disconnected with an active schema selected, the selection is kept
        // (so that the next reconnect uses the same schema).
        manager.set_schema_override("conn", "chosen".to_string()).await.unwrap();
        manager.disconnect("conn").await;
        assert_eq!(
            manager.schema_override("conn").await,
            Some("chosen".to_string())
        );
        // Disconnecting a nonexistent connection does not panic (safe no matter how many times it is called).
        manager.disconnect("no-such-conn").await;
        manager.disconnect("conn").await;
    }

    #[tokio::test]
    async fn test_reconnect_preserves_healthy_pool_and_schema_override() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("selected.db");
        std::fs::File::create(&path).unwrap();
        let server: ServerConfig =
            serde_yaml::from_str("{name: conn, engine: sqlite, schema: missing.db}").unwrap();
        let manager = DbManager::default();
        let config_epoch = manager.config_epoch().await;
        manager
            .set_schema_override(&server.name, path.to_str().unwrap().into())
            .await
            .unwrap();
        assert_eq!(
            manager.connection_status(&server.name, true).await,
            ConnectionStatus::Disconnected
        );
        assert!(!manager
            .reconnect(&server, ReconnectMode::CancelledWhileConnecting, config_epoch)
            .await
            .unwrap());
        assert!(manager.inner.lock().await.pools.is_empty());

        assert!(manager
            .reconnect(&server, ReconnectMode::AfterCancellation, config_epoch)
            .await
            .unwrap());
        assert_eq!(
            manager.connection_status(&server.name, true).await,
            ConnectionStatus::Connected
        );
        let generation = manager.inner.lock().await.generation(&server.name);
        assert!(!manager
            .reconnect(&server, ReconnectMode::AfterCancellation, config_epoch)
            .await
            .unwrap());
        assert_eq!(
            manager.inner.lock().await.generation(&server.name),
            generation
        );

        let transaction = manager.begin_transaction(&server).await.unwrap();
        assert!(!manager
            .reconnect(&server, ReconnectMode::AfterCancellation, config_epoch)
            .await
            .unwrap());
        assert_eq!(
            manager.transaction(&server.name).await.unwrap().id,
            transaction
        );
        manager
            .end_transaction(&server.name, transaction, false)
            .await
            .unwrap();

        assert!(manager
            .force_reconnect(&server, config_epoch, std::future::ready(()))
            .await
            .unwrap());
        assert_ne!(
            manager.inner.lock().await.generation(&server.name),
            generation
        );
        assert_eq!(
            manager.schema_override(&server.name).await.as_deref(),
            path.to_str()
        );

        let DbPool::Sqlite(pool) = manager.get_pool(&server).await.unwrap() else {
            panic!("expected a SQLite pool");
        };
        pool.close().await;
        assert_eq!(
            manager.connection_status(&server.name, true).await,
            ConnectionStatus::Disconnected
        );
        assert!(manager
            .reconnect(&server, ReconnectMode::AfterCancellation, config_epoch)
            .await
            .unwrap());
        let pool = manager.get_pool(&server).await.unwrap();
        assert!(run_query(&pool, "SELECT 1", 10, None, false, false)
            .await
            .is_ok());

        manager.reset().await;
        assert!(manager
            .force_reconnect(&server, config_epoch, std::future::ready(()))
            .await
            .is_err());
        assert!(manager
            .get_pool_for_epoch(&server, Some(config_epoch))
            .await
            .is_err());
        assert!(manager.inner.lock().await.pools.is_empty());
    }

    fn file_server(name: &str, engine: &str, path: &std::path::Path) -> ServerConfig {
        serde_yaml::from_str(&format!(
            "{{name: {name}, engine: {engine}, schema: {}}}",
            serde_json::to_string(&path.to_string_lossy()).unwrap()
        ))
        .unwrap()
    }

    /// Fails instead of hanging: everything here is about not waiting
    async fn soon<T>(what: &str, work: impl std::future::Future<Output = T>) -> T {
        tokio::time::timeout(std::time::Duration::from_secs(5), work)
            .await
            .unwrap_or_else(|_| panic!("{what} did not finish"))
    }

    /// The case that used to need an app restart: something else on the connection is stuck
    /// while connecting (an SSH agent prompt, a silent host) and holds the lock
    #[tokio::test]
    async fn test_force_reconnect_does_not_wait_for_a_stuck_attempt() {
        // Arrange
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        std::fs::File::create(&path).unwrap();
        let server = file_server("conn", "sqlite", &path);
        let manager = Arc::new(DbManager::default());
        let stuck = manager.session("conn");
        let _held = stuck.connecting.lock().await;
        let waiting = tokio::spawn({
            let (manager, server) = (manager.clone(), server.clone());
            async move { manager.get_pool(&server).await.map(|_| ()) }
        });
        tokio::task::yield_now().await;
        assert_eq!(
            manager.connection_status("conn", false).await,
            ConnectionStatus::Connecting
        );

        // Act
        let epoch = manager.config_epoch().await;
        let reconnected = soon(
            "the reconnect",
            manager.force_reconnect(&server, epoch, std::future::ready(())),
        )
        .await;

        // Assert: the caller queued behind the stuck attempt gets the new pool too
        assert!(reconnected.unwrap());
        soon("the waiting caller", waiting).await.unwrap().unwrap();
        assert_eq!(
            manager.connection_status("conn", false).await,
            ConnectionStatus::Connected
        );
    }

    #[tokio::test]
    async fn test_force_reconnect_ends_work_that_never_answers() {
        // Arrange: a catalog request that never returns, and a statement holding a transaction
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.db");
        std::fs::File::create(&path).unwrap();
        let server = file_server("conn", "sqlite", &path);
        let manager = Arc::new(DbManager::default());
        let id = manager.begin_transaction(&server).await.unwrap();
        let tx = manager.transaction("conn").await.unwrap();
        let _statement = tx.conn.lock().await;
        let catalog = tokio::spawn({
            let (manager, server) = (manager.clone(), server.clone());
            async move {
                manager
                    .with_pool(&server, PasswordRetry::Idempotent, |_| {
                        std::future::pending::<Result<(), AppError>>()
                    })
                    .await
            }
        });
        let commit = tokio::spawn({
            let manager = manager.clone();
            async move { manager.end_transaction("conn", id, true).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        // Act: the cancel of the old queries never answers either
        let epoch = manager.config_epoch().await;
        let reconnected = soon(
            "the reconnect",
            manager.force_reconnect(&server, epoch, std::future::pending()),
        )
        .await;

        // Assert
        assert!(reconnected.unwrap());
        assert!(matches!(
            soon("the catalog request", catalog).await.unwrap(),
            Err(AppError::ConnectionReset)
        ));
        assert!(matches!(
            soon("the commit", commit).await.unwrap(),
            Err(AppError::ConnectionReset)
        ));
        assert!(!manager.transaction_ending());
        assert!(manager.transaction("conn").await.is_none());
        let pool = manager.get_pool(&server).await.unwrap();
        assert!(run_query(&pool, "SELECT 1", 10, None, false, false).await.is_ok());
    }

    /// Reconnect can be pressed again while a reconnect hangs; the newer one takes over
    #[tokio::test]
    async fn test_force_reconnect_replaces_a_hanging_reconnect() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let server: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: conn, engine: mysql, host: 127.0.0.1, port: {port}, ssl_mode: disable}}"
        ))
        .unwrap();
        let manager = Arc::new(DbManager::default());
        let press = || {
            let (manager, server) = (manager.clone(), server.clone());
            tokio::spawn(async move {
                manager.force_reconnect(&server, 0, std::future::ready(())).await
            })
        };

        let first = press();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!first.is_finished());
        let second = press();

        assert!(!soon("the first reconnect", first).await.unwrap().unwrap());
        second.abort();
        accept.abort();
    }

    /// DuckDB statements run on a blocking thread that dropping the future does not stop. The
    /// file must be closed before it is opened again
    #[tokio::test]
    async fn test_force_reconnect_interrupts_duckdb() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.duckdb");
        drop(duckdb::Connection::open(&path).unwrap());
        let server = file_server("conn", "duckdb", &path);
        let manager = Arc::new(DbManager::default());
        let cancels = Arc::new(CancelRegistry::default());
        let query = tokio::spawn({
            let (manager, server, cancels) = (manager.clone(), server.clone(), cancels.clone());
            async move {
                manager
                    .with_pool(&server, PasswordRetry::BeforeStatement, |pool| {
                        let cancels = cancels.clone();
                        async move {
                            run_query_cancellable(
                                &pool,
                                &cancels,
                                "conn",
                                "SELECT sum(a.range * b.range) FROM range(10000000) a, range(10000000) b",
                                10,
                                None,
                                ReadonlyGuard::Off,
                                false,
                            )
                            .await
                        }
                    })
                    .await
            }
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(cancels.is_running("conn"));

        let reconnected = soon(
            "the reconnect",
            manager.force_reconnect(&server, 0, cancels.stop_all("conn")),
        )
        .await;

        assert!(reconnected.unwrap());
        assert!(soon("the query", query).await.unwrap().is_err());
        let pool = manager.get_pool(&server).await.unwrap();
        run_query_cancellable(
            &pool, &cancels, "conn", "SELECT 1", 10, None, ReadonlyGuard::Off, false,
        )
        .await
        .unwrap();
    }

    /// While something still has the DuckDB file open, neither a second Reconnect nor another
    /// caller may open it again
    #[tokio::test]
    async fn test_duckdb_file_is_never_opened_twice() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.duckdb");
        drop(duckdb::Connection::open(&path).unwrap());
        let server = file_server("conn", "duckdb", &path);
        let manager = Arc::new(DbManager::default());
        // Stands in for a statement on a blocking thread that is slow to stop
        let old = manager.get_pool(&server).await.unwrap();
        let press = || {
            let (manager, server) = (manager.clone(), server.clone());
            tokio::spawn(async move {
                manager.force_reconnect(&server, 0, std::future::ready(())).await
            })
        };

        let first = press();
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let second = press();
        assert!(!soon("the first reconnect", first).await.unwrap().unwrap());
        let other = tokio::spawn({
            let (manager, server) = (manager.clone(), server.clone());
            async move { manager.get_pool(&server).await.map(|_| ()) }
        });
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!second.is_finished());
        assert!(!other.is_finished());

        drop(old);
        assert!(soon("the second reconnect", second).await.unwrap().unwrap());
        soon("the other caller", other).await.unwrap().unwrap();
    }

    /// Runs only with QUERYFOLIO_TEST_MYSQL_URL. A proxy stands in for an SSH tunnel: `silent`
    /// makes the open connections stop answering without closing them, as after a sleep or a
    /// network change
    #[tokio::test]
    async fn test_force_reconnect_against_mysql() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") else {
            return;
        };
        // Arrange
        let options: sqlx::mysql::MySqlConnectOptions = url.parse().unwrap();
        let url = tauri::Url::parse(&url).unwrap();
        let target = (url.host_str().unwrap().to_string(), url.port().unwrap_or(3306));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let (silence, silent) = tokio::sync::watch::channel(0u32);
        let proxy = tokio::spawn(async move {
            while let Ok((mut client, _)) = listener.accept().await {
                let (target, mut silent) = (target.clone(), silent.clone());
                silent.mark_unchanged();
                tokio::spawn(async move {
                    let mut server = tokio::net::TcpStream::connect(target).await.unwrap();
                    tokio::select! {
                        _ = tokio::io::copy_bidirectional(&mut client, &mut server) => {}
                        _ = silent.changed() => std::future::pending::<()>().await,
                    }
                });
            }
        });
        let server: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: conn, engine: mysql, host: 127.0.0.1, port: {port}, user: {}, password: {}}}",
            url.username(),
            url.password().unwrap_or("")
        ))
        .unwrap();
        let manager = Arc::new(DbManager::default());
        let cancels = Arc::new(CancelRegistry::default());
        let run = |sql: &'static str| {
            let (manager, server, cancels) = (manager.clone(), server.clone(), cancels.clone());
            async move {
                manager
                    .with_pool(&server, PasswordRetry::BeforeStatement, |pool| {
                        let cancels = cancels.clone();
                        async move {
                            run_query_cancellable(
                                &pool, &cancels, "conn", sql, 10, None, ReadonlyGuard::Off, false,
                            )
                            .await
                        }
                    })
                    .await
            }
        };
        let admin = sqlx::MySqlPool::connect_with(options).await.unwrap();
        let sleeping = || async {
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM information_schema.processlist \
                 WHERE info LIKE 'SELECT SLEEP(61)%'",
            )
            .fetch_one(&admin)
            .await
            .unwrap()
        };

        // Act / Assert: a running query is stopped on the server as well
        let slow = tokio::spawn(run("SELECT SLEEP(61)"));
        tokio::time::sleep(std::time::Duration::from_millis(700)).await;
        assert_eq!(sleeping().await, 1);
        let force = || manager.force_reconnect(&server, 0, cancels.stop_all("conn"));
        assert!(soon("the reconnect", force()).await.unwrap());
        assert!(soon("the query", slow).await.unwrap().is_err());
        soon("the KILL QUERY", async {
            while sleeping().await > 0 {
                tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            }
        })
        .await;
        assert!(soon("a query", run("SELECT 1")).await.is_ok());

        // Act / Assert: the open connections go silent, and a query hangs on them
        // (first let the query's connection go back to the pool, or the next query opens a new one)
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        silence.send_modify(|n| *n += 1);
        let hung = tokio::spawn(run("SELECT 2"));
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        assert!(!hung.is_finished());
        assert!(soon("the reconnect", force()).await.unwrap());
        assert!(soon("the hung query", hung).await.unwrap().is_err());
        assert!(soon("a query", run("SELECT 3")).await.is_ok());
        proxy.abort();
    }

    /// Copy / Export and the AI chat register under a key derived from the connection's name
    #[tokio::test]
    async fn test_stop_all_covers_derived_keys_of_the_connection_only() {
        let cancels = CancelRegistry::default();
        let register = |key: &str| {
            cancels.register(key, CancelTarget::Sqlite, Arc::new(AtomicBool::new(false)))
        };
        let (own, export, other) =
            (register("a"), register("a\u{1}full-fetch"), register("ab"));

        cancels.stop_all("a").await;

        assert!(own.was_cancelled());
        assert!(export.was_cancelled());
        assert!(!other.was_cancelled());
    }

    /// A connection that is still connecting (here: a server that accepts TCP but
    /// never answers the handshake) must not block other connections. Establishing
    /// a pool used to hold the manager-wide lock, so every other connection's
    /// queries waited until the slow one connected or timed out.
    #[tokio::test]
    async fn test_slow_connect_does_not_block_other_connections() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let accept = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((socket, _)) = listener.accept().await {
                held.push(socket);
            }
        });
        let slow: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: slow, engine: postgres, host: 127.0.0.1, port: {port}, ssl_mode: disable}}"
        ))
        .unwrap();

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fast.db");
        std::fs::File::create(&path).unwrap();
        let fast: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: fast, engine: sqlite, schema: {}}}",
            serde_json::to_string(&path.to_string_lossy()).unwrap()
        ))
        .unwrap();

        let manager = Arc::new(DbManager::default());
        let slow_task = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.get_pool(&slow).await.map(|_| ()) })
        };
        // Let the slow connection start connecting first
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!slow_task.is_finished());
        assert_eq!(
            manager.connection_status("slow", true).await,
            ConnectionStatus::Connecting
        );

        let pool = tokio::time::timeout(std::time::Duration::from_secs(5), manager.get_pool(&fast))
            .await
            .expect("the fast connection waited for the slow one")
            .unwrap();
        let result = run_query(&pool, "SELECT 1 AS one", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 1);
        assert!(!slow_task.is_finished());

        slow_task.abort();
        let _ = slow_task.await;
        assert_eq!(
            manager.connection_status("slow", true).await,
            ConnectionStatus::Disconnected
        );
        accept.abort();
    }

    /// What get_pool does when the state changes while it is connecting.
    #[test]
    fn test_still_current_distinguishes_reset_from_disconnect() {
        let mut inner = DbManagerInner::default();
        let generation = inner.generation("conn");
        assert!(inner.still_current("conn", generation).unwrap());

        // Another connection changing does not invalidate this one
        inner.bump_generation("other");
        assert!(inner.still_current("conn", generation).unwrap());

        // Disconnect / schema switch of this connection: retry from the current state
        inner.bump_generation("conn");
        assert!(!inner.still_current("conn", generation).unwrap());

        // Config reload: the caller's ServerConfig may be stale, so it is an error
        // (retrying would cache a pool built from the old config)
        let generation = inner.generation("conn");
        inner.reset_epoch += 1;
        assert!(inner.still_current("conn", generation).is_err());
    }

    /// A caller queued behind another connect of the same connection must not
    /// cache its (stale) config when a reload happens while it waits.
    #[tokio::test]
    async fn test_reload_while_waiting_for_connect_lock_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("queued.db");
        std::fs::File::create(&path).unwrap();
        let server: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: queued, engine: sqlite, schema: {}}}",
            serde_json::to_string(&path.to_string_lossy()).unwrap()
        ))
        .unwrap();
        let manager = Arc::new(DbManager::default());
        // Stand in for another caller that is connecting
        let session = manager.session("queued");
        let held = session.connecting.lock().await;
        let queued = {
            let manager = manager.clone();
            tokio::spawn(async move { manager.get_pool(&server).await.map(|_| ()) })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        manager.reset().await;
        drop(held);
        assert!(queued.await.unwrap().is_err());
        assert!(manager.inner.lock().await.pools.is_empty());
    }

    /// Concurrent get_pool calls for the same connection share one pool
    /// (the per-connection lock prevents establishing it twice).
    #[tokio::test]
    async fn test_concurrent_get_pool_creates_one_pool() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("shared.db");
        std::fs::File::create(&path).unwrap();
        let server: ServerConfig = serde_yaml::from_str(&format!(
            "{{name: shared, engine: sqlite, schema: {}}}",
            serde_json::to_string(&path.to_string_lossy()).unwrap()
        ))
        .unwrap();
        let manager = DbManager::default();
        let (a, b) = tokio::join!(manager.get_pool(&server), manager.get_pool(&server));
        match (a.unwrap(), b.unwrap()) {
            (DbPool::Sqlite(a), DbPool::Sqlite(b)) => {
                // Both handles refer to the same pool: closing one closes the other
                a.close().await;
                assert!(b.is_closed());
            }
            _ => panic!("expected sqlite pools"),
        }
    }

    #[tokio::test]
    async fn test_run_query_sqlite_dangerous_guard() {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlx::sqlite::SqliteConnectOptions::new().in_memory(true))
            .await
            .unwrap();
        let pool = DbPool::Sqlite(pool);

        // Setup (write freely with allow_dangerous=true)
        run_query(
            &pool,
            "CREATE TABLE t (id INTEGER, name TEXT)",
            10,
            None,
            false,
            true,
        )
        .await
        .unwrap();
        run_query(
            &pool,
            "INSERT INTO t VALUES (1, 'alice'), (2, 'bob')",
            10,
            None,
            false,
            true,
        )
        .await
        .unwrap();

        // allow_dangerous=false: dangerous statements are rejected and the data is untouched
        for sql in ["UPDATE t SET name = 'x'", "DELETE FROM t", "DROP TABLE t"] {
            let err = run_query(&pool, sql, 10, None, false, false)
                .await
                .unwrap_err();
            let message = err.to_string();
            assert!(
                message.contains("allow_dangerous_statements")
                    && message.contains("not executed"),
                "unexpected error for {sql}: {message}"
            );
        }
        let result = run_query(&pool, "SELECT count(*) FROM t", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!(2));

        // UPDATE / DELETE with WHERE can run even with allow_dangerous=false
        run_query(
            &pool,
            "UPDATE t SET name = 'x' WHERE id = 1",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();

        // With allow_dangerous=true, dangerous statements can run too
        run_query(&pool, "DELETE FROM t", 10, None, false, true)
            .await
            .unwrap();
        let result = run_query(&pool, "SELECT count(*) FROM t", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!(0));

        // The marker lifts neither the read-only guard nor the multi-statement guard
        let marked = "-- @allow_dangerous_statements\nDROP TABLE t";
        assert!(matches!(
            run_query(&pool, marked, 10, None, true, false).await,
            Err(AppError::Readonly(_))
        ));
        assert!(matches!(
            run_query(&pool, &format!("{marked}; DROP TABLE t"), 10, None, false, false).await,
            Err(AppError::Readonly(_))
        ));
        run_query(&pool, "SELECT * FROM t", 10, None, false, false)
            .await
            .unwrap();
        // With Writable on it runs, without allow_dangerous_statements on the connection
        run_query(&pool, marked, 10, None, false, false)
            .await
            .unwrap();
        assert!(run_query(&pool, "SELECT * FROM t", 10, None, false, false)
            .await
            .is_err());
    }

    #[test]
    fn test_has_allow_dangerous_marker() {
        for sql in [
            "-- @allow_dangerous_statements\nDROP TABLE t",
            "\n  --\t@allow_dangerous_statements \r\n-- note\nDROP TABLE t",
            "-- note\n--\n-- @allow_dangerous_statements\nDROP TABLE t",
        ] {
            assert!(has_allow_dangerous_marker(sql), "{sql}");
        }
        for sql in [
            "DROP TABLE t",
            "DROP TABLE t -- @allow_dangerous_statements",
            "DROP TABLE t;\n-- @allow_dangerous_statements\nSELECT 1",
            "--@allow_dangerous_statements\nDROP TABLE t",
            "-- do not use @allow_dangerous_statements\nDROP TABLE t",
            "-- @allow_dangerous_statements: false\nDROP TABLE t",
            "/*\n-- @allow_dangerous_statements\n*/ DROP TABLE t",
            // Another comment or a blank line in between: the marker belongs to something else
            "--\n-- @allow_dangerous_statements\n# note\n\nDROP TABLE t",
            "-- @allow_dangerous_statements\n--\n/* note */\n\nDROP TABLE t",
            "-- @allow_dangerous_statements\n\nDROP TABLE t",
            "-- @allow_dangerous_statements\n--\n\n-- other section\n\nDROP TABLE t",
            "--\n-- Script\n-- @allow_dangerous_statements\n--\r\n\r\nDROP TABLE t",
        ] {
            assert!(!has_allow_dangerous_marker(sql), "{sql}");
        }
    }

    #[test]
    fn test_dangerous_statement_reason_without_the_setting() {
        let marked = "-- @allow_dangerous_statements\nDROP TABLE t";
        let asks = |engine: &str, sql: &str| {
            dangerous_statement_reason(engine, sql, false)
                .unwrap()
                .is_some()
        };
        // Everything the guard lets through on the marker has to be asked about
        for engine in ["mysql", "postgres", "sqlite", "duckdb", "mssql", "dynamodb"] {
            assert!(asks(engine, marked), "{engine}");
        }
        // Refused by a guard anyway, or nothing dangerous
        assert!(!asks("mysql", "DROP TABLE t"));
        assert!(!asks("mysql", &format!("{marked}; SELECT 1")));
        assert!(!asks("mysql", "-- @allow_dangerous_statements\nSELECT 1"));
        assert!(!asks("redis", "FLUSHALL"));
    }

    #[test]
    fn test_build_explain_sql() {
        // Per-engine prefix
        assert_eq!(
            build_explain_sql("postgres", "SELECT * FROM t").unwrap(),
            "EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)\nSELECT * FROM t"
        );
        assert_eq!(
            build_explain_sql("mysql", "SELECT * FROM t").unwrap(),
            "EXPLAIN FORMAT=JSON\nSELECT * FROM t"
        );
        assert_eq!(
            build_explain_sql("sqlite", "SELECT * FROM t").unwrap(),
            "EXPLAIN QUERY PLAN\nSELECT * FROM t"
        );
        // Alternative spellings of engine names
        assert!(build_explain_sql("PostgreSQL", "SELECT 1").is_ok());
        assert!(build_explain_sql("mariadb", "SELECT 1").is_ok());
        // WITH (CTE) and a leading comment are also targeted
        assert!(build_explain_sql("sqlite", "WITH x AS (SELECT 1) SELECT * FROM x").is_ok());
        assert!(build_explain_sql("sqlite", "-- note\nSELECT 1").is_ok());
        // Anything other than SELECT / WITH is rejected (because EXPLAIN ANALYZE would execute the DML)
        assert!(build_explain_sql("postgres", "UPDATE t SET a = 1").is_err());
        assert!(build_explain_sql("postgres", "DELETE FROM t").is_err());
        assert!(build_explain_sql("mysql", "SHOW TABLES").is_err());
        assert!(build_explain_sql("sqlite", "").is_err());
        // Statements that start with SELECT / WITH but may write are rejected
        // (because Postgres's EXPLAIN ANALYZE would actually execute them)
        assert!(build_explain_sql("postgres", "SELECT * INTO new_table FROM t").is_err());
        assert!(
            build_explain_sql("mysql", "SELECT * FROM t INTO OUTFILE '/tmp/x'").is_err()
        );
        assert!(build_explain_sql(
            "postgres",
            "WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x"
        )
        .is_err());
        // into / delete inside literals are not falsely detected
        assert!(build_explain_sql("postgres", "SELECT 'into' FROM t").is_ok());
        assert!(
            build_explain_sql("postgres", "WITH x AS (SELECT 'delete') SELECT * FROM x").is_ok()
        );
        // Meta commands are also out of scope
        assert!(build_explain_sql("sqlite", "\\dt").is_err());
        // An unknown engine is an error
        assert!(build_explain_sql("oracle", "SELECT 1").is_err());
    }

    #[test]
    fn test_json_64bit_precision() {
        // Within the JS safe integer range, it stays a number
        assert_eq!(json_i64(42), serde_json::json!(42));
        assert_eq!(json_i64(-9007199254740991), serde_json::json!(-9007199254740991i64));
        assert_eq!(json_u64(9007199254740991), serde_json::json!(9007199254740991u64));
        // Out of range, it is kept as a string to preserve precision
        assert_eq!(
            json_i64(i64::MAX),
            serde_json::Value::String("9223372036854775807".into())
        );
        assert_eq!(
            json_i64(i64::MIN),
            serde_json::Value::String("-9223372036854775808".into())
        );
        assert_eq!(
            json_u64(u64::MAX),
            serde_json::Value::String("18446744073709551615".into())
        );
    }

    #[test]
    fn test_scan_sql_cleaned() {
        let scan = |s: &str, e| scan_sql(s, e).cleaned;
        assert_eq!(scan("SELECT 'limit' FROM t", Engine::Sqlite), "select   from t");
        assert_eq!(scan("SELECT a -- limit\nFROM t", Engine::Sqlite), "select a  \nfrom t");
        assert_eq!(scan("SELECT /* limit */ a", Engine::Sqlite), "select   a");
        assert_eq!(scan("SELECT 'it''s' FROM t", Engine::Sqlite), "select   from t");
        // MySQL's # line comment
        assert_eq!(scan("SELECT a # limit\nFROM t", Engine::MySql), "select a  \nfrom t");
        // In Postgres # is an operator, so it is not treated as a comment
        assert_eq!(scan("SELECT a # b", Engine::Postgres), "select a # b");
        // Postgres dollar quoting is removed as a string
        assert_eq!(
            scan("SELECT $$--not a comment$$ AS s", Engine::Postgres),
            "select   as s"
        );
        assert_eq!(
            scan("SELECT $fn$limit$fn$ AS s", Engine::Postgres),
            "select   as s"
        );
    }

    #[test]
    fn test_scan_sql_body_end() {
        fn body(s: &str, e: Engine) -> &str {
            &s[..scan_sql(s, e).body_end]
        }
        assert_eq!(body("SELECT * FROM t -- note", Engine::Sqlite), "SELECT * FROM t");
        assert_eq!(body("SELECT 1; -- note", Engine::Sqlite), "SELECT 1");
        assert_eq!(body("SELECT 1 /* c */  ;  ", Engine::Sqlite), "SELECT 1");
        // Symbols inside string literals remain as code
        assert_eq!(
            body("SELECT 'a;-- b' FROM t;", Engine::Sqlite),
            "SELECT 'a;-- b' FROM t"
        );
        // Case where something follows the comment
        assert_eq!(body("SELECT 1 -- c\n+ 2", Engine::Sqlite), "SELECT 1 -- c\n+ 2");
        // MySQL's # comment is also removed
        assert_eq!(
            body("SELECT * FROM t # inspect", Engine::MySql),
            "SELECT * FROM t"
        );
        // -- inside Postgres dollar quoting is not cut
        assert_eq!(
            body("SELECT $$--not a comment$$ AS s", Engine::Postgres),
            "SELECT $$--not a comment$$ AS s"
        );
    }

    #[test]
    fn test_is_safe_to_rerun() {
        let f = |s: &str| is_safe_to_rerun(s, Engine::Sqlite);
        // Statements that may be re-run when re-fetching for Copy / Export
        assert!(f("SELECT * FROM t LIMIT 10000"));
        assert!(f("WITH x AS (SELECT 1) SELECT * FROM x"));
        // Statements that write are not re-run (it would be a double-execution accident)
        assert!(!f("INSERT INTO t VALUES (1) RETURNING id"));
        assert!(!f("UPDATE t SET a = 1 WHERE id = 1 RETURNING id"));
        assert!(!f("DELETE FROM t WHERE id = 1"));
        assert!(!f("WITH x AS (DELETE FROM t RETURNING id) SELECT * FROM x"));
        // EXPLAIN ANALYZE, which actually executes the target statement, and multiple statements are also rejected
        assert!(!f("EXPLAIN ANALYZE SELECT * FROM t"));
        assert!(!f("SELECT 1; SELECT 2"));

        // DynamoDB's `tables` is a read statement of just ListTables, so it may be re-run
        // (CYBERNEURA-DEV-406). It does not fit the SQL-style keyword check, so it is allowed individually
        assert!(is_safe_to_rerun("tables", Engine::DynamoDb));
        assert!(is_safe_to_rerun("tables;", Engine::DynamoDb));
        // Other engines reject it as before
        assert!(!is_safe_to_rerun("tables", Engine::Sqlite));
        // A form with arguments or multiple statements is rejected even for DynamoDB
        assert!(!is_safe_to_rerun("tables; DELETE FROM t", Engine::DynamoDb));
    }

    #[test]
    fn test_should_auto_limit() {
        let f = |s: &str| should_auto_limit(s, Engine::Sqlite);
        assert!(f("SELECT * FROM users"));
        assert!(f("WITH x AS (SELECT 1) SELECT * FROM x"));
        // A limit inside a literal is ignored and a LIMIT can be added
        assert!(f("SELECT 'limit' FROM t"));
        // Word boundary: a table named limits does not veto
        assert!(f("SELECT * FROM limits"));
        // LIMIT / FETCH / OFFSET already present
        assert!(!f("SELECT * FROM t LIMIT 10"));
        assert!(!f("SELECT * FROM t FETCH FIRST 10 ROWS ONLY"));
        assert!(!f("SELECT * FROM t OFFSET 5"));
        // A LIMIT inside a subquery is also skipped conservatively
        assert!(!f("SELECT * FROM (SELECT 1 LIMIT 3) s"));
        // WITH mixed with lock clauses or DML
        assert!(!f("SELECT * FROM t FOR UPDATE"));
        assert!(!f("WITH x AS (SELECT 1) INSERT INTO t SELECT * FROM x"));
        // Other than SELECT-type
        assert!(!f("SHOW TABLES"));
        assert!(!f("UPDATE t SET a = 1"));
        // VALUES is out of scope because LIMIT is not allowed in SQLite
        assert!(!f("VALUES (1)"));
        // Postgres: a limit inside dollar quoting does not veto
        assert!(should_auto_limit(
            "SELECT $$limit$$ AS s",
            Engine::Postgres
        ));
        // MySQL: a limit inside a # comment does not veto (it can be added to the body)
        assert!(should_auto_limit(
            "SELECT * FROM t # limit note",
            Engine::MySql
        ));
    }

    #[test]
    fn test_contains_returning() {
        assert!(contains_returning("INSERT INTO t (a) VALUES (1) RETURNING id"));
        assert!(contains_returning("DELETE FROM t returning *"));
        assert!(contains_returning("UPDATE t SET a=1\nRETURNING a"));
        assert!(!contains_returning("SELECT returning_flag FROM t"));
        assert!(!contains_returning("SELECT * FROM returnings"));
        assert!(!contains_returning("UPDATE t SET a = 1"));
    }

    #[test]
    fn test_parse_engine() {
        assert!(parse_engine("mysql").is_ok());
        assert!(parse_engine("MySQL").is_ok());
        assert!(parse_engine("postgres").is_ok());
        assert!(parse_engine("postgresql").is_ok());
        assert!(parse_engine("sqlite").is_ok());
        assert!(parse_engine("oracle").is_err());
    }

    #[test]
    fn test_bytes_to_json() {
        assert_eq!(
            bytes_to_json(b"hello".to_vec()),
            serde_json::Value::String("hello".into())
        );
        let binary = vec![0xff, 0xfe, 0x00];
        let value = bytes_to_json(binary);
        assert!(value.as_str().unwrap().starts_with("base64:"));
    }

    #[tokio::test]
    async fn test_run_query_sqlite() {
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

        let result = run_query(
            &pool,
            "CREATE TABLE t (id INTEGER, name TEXT, score REAL)",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.affected_rows, Some(0));

        let result = run_query(
            &pool,
            "INSERT INTO t VALUES (1, 'alice', 1.5), (2, 'bob', NULL)",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.affected_rows, Some(2));

        let result = run_query(&pool, "SELECT * FROM t ORDER BY id", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.columns, vec!["id", "name", "score"]);
        assert_eq!(result.row_count, 2);
        assert_eq!(result.rows[0][0], serde_json::json!(1));
        assert_eq!(result.rows[0][1], serde_json::json!("alice"));
        assert_eq!(result.rows[0][2], serde_json::json!(1.5));
        assert_eq!(result.rows[1][2], serde_json::Value::Null);
        assert!(!result.truncated);

        // Truncation by max_rows
        let result = run_query(&pool, "SELECT * FROM t ORDER BY id", 1, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 1);
        assert!(result.truncated);

        // Column headers are returned even for a 0-row SELECT (supplemented by describe)
        let result = run_query(&pool, "SELECT * FROM t WHERE id = -1", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 0);
        assert_eq!(result.columns, vec!["id", "name", "score"]);

        // INSERT ... RETURNING returns rows
        let result = run_query(
            &pool,
            "INSERT INTO t VALUES (3, 'dave', 2.0) RETURNING id, name",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.columns, vec!["id", "name"]);
        assert_eq!(result.rows[0][1], serde_json::json!("dave"));

        // psql-style meta commands are converted and executed
        let result = run_query(&pool, "\\dt", 10, None, false, false).await.unwrap();
        assert_eq!(result.row_count, 1);
        assert_eq!(result.rows[0][0], serde_json::json!("t"));

        let result = run_query(&pool, "\\d t", 10, None, false, false).await.unwrap();
        // PRAGMA table_info returns the column name in the name column (index 1)
        let column_names: Vec<&str> = result
            .rows
            .iter()
            .filter_map(|row| row[1].as_str())
            .collect();
        assert_eq!(column_names, vec!["id", "name", "score"]);

        // \d+ <table>: the CREATE statement (plus indexes / foreign keys) as kind / name / definition
        let result = run_query(&pool, "\\d+ t", 10, None, false, false).await.unwrap();
        assert_eq!(result.columns, vec!["kind", "name", "definition"]);
        assert_eq!(result.rows[0][0], serde_json::json!("table"));
        assert_eq!(result.rows[0][1], serde_json::json!("t"));
        assert!(result.rows[0][2]
            .as_str()
            .is_some_and(|sql| sql.to_ascii_uppercase().starts_with("CREATE TABLE")));
        // A table that does not exist is an empty result, an unsafe name an error
        let result = run_query(&pool, "\\d+ nope", 10, None, false, false).await.unwrap();
        assert_eq!(result.row_count, 0);
        assert!(run_query(&pool, "\\d+ t'x", 10, None, false, false).await.is_err());

        // An unsupported meta command is an error
        assert!(run_query(&pool, "\\du", 10, None, false, false).await.is_err());

        // Auto LIMIT: added to a SELECT without a LIMIT (trailing ; is handled too)
        let result = run_query(&pool, "SELECT * FROM t ORDER BY id;", 10, Some(2), false, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 2);
        assert_eq!(result.applied_limit, Some(2));

        // Not added when a LIMIT already exists
        let result = run_query(&pool, "SELECT * FROM t LIMIT 1", 10, Some(2), false, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 1);
        assert_eq!(result.applied_limit, None);

        // Not applied to meta commands
        let result = run_query(&pool, "\\dt", 10, Some(2), false, false).await.unwrap();
        assert_eq!(result.applied_limit, None);

        // Even with a trailing comment, the LIMIT is not swallowed by the comment
        let result = run_query(
            &pool,
            "SELECT * FROM t ORDER BY id -- trailing note",
            10,
            Some(2),
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.row_count, 2);
        assert_eq!(result.applied_limit, Some(2));

        // VALUES is out of scope for the auto LIMIT (VALUES ... LIMIT is a syntax error in SQLite)
        let result = run_query(&pool, "VALUES (1), (2), (3)", 10, Some(2), false, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 3);
        assert_eq!(result.applied_limit, None);

        // The EXPLAIN QUERY PLAN built by build_explain_sql can be executed
        // (and is allowed even on a readonly connection)
        let explain_sql = build_explain_sql("sqlite", "SELECT * FROM t ORDER BY id").unwrap();
        let result = run_query(&pool, &explain_sql, 10, Some(2), true, false)
            .await
            .unwrap();
        assert!(result.row_count >= 1);
        assert!(result.columns.contains(&"detail".to_string()));
        // No auto LIMIT is added to EXPLAIN (because the leading keyword is explain)
        assert_eq!(result.applied_limit, None);
    }

    /// Creates a single-connection SQLite pool for tests
    async fn make_test_pool() -> DbPool {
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
        DbPool::Sqlite(pool)
    }

    #[tokio::test]
    async fn test_cancel_registry_no_running_query() {
        let registry = CancelRegistry::default();
        // false if no query is running
        assert!(!registry.cancel("nothing").await.unwrap());
    }

    #[tokio::test]
    async fn test_query_runs_abort_ends_a_run_that_never_finishes() {
        let runs = QueryRuns::default();
        let run = runs.start("conn-a");
        let ids = runs.active("conn-a");
        assert_eq!(ids.len(), 1);
        let waiting = run.run(std::future::pending::<Result<(), AppError>>());
        let abort = async {
            tokio::task::yield_now().await;
            runs.abort("conn-a", &ids);
        };
        let (result, ()) = tokio::join!(waiting, abort);
        assert!(matches!(result, Err(AppError::Cancelled)));
        drop(run);
        assert!(runs.active("conn-a").is_empty());
        // A finished run is no longer abortable (a later run on the connection is not hit)
        assert!(!runs.claim_abort("conn-a", &ids));
    }

    #[tokio::test]
    async fn test_query_runs_abort_before_run_skips_the_work() {
        // Arrange
        let runs = QueryRuns::default();
        let run = runs.start("conn-a");
        runs.abort("conn-a", &runs.active("conn-a"));
        let started = AtomicBool::new(false);

        // Act
        let result = run
            .run(async {
                started.store(true, Ordering::SeqCst);
                Ok(1)
            })
            .await;

        // Assert
        assert!(matches!(result, Err(AppError::Cancelled)));
        assert!(!started.load(Ordering::SeqCst));
    }

    /// The disconnect that ends a stuck run makes its query fail with a connection error,
    /// which must read as the cancellation it is. The run returns only after the abort is
    /// complete (the disconnect is done)
    #[tokio::test]
    async fn test_query_runs_claimed_run_waits_for_the_abort() {
        // Arrange
        let runs = QueryRuns::default();
        let run = runs.start("conn-a");
        let ids = runs.active("conn-a");
        assert!(runs.claim_abort("conn-a", &ids));
        let aborted = AtomicBool::new(false);
        let finish_abort = async {
            for _ in 0..10 {
                tokio::task::yield_now().await;
            }
            aborted.store(true, Ordering::SeqCst);
            runs.abort("conn-a", &ids);
        };

        // Act
        let (result, ()) = tokio::join!(
            async {
                let result = finish_run(
                    Some(run),
                    Err::<(), _>(AppError::Config("connection reset".into())),
                )
                .await;
                assert!(aborted.load(Ordering::SeqCst), "returned before the abort finished");
                result
            },
            finish_abort,
        );

        // Assert
        assert!(matches!(result, Err(AppError::Cancelled)));
        assert!(runs.active("conn-a").is_empty());
    }

    #[tokio::test]
    async fn test_query_runs_claimed_run_keeps_a_result_that_made_it() {
        // Arrange
        let runs = QueryRuns::default();
        let run = runs.start("conn-a");
        let ids = runs.active("conn-a");
        assert!(runs.claim_abort("conn-a", &ids));

        // Act
        let (result, ()) = tokio::join!(finish_run(Some(run), Ok(1)), async {
            tokio::task::yield_now().await;
            runs.abort("conn-a", &ids);
        });

        // Assert
        assert_eq!(result.unwrap(), 1);
    }

    /// A finished run is unregistered in the same step, so an abort arriving after it claims
    /// nothing (and does not disconnect the connection the next query is about to use)
    #[tokio::test]
    async fn test_query_runs_finished_run_cannot_be_claimed() {
        // Arrange
        let runs = QueryRuns::default();
        let run = runs.start("conn-a");
        let ids = runs.active("conn-a");

        // Act
        let result = finish_run(Some(run), Ok(1)).await;

        // Assert
        assert_eq!(result.unwrap(), 1);
        assert!(!runs.claim_abort("conn-a", &ids));
    }

    /// Repeated Cancels must not disconnect twice: the second disconnect could land after the
    /// run returned and the next query started
    #[test]
    fn test_query_runs_only_one_abort_claims_a_run() {
        // Arrange
        let runs = QueryRuns::default();
        let _run = runs.start("conn-a");
        let ids = runs.active("conn-a");

        // Act
        let first = runs.claim_abort("conn-a", &ids);
        let second = runs.claim_abort("conn-a", &ids);

        // Assert
        assert!(first);
        assert!(!second);
    }

    #[test]
    fn test_query_runs_abort_only_targets_the_given_runs() {
        // Arrange
        let runs = QueryRuns::default();
        let old = runs.start("conn-a");
        let ids = runs.active("conn-a");
        let other = runs.start("conn-b");
        drop(old);
        let newer = runs.start("conn-a");

        // Act
        let claimed = runs.claim_abort("conn-a", &ids);
        runs.abort("conn-a", &ids);

        // Assert
        assert!(!claimed);
        assert!(!newer.token.is_cancelled());
        assert!(!other.token.is_cancelled());
    }

    #[tokio::test]
    async fn test_cancel_registry_register_and_cancel() {
        let registry = CancelRegistry::default();
        let cancelled = Arc::new(AtomicBool::new(false));
        let guard = registry.register("conn-a", CancelTarget::Sqlite, cancelled.clone());
        assert!(registry.is_running("conn-a"));
        assert!(!guard.was_cancelled());

        // A cancellation request sets the flag
        assert!(registry.cancel("conn-a").await.unwrap());
        assert!(cancelled.load(Ordering::SeqCst));
        assert!(guard.was_cancelled());

        // Other connections are not affected
        assert!(!registry.cancel("conn-b").await.unwrap());

        // Dropping the guard removes the registration
        drop(guard);
        assert!(!registry.is_running("conn-a"));
        assert!(!registry.cancel("conn-a").await.unwrap());
    }

    #[tokio::test]
    async fn test_cancel_registry_stale_guard_keeps_newer_entry() {
        let registry = CancelRegistry::default();
        let old_guard = registry.register(
            "conn-a",
            CancelTarget::Sqlite,
            Arc::new(AtomicBool::new(false)),
        );
        // If a new execution was registered on the same connection, dropping the
        // old guard must not remove the new registration
        let new_flag = Arc::new(AtomicBool::new(false));
        let new_guard = registry.register("conn-a", CancelTarget::Sqlite, new_flag.clone());
        drop(old_guard);
        assert!(registry.is_running("conn-a"));

        // Cancellation reaches the new execution
        assert!(registry.cancel("conn-a").await.unwrap());
        assert!(new_flag.load(Ordering::SeqCst));
        drop(new_guard);
        assert!(!registry.is_running("conn-a"));
    }

    /// A statement on the execute path (leading keyword is not a read keyword) that returns a
    /// result set shows its rows instead of only the affected row count (CYBERNEURA-DEV-1537;
    /// e.g. MySQL `ALTER USER ... IDENTIFIED BY RANDOM PASSWORD`). SQLite has no such single
    /// statement, so a script that starts with a write is used (both guards off).
    #[tokio::test]
    async fn test_execute_path_returns_result_set_sqlite() {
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

        // Without rows the result stays the affected row count
        let result = run_query(
            &pool,
            "CREATE TABLE t (id INTEGER, name TEXT)",
            10,
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(result.affected_rows, Some(0));
        assert!(result.columns.is_empty());
        let result = run_query(
            &pool,
            "INSERT INTO t VALUES (1, 'alice'), (2, 'bob'), (3, 'carol')",
            10,
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(result.affected_rows, Some(3));

        // Rows returned on the execute path are shown
        let result = run_query(
            &pool,
            "UPDATE t SET name = upper(name) WHERE id = 1; SELECT id, name FROM t ORDER BY id",
            10,
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(result.affected_rows, None);
        assert_eq!(result.columns, vec!["id", "name"]);
        assert_eq!(result.row_count, 3);
        assert_eq!(
            result.rows[0],
            vec![serde_json::json!(1), serde_json::json!("ALICE")]
        );
        assert!(!result.truncated);
        assert_eq!(result.applied_limit, None);

        // max_rows cuts the display but the rest of the script still runs
        let result = run_query(
            &pool,
            "UPDATE t SET name = 'x' WHERE id = 3; SELECT id FROM t ORDER BY id; \
             UPDATE t SET name = 'y' WHERE id = 2",
            1,
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(result.row_count, 1);
        assert!(result.truncated);
        let result = run_query(
            &pool,
            "SELECT name FROM t WHERE id = 2",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("y"));

        // Only the first result set is shown (a later one has other columns)
        let result = run_query(
            &pool,
            "DELETE FROM t WHERE id = 99; SELECT id FROM t WHERE id = 1; \
             SELECT name, id, 'z' AS z FROM t",
            10,
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert_eq!(result.columns, vec!["id"]);
        assert_eq!(result.row_count, 1);
        assert_eq!(result.rows[0], vec![serde_json::json!(1)]);
    }

    /// PostgreSQL stays on `execute()` for the execute path (unresolved user-defined types in
    /// simple-query rows would panic in the decoders): only the affected row count comes
    /// back, even for an enum column. Runs only with QUERYFOLIO_TEST_PG_URL.
    #[tokio::test]
    async fn test_execute_path_postgres_keeps_affected_rows() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let raw = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let pool = DbPool::Postgres(raw);
        let result = run_query(
            &pool,
            "CREATE TYPE pg_temp.qf_1537_mood AS ENUM ('ok'); \
             CREATE TEMP TABLE qf_1537 (m pg_temp.qf_1537_mood); \
             INSERT INTO qf_1537 VALUES ('ok'); SELECT m FROM qf_1537",
            10,
            None,
            false,
            true,
        )
        .await
        .unwrap();
        assert!(result.affected_rows.is_some());
        assert!(result.columns.is_empty());
        assert!(result.rows.is_empty());
    }

    /// MySQL: a single administrative statement that returns a result set (`CHECK TABLE`,
    /// like `ALTER USER ... RANDOM PASSWORD`) shows it. Runs only with QUERYFOLIO_TEST_MYSQL_URL.
    #[tokio::test]
    async fn test_execute_path_returns_result_set_mysql() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") else {
            return;
        };
        let raw = MySqlPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let pool = DbPool::MySql(raw);
        run_query(&pool, "CREATE TABLE qf_1537 (a INT)", 10, None, false, true)
            .await
            .unwrap();
        let result = run_query(&pool, "CHECK TABLE qf_1537", 10, None, false, true).await;
        run_query(&pool, "DROP TABLE qf_1537", 10, None, false, true)
            .await
            .unwrap();
        let result = result.unwrap();
        assert_eq!(result.affected_rows, None);
        assert_eq!(result.columns, vec!["Table", "Op", "Msg_type", "Msg_text"]);
        assert_eq!(result.row_count, 1);
        assert_eq!(result.rows[0][1], serde_json::json!("check"));
        assert_eq!(result.rows[0][2], serde_json::json!("status"));
    }

    #[tokio::test]
    async fn test_cancel_sqlite_query_and_rerun_on_same_connection() {
        let pool = make_test_pool().await;
        let registry = Arc::new(CancelRegistry::default());

        // Run a heavy query (mass generation via WITH RECURSIVE) in a separate task
        let heavy_sql = "WITH RECURSIVE c(x) AS (\
             SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 100000000\
         ) SELECT count(*) FROM c";
        let task_pool = pool.clone();
        let task_registry = registry.clone();
        let handle = tokio::spawn(async move {
            run_query_cancellable(
                &task_pool,
                &task_registry,
                "test-conn",
                heavy_sql,
                10,
                None,
                ReadonlyGuard::Off,
                false,
            )
            .await
        });

        // Wait until the execution is registered (registration happens right before the query starts)
        let deadline = Instant::now() + std::time::Duration::from_secs(10);
        while !registry.is_running("test-conn") {
            assert!(Instant::now() < deadline, "query was not registered in time");
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        // Cancellation request -> the progress handler aborts it and it returns as Cancelled
        assert!(registry.cancel("test-conn").await.unwrap());
        let result = handle.await.unwrap();
        assert!(
            matches!(result, Err(AppError::Cancelled)),
            "expected Cancelled, got: {result:?}"
        );
        // Also check the string representation passed to the frontend
        assert_eq!(AppError::Cancelled.to_string(), "Query cancelled");

        // The registration is released when the execution ends
        assert!(!registry.is_running("test-conn"));

        // On the same connection (the same connection since max_connections=1),
        // the next query can run normally = the pool's connection is not broken
        let result =
            run_query_cancellable(&pool, &registry, "test-conn", "SELECT 1", 10, None, ReadonlyGuard::Off, false)
                .await
                .unwrap();
        assert_eq!(result.row_count, 1);
        assert_eq!(result.rows[0][0], serde_json::json!(1));
    }

    #[tokio::test]
    async fn test_query_phase_reports_running_after_acquiring_session() {
        let pool = make_test_pool().await;
        let DbPool::Sqlite(sqlite) = &pool else {
            panic!("expected a SQLite pool");
        };
        let held = sqlite.acquire().await.unwrap();
        let (phases, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let channel = tauri::ipc::Channel::new(move |body| {
            let _ = phases.send(body);
            Ok(())
        });
        let run = tokio::spawn(async move {
            let registry = CancelRegistry::default();
            QUERY_PROGRESS
                .scope(channel, async {
                    report_query_phase(QueryPhase::Connecting);
                    run_query_cancellable(
                        &pool,
                        &registry,
                        "conn",
                        "SELECT 1",
                        10,
                        None,
                        ReadonlyGuard::Off,
                        false,
                    )
                    .await
                })
                .await
        });

        use tauri::ipc::InvokeResponseBody::Json;
        assert!(matches!(observed.recv().await, Some(Json(s)) if s == "\"connecting\""));
        assert!(observed.try_recv().is_err());
        drop(held);
        assert!(matches!(observed.recv().await, Some(Json(s)) if s == "\"running\""));
        assert_eq!(run.await.unwrap().unwrap().row_count, 1);
    }

    #[tokio::test]
    async fn test_cancel_after_completion_does_not_affect_next_query() {
        let pool = make_test_pool().await;
        let registry = Arc::new(CancelRegistry::default());

        // Cancelling an already completed query (registration released) is a no-op
        let result =
            run_query_cancellable(&pool, &registry, "test-conn", "SELECT 1", 10, None, ReadonlyGuard::Off, false)
                .await
                .unwrap();
        assert_eq!(result.row_count, 1);
        assert!(!registry.cancel("test-conn").await.unwrap());

        // Subsequent queries can also run normally
        let result =
            run_query_cancellable(&pool, &registry, "test-conn", "SELECT 2", 10, None, ReadonlyGuard::Off, false)
                .await
                .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!(2));
    }

    #[tokio::test]
    async fn test_run_query_cancellable_normal_error_is_not_cancelled() {
        let pool = make_test_pool().await;
        let registry = CancelRegistry::default();

        // A failure without a cancellation request does not become Cancelled and stays a DB error
        let result = run_query_cancellable(
            &pool,
            &registry,
            "test-conn",
            "SELECT * FROM no_such_table",
            10,
            None,
            ReadonlyGuard::Off,
            false,
        )
        .await;
        assert!(matches!(result, Err(AppError::Db(_))), "got: {result:?}");
    }

    #[tokio::test]
    async fn test_run_query_sqlite_readonly() {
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

        // Setup (write with readonly=false)
        run_query(&pool, "CREATE TABLE t (id INTEGER, name TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (1, 'alice')", 10, None, false, false)
            .await
            .unwrap();

        // Read statements can run even with readonly
        let result = run_query(&pool, "SELECT * FROM t", 10, None, true, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 1);

        let result = run_query(
            &pool,
            "WITH x AS (SELECT id FROM t) SELECT * FROM x",
            10,
            None,
            true,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.row_count, 1);

        // EXPLAIN / PRAGMA are also allowed
        assert!(run_query(&pool, "EXPLAIN SELECT * FROM t", 10, None, true, false)
            .await
            .is_ok());
        assert!(run_query(&pool, "PRAGMA table_info(t)", 10, None, true, false)
            .await
            .is_ok());

        // Meta commands are only read-only catalog queries, so they are allowed
        let result = run_query(&pool, "\\dt", 10, None, true, false).await.unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("t"));
        let result = run_query(&pool, "\\d+ t", 10, None, true, false).await.unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("table"));

        // Write statements are rejected (the error message states readonly explicitly)
        for sql in [
            "INSERT INTO t VALUES (2, 'bob')",
            "UPDATE t SET name = 'x'",
            "DELETE FROM t",
            "CREATE TABLE t2 (id INTEGER)",
            "DROP TABLE t",
            "ALTER TABLE t ADD COLUMN extra TEXT",
            // DML with RETURNING (which returns rows) is also rejected by the leading keyword
            "INSERT INTO t VALUES (3, 'carol') RETURNING id",
            // DML after a leading comment is also rejected
            "-- comment\nUPDATE t SET name = 'y'",
            // DML with CTE is rejected even if it starts with WITH
            "WITH x AS (SELECT id FROM t) DELETE FROM t WHERE id IN (SELECT id FROM x)",
            "WITH x AS (SELECT 9) INSERT INTO t SELECT 9, 'eve' FROM x",
        ] {
            let err = run_query(&pool, sql, 10, None, true, false).await.unwrap_err();
            let message = err.to_string();
            assert!(
                message.contains("read-only") && message.contains("readonly: true"),
                "unexpected error message for {sql}: {message}"
            );
        }

        // Rejected statements were not executed and the data is untouched
        let result = run_query(&pool, "SELECT id, name FROM t", 10, None, true, false)
            .await
            .unwrap();
        assert_eq!(result.row_count, 1);
        assert_eq!(result.rows[0][1], serde_json::json!("alice"));
    }

    // With the Writable switch OFF (ReadonlyGuard::Switch) writes are rejected,
    // and with it ON (ReadonlyGuard::Off) writes are allowed.
    #[tokio::test]
    async fn test_writable_switch_guard() {
        let pool = make_test_pool().await;
        let registry = Arc::new(CancelRegistry::default());
        let run = |guard, sql: &'static str| {
            let pool = pool.clone();
            let registry = registry.clone();
            async move {
                run_query_cancellable(&pool, &registry, "c", sql, 10, None, guard, false).await
            }
        };

        // Table creation only passes with the switch ON (also serves as setup)
        run(ReadonlyGuard::Off, "CREATE TABLE t (id INTEGER, name TEXT)")
            .await
            .unwrap();

        // With the switch OFF, reads are allowed and writes are rejected (message derived from the switch)
        run(ReadonlyGuard::Switch, "SELECT * FROM t")
            .await
            .unwrap();
        let err = run(ReadonlyGuard::Switch, "INSERT INTO t VALUES (1, 'a')")
            .await
            .unwrap_err();
        let message = err.to_string();
        assert!(
            message.contains("Writable switch"),
            "unexpected message: {message}"
        );

        // With the switch ON, writes pass
        run(ReadonlyGuard::Off, "INSERT INTO t VALUES (1, 'a')")
            .await
            .unwrap();
        let result = run(ReadonlyGuard::Off, "SELECT count(*) FROM t")
            .await
            .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!(1));
    }

    async fn sqlite_mem_pool() -> DbPool {
        // :memory: is a separate DB per connection, so pin to 1 connection
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(
                SqliteConnectOptions::new()
                    .filename(":memory:")
                    .in_memory(true),
            )
            .await
            .unwrap();
        DbPool::Sqlite(pool)
    }

    #[tokio::test]
    async fn test_run_statements_transaction_commit() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (1, 'a'), (2, 'b')", 10, None, false, false)
            .await
            .unwrap();

        // Apply two UPDATEs in one transaction
        let affected = run_statements(
            &pool,
            &[
                "UPDATE t SET name = 'x' WHERE id = 1".into(),
                "UPDATE t SET name = 'y' WHERE id = 2".into(),
            ],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap();
        assert_eq!(affected, 2);

        let result = run_query(&pool, "SELECT name FROM t ORDER BY id", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("x"));
        assert_eq!(result.rows[1][0], serde_json::json!("y"));
    }

    #[tokio::test]
    async fn test_run_statements_rollback_on_error() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (1, 'a')", 10, None, false, false)
            .await
            .unwrap();

        // The first statement succeeds but the second has a syntax/reference error. Everything is rolled back
        let err = run_statements(
            &pool,
            &[
                "UPDATE t SET name = 'changed' WHERE id = 1".into(),
                "UPDATE no_such_table SET name = 'z' WHERE id = 1".into(),
            ],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap_err();
        assert!(!err.to_string().is_empty());

        // Because of the rollback, the first statement's change does not remain either
        let result = run_query(&pool, "SELECT name FROM t WHERE id = 1", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("a"));
    }

    #[tokio::test]
    async fn test_run_statements_rejects_non_dml() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id INTEGER PRIMARY KEY)", 10, None, false, false)
            .await
            .unwrap();
        // Anything other than UPDATE / DELETE / INSERT is rejected (nothing is applied)
        for sql in ["DROP TABLE t", "CREATE TABLE u (id INTEGER)", "SELECT 1"] {
            let err = run_statements(&pool, &[sql.into()], ReadonlyGuard::Off, true)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Only UPDATE"), "{sql}: {err}");
        }
    }

    /// Row deletions and duplicated rows from the grid run with the cell edits in one
    /// transaction (CYBERNEURA-DEV-1478)
    #[tokio::test]
    async fn test_run_statements_delete_and_insert() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (1, 'a'), (2, 'b')", 10, None, false, false)
            .await
            .unwrap();
        let affected = run_statements(
            &pool,
            &[
                "DELETE FROM t WHERE id = 1".into(),
                "UPDATE t SET name = 'x' WHERE id = 2".into(),
                "INSERT INTO t (name) VALUES ('x')".into(),
            ],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap();
        assert_eq!(affected, 3);
        let result = run_query(&pool, "SELECT id, name FROM t ORDER BY id", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[0][0], serde_json::json!(2));
        assert_eq!(result.rows[1][1], serde_json::json!("x"));

        // A DELETE without WHERE is still refused by the dangerous-statement guard
        let err = run_statements(&pool, &["DELETE FROM t".into()], ReadonlyGuard::Off, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("WHERE"), "{err}");
        // With the Writable switch OFF, DELETE / INSERT are blocked too
        for sql in ["DELETE FROM t WHERE id = 2", "INSERT INTO t (name) VALUES ('y')"] {
            let err = run_statements(&pool, &[sql.into()], ReadonlyGuard::Switch, false)
                .await
                .unwrap_err();
            assert!(err.to_string().contains("Writable switch"), "{sql}: {err}");
        }
    }

    /// SQLite reports the columns that held a BLOB value, even when the bytes are valid
    /// UTF-8 and the cell looks like the TEXT value with the same spelling
    #[tokio::test]
    async fn test_sqlite_binary_columns_are_reported() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id BLOB PRIMARY KEY, n INTEGER)", 10, None, false, false)
            .await
            .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (X'616263', 1), ('abc', 2)", 10, None, false, false)
            .await
            .unwrap();
        let result = run_query(&pool, "SELECT id, n FROM t ORDER BY n", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("abc"));
        assert_eq!(result.rows[1][0], serde_json::json!("abc"));
        assert_eq!(result.binary_columns, vec![0]);
        // Without a BLOB value the list stays empty (and is left out of the JSON)
        let text_only = run_query(&pool, "SELECT id, n FROM t WHERE n = 2", 10, None, false, false)
            .await
            .unwrap();
        assert!(text_only.binary_columns.is_empty());
        assert!(serde_json::to_value(&text_only).unwrap().get("binary_columns").is_none());
        assert!(text_only.key_unsafe_columns.is_empty());
        assert_eq!(result.key_unsafe_columns, vec![0]);
        // A REAL value cannot name its row exactly either
        let real = run_query(&pool, "SELECT 1.5 AS r, 1 AS i, 'x' AS t", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(real.key_unsafe_columns, vec![0]);
        assert!(real.binary_columns.is_empty());
        // An integer beyond 2^53 is shown as a string, like a TEXT value with the same digits
        let big = run_query(
            &pool,
            "SELECT 9007199254740992 AS big, 9007199254740991 AS max, -9007199254740992 AS neg",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(big.key_unsafe_columns, vec![0, 2]);
        // A declared BOOLEAN column shows 1 and 2 both as `true`
        run_query(&pool, "CREATE TABLE b (id BOOLEAN PRIMARY KEY, label TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(&pool, "INSERT INTO b VALUES (1, 'a'), (2, 'b')", 10, None, false, false)
            .await
            .unwrap();
        let bools = run_query(&pool, "SELECT id, label FROM b", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(bools.rows[1][0], serde_json::json!(true));
        assert_eq!(bools.key_unsafe_columns, vec![0]);
    }

    /// A DELETE that removes more than one row rolls the whole group back
    #[tokio::test]
    async fn test_run_statements_delete_of_several_rows_rolls_back() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(
            &pool,
            "INSERT INTO t VALUES (1, 'a'), (2, 'a'), (3, 'a')",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        // The UPDATE runs first; the DELETE then matches rows 2 and 3
        let err = run_statements(
            &pool,
            &[
                "UPDATE t SET name = 'z' WHERE id = 1".into(),
                "DELETE FROM t WHERE name = 'a'".into(),
            ],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("not one"), "{err}");
        let result = run_query(&pool, "SELECT name FROM t ORDER BY id", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 3);
        assert_eq!(result.rows[0][0], serde_json::json!("a"));
    }

    /// A cell edit (UPDATE) that touches more than one row rolls the whole group back:
    /// a SQLite non-INTEGER primary key can hold NULL in several rows, and the grid's
    /// `WHERE "a" IS NULL` matches all of them (CYBERNEURA-DEV-1571)
    #[tokio::test]
    async fn test_run_statements_update_of_several_rows_rolls_back() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (a TEXT PRIMARY KEY, b TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(
            &pool,
            "INSERT INTO t VALUES (NULL, 'x'), (NULL, 'y'), ('k', 'z')",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        let err = run_statements(
            &pool,
            &[
                "UPDATE OR ABORT \"t\" SET \"b\" = 'k-edit' WHERE \"a\" = 'k'".into(),
                "UPDATE OR ABORT \"t\" SET \"b\" = 'EDIT' WHERE \"a\" IS NULL".into(),
            ],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("would update 2 rows"), "{err}");
        let result = run_query(&pool, "SELECT b FROM t ORDER BY b", 10, None, false, false)
            .await
            .unwrap();
        let values: Vec<_> = result.rows.iter().map(|r| r[0].clone()).collect();
        assert_eq!(
            values,
            vec![serde_json::json!("x"), serde_json::json!("y"), serde_json::json!("z")]
        );
        // A single NULL-keyed row still edits
        run_query(&pool, "DELETE FROM t WHERE b = 'y'", 10, None, false, false)
            .await
            .unwrap();
        let affected = run_statements(
            &pool,
            &["UPDATE OR ABORT \"t\" SET \"b\" = 'EDIT' WHERE \"a\" IS NULL".into()],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap();
        assert_eq!(affected, 1);
    }

    /// SQLite `UNIQUE ... ON CONFLICT REPLACE`: a plain UPDATE to the value of another row
    /// deletes that row (and the deleted row is not counted in the affected rows). The grid
    /// sends `UPDATE OR ABORT`, which fails instead and leaves both rows (CYBERNEURA-DEV-1571)
    #[tokio::test]
    async fn test_run_statements_update_or_abort_keeps_conflicting_row() {
        let pool = sqlite_mem_pool().await;
        run_query(
            &pool,
            "CREATE TABLE t (id INTEGER PRIMARY KEY, u TEXT UNIQUE ON CONFLICT REPLACE)",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (1, 'a'), (2, 'b')", 10, None, false, false)
            .await
            .unwrap();
        run_statements(
            &pool,
            &["UPDATE OR ABORT \"t\" SET \"u\" = 'a' WHERE \"id\" = 2".into()],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap_err();
        let result = run_query(&pool, "SELECT id, u FROM t ORDER BY id", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows.len(), 2);
        assert_eq!(result.rows[1][1], serde_json::json!("b"));
    }

    /// PostgreSQL inheritance: the parent's primary key does not cover its children, so a
    /// child can hold the same key. A cell edit made from the parent's result would update
    /// both rows; it is refused and nothing changes (CYBERNEURA-DEV-1571).
    /// Runs only with QUERYFOLIO_TEST_PG_URL.
    #[tokio::test]
    async fn test_run_statements_update_of_inherited_rows_rolls_back_postgres() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let raw = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let parent = format!("qf_dev1571_parent_{}", std::process::id());
        let child = format!("qf_dev1571_child_{}", std::process::id());
        for sql in [
            format!("CREATE TABLE {parent} (id INT PRIMARY KEY, v TEXT)"),
            format!("CREATE TABLE {child} () INHERITS ({parent})"),
            format!("INSERT INTO {parent} VALUES (1, 'p')"),
            format!("INSERT INTO {child} VALUES (1, 'c')"),
        ] {
            sqlx::query(AssertSqlSafe(sql)).execute(&raw).await.unwrap();
        }
        let pool = DbPool::Postgres(raw.clone());
        let update = format!("UPDATE \"{parent}\" SET \"v\" = 'EDIT' WHERE \"id\" = 1");
        let err = run_statements(&pool, &[update], ReadonlyGuard::Off, false)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("would update 2 rows"), "{err}");
        let result = run_query(
            &pool,
            &format!("SELECT v FROM {parent} ORDER BY v"),
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("c"));
        assert_eq!(result.rows[1][0], serde_json::json!("p"));
        sqlx::query(AssertSqlSafe(format!("DROP TABLE {parent} CASCADE")))
            .execute(&raw)
            .await
            .unwrap();
    }

    /// Several statements in one entry are refused even with both guards off
    #[tokio::test]
    async fn test_run_statements_rejects_multiple_statements_without_guards() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id INTEGER PRIMARY KEY)", 10, None, false, false)
            .await
            .unwrap();
        let err = run_statements(
            &pool,
            &["DELETE FROM t WHERE id = 1; DROP TABLE t".into()],
            ReadonlyGuard::Off,
            true,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("single statement"), "{err}");
        run_query(&pool, "SELECT * FROM t", 10, None, false, false)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn test_run_statements_readonly_switch_blocks() {
        let pool = sqlite_mem_pool().await;
        run_query(&pool, "CREATE TABLE t (id INTEGER PRIMARY KEY, name TEXT)", 10, None, false, false)
            .await
            .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (1, 'a')", 10, None, false, false)
            .await
            .unwrap();
        // With the Writable switch OFF (Switch), UPDATE is blocked
        let err = run_statements(
            &pool,
            &["UPDATE t SET name = 'x' WHERE id = 1".into()],
            ReadonlyGuard::Switch,
            false,
        )
        .await
        .unwrap_err();
        assert!(err.to_string().contains("Writable switch"));
        // Confirm it was not changed
        let result = run_query(&pool, "SELECT name FROM t WHERE id = 1", 10, None, false, false)
            .await
            .unwrap();
        assert_eq!(result.rows[0][0], serde_json::json!("a"));
    }

    #[tokio::test]
    async fn test_fetch_primary_keys_sqlite() {
        let pool = sqlite_mem_pool().await;
        run_query(
            &pool,
            "CREATE TABLE single (id INTEGER PRIMARY KEY, name TEXT)",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        run_query(
            &pool,
            "CREATE TABLE composite (a INTEGER, b INTEGER, v TEXT, PRIMARY KEY (a, b))",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        run_query(&pool, "CREATE TABLE nokey (x INTEGER, y TEXT)", 10, None, false, false)
            .await
            .unwrap();

        assert_eq!(
            crate::schema_info::fetch_primary_keys(&pool, "single")
                .await
                .unwrap(),
            vec!["id".to_string()]
        );
        assert_eq!(
            crate::schema_info::fetch_primary_keys(&pool, "composite")
                .await
                .unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        // A table without a primary key yields an empty result
        assert!(crate::schema_info::fetch_primary_keys(&pool, "nokey")
            .await
            .unwrap()
            .is_empty());
    }

    /// In addition to the statement-level guard, the agent path (ReadonlyGuard::Agent)
    /// enforces read-only at the DB level as well. For SQLite it is PRAGMA query_only.
    #[tokio::test]
    async fn test_agent_guard_enforces_sqlite_query_only() {
        let pool = make_test_pool().await;
        let registry = CancelRegistry::default();
        let DbPool::Sqlite(raw) = &pool else {
            unreachable!()
        };
        run_query(&pool, "CREATE TABLE t (id INTEGER)", 10, None, false, false)
            .await
            .unwrap();

        // Reads on the agent path pass
        run_query_cancellable(
            &pool,
            &registry,
            "c",
            "SELECT 1",
            10,
            None,
            ReadonlyGuard::Agent,
            false,
        )
        .await
        .unwrap();

        // Even a raw write that does not go through the statement-level guard is rejected by the DB itself
        // (confirms that query_only is actually in effect on the connection)
        let err = sqlx::query("INSERT INTO t VALUES (1)")
            .execute(raw)
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.to_lowercase().contains("readonly")
                || err.to_lowercase().contains("read-only"),
            "unexpected error: {err}"
        );

        // Execution on the normal path clears query_only, so writes afterward pass
        // (recovery when the clearing did not run due to an abort)
        run_query_cancellable(
            &pool,
            &registry,
            "c",
            "INSERT INTO t VALUES (2)",
            10,
            None,
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap();
        sqlx::query("INSERT INTO t VALUES (3)")
            .execute(raw)
            .await
            .unwrap();
    }

    /// The Writable switch / config `readonly: true` also get DB-level read-only
    /// (CYBERNEURA-DEV-1519), not only the agent.
    #[tokio::test]
    async fn test_switch_and_config_guards_enforce_sqlite_query_only() {
        let pool = make_test_pool().await;
        let registry = CancelRegistry::default();
        let DbPool::Sqlite(raw) = &pool else {
            unreachable!()
        };
        run_query(&pool, "CREATE TABLE t (id INTEGER)", 10, None, false, false)
            .await
            .unwrap();
        for guard in [ReadonlyGuard::Switch, ReadonlyGuard::Config] {
            let result =
                run_query_cancellable(&pool, &registry, "c", "SELECT 1", 10, None, guard, false)
                    .await
                    .unwrap();
            assert_eq!(result.row_count, 1);
            // The connection the read ran on has query_only = 1 (one-connection test pool)
            let err = sqlx::query("INSERT INTO t VALUES (1)")
                .execute(raw)
                .await
                .unwrap_err()
                .to_string()
                .to_lowercase();
            assert!(err.contains("readonly") || err.contains("read-only"), "{err}");
            // The next writable run clears it
            run_query_cancellable(
                &pool,
                &registry,
                "c",
                "INSERT INTO t VALUES (2)",
                10,
                None,
                ReadonlyGuard::Off,
                false,
            )
            .await
            .unwrap();
        }
    }

    /// PostgreSQL reports BYTEA columns as binary (a string literal of their text would be
    /// read through bytea's input syntax). Runs only with QUERYFOLIO_TEST_PG_URL.
    #[tokio::test]
    async fn test_pg_bytea_columns_are_reported() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let raw = PgPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
        let pool = DbPool::Postgres(raw);
        let result = run_query(
            &pool,
            "SELECT 1 AS n, '\\x5c7834313432'::bytea AS b, 'x'::text AS t, \
             '\"123\"'::jsonb AS j, ARRAY[1] AS a, 1.5::float8 AS f, \
             gen_random_uuid() AS u, now() AS ts, 1.5::numeric AS d",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        assert_eq!(result.rows[0][1], serde_json::json!("\\x4142"));
        assert_eq!(result.binary_columns, vec![1]);
        // JSONB (shown like a plain value), arrays, floats and binary cannot name a row
        assert_eq!(result.key_unsafe_columns, vec![1, 3, 4, 5]);
    }

    /// A side-effecting function that the statement-level guard cannot see
    /// (`SELECT nextval(...)`) is refused by PostgreSQL under the Writable switch
    /// (CYBERNEURA-DEV-1519). Runs only with QUERYFOLIO_TEST_PG_URL.
    #[tokio::test]
    async fn test_switch_guard_runs_in_readonly_transaction_postgres() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let raw = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        let seq = format!("qf_dev1519_{}", std::process::id());
        sqlx::query(AssertSqlSafe(format!("CREATE SEQUENCE {seq}")))
            .execute(&raw)
            .await
            .unwrap();
        let pool = DbPool::Postgres(raw.clone());
        let registry = CancelRegistry::default();
        let sql = format!("SELECT nextval('{seq}')");
        let err = run_query_cancellable(
            &pool,
            &registry,
            "pg",
            &sql,
            10,
            None,
            ReadonlyGuard::Switch,
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        assert!(err.contains("read-only transaction"), "{err}");
        // Plain reads still pass, and Writable ON runs the same statement
        run_query_cancellable(
            &pool,
            &registry,
            "pg",
            "SELECT 1",
            10,
            None,
            ReadonlyGuard::Switch,
            false,
        )
        .await
        .unwrap();
        run_query_cancellable(&pool, &registry, "pg", &sql, 10, None, ReadonlyGuard::Off, false)
            .await
            .unwrap();
        sqlx::query(AssertSqlSafe(format!("DROP SEQUENCE {seq}")))
            .execute(&raw)
            .await
            .unwrap();
    }

    /// Cell edits (run_statements) also clear any leftover query_only before writing.
    #[tokio::test]
    async fn test_run_statements_clears_agent_query_only() {
        let pool = make_test_pool().await;
        let registry = CancelRegistry::default();
        run_query(
            &pool,
            "CREATE TABLE t (id INTEGER, name TEXT)",
            10,
            None,
            false,
            false,
        )
        .await
        .unwrap();
        run_query(&pool, "INSERT INTO t VALUES (1, 'a')", 10, None, false, false)
            .await
            .unwrap();

        // Leave query_only = 1 behind through an agent-path execution
        run_query_cancellable(
            &pool,
            &registry,
            "c",
            "SELECT 1",
            10,
            None,
            ReadonlyGuard::Agent,
            false,
        )
        .await
        .unwrap();

        let affected = run_statements(
            &pool,
            &["UPDATE t SET name = 'b' WHERE id = 1".to_string()],
            ReadonlyGuard::Off,
            false,
        )
        .await
        .unwrap();
        assert_eq!(affected, 1);
    }

    /// Verification of DB-level read-only on real servers (Postgres / MySQL).
    /// These two engines cannot be started embedded, so this only runs in
    /// environments where a server can be prepared (skipped if there is no URL):
    ///   QUERYFOLIO_TEST_PG_URL=postgres://user:pass@localhost/db \
    ///   QUERYFOLIO_TEST_MYSQL_URL=mysql://user:pass@localhost/db \
    ///     cargo test test_agent_guard_enforces_readonly_transaction
    /// It verifies two points: "writes are rejected by the DB inside a transaction opened with
    /// readonly_begin_sql" and "reads pass, and after ROLLBACK writes are possible on
    /// the same connection".
    /// The probes use **writes to normal (non-TEMP) objects**:
    /// for Postgres `SELECT nextval(...)` (exactly the case that originated this issue),
    /// for MySQL an INSERT into a regular table. Things that cannot be used as probes (all measured):
    ///   - Temporary objects: for both engines they are outside the scope of a read-only
    ///     transaction, so writes go through
    ///   - MySQL DDL (`CREATE TABLE`): an implicit commit leaves the transaction,
    ///     so it is not rejected (what stops DDL is the statement-level whitelist)
    /// Because it creates, writes to and drops probe objects, the connecting user needs
    /// **CREATE / INSERT / DROP** privileges (in MySQL these are independent privileges.
    /// If they are missing the test fails with a permission error — the read-only verification
    /// never passes through and turns green, but cleanup may fail and leave a regular table behind).
    /// On the Postgres side, with the CREATE privilege to create a sequence, the owner
    /// gets through to nextval / DROP.
    /// Names are made unique per run: if a fixed name were `DROP ... IF EXISTS`'d,
    /// it could delete the user's data when an object of the same name exists on the target,
    /// and concurrently running tests would also trample each other. Probe objects remain only
    /// if a test panics midway, but that does less harm than deleting them.
    #[tokio::test]
    async fn test_agent_guard_enforces_readonly_transaction() {
        // A probe name unique per run (pid + nanoseconds elapsed since startup)
        let probe = format!(
            "queryfolio_ro_probe_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );

        if let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") {
            let raw = PgPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .unwrap();
            let mut conn = raw.acquire().await.unwrap();
            // Use a regular sequence as the probe. **Temporary objects are
            // outside the scope of a read-only transaction** and nextval would pass,
            // so TEMP cannot be used (measured)
            sqlx::query(AssertSqlSafe(format!("CREATE SEQUENCE {probe}")))
                .execute(&mut *conn)
                .await
                .unwrap();

            let begin = readonly_begin_sql(Engine::Postgres).unwrap();
            let mut tx = conn.begin_with(begin).await.unwrap();
            // Reads pass
            sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
            // A SELECT with side effects is rejected by the DB (the kind of statement that the
            // statement-level guard lets through because it only looks at the leading keyword)
            let err = sqlx::query(AssertSqlSafe(format!("SELECT nextval('{probe}')")))
                .execute(&mut *tx)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("read-only"), "postgres: {err}");
            tx.rollback().await.unwrap();
            // After ROLLBACK, writes are possible on the same connection
            sqlx::query(AssertSqlSafe(format!("SELECT nextval('{probe}')")))
                .execute(&mut *conn)
                .await
                .unwrap();
            sqlx::query(AssertSqlSafe(format!("DROP SEQUENCE {probe}")))
                .execute(&mut *conn)
                .await
                .unwrap();
            // The pool has one connection, so return it before moving on to the whole-path check
            drop(conn);

            // Reads on the agent path pass (whole-path check)
            let pool = DbPool::Postgres(raw);
            let registry = CancelRegistry::default();
            let result = run_query_cancellable(
                &pool,
                &registry,
                "pg",
                "SELECT 1 AS n",
                10,
                None,
                ReadonlyGuard::Agent,
                false,
            )
            .await
            .unwrap();
            assert_eq!(result.row_count, 1);
        }

        if let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") {
            let raw = MySqlPoolOptions::new()
                .max_connections(1)
                .connect(&url)
                .await
                .unwrap();
            let mut conn = raw.acquire().await.unwrap();
            // Use a regular table as the probe. Writes to a temporary table are outside the scope
            // of a read-only transaction (same as Postgres), and DDL leaves the transaction
            // via an implicit commit — neither works as a probe (measured)
            sqlx::query(AssertSqlSafe(format!("CREATE TABLE {probe} (a INT)")))
                .execute(&mut *conn)
                .await
                .unwrap();

            let begin = readonly_begin_sql(Engine::MySql).unwrap();
            let mut tx = conn.begin_with(begin).await.unwrap();
            sqlx::query("SELECT 1").execute(&mut *tx).await.unwrap();
            let err = sqlx::query(AssertSqlSafe(format!("INSERT INTO {probe} VALUES (1)")))
                .execute(&mut *tx)
                .await
                .unwrap_err()
                .to_string();
            assert!(
                err.to_uppercase().contains("READ ONLY"),
                "mysql: {err}"
            );
            tx.rollback().await.unwrap();
            // After ROLLBACK, writes are possible on the same connection
            sqlx::query(AssertSqlSafe(format!("INSERT INTO {probe} VALUES (1)")))
                .execute(&mut *conn)
                .await
                .unwrap();
            sqlx::query(AssertSqlSafe(format!("DROP TABLE {probe}")))
                .execute(&mut *conn)
                .await
                .unwrap();
            // The pool has one connection, so return it before moving on to the whole-path check
            drop(conn);

            let pool = DbPool::MySql(raw);
            let registry = CancelRegistry::default();
            let result = run_query_cancellable(
                &pool,
                &registry,
                "mysql",
                "SELECT 1 AS n",
                10,
                None,
                ReadonlyGuard::Agent,
                false,
            )
            .await
            .unwrap();
            assert_eq!(result.row_count, 1);
        }
    }

    /// A Postgres user-defined enum type is shown as a label string, and its array as
    /// an array of labels (nested for multidimensional).
    /// sqlx's String decoder only accepts TEXT / VARCHAR and the like, so
    /// unless enums are handled specially they become `<undecodable: ...>`.
    /// It is placed in a schema outside search_path to reproduce the case where the type name arrives
    /// schema-qualified as `schema.type` (the form that actually occurred).
    /// It needs a server, so it only runs when QUERYFOLIO_TEST_PG_URL is set.
    #[tokio::test]
    async fn test_pg_enum_decodes_as_label() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let schema = format!(
            "queryfolio_enum_probe_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let pool = PgPoolOptions::new()
            .max_connections(1)
            .connect(&url)
            .await
            .unwrap();
        sqlx::query(AssertSqlSafe(format!("CREATE SCHEMA {schema}")))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TYPE {schema}.mood AS ENUM ('happy', 'sad')"
        )))
        .execute(&pool)
        .await
        .unwrap();
        let row = sqlx::query(AssertSqlSafe(format!(
            "SELECT 'sad'::{schema}.mood AS m, NULL::{schema}.mood AS n, \
                    ARRAY['happy', NULL, 'sad']::{schema}.mood[] AS a, \
                    '{{}}'::{schema}.mood[] AS e, \
                    '{{{{happy,sad}},{{sad,happy}}}}'::{schema}.mood[] AS nested, \
                    NULL::{schema}.mood[] AS na"
        )))
        .fetch_one(&pool)
        .await
        .unwrap();
        let value = pg_value_to_json(&row, 0);
        let null = pg_value_to_json(&row, 1);
        let array = pg_value_to_json(&row, 2);
        let empty = pg_value_to_json(&row, 3);
        let nested = pg_value_to_json(&row, 4);
        let null_array = pg_value_to_json(&row, 5);
        sqlx::query(AssertSqlSafe(format!("DROP SCHEMA {schema} CASCADE")))
            .execute(&pool)
            .await
            .unwrap();
        assert_eq!(value, serde_json::json!("sad"));
        assert_eq!(null, serde_json::Value::Null);
        assert_eq!(array, serde_json::json!(["happy", null, "sad"]));
        assert_eq!(empty, serde_json::json!([]));
        assert_eq!(nested, serde_json::json!([["happy", "sad"], ["sad", "happy"]]));
        assert_eq!(null_array, serde_json::Value::Null);
    }

    /// Builds array_send-format bytes (the length of each dimension and the elements. None is NULL)
    fn pg_array_bytes(dims: &[i32], elements: &[Option<&str>]) -> Vec<u8> {
        let mut buf = Vec::new();
        buf.extend_from_slice(&(dims.len() as i32).to_be_bytes());
        buf.extend_from_slice(&0i32.to_be_bytes());
        buf.extend_from_slice(&12345u32.to_be_bytes());
        for &d in dims {
            buf.extend_from_slice(&d.to_be_bytes());
            buf.extend_from_slice(&1i32.to_be_bytes());
        }
        for e in elements {
            match e {
                Some(s) => {
                    buf.extend_from_slice(&(s.len() as i32).to_be_bytes());
                    buf.extend_from_slice(s.as_bytes());
                }
                None => buf.extend_from_slice(&(-1i32).to_be_bytes()),
            }
        }
        buf
    }

    fn label(b: &[u8]) -> serde_json::Value {
        bytes_to_json(b.to_vec())
    }

    #[test]
    fn test_pg_binary_array_to_json() {
        let one_dim = pg_array_bytes(&[3], &[Some("a"), None, Some("b")]);
        assert_eq!(
            pg_binary_array_to_json(&one_dim, label),
            Some(serde_json::json!(["a", null, "b"]))
        );

        let two_dim = pg_array_bytes(&[2, 2], &[Some("a"), Some("b"), Some("c"), Some("d")]);
        assert_eq!(
            pg_binary_array_to_json(&two_dim, label),
            Some(serde_json::json!([["a", "b"], ["c", "d"]]))
        );

        let empty = pg_array_bytes(&[], &[]);
        assert_eq!(pg_binary_array_to_json(&empty, label), Some(serde_json::json!([])));
    }

    /// Broken input returns None without panicking (does not attempt allocation with a huge length)
    #[test]
    fn test_pg_binary_array_to_json_rejects_malformed() {
        let full = pg_array_bytes(&[2], &[Some("abc"), Some("de")]);
        for cut in 0..full.len() {
            assert_eq!(pg_binary_array_to_json(&full[..cut], label), None, "cut at {cut}");
        }
        // Only the element count is huge, with no contents
        let huge = pg_array_bytes(&[i32::MAX], &[]);
        assert_eq!(pg_binary_array_to_json(&huge, label), None);
        // Negative number of dimensions / dimension length
        let negative_dim = pg_array_bytes(&[-1], &[]);
        assert_eq!(pg_binary_array_to_json(&negative_dim, label), None);
        let mut negative_ndim = pg_array_bytes(&[], &[]);
        negative_ndim[..4].copy_from_slice(&(-1i32).to_be_bytes());
        assert_eq!(pg_binary_array_to_json(&negative_ndim, label), None);
        // Number of dimensions exceeding MAXDIM (6)
        let too_deep = pg_array_bytes(&[1; 7], &[Some("a")]);
        assert_eq!(pg_binary_array_to_json(&too_deep, label), None);
        // A zero-length dimension (if an inner one is 0, the outer one loops 2^31 times without reading input)
        for dims in [[i32::MAX, 0], [0, i32::MAX], [2, 0]] {
            let zero_dim = pg_array_bytes(&dims, &[]);
            assert_eq!(pg_binary_array_to_json(&zero_dim, label), None, "{dims:?}");
        }
        // The product of dimensions overflows / cannot be covered by the remaining bytes
        let overflow = pg_array_bytes(&[i32::MAX, i32::MAX, i32::MAX], &[Some("a")]);
        assert_eq!(pg_binary_array_to_json(&overflow, label), None);
        // NULL is only -1
        let mut bad_null = pg_array_bytes(&[1], &[None]);
        let at = bad_null.len() - 4;
        bad_null[at..].copy_from_slice(&(-2i32).to_be_bytes());
        assert_eq!(pg_binary_array_to_json(&bad_null, label), None);
        // Bytes left after the declared elements
        let mut trailing = pg_array_bytes(&[1], &[Some("a")]);
        trailing.push(0);
        assert_eq!(pg_binary_array_to_json(&trailing, label), None);
        let mut trailing_empty = pg_array_bytes(&[], &[]);
        trailing_empty.push(0);
        assert_eq!(pg_binary_array_to_json(&trailing_empty, label), None);
        // The has-null flag is only 0 / 1
        let mut bad_flag = pg_array_bytes(&[1], &[Some("a")]);
        bad_flag[4..8].copy_from_slice(&2i32.to_be_bytes());
        assert_eq!(pg_binary_array_to_json(&bad_flag, label), None);
    }

    /// Statement-level guards remain effective on the agent path as well
    /// (the message is worded for the agent).
    #[tokio::test]
    async fn test_agent_guard_blocks_write_statements() {
        let pool = make_test_pool().await;
        let registry = CancelRegistry::default();
        run_query(&pool, "CREATE TABLE t (id INTEGER)", 10, None, false, false)
            .await
            .unwrap();

        let err = run_query_cancellable(
            &pool,
            &registry,
            "c",
            "INSERT INTO t VALUES (1)",
            10,
            None,
            ReadonlyGuard::Agent,
            false,
        )
        .await
        .unwrap_err()
        .to_string();
        // The agent whitelist (agent_rejection_reason) rejects it first
        assert!(err.contains("assistant"), "unexpected error: {err}");
    }

    #[test]
    fn test_auth_failure_codes() {
        // Postgres: 28P01 (wrong password; an expired IAM token is this too) and 28000
        assert!(is_auth_failure_code(DbErrorCode::Postgres("28P01")));
        assert!(is_auth_failure_code(DbErrorCode::Postgres("28000")));
        // Missing privileges, too many connections and starting up are not login failures
        for code in ["42501", "53300", "57P03", "3D000", "08006"] {
            assert!(!is_auth_failure_code(DbErrorCode::Postgres(code)), "{code}");
        }
        // MySQL: only 1045 (ER_ACCESS_DENIED_ERROR). 1044 is a missing database privilege
        assert!(is_auth_failure_code(DbErrorCode::MySql(1045)));
        for number in [1044, 1049, 1142, 2013] {
            assert!(!is_auth_failure_code(DbErrorCode::MySql(number)), "{number}");
        }
        assert!(!is_auth_failure_code(DbErrorCode::Other));
    }

    #[test]
    fn test_db_error_code_of_non_database_errors() {
        assert_eq!(db_error_code(&AppError::Config("x".into())), DbErrorCode::Other);
        assert_eq!(
            db_error_code(&AppError::Db(sqlx::Error::PoolTimedOut)),
            DbErrorCode::Other
        );
    }

    /// The command runs when the pool is created, and its failure is what get_pool reports
    #[cfg(unix)]
    #[tokio::test]
    async fn test_get_pool_reports_password_command_failure() {
        // Arrange
        let manager = DbManager::default();
        let server: ServerConfig = serde_yaml::from_str(
            "name: c\nengine: postgres\nhost: 127.0.0.1\nport: 1\n\
             password_command: /bin/sh -c 'echo helper says no >&2; exit 4'\n",
        )
        .unwrap();

        // Act
        let err = manager.get_pool(&server).await.err().unwrap().to_string();

        // Assert
        assert!(err.contains("password_command of server 'c'"), "{err}");
        assert!(err.contains("helper says no"), "{err}");
    }

    #[tokio::test]
    async fn test_get_pool_rejects_password_with_password_command() {
        let manager = DbManager::default();
        let server: ServerConfig = serde_yaml::from_str(
            "name: c\nengine: postgres\nhost: 127.0.0.1\nport: 1\npassword: p\n\
             password_command: /bin/echo x\n",
        )
        .unwrap();
        let err = manager.get_pool(&server).await.err().unwrap().to_string();
        assert!(err.contains("either password or password_command"), "{err}");
    }

    use std::sync::atomic::AtomicUsize;

    /// A retried cancellation must not cancel a query that started after the one it was for
    #[tokio::test]
    async fn test_cancel_registration_skips_a_newer_query() {
        // Arrange
        let registry = CancelRegistry::default();
        let first = registry.register("c", CancelTarget::Sqlite, Arc::new(AtomicBool::new(false)));
        let (first_id, pool) = registry.registration("c").unwrap();
        drop(first);
        let newer_cancelled = Arc::new(AtomicBool::new(false));
        let _newer = registry.register("c", CancelTarget::Sqlite, newer_cancelled.clone());

        // Act
        let cancelled = registry.cancel_registration("c", first_id).await.unwrap();

        // Assert
        assert!(pool.is_none());
        assert!(!cancelled);
        assert!(!newer_cancelled.load(Ordering::SeqCst));
        let (newer_id, _) = registry.registration("c").unwrap();
        assert!(registry.cancel_registration("c", newer_id).await.unwrap());
        assert!(newer_cancelled.load(Ordering::SeqCst));
    }

    #[test]
    fn test_should_refresh_password() {
        let connect_auth = AppError::ConnectAuth(sqlx::Error::PoolTimedOut);
        let other = AppError::Db(sqlx::Error::PoolTimedOut);
        // User SQL: only a rejected login while acquiring the first connection
        assert!(should_refresh_password(PasswordRetry::BeforeStatement, &connect_auth));
        assert!(!should_refresh_password(PasswordRetry::BeforeStatement, &other));
        // Idempotent operations: any auth failure (a plain Db 28P01 is covered by the real-DB
        // test; the error type cannot be built here)
        assert!(should_refresh_password(PasswordRetry::Idempotent, &connect_auth));
        assert!(!should_refresh_password(PasswordRetry::Idempotent, &other));
        assert!(!should_refresh_password(
            PasswordRetry::Idempotent,
            &AppError::Config("x".into())
        ));
    }

    /// A Postgres pool that never connects (nothing below opens a connection), and a
    /// password_command connection whose helper counts its runs
    #[cfg(unix)]
    fn lazy_pg_pool_and_server(helper: &CountingPasswordCommand) -> (DbPool, ServerConfig) {
        let pool = PgPoolOptions::new()
            .connect_lazy("postgres://u@127.0.0.1:1/db")
            .unwrap();
        let server: ServerConfig = serde_yaml::from_str(&format!(
            "name: c\nengine: postgres\npassword_command: \"{}\"\n",
            helper.command().replace('"', "\\\"")
        ))
        .unwrap();
        (DbPool::Postgres(pool), server)
    }

    /// An operation that fails with the given errors in turn, then succeeds
    fn failing_op(
        calls: &AtomicUsize,
        errors: Vec<fn() -> AppError>,
    ) -> impl Fn(DbPool) -> std::pin::Pin<Box<dyn std::future::Future<Output = Result<(), AppError>>>>
           + '_ {
        move |_| {
            let call = calls.fetch_add(1, Ordering::SeqCst);
            let result = match errors.get(call) {
                Some(error) => Err(error()),
                None => Ok(()),
            };
            Box::pin(async move { result })
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_connect_auth_failure_refreshes_and_retries_once() {
        // Arrange
        let helper = CountingPasswordCommand::new("new-pw");
        let (pool, server) = lazy_pg_pool_and_server(&helper);
        let manager = DbManager::default();
        let calls = AtomicUsize::new(0);
        let connect_auth = || AppError::ConnectAuth(sqlx::Error::PoolTimedOut);

        // Act
        let result = manager
            .run_with_password_refresh(
                &server,
                pool,
                PasswordRetry::BeforeStatement,
                failing_op(&calls, vec![connect_auth]),
            )
            .await;

        // Assert
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(helper.runs(), 1);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn test_refresh_is_tried_only_once_per_operation() {
        // Arrange
        let helper = CountingPasswordCommand::new("still-wrong");
        let (pool, server) = lazy_pg_pool_and_server(&helper);
        let manager = DbManager::default();
        let calls = AtomicUsize::new(0);
        let connect_auth = || AppError::ConnectAuth(sqlx::Error::PoolTimedOut);

        // Act
        let result = manager
            .run_with_password_refresh(
                &server,
                pool,
                PasswordRetry::BeforeStatement,
                failing_op(&calls, vec![connect_auth, connect_auth, connect_auth]),
            )
            .await;

        // Assert
        assert!(matches!(result, Err(AppError::ConnectAuth(_))), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 2);
        assert_eq!(helper.runs(), 1);
    }

    /// Errors that are not a rejected login while acquiring are returned as they are: the
    /// operation is not run again and the command does not run
    #[cfg(unix)]
    #[tokio::test]
    async fn test_other_errors_are_not_retried() {
        // Arrange
        let helper = CountingPasswordCommand::new("pw");
        let (pool, server) = lazy_pg_pool_and_server(&helper);
        let manager = DbManager::default();
        let calls = AtomicUsize::new(0);
        let other = || AppError::Db(sqlx::Error::PoolTimedOut);

        // Act
        let result = manager
            .run_with_password_refresh(
                &server,
                pool,
                PasswordRetry::BeforeStatement,
                failing_op(&calls, vec![other]),
            )
            .await;

        // Assert
        assert!(matches!(result, Err(AppError::Db(_))), "{result:?}");
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(helper.runs(), 0);
    }

    /// No refresh without password_command, nor for pools whose password cannot be replaced
    #[cfg(unix)]
    #[tokio::test]
    async fn test_no_refresh_for_static_passwords_or_other_engines() {
        // Arrange
        let helper = CountingPasswordCommand::new("pw");
        let (pg_pool, server) = lazy_pg_pool_and_server(&helper);
        let mut static_server = server.clone();
        static_server.password_command = None;
        static_server.password = Some("pw".into());
        let sqlite_pool = DbPool::Sqlite(
            SqlitePoolOptions::new()
                .max_connections(1)
                .connect("sqlite::memory:")
                .await
                .unwrap(),
        );
        let manager = DbManager::default();
        let connect_auth = || AppError::ConnectAuth(sqlx::Error::PoolTimedOut);

        for (server, pool) in [(&static_server, pg_pool), (&server, sqlite_pool)] {
            let calls = AtomicUsize::new(0);

            // Act
            let result = manager
                .run_with_password_refresh(
                    server,
                    pool,
                    PasswordRetry::BeforeStatement,
                    failing_op(&calls, vec![connect_auth]),
                )
                .await;

            // Assert
            assert!(matches!(result, Err(AppError::ConnectAuth(_))), "{result:?}");
            assert_eq!(calls.load(Ordering::SeqCst), 1);
        }
        assert_eq!(helper.runs(), 0);
    }

    /// Operations that hit the expiry together run the helper once, whether it succeeds or
    /// fails (a failing helper must not prompt / time out once per waiting operation)
    #[cfg(unix)]
    #[tokio::test]
    async fn test_refresh_is_single_flight_even_when_it_fails() {
        for helper_fails in [false, true] {
            // Arrange
            let helper = CountingPasswordCommand::new("pw");
            let last_step = if helper_fails {
                "exit 1".to_string()
            } else {
                format!("cat {}", helper.password_file.display())
            };
            let command = format!(
                "/bin/sh -c 'sleep 0.3; echo x >> {}; {last_step}'",
                helper.count_file.display()
            );
            let (pool, mut server) = lazy_pg_pool_and_server(&helper);
            server.password_command = Some(command);
            let manager = DbManager::default();
            let calls: Vec<AtomicUsize> = (0..4).map(|_| AtomicUsize::new(0)).collect();
            let connect_auth = || AppError::ConnectAuth(sqlx::Error::PoolTimedOut);
            // After a failed refresh the retry is rejected again
            let errors: Vec<fn() -> AppError> = if helper_fails {
                vec![connect_auth, connect_auth]
            } else {
                vec![connect_auth]
            };

            // Act. join_all polls the first operation into its refresh before the others read
            // the attempt counter, so this also catches counting an attempt when it starts
            let results = futures::future::join_all(calls.iter().map(|calls| {
                manager.run_with_password_refresh(
                    &server,
                    pool.clone(),
                    PasswordRetry::BeforeStatement,
                    failing_op(calls, errors.clone()),
                )
            }))
            .await;

            // Assert
            assert_eq!(helper.runs(), 1, "helper_fails: {helper_fails}");
            for result in results {
                assert_eq!(result.is_ok(), !helper_fails, "{result:?}");
            }
        }
    }

    /// Refreshing one pool of a connection does not stand in for another: an operation still
    /// holding an older pool (dropped by a schema switch) refreshes that one, and an operation on
    /// the current pool still refreshes its own
    #[cfg(unix)]
    #[tokio::test]
    async fn test_refresh_state_is_per_pool() {
        // Arrange
        let helper = CountingPasswordCommand::new("pw");
        let (old_pool, server) = lazy_pg_pool_and_server(&helper);
        let (new_pool, _) = lazy_pg_pool_and_server(&helper);
        let manager = DbManager::default();
        let seen_new = manager.refresh_state(&new_pool);
        let old_calls = AtomicUsize::new(0);
        let new_calls = AtomicUsize::new(0);
        let connect_auth = || AppError::ConnectAuth(sqlx::Error::PoolTimedOut);
        manager
            .run_with_password_refresh(
                &server,
                old_pool,
                PasswordRetry::BeforeStatement,
                failing_op(&old_calls, vec![connect_auth]),
            )
            .await
            .unwrap();

        // Act
        let result = manager
            .run_with_password_refresh(
                &server,
                new_pool.clone(),
                PasswordRetry::BeforeStatement,
                failing_op(&new_calls, vec![connect_auth]),
            )
            .await;

        // Assert
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(helper.runs(), 2);
        assert!(manager.refresh_state(&new_pool) != seen_new);
    }

    /// A slow password_command does not delay get_pool for another connection that is open
    #[cfg(unix)]
    #[tokio::test]
    async fn test_slow_password_command_does_not_block_other_connections() {
        // Arrange
        let manager = std::sync::Arc::new(DbManager::default());
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("fast.db");
        std::fs::File::create(&db_path).unwrap();
        let fast: ServerConfig = serde_yaml::from_str(&format!(
            "name: fast\nengine: sqlite\nschema: {}\n",
            db_path.display()
        ))
        .unwrap();
        manager.get_pool(&fast).await.unwrap();
        // The target does not exist, but it is not tried before the command finishes
        let slow: ServerConfig = serde_yaml::from_str(
            "name: slow\nengine: postgres\nhost: 127.0.0.1\nport: 1\n\
             password_command: /bin/sleep 3\n",
        )
        .unwrap();
        let slow_manager = manager.clone();
        let slow_task = tokio::spawn(async move { slow_manager.get_pool(&slow).await });
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;

        // Act
        let started = std::time::Instant::now();
        manager.get_pool(&fast).await.unwrap();

        // Assert
        assert!(
            started.elapsed() < std::time::Duration::from_secs(1),
            "fast connection waited {:?}",
            started.elapsed()
        );
        slow_task.abort();
    }

    /// A password_command that counts its runs and prints the contents of a file
    #[cfg(unix)]
    struct CountingPasswordCommand {
        _dir: tempfile::TempDir,
        password_file: std::path::PathBuf,
        count_file: std::path::PathBuf,
    }

    #[cfg(unix)]
    impl CountingPasswordCommand {
        fn new(password: &str) -> Self {
            let dir = tempfile::tempdir().unwrap();
            let password_file = dir.path().join("password");
            let count_file = dir.path().join("count");
            std::fs::write(&password_file, format!("{password}\n")).unwrap();
            Self {
                _dir: dir,
                password_file,
                count_file,
            }
        }

        fn command(&self) -> String {
            format!(
                "/bin/sh -c 'echo x >> {}; cat {}'",
                self.count_file.display(),
                self.password_file.display()
            )
        }

        fn set_password(&self, password: &str) {
            std::fs::write(&self.password_file, format!("{password}\n")).unwrap();
        }

        fn runs(&self) -> usize {
            std::fs::read_to_string(&self.count_file)
                .map(|s| s.lines().count())
                .unwrap_or(0)
        }
    }

    /// password_command against a real Postgres. Skipped unless QUERYFOLIO_TEST_PG_URL is set:
    ///   QUERYFOLIO_TEST_PG_URL=postgres://postgres:pass@127.0.0.1:5432/postgres \
    ///     cargo test test_password_command_against_postgres
    /// The user needs CREATEROLE, and the server must use password auth (scram-sha-256 / md5)
    /// over TCP: with trust, a rotated password is never rejected and nothing is tested.
    /// Creates a uniquely named role, sequence and function, and drops them at the end.
    #[cfg(unix)]
    #[tokio::test]
    async fn test_password_command_against_postgres() {
        use std::str::FromStr;

        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let admin = PgPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
        let target = PgConnectOptions::from_str(&url).unwrap();
        let role = format!(
            "queryfolio_pwcmd_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let exec = |sql: String| {
            let admin = admin.clone();
            async move {
                sqlx::query(AssertSqlSafe(sql.as_str()))
                    .execute(&admin)
                    .await
                    .unwrap()
            }
        };
        exec(format!("CREATE ROLE {role} LOGIN PASSWORD 'first-pw'")).await;
        // Advances a sequence (not rolled back), then raises the SQLSTATE of a failed login
        exec(format!("CREATE SEQUENCE {role}_seq")).await;
        exec(format!(
            "CREATE FUNCTION {role}_probe() RETURNS int SECURITY DEFINER AS $$ BEGIN \
             PERFORM nextval('{role}_seq'); \
             RAISE EXCEPTION 'raised by a statement' USING ERRCODE = '28P01'; END $$ \
             LANGUAGE plpgsql"
        ))
        .await;

        let helper = CountingPasswordCommand::new("first-pw");
        let yaml = format!(
            "name: pwcmd\nengine: postgres\nhost: {}\nport: {}\nschema: {}\nuser: {role}\n\
             ssl_mode: disable\npassword_command: \"{}\"\n",
            target.get_host(),
            target.get_port(),
            target.get_database().unwrap_or("postgres"),
            helper.command().replace('"', "\\\"")
        );
        let server_pwcmd: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        let mut server_static = server_pwcmd.clone();
        server_static.name = "static".into();
        server_static.password_command = None;
        server_static.password = Some("fifth-pw".into());
        // Closes every connection of the role, so the pool has to open new ones
        let kick = || {
            exec(format!(
                "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE usename = '{role}'"
            ))
        };
        let rotate = |password: &'static str| {
            let exec = &exec;
            let kick = &kick;
            let role = &role;
            async move {
                exec(format!("ALTER ROLE {role} PASSWORD '{password}'")).await;
                kick().await;
            }
        };
        let manager = DbManager::default();
        // Through the same path as the user's queries (an explicit acquire, then the statement)
        let run = |server: &'static str, sql: String| {
            let manager = &manager;
            let server = if server == "pwcmd" { &server_pwcmd } else { &server_static };
            async move {
                manager
                    .with_pool(server, PasswordRetry::BeforeStatement, |pool| {
                        let sql = sql.clone();
                        async move { run_query(&pool, &sql, 10, None, false, false).await }
                    })
                    .await
            }
        };
        let current_user = || async {
            let result = run("pwcmd", "SELECT current_user::text AS u".into()).await?;
            Ok::<_, AppError>(result.rows[0][0].as_str().unwrap().to_string())
        };

        // 1. The first connect runs the command once; a cached pool does not run it again
        assert_eq!(current_user().await.unwrap(), role);
        assert_eq!(current_user().await.unwrap(), role);
        assert_eq!(helper.runs(), 1);

        // 2. The password changes (the token expired): opening a connection is rejected, the
        //    command runs again and the same pool carries on with the new password
        helper.set_password("second-pw");
        rotate("second-pw").await;
        assert_eq!(current_user().await.unwrap(), role);
        assert_eq!(helper.runs(), 2);

        // 3. A statement that raises 28P01 after a side effect is not re-run, and does not
        //    trigger a refresh either
        let err = run("pwcmd", format!("SELECT {role}_probe()")).await.unwrap_err();
        assert!(matches!(err, AppError::Db(_)), "{err:?}");
        assert_eq!(db_error_code(&err), DbErrorCode::Postgres("28P01"), "{err}");
        let calls: i64 =
            sqlx::query_scalar(AssertSqlSafe(format!("SELECT last_value FROM {role}_seq")))
                .fetch_one(&admin)
                .await
                .unwrap();
        assert_eq!(calls, 1, "the function body ran more than once");
        assert_eq!(current_user().await.unwrap(), role);
        assert_eq!(helper.runs(), 2);

        // 4. Single-flight: operations that hit the expiry together run the command once
        helper.set_password("third-pw");
        rotate("third-pw").await;
        let results = futures::future::join_all((0..5).map(|_| current_user())).await;
        for result in results {
            assert_eq!(result.unwrap(), role);
        }
        assert_eq!(helper.runs(), 3);

        // 5. If the refreshed password is wrong too, the command runs once and the auth error
        //    is returned (without the command's output)
        helper.set_password("wrong-pw");
        rotate("fourth-pw").await;
        let err = current_user().await.unwrap_err();
        assert_eq!(db_error_code(&err), DbErrorCode::Postgres("28P01"), "{err}");
        assert!(!err.to_string().contains("wrong-pw"), "{err}");
        assert_eq!(helper.runs(), 4);

        // 6. A static password is never refreshed: the auth error comes back as is
        rotate("fifth-pw").await;
        run("static", "SELECT 1".into()).await.unwrap();
        rotate("sixth-pw").await;
        let err = run("static", "SELECT 1".into()).await.unwrap_err();
        assert_eq!(db_error_code(&err), DbErrorCode::Postgres("28P01"), "{err}");
        assert_eq!(helper.runs(), 4);

        manager.reset().await;
        kick().await;
        exec(format!("DROP FUNCTION {role}_probe()")).await;
        exec(format!("DROP SEQUENCE {role}_seq")).await;
        exec(format!("DROP ROLE {role}")).await;
    }

    /// The MySQL side of test_password_command_against_postgres (refresh after rotation, and a
    /// wrong refreshed password tried once). Skipped unless QUERYFOLIO_TEST_MYSQL_URL is set;
    /// the user needs CREATE USER and PROCESS / CONNECTION_ADMIN (to kill the test user's sessions)
    #[cfg(unix)]
    #[tokio::test]
    async fn test_password_command_against_mysql() {
        use std::str::FromStr;

        let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") else {
            return;
        };
        let admin = MySqlPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
        let target = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
        let user = format!("qf_pwcmd_{}", std::process::id());
        let exec = |sql: String| {
            let admin = admin.clone();
            async move {
                sqlx::query(AssertSqlSafe(sql.as_str()))
                    .execute(&admin)
                    .await
                    .unwrap()
            }
        };
        exec(format!("CREATE USER '{user}'@'%' IDENTIFIED BY 'first-pw'")).await;
        let kick = || {
            let admin = admin.clone();
            let user = user.clone();
            async move {
                let ids: Vec<u64> = sqlx::query_scalar(
                    "SELECT id FROM information_schema.processlist WHERE user = ?",
                )
                .bind(&user)
                .fetch_all(&admin)
                .await
                .unwrap();
                for id in ids {
                    let _ = sqlx::query(AssertSqlSafe(format!("KILL {id}")))
                        .execute(&admin)
                        .await;
                }
            }
        };
        let rotate = |password: &'static str| {
            let exec = &exec;
            let kick = &kick;
            let user = &user;
            async move {
                exec(format!("ALTER USER '{user}'@'%' IDENTIFIED BY '{password}'")).await;
                kick().await;
            }
        };

        let helper = CountingPasswordCommand::new("first-pw");
        let yaml = format!(
            "name: pwcmd\nengine: mysql\nhost: {}\nport: {}\nuser: {user}\n\
             password_command: \"{}\"\n",
            target.get_host(),
            target.get_port(),
            helper.command().replace('"', "\\\"")
        );
        let server: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        let manager = DbManager::default();
        let select_one = || async {
            let result = manager
                .with_pool(&server, PasswordRetry::BeforeStatement, |pool| async move {
                    run_query(&pool, "SELECT 1 AS one", 10, None, false, false).await
                })
                .await?;
            Ok::<_, AppError>(result.rows[0][0].as_i64().unwrap())
        };

        assert_eq!(select_one().await.unwrap(), 1);
        assert_eq!(helper.runs(), 1);

        helper.set_password("second-pw");
        rotate("second-pw").await;
        assert_eq!(select_one().await.unwrap(), 1);
        assert_eq!(helper.runs(), 2);

        helper.set_password("wrong-pw");
        rotate("third-pw").await;
        let err = select_one().await.unwrap_err();
        assert_eq!(db_error_code(&err), DbErrorCode::MySql(1045), "{err}");
        assert_eq!(helper.runs(), 3);

        manager.reset().await;
        kick().await;
        exec(format!("DROP USER '{user}'@'%'")).await;
    }

    #[test]
    fn test_session_statement_rejection_outside_a_transaction() {
        for sql in [
            "BEGIN",
            "begin;",
            "-- open it\nBEGIN TRANSACTION",
            "START TRANSACTION",
            "START TRANSACTION READ ONLY",
            "COMMIT",
            "END",
            "ROLLBACK",
            "ROLLBACK TO SAVEPOINT a",
            "SAVEPOINT a",
            "RELEASE SAVEPOINT a",
            "SET search_path TO app",
            "SET @x = 1",
            "set session sql_mode = ''",
            "LOCK TABLES t WRITE",
            "UNLOCK TABLES",
            "RESET ALL",
        ] {
            let reason = session_statement_rejection(sql, Engine::MySql, false);
            assert!(reason.is_some(), "{sql} should be refused outside a transaction");
            assert!(reason.unwrap().contains("Manual"), "{sql}: the message points at Manual");
        }
        for sql in [
            "SELECT 1",
            "UPDATE t SET v = 1 WHERE id = 1",
            "START SLAVE",
            "SET GLOBAL max_connections = 200",
            "SET PERSIST max_connections = 200",
            "SET @@global.max_connections = 200",
            "SET PASSWORD = 'x'",
            "-- BEGIN\nSELECT 'BEGIN'",
            "\\dt",
            "settings_table",
        ] {
            assert_eq!(session_statement_rejection(sql, Engine::MySql, false), None, "{sql}");
        }
    }

    #[test]
    fn test_session_statement_rejection_inside_a_transaction() {
        for sql in [
            "BEGIN",
            "START TRANSACTION",
            "COMMIT",
            "commit work",
            "END",
            "ABORT",
            "ROLLBACK",
            "ROLLBACK WORK",
            "SET autocommit = 1",
            "SET @@autocommit = 0",
            "SET LOCAL autocommit = 1",
            "SET @x = 1, autocommit = 1",
            "START /* comment */ TRANSACTION",
            "PREPARE TRANSACTION 'x'",
        ] {
            assert!(session_statement_rejection(sql, Engine::MySql, true).is_some(), "{sql}");
        }
        for sql in [
            "SELECT 1",
            "UPDATE t SET v = 1 WHERE id = 1",
            "SAVEPOINT a",
            "RELEASE SAVEPOINT a",
            "ROLLBACK TO SAVEPOINT a",
            "ROLLBACK TO a",
            "ROLLBACK WORK TO SAVEPOINT a",
            "ROLLBACK TRANSACTION TO SAVEPOINT a",
            "SET search_path TO app",
            "SET @x = 1",
            "SET @note = 'autocommit'",
            "LOCK TABLE t IN SHARE MODE",
        ] {
            assert_eq!(session_statement_rejection(sql, Engine::MySql, true), None, "{sql}");
        }
    }

    /// The (still percent-encoded) password of a `scheme://user:password@host/...` test URL
    fn url_password(url: &str) -> Option<String> {
        let userinfo = url.split_once("://")?.1.rsplit_once('@')?.0;
        userinfo.split_once(':').map(|(_, password)| password.to_string())
    }

    /// The single value in the first cell of a result
    fn single_value(result: &QueryResult) -> serde_json::Value {
        result.rows[0][0].clone()
    }

    /// UPDATE → SELECT → Rollback / Commit on a manual transaction (CYBERNEURA-DEV-1398), through
    /// the paths the app uses (DbManager::begin_transaction, run_query_in_transaction, the pool
    /// for everything else). `table` must exist with the row (id 1, v 1)
    async fn check_manual_transaction(server: &ServerConfig, table: &str) {
        let manager = DbManager::default();
        let registry = CancelRegistry::default();
        let in_tx = |tx: &ManualTransaction, sql: String| {
            let registry = &registry;
            let tx = tx.clone();
            async move {
                run_query_in_transaction(
                    &tx,
                    registry,
                    &server.name,
                    &sql,
                    10,
                    None,
                    ReadonlyGuard::Off,
                    false,
                )
                .await
            }
        };
        let on_pool = |sql: String| {
            let manager = &manager;
            async move {
                manager
                    .with_pool(server, PasswordRetry::BeforeStatement, |pool| {
                        let sql = sql.clone();
                        async move { run_query(&pool, &sql, 10, None, false, false).await }
                    })
                    .await
                    .unwrap()
            }
        };
        let select = format!("SELECT v FROM {table} WHERE id = 1");
        let update = |v: i32| format!("UPDATE {table} SET v = {v} WHERE id = 1");

        // Rollback undoes the update, which its own session saw and the pool did not
        let id = manager.begin_transaction(server).await.unwrap();
        assert_eq!(manager.begin_transaction(server).await.unwrap(), id, "one per connection");
        let tx = manager.transaction(&server.name).await.unwrap();
        let updated = in_tx(&tx, update(2)).await.unwrap();
        assert_eq!(updated.affected_rows, Some(1));
        assert_eq!(single_value(&in_tx(&tx, select.clone()).await.unwrap()), 2);
        assert_eq!(single_value(&on_pool(select.clone()).await), 1);
        manager.end_transaction(&server.name, id, false).await.unwrap();
        assert!(manager.open_transactions().await.is_empty());
        assert_eq!(single_value(&on_pool(select.clone()).await), 1);
        // The ended id is gone, also for statements still holding the old transaction's id
        assert!(matches!(
            manager.end_transaction(&server.name, id, true).await,
            Err(AppError::TransactionEnded)
        ));

        // Commit keeps it
        let id = manager.begin_transaction(server).await.unwrap();
        let tx = manager.transaction(&server.name).await.unwrap();
        in_tx(&tx, update(3)).await.unwrap();
        manager.end_transaction(&server.name, id, true).await.unwrap();
        assert_eq!(single_value(&on_pool(select.clone()).await), 3);

        // The agent's read-only wrapper never runs inside the transaction (it would open and
        // roll back a second one)
        manager.begin_transaction(server).await.unwrap();
        let tx = manager.transaction(&server.name).await.unwrap();
        let agent = run_query_in_transaction(
            &tx,
            &registry,
            &server.name,
            &select,
            10,
            None,
            ReadonlyGuard::Agent,
            false,
        )
        .await;
        assert!(matches!(agent, Err(AppError::Session(_))));

        // A session closed after a statement (the database stopped answering) is forgotten:
        // the connection is back in Auto and Manual starts a new transaction
        *tx.conn.lock().await = None;
        assert!(manager.open_transactions().await.is_empty());
        assert!(manager.transaction(&server.name).await.is_none());
        let id = manager.begin_transaction(server).await.unwrap();
        let tx = manager.transaction(&server.name).await.unwrap();

        // Disconnecting drops the transaction: nothing of it is committed
        in_tx(&tx, update(4)).await.unwrap();
        drop(tx);
        manager.disconnect(&server.name).await;
        assert!(manager.open_transactions().await.is_empty());
        assert!(matches!(
            manager.end_transaction(&server.name, id, false).await,
            Err(AppError::TransactionEnded)
        ));
        assert_eq!(single_value(&on_pool(select.clone()).await), 3);
        manager.reset().await;
    }

    /// Runs one statement on the connection's open manual transaction
    async fn run_in_open_transaction(
        manager: &DbManager,
        server: &ServerConfig,
        sql: &str,
    ) -> Result<QueryResult, AppError> {
        let tx = manager.transaction(&server.name).await.unwrap();
        run_query_in_transaction(
            &tx,
            &CancelRegistry::default(),
            &server.name,
            sql,
            10,
            None,
            ReadonlyGuard::Off,
            false,
        )
        .await
    }

    #[tokio::test]
    async fn test_manual_transaction_sqlite() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("tx.db");
        // The path is set after parsing: a Windows path's backslashes are escapes in YAML
        let mut server: ServerConfig =
            serde_yaml::from_str("name: lite\nengine: sqlite\n").unwrap();
        server.schema = Some(path.display().to_string());
        {
            let pool = SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(
                    SqliteConnectOptions::new().filename(&path).create_if_missing(true),
                )
                .await
                .unwrap();
            sqlx::query("CREATE TABLE tx_probe (id INTEGER PRIMARY KEY, v INTEGER)")
                .execute(&pool)
                .await
                .unwrap();
            sqlx::query("INSERT INTO tx_probe VALUES (1, 1)").execute(&pool).await.unwrap();
            pool.close().await;
        }
        check_manual_transaction(&server, "tx_probe").await;

        // A conflict clause that rolls back ends SQLite's transaction by itself: the error
        // says so, and a new transaction is open, so the next update does not auto-commit
        let manager = DbManager::default();
        let id = manager.begin_transaction(&server).await.unwrap();
        run_in_open_transaction(&manager, &server, "UPDATE tx_probe SET v = 5 WHERE id = 1")
            .await
            .unwrap();
        let conflict =
            run_in_open_transaction(&manager, &server, "INSERT OR ROLLBACK INTO tx_probe VALUES (1, 9)")
                .await;
        match conflict {
            Err(AppError::Session(message)) => assert!(message.contains("rolled back"), "{message}"),
            other => panic!("expected the rollback note, got {other:?}"),
        }
        run_in_open_transaction(&manager, &server, "UPDATE tx_probe SET v = 6 WHERE id = 1")
            .await
            .unwrap();
        manager.end_transaction(&server.name, id, false).await.unwrap();
        let fresh = DbManager::default();
        let value = fresh
            .with_pool(&server, PasswordRetry::BeforeStatement, |pool| async move {
                run_query(&pool, "SELECT v FROM tx_probe WHERE id = 1", 10, None, false, false)
                    .await
            })
            .await
            .unwrap();
        assert_eq!(single_value(&value), 3, "neither update was committed");
    }

    #[test]
    fn test_manual_transaction_engines() {
        for engine in [Engine::MySql, Engine::Postgres, Engine::Sqlite] {
            assert!(supports_manual_transaction(engine));
            assert!(crate::engines::capabilities(engine).supports_manual_transaction);
        }
        for engine in [
            Engine::MsSql,
            Engine::DuckDb,
            Engine::Redis,
            Engine::Elasticsearch,
            Engine::DynamoDb,
        ] {
            assert!(!supports_manual_transaction(engine));
            assert!(!crate::engines::capabilities(engine).supports_manual_transaction);
        }
    }

    /// check_manual_transaction against a real PostgreSQL. Skipped unless QUERYFOLIO_TEST_PG_URL
    /// is set (pgserver works, see AGENTS.md)
    #[tokio::test]
    async fn test_manual_transaction_postgres() {
        use std::str::FromStr;
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let admin = PgPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
        let target = PgConnectOptions::from_str(&url).unwrap();
        let table = format!("qf_tx_probe_{}", std::process::id());
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, v int)"
        )))
        .execute(&admin)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!("INSERT INTO {table} VALUES (1, 1)")))
            .execute(&admin)
            .await
            .unwrap();
        let yaml = format!(
            "name: pgtx\nengine: postgres\nhost: {}\nport: {}\nschema: {}\nuser: {}\n\
             ssl_mode: disable\n",
            target.get_host(),
            target.get_port(),
            target.get_database().unwrap_or("postgres"),
            target.get_username(),
        );
        let mut server: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        server.password = url_password(&url);
        check_manual_transaction(&server, &table).await;

        // A guarded statement in a manual transaction runs in a read-only savepoint
        // (CYBERNEURA-DEV-1519): `nextval` is refused, the transaction survives the error and
        // can still write afterwards with the guard off
        {
            let manager = DbManager::default();
            let id = manager.begin_transaction(&server).await.unwrap();
            let seq = format!("{table}_seq");
            sqlx::query(AssertSqlSafe(format!("CREATE SEQUENCE {seq}")))
                .execute(&admin)
                .await
                .unwrap();
            let tx = manager.transaction(&server.name).await.unwrap();
            let guarded = |sql: String, guard: ReadonlyGuard| {
                let tx = &tx;
                let name = &server.name;
                async move {
                    run_query_in_transaction(
                        tx,
                        &CancelRegistry::default(),
                        name,
                        &sql,
                        10,
                        None,
                        guard,
                        false,
                    )
                    .await
                }
            };
            for guard in [ReadonlyGuard::Switch, ReadonlyGuard::Config] {
                let err = guarded(format!("SELECT nextval('{seq}')"), guard)
                    .await
                    .unwrap_err()
                    .to_string();
                assert!(err.contains("read-only transaction"), "{err}");
                guarded("SELECT 1".into(), guard).await.unwrap();
            }
            guarded(format!("UPDATE {table} SET v = 9 WHERE id = 1"), ReadonlyGuard::Off)
                .await
                .unwrap();
            // Each guarded run released its savepoint: none is left to release (this fails
            // the transaction, so it goes last before the rollback)
            let err = guarded("RELEASE SAVEPOINT _sqlx_savepoint_1".into(), ReadonlyGuard::Off)
                .await
                .unwrap_err()
                .to_string();
            assert!(err.contains("does not exist"), "{err}");
            manager.end_transaction(&server.name, id, false).await.unwrap();
            let last: i64 = sqlx::query_scalar(AssertSqlSafe(format!(
                "SELECT last_value FROM {seq}"
            )))
            .fetch_one(&admin)
            .await
            .unwrap();
            assert_eq!(last, 1, "the sequence did not advance");
            sqlx::query(AssertSqlSafe(format!("DROP SEQUENCE {seq}")))
                .execute(&admin)
                .await
                .unwrap();
        }

        // After an error PostgreSQL refuses the transaction's statements; ROLLBACK TO SAVEPOINT
        // still reaches it (the cancel target is not read per statement), and committing a
        // failed transaction is reported as not committed
        let manager = DbManager::default();
        let id = manager.begin_transaction(&server).await.unwrap();
        let run = |sql: String| {
            let manager = &manager;
            let server = &server;
            async move { run_in_open_transaction(manager, server, &sql).await }
        };
        run(format!("UPDATE {table} SET v = 7 WHERE id = 1")).await.unwrap();
        run("SAVEPOINT before_error".into()).await.unwrap();
        assert!(run("SELECT 1 / 0".into()).await.is_err());
        run("ROLLBACK TO SAVEPOINT before_error".into()).await.unwrap();
        assert_eq!(
            single_value(&run(format!("SELECT v FROM {table} WHERE id = 1")).await.unwrap()),
            7
        );
        assert!(run("SELECT 1 / 0".into()).await.is_err());
        match manager.end_transaction(&server.name, id, true).await {
            Err(AppError::Session(message)) => assert!(message.contains("Not committed")),
            other => panic!("expected not committed, got {other:?}"),
        }
        let v: i32 =
            sqlx::query_scalar(AssertSqlSafe(format!("SELECT v FROM {table} WHERE id = 1")))
                .fetch_one(&admin)
                .await
                .unwrap();
        assert_eq!(v, 3);

        // A COMMIT that slips past the keyword checks (here: a second statement with every
        // guard off) is caught on the database: the run reports it and a new transaction is
        // open, so the next update does not auto-commit
        let id = manager.begin_transaction(&server).await.unwrap();
        let tx = manager.transaction(&server.name).await.unwrap();
        let slipped = run_query_in_transaction(
            &tx,
            &CancelRegistry::default(),
            &server.name,
            &format!("UPDATE {table} SET v = 8 WHERE id = 1; COMMIT"),
            10,
            None,
            ReadonlyGuard::Off,
            true,
        )
        .await;
        match slipped {
            Err(AppError::Session(message)) => {
                assert!(message.contains("ended the manual transaction"), "{message}")
            }
            other => panic!("expected the ended note, got {other:?}"),
        }
        run(format!("UPDATE {table} SET v = 9 WHERE id = 1")).await.unwrap();
        manager.end_transaction(&server.name, id, false).await.unwrap();
        let v: i32 =
            sqlx::query_scalar(AssertSqlSafe(format!("SELECT v FROM {table} WHERE id = 1")))
                .fetch_one(&admin)
                .await
                .unwrap();
        assert_eq!(v, 8, "the slipped COMMIT kept 8, the update after it was rolled back");
        sqlx::query(AssertSqlSafe(format!("DROP TABLE {table}")))
            .execute(&admin)
            .await
            .unwrap();
    }

    /// check_manual_transaction against a real MySQL. Skipped unless QUERYFOLIO_TEST_MYSQL_URL
    /// is set
    #[tokio::test]
    async fn test_manual_transaction_mysql() {
        use std::str::FromStr;
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") else {
            return;
        };
        let admin = MySqlPoolOptions::new().max_connections(1).connect(&url).await.unwrap();
        let target = sqlx::mysql::MySqlConnectOptions::from_str(&url).unwrap();
        let table = format!("qf_tx_probe_{}", std::process::id());
        sqlx::query(AssertSqlSafe(format!(
            "CREATE TABLE {table} (id int PRIMARY KEY, v int) ENGINE=InnoDB"
        )))
        .execute(&admin)
        .await
        .unwrap();
        sqlx::query(AssertSqlSafe(format!("INSERT INTO {table} VALUES (1, 1)")))
            .execute(&admin)
            .await
            .unwrap();
        let yaml = format!(
            "name: mytx\nengine: mysql\nhost: {}\nport: {}\nschema: {}\nuser: {}\n\
             ssl_mode: disable\n",
            target.get_host(),
            target.get_port(),
            target.get_database().unwrap_or(""),
            target.get_username(),
        );
        let mut server: ServerConfig = serde_yaml::from_str(&yaml).unwrap();
        server.password = url_password(&url);
        check_manual_transaction(&server, &table).await;
        sqlx::query(AssertSqlSafe(format!("DROP TABLE {table}")))
            .execute(&admin)
            .await
            .unwrap();
    }
}
