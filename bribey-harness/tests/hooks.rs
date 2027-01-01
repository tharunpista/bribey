//! Lifecycle hooks, through `run_task`. Linux only: hook execution needs the sandbox.
#![cfg(target_os = "linux")]

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use bribey_core::model::{ModelError, ToolSpec};
use bribey_core::{Limits, Message, Model, Outcome, Reply};
use bribey_harness::hooks::{load, pending, trust};
use bribey_harness::{run_task, Contract, DenyAll, TaskReport, TaskSpec};
use serde_json::{json, Value};

const WRITE: &str = r#"{"tool":"write","args":{"path":"made.txt","content":"new"}}"#;
const FINISH: &str = r#"{"tool":"finish","args":{}}"#;

/// Replays its lines, repeating the last; keeps the last request.
struct Script(Vec<String>, Vec<Message>);

impl Model for Script {
    fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
        self.1 = messages.to_vec();
        let text = if self.0.len() > 1 { self.0.remove(0) } else { self.0[0].clone() };
        Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
    }
}

fn hook(event: &str, on: &str, argv: &[&str], extra: &str) -> String {
    format!("[[hook]]\nevent = \"{event}\"\nmatch = \"{on}\"\nargv = {}\n{extra}\n", serde_json::to_string(argv).unwrap())
}

fn sh(event: &str, on: &str, script: &str) -> String {
    hook(event, on, &["sh", "-c", script], "")
}

struct Ran {
    report: TaskReport,
    seen: Vec<Message>,
    root: PathBuf,
}

impl Ran {
    fn text(&self) -> String {
        self.seen.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n")
    }
    fn lines(&self, file: &str) -> Vec<Value> {
        let text = fs::read_to_string(self.root.join("runs").join(file)).unwrap_or_default();
        text.lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }
}

/// The test binary's runs share one settings folder, so grants take turns.
fn grant(project: &Path, home: &Path) {
    static LOCK: Mutex<()> = Mutex::new(());
    let _turn = LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let found = pending(project, home).unwrap().expect("hooks to trust");
    trust(home, &found).unwrap();
}

fn run(name: &str, settings: &str, trusted: bool, script: &[&str]) -> Ran {
    run_with(name, settings, trusted, &[], script)
}

