//! Magpie local gateway usage (`usage.jsonl`).
//!
//! Reads the append-only JSONL ledger written by Magpie (`yetone/magpie`) from:
//!
//! 1. `TOKEN_MONITOR_MAGPIE_USAGE_PATH` (only when `use_env_roots` is true),
//! 2. `$XDG_CONFIG_HOME/magpie/usage.jsonl` (only when `use_env_roots` is true
//!    and `XDG_CONFIG_HOME` is absolute),
//! 3. `<home>/.config/magpie/usage.jsonl`.
//!
//! Explicit `--home` scans (such as WSL) pass `use_env_roots = false`, so host
//! environment overrides never leak into isolated scans.
//!
//! ## Deduplication and overlap boundaries
//!
//! Magpie sits in front of coding agents that Token Monitor may already scan
//! natively, and can also ingest external usage or sync usage across hosts. To
//! avoid double-counting while keeping targeted `--client magpie` scans
//! self-contained and deterministic:
//!
//! - Non-gateway rows (`source != ""`, such as `"reported"` Cursor imports,
//!   `"probe"` health checks, or `"search"` tool rows) are skipped.
//! - Locally rejected attempts (`rejected: true`), failed failover attempts
//!   (`handed_on: true`), non-2xx responses, cross-host synced rows
//!   (`computer != ""`), and rows forwarded from another Magpie instance
//!   (`via != ""`) are skipped.
//! - Rows belonging to native coding-client sessions (`native_session != ""`,
//!   or `session != ""` for known native-session agents) are skipped so
//!   enabling `magpie` alongside native clients (`claude`, `codex`, `pi`,
//!   `opencode`, etc.) does not double-count those transcripts.
//! - Stateless / headless calls (`pi --no-session`, `dsh --profile headless`,
//!   custom scripts, background services) and custom callers with
//!   `X-Magpie-Session` (without `native_session`) are counted with the actual
//!   routed upstream `provider` and `served`/`model` identity.
//!
//! ## Token accounting
//!
//! Magpie records `in` (uncached input), `out` (output **inclusive** of
//! `reasoning`), `cache_read`, `cache_write`, optional `cache_write_1h`
//! (subset of `cache_write`), and optional `reasoning` (subset of `out`).
//! Because `TokenBreakdown::total()` sums `input + output + cache_read +
//! cache_write + reasoning`, `reasoning` is split out of `out` so
//! `tokens.output + tokens.reasoning == row.out` and totals never double-count
//! reasoning tokens.

use super::{js, Scope};
use crate::sessions::{BillingIdentity, BillingIdentityOrigin, SharedStr, UnifiedMessage};
use crate::TokenBreakdown;
use chrono::{DateTime, TimeZone, Utc};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, BufRead, BufReader};
use std::path::{Path, PathBuf};
use tracing::warn;

pub const CLIENT_ID: &str = "magpie";
const DEFAULT_PROVIDER_ID: &str = "magpie";
const UNPRICED_PROVIDER_ID: &str = "unpriced:magpie";
const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_ROWS: usize = 500_000;
const CACHE_VERSION: u32 = 1;

