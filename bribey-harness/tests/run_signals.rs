//! What a run tells the model: failed-check detail, the repair signal, answers, and `ask_user`.
#![cfg(unix)]

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use bribey_core::model::{ModelError, ToolSpec};
use bribey_core::{Limits, Message, Model, Outcome, Reply};
use bribey_harness::{run_task, run_task_with, Contract, DenyAll, TaskSpec};
use serde_json::{json, Value};

/// Plays a script of actions (the last one repeats) and keeps what it was sent.
struct Script {
    actions: Vec<&'static str>,
    seen: Rc<RefCell<Vec<Message>>>,
    offered: Rc<RefCell<Vec<String>>>,
    next: usize,
}

impl Script {
    fn new(actions: &[&'static str]) -> Script {
        Script { actions: actions.to_vec(), seen: Default::default(), offered: Default::default(), next: 0 }
    }

    fn last_result(&self) -> String {
        self.seen.borrow().last().map(|m| m.content.clone()).unwrap_or_default()
    }
}

impl Model for Script {
    fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
        *self.seen.borrow_mut() = messages.to_vec();
        *self.offered.borrow_mut() = tools.iter().map(|t| t.name.clone()).collect();
        let text = self.actions[self.next.min(self.actions.len() - 1)].to_string();
        self.next += 1;
        Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
    }
}

const FINISH: &str = r#"{"tool":"finish","args":{}}"#;

