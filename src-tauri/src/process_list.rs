//! Server process list (the PROCESS LIST pane, CYBERNEURA-DEV-1144).
//!
//! - MySQL: `SHOW FULL PROCESSLIST`, plus `performance_schema.data_lock_waits` for who waits on
//!   whom (when it can be read)
//! - PostgreSQL: `pg_stat_activity`, with `pg_blocking_pids()` for sessions waiting on a lock
//!
//! Fetched on a pooled connection that is not registered with `QueryRuns`, so it works while a
//! query is running on the same connection (the running query holds one of the pool's
//! connections; this takes another). The rows are normalized into `ProcessInfo` and sorted so
//! that the busiest (non-idle, longest running) come first.

use serde::Serialize;
use sqlx::{AssertSqlSafe, Column, Executor, Row};

use crate::db::{mysql_value_to_json, pg_value_to_json, DbPool};
use crate::error::AppError;

/// One column of the raw row, for the detail view.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProcessField {
    pub name: String,
    pub value: Option<String>,
}

/// One server process / session, normalized across engines.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ProcessInfo {
    /// Process id (MySQL Id / PostgreSQL pid). A string so that BIGINT UNSIGNED ids survive
    /// the trip to JavaScript
    pub id: String,
    pub user: Option<String>,
    pub host: Option<String>,
    pub db: Option<String>,
    /// MySQL Command (Query / Sleep / ...) / PostgreSQL state (active / idle / ...), or the
    /// backend_type for PostgreSQL background processes, which have no state
    pub command: Option<String>,
    /// Seconds in the current state (MySQL Time / PostgreSQL now() - query_start or state_change)
    pub time_secs: Option<i64>,
    /// MySQL State / PostgreSQL wait event ("Type: Event")
    pub state: Option<String>,
    /// The statement being run (MySQL Info / PostgreSQL query)
    pub info: Option<String>,
    /// Whether the process is not using the server (MySQL Sleep / Daemon / Binlog Dump,
    /// PostgreSQL idle and background processes). The pane hides these by default
    pub idle: bool,
    /// Ids of the sessions this one is waiting on for a lock (CYBERNEURA-DEV-1539): the holders,
    /// and on PostgreSQL also sessions queued ahead of it for a conflicting lock. Empty when it
    /// is not waiting, and when the server does not tell (MySQL without a readable
    /// performance_schema, MariaDB). An id may not be in the list: the session that fetched the
    /// list is left out, and "0" is a PostgreSQL prepared transaction (no session to point at)
    pub blocked_by: Vec<String>,
    /// All columns as returned by the server, for the detail view
    pub fields: Vec<ProcessField>,
}

/// Returns the process list of the connection's server, busiest first.
/// The connection used to fetch the list itself is left out.
pub async fn fetch_processes(pool: &DbPool) -> Result<Vec<ProcessInfo>, AppError> {
    let mut processes = match pool {
        DbPool::MySql(p) => fetch_mysql(p).await?,
        DbPool::Postgres(p) => fetch_postgres(p).await?,
        _ => {
            return Err(AppError::Config(
                "The process list is only available for MySQL and PostgreSQL connections".into(),
            ))
        }
    };
    sort_processes(&mut processes);
    Ok(processes)
}

