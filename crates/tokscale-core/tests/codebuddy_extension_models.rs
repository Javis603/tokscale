use serde_json::{json, Value};
use std::{fs, path::Path};
use tokscale_core::{parse_local_clients, LocalParseOptions};

const DEEPSEEK: &str = "deepseek-v4.1-flash";
const KIMI: &str = "kimi-k3.1-pro";

// (trace ID, model on the message, output tokens, model prepared in the log)
type Call<'a> = (&'a str, Option<&'a str>, i64, Option<&'a str>);

fn run(calls: &[Call<'_>]) -> Vec<(String, i64)> {
    run_with(calls, |_| {})
}

fn run_with(calls: &[Call<'_>], adjust: impl FnOnce(&Path)) -> Vec<(String, i64)> {
    let home = tempfile::tempdir().unwrap();
    let root = home.path().join("AppData/Local/CodeBuddyExtension");
    let conversation = root.join("Data/install/VSCode/editor/history/workspace/conversation");
    let messages = conversation.join("messages");
    let logs = root.join("Logs/VSCode/editor");
    fs::create_dir_all(&messages).unwrap();
    fs::create_dir_all(&logs).unwrap();
    let mut requests = Vec::new();
    let mut log = String::new();
    for (i, &(trace, model, output, prepared)) in calls.iter().enumerate() {
        let id = format!("assistant-{i}");
        let extra = json!({"traceId": trace, "modelId": model});
        let usage =
            json!({"inputTokens": 100, "outputTokens": output, "totalTokens": 100 + output});
        fs::write(messages.join("user.json"), r#"{"id":"user","role":"user"}"#).unwrap();
        requests
            .push(json!({"id": format!("request-{i}"), "messages": ["user", id], "usage": usage}));
        let extra = if i % 2 == 0 {
            Value::String(extra.to_string())
        } else {
            extra
        };
        fs::write(
            messages.join(format!("{id}.json")),
            json!({"id":id,"role":"assistant","extra":extra}).to_string(),
        )
        .unwrap();
        if let Some(model) = prepared {
            log.push_str(&format!("[2026/07/01 10:{i:02}:00.000] [Info] [CraftInvokableAgent] [{trace}] Model prepared: Example ({model})\n"));
        }
        log.push_str(&format!("[2026/07/01 10:{i:02}:01.000] [Info] [AgentReporter] [{trace}] Agent execution successful with usage: {usage}\n"));
    }
    fs::write(
        conversation.join("index.json"),
        json!({"requests": requests}).to_string(),
    )
    .unwrap();
    fs::write(logs.join("ide-extension.log"), log).unwrap();
    adjust(&root);
    read(home.path())
}

fn read(home: &Path) -> Vec<(String, i64)> {
    let result = parse_local_clients(LocalParseOptions {
        home_dir: Some(home.to_string_lossy().into_owned()),
        use_env_roots: false,
        clients: Some(vec!["codebuddy".to_string()]),
        ..Default::default()
    })
    .unwrap();
    result
        .messages
        .into_iter()
        .map(|m| (m.model_id.to_string(), m.input + m.output))
        .collect()
}

#[test]
fn recovers_model_without_a_preparation() {
    assert_eq!(
        run(&[("a", Some(DEEPSEEK), 20, None)]),
        [(DEEPSEEK.into(), 120)]
    );
}

#[test]
fn mixed_requests_use_their_own_model_even_on_a_reused_trace() {
    assert_eq!(
        run(&[
            ("a", Some(DEEPSEEK), 20, Some(DEEPSEEK)),
            ("a", Some(KIMI), 7, None)
        ]),
        [(DEEPSEEK.into(), 120), (KIMI.into(), 107)]
    );
}

#[test]
fn missing_and_ambiguous_evidence_do_not_guess_a_model() {
    assert_eq!(
        run(&[
            ("a", None, 2, None),
            ("b", Some(KIMI), 3, None),
            ("b", Some(DEEPSEEK), 3, None)
        ]),
        [
            ("codebuddy".into(), 102),
            ("codebuddy".into(), 103),
            ("codebuddy".into(), 103)
        ]
    );
}

#[test]
fn preparation_for_this_execution_wins() {
    assert_eq!(
        run(&[("a", Some(KIMI), 20, Some(DEEPSEEK))]),
        [(DEEPSEEK.into(), 120)]
    );
}

#[test]
fn one_request_cannot_explain_two_distinct_settlements_in_different_logs() {
    let result = run_with(&[("a", Some(DEEPSEEK), 20, None)], |root| {
        let logs = root.join("Logs/VSCode/editor");
        let copy = fs::read_to_string(logs.join("ide-extension.log"))
            .unwrap()
            .replace("10:00:01", "10:02:01");
        fs::write(logs.join("other.log"), copy).unwrap();
    });
    assert_eq!(
        result,
        [("codebuddy".into(), 120), ("codebuddy".into(), 120)]
    );
}

#[test]
fn a_mirrored_settlement_is_one_event() {
    let result = run_with(&[("a", Some(DEEPSEEK), 20, None)], |root| {
        let logs = root.join("Logs/VSCode/editor");
        fs::copy(logs.join("ide-extension.log"), logs.join("other.log")).unwrap();
    });
    assert_eq!(result, [(DEEPSEEK.into(), 120)]);
}

#[test]
fn editor_present_in_multiple_installs_is_not_identifiable_from_the_log() {
    let result = run_with(&[("a", Some(DEEPSEEK), 20, None)], |root| {
        fs::create_dir_all(root.join("Data/other-install/VSCode/editor/history")).unwrap();
    });
    assert_eq!(result, [("codebuddy".into(), 120)]);
}