/// Agents whose native sessions Token Monitor already tracks from their own
/// local transcript stores. Used only as a fallback when `session` is present
/// on older Magpie rows written before `native_session` existed.
const NATIVE_SESSION_AGENTS: &[&str] = &[
    "amp",
    "antigravity",
    "claude",
    "claude-code",
    "claude-desktop",
    "cline",
    "codebuddy",
    "codex",
    "cursor",
    "droid",
    "dsh",
    "gemini",
    "goose",
    "grok",
    "kimi",
    "kiro",
    "omp",
    "opencode",
    "pi",
    "qoder",
    "qoder-cn",
    "qodercn",
    "workbuddy",
    "zed",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Fingerprint {
    len: u64,
    modified_ns: u128,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct CachedSource {
    fingerprint: Fingerprint,
    messages: Vec<UnifiedMessage>,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
struct Cache {
    version: u32,
    sources: BTreeMap<String, CachedSource>,
}

#[derive(Deserialize)]
struct LedgerRow {
    route_id: Option<i64>,
    t: Option<String>,
    agent: Option<String>,
    provider: Option<String>,
    model: Option<String>,
    served: Option<String>,
    #[serde(rename = "in")]
    input: Option<i64>,
    out: Option<i64>,
    cache_read: Option<i64>,
    cache_write: Option<i64>,
    cache_write_1h: Option<i64>,
    reasoning: Option<i64>,
    tier_served: Option<String>,
    ms: Option<i64>,
    status: Option<i32>,
    response_id: Option<String>,
    session: Option<String>,
    native_session: Option<String>,
    source: Option<String>,
    computer: Option<String>,
    via: Option<String>,
    rejected: Option<bool>,
    handed_on: Option<bool>,
}

pub fn parse(scope: &Scope) -> Vec<UnifiedMessage> {
    let ledger = ledger_path(Path::new(scope.home_dir), scope.use_env_roots);
    let cache_path = crate::paths::get_cache_dir()
        .join("token-monitor")
        .join(format!("magpie-{}.json", js::path_namespace(&ledger)));
    parse_with(&ledger, &cache_path)
}

fn env_path(name: &str) -> Option<PathBuf> {
    let value = std::env::var(name).ok()?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    std::path::absolute(trimmed).ok()
}

pub(crate) fn ledger_path(home: &Path, use_env_roots: bool) -> PathBuf {
    if use_env_roots {
        if let Some(explicit) = env_path("TOKEN_MONITOR_MAGPIE_USAGE_PATH") {
            return explicit;
        }
        if let Some(xdg) = std::env::var_os("XDG_CONFIG_HOME").map(PathBuf::from) {
            if xdg.is_absolute() {
                return xdg.join("magpie").join("usage.jsonl");
            }
        }
    }
    home.join(".config").join("magpie").join("usage.jsonl")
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

fn file_fingerprint(path: &Path) -> io::Result<Fingerprint> {
    let meta = std::fs::metadata(path)?;
    if !meta.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Magpie usage path is not a regular file",
        ));
    }
    if meta.len() > MAX_FILE_BYTES {
        return Err(io::Error::other("Magpie usage ledger size budget exceeded"));
    }
    let modified_ns = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(io::Error::other)?
        .as_nanos();
    Ok(Fingerprint {
        len: meta.len(),
        modified_ns,
    })
}

fn parse_with(ledger: &Path, cache_path: &Path) -> Vec<UnifiedMessage> {
    let cache_lock = match lock_cache(cache_path) {
        Ok(file) => Some(file),
        Err(error) => {
            warn!(%error, "Magpie cache lock unavailable; reading without cache writes");
            None
        }
    };
    let loaded = std::fs::read(cache_path)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Cache>(&bytes).ok())
        .filter(|cache| cache.version == CACHE_VERSION)
        .unwrap_or_default();
    let mut next = loaded.clone();
    next.version = CACHE_VERSION;

    let key = js::path_namespace(ledger);
    match file_fingerprint(ledger) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            next.sources.remove(&key);
        }
        Err(error) => {
            warn!(path = %ledger.display(), %error, "Magpie metadata read failed; retaining last complete read");
        }
        Ok(current) => {
            let unchanged = next
                .sources
                .get(&key)
                .is_some_and(|cached| cached.fingerprint == current);
            if !unchanged {
                match read_ledger(ledger, &key) {
                    Ok(messages) => {
                        next.sources.insert(
                            key.clone(),
                            CachedSource {
                                fingerprint: current,
                                messages,
                            },
                        );
                    }
                    Err(error) => {
                        warn!(path = %ledger.display(), %error, "Magpie ledger read failed; retaining last complete read");
                    }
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
        .remove(&key)
        .map(|source| source.messages)
        .unwrap_or_default()
}

fn read_bounded_line(reader: &mut BufReader<File>, buf: &mut Vec<u8>) -> io::Result<LineRead> {
    buf.clear();
    let mut oversized = false;
    loop {
        let available = reader.fill_buf()?;
        if available.is_empty() {
            return Ok(if oversized {
                LineRead::Oversized
            } else if buf.is_empty() {
                LineRead::Eof
            } else {
                LineRead::Line
            });
        }
        if let Some(newline) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..newline];
            if !oversized && buf.len().saturating_add(chunk.len()) <= MAX_LINE_BYTES {
                buf.extend_from_slice(chunk);
            } else {
                oversized = true;
            }
            reader.consume(newline + 1);
            return Ok(if oversized {
                LineRead::Oversized
            } else {
                LineRead::Line
            });
        }
        let len = available.len();
        if !oversized && buf.len().saturating_add(len) <= MAX_LINE_BYTES {
            buf.extend_from_slice(available);
        } else {
            oversized = true;
        }
        reader.consume(len);
    }
}

