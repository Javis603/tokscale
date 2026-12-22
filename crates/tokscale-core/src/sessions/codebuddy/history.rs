//! The VS Code history supplies identity, not usage: only a settlement log creates a row.
use super::super::tencent_buddy::BuddyUsage;
use crate::sessions::UnifiedMessage;
use crate::TokenBreakdown;
use serde::Deserialize;
use serde_json::Value;
use std::{collections::HashMap, fs, io, path::Path};
use walkdir::WalkDir;

type Buckets = [i64; 5];
fn buckets(t: &TokenBreakdown) -> Buckets {
    [t.input, t.output, t.cache_read, t.cache_write, t.reasoning]
}

#[derive(Default)]
pub(crate) struct Models {
    rows: HashMap<String, HashMap<Buckets, Option<String>>>,
}

// Only the extension's own Logs/VSCode/<editor> tree identifies a sibling
// Data profile. Don't look through an unrelated HOME for arbitrary input files.
fn profile(log: &Path) -> Option<(&Path, &std::ffi::OsStr)> {
    if !super::super::tencent_buddy::is_extension_log_source(log) {
        return None;
    }
    let logs = log
        .ancestors()
        .find(|p| p.ends_with("CodeBuddyExtension/Logs"))?;
    let relative = log.strip_prefix(logs.join("VSCode")).ok()?;
    let mut parts = relative.iter();
    let editor = parts.next()?;
    parts.next()?;
    Some((logs.parent()?, editor))
}

// Cached entries deliberately remain raw. Resolve a fresh snapshot once per editor,
// before pricing, so editing Data alone can change a warm report.
pub(crate) fn enrich<'a>(
    sources: impl IntoIterator<Item = (&'a Path, &'a mut Vec<UnifiedMessage>)>,
) {
    let mut profiles = HashMap::new();
    for (log, rows) in sources {
        if !rows.is_empty() {
            if let Some(profile) = profile(log) {
                profiles
                    .entry(profile)
                    .or_insert_with(Vec::new)
                    .push((log, rows));
            }
        }
    }
    for ((base, editor), logs) in profiles {
        let mut models = Models::load(&base.join("Data"), editor);
        if models.rows.is_empty() {
            continue;
        }
        // The same trace and token buckets can recur. Distinct settlement
        // seconds are distinct events; mirrored sinks use the same second in
        // their dedup key. A history request cannot identify which event it was.
        let mut seen = HashMap::new();
        for (_, rows) in &logs {
            for row in rows.iter() {
                let Some(model) = models
                    .rows
                    .get_mut(row.session_id.as_ref())
                    .and_then(|models| models.get_mut(&buckets(&row.tokens)))
                else {
                    continue;
                };
                let second = row.timestamp.div_euclid(1000);
                let first = seen
                    .entry((row.session_id.clone(), buckets(&row.tokens)))
                    .or_insert(second);
                if second != *first {
                    *model = None;
                }
            }
        }
        for (path, rows) in logs {
            if !rows.iter().any(|row| {
                models
                    .get(row.session_id.as_ref(), &row.tokens)
                    .is_some_and(|m| m != row.model_id.as_ref())
            }) {
                continue;
            }
            // Only the raw log can distinguish an explicit preparation for
            // this execution from the previous preparation on a reused trace.
            let recovered: HashMap<_, _> =
                super::super::tencent_buddy::parse_extension_log_with_models(
                    "codebuddy",
                    super::DEFAULT_MODEL,
                    path,
                    Some(&models),
                )
                .into_iter()
                .filter_map(|row| Some((row.dedup_key?, (row.model_id, row.provider_id))))
                .collect();
            for row in rows {
                if let Some((m, p)) = row.dedup_key.as_ref().and_then(|key| recovered.get(key)) {
                    row.model_id = m.clone();
                    row.provider_id = p.clone();
                }
            }
        }
    }
}

#[derive(Deserialize)]
struct Index {
    requests: Vec<Value>,
}

