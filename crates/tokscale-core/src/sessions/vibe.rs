//! Mistral Vibe session parser
//!
//! Mistral Vibe (Mistral AI's terminal coding agent) stores session logs under
//! `~/.vibe/logs/session/` (or `$VIBE_HOME/logs/session/`).
//!
//! Directory layout (Vibe 2.x):
//!   ~/.vibe/logs/session/session_YYYYMMDD_HHMMSS_<short_id>/
//!     ├── meta.json
//!     └── messages.jsonl
//!
//! Legacy Vibe 1.x flat format:
//!   ~/.vibe/logs/session/session_*.json
//!
//! Vibe 3.x uses `unified/<id>/CURRENT`, generation snapshots, and a recovery journal.
//!
//! Legacy usage statistics are recorded in `meta.json` (or the top-level `metadata`
//! key in legacy session files) under `stats`:
//! - `session_prompt_tokens`: overall prompt tokens (includes cached prompt tokens)
//! - `session_completion_tokens`: completion / output tokens
//! - `session_cached_tokens`: cached prompt tokens
//!
//! Cached tokens are a *subset* of the prompt tokens, not an addition to them —
//! upstream types the field that way and its own cost function subtracts the
//! cached count before charging the input rate — so the breakdown splits them
//! out instead of summing. Usage is session-granular: a Vibe transcript carries
//! no per-message model, timestamp, or token counts, so one message per session
//! is the finest row the format supports.

use super::utils::{file_modified_timestamp_ms, parse_timestamp_value};
use super::{normalize_workspace_key, workspace_label_from_key, UnifiedMessage};
use crate::{provider_identity, TokenBreakdown};
use rayon::prelude::*;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};
use std::fs::{self, File};
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

/// Alias of the model Vibe resolves an unpinned session to when the session
/// snapshot does not carry a `config.models` table to read it from. Upstream's
/// own default (`DEFAULT_ACTIVE_MODEL_CONFIG` in `vibe/core/config/vibe_schema.py`)
/// publishes this alias; `name` on the same record is the CLI-routed wire id
/// (`mistral-vibe-cli-latest`), which no pricing dataset carries.
const DEFAULT_MODEL_ALIAS: &str = "mistral-medium-latest";

/// Resolve the session's model from a Vibe metadata record.
///
/// `config.active_model` is the pinned alias, but it is **empty by default**:
/// upstream documents `""` as `UNPINNED_ACTIVE_MODEL`, the sentinel for "follow
/// the configured default" rather than missing data, and a session stays
/// unpinned until the user runs `/model`. A blank value therefore has to fall
/// through instead of being accepted as a model id — an empty `model_id` leaves
/// the Model column blank and, because no pricing row can match it, prices the
/// whole session at zero.
///
/// Resolution order mirrors upstream's `get_active_model`: the pinned alias,
/// then the session's own `config.models` table (single-entry for a default
/// install), then the published default alias.
fn resolve_model(meta: &Value) -> String {
    let pinned = [
        meta.pointer("/config/active_model"),
        meta.get("active_model"),
        meta.get("model"),
        meta.pointer("/config/model_name"),
    ]
    .into_iter()
    .find_map(nonblank);
    if let Some(model) = pinned {
        return model.to_string();
    }

    // An unpinned session still names the models it was configured with. Prefer
    // the record's own `alias` over its map key: both identify the same model,
    // but the alias is what the CLI displays and what upstream pins on `/model`.
    if let Some(models) = meta.pointer("/config/models").and_then(Value::as_object) {
        let mut aliases: Vec<&str> = models
            .iter()
            .map(|(key, entry)| {
                entry
                    .get("alias")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|alias| !alias.is_empty())
                    .unwrap_or(key.as_str())
            })
            .filter(|alias| !alias.is_empty())
            .collect();
        if aliases.len() == 1 {
            return aliases[0].to_string();
        }
        // More than one configured model and nothing pinned: the transcript
        // cannot say which one ran, so pick deterministically rather than
        // letting map iteration order decide.
        if aliases.len() > 1 {
            aliases.sort_unstable();
            if let Some(default) = aliases
                .iter()
                .find(|alias| **alias == DEFAULT_MODEL_ALIAS)
                .or_else(|| aliases.first())
            {
                return (*default).to_string();
            }
        }
    }

    DEFAULT_MODEL_ALIAS.to_string()
}

