//! CatPaw assistant local usage: the domestic `catpaw-moon` and overseas
//! `catpaw-overseas` SQLite stores under the platform app-data root
//! (`~/Library/Application Support` on macOS, the native roaming app-data
//! directory on Windows). Explicit homes and a redirected Windows `HOME`
//! resolve the root under that home instead of the host's live profile.
//!
//! Usage is projected from `ui_sdk_messages`; the per-reply `modelDisplayName`
//! stamped by the client is preferred for model attribution, falling back to
//! session model selection from `sessions` when absent. Session titles and
//! subagent parent links come from the `sessions` metadata (and its
//! `subSessions` list), with `conversations` as the parent/title fallback;
//! workspaces come from the first line (`cwd` only) of
//! `~/.catpaw/projects/*/*.jsonl` when present. Each reply's
//! `updated_at_ms - created_at_ms` is reported as its duration so the shared
//! performance block can derive throughput and active time. No message body or
//! credential is read. The usage buckets
//! are disjoint: `promptTokens` is uncached input, `cacheReadTokens` and
//! `cacheWriteTokens` are separate additive buckets, and their sum
//! must match one of the recorded totals: `usage.totalTokens`, or the sibling
//! `contextInfo.totalUsageTokens` on rows whose stored total predates
//! cache-read accounting. Reasoning and 1-hour cache-write tokens are not
//! independently persisted and stay zero instead of being inferred.
//!
//! Model ids are edition-specific. Auto, routing, unknown and conflicting ids
//! are never mapped to a catalog model and stay out of automatic pricing.
//!
//! A changed source is re-read in one read-only transaction and replaces its
//! whole previous snapshot; each source is fingerprinted by database and WAL
//! size/mtime, so unchanged ones skip the re-read, and any failed read
//! (schema, counters, budget, I/O) retains that source's last complete
//! snapshot. A stable `catpaw.lock` sidecar serializes cache load, source
//! scans and publication, so a concurrent scan cannot overwrite a newer
//! result; without the lock, sources are still read but no cache is written.

use super::{js, Scope};
use crate::sessions::utils::open_readonly_sqlite;
use crate::sessions::UnifiedMessage;
use crate::TokenBreakdown;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tracing::warn;

pub const CLIENT_ID: &str = "catpaw";
const MAX_DBS: usize = 256;
const MAX_ROWS: usize = 100_000;
const MAX_BYTES: usize = 50 * 1024 * 1024;
// A reply that spans longer than an hour is treated as a suspended or resumed
// turn rather than generation time, so it contributes no timing sample.
const MAX_DURATION_MS: i64 = 3_600_000;
const CACHE_VERSION: u32 = 9;

#[derive(Clone, Copy)]
enum Edition {
    Domestic,
    Overseas,
}

impl Edition {
    fn directory(self) -> &'static str {
        match self {
            Self::Domestic => "catpaw-moon",
            Self::Overseas => "catpaw-overseas",
        }
    }

    // App model-types snapshots: domestic 2026-10-04, overseas 2026-10-06.
    // Integers are edition-specific; rateMultiplier is not a token price.
    fn model(self, id: i64) -> Option<&'static str> {
        match (self, id) {
            (_, 0) | (Self::Overseas, 10000003) => Some("auto"),
            (Self::Domestic, 63) => Some("deepseek-v4-flash"),
            (Self::Domestic, 64) => Some("deepseek-v4-pro"),
            (Self::Domestic, 70) => Some("MiniMax-M3"),
            (Self::Domestic, 77) | (Self::Overseas, 10000002) => Some("LongCat-2.0"),
            (Self::Domestic, 83) | (Self::Overseas, 10000007) => Some("kimi-k3"),
            (Self::Domestic, 89) | (Self::Overseas, 10000005) => Some("glm-5.3"),
            (Self::Domestic, 91) | (Self::Overseas, 10000006) => Some("glm-5.3-flash"),
            (Self::Domestic, 98) => Some("glm-5.3-flashx"),
            (Self::Overseas, 10000001) => Some("gpt-5.6-terra"),
            _ => None,
        }
    }
}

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
    if !cfg!(any(target_os = "macos", windows)) {
        // No Linux product root is read; fixtures still exercise the reader there.
        return Vec::new();
    }
    let support = PathBuf::from(
        crate::clients::PathRoot::AppData
            .resolve_with_env_strategy(scope.home_dir, scope.use_env_roots),
    );
    parse_support_with_home(
        &support,
        &crate::paths::get_cache_dir().join("token-monitor/catpaw.json"),
        Some(Path::new(scope.home_dir)),
    )
}

fn database_name(name: &str) -> bool {
    name.strip_prefix("catpaw-memory-")
        .and_then(|name| name.strip_suffix(".db"))
        .is_some_and(|scope| {
            !scope.is_empty()
                && scope != "anon"
                && scope
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'_' || c == b'-')
        })
}

fn databases(root: &Path) -> io::Result<Vec<PathBuf>> {
    let entries = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry?;
        if entry.file_name().to_str().is_some_and(database_name) {
            paths.push(entry.path());
            if paths.len() > MAX_DBS {
                return Err(io::Error::other("database discovery budget exceeded"));
            }
        }
    }
    Ok(paths)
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

// CatPaw's local workspace transcripts mirror the Claude Code layout under
// `~/.catpaw/projects/<encoded-workspace>/<conversation-id>.jsonl`. Only the
// `cwd` on the first line is read, to label a session's workspace like the
// other clients that store `cwd` beside their usage. An absent directory or a
// malformed file simply leaves that session's workspace unknown.
fn project_workspaces(home: Option<&Path>) -> HashMap<String, String> {
    let mut workspaces = HashMap::new();
    let Some(home) = home else {
        return workspaces;
    };
    let root = home.join(".catpaw").join("projects");
    let Ok(entries) = std::fs::read_dir(&root) else {
        return workspaces;
    };
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir()) {
            continue;
        }
        let Ok(files) = std::fs::read_dir(entry.path()) else {
            continue;
        };
        for file in files.flatten() {
            let path = file.path();
            let Some(conversation) = path
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.strip_suffix(".jsonl"))
            else {
                continue;
            };
            let Ok(handle) = File::open(&path) else {
                continue;
            };
            let mut first = String::new();
            if BufReader::new(handle.take(64 * 1024))
                .read_line(&mut first)
                .is_err()
            {
                continue;
            }
            let Ok(value) = serde_json::from_str::<Value>(first.trim_start_matches('\u{feff}'))
            else {
                continue;
            };
            if let Some(cwd) = value.get("cwd").and_then(Value::as_str) {
                if let Some(key) = crate::sessions::normalize_workspace_key(cwd) {
                    workspaces.insert(conversation.to_owned(), key);
                }
            }
        }
    }
    workspaces
}

#[cfg(test)]
fn parse_support(support: &Path, cache_path: &Path) -> Vec<UnifiedMessage> {
    parse_support_with_home(support, cache_path, None)
}