#[derive(Deserialize)]
struct Message {
    id: Option<String>,
    role: String,
    #[serde(default)]
    extra: Value,
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Option<T> {
    if !fs::symlink_metadata(path).ok()?.is_file() {
        return None;
    }
    serde_json::from_reader(io::BufReader::new(fs::File::open(path).ok()?)).ok()
}

impl Models {
    pub(crate) fn get(&self, trace: &str, usage: &TokenBreakdown) -> Option<&str> {
        self.rows.get(trace)?.get(&buckets(usage))?.as_deref()
    }

    fn load(data: &Path, editor: &std::ffi::OsStr) -> Self {
        let mut result = Self::default();
        // Data/<install>/VSCode/<editor>/history/<workspace>/<conversation>/index.json
        let entries = WalkDir::new(data)
            .follow_root_links(false)
            .max_depth(7)
            .into_iter()
            .filter_entry(|e| match e.depth() {
                2 => e.file_name() == "VSCode" && e.file_type().is_dir(),
                3 => e.file_name() == editor && e.file_type().is_dir(),
                4 => e.file_name() == "history" && e.file_type().is_dir(),
                7 => e.file_name() == "index.json" && e.file_type().is_file(),
                _ => e.file_type().is_dir(),
            });
        let mut found_editor = false;
        for entry in entries.flatten() {
            if entry.depth() == 3 {
                // The log does not identify an installation when editor IDs collide.
                if found_editor {
                    return Self::default();
                }
                found_editor = true;
            }
            if entry.depth() != 7 {
                continue;
            }
            let Some(index) = read_json::<Index>(entry.path()) else {
                continue;
            };
            let messages = entry.path().with_file_name("messages");
            if !fs::symlink_metadata(&messages).is_ok_and(|m| m.is_dir()) {
                continue;
            }
            for request in index.requests {
                let Some(tokens) = request
                    .get("usage")
                    .and_then(|v| serde_json::from_value::<BuddyUsage>(v.clone()).ok())
                    .and_then(|u| u.to_breakdown())
                else {
                    continue;
                };
                let Some(ids) = request.get("messages").and_then(Value::as_array) else {
                    continue;
                };
                let mut candidates = Vec::new();
                let mut complete = true;
                for id in ids {
                    let Some(id) = id.as_str().filter(|s| {
                        !s.is_empty() && !s.contains(['/', '\\', ':']) && *s != "." && *s != ".."
                    }) else {
                        complete = false;
                        continue;
                    };
                    let Some(message) = read_json::<Message>(&messages.join(format!("{id}.json")))
                    else {
                        complete = false;
                        continue;
                    };
                    if message.id.as_deref().is_some_and(|v| v != id) {
                        complete = false;
                        continue;
                    }
                    if message.role != "assistant" {
                        continue;
                    }
                    let extra = match message.extra {
                        Value::String(s) => serde_json::from_str(&s).unwrap_or(Value::Null),
                        value => value,
                    };
                    let Some(trace) = extra["traceId"].as_str().filter(|s| !s.trim().is_empty())
                    else {
                        complete = false;
                        continue;
                    };
                    let model = extra["modelId"]
                        .as_str()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_owned);
                    candidates.push((trace.to_owned(), model));
                }
                // Replayed history or conflicting assistant messages must not
                // assign a whole settlement to a guessed model.
                let declared_trace = request
                    .get("traceId")
                    .and_then(Value::as_str)
                    .filter(|t| !t.is_empty());
                let unique = complete
                    && candidates.windows(2).all(|pair| pair[0] == pair[1])
                    && declared_trace
                        .is_none_or(|t| candidates.iter().all(|(trace, _)| trace == t));
                if let Some(trace) = declared_trace {
                    if candidates.is_empty() || !unique {
                        candidates.push((trace.to_owned(), None));
                    }
                }
                for (trace, model) in candidates {
                    let model = if unique { model } else { None };
                    let rows = result.rows.entry(trace).or_default();
                    rows.entry(buckets(&tokens))
                        .and_modify(|old| {
                            if *old != model {
                                *old = None;
                            }
                        })
                        .or_insert(model);
                }
            }
        }
        result
    }
}
