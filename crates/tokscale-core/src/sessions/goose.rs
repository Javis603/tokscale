//! Goose session parser
//!
//! Parses per-call usage and legacy session counters from Goose's SQLite database:
//! - Primary: `~/.local/share/goose/sessions/sessions.db`
//! - macOS: `~/Library/Application Support/goose/sessions/sessions.db`
//! - Legacy Block/goose: `~/.local/share/Block/goose/sessions/sessions.db`
//! - Custom: `$GOOSE_PATH_ROOT/data/sessions/sessions.db`

use super::utils::{
    open_readonly_sqlite_opt, resolved_provider, sqlite_for_each_row_on, SqliteScan,
};
use super::UnifiedMessage;
use crate::TokenBreakdown;
use serde::Deserialize;
use std::path::Path;

#[derive(Debug, Deserialize)]
struct GooseModelConfig {
    model_name: String,
}

fn parse_model_config(json: &str) -> Option<String> {
    let mut bytes = json.as_bytes().to_vec();
    let config: GooseModelConfig = simd_json::from_slice(&mut bytes).ok()?;
    let name = config.model_name.trim().to_string();
    if name.is_empty() {
        None
    } else {
        Some(name)
    }
}

fn parse_created_at(s: &str) -> i64 {
    if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(s) {
        return dt.timestamp_millis();
    }
    if let Ok(dt) = chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S") {
        return dt.and_utc().timestamp_millis();
    }
    if let Ok(date) = chrono::NaiveDate::parse_from_str(s, "%Y-%m-%d") {
        return date
            .and_hms_opt(0, 0, 0)
            .unwrap_or_default()
            .and_utc()
            .timestamp_millis();
    }
    0
}

const LEGACY_QUERY: &str = r#"
    SELECT id, model_config_json, provider_name, created_at, NULL, NULL, NULL,
           COALESCE(accumulated_input_tokens, input_tokens, 0),
           COALESCE(accumulated_output_tokens, output_tokens, 0),
           COALESCE(accumulated_total_tokens, total_tokens, 0)
    FROM sessions
    WHERE model_config_json IS NOT NULL
"#;

// Goose increments the session counters and writes the same usage to the ledger.
// Its carried_forward rows represent older usage whose call dates are unavailable.
// Keep only the uncovered balance at the legacy session creation date.
const LEDGER_QUERY: &str = r#"
    WITH ledger AS (
        SELECT id, session_id, model, created_timestamp,
               created_timestamp > 0 AND cost_source IS NOT 'carried_forward' AS dated,
               MAX(COALESCE(input_tokens, 0), 0) AS input,
               MAX(COALESCE(output_tokens, 0), 0) AS output,
               MAX(COALESCE(total_tokens, 0), 0) AS total
        FROM usage_ledger
    ),
    coverage AS (
        SELECT session_id, SUM(input) AS input, SUM(output) AS output, SUM(total) AS total,
               SUM(input) FILTER (WHERE dated) AS dated_input,
               SUM(output) FILTER (WHERE dated) AS dated_output,
               SUM(total) FILTER (WHERE dated) AS dated_total
        FROM ledger
        GROUP BY session_id
    )
    SELECT s.id, s.model_config_json, s.provider_name, s.created_at,
           l.id, l.created_timestamp, l.model, l.input, l.output, l.total
    FROM ledger l JOIN sessions s ON s.id = l.session_id
    WHERE l.dated
    UNION ALL
    SELECT s.id, s.model_config_json, s.provider_name, s.created_at, NULL, NULL, NULL,
           CASE WHEN c.session_id IS NULL THEN COALESCE(s.accumulated_input_tokens, s.input_tokens, 0)
                ELSE MAX(COALESCE(s.accumulated_input_tokens, 0), c.input) - COALESCE(c.dated_input, 0) END,
           CASE WHEN c.session_id IS NULL THEN COALESCE(s.accumulated_output_tokens, s.output_tokens, 0)
                ELSE MAX(COALESCE(s.accumulated_output_tokens, 0), c.output) - COALESCE(c.dated_output, 0) END,
           CASE WHEN c.session_id IS NULL THEN COALESCE(s.accumulated_total_tokens, s.total_tokens, 0)
                ELSE MAX(COALESCE(s.accumulated_total_tokens, 0), c.total) - COALESCE(c.dated_total, 0) END
    FROM sessions s LEFT JOIN coverage c ON s.id = c.session_id
    WHERE s.model_config_json IS NOT NULL