enum LineRead {
    Eof,
    Line,
    Oversized,
}

fn is_non_empty(value: Option<&str>) -> bool {
    value.is_some_and(|s| !s.trim().is_empty())
}

fn is_native_tracked_agent(agent: Option<&str>) -> bool {
    let Some(agent) = agent.map(str::trim).filter(|s| !s.is_empty()) else {
        return false;
    };
    let lower = agent.to_ascii_lowercase();
    NATIVE_SESSION_AGENTS.contains(&lower.as_str())
}

fn is_routing_model(model: &str) -> bool {
    let lower = model.trim().to_ascii_lowercase();
    lower.is_empty()
        || lower == "auto"
        || lower == "agent_review"
        || lower.starts_with("group/")
        || lower.contains("/group/")
        || lower.ends_with("/auto")
        || crate::pricing::lookup::is_routing_label(model)
}

fn resolve_model(row: &LedgerRow) -> Option<(String, bool)> {
    let served = row
        .served
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let model = row
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    if let Some(served) = served {
        if !is_routing_model(served) {
            return Some((served.to_string(), false));
        }
    }
    if let Some(model) = model {
        let routing = is_routing_model(model);
        return Some((model.to_string(), routing));
    }
    served.map(|s| (s.to_string(), true))
}

fn sanitize_slug(raw: &str) -> String {
    let mut slug = String::with_capacity(raw.len().min(48));
    for ch in raw.trim().chars().take(48) {
        if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' || ch == '.' {
            slug.push(ch.to_ascii_lowercase());
        } else {
            slug.push('_');
        }
    }
    let trimmed = slug.trim_matches('_');
    if trimmed.is_empty() {
        "gateway".to_string()
    } else {
        trimmed.to_string()
    }
}

fn safe_non_negative(value: Option<i64>) -> Option<i64> {
    let n = value.unwrap_or(0);
    (n >= 0 && n <= js::MAX_SAFE_INTEGER as i64).then_some(n)
}

