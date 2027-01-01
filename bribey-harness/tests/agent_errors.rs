//! Errors an agent can act on: path refusals, `finish` with a status, and checks the sandbox blocks.

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use bribey_core::model::{ModelError, ToolSpec};
use bribey_core::{Limits, Message, Model, Outcome, Reply};
use bribey_harness::{run_task, Contract, DenyAll, TaskReport, TaskSpec};
use serde_json::{json, Value};

/// Says the scripted actions in order and keeps everything it was shown.
struct Script {
    say: Vec<String>,
    seen: String,
}

impl Model for Script {
    fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
        self.seen = messages.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n");
        if self.say.is_empty() {
            return Err(ModelError::other("script exhausted"));
        }
        Ok(Reply { text: self.say.remove(0), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
    }
}

fn tree(name: &str) -> PathBuf {
    let base = std::env::temp_dir().join(format!("bribey-agent-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    for d in ["project", "outside"] {
        fs::create_dir_all(base.join(d)).unwrap();
    }
    fs::write(base.join("project/a.txt"), "old\n").unwrap();
    fs::canonicalize(base).unwrap()
}

fn run(base: &Path, check: &[&str], say: &[Value]) -> (TaskReport, String, String) {
    // No sandbox on a Windows runner without AppContainer: checks are refused unless the host is allowed, as in the other integration tests.
    bribey_harness::verify::allow_unsandboxed();
    let spec = TaskSpec {
        goal: "g".into(),
        source: base.join("project"),
        scratch: base.join("scratch"),
        contract: Contract {
            checks: vec![check.iter().map(|s| s.to_string()).collect()],
            allowed: vec!["a.txt".into()],
            ..Default::default()
        },
        limits: Limits { max_steps: 12, trace: true, ..Limits::default() },
        apply: false,
        allow_delete: false,
        ledger: Some(base.join("runs/ledger.jsonl")),
        run_id: "r".into(),
        provider: "t".into(),
        patch: None,
        check_timeout: Duration::from_secs(20),
        identity: Value::Null,
    };
    let mut model = Script { say: say.iter().map(Value::to_string).collect(), seen: String::new() };
    let report = run_task(&spec, &mut model, &[], &mut DenyAll).unwrap();
    let trace = fs::read_to_string(base.join("runs/r/trace.jsonl")).unwrap();
    (report, model.seen, trace)
}

/// A check that passes on this platform: `true` is not a Windows program.
fn passing() -> &'static [&'static str] {
    if cfg!(windows) {
        &["cmd", "/c", "exit 0"]
    } else {
        &["true"]
    }
}

fn call(tool: &str, args: Value) -> Value {
    json!({"tool": tool, "args": args})
}

#[test]
fn a_refused_path_has_a_code_the_path_and_the_next_step_in_the_reply_and_the_trace() {
    let base = tree("refused");
    let far = base.join("outside/notes.txt");
    fs::write(&far, "FARBODY\n").unwrap();
    let far = far.to_str().unwrap();
    let (_, seen, trace) = run(
        &base,
        passing(),
        &[
            call("grep", json!({"pattern": "FAR", "path": far})),
            call("read", json!({"path": far})),
            call("read", json!({"path": ".env"})),
            call("read", json!({"path": "target/x"})),
            call("finish", json!({"status": "cannot", "message": "m"})),
        ],
    );
    for text in [&seen, &trace] {
        for code in ["PATH_OUTSIDE_PROJECT", "PATH_SECRET", "PATH_SKIPPED", "--allow-read DIR"] {
            assert!(text.contains(code), "{code}: {text}");
        }
        assert!(text.contains("notes.txt") && text.contains(".env") && text.contains("target/x"), "{text}");
        assert!(!text.contains("FARBODY") && !text.contains("<arg>\""), "{text}");
    }
    assert!(trace.lines().take(4).all(|l| !l.contains("<arg>") && l.contains("refused")), "{trace}");
    let _ = fs::remove_dir_all(base);
}

#[test]
fn allow_read_opens_a_folder_to_the_read_tools_only() {
    let base = tree("allowed");
    let open = base.join("outside/open");
    fs::create_dir_all(open.join("sub")).unwrap();
    fs::write(open.join("sub/notes.txt"), "FARBODY\n").unwrap();
    fs::write(open.join(".env"), "HIDDENKEY\n").unwrap();
    fs::write(base.join("outside/private.txt"), "NOTOPEN\n").unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(base.join("outside/private.txt"), open.join("link.txt")).unwrap();
    bribey_harness::workspace::allow_read(&open).unwrap();
    let at = |p: &str| open.join(p).to_str().unwrap().to_string();
    let dir = open.to_str().unwrap().to_string();
    let (report, seen, _) = run(
        &base,
        passing(),
        &[
            call("grep", json!({"pattern": ".", "path": dir})),
            call("glob", json!({"pattern": format!("{dir}/**/*.txt")})),
            call("list", json!({"path": dir})),
            call("read", json!({"path": at("sub/notes.txt")})),
            call("read", json!({"path": at(".env")})),
            call("read", json!({"path": at("link.txt")})),
            call("edit", json!({"path": at("sub/notes.txt"), "old": "FARBODY", "new": "x"})),
            call("write", json!({"path": at("new.txt"), "content": "x"})),
            call("finish", json!({"status": "cannot", "message": "m"})),
        ],
    );
    // grep shows a folder as forward slashes without the Windows verbatim prefix; a no-op on Unix.
    let shown = at("sub/notes.txt").trim_start_matches(r"\\?\").replace('\\', "/");
    assert!(seen.contains(&format!("{shown}:1: FARBODY")), "{seen}");
    assert!(seen.contains("    1 | FARBODY") && seen.contains("sub/"), "{seen}");
    assert!(seen.contains("PATH_SECRET") && seen.contains("PATH_READ_ONLY"), "{seen}");
    #[cfg(unix)]
    assert!(seen.contains("PATH_OUTSIDE_PROJECT"), "{seen}");
    assert!(!seen.contains("HIDDENKEY") && !seen.contains("NOTOPEN"), "{seen}");
    // Four refused calls on both: the secret, the link (outside on Unix; not found on Windows, which makes no symlink here), edit and write.
    assert_eq!(report.kernel.tool_errors, 4, "{seen}");
    assert_eq!(fs::read_to_string(open.join("sub/notes.txt")).unwrap(), "FARBODY\n");
    assert!(!open.join("new.txt").exists());
    let _ = fs::remove_dir_all(base);
}

#[test]
fn finish_that_cannot_is_not_done_and_never_already_satisfied() {
    let base = tree("cannot");
    for status in ["blocked", "cannot"] {
        let _ = fs::remove_dir_all(base.join("runs"));
        let (report, _, _) = run(&base, passing(), &[call("finish", json!({"status": status, "message": "é".repeat(300)}))]);
        assert_eq!(report.outcome, Outcome::NotDone(format!("model reports it cannot complete: {}", "é".repeat(200))));
    }
    // A status nobody defined is sent back, and an old call without one works as before.
    let _ = fs::remove_dir_all(base.join("runs"));
    let (report, seen, _) = run(&base, passing(), &[call("finish", json!({"status": "failed"})), call("finish", json!({}))]);
    assert!(seen.contains("FINISH_BAD_STATUS"), "{seen}");
    assert_eq!(report.outcome, Outcome::AlreadySatisfied, "{seen}");
    let _ = fs::remove_dir_all(base);
}

#[cfg(target_os = "linux")]
#[test]
fn a_check_the_sandbox_blocks_ends_the_run_at_once_and_names_the_path() {
    if bribey_harness::verify::sandbox_mode() == "none" {
        eprintln!("no sandbox here; skipping");
        return;
    }
    let base = tree("denied");
    let script = base.join("outside/check.sh");
    fs::write(&script, "exit 0\n").unwrap();
    let script = script.to_str().unwrap();
    let (report, seen, trace) = run(&base, &["sh", script], &[call("run_check", json!({})), call("finish", json!({})), call("finish", json!({}))]);
    let Outcome::NotDone(why) = &report.outcome else { panic!("{:?}", report.outcome) };
    let want = format!("check blocked by sandbox: {script}\n{}", bribey_harness::verify::environment_denied(script));
    assert_eq!(why, &want);
    assert!(why.contains("editing code cannot fix"), "{why}");
    assert_eq!(report.kernel.model_calls, 2);
    assert!(seen.contains("CHECK_ENVIRONMENT_DENIED"), "{seen}");
    assert!(trace.contains(script), "{trace}");
    let _ = fs::remove_dir_all(base);
}

/// The project's own code names the closed path, so an edit does fix it.
#[cfg(target_os = "linux")]
#[test]
fn a_denial_the_projects_code_causes_is_repaired_by_an_edit() {
    if bribey_harness::verify::sandbox_mode() == "none" {
        return;
    }
    let base = tree("own");
    let closed = format!("/tmp/bribey-own-{}", std::process::id());
    let bad = format!("echo x > {closed}\n");
    fs::write(base.join("project/a.txt"), &bad).unwrap();
    let (report, seen, _) = run(
        &base,
        &["sh", "a.txt"],
        &[call("finish", json!({})), call("edit", json!({"path": "a.txt", "old": bad, "new": "true\n"})), call("finish", json!({}))],
    );
    assert_eq!(report.outcome, Outcome::Done, "{seen}");
    let _ = fs::remove_dir_all(base);
}

/// An absolute program in the check is not what a printed "permission denied" is about.
#[cfg(target_os = "linux")]
#[test]
fn a_program_that_ran_is_not_blamed() {
    let base = tree("blame");
    let tool = base.join("outside/tool");
    fs::write(&tool, "x").unwrap();
    let c = Contract::default();
    let mut result = bribey_harness::verify::CheckResult {
        argv: vec![tool.to_str().unwrap().into()],
        code: Some(1),
        timed_out: false,
        output: "assert: permission denied".into(),
        zero_tests: false,
    };
    let root = base.join("project");
    assert_eq!(bribey_harness::verify::denied_path(&root, &c, std::slice::from_ref(&result)), None);
    result.code = Some(126);
    assert_eq!(bribey_harness::verify::denied_path(&root, &c, &[result]), Some(tool.to_str().unwrap().into()));
    let _ = fs::remove_dir_all(base);
}

#[test]
fn a_bad_finish_status_repeated_ends_the_run_and_null_means_done() {
    let base = tree("badstatus");
    let bad = call("finish", json!({"status": "failed"}));
    let (report, _, _) = run(&base, passing(), &[bad.clone(), bad.clone(), bad.clone(), bad]);
    assert_eq!(report.outcome, Outcome::NotDone("repeated action: finish".into()));
    assert_eq!(report.kernel.model_calls, 3);
    let _ = fs::remove_dir_all(base.join("runs"));
    let (report, seen, _) = run(&base, passing(), &[call("finish", json!({"status": null}))]);
    assert_eq!(report.outcome, Outcome::AlreadySatisfied, "{seen}");
    let _ = fs::remove_dir_all(base);
}

#[cfg(target_os = "linux")]
#[test]
fn a_test_that_merely_says_permission_denied_can_still_be_repaired() {
    let base = tree("says");
    let (report, seen, _) = run(
        &base,
        &["sh", "-c", "echo 'assert failed: permission denied for /api/users'; exit 1"],
        &[call("finish", json!({})), call("finish", json!({"status": "cannot", "message": "m"}))],
    );
    assert!(seen.contains("Verification failed") && !seen.contains("CHECK_ENVIRONMENT_DENIED"), "{seen}");
    assert_eq!(report.kernel.model_calls, 2);
    let _ = fs::remove_dir_all(base);
}
