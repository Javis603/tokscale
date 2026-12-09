//! WorkBuddy AI — the international build — as its own Token Monitor client.
//!
//! Upstream folds every WorkBuddy surface into one client
//! (`ClientId::WorkBuddy`), because #1334 equated "WorkBuddy 5.5" with
//! "WorkBuddy AI" back when the CN build briefly moved its home to
//! `~/.workbuddy-ai`. Current builds keep separate homes — CN WorkBuddy in
//! `~/.workbuddy`, the international WorkBuddy AI in `~/.workbuddy-ai` — so
//! the shared root lands both editions' usage on one client (Token Monitor
//! issue #1109). Both builds write byte-identical Tencent buddy transcripts,
//! so the detailed reader is shared and only the home root and client id
//! differ; the scanner no longer points the upstream WorkBuddy lane at the AI
//! root, which this module owns instead.
//!
//! The SQLite fallback and its session-level merge mirror
//! `sessions/workbuddy.rs` with the client id swapped; a session present in
//! both homes stays counted once per edition, because every dedup key is
//! client-prefixed.

use crate::message_cache::{FingerprintStatus, SourceFingerprint};
use crate::sessions::tencent_buddy::{
    is_extension_log_source, is_jsonl_source, parse_extension_log_file, parse_jsonl_file,
};
use crate::sessions::utils::sqlite_for_each_row;
use crate::sessions::{
    normalize_workspace_key, workspace_label_from_key, SharedStr, UnifiedMessage,
};
use crate::TokenBreakdown;
use rayon::prelude::*;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

pub const CLIENT_ID: &str = "workbuddy-ai";
const HOME_DIR: &str = ".workbuddy-ai";
/// Matches the SQLite fallback model in `sessions/workbuddy.rs` and the
/// default model Token Tracker documents for both builds; records seen in the
/// wild always carry `providerData.model`.
const DEFAULT_MODEL: &str = "auto";

// Keep this cache independent of ClientId, like the other owned clients.
const CACHE_VERSION: u32 = 1;

#[derive(Clone, PartialEq, Serialize, Deserialize)]
struct CachedFile {
    fingerprint: SourceFingerprint,
    messages: Vec<UnifiedMessage>,
}

#[derive(Default, PartialEq, Serialize, Deserialize)]
struct Cache {
    version: u32,
    files: BTreeMap<PathBuf, CachedFile>,
}

pub fn parse(home_dir: &str) -> Vec<UnifiedMessage> {
    let home = Path::new(home_dir).join(HOME_DIR);
    // Different --home scans must not evict one another's history.
    let digest = Sha256::digest(home.as_os_str().as_encoded_bytes());
    let cache_path = crate::paths::get_cache_dir()
        .join("token-monitor")
        .join(format!("workbuddy-ai-{digest:x}.json"));
    parse_with(&home, &cache_path)
}

fn parse_with(home: &Path, cache_path: &Path) -> Vec<UnifiedMessage> {
    let loaded = std::fs::read(cache_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Cache>(&bytes).ok())
        .filter(|cache| cache.version == CACHE_VERSION)
        .unwrap_or_default();
    let results = collect_project_files(&home.join("projects"))
        .par_iter()
        .map(|path| {
            let (messages, cached) = cached_file(path, loaded.files.get(path), || {
                parse_workbuddy_ai_file(path)
            });
            (path.clone(), messages, cached)
        })
        .collect::<Vec<_>>();
    let mut next = Cache {
        version: CACHE_VERSION,
        ..Cache::default()
    };
    let mut detailed = Vec::new();
    for (path, messages, cached) in results {
        detailed.extend(messages.into_iter().map(|mut message| {
            // Date buckets depend on the current timezone, not the cached scan.
            message.refresh_derived_fields();
            message
        }));
        if let Some(cached) = cached {
            next.files.insert(path, cached);
        }
    }
    if next != loaded {
        save_cache(cache_path, &next);
    }
    // SQLite is a small aggregate fallback; read it live so WAL writes are
    // visible even when the main database's metadata has not changed.
    let fallback = parse_workbuddy_ai_sqlite(&home.join("workbuddy.db"));
    merge_detailed_and_fallback(detailed, fallback)
}

