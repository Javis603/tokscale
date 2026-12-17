//! CodeBuddy session parser.
//!
//! CodeBuddy persists CLI/WebUI usage as JSONL transcripts under
//! `~/.codebuddy/projects/<project-key>/*.jsonl`, and the IDE / VS Code
//! extension writes final agent usage into extension logs.

use super::UnifiedMessage;
use std::path::Path;

const DEFAULT_MODEL: &str = "codebuddy";

pub fn parse_codebuddy_file(path: &Path) -> Vec<UnifiedMessage> {
    if super::tencent_buddy::is_extension_log_source(path) {
        return super::tencent_buddy::parse_extension_log_file("codebuddy", DEFAULT_MODEL, path);
    }

    super::tencent_buddy::parse_jsonl_file("codebuddy", DEFAULT_MODEL, path)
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
