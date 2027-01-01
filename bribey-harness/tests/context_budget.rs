//! A 4096-token window: no request may be larger than what the window holds. The model is the only fake; the
//! tools are the gated ones a real run sends, so the system prompt has its real size.

use std::fs;
use std::time::Duration;

use bribey_core::kernel::estimate;
use bribey_core::{Limits, Message, Model, ModelError, Outcome, Reply, ToolSpec};
use bribey_harness::{run_task, Contract, DenyAll, TaskReport, TaskSpec};
use serde_json::json;

const WINDOW: usize = 4096;

/// (estimated prompt tokens, output cap, message lengths) of one call.
type Call = (usize, u32, Vec<usize>);

/// Replies in order, cut at the output cap like a real model. Refuses what llama.cpp would refuse.
struct Window {
    script: Vec<String>,
    calls: Vec<Call>,
}

impl Model for Window {
    fn complete(&mut self, messages: &[Message], _: &[ToolSpec], max: u32) -> Result<Reply, ModelError> {
        let prompt: usize = messages.iter().map(|m| estimate(&m.content)).sum();
        self.calls.push((prompt, max, messages.iter().map(|m| m.content.len()).collect()));
        if prompt + max as usize > WINDOW {
            return Err(ModelError::other(format!("over the window: {prompt} + {max}")));
        }
        if self.script.is_empty() {
            return Err(ModelError::other("script exhausted"));
        }
        let mut text = self.script.remove(0);
        let cap = max as usize * 3;
        let tokens = if text.len() > cap {
            text.truncate(cap);
            max as usize
        } else {
            text.len() / 3
        };
        Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: Some(prompt as u64), completion_tokens: Some(tokens as u64), cost_usd: None })
    }
}

fn call(tool: &str, args: serde_json::Value) -> String {
    json!({"tool": tool, "args": args}).to_string()
}

fn run(name: &str, notes: Option<&str>, goal: &str, script: Vec<String>) -> (TaskReport, Vec<Call>) {
    bribey_harness::verify::allow_unsandboxed();
    let root = std::env::temp_dir().join(format!("bribey-window-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("src")).unwrap();
    fs::write(root.join("src/big.txt"), "a line of the big file\n".repeat(600)).unwrap();
    if let Some(n) = notes {
        fs::write(root.join("src/BRIBEY.md"), n).unwrap();
    }
    let spec = TaskSpec {
        goal: goal.into(),
        source: root.join("src"),
        contract: Contract { checks: vec![vec!["true".into()]], allowed: vec!["index.html".into()], protected: vec![], require_change: true, allow_new_files: true },
        apply: false,
        limits: Limits { context_tokens: Some(WINDOW), ..Limits::default() },
        check_timeout: Duration::from_secs(60),
        scratch: root.join("scratch"),
        ledger: None,
        run_id: "test".into(),
        allow_delete: false,
        patch: None,
        provider: "scripted".into(),
        identity: json!({"access": "test"}),
    };
    let mut model = Window { script, calls: Vec::new() };
    let report = run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let _ = fs::remove_dir_all(&root);
    for (i, (prompt, max, _)) in model.calls.iter().enumerate() {
        eprintln!("{name} call {}: prompt ~{prompt} + reply cap {max} = {} of {WINDOW}", i + 1, prompt + *max as usize);
        assert!(prompt + *max as usize <= WINDOW);
    }
    (report, model.calls)
}

/// The measured failure: prose, then a file too large for one reply, twice. Before the fix the third request did
/// not fit the window.
#[test]
fn replies_cut_at_the_cap_do_not_fill_the_window() {
    let huge = format!("I'll create the file directly.{}", call("write", json!({"path": "index.html", "content": "<p>row</p>\n".repeat(1500)})));
    let small = format!("I'll write a smaller one.\n{}", call("write", json!({"path": "index.html", "content": "<p>ok</p>"})));
    let (report, calls) = run("cut", None, "make index.html", vec![huge.clone(), huge, small, call("finish", json!({}))]);
    assert_eq!(report.outcome, Outcome::Done);
    assert_eq!((report.kernel.model_calls, report.kernel.invalid_actions), (4, 2));
    assert!(calls[0].1 > 3000, "the reply may use the room the prompt leaves: {}", calls[0].1);
    // system, goal, then the stub of the first cut reply.
    assert!(calls[1].2[2] < 300, "{:?}", calls[1].2);
}

#[test]
fn a_large_write_and_large_results_are_cut_to_fit_and_the_run_completes() {
    let mut script = vec![call("write", json!({"path": "index.html", "content": "<p>row</p>\n".repeat(650)}))];
    script.extend((0..5).map(|i| call("read", json!({"path": "big.txt", "offset": i + 1}))));
    script.push(call("finish", json!({})));
    let (report, calls) = run("large", None, "make index.html", script);
    assert_eq!(report.outcome, Outcome::Done);
    assert_eq!(report.kernel.model_calls, 7);
    assert!(report.kernel.observations_cut > 0);
    // The newest result keeps more than a stub.
    assert!(*calls[6].2.last().unwrap() > 1000, "{:?}", calls[6].2);
}

#[test]
fn large_project_notes_are_capped_to_the_window() {
    let write = call("write", json!({"path": "index.html", "content": "x"}));
    let (report, _) = run("notes", Some(&"a rule of the project\n".repeat(1200)), "make index.html", vec![write, call("finish", json!({}))]);
    assert_eq!(report.outcome, Outcome::Done);
}

#[test]
fn a_goal_that_cannot_fit_stops_before_any_call_and_says_why() {
    let (report, calls) = run("goal", None, &"word ".repeat(1500), vec![]);
    assert!(calls.is_empty());
    assert_eq!(report.kernel.model_calls, 0);
    match report.outcome {
        Outcome::NotDone(why) => assert!(why.starts_with("not sent: ") && why.contains("system and tools ") && why.contains("goal and notes "), "{why}"),
        other => panic!("{other:?}"),
    }
}
