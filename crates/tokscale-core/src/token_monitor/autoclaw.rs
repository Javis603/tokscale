//! AutoClaw (Z.ai's desktop AI agent app) per-message usage from its neutral
//! session store.
//!
//! Since 2026-11 AutoClaw records each model reply in
//! `<app-data>/AutoClaw-official/accounts/<account-hash>/runtime/runtime.sqlite`
//! — one directory per account, SQLite in WAL mode, opened read-only. Rows in
//! `neutral_session_entries` with `entry_type = 'assistant'` carry that
//! reply's usage in `payload.data.usage` as five mutually exclusive buckets:
//! `input`, `output`, `cacheRead`, `cacheWrite` and `reasoning` do not
//! overlap (unlike the ZCode sqlite store), so they pass through without
//! subtraction. `contextTokens`, `compactAtTokens` and `windowTokens` are
//! context-window metadata, not usage, and are ignored. The store's schema
//! was verified on Windows in Javis603/token-monitor#1657.
//!
//! Timestamps come from `committed_at` (RFC 3339), the dedup key from
//! `entry_id` (`<runId>:model:<…>:attempt:0`, unique per recorded reply), and
//! `usage.llmMs` carries the real LLM wall time; Token Monitor's live tok/s
//! needs per-message durations, so a row without one is kept with no duration
//! rather than estimated. Model names travel in the reply metadata and are
//! normalized to lowercase like ZCode's; the provider hint stays `zhipu`
//! because AutoClaw runs Z.ai GLM accounts, so known GLM ids hit the existing
//! GLM pricing while unknown ones simply stay cost-unknown.
//!
//! The model JSON path is provisional: the payload samples in the issue elide
//! the metadata layout around `data.usage`, so the reader probes
//! `$.data.model` and common siblings, and a sample database should confirm
//! the exact path.
//!
//! A changed source is re-read in one read-only transaction and replaces its
//! whole previous snapshot; each source is fingerprinted by database and WAL
//! size/mtime, so unchanged ones skip the re-read, and any failed read
//! retains that source's last complete snapshot. A stable `autoclaw.lock`
//! sidecar serializes cache load, source scans and publication, so a
//! concurrent scan cannot overwrite a newer result; without the lock, sources
//! are still read but no cache is written.

use super::{js, Scope};
use crate::sessions::utils::open_readonly_sqlite;
use crate::sessions::UnifiedMessage;
use crate::TokenBreakdown;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::warn;

pub const CLIENT_ID: &str = "autoclaw";
const PROVIDER_ID: &str = "zhipu";
const APP_DIR: &str = "AutoClaw-official";
const UNKNOWN_MODEL: &str = "glm-unknown";
const MAX_DBS: usize = 256;
const MAX_ROWS: usize = 100_000;
const MAX_BYTES: usize = 50 * 1024 * 1024;
const CACHE_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Fingerprint {
    db: (u64, u128),
    wal: Option<(u64, u128)>,
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
struct Source {
    fingerprint: Fingerprint,
    messages: Vec<UnifiedMessage>,
}

#[derive(Clone, Default, PartialEq, Serialize, Deserialize)]
struct Cache {
    version: u32,
    sources: BTreeMap<String, Source>,
}

pub fn parse(scope: &Scope) -> Vec<UnifiedMessage> {
    let support = PathBuf::from(
        crate::clients::PathRoot::AppData
            .resolve_with_env_strategy(scope.home_dir, scope.use_env_roots),
    );
    parse_support(
        &support,
        &crate::paths::get_cache_dir().join("token-monitor/autoclaw.json"),
    )
}

/// Every account's `runtime/runtime.sqlite` under `accounts`, in stable
/// order. Any subdirectory counts as an account — the hash format is not
/// load-bearing — and an account without a runtime database contributes
/// nothing.
fn account_databases(root: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            dirs.push(entry.path());
            if dirs.len() > MAX_DBS {
                return Err(io::Error::other("account discovery budget exceeded"));
            }
        }
    }
    dirs.sort();
    Ok(dirs
        .into_iter()
        .map(|dir| dir.join("runtime").join("runtime.sqlite"))
        .filter(|path| path.is_file())
        .collect())
}