pub fn parse_vibe_file(path: &Path) -> Vec<UnifiedMessage> {
    let Ok(content) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    if content.trim().is_empty() {
        return Vec::new();
    }
    let Ok(root) = serde_json::from_str::<Value>(&content) else {
        return Vec::new();
    };

    // Vibe 1.x flat files wrap metadata under a "metadata" key;
    // Vibe 2.x meta.json has metadata at the root.
    let meta = if let Some(sub_meta) = root.get("metadata").filter(|v| v.is_object()) {
        sub_meta
    } else {
        &root
    };

    let Some(stats) = meta.get("stats").filter(|v| v.is_object()) else {
        return Vec::new();
    };

    let prompt_tokens = stats
        .get("session_prompt_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let completion_tokens = stats
        .get("session_completion_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    let cached_tokens = stats
        .get("session_cached_tokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);

    let input = prompt_tokens.saturating_sub(cached_tokens).max(0);
    let output = completion_tokens.max(0);
    let cache_read = cached_tokens.max(0);

    let tokens = TokenBreakdown {
        input,
        output,
        cache_read,
        ..Default::default()
    };

    if tokens.total() == 0 {
        return Vec::new();
    }

    let timestamp = meta
        .get("end_time")
        .and_then(parse_timestamp_value)
        .or_else(|| meta.get("start_time").and_then(parse_timestamp_value))
        .filter(|&ts| ts > 0)
        .unwrap_or_else(|| file_modified_timestamp_ms(path));

    let session_id = meta
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty())
        .map(String::from)
        .unwrap_or_else(|| {
            if path.file_name().and_then(|f| f.to_str()) == Some("meta.json") {
                path.parent()
                    .and_then(|p| p.file_name())
                    .and_then(|f| f.to_str())
                    .unwrap_or("unknown")
                    .to_string()
            } else {
                path.file_stem()
                    .and_then(|f| f.to_str())
                    .unwrap_or("unknown")
                    .to_string()
            }
        });

    let mut message = vibe_message(meta, &session_id, timestamp, tokens);

    if let Some(count) = metadata_message_count(meta) {
        message.message_count = count;
    }

    vec![message]
}

fn metadata_message_count(meta: &Value) -> Option<i32> {
    [meta.pointer("/stats/steps"), meta.get("total_messages")]
        .into_iter()
        .flatten()
        .filter_map(Value::as_i64)
        .find(|&count| count > 0)
        .map(|count| count.min(i32::MAX as i64) as i32)
}

fn preserve_message_count(rows: &mut [UnifiedMessage], known: i32) {
    let count = rows
        .iter()
        .fold(0_i32, |sum, row| sum.saturating_add(row.message_count));
    rows[0].message_count += (known - count).max(0);
}

/// The bare key identifies session totals, including 3.x snapshot residuals.
/// Projection events carry an additional sequence suffix. Both keys already
/// exist in source caches, so this distinction also applies to cached rows.
pub(crate) fn message_is_session_total(message: &UnifiedMessage) -> bool {
    message
        .dedup_key
        .as_deref()
        .and_then(|key| key.strip_prefix("vibe:"))
        == Some(message.session_id.as_str())
}

fn vibe_message(
    meta: &Value,
    session_id: &str,
    timestamp: i64,
    tokens: TokenBreakdown,
) -> UnifiedMessage {
    let model = resolve_model(meta);
    let model = model.as_str();
    let inferred = provider_identity::inferred_provider_from_model(model).unwrap_or("mistral");
    let canonical_prov = provider_identity::canonical_provider(inferred);
    let provider = canonical_prov.as_deref().unwrap_or(inferred);

    let dedup_key = format!("vibe:{session_id}");

    let mut message = UnifiedMessage::new_with_dedup(
        "vibe",
        model,
        provider,
        session_id,
        timestamp,
        tokens,
        0.0,
        Some(dedup_key),
    );

    let origin_dir = meta
        .get("origin_directory")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|d| !d.is_empty())
        .or_else(|| {
            meta.pointer("/environment/working_directory")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|d| !d.is_empty())
        });

    if let Some(dir) = origin_dir {
        let workspace_key = normalize_workspace_key(dir);
        let workspace_label = workspace_key.as_deref().and_then(workspace_label_from_key);
        if workspace_key.is_some() {
            message.set_workspace(workspace_key, workspace_label);
        }
    }

    if let Some(title) = meta.get("title").and_then(Value::as_str) {
        let trimmed = title.trim();
        if !trimmed.is_empty() {
            message.session_title = Some(trimmed.into());
        }
    }

    message
}

