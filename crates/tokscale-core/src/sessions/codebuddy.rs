//! CodeBuddy session parser.
//!
//! CodeBuddy persists CLI/WebUI usage as JSONL transcripts under
//! `~/.codebuddy/projects/<project-key>/*.jsonl`, and the IDE / VS Code
//! extension writes final agent usage into extension logs.

use super::UnifiedMessage;
use std::collections::{HashMap, HashSet};
use std::path::Path;

const DEFAULT_MODEL: &str = "codebuddy";

pub fn parse_codebuddy_file(path: &Path) -> Vec<UnifiedMessage> {
    if super::tencent_buddy::is_extension_log_source(path) {
        return super::tencent_buddy::parse_extension_log_file("codebuddy", DEFAULT_MODEL, path);
    }

    super::tencent_buddy::parse_jsonl_file("codebuddy", DEFAULT_MODEL, path)
}

// The cache already persists dedup_key per source. Carry the cross-source
// evidence alongside that key until all project and IDE files are available.
const PROJECT: &str = "codebuddy-project:";
const IDE: &str = "codebuddy-ide:";
const MAX_SKEW_MS: i64 = 2;

pub(super) fn mark_settlement(message: &mut UnifiedMessage, signature: &str, ide: bool) {
    if let Some(key) = message.dedup_key.take() {
        let prefix = if ide { IDE } else { PROJECT };
        message.dedup_key = Some(format!("{prefix}{signature}\0{key}"));
    }
}

pub(crate) struct Settlement {
    index: usize,
    signature: String,
    ide: bool,
}

/// Restore the original keys for grouping transcript copies and IDE mirrors.
pub(crate) fn take_settlements(rows: &mut [UnifiedMessage]) -> Vec<Settlement> {
    if !rows.first().is_some_and(|row| row.client == "codebuddy") {
        return Vec::new();
    }
    rows.iter_mut()
        .enumerate()
        .filter_map(|(index, row)| {
            let key = row.dedup_key.as_mut()?;
            let ide = key.starts_with(IDE);
            let prefix = if ide { IDE } else { PROJECT };
            let (signature, original) = key.strip_prefix(prefix)?.split_once('\0')?;
            let signature = signature.to_owned();
            *key = original.to_owned();
            Some(Settlement {
                index,
                signature,
                ide,
            })
        })
        .collect()
}