fn parse_row(row: LedgerRow, ns: &str, line_index: usize) -> Option<UnifiedMessage> {
    if is_non_empty(row.source.as_deref())
        || row.rejected == Some(true)
        || row.handed_on == Some(true)
        || is_non_empty(row.computer.as_deref())
        || is_non_empty(row.via.as_deref())
    {
        return None;
    }

    if let Some(status) = row.status {
        if !(200..300).contains(&status) {
            return None;
        }
    }

    // Avoid double-counting requests that belong to a native client session.
    if is_non_empty(row.native_session.as_deref())
        || (is_non_empty(row.session.as_deref()) && is_native_tracked_agent(row.agent.as_deref()))
    {
        return None;
    }

    let timestamp = row
        .t
        .as_deref()
        .map(str::trim)
        .and_then(|ts| DateTime::parse_from_rfc3339(ts).ok())
        .map(|dt| dt.timestamp_millis())
        .filter(|&ms| ms > 0)?;

    let input = safe_non_negative(row.input)?;
    let out_inclusive = safe_non_negative(row.out)?;
    let cache_read = safe_non_negative(row.cache_read)?;
    let cache_write = safe_non_negative(row.cache_write)?;
    let reasoning = safe_non_negative(row.reasoning)?;
    if reasoning > out_inclusive {
        return None;
    }
    let output = out_inclusive - reasoning;
    let cache_write_1h = safe_non_negative(row.cache_write_1h)?.min(cache_write);

    let tokens = TokenBreakdown {
        input,
        output,
        cache_read,
        cache_write,
        cache_write_1h,
        reasoning,
    };
    if tokens.total() <= 0 {
        return None;
    }

    let (model_id, is_routing) = resolve_model(&row)?;
    let raw_provider = row
        .provider
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let provider_id = if is_routing {
        UNPRICED_PROVIDER_ID
    } else {
        raw_provider.unwrap_or(DEFAULT_PROVIDER_ID)
    };

    let utc_date = Utc
        .timestamp_millis_opt(timestamp)
        .single()
        .map(|dt| dt.format("%Y-%m-%d").to_string())
        .unwrap_or_else(|| "1970-01-01".to_string());

    let agent_clean = row
        .agent
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty());

    let session_id = match row
        .session
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(custom_session) => format!("magpie:{ns}:{custom_session}"),
        None => {
            let slug = sanitize_slug(agent_clean.unwrap_or("gateway"));
            format!("magpie:{ns}:{slug}:{utc_date}")
        }
    };

    let dedup_id = if let Some(route_id) = row.route_id.filter(|&id| id > 0) {
        format!("r{route_id}:{line_index}")
    } else if let Some(resp) = row
        .response_id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        format!("id:{resp}:{line_index}")
    } else {
        format!("l{line_index}")
    };

    let mut message = UnifiedMessage::new_with_agent(
        CLIENT_ID,
        model_id,
        provider_id,
        session_id,
        timestamp,
        tokens,
        0.0,
        agent_clean,
    );
    message.dedup_key = Some(format!("magpie:{ns}:{dedup_id}"));
    message.duration_ms = row.ms.filter(|&ms| ms > 0);
    message.service_tier = row
        .tier_served
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(SharedStr::from);
    if !is_routing {
        message.billing_identity =
            BillingIdentity::from_explicit(raw_provider, BillingIdentityOrigin::ExplicitRecord);
    }
    Some(message)
}