fn file_stamp(path: &Path) -> io::Result<(u64, u128)> {
    let meta = std::fs::metadata(path)?;
    let modified = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    Ok((meta.len(), modified))
}

fn fingerprint(path: &Path) -> io::Result<Fingerprint> {
    let mut sidecar = path.as_os_str().to_owned();
    sidecar.push("-wal");
    let wal = match file_stamp(Path::new(&sidecar)) {
        Ok(stamp) => Some(stamp),
        Err(error) if error.kind() == io::ErrorKind::NotFound => None,
        Err(error) => return Err(error),
    };
    Ok(Fingerprint {
        db: file_stamp(path)?,
        wal,
    })
}

fn lock_cache(cache_path: &Path) -> io::Result<File> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(cache_path.with_extension("lock"))?;
    fs2::FileExt::lock_exclusive(&file)?;
    Ok(file)
}

fn parse_support(support: &Path, cache_path: &Path) -> Vec<UnifiedMessage> {
    // Lock a stable sidecar, not the JSON inode that atomic replacement
    // removes. Keep the guard through loading, source scans and publication
    // so an older concurrent scan cannot overwrite another scan's last
    // complete read.
    let cache_lock = match lock_cache(cache_path) {
        Ok(file) => Some(file),
        Err(error) => {
            warn!(%error, "AutoClaw cache lock unavailable; reading without cache writes");
            None
        }
    };
    let scope = format!("{}:", js::path_namespace(support));
    let loaded = std::fs::read(cache_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Cache>(&bytes).ok())
        .filter(|cache| cache.version == CACHE_VERSION)
        .unwrap_or_default();
    let mut next = loaded.clone();
    next.version = CACHE_VERSION;
    match account_databases(&support.join(APP_DIR).join("accounts")) {
        Ok(databases) => {
            let sources: BTreeMap<_, _> = databases
                .into_iter()
                .map(|path| (format!("{scope}{}", js::path_namespace(&path)), path))
                .collect();
            next.sources
                .retain(|key, _| !key.starts_with(&scope) || sources.contains_key(key));
            for (key, path) in sources {
                let fresh = (|| {
                    let current = fingerprint(&path)
                        .map_err(|_| "source metadata unavailable".to_string())?;
                    if next
                        .sources
                        .get(&key)
                        .is_some_and(|cached| cached.fingerprint == current)
                    {
                        return Ok(None);
                    }
                    let messages = read_db(&path, &key)?;
                    Ok::<_, String>(Some(Source {
                        fingerprint: current,
                        messages,
                    }))
                })();
                match fresh {
                    Ok(Some(source)) => {
                        next.sources.insert(key, source);
                    }
                    Ok(None) => {}
                    Err(error) => {
                        warn!(%error, "AutoClaw read failed; retaining last complete read")
                    }
                }
            }
        }
        Err(error) => {
            warn!(%error, "AutoClaw discovery failed; retaining last complete read");
        }
    }
    if cache_lock.is_some() && next != loaded {
        if let (Some(parent), Ok(bytes)) = (cache_path.parent(), serde_json::to_vec(&next)) {
            if std::fs::create_dir_all(parent).is_ok() {
                let temp = cache_path.with_extension(format!("json.{}.tmp", std::process::id()));
                if std::fs::write(&temp, bytes).is_ok() {
                    let _ = crate::fs_atomic::replace_file(&temp, cache_path);
                }
            }
        }
    }
    next.sources
        .into_iter()
        .filter(|(key, _)| key.starts_with(&scope))
        .flat_map(|(_, source)| source.messages)
        .collect()
}

fn count(usage: &Value, key: &str) -> Result<i64, String> {
    usage
        .get(key)
        .and_then(Value::as_i64)
        .filter(|n| *n >= 0 && *n <= js::MAX_SAFE_INTEGER as i64)
        .ok_or_else(|| format!("invalid token field {key}"))
}

/// The real LLM wall time. A missing or nonpositive value records no duration
/// rather than an estimate: Token Monitor's live tok/s only aggregates rows
/// with a duration.
fn duration(usage: &Value) -> Option<i64> {
    usage
        .get("llmMs")
        .and_then(Value::as_i64)
        .filter(|ms| *ms > 0 && *ms <= js::MAX_SAFE_INTEGER as i64)
}