fn parse_support_with_home(
    support: &Path,
    cache_path: &Path,
    home: Option<&Path>,
) -> Vec<UnifiedMessage> {
    // Lock a stable sidecar, not the JSON inode that atomic replacement removes.
    // Keep the guard through loading, source scans and publication so an older
    // concurrent scan cannot overwrite another scan's last complete read.
    let cache_lock = match lock_cache(cache_path) {
        Ok(file) => Some(file),
        Err(error) => {
            warn!(%error, "CatPaw cache lock unavailable; reading without cache writes");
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
    let workspaces = project_workspaces(home);
    for edition in [Edition::Domestic, Edition::Overseas] {
        let prefix = format!("{scope}{}:", edition.directory());
        let root = support.join(edition.directory());
        let paths = match databases(&root) {
            Ok(paths) => paths,
            Err(_) => {
                warn!(
                    edition = edition.directory(),
                    "CatPaw discovery failed; retaining last complete read"
                );
                continue;
            }
        };
        let sources: BTreeMap<_, _> = paths
            .into_iter()
            .map(|path| (format!("{prefix}{}", js::path_namespace(&path)), path))
            .collect();
        next.sources
            .retain(|key, _| !key.starts_with(&prefix) || sources.contains_key(key));
        for (key, path) in sources {
            let fresh = (|| {
                let current =
                    fingerprint(&path).map_err(|_| "source metadata unavailable".to_string())?;
                if next
                    .sources
                    .get(&key)
                    .is_some_and(|cached| cached.fingerprint == current)
                {
                    return Ok(None);
                }
                let messages = read_db_with_workspaces(&path, edition, &key, &workspaces)?;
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
                    warn!(edition = edition.directory(), %error, "CatPaw read failed; retaining last complete read")
                }
            }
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

fn tokens(usage: &Value, recorded_total: Option<i64>) -> Result<TokenBreakdown, String> {
    let tokens = TokenBreakdown {
        input: count(usage, "promptTokens")?,
        output: count(usage, "completionTokens")?,
        cache_read: count(usage, "cacheReadTokens")?,
        cache_write: count(usage, "cacheWriteTokens")?,
        ..Default::default()
    };
    let total = tokens.total();
    if total != count(usage, "totalTokens")? && Some(total) != recorded_total {
        return Err("token sum differs from the recorded totals".into());
    }
    Ok(tokens)
}

// Older builds stored usage.totalTokens without cache reads; the sibling
// contextInfo.totalUsageTokens carries the all-bucket total. Anything that is
// not a nonnegative integral JS-safe number leaves the anchor unavailable
// rather than failing the row.
fn recorded_total(value: Option<rusqlite::types::Value>) -> Option<i64> {
    let (n, integral) = match value? {
        rusqlite::types::Value::Integer(n) => (n as f64, true),
        rusqlite::types::Value::Real(n) => (n, n.fract() == 0.0),
        _ => return None,
    };
    (integral && n.is_finite() && (0.0..=js::MAX_SAFE_INTEGER).contains(&n)).then_some(n as i64)
}

fn model(edition: Edition, extra: &Value) -> (String, bool) {
    let current = [
        "persistedModelId",
        "persistedModelMode",
        "persistedModelSelection",
    ]
    .iter()
    .any(|key| extra.get(key).is_some_and(|v| !v.is_null()));
    let (id_key, mode_key, selection_key) = if current {
        (
            "persistedModelId",
            "persistedModelMode",
            "persistedModelSelection",
        )
    } else {
        (
            "initialSelectedModelId",
            "initialModelMode",
            "initialModelSelection",
        )
    };
    let selection = &extra[selection_key];
    let mode = extra[mode_key].as_str();
    let persisted = extra[id_key].as_i64();
    let safe_model_id = |value: &Value| {
        value
            .as_i64()
            .filter(|id| id.unsigned_abs() <= js::MAX_SAFE_INTEGER as u64)
    };
    let selected = safe_model_id(&selection["modelId"]);
    // The app rejects partial selections and invalid lastSelectedModelId values.
    let selection_auto = selection["isAuto"].as_bool().filter(|_| {
        selected.is_some()
            && selection
                .get("lastSelectedModelId")
                .is_none_or(|value| safe_model_id(value).is_some())
    });
    if selection_auto == Some(true) || (selection_auto.is_none() && mode == Some("auto")) {
        return ("auto".into(), false);
    }
    if matches!((persisted, selected), (Some(a), Some(b)) if a != b) {
        return (format!("{}-model-conflict", edition.directory()), false);
    }
    let id = selected
        .filter(|_| selection_auto.is_some())
        .or(persisted)
        .or(match mode {
            Some("lite") => Some(10001),
            Some("pro") => Some(10002),
            Some("max") => Some(10003),
            _ => None,
        });
    match id {
        Some(id) => match edition.model(id) {
            Some("auto") => ("auto".into(), false),
            Some(name) => (name.into(), true),
            None => (format!("{}-model-{id}", edition.directory()), false),
        },
        None => (format!("{}-model-unknown", edition.directory()), false),
    }
}

// Per-reply model name stamped by CatPaw itself. Unlike the session's current
// selection it stays correct when a conversation switched models mid-thread,
// and names models outside the static integer table (e.g. Kimi-K3.2-Flash).
fn model_display_name(value: Option<&str>) -> Option<String> {
    let name = value?.trim();
    (!name.is_empty() && name.chars().count() <= 256).then(|| name.to_owned())
}

// Session titles come from `sessions.extra.title` for top-level conversations
// and from the parent's `subSessions` entry for a subagent conversation.
fn session_title(value: Option<&str>) -> Option<String> {
    let title = value?.trim();
    (!title.is_empty() && title.chars().count() <= 256).then(|| title.to_owned())
}

// SQLite projects numeric usage, the recorded totals, per-reply model display
// name, session model selection, the session title and any subagent link (a
// parent session lists its subagents in `subSessions`); never body or
// credentials. The row limit is one past the read budget: an over-budget
// source must fail the row-budget check instead of arriving truncated as a
// valid snapshot.
const USAGE_SQL: &str = "
SELECT m.conversation_id, m.message_id, m.created_at_ms, m.updated_at_ms,
       m.schema_version, json_extract(m.payload, '$.extra.contextInfo.usage'),
       CASE WHEN json_type(m.payload, '$.extra.contextInfo.totalUsageTokens') IN ('integer', 'real')
            THEN json_extract(m.payload, '$.extra.contextInfo.totalUsageTokens') END,
       (SELECT json_object(
          'persistedModelId', json_extract(s.extra, '$.persistedModelId'),
          'persistedModelMode', json_extract(s.extra, '$.persistedModelMode'),
          'persistedModelSelection', json_extract(s.extra, '$.persistedModelSelection'),
          'initialSelectedModelId', json_extract(s.extra, '$.initialSelectedModelId'),
          'initialModelMode', json_extract(s.extra, '$.initialModelMode'),
          'initialModelSelection', json_extract(s.extra, '$.initialModelSelection'),
          'title', json_extract(s.extra, '$.title'))
        FROM sessions s WHERE s.conversation_id = m.conversation_id LIMIT 1),
       CASE WHEN json_type(m.payload, '$.modelDisplayName') = 'text'
            THEN json_extract(m.payload, '$.modelDisplayName') END,
       (SELECT json_object(
          'title', json_extract(ss.value, '$.title'),
          'description', json_extract(ss.value, '$.description'),
          'parent', COALESCE(json_extract(ss.value, '$.parentSessionId'),
                             json_extract(p.extra, '$.conversationId')))
        FROM sessions p,
             json_each(CASE WHEN json_type(p.extra, '$.subSessions') = 'array'
                            THEN json_extract(p.extra, '$.subSessions') ELSE '[]' END) ss
        WHERE json_extract(ss.value, '$.conversationId') = m.conversation_id
        LIMIT 1)
FROM ui_sdk_messages m
WHERE m.role = 'assistant' AND json_type(m.payload, '$.extra.contextInfo.usage') <> 'null'
ORDER BY m.updated_at_ms, m.seq LIMIT ?1";

const USAGE_ROW_LIMIT: i64 = (MAX_ROWS + 1) as i64;

// `conversations` is CatPaw's session index. Older databases may lack the
// table or either column, so an unusable schema reads as an empty mapping.
#[derive(Default)]
struct ConversationLinks {
    project: HashMap<String, String>,
    parent: HashMap<String, String>,
}

fn conversation_links(tx: &rusqlite::Transaction<'_>) -> ConversationLinks {
    let mut links = ConversationLinks::default();
    let collect = |sql: &str, target: &mut HashMap<String, String>| {
        let Ok(mut statement) = tx.prepare(sql) else {
            return;
        };
        let Ok(rows) = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
        }) else {
            return;
        };
        for row in rows.flatten() {
            let Some(value) = row.1 else {
                continue;
            };
            let value = value.trim();
            if !row.0.is_empty() && !value.is_empty() {
                target.insert(row.0, value.to_owned());
            }
        }
    };
    collect(
        "SELECT conversation_id, project_id FROM conversations",
        &mut links.project,
    );
    collect(
        "SELECT conversation_id, parent_conversation_id FROM conversations",
        &mut links.parent,
    );
    links
}

#[cfg(test)]
fn read_db(path: &Path, edition: Edition, namespace: &str) -> Result<Vec<UnifiedMessage>, String> {
    read_db_with_workspaces(path, edition, namespace, &HashMap::new())
}

fn read_db_with_workspaces(
    path: &Path,
    edition: Edition,
    namespace: &str,
    workspaces: &HashMap<String, String>,
) -> Result<Vec<UnifiedMessage>, String> {
    let mut conn = open_readonly_sqlite(path).map_err(|_| "database open failed")?;
    conn.busy_timeout(Duration::from_secs(3))
        .map_err(|_| "busy timeout setup failed")?;
    conn.execute_batch("PRAGMA query_only=ON")
        .map_err(|_| "query-only setup failed")?;
    let tx = conn.transaction().map_err(|_| "read transaction failed")?;
    let links = conversation_links(&tx);
    let project_workspaces: HashMap<&str, &str> = links
        .project
        .iter()
        .filter_map(|(conversation, project)| {
            workspaces
                .get(conversation)
                .map(|workspace| (project.as_str(), workspace.as_str()))
        })
        .collect();
    let mut statement = tx
        .prepare(USAGE_SQL)
        .map_err(|_| "unsupported database schema")?;
    let mut rows = statement
        .query(rusqlite::params![USAGE_ROW_LIMIT])
        .map_err(|_| "usage query failed")?;
    let mut messages = BTreeMap::new();
    let mut bytes = 0usize;
    let mut count = 0usize;
    while let Some(row) = rows.next().map_err(|_| "usage read incomplete")? {
        count += 1;
        if count > MAX_ROWS {
            return Err("row budget exceeded".into());
        }
        let decode = |_| "usage row decode failed".to_string();
        let conversation: String = row.get(0).map_err(decode)?;
        let id: String = row.get(1).map_err(decode)?;
        let created: Option<i64> = row.get(2).map_err(decode)?;
        let updated: i64 = row.get(3).map_err(decode)?;
        let schema: i64 = row.get(4).map_err(decode)?;
        let usage: String = row.get(5).map_err(decode)?;
        let recorded: Option<rusqlite::types::Value> = row.get(6).map_err(decode)?;
        let selection: Option<String> = row.get(7).map_err(decode)?;
        let display_name: Option<String> = row.get(8).map_err(decode)?;
        let subagent: Option<String> = row.get(9).map_err(decode)?;
        bytes += conversation.len()
            + id.len()
            + usage.len()
            + selection.as_ref().map_or(0, String::len)
            + display_name.as_ref().map_or(0, String::len)
            + subagent.as_ref().map_or(0, String::len);
        if bytes > MAX_BYTES {
            return Err("byte budget exceeded".into());
        }
        if schema != 1 || conversation.is_empty() || id.is_empty() {
            return Err("unsupported message schema or missing identity".into());
        }
        let usage: Value = serde_json::from_str(&usage).map_err(|_| "invalid usage JSON")?;
        let tokens = tokens(&usage, recorded_total(recorded))?;
        let selection: Value = serde_json::from_str(selection.as_deref().unwrap_or("{}"))
            .map_err(|_| "invalid model selection JSON")?;
        let subagent: Value = serde_json::from_str(subagent.as_deref().unwrap_or("{}"))
            .map_err(|_| "invalid subagent metadata JSON")?;
        let title = session_title(selection.get("title").and_then(Value::as_str))
            .or_else(|| session_title(subagent.get("title").and_then(Value::as_str)))
            .or_else(|| session_title(subagent.get("description").and_then(Value::as_str)));
        // `subSessions` on the parent is the primary link; `conversations`
        // keeps the same parent for children missing from that list.
        let parent_conversation = subagent
            .get("parent")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|parent| !parent.is_empty() && *parent != conversation)
            .map(str::to_owned)
            .or_else(|| links.parent.get(&conversation).cloned());
        let parent_conversation = parent_conversation
            .as_deref()
            .filter(|parent| *parent != conversation);
        let parent_session =
            parent_conversation.map(|parent| format!("catpaw:{namespace}:{parent}"));
        // A deleted project transcript leaves the session's own workspace
        // unknown; siblings in the same project still carry the path.
        let workspace = workspaces
            .get(&conversation)
            .map(String::as_str)
            .or_else(|| {
                parent_conversation.and_then(|parent| workspaces.get(parent).map(String::as_str))
            })
            .or_else(|| {
                links
                    .project
                    .get(&conversation)
                    .and_then(|project| project_workspaces.get(project.as_str()).copied())
            })
            .map(str::to_owned);
        let (model, provider) = match model_display_name(display_name.as_deref()) {
            // Keep display-named replies unpriced under catalog rates, matching
            // the scan's subscription pricing convention for unknown CatPaw ids.
            Some(name) => (name, "unpriced:catpaw"),
            None => {
                let (model, known) = model(edition, &selection);
                let provider = if known {
                    crate::provider_identity::inferred_provider_from_model(&model)
                        .unwrap_or(CLIENT_ID)
                } else {
                    "unpriced:catpaw"
                };
                (model, provider)
            }
        };
        let valid_time = |n: &i64| *n > 0 && *n <= 8_640_000_000_000_000;
        let timestamp = created
            .filter(valid_time)
            .or_else(|| Some(updated).filter(valid_time))
            .unwrap_or(0);
        // A reply's duration is the gap between its start and its final update,
        // the same start/end shape other clients report for throughput.
        let duration = created
            .filter(valid_time)
            .zip(Some(updated).filter(valid_time))
            .map(|(start, end)| end - start)
            .filter(|duration| *duration > 0 && *duration <= MAX_DURATION_MS);
        let session = format!("catpaw:{namespace}:{conversation}");
        let dedup = format!("{session}:{id}");
        // Same SDK id can move between seq slots after a session rewrite.
        // SQL orders by update time so the latest copy replaces earlier ones.
        let mut message = UnifiedMessage::new_with_dedup(
            CLIENT_ID,
            model,
            provider,
            session,
            timestamp,
            tokens,
            0.0,
            Some(dedup.clone()),
        );
        message.session_title = title.map(crate::sessions::SharedStr::from);
        message.parent_session_id = parent_session.map(crate::sessions::SharedStr::from);
        message.duration_ms = duration;
        if let Some(key) = workspace {
            let label = crate::sessions::workspace_label_from_key(&key);
            message.set_workspace(Some(key), label);
        }
        messages.insert(dedup, message);
    }
    Ok(messages.into_values().collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sessions::CostSource;
    use serde_json::json;

    const TIME: i64 = 1_790_848_800_000;

    fn database(
        support: &Path,
        edition: Edition,
        scope: &str,
        id: i64,
    ) -> (PathBuf, rusqlite::Connection) {
        let root = support.join(edition.directory());
        std::fs::create_dir_all(&root).unwrap();
        let path = root.join(format!("catpaw-memory-{scope}.db"));
        let conn = rusqlite::Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE sessions (id TEXT, extra TEXT,
          conversation_id TEXT GENERATED ALWAYS AS (json_extract(extra, '$.conversationId')) STORED);
          CREATE TABLE ui_sdk_messages (conversation_id TEXT, seq INTEGER, message_id TEXT, role TEXT,
          payload TEXT, created_at_ms INTEGER, updated_at_ms INTEGER, schema_version INTEGER,
          PRIMARY KEY(conversation_id, seq));").unwrap();
        let extra = json!({"conversationId":"c", "initialModelMode":"auto", "persistedModelId":id,
            "persistedModelSelection":{"isAuto":false,"modelId":id},"title":"Test session"});
        conn.execute(
            "INSERT INTO sessions(id,extra) VALUES('s',?1)",
            [extra.to_string()],
        )
        .unwrap();
        (path, conn)
    }

    fn usage(input: i64, cached: i64, write: i64, output: i64) -> Value {
        json!({"promptTokens":input,"cacheReadTokens":cached,"cacheWriteTokens":write,
            "completionTokens":output,"totalTokens":input+cached+write+output})
    }

    fn insert(conn: &rusqlite::Connection, seq: i64, id: &str, usage: Value, created: Option<i64>) {
        let payload = json!({"content":"PRIVATE BODY", "extra":{"contextInfo":{"usage":usage}}});
        conn.execute(
            "INSERT OR REPLACE INTO ui_sdk_messages VALUES('c',?1,?2,'assistant',?3,?4,?5,1)",
            rusqlite::params![seq, id, payload.to_string(), created, TIME + seq],
        )
        .unwrap();
    }

    fn insert_named(
        conn: &rusqlite::Connection,
        seq: i64,
        id: &str,
        usage: Value,
        created: Option<i64>,
        display_name: Option<Value>,
    ) {
        insert_in_conversation(conn, "c", seq, id, usage, created, display_name);
    }

    fn insert_in_conversation(
        conn: &rusqlite::Connection,
        conversation: &str,
        seq: i64,
        id: &str,
        usage: Value,
        created: Option<i64>,
        display_name: Option<Value>,
    ) {
        let mut payload =
            json!({"content":"PRIVATE BODY", "extra":{"contextInfo":{"usage":usage}}});
        if let Some(name) = display_name {
            payload["modelDisplayName"] = name;
        }
        conn.execute(
            "INSERT OR REPLACE INTO ui_sdk_messages VALUES(?1,?2,?3,'assistant',?4,?5,?6,1)",
            rusqlite::params![
                conversation,
                seq,
                id,
                payload.to_string(),
                created,
                TIME + seq
            ],
        )
        .unwrap();
    }

    #[tokio::test]
    #[serial_test::serial]
    #[cfg(any(target_os = "macos", windows))]
    async fn explicit_homes_do_not_read_the_hosts_app_data_in_either_lane() {
        use crate::{
            parse_local_clients, parse_local_unified_messages_with_pricing, LocalParseOptions,
        };
        let config = tempfile::tempdir().unwrap();
        let mut env =
            crate::paths::test_env::EnvGuard::capture(&["TOKSCALE_CONFIG_DIR", "APPDATA"]);
        env.set("TOKSCALE_CONFIG_DIR", config.path().to_str().unwrap());
        // Poison the ambient Windows root: neither explicit scan may read it.
        env.set("APPDATA", config.path().to_str().unwrap());
        let (_, host) = database(config.path(), Edition::Domestic, "host", 91);
        insert(&host, 2, "id", usage(9999, 0, 0, 1), Some(TIME));
        for input in [10, 20] {
            let home = tempfile::tempdir().unwrap();
            let support = home.path().join(if cfg!(windows) {
                "AppData/Roaming"
            } else {
                "Library/Application Support"
            });
            let (_, conn) = database(&support, Edition::Domestic, "account", 91);
            insert(&conn, 2, "id", usage(input, 0, 0, 1), Some(TIME));
            let options = LocalParseOptions {
                home_dir: Some(home.path().to_string_lossy().into_owned()),
                use_env_roots: false,
                clients: Some(vec![CLIENT_ID.into()]),
                ..Default::default()
            };
            let local = parse_local_clients(options.clone()).unwrap();
            assert_eq!(local.messages.len(), 1);
            assert_eq!(local.messages[0].input, input);
            let unified = parse_local_unified_messages_with_pricing(options, None)
                .await
                .unwrap();
            assert_eq!(unified.len(), 1);
            assert_eq!(unified[0].tokens.input, input);
        }
    }

    #[test]
    fn token_sums_anchor_to_either_recorded_total_across_writer_eras() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), Edition::Domestic, "eras", 91);
        insert(&conn, 1, "era-b", usage(100, 20, 0, 30), Some(TIME));
        // Older writers kept usage.totalTokens at prompt + completion, with
        // the sibling totalUsageTokens carrying all four buckets.
        let older = json!({"promptTokens":177,"cacheReadTokens":98944,"cacheWriteTokens":0,
            "completionTokens":38,"totalTokens":215});
        let payload = json!({"content":"x","extra":{"contextInfo":{
            "usage":older,"totalUsageTokens":99159}}});
        conn.execute(
            "INSERT OR REPLACE INTO ui_sdk_messages VALUES('c',2,'era-a','assistant',?1,?2,?3,1)",
            rusqlite::params![payload.to_string(), TIME, TIME + 2],
        )
        .unwrap();
        let messages = read_db(&path, Edition::Domestic, "eras").unwrap();
        assert_eq!(messages.len(), 2);
        let older = &messages[0];
        assert_eq!(older.dedup_key.as_deref(), Some("catpaw:eras:c:era-a"));
        assert_eq!(
            (
                older.tokens.input,
                older.tokens.output,
                older.tokens.cache_read,
                older.tokens.cache_write
            ),
            (177, 38, 98944, 0)
        );
    }

    #[test]
    fn a_sum_matching_neither_recorded_total_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), Edition::Domestic, "mismatch", 91);
        let cache = dir.path().join("cache.json");
        insert(&conn, 1, "good", usage(10, 0, 0, 0), Some(TIME));
        let good = parse_support(dir.path(), &cache);
        assert_eq!(good[0].tokens.total(), 10);
        for (input, anchor) in [(177, json!(1.5)), (1, json!(true)), (0, json!(false))] {
            let mut bad = usage(input, 0, 0, 0);
            bad["totalTokens"] = json!(999);
            let payload = json!({"content":"PRIVATE BODY","extra":{"contextInfo":{
                "usage":bad,"totalUsageTokens":anchor}}});
            conn.execute(
                "INSERT OR REPLACE INTO ui_sdk_messages VALUES('c',1,'bad','assistant',?1,?2,?3,1)",
                rusqlite::params![payload.to_string(), TIME, TIME + 1],
            )
            .unwrap();
            assert!(
                read_db(&path, Edition::Domestic, "mismatch").is_err(),
                "anchor: {anchor}"
            );
            assert_eq!(parse_support(dir.path(), &cache), good);
        }
    }

    #[test]
    fn row_budget_rejects_an_over_limit_source_and_keeps_the_boundary_read() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), Edition::Domestic, "budget", 91);
        conn.execute_batch("BEGIN").unwrap();
        for seq in 0..MAX_ROWS as i64 {
            insert(
                &conn,
                seq,
                &format!("m{seq}"),
                usage(1, 0, 0, 1),
                Some(TIME),
            );
        }
        conn.execute_batch("COMMIT").unwrap();
        assert_eq!(
            read_db(&path, Edition::Domestic, "budget").unwrap().len(),
            MAX_ROWS
        );
        insert(
            &conn,
            MAX_ROWS as i64,
            "over-budget",
            usage(1, 0, 0, 1),
            Some(TIME),
        );
        assert_eq!(
            read_db(&path, Edition::Domestic, "budget"),
            Err("row budget exceeded".into())
        );
    }

    #[test]
    fn both_editions_and_accounts_keep_disjoint_cache_buckets_and_identities() {
        let dir = tempfile::tempdir().unwrap();
        let (_, cn) = database(dir.path(), Edition::Domestic, "alpha-1_2", 91);
        let (_, global) = database(dir.path(), Edition::Overseas, "beta", 10000001);
        let (_, other) = database(dir.path(), Edition::Domestic, "other", 91);
        insert(&cn, 2, "same-id", usage(1200, 500, 80, 340), Some(TIME));
        insert(&global, 2, "same-id", usage(1200, 500, 80, 340), None);
        insert(&other, 2, "same-id", usage(1, 0, 0, 1), Some(TIME));
        let (_, anon) = database(dir.path(), Edition::Domestic, "anon", 91);
        insert(&anon, 2, "same-id", usage(99, 0, 0, 1), Some(TIME));
        let cache = dir.path().join("cache.json");
        let messages = parse_support(dir.path(), &cache);
        assert_eq!(messages.len(), 3);
        assert_eq!(messages.iter().map(|m| m.tokens.total()).sum::<i64>(), 4242);
        let global = messages
            .iter()
            .find(|m| m.model_id == "gpt-5.6-terra")
            .unwrap();
        assert_eq!(
            (
                global.tokens.input,
                global.tokens.output,
                global.tokens.cache_read,
                global.tokens.cache_write
            ),
            (1200, 340, 500, 80)
        );
        assert_eq!(global.timestamp, TIME + 2);
        assert_eq!(global.tokens.reasoning, 0);
        assert_eq!(global.cost_source, CostSource::Unknown);
        assert_eq!(
            messages
                .iter()
                .map(|m| m.dedup_key.clone())
                .collect::<std::collections::BTreeSet<_>>()
                .len(),
            3
        );
        let stored = std::fs::read_to_string(&cache).unwrap();
        assert!(!stored.contains("PRIVATE"));
        let written = std::fs::metadata(&cache).unwrap().modified().unwrap();
        assert_eq!(parse_support(dir.path(), &cache), messages);
        assert_eq!(
            std::fs::metadata(cache).unwrap().modified().unwrap(),
            written
        );
    }

    #[test]
    fn the_seven_observed_rounds_keep_their_original_totals() {
        let dir = tempfile::tempdir().unwrap();
        let (_, cn) = database(dir.path(), Edition::Domestic, "sample-cn", 91);
        let (_, overseas) = database(dir.path(), Edition::Overseas, "sample-global", 10000001);
        // Numeric-only transcription of the 2026-10-06 rounds; no chat content.
        for (conn, rows, expected) in [
            (
                &cn,
                &[
                    (5513, 15232, 83),
                    (10942, 9408, 45),
                    (27470, 0, 20),
                    (18381, 9216, 41),
                ][..],
                96351,
            ),
            (
                &overseas,
                &[(11734, 10624, 110), (22269, 0, 91), (20388, 0, 13)][..],
                65229,
            ),
        ] {
            for (index, &(input, cached, output)) in rows.iter().enumerate() {
                insert(
                    conn,
                    index as i64,
                    &format!("round-{index}"),
                    usage(input, cached, 0, output),
                    Some(TIME),
                );
            }
            let total: i64 = conn.query_row("SELECT sum(json_extract(payload,'$.extra.contextInfo.usage.totalTokens')) FROM ui_sdk_messages",[],|row| row.get(0)).unwrap();
            assert_eq!(total, expected);
        }
        cn.execute(
            "INSERT INTO ui_sdk_messages VALUES('c',20,'metadata','assistant','{}',NULL,?1,1)",
            [TIME],
        )
        .unwrap();
        cn.execute(
            "INSERT INTO ui_sdk_messages VALUES('c',21,'user','user','{}',NULL,?1,1)",
            [TIME],
        )
        .unwrap();
        insert(&cn, 22, "null-usage", Value::Null, Some(TIME));
        let messages = parse_support(dir.path(), &dir.path().join("cache.json"));
        assert_eq!(messages.len(), 7);
        assert_eq!(
            messages.iter().map(|m| m.tokens.total()).sum::<i64>(),
            161580
        );
        assert_eq!(
            messages
                .iter()
                .filter(|m| m.model_id == "glm-5.3-flash")
                .map(|m| m.tokens.total())
                .sum::<i64>(),
            96351
        );
    }

    #[test]
    fn automatic_prices_refuse_routes_but_explicit_custom_prices_still_work() {
        use crate::pricing::{custom::CustomPricing, litellm::ModelPricing, PricingService};
        use std::collections::HashMap;
        let rates = ModelPricing {
            input_cost_per_token: Some(0.000001),
            output_cost_per_token: Some(0.000002),
            cache_read_input_token_cost: Some(0.0000001),
            cache_creation_input_token_cost: Some(0.000001),
            ..Default::default()
        };
        let catalog = HashMap::from([
            ("auto".to_string(), rates.clone()),
            ("gpt-5.6-terra".to_string(), rates.clone()),
        ]);
        let pricing = PricingService::new(catalog.clone(), HashMap::new());
        let usage = tokens(&usage(1200, 500, 80, 340), None).unwrap();
        assert_eq!(
            pricing.calculate_cost_with_provider("auto", Some("unpriced:catpaw"), &usage),
            0.0
        );
        assert!(
            pricing.calculate_cost_with_provider("gpt-5.6-terra", Some("openai"), &usage) > 0.0
        );
        let custom = CustomPricing::from_models(HashMap::from([("auto".to_string(), rates)]));
        let pricing = PricingService::new_with_custom(custom, catalog, HashMap::new());
        assert!(
            pricing.calculate_cost_with_provider("auto", Some("unpriced:catpaw"), &usage) > 0.0
        );
    }

    #[test]
    fn current_selection_wins_and_routes_unknowns_and_conflicts_are_unpriced() {
        assert_eq!(
            model(
                Edition::Domestic,
                &json!({"persistedModelMode":"auto", "persistedModelId":91,
                "persistedModelSelection":{"isAuto":false,"modelId":91}})
            ),
            ("glm-5.3-flash".into(), true)
        );
        for invalid in [
            json!({"modelId":91}),
            json!({"isAuto":false,"modelId":91,"lastSelectedModelId":"91"}),
            json!({"isAuto":false,"modelId":91,"lastSelectedModelId":null}),
            json!({"isAuto":false,"modelId":91,"lastSelectedModelId":9_007_199_254_740_992i64}),
        ] {
            assert_eq!(
                model(
                    Edition::Domestic,
                    &json!({
                        "persistedModelMode":"pro", "persistedModelSelection":invalid
                    })
                ),
                ("catpaw-moon-model-10002".into(), false)
            );
        }
        for (edition, id, name) in [
            (Edition::Domestic, 91, "glm-5.3-flash"),
            (Edition::Overseas, 10000006, "glm-5.3-flash"),
        ] {
            assert_eq!(
                model(
                    edition,
                    &json!({"initialModelMode":"auto","persistedModelId":id})
                ),
                (name.into(), true)
            );
            assert!(
                !model(
                    edition,
                    &json!({"persistedModelId":id,"persistedModelSelection":{"modelId":-1}})
                )
                .1
            );
        }
        for id in [0, 10000, 10001, 10002, 10003, 10000003, -1, 987654] {
            assert!(!model(Edition::Overseas, &json!({"persistedModelId":id})).1);
        }
        assert_eq!(
            model(
                Edition::Domestic,
                &json!({"persistedModelMode":"auto","persistedModelSelection":{"isAuto":true,"modelId":91}})
            ),
            ("auto".into(), false)
        );
        assert_eq!(
            model(Edition::Domestic, &json!({"initialSelectedModelId":91})),
            ("glm-5.3-flash".into(), true)
        );
        assert!(!model(Edition::Overseas, &json!({"persistedModelId":91})).1);
    }

    #[test]
    fn model_display_name_rejects_blank_and_overlong_values() {
        assert_eq!(model_display_name(None), None);
        assert_eq!(model_display_name(Some("")), None);
        assert_eq!(model_display_name(Some("   ")), None);
        assert_eq!(model_display_name(Some(&"x".repeat(257))), None);
        assert_eq!(
            model_display_name(Some("  LongCat-2.5  ")),
            Some("LongCat-2.5".to_string())
        );
    }

    #[test]
    fn per_reply_display_name_wins_over_session_selection_without_moving_totals() {
        let dir = tempfile::tempdir().unwrap();
        let (_, conn) = database(dir.path(), Edition::Domestic, "named", 91);
        insert_named(
            &conn,
            1,
            "a",
            usage(100, 20, 0, 30),
            Some(TIME),
            Some(json!("LongCat-2.5")),
        );
        insert_named(
            &conn,
            2,
            "b",
            usage(200, 0, 0, 50),
            Some(TIME + 1),
            Some(json!("Kimi-K3.2-Flash")),
        );
        insert_named(&conn, 3, "c", usage(10, 5, 0, 5), Some(TIME + 2), None);
        insert_named(
            &conn,
            4,
            "d",
            usage(10, 0, 0, 0),
            Some(TIME + 3),
            Some(json!("  MiniMax-M4  ")),
        );
        insert_named(
            &conn,
            5,
            "e",
            usage(5, 0, 0, 0),
            Some(TIME + 4),
            Some(json!("")),
        );
        insert_named(
            &conn,
            6,
            "f",
            usage(7, 0, 0, 0),
            Some(TIME + 5),
            Some(json!(123)),
        );
        let cache = dir.path().join("cache.json");
        let messages = parse_support(dir.path(), &cache);
        assert_eq!(messages.len(), 6);
        let by_total = |total: i64| {
            messages
                .iter()
                .find(|m| m.tokens.total() == total)
                .unwrap()
                .clone()
        };
        assert_eq!(by_total(150).model_id, "LongCat-2.5");
        assert_eq!(by_total(250).model_id, "Kimi-K3.2-Flash");
        assert_eq!(by_total(10).model_id, "MiniMax-M4");
        // Missing, empty, or non-string display names fall back to the session label.
        assert_eq!(by_total(20).model_id, "glm-5.3-flash");
        assert_eq!(by_total(5).model_id, "glm-5.3-flash");
        assert_eq!(by_total(7).model_id, "glm-5.3-flash");
        assert_eq!(by_total(150).provider_id, "unpriced:catpaw");
        // Cache roundtrip keeps per-reply model ids and totals.
        let cached = parse_support(dir.path(), &cache);
        assert_eq!(cached, messages);
        let stored = std::fs::read_to_string(&cache).unwrap();
        assert!(stored.contains("\"version\":9"));
        assert!(!stored.contains("PRIVATE"));
    }

    #[test]
    fn invalid_usage_rejects_the_whole_source() {
        let mut valid = usage(1, 2, 3, 4);
        for invalid in [
            json!(-1),
            json!(1.5),
            json!("2"),
            json!(null),
            json!(i64::MAX),
        ] {
            valid["promptTokens"] = invalid;
            assert!(tokens(&valid, None).is_err());
        }
        assert!(tokens(&json!({}), None).is_err());
        let mut bad = usage(1, 2, 3, 4);
        bad["totalTokens"] = json!(9);
        assert!(tokens(&bad, None).is_err());
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), Edition::Domestic, "account", 91);
        insert(&conn, 2, "good", usage(1, 0, 0, 1), Some(TIME));
        insert(&conn, 3, "bad", bad, Some(TIME));
        assert!(read_db(&path, Edition::Domestic, "test").is_err());
    }

    #[test]
    fn wal_updates_rewrites_deletes_and_failures_replace_or_retain_complete_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), Edition::Domestic, "account", 91);
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;")
            .unwrap();
        let cache = dir.path().join("cache.json");
        insert(&conn, 2, "id", usage(10, 0, 0, 5), Some(TIME));
        assert_eq!(parse_support(dir.path(), &cache)[0].tokens.total(), 15);
        insert(&conn, 7, "id", usage(20, 0, 0, 5), Some(TIME));
        insert(&conn, 9, "null-usage", Value::Null, Some(TIME));
        let fresh = parse_support(dir.path(), &cache);
        assert_eq!(fresh.len(), 1);
        assert_eq!(fresh[0].tokens.total(), 25);
        insert(&conn, 8, "bad", json!({"promptTokens":-1}), Some(TIME));
        assert_eq!(parse_support(dir.path(), &cache), fresh);
        conn.execute("DELETE FROM ui_sdk_messages WHERE message_id='bad'", [])
            .unwrap();
        conn.execute("DELETE FROM ui_sdk_messages WHERE message_id='id'", [])
            .unwrap();
        assert!(parse_support(dir.path(), &cache).is_empty());
        insert(&conn, 2, "id", usage(30, 0, 0, 5), Some(TIME));
        let good = parse_support(dir.path(), &cache);
        drop(conn);
        std::fs::write(&path, b"corrupt db with different size").unwrap();
        assert_eq!(parse_support(dir.path(), &cache), good);
        std::fs::remove_file(path).unwrap();
        assert!(parse_support(dir.path(), &cache).is_empty());
    }

    #[test]
    fn missing_roots_and_discovery_failures_keep_home_scoped_snapshots() {
        let dir = tempfile::tempdir().unwrap();
        let first = dir.path().join("home-a");
        let second = dir.path().join("home-b");
        let cache = dir.path().join("shared-cache.json");
        assert!(parse_support(&first, &cache).is_empty());
        let (_, conn) = database(&first, Edition::Domestic, "account", 91);
        insert(&conn, 2, "id", usage(1, 0, 0, 1), Some(TIME));
        let good = parse_support(&first, &cache);
        assert_eq!(good.len(), 1);
        drop(conn);
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(
            second.join(Edition::Domestic.directory()),
            b"not a directory",
        )
        .unwrap();
        assert!(parse_support(&second, &cache).is_empty());
        // Scanning a failed B must not discard A's last successful read.
        let root = first.join(Edition::Domestic.directory());
        std::fs::rename(&root, first.join("unavailable")).unwrap();
        std::fs::write(&root, b"not a directory").unwrap();
        assert_eq!(parse_support(&first, &cache), good);
    }

    #[test]
    fn a_scan_waits_for_the_cache_lock_before_loading_its_last_good_snapshot() {
        use std::fs::OpenOptions;
        use std::sync::mpsc;
        use std::thread;

        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache.json");
        let (path, conn) = database(dir.path(), Edition::Domestic, "account", 91);
        insert(&conn, 2, "id", usage(20, 0, 0, 0), Some(TIME));
        parse_support(dir.path(), &cache);
        drop(conn);
        std::fs::write(path, b"corrupt after the previous complete read").unwrap();
        let guard = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(cache.with_extension("lock"))
            .unwrap();
        fs2::FileExt::lock_exclusive(&guard).unwrap();
        let (started_tx, started_rx) = mpsc::channel();
        let (result_tx, result_rx) = mpsc::channel();
        let support = dir.path().to_owned();
        let scan_cache = cache.clone();
        let scan = thread::spawn(move || {
            started_tx.send(()).unwrap();
            result_tx
                .send(parse_support(&support, &scan_cache))
                .unwrap();
        });
        started_rx.recv().unwrap();
        assert!(matches!(
            result_rx.recv_timeout(Duration::from_secs(1)),
            Err(mpsc::RecvTimeoutError::Timeout)
        ));
        // Simulate another scanner publishing its newer complete read while it
        // owns the same stable sidecar. The waiting scan must load this version.
        let mut latest: Cache = serde_json::from_slice(&std::fs::read(&cache).unwrap()).unwrap();
        for source in latest.sources.values_mut() {
            for message in &mut source.messages {
                message.tokens.input = 80;
                message.refresh_derived_fields();
            }
        }
        std::fs::write(&cache, serde_json::to_vec(&latest).unwrap()).unwrap();
        drop(guard);
        let messages = result_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        scan.join().unwrap();
        assert_eq!(messages[0].tokens.total(), 80);
    }

    #[test]
    fn unavailable_cache_lock_still_reads_sources_without_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let cache = dir.path().join("cache.json");
        let (_, conn) = database(dir.path(), Edition::Domestic, "account", 91);
        insert(&conn, 2, "id", usage(20, 0, 0, 0), Some(TIME));
        parse_support(dir.path(), &cache);
        let saved = std::fs::read(&cache).unwrap();
        let lock = cache.with_extension("lock");
        if lock.exists() {
            std::fs::remove_file(&lock).unwrap();
        }
        std::fs::create_dir(&lock).unwrap();
        insert(&conn, 2, "id", usage(80, 0, 0, 0), Some(TIME));
        assert_eq!(parse_support(dir.path(), &cache)[0].tokens.total(), 80);
        assert_eq!(std::fs::read(cache).unwrap(), saved);
    }

    #[test]
    fn session_titles_subagent_links_and_workspaces_ride_along_without_moving_usage() {
        let dir = tempfile::tempdir().unwrap();
        let home = tempfile::tempdir().unwrap();
        let (_, conn) = database(dir.path(), Edition::Domestic, "metadata", 91);
        conn.execute(
            "UPDATE sessions SET extra=?1 WHERE id='s'",
            [json!({
                "conversationId": "c",
                "initialModelMode": "auto",
                "persistedModelId": 91,
                "persistedModelSelection": {"isAuto": false, "modelId": 91},
                "title": "Parent title",
                "subSessions": [{
                    "conversationId": "child",
                    "parentSessionId": "c",
                    "title": "Child title",
                    "subagentType": "Explore"
                }]
            })
            .to_string()],
        )
        .unwrap();
        insert_named(
            &conn,
            1,
            "parent-reply",
            usage(100, 0, 0, 10),
            Some(TIME),
            Some(json!("LongCat-2.5")),
        );
        insert_in_conversation(
            &conn,
            "child",
            1,
            "child-reply",
            usage(40, 0, 0, 5),
            Some(TIME + 1),
            Some(json!("Kimi-K3.2-Flash")),
        );
        let workspace = dir.path().join("workspace").join("demo");
        let project_dir = home.path().join(".catpaw").join("projects").join("encoded");
        std::fs::create_dir_all(&project_dir).unwrap();
        std::fs::write(
            project_dir.join("c.jsonl"),
            format!(
                "{}\n",
                json!({"cwd": workspace.to_string_lossy(), "type": "user"})
            ),
        )
        .unwrap();
        let cache = dir.path().join("cache.json");
        let messages = parse_support_with_home(dir.path(), &cache, Some(home.path()));
        assert_eq!(messages.len(), 2);
        let parent = messages
            .iter()
            .find(|m| {
                m.dedup_key
                    .as_deref()
                    .is_some_and(|key| key.ends_with(":c:parent-reply"))
            })
            .unwrap();
        let child = messages
            .iter()
            .find(|m| {
                m.dedup_key
                    .as_deref()
                    .is_some_and(|key| key.ends_with(":child:child-reply"))
            })
            .unwrap();
        let key =
            crate::sessions::normalize_workspace_key(workspace.to_string_lossy().as_ref()).unwrap();
        assert_eq!(parent.session_title.as_deref(), Some("Parent title"));
        assert_eq!(parent.parent_session_id, None);
        assert_eq!(parent.workspace_key.as_deref(), Some(key.as_str()));
        assert_eq!(parent.workspace_label.as_deref(), Some("demo"));
        assert_eq!(child.session_title.as_deref(), Some("Child title"));
        // The subagent points at the parent's session id, not its own.
        assert_eq!(
            child.parent_session_id.as_deref(),
            Some(parent.session_id.as_str())
        );
        // A subagent has no project transcript of its own; it inherits the parent's.
        assert_eq!(child.workspace_key.as_deref(), Some(key.as_str()));
        assert_eq!(parent.tokens.total(), 110);
        assert_eq!(child.tokens.total(), 45);
        // Cache roundtrip keeps the new metadata.
        assert_eq!(
            parse_support_with_home(dir.path(), &cache, Some(home.path())),
            messages
        );
        // Without a home there is no project transcript to read; titles and links stay.
        let bare = parse_support(dir.path(), &dir.path().join("bare-cache.json"));
        assert!(bare.iter().all(|m| m.workspace_key.is_none()));
        assert!(bare.iter().all(|m| m.session_title.is_some()));
    }

    #[test]
    fn reply_duration_is_recorded_only_for_plausible_spans() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), Edition::Domestic, "duration", 91);
        let insert_span = |seq: i64, id: &str, created: Option<i64>, updated: i64| {
            let payload = json!({
                "content": "PRIVATE BODY",
                "extra": {"contextInfo": {"usage": usage(10, 0, 0, 5)}}
            });
            conn.execute(
                "INSERT OR REPLACE INTO ui_sdk_messages VALUES('c',?1,?2,'assistant',?3,?4,?5,1)",
                rusqlite::params![seq, id, payload.to_string(), created, updated],
            )
            .unwrap();
        };
        insert_span(1, "normal", Some(TIME), TIME + 2_500);
        insert_span(2, "zero", Some(TIME), TIME);
        insert_span(3, "negative", Some(TIME + 1_000), TIME);
        insert_span(4, "missing-start", None, TIME + 3_000);
        insert_span(5, "too-long", Some(TIME), TIME + MAX_DURATION_MS + 1);
        insert_span(6, "at-limit", Some(TIME), TIME + MAX_DURATION_MS);
        let messages = read_db(&path, Edition::Domestic, "duration").unwrap();
        let duration = |id: &str| {
            messages
                .iter()
                .find(|message| {
                    message
                        .dedup_key
                        .as_deref()
                        .is_some_and(|key| key.ends_with(&format!(":{id}")))
                })
                .unwrap()
                .duration_ms
        };
        assert_eq!(duration("normal"), Some(2_500));
        assert_eq!(duration("zero"), None);
        assert_eq!(duration("negative"), None);
        assert_eq!(duration("missing-start"), None);
        assert_eq!(duration("too-long"), None);
        assert_eq!(duration("at-limit"), Some(MAX_DURATION_MS));
        assert!(messages.iter().all(|message| message.tokens.total() == 15));
    }

    #[test]
    fn conversation_index_fallback_supplies_parent_title_and_project_workspace() {
        let dir = tempfile::tempdir().unwrap();
        let (path, conn) = database(dir.path(), Edition::Domestic, "fallback", 91);
        conn.execute_batch(
            "CREATE TABLE conversations (conversation_id TEXT, project_id TEXT,
               parent_conversation_id TEXT);
             INSERT INTO conversations VALUES ('c','project-1',NULL),
               ('child','project-1','c'),
               ('sibling','project-1',NULL);",
        )
        .unwrap();
        conn.execute(
            "UPDATE sessions SET extra=?1 WHERE id='s'",
            [json!({
                "conversationId": "c",
                "initialModelMode": "auto",
                "persistedModelId": 91,
                "persistedModelSelection": {"isAuto": false, "modelId": 91},
                "title": "Parent title",
                "subSessions": [{
                    "conversationId": "child",
                    "description": "Child description only"
                }]
            })
            .to_string()],
        )
        .unwrap();
        insert_named(
            &conn,
            1,
            "parent-reply",
            usage(100, 0, 0, 10),
            Some(TIME),
            Some(json!("LongCat-2.5")),
        );
        insert_in_conversation(
            &conn,
            "child",
            1,
            "child-reply",
            usage(40, 0, 0, 5),
            Some(TIME + 1),
            Some(json!("Kimi-K3.2-Flash")),
        );
        insert_in_conversation(
            &conn,
            "sibling",
            1,
            "sibling-reply",
            usage(20, 0, 0, 2),
            Some(TIME + 2),
            Some(json!("Kimi-K3.2-Flash")),
        );
        let workspace = dir.path().join("workspace").join("demo");
        let key =
            crate::sessions::normalize_workspace_key(workspace.to_string_lossy().as_ref()).unwrap();
        let workspaces = HashMap::from([("c".to_string(), key.clone())]);
        let messages =
            read_db_with_workspaces(&path, Edition::Domestic, "fallback", &workspaces).unwrap();
        let find = |suffix: &str| {
            messages
                .iter()
                .find(|message| {
                    message
                        .dedup_key
                        .as_deref()
                        .is_some_and(|key| key.ends_with(suffix))
                })
                .unwrap()
        };
        let parent = find(":c:parent-reply");
        let child = find(":child:child-reply");
        let sibling = find(":sibling:sibling-reply");
        // `subSessions` omitted the parent link and title; the index supplies both.
        assert_eq!(
            child.session_title.as_deref(),
            Some("Child description only")
        );
        assert_eq!(
            child.parent_session_id.as_deref(),
            Some(parent.session_id.as_str())
        );
        assert_eq!(child.workspace_key.as_deref(), Some(key.as_str()));
        // A sibling in the same project inherits the workspace without a link.
        assert_eq!(sibling.parent_session_id, None);
        assert_eq!(sibling.workspace_key.as_deref(), Some(key.as_str()));
    }
}