fn read_ledger(path: &Path, ns: &str) -> io::Result<Vec<UnifiedMessage>> {
    let file = File::open(path)?;
    let mut reader = BufReader::new(file);
    let mut line = Vec::new();
    let mut messages = Vec::new();
    let mut line_index = 0usize;
    loop {
        match read_bounded_line(&mut reader, &mut line)? {
            LineRead::Eof => break,
            LineRead::Oversized => {
                line_index += 1;
                continue;
            }
            LineRead::Line => {}
        }
        line_index += 1;
        if line_index > MAX_ROWS {
            return Err(io::Error::other("Magpie usage ledger row budget exceeded"));
        }
        if line.iter().all(|b| b.is_ascii_whitespace()) {
            continue;
        }
        let Ok(row) = serde_json::from_slice::<LedgerRow>(&line) else {
            continue;
        };
        if let Some(message) = parse_row(row, ns, line_index) {
            messages.push(message);
        }
    }
    Ok(messages)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn write_ledger(dir: &Path, lines: &[&str]) -> PathBuf {
        let ledger = dir.join(".config").join("magpie").join("usage.jsonl");
        std::fs::create_dir_all(ledger.parent().unwrap()).unwrap();
        std::fs::write(&ledger, lines.join("\n") + "\n").unwrap();
        ledger
    }

    #[test]
    fn parses_stateless_and_custom_session_rows_and_splits_inclusive_reasoning() {
        let temp = TempDir::new().unwrap();
        let ledger = write_ledger(
            temp.path(),
            &[
                // Headless pi --no-session routed through group/free-chore-pr -> qwenwork/deepseek-flash
                r#"{"route_id":101,"t":"2026-12-10T06:56:41.613449+08:00","agent":"pi","provider":"qwenwork","model":"deepseek-flash","req":"group/free-chore-pr","served":"deepseek-flash","in":570,"out":481,"cache_read":193792,"cache_write":0,"reasoning":381,"ms":5080,"status":200,"response_id":"chatcmpl-1"}"#,
                // Direct script caller with cache_write_1h
                r#"{"route_id":102,"t":"2026-12-10T11:30:05.830+08:00","agent":"nas-chore-services","provider":"qwenwork","model":"qwen4-max","req":"group/free-chore-max","served":"qwen4-max","in":427,"out":633,"cache_read":0,"cache_write":100,"cache_write_1h":40,"reasoning":568,"ms":8698,"status":200,"session":"custom-job-1"}"#,
            ],
        );
        let cache = temp.path().join("cache.json");
        let messages = parse_with(&ledger, &cache);
        assert_eq!(messages.len(), 2);

        let first = &messages[0];
        assert_eq!(first.client.as_str(), "magpie");
        assert_eq!(first.provider_id.as_str(), "qwenwork");
        assert_eq!(first.model_id.as_str(), "deepseek-flash");
        assert_eq!(first.tokens.input, 570);
        // out=481 includes reasoning=381 -> output=100, reasoning=381, total=570+100+193792+0+381=194843
        assert_eq!(first.tokens.output, 100);
        assert_eq!(first.tokens.reasoning, 381);
        assert_eq!(first.tokens.cache_read, 193792);
        assert_eq!(first.tokens.total(), 570 + 481 + 193792);
        assert_eq!(first.duration_ms, Some(5080));
        assert!(first.session_id.ends_with(":pi:2026-12-09"));

        let second = &messages[1];
        assert_eq!(second.model_id.as_str(), "qwen4-max");
        assert_eq!(second.tokens.output, 65);
        assert_eq!(second.tokens.reasoning, 568);
        assert_eq!(second.tokens.cache_write, 100);
        assert_eq!(second.tokens.cache_write_1h, 40);
        assert_eq!(second.tokens.total(), 427 + 633 + 100);
        assert!(second.session_id.ends_with(":custom-job-1"));
    }

    #[test]
    fn skips_reported_probes_native_sessions_remote_and_failed_rows() {
        let temp = TempDir::new().unwrap();
        let ledger = write_ledger(
            temp.path(),
            &[
                // Cursor imported row (source=reported) -> skip
                r#"{"t":"2026-12-10T01:00:00Z","agent":"cursor","source":"reported","provider":"cursor","model":"claude-opus-5-5","in":1000,"out":200,"cache_read":0,"cache_write":0,"session":"s1","status":200}"#,
                // Interactive Claude with native_session -> skip
                r#"{"t":"2026-12-10T01:01:00Z","agent":"claude","provider":"copilot","model":"claude-opus-5-5","in":1000,"out":200,"cache_read":0,"cache_write":0,"session":"s2","native_session":"s2","status":200}"#,
                // Interactive Pi with native_session -> skip
                r#"{"t":"2026-12-10T01:02:00Z","agent":"pi","provider":"qwenwork","model":"deepseek-flash","in":1000,"out":200,"cache_read":0,"cache_write":0,"session":"s3","native_session":"s3","status":200}"#,
                // Legacy Claude row with session but no native_session -> skip
                r#"{"t":"2026-12-10T01:03:00Z","agent":"claude","provider":"anthropic","model":"claude-sonnet-5-5","in":1000,"out":200,"cache_read":0,"cache_write":0,"session":"s4","status":200}"#,
                // Synced from another computer -> skip
                r#"{"t":"2026-12-10T01:04:00Z","agent":"Python-urllib","provider":"qwenwork","model":"qwen4-max","in":100,"out":20,"cache_read":0,"cache_write":0,"computer":"mac-pro","status":200}"#,
                // Forwarded from another Magpie instance -> skip
                r#"{"t":"2026-12-10T01:05:00Z","agent":"Python-urllib","provider":"qwenwork","model":"qwen4-max","in":100,"out":20,"cache_read":0,"cache_write":0,"via":"mac-air","status":200}"#,
                // Probe / rejected / handed_on / non-2xx / zero-token -> skip
                r#"{"t":"2026-12-10T01:06:00Z","agent":"magpie","source":"probe","provider":"qwenwork","model":"qwen4-max","in":10,"out":5,"cache_read":0,"cache_write":0,"status":200}"#,
                r#"{"t":"2026-12-10T01:07:00Z","agent":"Python-urllib","provider":"qwenwork","model":"qwen4-max","in":10,"out":5,"cache_read":0,"cache_write":0,"rejected":true,"status":200}"#,
                r#"{"t":"2026-12-10T01:08:00Z","agent":"Python-urllib","provider":"qwenwork","model":"qwen4-max","in":10,"out":5,"cache_read":0,"cache_write":0,"handed_on":true,"status":200}"#,
                r#"{"t":"2026-12-10T01:09:00Z","agent":"Python-urllib","provider":"qwenwork","model":"qwen4-max","in":10,"out":5,"cache_read":0,"cache_write":0,"status":429}"#,
                r#"{"t":"2026-12-10T01:10:00Z","agent":"Python-urllib","provider":"qwenwork","model":"qwen4-max","in":0,"out":0,"cache_read":0,"cache_write":0,"status":200}"#,
                // Reasoning > out (inconsistent row) -> skip
                r#"{"t":"2026-12-10T01:11:00Z","agent":"Python-urllib","provider":"qwenwork","model":"qwen4-max","in":10,"out":5,"reasoning":20,"cache_read":0,"cache_write":0,"status":200}"#,
                // Valid stateless row -> keep!
                r#"{"route_id":200,"t":"2026-12-10T01:12:00Z","agent":"Python-urllib","provider":"qoder","model":"qmodel_latest","in":200,"out":51,"cache_read":0,"cache_write":0,"status":200}"#,
            ],
        );
        let cache = temp.path().join("cache.json");
        let messages = parse_with(&ledger, &cache);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id.as_str(), "qoder");
        assert_eq!(messages[0].model_id.as_str(), "qmodel_latest");
        assert_eq!(messages[0].tokens.total(), 251);
    }

    #[test]
    fn reuses_cache_and_clears_when_ledger_removed() {
        let temp = TempDir::new().unwrap();
        let ledger = write_ledger(
            temp.path(),
            &[
                r#"{"route_id":301,"t":"2026-12-10T02:00:00Z","agent":"pi","provider":"qwenwork","model":"deepseek-flash","in":100,"out":50,"cache_read":0,"cache_write":0,"status":200}"#,
            ],
        );
        let cache = temp.path().join("cache.json");
        assert_eq!(parse_with(&ledger, &cache).len(), 1);
        assert!(cache.is_file());
        // Second read hits cache
        assert_eq!(parse_with(&ledger, &cache).len(), 1);
        // Removing ledger clears cached rows
        std::fs::remove_file(&ledger).unwrap();
        assert!(parse_with(&ledger, &cache).is_empty());
    }

    #[test]
    fn routing_models_use_unpriced_provider() {
        let temp = TempDir::new().unwrap();
        let ledger = write_ledger(
            temp.path(),
            &[
                r#"{"route_id":401,"t":"2026-12-10T02:00:00Z","agent":"pi","provider":"qwenwork","model":"auto","in":100,"out":50,"cache_read":0,"cache_write":0,"status":200}"#,
            ],
        );
        let cache = temp.path().join("cache.json");
        let messages = parse_with(&ledger, &cache);
        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].provider_id.as_str(), UNPRICED_PROVIDER_ID);
    }

    #[test]
    fn explicit_home_ignores_env_overrides() {
        let home = Path::new("/tmp/wsl-home");
        assert_eq!(
            ledger_path(home, false),
            PathBuf::from("/tmp/wsl-home/.config/magpie/usage.jsonl")
        );
    }
}