// Usage is projected from the payload's JSON, never its content blocks: the
// extracted columns keep the read proportional to identity and counter bytes
// instead of whole replies. `json_extract` returns the usage object as JSON
// text, which the row decode parses once. The model column probes the
// plausible reply-metadata paths (see the module docs) and stays NULL unless
// one holds a string. The WHERE CASE is what keeps a torn payload row from
// failing the whole source: `json_valid` is checked inside the CASE, so a
// malformed payload only filters the row out instead of erroring the query.
const USAGE_SQL: &str = "
SELECT session_id, entry_id, committed_at,
       json_extract(payload, '$.data.usage'),
       CASE WHEN json_type(payload, '$.data.model') = 'text'
            THEN json_extract(payload, '$.data.model')
            WHEN json_type(payload, '$.data.modelName') = 'text'
            THEN json_extract(payload, '$.data.modelName')
            WHEN json_type(payload, '$.data.metadata.model') = 'text'
            THEN json_extract(payload, '$.data.metadata.model')
            WHEN json_type(payload, '$.data.message.model') = 'text'
            THEN json_extract(payload, '$.data.message.model') END
FROM neutral_session_entries
WHERE entry_type = 'assistant'
  AND CASE WHEN json_valid(payload)
           THEN json_type(payload, '$.data.usage') = 'object' END
ORDER BY committed_at, entry_id
LIMIT ?1";

const USAGE_ROW_LIMIT: i64 = (MAX_ROWS + 1) as i64;