fn run_with(name: &str, settings: &str, trusted: bool, files: &[(&str, &str)], script: &[&str]) -> Ran {
    let root = std::env::temp_dir().join(format!("bribey-hooks-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let source = root.join("a");
    fs::create_dir_all(source.join(".bribey")).unwrap();
    fs::write(source.join("hidden_test.py"), "assert answer() == 41414141\n").unwrap();
    fs::write(source.join(".bribey/settings.toml"), settings).unwrap();
    for (path, text) in files {
        fs::write(source.join(path), text).unwrap();
    }
    if trusted {
        grant(&source, &bribey_harness::permission::home().unwrap());
    }
    let spec = TaskSpec {
        goal: "g".into(),
        source,
        scratch: root.join("scratch"),
        contract: Contract {
            checks: vec![vec!["true".into()]],
            allowed: vec!["made.txt".into()],
            protected: vec!["hidden_test.py".into()],
            allow_new_files: true,
            ..Default::default()
        },
        limits: Limits { max_steps: 8, trace: true, ..Limits::default() },
        apply: false,
        allow_delete: false,
        ledger: Some(root.join("runs/ledger.jsonl")),
        run_id: "r1".into(),
        provider: "t".into(),
        patch: None,
        check_timeout: Duration::from_secs(20),
        identity: Value::Null,
    };
    let mut model = Script(script.iter().map(|s| s.to_string()).collect(), vec![]);
    let report = run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    Ran { report, seen: model.1, root }
}

#[test]
fn a_pre_tool_block_stops_the_tool_and_shows_one_reason_line() {
    let r = run("block", &sh("pre_tool", "write", "echo no writes; echo SECOND-LINE; exit 2"), true, &[WRITE, FINISH]);
    assert!(r.text().contains("HOOK_BLOCKED: no writes") && !r.text().contains("SECOND-LINE"), "{}", r.text());
    assert!(r.report.manifest.is_empty() && r.report.kernel.tool_errors == 1);
    let log = r.lines("r1/hooks.jsonl");
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!((&log[0]["event"], &log[0]["tool"], &log[0]["exit"], &log[0]["blocked"]), (&json!("pre_tool"), &json!("write"), &json!(2), &json!(true)));
    assert!(log[0]["ms"].is_u64() && !log[0].to_string().contains("no writes"));
    assert!(!fs::read_to_string(r.root.join("runs/r1/trace.jsonl")).unwrap().contains("SECOND-LINE"));
}

#[test]
fn a_pre_tool_hook_that_times_out_or_crashes_fails_closed() {
    for (name, settings) in [
        ("slow", hook("pre_tool", "*", &["sleep", "30"], "timeout_secs = 1")),
        ("crash", sh("pre_tool", "*", "echo LEAK; exit 7")),
        ("missing", hook("pre_tool", "*", &["/no/such/hook"], "")),
    ] {
        let started = Instant::now();
        let r = run(name, &settings, true, &[WRITE, FINISH]);
        assert!(started.elapsed() < Duration::from_secs(15), "{name}");
        assert!(r.report.manifest.is_empty() && r.report.kernel.tool_errors == 1, "{name}: {}", r.text());
        assert!(!r.text().contains("LEAK"));
        // The user is told.
        assert!(r.lines("ledger.jsonl").iter().any(|l| l["event"] == "hook_error"), "{name}");
    }
}

#[test]
fn a_hook_argv_is_not_expanded_by_any_shell() {
    let argv = ["python3", "-c", "import sys; print(' '.join(sys.argv[1:])); sys.exit(2)", "$HOME", "a;b", "*"];
    let r = run("argv", &hook("pre_tool", "write", &argv, ""), true, &[WRITE, FINISH]);
    assert!(r.text().contains("HOOK_BLOCKED: $HOME a;b *"), "{}", r.text());
}

#[test]
fn an_untrusted_project_hook_does_not_run() {
    let r = run("untrusted", &sh("pre_tool", "*", "exit 2"), false, &[WRITE, FINISH]);
    assert!(r.report.manifest.contains_key("made.txt") && r.report.kernel.tool_errors == 0, "{}", r.text());
    assert!(r.lines("r1/hooks.jsonl").is_empty());
    assert!(r.lines("ledger.jsonl").iter().any(|l| l["event"] == "hook_error" && l["error"].as_str().unwrap().contains("untrusted")));
}

#[test]
fn a_stop_hook_keeps_the_run_going_and_the_fourth_finish_ends_it() {
    let r = run("stop", &sh("stop", "*", "echo tests missing; exit 2"), true, &[FINISH]);
    assert_eq!(r.report.outcome, Outcome::NotDone("stop hook refused 3 times".into()));
    assert_eq!(r.report.kernel.model_calls, 4);
    assert!(r.text().contains("HOOK_BLOCKED: tests missing"));
    assert_eq!(r.lines("r1/hooks.jsonl").iter().filter(|l| l["blocked"] == true).count(), 3);
    // A stop hook that accepts lets the run end normally; one that breaks does not.
    let ok = run("stop-ok", &sh("stop", "*", "exit 0"), true, &[WRITE, FINISH]);
    assert_eq!(ok.report.outcome, Outcome::Done);
    let broken = run("stop-broken", &sh("stop", "*", "exit 1"), true, &[WRITE, FINISH]);
    assert!(matches!(broken.report.outcome, Outcome::Blocked(_)), "{:?}", broken.report.outcome);
}

#[test]
fn hooks_get_fixed_json_and_their_output_is_cut_redacted_and_added_once() {
    let settings = sh("session_start", "*", "echo START-NOTE; cat hidden_test.py; echo \"SECRET=${CARGO_PKG_NAME:-none}\"")
        + &sh("post_tool", "write", "cat hidden_test.py; cat; head -c 900 /dev/zero | tr '\\0' z; exit 2");
    let big = json!({"tool": "write", "args": {"path": "made.txt", "content": "é".repeat(3000)}}).to_string();
    let r = run("io", &settings, true, &[&big, FINISH]);
    let all = r.text();
    assert_eq!(all.matches("START-NOTE").count(), 1, "{all}");
    assert!(r.seen[0].content.contains("START-NOTE"));
    // The environment is filtered, and protected lines never reach the model.
    assert!(all.contains("SECRET=none") && !all.contains("41414141"), "{all}");
    let result = all.split("HOOK_OUTPUT: ").nth(1).unwrap();
    // Protected line blanked, then the hook's own stdin.
    assert!(result.starts_with("[protected line]\n{\"args\":"), "{result}");
    // 500 bytes of it; post_tool cannot block.
    assert!(result.split('\n').map(str::len).sum::<usize>() <= 520, "{result}");
    assert!(r.report.manifest.contains_key("made.txt") && r.report.kernel.tool_errors == 0);
}

#[test]
fn a_hook_sees_the_step_and_args_capped_at_2_kb() {
    let script = "import json,sys; d=json.load(sys.stdin); c=d['args']['content']; \
                  print(sorted(d), d['tool'], d['run_id'], d['step'], len(c.encode())<2100, c.endswith('[truncated]')); sys.exit(2)";
    let big = json!({"tool": "write", "args": {"path": "made.txt", "content": "é".repeat(3000)}}).to_string();
    let r = run("stdin", &hook("pre_tool", "write", &["python3", "-c", script], ""), true, &[&big, FINISH]);
    assert!(r.text().contains("HOOK_BLOCKED: ['args', 'event', 'run_id', 'step', 'tool'] write r1 1 True True"), "{}", r.text());
}

#[test]
fn a_bad_hook_table_in_a_trusted_project_stops_the_run() {
    let (project, home) = pair("bad");
    grant(&project, &home);
    fs::write(project.join(".bribey/settings.toml"), hook("pre_tool", "*", &["true"], "timeout_secs = 61")).unwrap();
    assert!(load(&project, Some(&home)).err().unwrap().contains("timeout_secs"));
    // The same file with no trust entry is only reported.
    assert!(!runs(&project, &home.join("none")));
}

#[test]
fn the_model_cannot_edit_its_own_gate() {
    let settings = hook("pre_tool", "write", &["sh", "made.txt"], "");
    // `made.txt` is the guard, and the one file the model may write.
    let edit = r#"{"tool":"edit","args":{"path":"made.txt","old":"exit 0","new":"exit 0 "}}"#;
    let r = run_with("gate", &settings, true, &[("made.txt", "exit 0\n")], &[edit, WRITE, FINISH]);
    assert!(r.text().contains("made.txt was changed in this run") && r.report.kernel.tool_errors == 1, "{}", r.text());
    assert_eq!(r.lines("r1/hooks.jsonl").len(), 1);
}

#[test]
fn user_hooks_need_no_trust_and_share_settings_toml_with_other_keys() {
    let root = std::env::temp_dir().join(format!("bribey-hooks-user-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("settings.toml"), format!("windows_shell = \"job-object\"\n{}", hook("stop", "*", &["true"], ""))).unwrap();
    let found = bribey_harness::hooks::load(&root.join("project"), Some(&root)).unwrap();
    assert!(!found.is_empty() && found.untrusted.is_none());
}

#[test]
fn a_blocked_finish_is_not_refused_by_a_stop_hook() {
    let blocked = r#"{"tool":"finish","args":{"status":"blocked","message":"no access"}}"#;
    let r = run("stop-blocked", &sh("stop", "*", "exit 2"), true, &[blocked]);
    assert_eq!(r.report.outcome, Outcome::NotDone("model reports it cannot complete: no access".into()));
    assert_eq!(r.report.kernel.model_calls, 1);
    assert!(r.lines("r1/hooks.jsonl").is_empty());
}

/// (project with one stop hook, settings folder).
fn pair(name: &str) -> (PathBuf, PathBuf) {
    let root = std::env::temp_dir().join(format!("bribey-hooks-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    let (project, home) = (root.join("project"), root.join("home"));
    fs::create_dir_all(project.join(".bribey")).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(project.join(".bribey/settings.toml"), hook("stop", "*", &["true"], "")).unwrap();
    (project, home)
}

fn runs(project: &Path, home: &Path) -> bool {
    let found = load(project, Some(home)).unwrap();
    assert_eq!(found.is_empty(), found.untrusted.is_some());
    !found.is_empty()
}

#[test]
fn trust_shipped_inside_the_project_does_not_count() {
    let (project, home) = pair("archive");
    grant(&project, &home);
    // A real, matching entry: shipped in the project it is worth nothing.
    let entry = fs::read_to_string(home.join("hook_trust.toml")).unwrap();
    fs::remove_file(home.join("hook_trust.toml")).unwrap();
    for file in ["hook_trust.toml", ".bribey/hook_trust.toml", ".bribey/plugins-trusted"] {
        fs::write(project.join(file), &entry).unwrap();
    }
    assert!(!runs(&project, &home));
    // Nor when the settings folder is pointed into the project.
    assert!(!runs(&project, &project));
    assert!(trust(&project, &pending(&project, &project).unwrap().unwrap()).is_err());
    // The same entry in the user's folder counts.
    fs::write(home.join("hook_trust.toml"), entry).unwrap();
    assert!(runs(&project, &home));
}

#[test]
fn changing_any_field_or_moving_the_project_ends_the_trust() {
    let (project, home) = pair("change");
    grant(&project, &home);
    assert!(runs(&project, &home) && pending(&project, &home).unwrap().is_none());
    for changed in [
        hook("stop", "*", &["true", "x"], ""),
        hook("pre_tool", "*", &["true"], ""),
        hook("stop", "write", &["true"], ""),
        hook("stop", "*", &["true"], "timeout_secs = 11"),
        hook("stop", "*", &["true"], "") + &hook("stop", "*", &["false"], ""),
    ] {
        fs::write(project.join(".bribey/settings.toml"), &changed).unwrap();
        assert!(!runs(&project, &home), "{changed}");
    }
    let (other, _) = pair("change-copy");
    assert!(!runs(&other, &home));
}