fn cached_file(
    path: &Path,
    previous: Option<&CachedFile>,
    parse: impl FnOnce() -> Vec<UnifiedMessage>,
) -> (Vec<UnifiedMessage>, Option<CachedFile>) {
    let before = match SourceFingerprint::check_path(path, previous.map(|entry| &entry.fingerprint))
    {
        Some(FingerprintStatus::Unchanged) => {
            let entry = previous.expect("an unchanged fingerprint requires a cached file");
            return (entry.messages.clone(), Some(entry.clone()));
        }
        Some(FingerprintStatus::Changed(fingerprint)) => fingerprint,
        None => return (parse(), None),
    };
    let messages = parse();
    // A concurrent write must not make a partial read reusable on later ticks.
    let cached = matches!(
        SourceFingerprint::check_path(path, Some(&before)),
        Some(FingerprintStatus::Unchanged)
    )
    .then(|| CachedFile {
        fingerprint: before,
        messages: messages.clone(),
    });
    (messages, cached)
}

fn save_cache(path: &Path, cache: &Cache) {
    use std::io::Write;
    let Some(parent) = path.parent() else { return };
    let Ok(bytes) = serde_json::to_vec(cache) else {
        return;
    };
    if std::fs::create_dir_all(parent).is_err() {
        return;
    }
    // Exclusive temporary files keep concurrent CLI scans from sharing a writer.
    let nonce = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tmp = path.with_extension(format!("{}-{nonce}.tmp", std::process::id()));
    let Ok(mut file) = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp)
    else {
        return;
    };
    let written = file.write_all(&bytes).is_ok();
    drop(file);
    if written {
        let _ = crate::fs_atomic::replace_file(&tmp, path);
    }
    let _ = std::fs::remove_file(tmp);
}

fn parse_workbuddy_ai_file(path: &Path) -> Vec<UnifiedMessage> {
    if is_jsonl_source(path) {
        return parse_jsonl_file(CLIENT_ID, DEFAULT_MODEL, path);
    }
    if is_extension_log_source(path) {
        return parse_extension_log_file(CLIENT_ID, DEFAULT_MODEL, path);
    }
    Vec::new()
}

/// Every `*.jsonl` under `projects/`, including nested
/// `<sessionId>/subagents/agent-*.jsonl` files. Mirrors the upstream scanner's
/// pattern walk for the WorkBuddy roots this client took over.
fn collect_project_files(root: &Path) -> Vec<PathBuf> {
    crate::scanner::scan_directory(&root.to_string_lossy(), "*.jsonl")
}