fn nonblank(value: Option<&Value>) -> Option<&str> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

fn journal_sequence(path: &Path) -> Option<u64> {
    let stem = path.file_stem()?.to_str()?;
    if path.extension()? != "jsonl" || stem.len() != 16 || !stem.bytes().all(|b| b.is_ascii_digit())
    {
        return None;
    }
    stem.parse().ok()
}

fn read_json(path: &Path) -> Option<Value> {
    serde_json::from_reader(BufReader::new(File::open(path).ok()?)).ok()
}

fn current_generation(session: &Path, id: &str) -> Option<(u64, String)> {
    let current = read_json(&session.join("CURRENT"))?;
    let generation = current.get("generation")?.as_str()?;
    if generation.len() != 16 || !generation.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let sequence = current.get("snapshot_sequence")?.as_u64()?;
    (current.get("session_id")?.as_str()? == id).then(|| (sequence, generation.to_owned()))
}

fn projected_usage(public: &Value) -> Option<TokenBreakdown> {
    let usage = public.get("tokenUsage")?;
    if usage.is_null() {
        return Some(TokenBreakdown::default());
    }
    let input = usage.get("inputTokens")?.as_i64()?;
    let output = usage.get("outputTokens")?.as_i64()?;
    let cache_read = usage
        .get("cachedInputTokens")
        .and_then(Value::as_i64)
        .unwrap_or(0);
    if !(0..=input).contains(&cache_read)
        || output < 0
        || input.checked_add(output)? != usage.get("totalTokens")?.as_i64()?
    {
        return None;
    }
    Some(TokenBreakdown {
        input: input - cache_read,
        output,
        cache_read,
        ..Default::default()
    })
}

fn usage_delta(total: &TokenBreakdown, prior: &TokenBreakdown) -> Option<TokenBreakdown> {
    let input = total.input - prior.input;
    let output = total.output - prior.output;
    let cache_read = total.cache_read - prior.cache_read;
    (input >= 0 && output >= 0 && cache_read >= 0).then_some(TokenBreakdown {
        input,
        output,
        cache_read,
        ..Default::default()
    })
}

fn journal_usage(path: &Path) -> impl Iterator<Item = (u64, Option<i64>, TokenBreakdown)> {
    File::open(path).ok().into_iter().flat_map(|file| {
        let mut reader = BufReader::new(file);
        let mut line = Vec::new();
        // Vibe treats an unterminated final record as an interrupted append.
        std::iter::from_fn(move || {
            line.clear();
            reader.read_until(b'\n', &mut line).ok()?;
            (line.last() == Some(&b'\n')).then(|| serde_json::from_slice::<Value>(&line).ok())
        })
        .flatten()
        .filter_map(|record| {
            let sequence = record.get("sequence")?.as_u64()?;
            let public = match record.get("type")?.as_str()? {
                "projection_advanced" => record.pointer("/payload/snapshot/session")?,
                "projection_delta" | "session_relocated" => record
                    .pointer("/payload/delta")?
                    .as_array()?
                    .iter()
                    .rev()
                    .find(|op| op.get("op").and_then(Value::as_str) == Some("set_envelope"))?
                    .pointer("/state/session")?,
                _ => return None,
            };
            Some((
                sequence,
                public.get("updatedAt").and_then(parse_timestamp_value),
                projected_usage(public)?,
            ))
        })
    })
}