async fn fetch_mysql(pool: &sqlx::MySqlPool) -> Result<Vec<ProcessInfo>, AppError> {
    // Both statements on the same connection, so that its own row can be left out
    let mut conn = pool.acquire().await?;
    // CONNECTION_ID() is BIGINT UNSIGNED; fall back to i64 as db.rs does
    let row = sqlx::query("SELECT CONNECTION_ID()")
        .fetch_one(&mut *conn)
        .await?;
    let own_id: u64 = match row.try_get::<u64, _>(0) {
        Ok(id) => id,
        Err(_) => row.try_get::<i64, _>(0)? as u64,
    };
    // SHOW PROCESSLIST is not supported by the prepared statement protocol on every server
    // version, so send it as a plain text query. Called through Executor (rather than
    // RawSql::fetch_all) because the latter's bounds make the Tauri command's future fail the
    // `Send` check ("implementation of `Executor` is not general enough")
    let rows = (&mut *conn)
        .fetch_all(sqlx::raw_sql("SHOW FULL PROCESSLIST"))
        .await?;
    // Who waits on whom. Best effort: an error here (MySQL 5.7, MariaDB, no privilege on
    // performance_schema) leaves the list as it was before this existed
    let waits = match (&mut *conn)
        .fetch_all(sqlx::raw_sql(MYSQL_LOCK_WAITS_SQL))
        .await
    {
        Ok(rows) => rows
            .iter()
            .filter_map(|row| {
                Some((
                    json_to_text(mysql_value_to_json(row, 0))?,
                    json_to_text(mysql_value_to_json(row, 1))?,
                ))
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    let own_id = own_id.to_string();
    let mut processes: Vec<ProcessInfo> = rows
        .iter()
        .map(|row| {
            let fields = (0..row.len())
                .map(|i| ProcessField {
                    name: row.column(i).name().to_string(),
                    value: json_to_text(mysql_value_to_json(row, i)),
                })
                .collect();
            mysql_process(fields)
        })
        .filter(|p| p.id != own_id)
        .collect();
    apply_lock_waits(&mut processes, &waits);
    Ok(processes)
}

/// InnoDB row lock waits as (waiting PROCESSLIST_ID, blocking PROCESSLIST_ID), MySQL 8.0+.
/// One row per pair of locks, so a pair of sessions can repeat. Metadata lock waits
/// ("Waiting for table metadata lock") are not in this table. CAST to CHAR so the ids arrive as
/// text whatever the integer type
const MYSQL_LOCK_WAITS_SQL: &str = "SELECT CAST(r.PROCESSLIST_ID AS CHAR), \
     CAST(b.PROCESSLIST_ID AS CHAR) \
     FROM performance_schema.data_lock_waits w \
     JOIN performance_schema.threads r ON r.THREAD_ID = w.REQUESTING_THREAD_ID \
     JOIN performance_schema.threads b ON b.THREAD_ID = w.BLOCKING_THREAD_ID \
     WHERE r.PROCESSLIST_ID IS NOT NULL AND b.PROCESSLIST_ID IS NOT NULL";

/// Fills `blocked_by` from (waiting id, blocking id) pairs.
fn apply_lock_waits(processes: &mut [ProcessInfo], waits: &[(String, String)]) {
    // Grouped once: under contention the table has a row per pair of locks
    let mut by_waiting: std::collections::HashMap<&str, Vec<&str>> =
        std::collections::HashMap::new();
    for (waiting, blocking) in waits {
        by_waiting.entry(waiting).or_default().push(blocking);
    }
    for p in processes.iter_mut() {
        p.blocked_by = match by_waiting.get(p.id.as_str()) {
            Some(ids) => blocker_ids(ids.iter().copied(), &p.id),
            None => Vec::new(),
        };
    }
}

/// The distinct blocker ids, in the order given. Leaves out the session itself and anything that
/// is not a number. 0 stays: `pg_blocking_pids` reports a prepared transaction that way, and a
/// wait with no blocker shown would read as "nobody to stop".
fn blocker_ids<'a>(ids: impl Iterator<Item = &'a str>, own: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for id in ids {
        let id = id.trim();
        if id == own || id.parse::<u64>().is_err() {
            continue;
        }
        if !out.iter().any(|x| x == id) {
            out.push(id.to_string());
        }
    }
    out
}

/// What to do to another session from the PROCESS LIST pane (CYBERNEURA-DEV-1399).
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProcessAction {
    /// Stop the statement the session is running; the connection stays
    /// (MySQL `KILL QUERY` / PostgreSQL `pg_cancel_backend`)
    CancelQuery,
    /// Close the session's connection (MySQL `KILL` / PostgreSQL `pg_terminate_backend`)
    KillConnection,
}

/// The id as a number, or an error. **The MySQL statement is built from this number**, never from
/// the string the frontend sent (KILL does not take a placeholder), so anything that is not a plain
/// decimal is rejected here.
fn parse_process_id(id: &str) -> Result<u64, AppError> {
    let trimmed = id.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(AppError::Config(format!("Invalid process id: {id}")));
    }
    trimmed
        .parse::<u64>()
        .map_err(|_| AppError::Config(format!("Invalid process id: {id}")))
}

/// The MySQL statement for the action. `id` is already a number, so the formatted string cannot
/// carry anything else.
fn mysql_signal_sql(action: ProcessAction, id: u64) -> String {
    match action {
        ProcessAction::CancelQuery => format!("KILL QUERY {id}"),
        ProcessAction::KillConnection => format!("KILL {id}"),
    }
}

/// Cancels the statement of / terminates another session. Runs on a pooled connection that is
/// not registered with `QueryRuns`, like the list itself.
///
/// Returns false when PostgreSQL reports that it did not signal the process (the pid is gone).
/// Errors (no such thread on MySQL, missing privilege on either) are returned as they are, so the
/// pane can show the server's message.
pub async fn signal_process(
    pool: &DbPool,
    id: &str,
    action: ProcessAction,
) -> Result<bool, AppError> {
    let id = parse_process_id(id)?;
    match pool {
        DbPool::MySql(p) => {
            // KILL is not supported by the prepared statement protocol on every server version;
            // send it as a plain text query (the same reason as SHOW FULL PROCESSLIST above)
            let mut conn = p.acquire().await?;
            (&mut *conn)
                .execute(sqlx::raw_sql(AssertSqlSafe(mysql_signal_sql(action, id))))
                .await?;
            Ok(true)
        }
        DbPool::Postgres(p) => {
            // pid is int4 on the server
            let pid = i32::try_from(id)
                .map_err(|_| AppError::Config(format!("Invalid process id: {id}")))?;
            // Qualified with pg_catalog: a same-named function in a schema earlier in the
            // search_path would otherwise run instead, with this role's privileges
            let sql = match action {
                ProcessAction::CancelQuery => "SELECT pg_catalog.pg_cancel_backend($1)",
                ProcessAction::KillConnection => "SELECT pg_catalog.pg_terminate_backend($1)",
            };
            let row = sqlx::query(sql).bind(pid).fetch_one(p).await?;
            Ok(row.try_get::<bool, _>(0)?)
        }
        _ => Err(AppError::Config(
            "The process list is only available for MySQL and PostgreSQL connections".into(),
        )),
    }
}

/// Builds a ProcessInfo from the columns of a SHOW FULL PROCESSLIST row
/// (Id, User, Host, db, Command, Time, State, Info; MariaDB adds Progress).
fn mysql_process(fields: Vec<ProcessField>) -> ProcessInfo {
    let get = |name: &str| field(&fields, name);
    let command = get("Command");
    let idle = command.as_deref().is_some_and(mysql_command_is_idle)
        || get("State").as_deref().is_some_and(mysql_state_is_idle);
    ProcessInfo {
        id: get("Id").unwrap_or_default(),
        user: get("User"),
        host: get("Host"),
        db: get("db"),
        time_secs: get("Time").and_then(|t| t.trim().parse().ok()),
        state: get("State").filter(|s| !s.is_empty()),
        info: get("Info"),
        command,
        idle,
        blocked_by: Vec::new(),
        fields,
    }
}

/// Commands that do not use the server: idle connections (Sleep), the event scheduler and
/// other daemons (Daemon), and replication senders waiting for binlog events (Binlog Dump)
fn mysql_command_is_idle(command: &str) -> bool {
    ["Sleep", "Daemon", "Binlog Dump", "Binlog Dump GTID"]
        .iter()
        .any(|c| command.eq_ignore_ascii_case(c))
}

/// Only known replication event waits are idle. Lock, dependency, retry and delay waits
/// remain active so that replication problems are still visible without Show idle.
fn mysql_state_is_idle(state: &str) -> bool {
    [
        "Waiting for an event from Coordinator",
        "Slave has read all relay log; waiting for more updates",
        "Replica has read all relay log; waiting for more updates",
        "Waiting for master to send event",
        "Waiting for source to send event",
    ]
    .iter()
    .any(|idle| state.trim().eq_ignore_ascii_case(idle))
}

/// Seconds in the current state: since the statement started for active sessions, since the
/// last state change otherwise. Casts keep the column types the same on every version
/// (EXTRACT returns numeric from PG 14, double precision before).
///
/// `blocked_by`: pg_blocking_pids (9.6+) takes the lock manager's locks while it runs, so it is
/// only called for sessions that are waiting on a lock.
const PG_ACTIVITY_SQL: &str = "SELECT pid::bigint AS pid, \
     usename::text AS usename, \
     CASE WHEN client_addr IS NULL THEN NULL \
          ELSE host(client_addr) || ':' || client_port::text END AS client, \
     datname::text AS datname, \
     state, \
     backend_type, \
     CAST(EXTRACT(EPOCH FROM clock_timestamp() - COALESCE( \
          CASE WHEN state = 'active' THEN query_start ELSE state_change END, \
          backend_start)) AS bigint) AS seconds, \
     CASE WHEN wait_event IS NULL THEN NULL \
          ELSE wait_event_type || ': ' || wait_event END AS wait_event, \
     query, \
     application_name, \
     backend_start::text AS backend_start, \
     xact_start::text AS xact_start, \
     query_start::text AS query_start, \
     state_change::text AS state_change, \
     CASE WHEN wait_event_type = 'Lock' \
          THEN pg_catalog.array_to_string(pg_catalog.pg_blocking_pids(pid), ',') END AS blocked_by \
     FROM pg_stat_activity \
     WHERE pid <> pg_backend_pid()";

async fn fetch_postgres(pool: &sqlx::PgPool) -> Result<Vec<ProcessInfo>, AppError> {
    let rows = sqlx::query(PG_ACTIVITY_SQL).fetch_all(pool).await?;
    Ok(rows
        .iter()
        .map(|row| {
            let fields = (0..row.len())
                .map(|i| ProcessField {
                    name: row.column(i).name().to_string(),
                    value: json_to_text(pg_value_to_json(row, i)),
                })
                .collect();
            pg_process(fields)
        })
        .collect())
}

/// Builds a ProcessInfo from a PG_ACTIVITY_SQL row.
fn pg_process(fields: Vec<ProcessField>) -> ProcessInfo {
    let get = |name: &str| field(&fields, name);
    let state = get("state");
    let backend_type = get("backend_type");
    // Background processes (autovacuum, walwriter, ...) have no state and are not serving a
    // client. Sessions of other users that this role may not inspect have neither state nor
    // backend_type (query reads "<insufficient privilege>"): their state is unknown, not
    // idle, so they stay visible. So do client backends without a state, and "idle in
    // transaction" (it holds locks and a snapshot)
    let idle = match (state.as_deref(), backend_type.as_deref()) {
        (Some(s), _) => s == "idle",
        (None, Some(kind)) => kind != "client backend",
        (None, None) => false,
    };
    ProcessInfo {
        id: get("pid").unwrap_or_default(),
        user: get("usename"),
        host: get("client"),
        db: get("datname"),
        command: state.or(backend_type),
        time_secs: get("seconds").and_then(|t| t.trim().parse().ok()),
        state: get("wait_event"),
        info: get("query").filter(|q| !q.is_empty()),
        idle,
        blocked_by: get("blocked_by")
            .map(|list| blocker_ids(list.split(','), &get("pid").unwrap_or_default()))
            .unwrap_or_default(),
        fields,
    }
}

/// Looks up a column by name, ignoring case (the case of SHOW PROCESSLIST's column names
/// differs between MySQL and MariaDB versions)
fn field(fields: &[ProcessField], name: &str) -> Option<String> {
    fields
        .iter()
        .find(|f| f.name.eq_ignore_ascii_case(name))
        .and_then(|f| f.value.clone())
}

fn json_to_text(value: serde_json::Value) -> Option<String> {
    match value {
        serde_json::Value::Null => None,
        serde_json::Value::String(s) => Some(s),
        other => Some(other.to_string()),
    }
}

/// Busiest first: processes using the server before idle ones, then the longest running,
/// then by id so the order is stable between refreshes.
fn sort_processes(processes: &mut [ProcessInfo]) {
    processes.sort_by(|a, b| {
        a.idle
            .cmp(&b.idle)
            .then_with(|| b.time_secs.unwrap_or(-1).cmp(&a.time_secs.unwrap_or(-1)))
            .then_with(|| match (a.id.parse::<u64>(), b.id.parse::<u64>()) {
                (Ok(x), Ok(y)) => x.cmp(&y),
                _ => a.id.cmp(&b.id),
            })
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fields(pairs: &[(&str, Option<&str>)]) -> Vec<ProcessField> {
        pairs
            .iter()
            .map(|(name, value)| ProcessField {
                name: name.to_string(),
                value: value.map(str::to_string),
            })
            .collect()
    }

    fn mysql_row(id: &str, command: &str, time: &str, info: Option<&str>) -> ProcessInfo {
        mysql_process(fields(&[
            ("Id", Some(id)),
            ("User", Some("app")),
            ("Host", Some("10.0.0.1:5000")),
            ("db", None),
            ("Command", Some(command)),
            ("Time", Some(time)),
            ("State", Some("")),
            ("Info", info),
        ]))
    }

    #[test]
    fn test_mysql_process_normalizes_columns() {
        let p = mysql_row("42", "Query", "17", Some("SELECT SLEEP(100)"));
        assert_eq!(p.id, "42");
        assert_eq!(p.user.as_deref(), Some("app"));
        assert_eq!(p.host.as_deref(), Some("10.0.0.1:5000"));
        assert_eq!(p.db, None);
        assert_eq!(p.command.as_deref(), Some("Query"));
        assert_eq!(p.time_secs, Some(17));
        // An empty State means "nothing to report"
        assert_eq!(p.state, None);
        assert_eq!(p.info.as_deref(), Some("SELECT SLEEP(100)"));
        assert!(!p.idle);
        assert_eq!(p.fields.len(), 8);
    }

    #[test]
    fn test_mysql_column_lookup_ignores_case() {
        // Some MariaDB versions report "ID" / "DB"
        let p = mysql_process(fields(&[
            ("ID", Some("7")),
            ("DB", Some("shop")),
            ("COMMAND", Some("Sleep")),
            ("TIME", Some("3")),
        ]));
        assert_eq!(p.id, "7");
        assert_eq!(p.db.as_deref(), Some("shop"));
        assert_eq!(p.time_secs, Some(3));
        assert!(p.idle);
    }

    #[test]
    fn test_mysql_idle_commands() {
        for command in [
            "Sleep",
            "Daemon",
            "Binlog Dump",
            "Binlog Dump GTID",
            "sleep",
        ] {
            assert!(mysql_command_is_idle(command), "{command}");
        }
        for command in ["Query", "Execute", "Connect", "Killed"] {
            assert!(!mysql_command_is_idle(command), "{command}");
        }
    }

    #[test]
    fn test_mysql_replication_event_waits_are_idle() {
        for state in [
            "Waiting for an event from Coordinator",
            "Slave has read all relay log; waiting for more updates",
            "Replica has read all relay log; waiting for more updates",
            "Waiting for master to send event",
            "Waiting for source to send event",
            "  waiting for an event from coordinator  ",
        ] {
            for command in ["Query", "Connect"] {
                let p = mysql_process(fields(&[
                    ("Id", Some("7")),
                    ("Command", Some(command)),
                    ("State", Some(state)),
                ]));
                assert!(p.idle, "{command}: {state}");
                assert_eq!(p.state.as_deref(), Some(state));
            }
        }
        for state in [
            "",
            "Sending data",
            "Waiting for table metadata lock",
            "Waiting for dependent transaction to commit",
            "Waiting for Replica Workers to free pending events",
            "Waiting until SOURCE_DELAY seconds after source executed event",
            "Waiting for master to send event (unknown suffix)",
        ] {
            let p = mysql_process(fields(&[
                ("Command", Some("Query")),
                ("State", Some(state)),
            ]));
            assert!(!p.idle, "{state}");
        }
    }

    #[test]
    fn test_pg_process_normalizes_columns() {
        let p = pg_process(fields(&[
            ("pid", Some("1234")),
            ("usename", Some("app")),
            ("client", Some("10.0.0.2:51000")),
            ("datname", Some("shop")),
            ("state", Some("active")),
            ("backend_type", Some("client backend")),
            ("seconds", Some("95")),
            ("wait_event", Some("Lock: transactionid")),
            ("query", Some("UPDATE t SET x = 1")),
        ]));
        assert_eq!(p.id, "1234");
        assert_eq!(p.host.as_deref(), Some("10.0.0.2:51000"));
        assert_eq!(p.command.as_deref(), Some("active"));
        assert_eq!(p.time_secs, Some(95));
        assert_eq!(p.state.as_deref(), Some("Lock: transactionid"));
        assert_eq!(p.info.as_deref(), Some("UPDATE t SET x = 1"));
        assert!(!p.idle);
    }

    #[test]
    fn test_pg_blocked_by_is_read_from_the_column() {
        let waiting = |blocked_by: Option<&str>| {
            pg_process(fields(&[
                ("pid", Some("205")),
                ("state", Some("active")),
                ("wait_event", Some("Lock: transactionid")),
                ("blocked_by", blocked_by),
            ]))
            .blocked_by
        };
        assert_eq!(waiting(Some("101")), vec!["101"]);
        // Parallel workers repeat a pid; 0 is a prepared transaction; never the session itself
        assert_eq!(
            waiting(Some("101,101,0,311,205,x")),
            vec!["101", "0", "311"]
        );
        assert!(waiting(Some("")).is_empty());
        assert!(waiting(None).is_empty());
        // A server that does not return the column at all
        let p = pg_process(fields(&[("pid", Some("1")), ("state", Some("active"))]));
        assert!(p.blocked_by.is_empty());
    }

    #[test]
    fn test_mysql_lock_waits_fill_blocked_by() {
        let mut processes = vec![
            mysql_row("101", "Sleep", "40", None),
            mysql_row("205", "Query", "12", Some("UPDATE orders SET x = 1")),
            mysql_row("311", "Query", "3", Some("SELECT 1 FOR UPDATE")),
        ];
        let pair = |w: &str, b: &str| (w.to_string(), b.to_string());
        // One row per pair of locks: the same pair of sessions repeats
        let waits = [
            pair("205", "101"),
            pair("205", "101"),
            pair("311", "101"),
            pair("311", "205"),
            pair("999", "101"),
        ];
        apply_lock_waits(&mut processes, &waits);
        assert!(processes[0].blocked_by.is_empty());
        assert_eq!(processes[1].blocked_by, vec!["101"]);
        assert_eq!(processes[2].blocked_by, vec!["101", "205"]);
        // Nothing readable (5.7, MariaDB, no privilege): the list is what it was
        apply_lock_waits(&mut processes, &[]);
        assert!(processes.iter().all(|p| p.blocked_by.is_empty()));
    }

    #[test]
    fn test_pg_idle_classification() {
        let with_state = |state: Option<&str>| {
            pg_process(fields(&[
                ("pid", Some("1")),
                ("state", state),
                ("backend_type", Some("autovacuum launcher")),
            ]))
        };
        assert!(with_state(Some("idle")).idle);
        // Background processes have no state; the backend type stands in for the command
        let background = with_state(None);
        assert!(background.idle);
        assert_eq!(background.command.as_deref(), Some("autovacuum launcher"));
        // Another user's session hidden from this role: pg_stat_activity returns NULL for
        // both state and backend_type. Unknown, so not hidden
        let restricted = pg_process(fields(&[
            ("pid", Some("2")),
            ("state", None),
            ("backend_type", None),
            ("query", Some("<insufficient privilege>")),
        ]));
        assert!(!restricted.idle);
        assert_eq!(restricted.command, None);
        assert_eq!(restricted.info.as_deref(), Some("<insufficient privilege>"));
        // A client backend without a state is not treated as background either
        let stateless_client = pg_process(fields(&[
            ("pid", Some("3")),
            ("state", None),
            ("backend_type", Some("client backend")),
        ]));
        assert!(!stateless_client.idle);
        // Holding a transaction open is worth seeing
        assert!(!with_state(Some("idle in transaction")).idle);
        assert!(!with_state(Some("active")).idle);
    }

    #[test]
    fn test_sort_busiest_first() {
        let mut processes = vec![
            mysql_row("1", "Sleep", "5000", None),
            mysql_row("2", "Query", "3", Some("SELECT 1")),
            mysql_row("10", "Query", "120", Some("SELECT big")),
            mysql_row("3", "Query", "120", Some("SELECT big too")),
            mysql_row("4", "Sleep", "10", None),
        ];
        sort_processes(&mut processes);
        let ids: Vec<&str> = processes.iter().map(|p| p.id.as_str()).collect();
        // Active before idle, longest first, ties by numeric id
        assert_eq!(ids, ["3", "10", "2", "1", "4"]);
    }

    #[test]
    fn test_parse_process_id_accepts_only_decimal() {
        assert_eq!(parse_process_id("42").unwrap(), 42);
        assert_eq!(parse_process_id(" 7 ").unwrap(), 7);
        assert_eq!(parse_process_id("18446744073709551615").unwrap(), u64::MAX);
        for bad in [
            "",
            " ",
            "-1",
            "+1",
            "1e3",
            "0x10",
            "1; DROP TABLE t",
            "1 2",
            "18446744073709551616",
        ] {
            assert!(parse_process_id(bad).is_err(), "{bad:?} must be rejected");
        }
    }

    #[test]
    fn test_mysql_signal_sql() {
        assert_eq!(
            mysql_signal_sql(ProcessAction::CancelQuery, 12),
            "KILL QUERY 12"
        );
        assert_eq!(
            mysql_signal_sql(ProcessAction::KillConnection, 12),
            "KILL 12"
        );
    }

    #[test]
    fn test_process_action_from_frontend() {
        let a: ProcessAction = serde_json::from_str("\"cancel_query\"").unwrap();
        assert_eq!(a, ProcessAction::CancelQuery);
        let a: ProcessAction = serde_json::from_str("\"kill_connection\"").unwrap();
        assert_eq!(a, ProcessAction::KillConnection);
        assert!(serde_json::from_str::<ProcessAction>("\"kill\"").is_err());
    }

    #[test]
    fn test_json_to_text() {
        assert_eq!(json_to_text(serde_json::Value::Null), None);
        assert_eq!(json_to_text(serde_json::json!("x")), Some("x".into()));
        assert_eq!(json_to_text(serde_json::json!(12)), Some("12".into()));
    }

    /// Runs against a real PostgreSQL when QUERYFOLIO_TEST_PG_URL is set (skipped otherwise).
    /// A session held in pg_sleep must show up as active, and the fetching session must not
    #[tokio::test]
    async fn test_fetch_processes_against_postgres() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(3)
            .connect(&url)
            .await
            .unwrap();
        let sleeper = pool.clone();
        let sleeping = tokio::spawn(async move {
            sqlx::query("SELECT pg_sleep(3), 'qf-process-list-probe'")
                .execute(&sleeper)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let processes = fetch_processes(&DbPool::Postgres(pool.clone()))
            .await
            .unwrap();
        let probe = processes
            .iter()
            .find(|p| {
                p.info
                    .as_deref()
                    .is_some_and(|q| q.contains("qf-process-list-probe"))
            })
            .expect("the sleeping session should be listed");
        assert!(!probe.idle);
        assert_eq!(probe.command.as_deref(), Some("active"));
        assert!(probe.time_secs.is_some());
        assert!(probe.fields.iter().any(|f| f.name == "application_name"));
        assert!(!processes
            .iter()
            .any(|p| p.info.as_deref() == Some(PG_ACTIVITY_SQL)));
        // Active sessions come before idle ones
        let first_idle = processes.iter().position(|p| p.idle);
        let last_active = processes.iter().rposition(|p| !p.idle);
        if let (Some(i), Some(a)) = (first_idle, last_active) {
            assert!(a < i);
        }
        sleeping.await.unwrap().unwrap();
    }

    /// A session waiting for a row lock names the session that holds it
    /// (QUERYFOLIO_TEST_PG_URL, skipped otherwise).
    #[tokio::test]
    async fn test_blocked_by_against_postgres() {
        use sqlx::Connection;
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let table = format!("qf_blocked_{}", unique_marker().replace('-', "_"));
        let mut holder = sqlx::PgConnection::connect(&url).await.unwrap();
        let mut waiter = sqlx::PgConnection::connect(&url).await.unwrap();
        let create = format!("CREATE TABLE {table} (id int PRIMARY KEY, x int)");
        sqlx::query(AssertSqlSafe(create.as_str()))
            .execute(&mut holder)
            .await
            .unwrap();
        let insert = format!("INSERT INTO {table} VALUES (1, 0)");
        sqlx::query(AssertSqlSafe(insert.as_str()))
            .execute(&mut holder)
            .await
            .unwrap();
        let holder_pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut holder)
            .await
            .unwrap();
        let update = format!("UPDATE {table} SET x = x + 1 WHERE id = 1");
        sqlx::query("BEGIN").execute(&mut holder).await.unwrap();
        sqlx::query(AssertSqlSafe(update.as_str()))
            .execute(&mut holder)
            .await
            .unwrap();
        let blocked_sql = update.clone();
        let waiting = tokio::spawn(async move {
            sqlx::query(AssertSqlSafe(blocked_sql.as_str()))
                .execute(&mut waiter)
                .await
        });

        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let db = DbPool::Postgres(pool);
        let mut found = None;
        for _ in 0..50 {
            let processes = fetch_processes(&db).await.unwrap();
            found = processes.into_iter().find(|p| {
                !p.blocked_by.is_empty() && p.info.as_deref().is_some_and(|q| q.contains(&table))
            });
            if found.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        let blocked = found.expect("the waiting session should name its blocker");
        assert_eq!(blocked.blocked_by, vec![holder_pid.to_string()]);
        // The holder itself waits on nobody
        let processes = fetch_processes(&db).await.unwrap();
        let holder_row = processes
            .iter()
            .find(|p| p.id == holder_pid.to_string())
            .expect("the holder should be listed");
        assert!(holder_row.blocked_by.is_empty());
        assert!(!holder_row.idle, "idle in transaction stays visible");

        sqlx::query("ROLLBACK").execute(&mut holder).await.unwrap();
        waiting.await.unwrap().unwrap();
        let drop = format!("DROP TABLE {table}");
        sqlx::query(AssertSqlSafe(drop.as_str()))
            .execute(&mut holder)
            .await
            .unwrap();
    }

    /// Runs against a real MySQL when QUERYFOLIO_TEST_MYSQL_URL is set (skipped otherwise).
    #[tokio::test]
    async fn test_fetch_processes_against_mysql() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") else {
            return;
        };
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(3)
            .connect(&url)
            .await
            .unwrap();
        let sleeper = pool.clone();
        let sleeping = tokio::spawn(async move {
            sqlx::query("SELECT SLEEP(3), 'qf-process-list-probe'")
                .execute(&sleeper)
                .await
        });
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;
        let processes = fetch_processes(&DbPool::MySql(pool.clone())).await.unwrap();
        let probe = processes
            .iter()
            .find(|p| {
                p.info
                    .as_deref()
                    .is_some_and(|q| q.contains("qf-process-list-probe"))
            })
            .expect("the sleeping session should be listed");
        assert!(!probe.idle);
        assert!(probe.time_secs.is_some());
        assert!(!processes
            .iter()
            .any(|p| p.info.as_deref() == Some("SHOW FULL PROCESSLIST")));
        sleeping.await.unwrap().unwrap();
    }

    /// A session waiting for an InnoDB row lock names the session that holds it, MySQL 8.0+
    /// (QUERYFOLIO_TEST_MYSQL_URL, skipped otherwise; the account must be able to read
    /// performance_schema and create a table in the default database).
    #[tokio::test]
    async fn test_blocked_by_against_mysql() {
        use sqlx::Connection;
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") else {
            return;
        };
        let table = format!("qf_blocked_{}", unique_marker().replace('-', "_"));
        let mut holder = sqlx::MySqlConnection::connect(&url).await.unwrap();
        let mut waiter = sqlx::MySqlConnection::connect(&url).await.unwrap();
        let create = format!("CREATE TABLE {table} (id int PRIMARY KEY, x int) ENGINE=InnoDB");
        (&mut holder)
            .execute(sqlx::raw_sql(AssertSqlSafe(create)))
            .await
            .unwrap();
        (&mut holder)
            .execute(sqlx::raw_sql(AssertSqlSafe(format!(
                "INSERT INTO {table} VALUES (1, 0)"
            ))))
            .await
            .unwrap();
        let row = sqlx::query("SELECT CAST(CONNECTION_ID() AS CHAR)")
            .fetch_one(&mut holder)
            .await
            .unwrap();
        let holder_id = json_to_text(mysql_value_to_json(&row, 0)).unwrap();
        let update = format!("UPDATE {table} SET x = x + 1 WHERE id = 1");
        (&mut holder)
            .execute(sqlx::raw_sql("START TRANSACTION"))
            .await
            .unwrap();
        (&mut holder)
            .execute(sqlx::raw_sql(AssertSqlSafe(update.clone())))
            .await
            .unwrap();
        let blocked_sql = update.clone();
        let waiting = tokio::spawn(async move {
            (&mut waiter)
                .execute(sqlx::raw_sql(AssertSqlSafe(blocked_sql)))
                .await
        });

        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(2)
            .connect(&url)
            .await
            .unwrap();
        let db = DbPool::MySql(pool);
        let mut found = None;
        for _ in 0..50 {
            let processes = fetch_processes(&db).await.unwrap();
            found = processes.into_iter().find(|p| !p.blocked_by.is_empty());
            if found.is_some() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        (&mut holder)
            .execute(sqlx::raw_sql("ROLLBACK"))
            .await
            .unwrap();
        let _ = waiting.await.unwrap();
        (&mut holder)
            .execute(sqlx::raw_sql(AssertSqlSafe(format!("DROP TABLE {table}"))))
            .await
            .unwrap();
        let blocked = found.expect("the waiting session should name its blocker");
        assert_eq!(blocked.blocked_by, vec![holder_id]);
    }

    fn unique_marker() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        format!("qf-cancel-probe-{}-{nanos}", std::process::id())
    }

    /// Finds the probe query in the list (waits up to 5 seconds for it to show up)
    async fn find_probe(pool: &DbPool, marker: &str) -> ProcessInfo {
        for _ in 0..50 {
            let processes = fetch_processes(pool).await.unwrap();
            if let Some(p) = processes
                .into_iter()
                .find(|p| p.info.as_deref().is_some_and(|q| q.contains(marker)))
            {
                return p;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
        panic!("the probe query should be listed");
    }

    /// Cancel query stops another session's pg_sleep(30) (QUERYFOLIO_TEST_PG_URL, skipped otherwise).
    #[tokio::test]
    async fn test_signal_process_against_postgres() {
        use sqlx::Connection;
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_PG_URL") else {
            return;
        };
        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(3)
            .connect(&url)
            .await
            .unwrap();
        let db = DbPool::Postgres(pool.clone());

        // Cancel query: the statement fails, the connection stays
        let sleeper = pool.clone();
        let started = std::time::Instant::now();
        // A marker unique to this run, so a parallel run's probe is never picked
        let marker = unique_marker();
        let probe_sql = format!("SELECT pg_sleep(30), '{marker}'");
        let sleeping = tokio::spawn(async move {
            sqlx::query(AssertSqlSafe(probe_sql.as_str()))
                .execute(&sleeper)
                .await
        });
        let probe = find_probe(&db, &marker).await;
        assert!(signal_process(&db, &probe.id, ProcessAction::CancelQuery)
            .await
            .unwrap());
        let result = sleeping.await.unwrap();
        assert!(result.is_err(), "the cancelled statement should fail");
        assert!(started.elapsed() < std::time::Duration::from_secs(20));

        // Kill connection: the backend goes away
        let mut victim = sqlx::PgConnection::connect(&url).await.unwrap();
        let pid: i32 = sqlx::query_scalar("SELECT pg_backend_pid()")
            .fetch_one(&mut victim)
            .await
            .unwrap();
        assert!(
            signal_process(&db, &pid.to_string(), ProcessAction::KillConnection)
                .await
                .unwrap()
        );
        // A pid that does not exist is reported as false (PostgreSQL only warns)
        assert!(
            !signal_process(&db, "2147483000", ProcessAction::CancelQuery)
                .await
                .unwrap()
        );
    }

    /// Cancel query stops another session's SLEEP(30) (QUERYFOLIO_TEST_MYSQL_URL, skipped otherwise).
    #[tokio::test]
    async fn test_signal_process_against_mysql() {
        let Ok(url) = std::env::var("QUERYFOLIO_TEST_MYSQL_URL") else {
            return;
        };
        let pool = sqlx::mysql::MySqlPoolOptions::new()
            .max_connections(3)
            .connect(&url)
            .await
            .unwrap();
        let db = DbPool::MySql(pool.clone());
        let sleeper = pool.clone();
        let started = std::time::Instant::now();
        let marker = unique_marker();
        let probe_sql = format!("SELECT SLEEP(30), '{marker}'");
        let sleeping = tokio::spawn(async move {
            sqlx::query(AssertSqlSafe(probe_sql.as_str()))
                .execute(&sleeper)
                .await
        });
        let probe = find_probe(&db, &marker).await;
        assert!(signal_process(&db, &probe.id, ProcessAction::CancelQuery)
            .await
            .unwrap());
        // SLEEP() returns 1 when interrupted (or the statement fails, depending on the version)
        let _ = sleeping.await.unwrap();
        assert!(started.elapsed() < std::time::Duration::from_secs(20));
        // KILL of a thread that does not exist is an error from the server
        assert!(
            signal_process(&db, "4000000000", ProcessAction::KillConnection)
                .await
                .is_err()
        );
    }
}