/// Mirror of `merge_workbuddy_messages` in `lib.rs`: a SQLite fallback row is
/// redundant exactly when its session already has detailed JSONL coverage,
/// independent of calendar day. Both parsers derive `session_id` from the same
/// WorkBuddy session identifier, so the keys are directly comparable. The
/// disjoint-set grouping also collapses copies of one session (subagent
/// transcripts quote the parent's usage) onto the most complete row.
fn merge_detailed_and_fallback(
    detailed_messages: Vec<UnifiedMessage>,
    fallback_messages: Vec<UnifiedMessage>,
) -> Vec<UnifiedMessage> {
    let detailed_sessions: HashSet<SharedStr> = detailed_messages
        .iter()
        .filter(|message| !message.session_id.is_empty())
        .map(|message| message.session_id.clone())
        .collect();
    // Group by session key and every copy key. The largest row represents
    // the group, with scan order breaking ties.
    let mut parents: Vec<_> = (0..detailed_messages.len()).collect();
    let mut sessions = HashMap::new();
    let mut copies = HashMap::new();
    let completeness = |index: usize| {
        (
            detailed_messages[index].tokens.total(),
            std::cmp::Reverse(index),
        )
    };
    for (index, message) in detailed_messages.iter().enumerate() {
        let Some(key) = message.dedup_key.as_deref() else {
            continue;
        };
        let (session_key, copy_keys) =
            crate::sessions::tencent_buddy::split_workbuddy_dedup_key(key);
        let by_session = *sessions.entry(session_key).or_insert(index);
        let by_copy = copy_keys
            .lines()
            .map(|key| *copies.entry(key).or_insert(index));
        for previous in std::iter::once(by_session).chain(by_copy) {
            let left = crate::sessions::utils::disjoint_set_root(&mut parents, previous);
            let right = crate::sessions::utils::disjoint_set_root(&mut parents, index);
            if completeness(left) >= completeness(right) {
                parents[right] = left;
            } else {
                parents[left] = right;
            }
        }
    }
    let mut merged: Vec<_> = detailed_messages
        .into_iter()
        .enumerate()
        .filter_map(|(index, message)| (parents[index] == index).then_some(message))
        .collect();

    let mut seen = HashSet::new();
    merged.extend(fallback_messages.into_iter().filter(|message| {
        !detailed_sessions.contains(&message.session_id)
            && crate::should_keep_deduped_message(&mut seen, message)
    }));
    merged
}

#[derive(Debug)]
struct WorkBuddyAiUsageRow {
    session_id: String,
    used: i64,
    updated_at: i64,
    model: Option<String>,
    cwd: Option<String>,
}

/// Mirror of `parse_workbuddy_sqlite` in `sessions/workbuddy.rs` reporting
/// under this client's id. Copied rather than parameterized so upstream syncs
/// never touch that file.
fn parse_workbuddy_ai_sqlite(db_path: &Path) -> Vec<UnifiedMessage> {
    let query = r#"
        SELECT
            su.session_id,
            su.used,
            su.updated_at,
            s.model,
            s.cwd
        FROM session_usage su
        LEFT JOIN sessions s ON s.id = su.session_id
        WHERE su.used IS NOT NULL
          AND su.used > 0
          AND su.updated_at IS NOT NULL
          AND su.updated_at > 0
        "#;

    let mut messages = Vec::new();
    sqlite_for_each_row(db_path, query, Some("WorkBuddy AI usage"), &mut |row| {
        messages.push(usage_row_to_message(WorkBuddyAiUsageRow {
            session_id: row.get(0)?,
            used: row.get::<_, Option<i64>>(1)?.unwrap_or(0),
            updated_at: row.get::<_, Option<i64>>(2)?.unwrap_or(0),
            model: row.get(3)?,
            cwd: row.get(4)?,
        }));
        Ok(())
    });

    messages
}

fn usage_row_to_message(row: WorkBuddyAiUsageRow) -> UnifiedMessage {
    let model_id = row
        .model
        .as_deref()
        .map(str::trim)
        .filter(|model| !model.is_empty())
        .unwrap_or(DEFAULT_MODEL)
        .to_string();
    let provider_id = crate::provider_identity::inferred_provider_from_model(&model_id)
        .unwrap_or(CLIENT_ID)
        .to_string();

    let mut message = UnifiedMessage::new(
        CLIENT_ID,
        model_id,
        provider_id,
        row.session_id.clone(),
        normalize_timestamp_ms(row.updated_at),
        TokenBreakdown {
            input: row.used.max(0),
            output: 0,
            cache_read: 0,
            cache_write: 0,
            cache_write_1h: 0,
            reasoning: 0,
        },
        0.0,
    );
    // Include `updated_at` so distinct usage rows for the same session (e.g.
    // per-date or incremental writes) are not collapsed by the dedup key.
    message.dedup_key = Some(format!(
        "{}:{}:{}",
        CLIENT_ID, row.session_id, row.updated_at
    ));

    if let Some(workspace_key) = row.cwd.as_deref().and_then(normalize_workspace_key) {
        let workspace_label = workspace_label_from_key(&workspace_key);
        message.set_workspace(Some(workspace_key), workspace_label);
    }

    message
}