fn parse_unified_session(session: &Path) -> (Vec<UnifiedMessage>, i64) {
    let Some(id) = session.file_name().and_then(|id| id.to_str()) else {
        return (Vec::new(), 0);
    };
    read_unified_session(session, id)
        .or_else(|| read_unified_session(session, id))
        .unwrap_or_default()
}

// None signals that Vibe rotated the store while it was being read.
fn read_unified_session(session: &Path, id: &str) -> Option<(Vec<UnifiedMessage>, i64)> {
    let current = current_generation(session, id);
    let generation = current
        .as_ref()
        .map(|(_, generation)| session.join("generations").join(generation));
    let snapshot =
        current
            .as_ref()
            .zip(generation.as_ref())
            .and_then(|((sequence, _), directory)| {
                let snapshot = read_json(&directory.join("projection-state.json"))?;
                (snapshot.get("session_id")?.as_str()? == id
                    && snapshot.get("snapshot_sequence")?.as_u64()? == *sequence)
                    .then_some(snapshot)
            });
    let published = snapshot
        .as_ref()
        .and(current.as_ref())
        .map_or(0, |(sequence, _)| *sequence);
    let public = snapshot
        .as_ref()
        .and_then(|value| value.pointer("/snapshot/session"));
    let meta_path = session.join("meta.json");
    let mut meta = read_json(&meta_path).unwrap_or_else(|| serde_json::json!({}));
    if let Some(meta) = meta.as_object_mut() {
        if let Some(runtime) = generation
            .as_ref()
            .and_then(|dir| read_json(&dir.join("runtime-state.json")))
        {
            if let Some(metadata) = runtime.get("session_metadata") {
                if let Some(model) = metadata.get("active_model") {
                    meta.entry("active_model").or_insert_with(|| model.clone());
                }
                if let Some(cwd) = metadata.get("cwd") {
                    meta.entry("origin_directory")
                        .or_insert_with(|| cwd.clone());
                }
            }
        }
        if let Some(title) = public.and_then(|p| p.get("title")) {
            meta.entry("title").or_insert_with(|| title.clone());
        }
    }
    let started = public
        .and_then(|p| p.get("createdAt"))
        .and_then(parse_timestamp_value)
        .or_else(|| meta.get("start_time").and_then(parse_timestamp_value))
        .filter(|&time| time > 0);
    let fallback = || started.unwrap_or_else(|| file_modified_timestamp_ms(session));
    let snapshot_usage = public.and_then(projected_usage).unwrap_or_default();
    let mut segments: Vec<_> = fs::read_dir(session.join("journal"))
        .into_iter()
        .flatten()
        .flatten()
        .filter(|entry| entry.file_type().is_ok_and(|ty| ty.is_file()))
        .filter_map(|entry| {
            let path = entry.path();
            Some((journal_sequence(&path)?, path))
        })
        .filter(|(start, _)| snapshot.is_none() || *start <= published.saturating_add(1))
        .collect();
    segments.sort_unstable();

    let mut messages = Vec::new();
    let mut dated_tokens = 0_i64;
    let mut dated_covered = TokenBreakdown::default();
    let mut last_sequence = 0;
    let mut prior = segments.first().and_then(|(start, _)| {
        if *start == 1 {
            return Some(TokenBreakdown::default());
        }
        // The preceding generation anchors the first retained journal segment.
        fs::read_dir(session.join("generations"))
            .ok()?
            .flatten()
            .find_map(|entry| {
                let previous = read_json(&entry.path().join("projection-state.json"))?;
                if previous.get("session_id")?.as_str()? != id
                    || previous
                        .get("snapshot_sequence")?
                        .as_u64()?
                        .checked_add(1)?
                        != *start
                {
                    return None;
                }
                projected_usage(previous.pointer("/snapshot/session")?)
            })
    });

    for (start, path) in segments {
        if snapshot.is_some() && start > published {
            prior = Some(snapshot_usage.clone());
        }
        for (sequence, time, total) in journal_usage(&path) {
            if sequence < start
                || sequence <= last_sequence
                || (snapshot.is_some() && start <= published && sequence > published)
            {
                continue;
            }
            last_sequence = sequence;
            let delta = prior.as_ref().and_then(|prior| usage_delta(&total, prior));
            prior = Some(total);
            let Some(delta) = delta.filter(|tokens| tokens.total() > 0) else {
                continue;
            };
            if snapshot.is_some() && sequence <= published {
                let mut covered = dated_covered.clone();
                covered += &delta;
                if usage_delta(&snapshot_usage, &covered).is_none() {
                    continue;
                }
                dated_covered = covered;
            }
            if time.is_some() {
                dated_tokens = dated_tokens.saturating_add(delta.total());
            }
            let mut message = vibe_message(&meta, id, time.unwrap_or_else(fallback), delta);
            message.timestamp_is_fallback = time.is_none();
            message.dedup_key = Some(format!("vibe:{id}:projection:{sequence}"));
            messages.push(message);
        }
    }
    if let Some(residual) =
        usage_delta(&snapshot_usage, &dated_covered).filter(|tokens| tokens.total() > 0)
    {
        messages.push(vibe_message(&meta, id, fallback(), residual));
    }

    // A publisher can rotate the journal while we read it. Avoid returning a
    // snapshot with a tail from a different publication.
    if current != current_generation(session, id) {
        return None;
    }
    if messages.is_empty() {
        // Keep accepting a legacy-style stats file in this location.
        return Some((parse_vibe_file(&meta_path), 0));
    }
    if let Some(count) = metadata_message_count(&meta) {
        preserve_message_count(&mut messages, count);
    }
    Some((messages, dated_tokens))
}