"#;

pub fn parse_goose_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    let Some(conn) = open_readonly_sqlite_opt(db_path) else {
        return Vec::new();
    };
    let mut messages = Vec::new();
    let mut push_row = |row: &rusqlite::Row<'_>| {
        let input = row.get::<_, i64>(7)?.max(0);
        let output = row.get::<_, i64>(8)?.max(0);
        let total = row.get::<_, i64>(9)?.max(0);
        if input == 0 && output == 0 && total == 0 {
            return Ok(());
        }

        let session_id: String = row.get(0)?;
        let model_config_json: Option<String> = row.get(1)?;
        let provider_name: Option<String> = row.get(2)?;
        let ledger_id: Option<i64> = row.get(4)?;
        let called_at: Option<i64> = row.get(5)?;
        let ledger_model: Option<String> = row.get(6)?;
        let ledger_model = ledger_model
            .as_deref()
            .map(str::trim)
            .filter(|m| !m.is_empty());
        let session_model = model_config_json.as_deref().and_then(parse_model_config);
        let Some(model_id) = ledger_model
            .or(session_model.as_deref())
            .or(ledger_id.map(|_| "unknown"))
        else {
            return Ok(());
        };
        let timestamp = match called_at {
            Some(seconds) => seconds.saturating_mul(1000),
            None => parse_created_at(&row.get::<_, String>(3)?),
        };
        // Only the session stores the provider. A routed call can report a
        // different model while still using that provider.
        let provider = resolved_provider(provider_name.clone(), model_id, "goose");
        let mut msg = UnifiedMessage::new(
            "goose",
            model_id,
            provider,
            session_id.clone(),
            timestamp,
            TokenBreakdown {
                input,
                output,
                cache_read: 0,
                cache_write: 0,
                cache_write_1h: 0,
                // Goose has no reasoning column. Preserve the existing estimate
                // based on the gap between total usage and input plus output.
                reasoning: (total - input.saturating_add(output)).max(0),
            },
            0.0,
        )
        .with_billing(
            provider_name.as_deref(),
            super::BillingIdentityOrigin::ExplicitRecord,
        );
        msg.dedup_key = Some(match ledger_id {
            Some(id) => format!("{session_id}:ledger:{id}"),
            None => session_id,
        });
        messages.push(msg);
        Ok(())
    };

    if sqlite_for_each_row_on(&conn, db_path, LEDGER_QUERY, None, &mut push_row)
        == SqliteScan::NotPrepared
    {
        sqlite_for_each_row_on(
            &conn,
            db_path,
            LEGACY_QUERY,
            Some("Goose session"),
            &mut push_row,
        );
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_database(db_path: &Path) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open(db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY, model_config_json TEXT, provider_name TEXT,
                created_at TEXT, total_tokens INTEGER, input_tokens INTEGER, output_tokens INTEGER,
                accumulated_total_tokens INTEGER, accumulated_input_tokens INTEGER,
                accumulated_output_tokens INTEGER
            );
            INSERT INTO sessions VALUES
                ('resumed', '{"model_name":"openrouter/auto"}', 'openrouter',
                 '2026-09-15 03:00:00', 800, 650, 150, 1500, 1200, 300),
                ('legacy', '{"model_name":"claude-sonnet-4-20250514"}', 'anthropic',
                 '2026-09-16 03:00:00', 50, 40, 10, NULL, NULL, NULL);
            "#,
        )
        .unwrap();
        conn
    }

    #[test]
    fn ledger_dates_calls_and_keeps_only_uncovered_legacy_usage() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("sessions.db");
        let conn = create_database(&db_path);
        conn.execute_batch(
            r#"
            CREATE TABLE usage_ledger (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                session_id TEXT NOT NULL REFERENCES sessions(id) ON DELETE CASCADE,
                created_timestamp INTEGER NOT NULL, model TEXT, input_tokens INTEGER,
                output_tokens INTEGER, total_tokens INTEGER, cache_read_tokens INTEGER,
                cache_write_tokens INTEGER, cost REAL, cost_source TEXT, is_compaction INTEGER DEFAULT 0
            );
            INSERT INTO usage_ledger (session_id, created_timestamp, model,
                                      input_tokens, output_tokens, total_tokens, cost_source)
            VALUES
                ('resumed', unixepoch('2026-12-01 02:00:00'), NULL, 400, 100, 500, 'carried_forward'),
                ('resumed', unixepoch('2026-12-01 03:00:00'), 'anthropic/claude-sonnet-4', 300, 75, 375, 'estimated'),
                ('resumed', unixepoch('2026-12-01 03:00:00'), NULL, 500, 125, 625, NULL);
            "#,
        )
        .unwrap();

        let messages = parse_goose_sqlite(&db_path);
        let on_december_1: Vec<_> = messages
            .iter()
            .filter(|msg| msg.timestamp == parse_created_at("2026-12-01 03:00:00"))
            .collect();
        assert_eq!(on_december_1.len(), 2);
        assert_ne!(on_december_1[0].dedup_key, on_december_1[1].dedup_key);
        let routed = on_december_1
            .iter()
            .find(|msg| msg.model_id.as_ref() == "anthropic/claude-sonnet-4")
            .unwrap();
        assert_eq!(routed.provider_id.as_ref(), "openrouter");
        assert!(on_december_1
            .iter()
            .any(|msg| msg.model_id.as_ref() == "openrouter/auto"));
        assert_eq!(
            on_december_1
                .iter()
                .map(|msg| msg.tokens.total())
                .sum::<i64>(),
            1000
        );

        let old_usage = messages
            .iter()
            .find(|msg| msg.timestamp == parse_created_at("2026-09-15 03:00:00"))
            .unwrap();
        assert_eq!(old_usage.tokens.total(), 500);
        assert_eq!(
            messages.iter().map(|msg| msg.tokens.total()).sum::<i64>(),
            1550
        );
    }

    #[test]
    fn database_without_ledger_keeps_legacy_counters_and_dates() {
        let temp_dir = tempfile::tempdir().unwrap();
        let db_path = temp_dir.path().join("sessions.db");
        create_database(&db_path);

        let messages = parse_goose_sqlite(&db_path);
        assert_eq!(messages.len(), 2);
        let resumed = messages
            .iter()
            .find(|msg| msg.session_id.as_ref() == "resumed")
            .unwrap();
        assert_eq!(resumed.timestamp, parse_created_at("2026-09-15 03:00:00"));
        assert_eq!(resumed.tokens.total(), 1500);
        let legacy = messages
            .iter()
            .find(|msg| msg.session_id.as_ref() == "legacy")
            .unwrap();
        assert_eq!(legacy.tokens.total(), 50);
    }

    #[test]
    fn parse_goose_sqlite_returns_empty_for_missing_database() {
        let temp_dir = tempfile::tempdir().unwrap();
        let missing_db = temp_dir.path().join("missing.db");

        assert!(parse_goose_sqlite(&missing_db).is_empty());
    }

    #[test]
    fn test_parse_model_config_valid() {
        let json = r#"{"model_name":"claude-sonnet-4-20250514","context_limit":200000}"#;
        assert_eq!(
            parse_model_config(json),
            Some("claude-sonnet-4-20250514".to_string())
        );
    }

    #[test]
    fn test_parse_model_config_empty_name() {
        let json = r#"{"model_name":"  ","context_limit":200000}"#;
        assert_eq!(parse_model_config(json), None);
    }

    #[test]
    fn test_parse_model_config_invalid_json() {
        assert_eq!(parse_model_config("not json"), None);
    }

    #[test]
    fn test_parse_created_at_rfc3339() {
        let ts = parse_created_at("2026-04-14T16:18:53Z");
        assert!(ts > 0);
    }

    #[test]
    fn test_parse_created_at_sqlite_timestamp() {
        let ts = parse_created_at("2026-04-14 16:18:53");
        assert!(ts > 0);
        let expected =
            chrono::NaiveDateTime::parse_from_str("2026-04-14 16:18:53", "%Y-%m-%d %H:%M:%S")
                .unwrap()
                .and_utc()
                .timestamp_millis();
        assert_eq!(ts, expected);
    }

    #[test]
    fn test_parse_created_at_date_only() {
        let ts = parse_created_at("2026-04-14");
        assert!(ts > 0);
    }

    #[test]
    fn test_parse_created_at_invalid() {
        assert_eq!(parse_created_at("not a date"), 0);
    }
}