/// A project with `x.txt` and a check script that logs each run outside the copy and then fails.
fn spec(name: &str, check: &str) -> (TaskSpec, PathBuf) {
    bribey_harness::verify::allow_unsandboxed();
    let root = std::env::temp_dir().join(format!("bribey-signals-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("a")).unwrap();
    fs::write(root.join("a/x.txt"), "old\n").unwrap();
    let spec = TaskSpec {
        goal: "change x".into(),
        source: root.join("a"),
        scratch: root.join("scratch"),
        contract: Contract { checks: vec![vec!["sh".into(), "-c".into(), check.into()]], allowed: vec!["x.txt".into()], require_change: true, ..Default::default() },
        limits: Limits { max_steps: 8, trace: true, ..Limits::default() },
        apply: false,
        allow_delete: false,
        ledger: Some(root.join("runs/ledger.jsonl")),
        run_id: "t".into(),
        provider: "t".into(),
        patch: None,
        check_timeout: Duration::from_secs(20),
        identity: Value::Null,
    };
    (spec, root)
}

#[test]
fn a_failed_check_tells_the_model_the_command_exit_code_and_first_failing_line() {
    let (spec, root) = spec("detail", "echo building; echo 'error: x is wrong'; echo more; exit 3");
    let mut model = Script::new(&[FINISH, r#"{"tool":"list","args":{}}"#]);
    let mut spec = spec;
    spec.limits.max_steps = 2;
    run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let told = model.seen.borrow().iter().find(|m| m.content.starts_with("Verification failed")).unwrap().content.clone();
    for part in ["check 1 of 1 failed", "command: sh -c", "exit code 3", "output:\nerror: x is wrong\nmore"] {
        assert!(told.contains(part), "no {part:?} in {told}");
    }
    let trace = fs::read_to_string(root.join("runs/t/trace.jsonl")).unwrap();
    let first: Value = serde_json::from_str(trace.lines().next().unwrap()).unwrap();
    assert!(told.contains(first["detail"].as_str().unwrap()), "{trace}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_early_error_in_long_output_is_the_one_shown() {
    let (mut spec, root) = spec("early", "echo 'error: FIRST'; yes padding | head -c 6000; exit 1");
    spec.limits.max_steps = 2;
    let mut model = Script::new(&[FINISH, r#"{"tool":"list","args":{}}"#]);
    run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let all: String = model.seen.borrow().iter().skip(2).map(|m| m.content.clone()).collect();
    assert!(all.contains("output:\nerror: FIRST"), "{all}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn long_output_is_cut_with_a_note_and_protected_text_never_reaches_the_model_or_trace() {
    let (mut spec, root) = spec("redact", "echo error; cat hidden.txt; head -c 3000 /dev/zero | tr '\\0' a; exit 1");
    fs::write(root.join("a/hidden.txt"), "SECRET-ACCEPTANCE-VALUE\n").unwrap();
    spec.contract.protected = vec!["hidden.txt".into()];
    spec.limits.max_steps = 2;
    let mut model = Script::new(&[FINISH, r#"{"tool":"list","args":{}}"#]);
    run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let all: String = model.seen.borrow().iter().skip(2).map(|m| m.content.clone()).collect();
    assert!(all.contains("[truncated: output cut at 2000 bytes]") && all.contains("[protected line]"), "{all}");
    assert!(!all.contains("SECRET-ACCEPTANCE") && !all.contains("hidden.txt"), "{all}");
    let trace = fs::read_to_string(root.join("runs/t/trace.jsonl")).unwrap();
    assert!(!trace.contains("SECRET-ACCEPTANCE"), "{trace}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_protected_line_cut_in_half_by_the_output_tail_is_not_shown() {
    // The tail starts inside the secret line.
    let (mut spec, root) = spec("half", "cat hidden.txt; head -c 15980 /dev/zero | tr '\\0' a; echo; echo 'error: red'; exit 1");
    fs::write(root.join("a/hidden.txt"), "SECRET-ACCEPTANCE-VALUE-0123456789\n").unwrap();
    spec.contract.protected = vec!["hidden.txt".into()];
    spec.limits.max_steps = 2;
    let mut model = Script::new(&[FINISH, r#"{"tool":"list","args":{}}"#]);
    run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let all: String = model.seen.borrow().iter().skip(2).map(|m| m.content.clone()).collect();
    assert!(all.contains("error: red") && all.contains("earlier output omitted"), "{all}");
    assert!(!all.contains("0123456789"), "{all}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn three_finishes_with_no_edit_stop_the_run_and_the_check_runs_once() {
    let (mut spec, root) = spec("strikes", "");
    // `target/` is not part of the snapshot, so the counter is not an edit.
    spec.contract.checks[0][2] = "mkdir -p target; echo >> target/n; echo 'error: red'; echo runs $(wc -l < target/n); exit 1".into();
    let mut model = Script::new(&[FINISH]);
    let report = run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    assert_eq!(report.outcome, Outcome::NotDone("no repair after 3 failed checks".into()));
    assert_eq!(report.kernel.model_calls, 3);
    assert_eq!(model.last_result(), "Verification failed: edit before finishing: error: red\nFix it, then call finish again.");
    assert!(report.checks[0].output.contains("runs 1"), "{}", report.checks[0].output);
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_edit_after_a_failed_check_runs_the_checks_again() {
    let (spec, root) = spec("repair", "grep -q new x.txt");
    let mut model = Script::new(&[FINISH, FINISH, r#"{"tool":"edit","args":{"path":"x.txt","old":"old","new":"new"}}"#, FINISH]);
    let report = run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    assert_eq!((report.outcome, report.kernel.model_calls), (Outcome::Done, 4));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn an_answer_run_accepts_finish_without_edits_and_keeps_the_message() {
    let (mut spec, root) = spec("answer", "true");
    spec.contract.require_change = false;
    let mut model = Script::new(&[r#"{"tool":"finish","args":{"message":"x holds old"}}"#]);
    let report = run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    assert!(report.outcome.is_success(), "{:?}", report.outcome);
    assert_eq!(report.kernel.message.as_deref(), Some("x holds old"));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn the_no_change_refusal_says_what_to_edit_and_how_to_retry() {
    let (mut spec, root) = spec("nochange", "true");
    spec.limits.max_steps = 2;
    let mut model = Script::new(&[FINISH, r#"{"tool":"list","args":{}}"#]);
    run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let told: String = model.seen.borrow().iter().map(|m| m.content.clone()).collect();
    assert!(told.contains("editable: x.txt") && told.contains("call finish again"), "{told}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn ask_user_is_offered_only_with_someone_to_ask() {
    const ASK: &str = r#"{"tool":"ask_user","args":{"question":"which?","choices":["red","blue"]}}"#;
    let (mut spec, root) = spec("ask", "true");
    spec.limits.max_steps = 2;
    let mut alone = Script::new(&[ASK, r#"{"tool":"list","args":{}}"#]);
    let report = run_task(&spec, &mut alone, &[], &mut DenyAll).unwrap();
    assert!(!alone.offered.borrow().contains(&"ask_user".to_string()), "{:?}", alone.offered);
    let told: String = alone.seen.borrow().iter().map(|m| m.content.clone()).collect();
    assert!(told.contains("no user is available in this run; choose the most reasonable option and state the assumption in finish"), "{told}");
    assert_eq!(report.kernel.tool_errors, 0);

    let mut asked = Script::new(&[ASK, r#"{"tool":"list","args":{}}"#]);
    let questions = Rc::new(RefCell::new(Vec::new()));
    let kept = questions.clone();
    let ask = Box::new(move |q: &str| {
        kept.borrow_mut().push(q.to_string());
        Some("2\n".to_string())
    });
    run_task_with(&spec, &mut asked, &[], &mut DenyAll, None, Some(ask)).unwrap();
    assert!(asked.offered.borrow().contains(&"ask_user".to_string()));
    assert_eq!(*questions.borrow(), ["which?\n  1. red\n  2. blue"]);
    let told: String = asked.seen.borrow().iter().map(|m| m.content.clone()).collect();
    assert!(told.contains("Result of ask_user: blue"), "{told}");
    assert_eq!(json!(asked.offered.borrow().iter().filter(|n| *n == "ask_user").count()), json!(1));
    let _ = fs::remove_dir_all(root);
}

#[test]
fn a_protected_line_cut_by_the_head_limit_with_no_newline_is_not_shown() {
    // The secret starts inside the first 1000 bytes and has no newline before the cut: no partial line may reach the model.
    let (mut spec, root) = spec("headcut", "head -c 990 /dev/zero | tr '\\0' a; printf 'SECRET-ACCEPTANCE-VALUE-0123456789'; head -c 3000 /dev/zero | tr '\\0' b; exit 1");
    fs::write(root.join("a/hidden.txt"), "SECRET-ACCEPTANCE-VALUE-0123456789\n").unwrap();
    spec.contract.protected = vec!["hidden.txt".into()];
    spec.limits.max_steps = 2;
    let mut model = Script::new(&[FINISH, r#"{"tool":"list","args":{}}"#]);
    run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let all: String = model.seen.borrow().iter().skip(2).map(|m| m.content.clone()).collect();
    assert!(!all.contains("SECRET"), "{all}");
    let _ = fs::remove_dir_all(root);
}

#[test]
fn interrupted_edits_restore_in_fresh_stage_and_refuse_drift() {
    struct Disk(PathBuf);
    impl bribey_harness::checkpoint::Store for Disk {
        fn load(&self) -> Result<Option<Value>, String> {
            Ok(fs::read(&self.0).ok().map(|bytes| serde_json::from_slice(&bytes).unwrap()))
        }
        fn save(&self, state: &Value) -> Result<(), String> {
            fs::write(&self.0, state.to_string()).map_err(|e| e.to_string())
        }
    }
    let (mut task, root) = spec("restore", "grep -q new x.txt");
    let run = |task: &TaskSpec, model: &mut Script| {
        bribey_harness::run::run_task_limited(task, model, &[], &mut DenyAll, None, None, None, Some(Box::new(Disk(root.join("state")))))
    };
    task.limits.max_steps = 1;
    let mut first = Script::new(&[r#"{"tool":"edit","args":{"path":"x.txt","old":"old","new":"new"}}"#]);
    assert!(!run(&task, &mut first).unwrap().outcome.is_success());
    task.run_id = "second".into();
    task.limits.max_steps = 4;
    let mut second = Script::new(&[FINISH]);
    let report = run(&task, &mut second).unwrap();
    assert_eq!(report.outcome, Outcome::Done);
    assert_eq!(report.fresh_pass, Some(true));
    assert_eq!(fs::read_to_string(task.source.join("x.txt")).unwrap(), "old\n");
    fs::write(task.source.join("x.txt"), "drift").unwrap();
    assert!(run(&task, &mut second).err().unwrap().contains("mismatch"));
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn missing_read_suggests_only_visible_paths() {
    let (mut task, root) = spec("locate", "true");
    fs::create_dir(task.source.join("private")).unwrap();
    fs::write(task.source.join("private/x.txt"), "hidden").unwrap();
    task.contract.protected.push("private".into());
    task.limits.max_steps = 2;
    let mut model = Script::new(&[r#"{"tool":"read","args":{"path":"wrong/x.txt"}}"#, FINISH]);
    run_task(&task, &mut model, &[], &mut DenyAll).unwrap();
    let msg = model.last_result();
    assert!(msg.contains("matches") && msg.contains("x.txt") && !msg.contains("private"), "{msg}");
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn weakening_an_inline_rust_test_cannot_prove_the_fix() {
    let (mut spec, root) = spec("inline", "grep -q 'assert!(true)' lib.rs");
    spec.contract.allowed = vec!["lib.rs".into()];
    spec.apply = true;
    let original = "#[cfg(test)] mod tests { #[test] fn contract() { assert!(false); } }";
    fs::write(spec.source.join("lib.rs"), original).unwrap();
    let mut model = Script::new(&[r#"{"tool":"edit","args":{"path":"lib.rs","old":"assert!(false)","new":"assert!(true)"}}"#, FINISH]);
    let report = run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    assert!(report.tests_required && report.test_changes.contains_key("lib.rs"), "{:?}", report.outcome);
    assert!(!report.outcome.is_success());
    assert_eq!(fs::read_to_string(spec.source.join("lib.rs")).unwrap(), original);
    fs::remove_dir_all(root).unwrap();
}