pub(crate) fn merge_sessions(
    paths: &[PathBuf],
    legacy: Vec<UnifiedMessage>,
    prepare: impl Fn(&Path, &mut [UnifiedMessage]) + Sync,
) -> Vec<UnifiedMessage> {
    // Unified usage depends on several independently updated files. Read the
    // live store on every scan, keeping the existing per-file cache for legacy.
    let unified: Vec<_> = paths
        .par_iter()
        .filter(|path| path.is_dir())
        .map(|path| {
            let (mut messages, dated_tokens) = parse_unified_session(path);
            prepare(path, &mut messages);
            (messages, dated_tokens)
        })
        .collect();
    let mut titles = HashMap::new();
    let mut workspaces = HashMap::new();
    for row in legacy
        .iter()
        .chain(unified.iter().flat_map(|(rows, _)| rows))
    {
        if let Some(title) = &row.session_title {
            titles
                .entry(row.session_id.clone())
                .or_insert_with(|| title.clone());
        }
        if let Some(key) = &row.workspace_key {
            workspaces
                .entry(row.session_id.clone())
                .or_insert_with(|| (key.clone(), row.workspace_label.clone()));
        }
    }
    let legacy_sessions: HashMap<_, _> = legacy
        .iter()
        .map(|message| {
            (
                message.session_id.clone(),
                (message.tokens.total(), message.message_count),
            )
        })
        .collect();
    let mut known_counts: HashMap<_, _> = legacy_sessions
        .iter()
        .map(|(id, (_, count))| (id.clone(), *count))
        .collect();
    let mut selected = BTreeMap::new();
    for (messages, dated_tokens) in unified {
        let Some(first) = messages.first() else {
            continue;
        };
        let id = first.session_id.clone();
        let total = messages.iter().fold(0_i64, |sum, message| {
            sum.saturating_add(message.tokens.total())
        });
        let count = messages.iter().fold(0_i32, |sum, message| {
            sum.saturating_add(message.message_count)
        });
        let known = known_counts.entry(id.clone()).or_default();
        *known = (*known).max(count);
        let legacy_total = legacy_sessions.get(&id).map_or(0, |(total, _)| *total);
        // Prefer the copy with more usage, then the one that can date more of it.
        let coverage = (total, dated_tokens);
        if total >= legacy_total
            && selected
                .get(&id)
                .is_none_or(|(current, _, _)| coverage > *current)
        {
            selected.insert(id, (coverage, count, messages));
        }
    }
    let mut messages = legacy;
    messages.retain(|message| !selected.contains_key(&message.session_id));
    messages.extend(selected.into_iter().flat_map(|(id, (_, count, mut rows))| {
        rows[0].message_count += known_counts[&id] - count;
        rows
    }));
    for row in &mut messages {
        if row.session_title.is_none() {
            row.session_title = titles.get(&row.session_id).cloned();
        }
        if row.workspace_key.is_none() {
            if let Some((key, label)) = workspaces.get(&row.session_id) {
                row.set_workspace(Some(key.clone()), label.clone());
            }
        }
    }
    messages
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn equal_totals_prefer_retained_journal_dates() {
        let dir = tempdir().unwrap();
        let snapshot_only = dir.path().join("first/session");
        let with_journal = dir.path().join("second/session");
        let created = 1_795_924_800_000_i64;
        let next_day = created + 86_400_000;
        for path in [&snapshot_only, &with_journal] {
            let generation = path.join("generations/0000000000000002");
            fs::create_dir_all(&generation).unwrap();
            fs::write(
                path.join("CURRENT"),
                r#"{"session_id":"session","generation":"0000000000000002","snapshot_sequence":2}"#,
            )
            .unwrap();
            fs::write(
                generation.join("projection-state.json"),
                serde_json::json!({"session_id":"session","snapshot_sequence":2,"snapshot":{
                    "session":{"createdAt":created,"tokenUsage":{"inputTokens":2400,
                        "outputTokens":400,"cachedInputTokens":2000,"totalTokens":2800}}
                }})
                .to_string(),
            )
            .unwrap();
        }
        let journal = with_journal.join("journal");
        fs::create_dir_all(&journal).unwrap();
        let mut records = String::new();
        for (sequence, timestamp) in [(1, created), (2, next_day)] {
            let record = serde_json::json!({"type":"projection_delta","sequence":sequence,
            "payload":{"delta":[{"op":"set_envelope","state":{"session":{
                "updatedAt":timestamp,"tokenUsage":{"inputTokens":1200*sequence,
                    "outputTokens":200*sequence,"cachedInputTokens":1000*sequence,
                    "totalTokens":1400*sequence}
            }}}]}});
            records.push_str(&format!("{record}\n"));
        }
        fs::write(journal.join("0000000000000001.jsonl"), records).unwrap();

        let fallback = dir.path().join("fallback/session");
        fs::create_dir_all(&fallback).unwrap();
        fs::write(
            fallback.join("meta.json"),
            r#"{"session_id":"session","stats":{"steps":5,"session_prompt_tokens":2400,"session_completion_tokens":400,"session_cached_tokens":2000}}"#,
        ).unwrap();
        let undated_journal = snapshot_only.join("journal");
        fs::create_dir_all(&undated_journal).unwrap();
        let undated_records = fs::read_to_string(journal.join("0000000000000001.jsonl")).unwrap();
        let mut undated = String::new();
        for line in undated_records.lines() {
            let mut record: Value = serde_json::from_str(line).unwrap();
            record["payload"]["delta"][0]["state"]["session"]["updatedAt"] = Value::Null;
            undated.push_str(&format!("{record}\n"));
        }

        fs::write(
            snapshot_only.join("meta.json"),
            r#"{"session_id":"session","stats":{"steps":7}}"#,
        )
        .unwrap();
        let mut legacy = vibe_message(
            &serde_json::json!({"title":"Known title","origin_directory":"/projects/vibe"}),
            "session",
            created,
            TokenBreakdown {
                input: 400,
                output: 400,
                cache_read: 2000,
                ..Default::default()
            },
        );
        legacy.message_count = 5;
        let snapshot_rows = merge_sessions(
            std::slice::from_ref(&snapshot_only),
            vec![legacy.clone()],
            |_, _| {},
        );
        assert_eq!(
            (
                snapshot_rows[0].message_count,
                snapshot_rows[0].session_title.as_deref(),
                snapshot_rows[0].workspace_key.as_deref()
            ),
            (7, Some("Known title"), Some("/projects/vibe")),
        );

        fs::write(undated_journal.join("0000000000000001.jsonl"), undated).unwrap();
        let rows = merge_sessions(&[snapshot_only, fallback, with_journal], vec![], |_, _| {});
        assert_eq!(rows.len(), 2);
        assert_eq!(rows.iter().map(|row| row.message_count).sum::<i32>(), 7);
        assert_eq!(
            rows.iter()
                .find(|row| row.timestamp == next_day)
                .unwrap()
                .tokens
                .total(),
            1400
        );
    }

    #[test]
    fn test_parse_vibe_v2_metadata() {
        let dir = tempdir().unwrap();
        let session_dir = dir.path().join("session_20261010_080000_abc123");
        std::fs::create_dir_all(&session_dir).unwrap();
        let meta_file = session_dir.join("meta.json");

        let json = r#"{
            "session_id": "019e1e27-6f8e-73cb-b0eb-78da684e5111",
            "start_time": "2026-10-10T08:00:00Z",
            "end_time": "2026-10-10T08:05:00Z",
            "title": "Refactor parser",
            "origin_directory": "/home/ubuntu/repo",
            "environment": {
                "working_directory": "/home/ubuntu/repo"
            },
            "config": {
                "active_model": "codestral-latest"
            },
            "stats": {
                "steps": 3,
                "session_prompt_tokens": 15000,
                "session_completion_tokens": 1200,
                "session_cached_tokens": 5000
            }
        }"#;
        std::fs::write(&meta_file, json).unwrap();

        let msgs = parse_vibe_file(&meta_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg.client, "vibe");
        assert_eq!(msg.session_id, "019e1e27-6f8e-73cb-b0eb-78da684e5111");
        assert_eq!(msg.model_id, "codestral-latest");
        assert_eq!(msg.provider_id, "mistralai");
        assert_eq!(msg.tokens.input, 10000); // 15000 - 5000
        assert_eq!(msg.tokens.output, 1200);
        assert_eq!(msg.tokens.cache_read, 5000);
        assert_eq!(msg.message_count, 3);
        assert_eq!(msg.session_title.as_deref(), Some("Refactor parser"));
        assert_eq!(msg.workspace_key.as_deref(), Some("/home/ubuntu/repo"));
    }

    #[test]
    fn test_parse_vibe_v1_legacy_format() {
        let dir = tempdir().unwrap();
        let session_file = dir.path().join("session_20260901_010203.json");

        let json = r#"{
            "metadata": {
                "session_id": "legacy-session-1",
                "start_time": "2026-09-01T01:02:03Z",
                "active_model": "mistral-large-latest",
                "stats": {
                    "steps": 1,
                    "session_prompt_tokens": 8000,
                    "session_completion_tokens": 500,
                    "session_cached_tokens": 0
                }
            },
            "messages": []
        }"#;
        std::fs::write(&session_file, json).unwrap();

        let msgs = parse_vibe_file(&session_file);
        assert_eq!(msgs.len(), 1);
        let msg = &msgs[0];
        assert_eq!(msg.client, "vibe");
        assert_eq!(msg.session_id, "legacy-session-1");
        assert_eq!(msg.model_id, "mistral-large-latest");
        assert_eq!(msg.tokens.input, 8000);
        assert_eq!(msg.tokens.output, 500);
        assert_eq!(msg.tokens.cache_read, 0);
    }

    #[test]
    fn test_parse_vibe_skips_zero_usage() {
        let dir = tempdir().unwrap();
        let meta_file = dir.path().join("meta.json");

        let json = r#"{
            "session_id": "zero-session",
            "stats": {
                "session_prompt_tokens": 0,
                "session_completion_tokens": 0,
                "session_cached_tokens": 0
            }
        }"#;
        std::fs::write(&meta_file, json).unwrap();

        let msgs = parse_vibe_file(&meta_file);
        assert!(msgs.is_empty());
    }
}