fn normalize_timestamp_ms(timestamp: i64) -> i64 {
    if timestamp > 10_000_000_000 {
        timestamp
    } else {
        timestamp.saturating_mul(1000)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::params;

    const USAGE_LINE: &str = r#"{"id":"assistant-1","timestamp":1780000000100,"type":"message","role":"assistant","status":"completed","sessionId":"session-1","cwd":"/Users/alice/repo","providerData":{"model":"gpt-5.6","messageId":"msg-1"},"message":{"usage":{"prompt_tokens":24486,"completion_tokens":3}}}"#;

    fn scan(home: &Path) -> Vec<UnifiedMessage> {
        parse_with(&home.join(HOME_DIR), &home.join("test-cache.json"))
    }

    fn write_session_jsonl(home: &Path, session_file: &str) -> PathBuf {
        let project_dir = home
            .join(HOME_DIR)
            .join("projects")
            .join("c-Users-alice-repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        let path = project_dir.join(session_file);
        std::fs::write(&path, USAGE_LINE).unwrap();
        path
    }

    fn create_ai_db(home: &Path) -> PathBuf {
        let db_path = home.join(HOME_DIR).join("workbuddy.db");
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute_batch(
            r#"
            CREATE TABLE sessions (
                id TEXT PRIMARY KEY,
                cwd TEXT,
                model TEXT
            );
            CREATE TABLE session_usage (
                session_id TEXT PRIMARY KEY,
                used INTEGER,
                size INTEGER,
                updated_at INTEGER,
                credit_json TEXT
            );
            "#,
        )
        .unwrap();
        drop(conn);
        db_path
    }

    #[test]
    fn parse_reads_jsonl_under_the_ai_client() {
        let dir = tempfile::tempdir().unwrap();
        write_session_jsonl(dir.path(), "session-1.jsonl");

        let messages = scan(dir.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "workbuddy-ai");
        assert_eq!(messages[0].model_id, "gpt-5.6");
        assert_eq!(messages[0].session_id, "session-1");
        assert_eq!(
            messages[0].dedup_key.as_deref(),
            Some("workbuddy-ai:session-1:msg-1")
        );
    }

    #[test]
    fn parse_reads_a_nested_subagent_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir
            .path()
            .join(HOME_DIR)
            .join("projects")
            .join("c-Users-alice-repo");
        let subagent_dir = project_dir.join("session-1").join("subagents");
        std::fs::create_dir_all(&subagent_dir).unwrap();
        std::fs::write(subagent_dir.join("agent-1.jsonl"), USAGE_LINE).unwrap();

        let messages = scan(dir.path());

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "workbuddy-ai");
    }

    #[test]
    fn sqlite_fallback_covers_only_sessions_without_detailed_jsonl() {
        let dir = tempfile::tempdir().unwrap();
        write_session_jsonl(dir.path(), "session-1.jsonl");
        let db_path = create_ai_db(dir.path());
        let conn = rusqlite::Connection::open(&db_path).unwrap();
        conn.execute(
            "INSERT INTO sessions (id, cwd, model) VALUES (?1, ?2, ?3)",
            params!["session-1", "/Users/alice/repo", "gpt-5.6"],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions (id, cwd, model) VALUES (?1, ?2, ?3)",
            params!["session-2", "/Users/alice/repo", "gpt-6"],
        )
        .unwrap();
        for (session, used) in [("session-1", 24486_i64), ("session-2", 500_i64)] {
            conn.execute(
                "INSERT INTO session_usage (session_id, used, size, updated_at, credit_json) VALUES (?1, ?2, ?3, ?4, ?5)",
                params![session, used, 1_000_000_i64, 1_780_000_000_000_i64, "{}"],
            )
            .unwrap();
        }
        drop(conn);

        let messages = scan(dir.path());

        // session-1 keeps its detailed JSONL row; session-2 is fallback-only.
        assert_eq!(messages.len(), 2);
        let detailed = messages
            .iter()
            .find(|message| message.session_id == "session-1")
            .unwrap();
        assert_eq!(
            detailed.dedup_key.as_deref(),
            Some("workbuddy-ai:session-1:msg-1")
        );
        let fallback = messages
            .iter()
            .find(|message| message.session_id == "session-2")
            .unwrap();
        assert_eq!(fallback.model_id, "gpt-6");
        assert_eq!(fallback.tokens.input, 500);
    }

    #[test]
    fn unchanged_transcripts_skip_the_parser() {
        let home = tempfile::tempdir().unwrap();
        let path = write_session_jsonl(home.path(), "session.jsonl");
        let (first, cached) = cached_file(&path, None, || parse_workbuddy_ai_file(&path));
        assert_eq!(first.len(), 1);
        let (warm, _) = cached_file(&path, cached.as_ref(), || {
            panic!("warm scan reparsed transcript")
        });
        assert_eq!(warm, first);

        // Samples catch changed bytes even when length and mtime are restored.
        let modified = std::fs::metadata(&path).unwrap().modified().unwrap();
        std::fs::write(&path, USAGE_LINE.replace("24486", "24487")).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
        let (updated, _) = cached_file(&path, cached.as_ref(), || parse_workbuddy_ai_file(&path));
        assert_eq!(updated[0].tokens.input, 24487);
    }

    #[test]
    fn a_write_during_parsing_is_not_cached() {
        let home = tempfile::tempdir().unwrap();
        let path = write_session_jsonl(home.path(), "session.jsonl");
        let (_, cached) = cached_file(&path, None, || {
            let messages = parse_workbuddy_ai_file(&path);
            std::fs::write(&path, USAGE_LINE.replace("24486", "24487")).unwrap();
            messages
        });
        assert!(cached.is_none());
    }

    #[test]
    fn persisted_cache_tracks_changes_and_removals() {
        let home = tempfile::tempdir().unwrap();
        let path = write_session_jsonl(home.path(), "session.jsonl");
        let first = scan(home.path());
        let cache_path = home.path().join("test-cache.json");
        let bytes = std::fs::read(&cache_path).unwrap();
        let persisted: Cache = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(persisted.files.len(), 1);
        assert_eq!(scan(home.path()), first);
        assert_eq!(std::fs::read(&cache_path).unwrap(), bytes);
        std::fs::write(&path, USAGE_LINE.replace("24486", "24487")).unwrap();
        assert_eq!(scan(home.path())[0].tokens.input, 24487);
        std::fs::remove_file(&path).unwrap();
        assert!(scan(home.path()).is_empty());
        let persisted: Cache =
            serde_json::from_slice(&std::fs::read(&cache_path).unwrap()).unwrap();
        assert!(persisted.files.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn project_walk_terminates_with_a_directory_cycle() {
        let home = tempfile::tempdir().unwrap();
        let path = write_session_jsonl(home.path(), "session.jsonl");
        let projects = home.path().join(HOME_DIR).join("projects");
        std::os::unix::fs::symlink(&projects, projects.join("cycle")).unwrap();
        assert_eq!(collect_project_files(&projects), vec![path]);
    }

    #[cfg(unix)]
    #[test]
    fn project_walk_does_not_follow_directory_symlinks() {
        let home = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let local = write_session_jsonl(home.path(), "local.jsonl");
        std::fs::write(outside.path().join("outside.jsonl"), USAGE_LINE).unwrap();
        let projects = home.path().join(HOME_DIR).join("projects");
        std::os::unix::fs::symlink(outside.path(), projects.join("linked")).unwrap();
        assert_eq!(collect_project_files(&projects), vec![local]);
    }

    #[test]
    fn parse_returns_empty_for_a_missing_home() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("empty-home");
        assert!(scan(&missing).is_empty());
    }
}