fn read_db(path: &Path, namespace: &str) -> Result<Vec<UnifiedMessage>, String> {
    let mut conn = open_readonly_sqlite(path).map_err(|_| "database open failed")?;
    conn.busy_timeout(Duration::from_secs(3))
        .map_err(|_| "busy timeout setup failed")?;
    conn.execute_batch("PRAGMA query_only=ON")
        .map_err(|_| "query-only setup failed")?;
    let tx = conn.transaction().map_err(|_| "read transaction failed")?;
    let mut statement = tx
        .prepare(USAGE_SQL)
        .map_err(|_| "unsupported database schema")?;
    let mut rows = statement
        .query(rusqlite::params![USAGE_ROW_LIMIT])
        .map_err(|_| "usage query failed")?;
    let mut messages = BTreeMap::new();
    let mut bytes = 0usize;
    let mut seen = 0usize;
    while let Some(row) = rows.next().map_err(|_| "usage read incomplete")? {
        seen += 1;
        if seen > MAX_ROWS {
            return Err("row budget exceeded".into());
        }
        let decode = |_| "usage row decode failed".to_string();
        let session_id: String = row.get(0).map_err(decode)?;
        let entry_id: String = row.get(1).map_err(decode)?;
        let committed_at: Option<String> = row.get(2).map_err(decode)?;
        let usage: String = row.get(3).map_err(decode)?;
        let model: Option<String> = row.get(4).map_err(decode)?;
        bytes +=
            session_id.len() + entry_id.len() + usage.len() + model.as_ref().map_or(0, String::len);
        if bytes > MAX_BYTES {
            return Err("byte budget exceeded".into());
        }
        if session_id.is_empty() || entry_id.is_empty() {
            return Err("missing identity".into());
        }
        let usage: Value = serde_json::from_str(&usage).map_err(|_| "invalid usage JSON")?;
        let tokens = TokenBreakdown {
            input: count(&usage, "input")?,
            output: count(&usage, "output")?,
            cache_read: count(&usage, "cacheRead")?,
            cache_write: count(&usage, "cacheWrite")?,
            cache_write_1h: 0,
            reasoning: count(&usage, "reasoning")?,
        };
        let model = model
            .map(|name| name.trim().to_lowercase())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| UNKNOWN_MODEL.into());
        // The committed time is the only recorded timestamp; a row without a
        // parsable one stays at 0 like the other readers' missing times.
        let timestamp = committed_at
            .as_deref()
            .and_then(|text| chrono::DateTime::parse_from_rfc3339(text).ok())
            .map(|time| time.timestamp_millis())
            .filter(|ms| *ms > 0 && *ms <= 8_640_000_000_000_000)
            .unwrap_or(0);
        let session = format!("autoclaw:{namespace}:{session_id}");
        let dedup = format!("{session}:{entry_id}");
        let mut message = UnifiedMessage::new_with_dedup(
            CLIENT_ID,
            model,
            PROVIDER_ID,
            session,
            timestamp,
            tokens,
            0.0,
            Some(dedup),
        );
        message.duration_ms = duration(&usage);
        messages.insert(message.dedup_key.clone().unwrap(), message);
    }
    Ok(messages.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::time::Duration;

    fn committed_ms() -> i64 {
        chrono::DateTime::parse_from_rfc3339("2026-11-24T16:00:00.000Z")
            .unwrap()
            .timestamp_millis()
    }

    /// The columns the reader names, plus an unused `seq` primary key so the
    /// fixture proves no positional column dependence.
    fn database(root: &Path, account: &str) -> (PathBuf, rusqlite::Connection) {
        let dir = root
            .join(APP_DIR)
            .join("accounts")
            .join(account)
            .join("runtime");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("runtime.sqlite");
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE neutral_session_entries (seq INTEGER PRIMARY KEY,
               session_id TEXT, entry_id TEXT, entry_type TEXT,
               payload TEXT, committed_at TEXT);",
        )
        .unwrap();
        (path, conn)
    }

    fn payload(usage: Value) -> Value {
        json!({
            "data": {"content": ["PRIVATE BODY"], "usage": usage},
            "producer": "zwork:worker:zcode@0.1.0",
            "schemaVersion": "neutral-session-entry-v2"
        })
    }

    fn usage(input: i64, output: i64, cache_read: i64, cache_write: i64, reasoning: i64) -> Value {
        json!({"input": input, "output": output, "cacheRead": cache_read,
            "cacheWrite": cache_write, "reasoning": reasoning, "llmMs": 45_000,
            "contextTokens": 95_721, "compactAtTokens": 909_926,
            "windowTokens": 1_048_576})
    }

    fn insert(
        conn: &rusqlite::Connection,
        seq: i64,
        session: &str,
        entry_id: &str,
        entry_type: &str,
        payload: Value,
        committed: Option<&str>,
    ) {
        conn.execute(
            "INSERT INTO neutral_session_entries
             (seq, session_id, entry_id, entry_type, payload, committed_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params![
                seq,
                session,
                entry_id,
                entry_type,
                payload.to_string(),
                committed
            ],
        )
        .unwrap();
    }

    #[test]
    fn usage_buckets_pass_through_with_duration_and_identity() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), "acct");
        let mut reply = payload(usage(96_165, 30_710, 934_976, 0, 0));
        reply["data"]["model"] = json!("GLM-5.3");
        insert(
            &conn,
            1,
            "sess-1",
            "run1:model:glm:attempt:0",
            "assistant",
            reply,
            Some("2026-11-24T16:00:00.000Z"),
        );
        let messages = read_db(&path, "ns").unwrap();
        assert_eq!(messages.len(), 1);
        let message = &messages[0];
        // The five buckets are disjoint and pass through untouched: no
        // ZCode-style inclusive subtraction, and the context-window
        // metadata stays out of the counts.
        assert_eq!(
            (
                message.tokens.input,
                message.tokens.output,
                message.tokens.cache_read,
                message.tokens.cache_write,
                message.tokens.reasoning
            ),
            (96_165, 30_710, 934_976, 0, 0)
        );
        assert_eq!(message.tokens.total(), 1_061_851);
        assert_eq!(message.duration_ms, Some(45_000));
        assert_eq!(message.timestamp, committed_ms());
        assert_eq!(message.model_id, "glm-5.3");
        assert_eq!(message.provider_id, "zhipu");
        assert_eq!(message.session_id, "autoclaw:ns:sess-1");
        assert_eq!(
            message.dedup_key.as_deref(),
            Some("autoclaw:ns:sess-1:run1:model:glm:attempt:0")
        );
    }

    #[test]
    fn only_assistant_rows_with_usage_are_counted() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), "acct");
        let stamp = "2026-11-24T16:00:00.000Z";
        insert(
            &conn,
            1,
            "s",
            "u1",
            "user",
            json!({"data": {"content": ["q"]}}),
            Some(stamp),
        );
        insert(&conn, 2, "s", "sys", "system", json!({}), Some(stamp));
        insert(
            &conn,
            3,
            "s",
            "a0",
            "assistant",
            json!({"data": {"content": ["no usage yet"]}}),
            Some(stamp),
        );
        insert(
            &conn,
            4,
            "s",
            "a1",
            "assistant",
            payload(usage(10, 5, 2, 1, 0)),
            None,
        );
        let messages = read_db(&path, "ns").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.total(), 18);
        // No committed time recorded: the row keeps counting at timestamp 0.
        assert_eq!(messages[0].timestamp, 0);
    }

    #[test]
    fn a_repeated_entry_id_keeps_one_row() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), "acct");
        let first = payload(usage(10, 5, 0, 0, 0));
        insert(
            &conn,
            1,
            "s",
            "run1:model:m:attempt:0",
            "assistant",
            first,
            Some("2026-11-24T16:00:01Z"),
        );
        let mut rewrite = payload(usage(10, 9, 0, 0, 0));
        rewrite["data"]["model"] = json!("GLM-5.3");
        insert(
            &conn,
            2,
            "s",
            "run1:model:m:attempt:0",
            "assistant",
            rewrite,
            Some("2026-11-24T16:00:02Z"),
        );
        let messages = read_db(&path, "ns").unwrap();
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].tokens.output, 9);
        assert_eq!(messages[0].model_id, "glm-5.3");
    }

    #[test]
    fn every_account_is_scanned_and_namespaced() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache.json");
        let (_, conn_a) = database(dir.path(), "hash-a");
        let (_, conn_b) = database(dir.path(), "hash-b");
        insert(
            &conn_a,
            1,
            "s",
            "e1",
            "assistant",
            payload(usage(10, 0, 0, 0, 0)),
            None,
        );
        insert(
            &conn_b,
            1,
            "s",
            "e2",
            "assistant",
            payload(usage(20, 0, 0, 0, 0)),
            None,
        );
        // An account without a runtime database contributes nothing, and a
        // stray file under accounts/ is not an account.
        std::fs::create_dir_all(dir.path().join(APP_DIR).join("accounts").join("hash-c")).unwrap();
        std::fs::write(
            dir.path().join(APP_DIR).join("accounts").join("loose"),
            b"x",
        )
        .unwrap();
        let messages = parse_support(dir.path(), &cache);
        assert_eq!(messages.len(), 2);
        let mut keys = messages
            .iter()
            .map(|message| message.dedup_key.clone().unwrap())
            .collect::<Vec<_>>();
        keys.sort();
        assert_ne!(keys[0], keys[1]);
        assert!(keys.iter().all(|key| key.starts_with("autoclaw:")));
        let sessions = messages
            .iter()
            .map(|message| message.session_id.to_string())
            .collect::<std::collections::BTreeSet<_>>();
        assert_eq!(sessions.len(), 2);
        // An install without AutoClaw scans empty.
        let empty = tempfile::tempdir().unwrap();
        assert!(parse_support(empty.path(), &cache).is_empty());
    }

    #[test]
    fn wal_updates_failures_and_deletions_replace_or_retain_complete_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), "acct");
        let cache = dir.path().join("cache.json");
        insert(
            &conn,
            1,
            "s",
            "e1",
            "assistant",
            payload(usage(10, 0, 0, 0, 0)),
            None,
        );
        assert_eq!(parse_support(dir.path(), &cache)[0].tokens.total(), 10);
        insert(
            &conn,
            2,
            "s",
            "e2",
            "assistant",
            payload(usage(5, 0, 0, 0, 0)),
            None,
        );
        let fresh = parse_support(dir.path(), &cache);
        assert_eq!(fresh.len(), 2);
        // A row with an invalid counter retains the last complete snapshot.
        insert(
            &conn,
            3,
            "s",
            "e3",
            "assistant",
            json!({"data": {"usage": {"input": -1}}}),
            None,
        );
        assert_eq!(parse_support(dir.path(), &cache), fresh);
        conn.execute("DELETE FROM neutral_session_entries", [])
            .unwrap();
        assert!(parse_support(dir.path(), &cache).is_empty());
        insert(
            &conn,
            1,
            "s",
            "e1",
            "assistant",
            payload(usage(10, 0, 0, 0, 0)),
            None,
        );
        let good = parse_support(dir.path(), &cache);
        drop(conn);
        std::fs::write(&path, b"corrupt db with different size").unwrap();
        assert_eq!(parse_support(dir.path(), &cache), good);
        std::fs::remove_file(&path).unwrap();
        assert!(parse_support(dir.path(), &cache).is_empty());
    }

    #[test]
    fn invalid_usage_rejects_the_whole_source() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), "acct");
        let valid = usage(1, 2, 3, 4, 5);
        for bad in [
            json!({}),
            json!(-1),
            json!(1.5),
            json!("2"),
            json!(null),
            json!(i64::MAX),
        ] {
            conn.execute("DELETE FROM neutral_session_entries", [])
                .unwrap();
            let mut broken = valid.clone();
            broken["input"] = bad.clone();
            insert(&conn, 1, "s", "e1", "assistant", payload(broken), None);
            assert!(read_db(&path, "ns").is_err(), "input: {bad}");
        }
        // A usage object missing a bucket is invalid, not zero-filled.
        conn.execute("DELETE FROM neutral_session_entries", [])
            .unwrap();
        insert(
            &conn,
            1,
            "s",
            "e1",
            "assistant",
            payload(json!({"input": 1, "output": 2})),
            None,
        );
        assert!(read_db(&path, "ns").is_err());
    }

    #[test]
    fn model_names_normalize_and_llm_ms_is_optional() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), "acct");
        let mut flash = payload(usage(1, 2, 3, 4, 5));
        flash["data"]["model"] = json!("GLM-5.3-Flash");
        insert(&conn, 1, "s", "e1", "assistant", flash, None);
        let mut unknown = payload(usage(1, 2, 3, 4, 5));
        unknown["data"]["model"] = json!("Future-Model-X");
        insert(&conn, 2, "s", "e2", "assistant", unknown, None);
        // The payload helper carries no model field, so this reply stays
        // unnamed.
        let unnamed = payload(usage(1, 2, 3, 4, 5));
        insert(&conn, 3, "s", "e3", "assistant", unnamed, None);
        let mut silent = payload(usage(1, 2, 3, 4, 5));
        silent["data"]["usage"]["llmMs"] = json!(0);
        insert(&conn, 4, "s", "e4", "assistant", silent, None);
        let mut timed = payload(usage(1, 2, 3, 4, 5));
        timed["data"]["usage"]["llmMs"] = json!(65_400);
        insert(&conn, 5, "s", "e5", "assistant", timed, None);
        let messages = read_db(&path, "ns").unwrap();
        let model = |entry: &str| {
            messages
                .iter()
                .find(|message| {
                    message
                        .dedup_key
                        .as_deref()
                        .is_some_and(|key| key.ends_with(entry))
                })
                .unwrap()
        };
        assert_eq!(model("e1").model_id, "glm-5.3-flash");
        assert_eq!(model("e2").model_id, "future-model-x");
        assert_eq!(model("e3").model_id, UNKNOWN_MODEL);
        assert_eq!(model("e4").model_id, UNKNOWN_MODEL);
        for message in &messages {
            assert_eq!(message.provider_id, "zhipu");
        }
        assert_eq!(model("e4").duration_ms, None);
        assert_eq!(model("e5").duration_ms, Some(65_400));
    }

    #[test]
    fn an_unchanged_scan_does_not_rewrite_the_cache() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache.json");
        let (_, conn) = database(dir.path(), "acct");
        insert(
            &conn,
            1,
            "s",
            "e1",
            "assistant",
            payload(usage(10, 0, 0, 0, 0)),
            None,
        );
        assert_eq!(parse_support(dir.path(), &cache).len(), 1);
        let written = std::fs::metadata(&cache).unwrap().modified().unwrap();
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(parse_support(dir.path(), &cache).len(), 1);
        assert_eq!(
            std::fs::metadata(&cache).unwrap().modified().unwrap(),
            written
        );
    }
}
