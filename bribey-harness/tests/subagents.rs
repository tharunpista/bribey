//! A coding run that delegates: real staging, rules, tools, audit and checks; only the models are scripted.

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bribey_core::{Limits, Message, Model, ModelError, Reply, ToolCall, ToolSpec};
use bribey_harness::subagents::{totals, Subagents};
use bribey_harness::{run_task_with, Contract, DenyAll, TaskSpec};
use serde_json::{json, Value};

fn reply(text: &str, tool_call: Option<(&str, Value)>) -> Reply {
    let tool_call = tool_call.map(|(name, args)| ToolCall { name: name.into(), args });
    Reply { text: text.into(), tool_call, cached_prompt_tokens: None, prompt_tokens: Some(100), completion_tokens: Some(20), cost_usd: Some(0.5) }
}

/// Delegates two jobs, then creates a file and finishes. Keeps what it was sent.
struct Lead(Arc<Mutex<Vec<String>>>);
impl Model for Lead {
    fn supports_tools(&self) -> bool {
        true
    }
    fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
        let mut seen = self.0.lock().unwrap();
        seen.push(messages.last().unwrap().content.clone());
        assert_eq!(tools.iter().filter(|t| t.name == "task").count(), 1);
        Ok(match seen.len() {
            1 => reply("", Some(("task", json!({"jobs": [{"prompt": "first"}, {"prompt": "second"}]})))),
            2 => reply("", Some(("write", json!({"path": "new.txt", "content": "ok"})))),
            _ => reply("", Some(("finish", json!({})))),
        })
    }
}

/// Reads the hidden file, then answers with what it got back, padded past the lead's usual 4000-byte cut.
struct Sub;
impl Model for Sub {
    fn supports_tools(&self) -> bool {
        true
    }
    fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
        if messages.len() == 2 {
            return Ok(reply("", Some(("read", json!({"path": "secret/key.txt"})))));
        }
        let answer = format!("{}|{}|{}", messages[1].content, messages.last().unwrap().content, "x".repeat(3500));
        Ok(reply(&answer, None))
    }
}

#[test]
fn a_run_delegates_and_subagents_see_no_more_than_the_lead() {
    bribey_harness::verify::allow_unsandboxed();
    let base = std::env::temp_dir().join(format!("bribey-sub-run-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let src = base.join("src");
    fs::create_dir_all(src.join("secret")).unwrap();
    fs::create_dir_all(src.join(".bribey")).unwrap();
    fs::write(src.join("secret/key.txt"), "HIDDENVALUE\n").unwrap();
    fs::write(src.join(".bribey/permissions.toml"), "[[rule]]\naction = \"read\"\npattern = \"secret/**\"\neffect = \"deny\"\n").unwrap();
    let spec = TaskSpec {
        goal: "look, then create new.txt".into(),
        source: src,
        contract: Contract { checks: vec![vec!["true".into()]], allowed: vec!["new.txt".into()], protected: vec![], require_change: true, allow_new_files: true },
        apply: false,
        limits: Limits { max_steps: 6, ..Limits::default() },
        check_timeout: Duration::from_secs(30),
        scratch: base.join("scratch"),
        ledger: Some(base.join("runs/ledger.jsonl")),
        run_id: "run".into(),
        allow_delete: false,
        patch: None,
        provider: "scripted".into(),
        identity: json!({}),
    };
    let seen = Arc::new(Mutex::new(Vec::new()));
    let subagents = Subagents { max_jobs: 2, parallel: 3, model: Box::new(|| Box::new(Sub)) };
    let report = run_task_with(&spec, &mut Lead(seen.clone()), &[], &mut DenyAll, Some(subagents), None).unwrap();

    assert!(report.outcome.is_success(), "{:?}", report.outcome);
    let result = seen.lock().unwrap()[1].clone();
    assert!(result.contains("Job 1:\nfirst|") && result.contains("Job 2:\nsecond|"), "{result}");
    assert!(result.matches(&"x".repeat(3500)).count() == 2, "an answer was cut from the lead's view");
    assert!(result.contains("Tool error: permission denied") && !result.contains("HIDDENVALUE"), "{result}");

    let (each, all) = totals(&report.subagents, "m");
    assert_eq!(report.subagents.iter().map(|s| (s.id.as_str(), s.steps)).collect::<Vec<_>>(), [("run-s1", 1), ("run-s2", 1)]);
    assert_eq!((each.len(), all.usd), (2, 2.0));
    // The lead's own counts do not include the subagents'.
    assert_eq!(report.kernel.cost_usd, Some(1.5));
    let ledger = fs::read_to_string(base.join("runs/ledger.jsonl")).unwrap();
    assert_eq!(ledger.matches("\"event\":\"subagent\"").count(), 2);
    let _ = fs::remove_dir_all(&base);
}
