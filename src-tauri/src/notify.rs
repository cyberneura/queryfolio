//! OS notification when a long query finishes while Queryfolio is in the background
//! (CYBERNEURA-DEV-1480).
//!
//! The frontend reports every finished run of the result-tab path (`notify_query_finished`)
//! that took at least a second; this module decides whether it is worth a notification and
//! builds the text. A notification is shown only when the run took at least
//! `notify_long_query_seconds` (config, default 20, 0 = off) **and** the main window does not
//! have the focus — the user is looking elsewhere, waiting.
//!
//! The text carries only the connection name, the outcome, the row count and the elapsed time.
//! **Never the SQL or any value of the result**: notifications stay in the OS notification
//! center (and can be mirrored to other devices), out of Queryfolio's control.

use serde::Deserialize;

/// `notify_long_query_seconds` when the key is absent.
pub const DEFAULT_NOTIFY_SECONDS: u64 = 20;

/// Largest value the Settings form accepts (one day). Anything longer is effectively "never".
pub const MAX_NOTIFY_SECONDS: u64 = 86_400;

/// How a run ended, as reported by the frontend.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueryOutcome {
    Succeeded,
    Failed,
    Cancelled,
}

/// One finished run, as reported by the frontend.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FinishedQuery {
    pub connection: String,
    pub outcome: QueryOutcome,
    /// Rows fetched, or rows affected when the statement returns none (None when unknown,
    /// failed or cancelled)
    pub rows: Option<u64>,
    /// Wall-clock time from the start of the run to its end, as the user waited it
    pub elapsed_ms: u64,
    /// Number of statements when a selection ran as a batch (None for a single statement)
    pub statements: Option<u64>,
}

/// Whether a run is worth a notification. `threshold_secs` 0 turns it off.
pub fn should_notify(threshold_secs: u64, elapsed_ms: u64, window_focused: bool) -> bool {
    threshold_secs > 0 && !window_focused && elapsed_ms >= threshold_secs.saturating_mul(1000)
}

/// `1m 42s` / `12.3s` / `1h 2m`.
pub fn format_elapsed(elapsed_ms: u64) -> String {
    let secs = elapsed_ms / 1000;
    if secs < 60 {
        return format!("{}.{}s", secs, (elapsed_ms % 1000) / 100);
    }
    let (h, m, s) = (secs / 3600, (secs % 3600) / 60, secs % 60);
    if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m {s}s")
    }
}

/// `12,345`.
fn format_count(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// Characters of the connection name kept in the title (a notification has little room, and
/// the name comes from the config, so it is not trusted to be short).
const MAX_CONNECTION_CHARS: usize = 60;

/// Title and body of the notification. Only the connection name, the outcome, the row count
/// and the elapsed time — see the module documentation.
pub fn notification_text(query: &FinishedQuery) -> (String, String) {
    let mut connection: String = query.connection.chars().take(MAX_CONNECTION_CHARS).collect();
    if query.connection.chars().count() > MAX_CONNECTION_CHARS {
        connection.push('…');
    }
    let what = match query.statements {
        Some(n) if n > 1 => format!("{n} statements"),
        _ => "Query".to_string(),
    };
    let status = match query.outcome {
        QueryOutcome::Succeeded => "finished",
        QueryOutcome::Failed => "failed",
        QueryOutcome::Cancelled => "cancelled",
    };
    let title = format!("{connection}: {what} {status}");
    let elapsed = format_elapsed(query.elapsed_ms);
    let body = match (query.outcome, query.rows) {
        (QueryOutcome::Succeeded, Some(rows)) => {
            let unit = if rows == 1 { "row" } else { "rows" };
            format!("{} {unit} in {elapsed}", format_count(rows))
        }
        _ => format!("after {elapsed}"),
    };
    (title, body)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn query(outcome: QueryOutcome, rows: Option<u64>, elapsed_ms: u64) -> FinishedQuery {
        FinishedQuery {
            connection: "prod-main".into(),
            outcome,
            rows,
            elapsed_ms,
            statements: None,
        }
    }

    #[test]
    fn notifies_only_long_runs_while_the_window_is_in_the_background() {
        assert!(should_notify(20, 20_000, false));
        assert!(should_notify(20, 102_000, false));
        // Below the threshold
        assert!(!should_notify(20, 19_999, false));
        // The window has the focus: the user is looking at the result already
        assert!(!should_notify(20, 102_000, true));
        // 0 turns it off
        assert!(!should_notify(0, 102_000, false));
        // A huge threshold does not overflow
        assert!(!should_notify(u64::MAX, u64::MAX - 1, false));
    }

    #[test]
    fn formats_the_elapsed_time() {
        assert_eq!(format_elapsed(0), "0.0s");
        assert_eq!(format_elapsed(12_345), "12.3s");
        assert_eq!(format_elapsed(59_999), "59.9s");
        assert_eq!(format_elapsed(60_000), "1m 0s");
        assert_eq!(format_elapsed(102_000), "1m 42s");
        assert_eq!(format_elapsed(3_720_000), "1h 2m");
    }

    #[test]
    fn the_text_has_the_connection_outcome_rows_and_time() {
        assert_eq!(
            notification_text(&query(QueryOutcome::Succeeded, Some(12_345), 102_000)),
            (
                "prod-main: Query finished".to_string(),
                "12,345 rows in 1m 42s".to_string()
            )
        );
        assert_eq!(
            notification_text(&query(QueryOutcome::Succeeded, Some(1), 21_000)).1,
            "1 row in 21.0s"
        );
        assert_eq!(
            notification_text(&query(QueryOutcome::Failed, None, 25_000)),
            ("prod-main: Query failed".to_string(), "after 25.0s".to_string())
        );
        assert_eq!(
            notification_text(&query(QueryOutcome::Cancelled, Some(3), 25_000)),
            ("prod-main: Query cancelled".to_string(), "after 25.0s".to_string())
        );
        let mut batch = query(QueryOutcome::Succeeded, None, 30_000);
        batch.statements = Some(4);
        assert_eq!(
            notification_text(&batch),
            ("prod-main: 4 statements finished".to_string(), "after 30.0s".to_string())
        );
    }

    #[test]
    fn a_long_connection_name_is_cut() {
        let mut q = query(QueryOutcome::Succeeded, Some(1), 21_000);
        q.connection = "x".repeat(100);
        let (title, _) = notification_text(&q);
        assert!(title.starts_with(&format!("{}…: ", "x".repeat(60))));
    }

    #[test]
    fn the_frontend_payload_deserializes() {
        let q: FinishedQuery = serde_json::from_str(
            r#"{"connection":"c","outcome":"cancelled","rows":null,"elapsedMs":21000,"statements":null}"#,
        )
        .unwrap();
        assert_eq!(q.outcome, QueryOutcome::Cancelled);
        assert_eq!(q.elapsed_ms, 21_000);
    }
}