/// A trace can span many calls. Match only one project group to one IDE
/// group, considering every mirror timestamp before discarding any rows.
pub(crate) fn reconcile_settlements(
    rows: &mut [UnifiedMessage],
    settlements: Vec<Settlement>,
    parents: &mut [usize],
) {
    use super::utils::disjoint_set_root;
    if !settlements.iter().any(|s| s.ide) {
        return;
    }
    use super::tencent_buddy::{compatible_project_rows, settlement_trace};
    let mut projects = HashMap::new();
    let mut traces = HashMap::new();
    for s in settlements.iter().filter(|s| !s.ide) {
        let row = &rows[s.index];
        traces.insert(s.index, settlement_trace(&s.signature));
        if s.signature.contains('\n') {
            projects
                .entry((&s.signature, row.timestamp))
                .or_insert_with(Vec::new)
                .push(s.index);
        }
    }

    let mut by_ide = HashMap::<usize, HashSet<usize>>::new();
    let mut by_project = HashMap::<usize, HashSet<usize>>::new();
    let mut supported = HashSet::new();
    for s in settlements.iter().filter(|s| s.ide) {
        let row = &rows[s.index];
        let ide = disjoint_set_root(parents, s.index);
        for offset in -MAX_SKEW_MS..=MAX_SKEW_MS {
            let Some(at) = row.timestamp.checked_add(offset) else {
                continue;
            };
            let Some(calls) = projects.get(&(&s.signature, at)) else {
                continue;
            };
            for &index in calls {
                let project = disjoint_set_root(parents, index);
                let reasoning = rows[index].tokens.reasoning;
                // Some loggers omit the reasoning subset of output.
                if reasoning != 0 && row.tokens.reasoning != 0 && reasoning != row.tokens.reasoning
                {
                    continue;
                }
                by_ide.entry(ide).or_default().insert(project);
                by_project.entry(project).or_default().insert(ide);
                // Keep all candidates for ambiguity checks. Only compatible
                // observations can justify discarding the IDE group.
                if project == index
                    || (compatible_project_rows(&rows[project], &rows[index])
                        && traces
                            .get(&project)
                            .is_none_or(|trace| *trace == settlement_trace(&s.signature)))
                {
                    supported.insert((ide, project));
                }
            }
        }
    }
    // Timing can live on a different mirror from the one with a raw
    // total. Pick one measured window per execution, independent of order.
    let mut timings = HashMap::new();
    for (index, row) in rows.iter().enumerate() {
        if let Some(ms) = row.performance_duration_ms().filter(|&ms| ms > 0) {
            let root = disjoint_set_root(parents, index);
            if by_ide.contains_key(&root) {
                let sample = (row.timestamp, ms);
                let best = timings.entry(root).or_insert(sample);
                *best = (*best).min(sample);
            }
        }
    }
    for (ide, calls) in by_ide {
        if calls.len() == 1 {
            let project = *calls.iter().next().unwrap();
            if by_project[&project].len() == 1 && supported.contains(&(ide, project)) {
                parents[ide] = project;
                if rows[project]
                    .performance_duration_ms()
                    .is_none_or(|ms| ms <= 0)
                {
                    if let Some(&(_, ms)) = timings.get(&ide) {
                        rows[project].performance_timing =
                            Some(super::PerformanceTiming::Duration(ms));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn call() -> serde_json::Value {
        serde_json::json!({
            "type": "function_call", "sessionId": "original",
            "id": "01900000-0000-7000-8000-000000000000", "timestamp": 1720000000000_i64,
            "providerData": {
                "model": "demo", "messageId": "provider-message",
                "traceId": "trace", "conversationRequestId": "request", "stepSeq": 1,
                "usage": {"input_tokens": 100, "output_tokens": 20}
            }
        })
    }

    fn parse(rows: &[serde_json::Value]) -> Vec<UnifiedMessage> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("fork.jsonl");
        let lines = rows.iter().map(ToString::to_string).collect::<Vec<_>>();
        std::fs::write(&path, lines.join("\n")).unwrap();
        parse_codebuddy_file(&path)
    }

    #[test]
    fn codebuddy_forks_keep_new_calls_and_standalone_history() {
        for explicit in [false, true] {
            let mut copy = call();
            copy["id"] = "regenerated".into();
            copy["sessionId"] = if explicit {
                "branch".into()
            } else {
                serde_json::Value::Null
            };
            let mut next = copy.clone();
            next["providerData"]["messageId"] = "next".into();
            next["providerData"]["usage"]["input_tokens"] = 10.into();
            let branch = parse(&[copy, next]);
            assert_eq!(crate::merge_buddy_transcripts(branch.clone()).len(), 2);
            let original = parse(&[call()]);
            for sources in [[&original, &branch], [&branch, &original]] {
                let rows = crate::merge_buddy_transcripts(
                    sources.into_iter().flatten().cloned().collect(),
                );
                assert_eq!(rows.len(), 2);
                assert_eq!(rows.iter().map(|m| m.tokens.total()).sum::<i64>(), 150);
                assert!(rows
                    .iter()
                    .any(|m| m.session_id == "original" && m.tokens.total() == 120));
            }
        }
    }

    #[test]
    fn codebuddy_does_not_infer_copies_from_partial_or_conflicting_evidence() {
        for (field, value) in [
            ("/providerData/traceId", "other".into()),
            ("/providerData/conversationRequestId", " ".into()),
            ("/providerData/conversationRequestId", "other".into()),
            ("/providerData/stepSeq", 2.into()),
            ("/providerData/model", "other".into()),
            ("/providerData/messageId", "another".into()),
            ("/providerData/usage/output_tokens", 21.into()),
            ("/timestamp", 1720000000001_i64.into()),
            ("/timestamp", serde_json::Value::Null),
        ] {
            let mut copy = call();
            copy["sessionId"] = "branch".into();
            *copy.pointer_mut(field).unwrap() = value;
            assert_eq!(
                crate::merge_buddy_transcripts(parse(&[call(), copy])).len(),
                2,
                "{field}"
            );
        }
        let mut weak = call();
        weak["providerData"]["traceId"] = serde_json::Value::Null;
        let mut second = weak.clone();
        second["sessionId"] = "other".into();
        assert_eq!(
            crate::merge_buddy_transcripts(parse(&[weak, second])).len(),
            2
        );
    }

    #[test]
    fn codebuddy_preserves_first_session_observation_on_conflicting_usage() {
        let mut later = call();
        later["providerData"]["usage"] =
            serde_json::json!({"cache_creation_input_tokens": 40, "output_tokens": 20});
        let mut rows = parse(&[call()]);
        rows.extend(parse(&[later]));
        let merged = crate::merge_buddy_transcripts(rows);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].tokens.total(), 120);
    }

    #[test]
    fn codebuddy_overlapping_rows_link_the_fork_without_losing_cache_usage() {
        let mut copy = call();
        copy["sessionId"] = "branch".into();
        copy["id"] = "new-event".into();
        let mut split = call();
        split["providerData"]["traceId"] = serde_json::Value::Null;
        split["providerData"]["usage"] = serde_json::json!({
            "input_tokens": 60, "output_tokens": 20, "cache_creation_input_tokens": 40
        });
        let mut rows = parse(std::slice::from_ref(&copy));
        rows.extend(parse(&[call()]));
        rows.extend(parse(std::slice::from_ref(&split)));
        for group in [
            rows,
            parse(&[call(), split.clone(), copy.clone()]),
            parse(&[split, call(), copy]),
        ] {
            let kept = crate::merge_buddy_transcripts(group);
            assert_eq!(kept.len(), 1);
            assert_eq!(kept[0].session_id, "original");
            assert_eq!(kept[0].tokens.cache_write, 40);
        }
    }

    fn ide(agent: &str, at: &str) -> UnifiedMessage {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("demo.log");
        let usage = serde_json::json!({
            "inputTokens": 100, "outputTokens": 20, "totalTokens": 120,
            "cacheTokens": 40, "cachedMissTokens": 50, "cachedWriteTokens": 10
        });
        std::fs::write(
            &path,
            format!(
            "[{at}] [info] [AgentReporter] [{agent}] Agent execution successful with usage: {usage}"
        ),
        )
        .unwrap();
        parse_codebuddy_file(&path).pop().unwrap()
    }

    fn project(at: i64) -> serde_json::Value {
        let mut row = call();
        row["timestamp"] = at.into();
        row["providerData"]["usage"] = serde_json::json!({
            "prompt_tokens": 100, "completion_tokens": 20, "total_tokens": 120,
            "prompt_cache_hit_tokens": 40, "prompt_cache_write_tokens": 10,
            "completion_thinking_tokens": 5
        });
        row
    }

    #[test]
    fn codebuddy_keeps_the_project_call_with_mirrored_ide_sinks_and_a_fork() {
        let report = ide("trace", "2025/1/15 12:00:00.999");
        let mirror = ide("trace", "2025/1/15 12:00:00.990");
        for skew in [-2, 0, 1, 2] {
            let source = project(report.timestamp + skew);
            let mut copy = source.clone();
            copy["sessionId"] = "fork".into();
            copy["id"] = "regenerated".into();
            let mut rows = parse(&[source, copy]);
            let original = rows[0].clone();
            assert_eq!(original.tokens.input, 50);
            assert_eq!(original.tokens.reasoning, 5);
            rows.extend([report.clone(), mirror.clone()]);
            for _ in 0..2 {
                let merged = crate::merge_buddy_transcripts(rows.clone());
                assert_eq!(merged.len(), 1);
                assert_eq!(merged[0].session_id, "original");
                assert_eq!(merged[0].tokens, original.tokens);
                assert_eq!(merged[0].model_id, original.model_id);
                rows.reverse();
            }
        }
    }

    #[test]
    fn codebuddy_requires_an_unambiguous_settlement_with_matching_components() {
        let report = ide("trace", "2025/1/15 12:00:00.100");
        let source = project(report.timestamp);
        for (field, value) in [
            ("/timestamp", (report.timestamp + 3).into()),
            ("/timestamp", serde_json::Value::Null),
            ("/providerData/traceId", "different".into()),
            ("/providerData/usage/prompt_cache_hit_tokens", 39.into()),
            ("/providerData/usage/prompt_cache_write_tokens", 9.into()),
            ("/providerData/usage/total_tokens", 119.into()),
        ] {
            let mut row = source.clone();
            *row.pointer_mut(field).unwrap() = value;
            let mut rows = parse(&[row]);
            rows.push(report.clone());
            assert_eq!(crate::merge_buddy_transcripts(rows).len(), 2, "{field}");
        }
        let mut second = source.clone();
        second["providerData"]["messageId"] = "different".into();
        let mut rows = parse(&[source.clone(), second]);
        rows.push(report.clone());
        assert_eq!(crate::merge_buddy_transcripts(rows).len(), 3);

        let mut mixed = parse(&[source]);
        mixed.extend([report, ide("unrelated", "2025/1/15 12:00:00.100")]);
        let merged = crate::merge_buddy_transcripts(mixed);
        assert_eq!(merged.len(), 2);
        assert!(merged.iter().any(|row| row.session_id == "unrelated"));
    }

    #[test]
    fn codebuddy_rejects_a_match_from_a_discarded_conflicting_observation() {
        let report = ide("trace", "2025/1/15 12:00:00.100");
        let mut matched = project(report.timestamp);
        matched["providerData"]["usage"]["completion_thinking_tokens"] = 0.into();
        let mut conflict = matched.clone();
        conflict["providerData"]["traceId"] = "other".into();
        conflict["providerData"]["usage"]["prompt_tokens"] = 220.into();
        conflict["providerData"]["usage"]["total_tokens"] = 240.into();
        // File order still selects the first observation for a session key.
        // Only the 120-token winner can absorb the matching IDE record.
        for (first, second, expected) in [
            (&conflict, &matched, vec![240, 120]),
            (&matched, &conflict, vec![120]),
        ] {
            let mut rows = parse(std::slice::from_ref(first));
            rows.extend(parse(std::slice::from_ref(second)));
            rows.push(report.clone());
            let merged = crate::merge_buddy_transcripts(rows);
            assert_eq!(
                merged.iter().map(|m| m.tokens.total()).collect::<Vec<_>>(),
                expected
            );
        }

        for (field, value) in [
            ("/providerData/traceId", "other".into()),
            ("/providerData/model", "different-model".into()),
            ("/providerData/usage/prompt_cache_hit_tokens", 41.into()),
            ("/providerData/usage/completion_thinking_tokens", 4.into()),
            ("/timestamp", (report.timestamp + 1).into()),
        ] {
            // Only the discarded observation may provide a complete key.
            // A winner with its own valid settlement could match directly.
            let mut winner = matched.clone();
            winner["providerData"]["traceId"] = serde_json::Value::Null;
            *winner.pointer_mut(field).unwrap() = value;
            let mut rows = parse(&[winner]);
            rows.extend(parse(std::slice::from_ref(&matched)));
            rows.push(report.clone());
            assert_eq!(crate::merge_buddy_transcripts(rows).len(), 2, "{field}");
        }
    }

    #[test]
    fn codebuddy_uses_compatible_sibling_evidence_even_without_a_complete_key() {
        let report = ide("trace", "2025/1/15 12:00:00.100");
        let full = project(report.timestamp);
        for trace in [None, Some("trace"), Some("other")] {
            let mut partial = full.clone();
            partial["providerData"]["traceId"] = trace.into();
            partial["providerData"]["conversationRequestId"] = serde_json::Value::Null;
            partial["providerData"]["usage"]["total_tokens"] = serde_json::Value::Null;
            partial["providerData"]["usage"]["cachedMissTokens"] = 50.into();
            for partial_first in [true, false] {
                let (first, second) = if partial_first {
                    (&partial, &full)
                } else {
                    (&full, &partial)
                };
                let mut rows = parse(std::slice::from_ref(first));
                rows.extend(parse(std::slice::from_ref(second)));
                rows.push(report.clone());
                let conflict = trace == Some("other");
                assert_eq!(
                    crate::merge_buddy_transcripts(rows).len(),
                    if partial_first && conflict { 2 } else { 1 }
                );

                // Equal-sized observations in the same file keep the last row.
                let mut rows = parse(&[first.clone(), second.clone()]);
                rows.push(report.clone());
                assert_eq!(
                    crate::merge_buddy_transcripts(rows).len(),
                    if !partial_first && conflict { 2 } else { 1 }
                );
            }
        }
    }

    #[test]
    fn codebuddy_carries_one_ide_duration_without_changing_the_project_span() {
        use crate::sessions::PerformanceTiming;
        let report = ide("trace", "2025/1/15 12:00:00.100");
        let mut timed = report.clone();
        // A mirror may have the only timing anchor and no settlement signature.
        take_settlements(std::slice::from_mut(&mut timed));
        timed.performance_timing = Some(PerformanceTiming::Duration(1000));
        let mut source = parse(&[project(report.timestamp + 1)]).pop().unwrap();
        for (own, expected) in [(None, 1000), (Some(700), 700)] {
            source.performance_timing = own.map(PerformanceTiming::Duration);
            let mut rows = vec![source.clone(), report.clone(), timed.clone(), timed.clone()];
            for _ in 0..2 {
                let merged = crate::merge_buddy_transcripts(rows.clone());
                assert_eq!(merged.len(), 1);
                let kept = &merged[0];
                assert_eq!(kept.performance_duration_ms(), Some(expected));
                assert_eq!(kept.duration_ms, source.duration_ms);
                assert_eq!(kept.timestamp, source.timestamp);
                assert_eq!(kept.session_id, source.session_id);
                assert_eq!(kept.tokens, source.tokens);
                rows.reverse();
            }
        }
    }

    #[test]
    fn codebuddy_matches_logical_groups_instead_of_individual_files() {
        let report = ide("trace", "2025/1/15 12:00:00.100");
        let mut mirror = report.clone();
        // The other log sink has the native key but no raw total.
        take_settlements(std::slice::from_mut(&mut mirror));
        let source = project(report.timestamp);
        let mut partial = source.clone();
        partial["providerData"]["conversationRequestId"] = serde_json::Value::Null;
        let mut rows = parse(&[source.clone()]);
        rows.extend(parse(&[partial]));
        rows.extend([mirror, report.clone()]);
        let merged = crate::merge_buddy_transcripts(rows);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].session_id, "original");

        let mut other = source.clone();
        other["providerData"]["traceId"] = "other".into();
        let mut rows = parse(&[source]);
        rows.extend(parse(&[other]));
        rows.extend([report, ide("other", "2025/1/15 12:00:00.100")]);
        assert_eq!(crate::merge_buddy_transcripts(rows).len(), 3);
    }

    #[test]
    fn codebuddy_does_not_match_two_ide_executions_to_one_project_call() {
        let before = ide("trace", "2025/1/15 12:00:00.999");
        let after = ide("trace", "2025/1/15 12:00:01.001");
        let mut rows = parse(&[project(before.timestamp + 1)]);
        rows.extend([before, after]);
        assert_eq!(crate::merge_buddy_transcripts(rows).len(), 3);
    }

    #[test]
    fn parse_codebuddy_file_reads_message_usage() {
        let dir = tempfile::tempdir().unwrap();
        let project_dir = dir.path().join("projects").join("c-Users-alice-repo");
        std::fs::create_dir_all(&project_dir).unwrap();
        let path = project_dir.join("session-1.jsonl");
        std::fs::write(
            &path,
            r#"{"id":"assistant-1","timestamp":1780000000100,"type":"message","role":"assistant","status":"completed","sessionId":"session-1","cwd":"/Users/alice/repo","providerData":{"model":"glm-5.2","messageId":"msg-1"},"message":{"usage":{"input_tokens":24486,"output_tokens":3,"total_tokens":24489,"cache_read_input_tokens":14720}}}"#,
        )
        .unwrap();

        let messages = parse_codebuddy_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].client, "codebuddy");
        assert_eq!(messages[0].model_id, "glm-5.2");
        assert_eq!(messages[0].tokens.input, 9766);
        assert_eq!(messages[0].tokens.output, 3);
        assert_eq!(messages[0].tokens.cache_read, 14720);
        assert_eq!(messages[0].tokens.total(), 24489);
        assert_eq!(messages[0].workspace_label.as_deref(), Some("repo"));
    }

    #[test]
    fn parse_codebuddy_file_reads_function_call_usage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("session-2.jsonl");
        std::fs::write(
            &path,
            r#"{"id":"call-1","timestamp":1780000000100,"type":"function_call","sessionId":"session-2","providerData":{"requestModelId":"minimax-m3-pay","messageId":"msg-2","rawUsage":{"prompt_tokens":10,"completion_tokens":2,"prompt_cache_hit_tokens":3}}}"#,
        )
        .unwrap();

        let messages = parse_codebuddy_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "minimax-m3-pay");
        assert_eq!(messages[0].provider_id, "minimax");
        assert_eq!(messages[0].tokens.total(), 15);
    }

    #[test]
    fn parse_codebuddy_file_reads_extension_log_usage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ide-extension.log");
        std::fs::write(
            &path,
            r#"[2026/7/1 16:56:01.100] [Info] [CraftInvokableAgent] [agent-1]  Model prepared: Kimi-K2.7-Code (kimi-k2.7)
[2026/7/1 16:56:02.200] [Info] [AgentReporter] [agent-1]  Agent execution successful with usage: {"inputTokens":140732,"outputTokens":635,"totalTokens":141367,"cacheTokens":76032,"cachedWriteTokens":0,"cachedMissTokens":64700,"lastTokens":71051,"credit":10.38}"#,
        )
        .unwrap();

        let messages = parse_codebuddy_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "kimi-k2.7");
        assert_eq!(messages[0].tokens.total(), 141367);
        assert_eq!(
            messages[0].workspace_label.as_deref(),
            Some("ide-extension")
        );
    }

    #[test]
    fn parse_codebuddy_file_reads_vscode_extension_host_log_usage() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("vscode-extension.log");
        std::fs::write(
            &path,
            r#"2026-07-01 17:00:31.780 [info] [CraftInvokableAgent] [agent-2] Model prepared: GLM-5v-Turbo (glm-5v-turbo)
2026-07-01 17:00:59.790 [info] [AgentReporter] [agent-2] Agent execution successful with usage: {"inputTokens":32604,"outputTokens":557,"totalTokens":33161,"cacheTokens":20841,"cachedWriteTokens":0,"cachedMissTokens":11763,"lastTokens":18141,"credit":2.6}"#,
        )
        .unwrap();

        let messages = parse_codebuddy_file(&path);

        assert_eq!(messages.len(), 1);
        assert_eq!(messages[0].model_id, "glm-5v-turbo");
        assert_eq!(messages[0].tokens.input, 11763);
        assert_eq!(messages[0].tokens.output, 557);
        assert_eq!(messages[0].tokens.cache_read, 20841);
        assert_eq!(messages[0].tokens.total(), 33161);
    }
}
