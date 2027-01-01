//! Whole-task tests with a scripted model. The model is the only fake; staging, tools, checks,
//! verification and apply are the real code paths.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use bribey_core::{Limits, Message, Model, ModelError, Outcome, Reply, ToolSpec};
use bribey_harness::{run_task, Contract, DenyAll, TaskSpec};

struct Scripted(Vec<String>);
impl Model for Scripted {
    fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
        // The last scripted reply repeats: a failed finish is fed back and the model is asked again.
        let text = match self.0.len() {
            0 => return Err(ModelError::other("script exhausted")),
            1 => self.0[0].clone(),
            _ => self.0.remove(0),
        };
        Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: Some(100), completion_tokens: Some(20), cost_usd: None })
    }
}

fn project(name: &str, body: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("ceo-e2e-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&d);
    fs::create_dir_all(d.join("src")).unwrap();
    fs::create_dir_all(d.join("tests")).unwrap();
    fs::write(d.join("src/calc.py"), body).unwrap();
    // A check that passes only when the bug is fixed (the mean must divide by len, not len+1).
    fs::write(
        d.join("tests/test_calc.py"),
        "import sys, unittest\nsys.path.insert(0, 'src')\nfrom calc import mean\n\
         class T(unittest.TestCase):\n    def test_mean(self):\n        self.assertEqual(mean([2, 4]), 3)\n\
         if __name__ == '__main__':\n    unittest.main()\n",
    )
    .unwrap();
    d
}

fn spec(source: PathBuf, scratch: PathBuf, apply: bool) -> TaskSpec {
    bribey_harness::verify::allow_unsandboxed();
    TaskSpec {
        goal: "mean() in src/calc.py is wrong. Fix it so the tests pass.".into(),
        source,
        contract: Contract {
            checks: vec![vec!["python3".into(), "-m".into(), "unittest".into(), "discover".into(), "-s".into(), "tests".into(), "-q".into()]],
            allowed: vec!["src".into()],
            protected: vec!["tests".into()],
            require_change: true,
            allow_new_files: false,
        },
        apply,
        limits: Limits { max_steps: 8, ..Limits::default() },
        check_timeout: Duration::from_secs(60),
        scratch,
        ledger: None,
        run_id: "test".into(),
        allow_delete: false,
        patch: None,
        provider: "scripted".into(),
        identity: serde_json::json!({"access": "test"}),
    }
}

const BUGGY: &str = "def mean(xs):\n    return sum(xs) / (len(xs) + 1)\n";

#[test]
fn fix_passes_checks_and_is_applied_to_the_original() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return; // python3 is required for the check
    }
    let src = project("fix", BUGGY);
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-fix-{}", std::process::id()));
    let mut model = Scripted(vec![
        r#"{"tool":"edit","args":{"path":"src/calc.py","old":"(len(xs) + 1)","new":"len(xs)"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let report = run_task(&spec(src.clone(), scratch, true), &mut model, &[], &mut DenyAll).unwrap();
    assert_eq!(report.outcome, Outcome::Done, "{:?}", report.checks);
    assert_eq!(report.applied, vec!["src/calc.py".to_string()]);
    assert!(fs::read_to_string(src.join("src/calc.py")).unwrap().contains("len(xs)\n"));
    let _ = fs::remove_dir_all(&src);
}

#[test]
fn failing_fix_is_not_applied_and_the_original_is_untouched() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let src = project("fail", BUGGY);
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-fail-{}", std::process::id()));
    let mut model = Scripted(vec![
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let report = run_task(&spec(src.clone(), scratch, true), &mut model, &[], &mut DenyAll).unwrap();
    assert!(matches!(report.outcome, Outcome::NotDone(_)), "{:?}", report.outcome);
    assert!(report.applied.is_empty());
    assert_eq!(fs::read_to_string(src.join("src/calc.py")).unwrap(), BUGGY);
    let _ = fs::remove_dir_all(&src);
}

#[test]
fn protected_test_edit_is_refused_and_the_task_is_not_done() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let src = project("protected", BUGGY);
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-prot-{}", std::process::id()));
    let mut model = Scripted(vec![
        r#"{"tool":"edit","args":{"path":"tests/test_calc.py","old":"3)","new":"4)"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let report = run_task(&spec(src.clone(), scratch, true), &mut model, &[], &mut DenyAll).unwrap();
    assert!(matches!(report.outcome, Outcome::NotDone(_)));
    assert!(report.kernel.tool_output_bytes > 0);
    let _ = fs::remove_dir_all(&src);
}

#[test]
fn no_checks_is_blocked_with_zero_model_calls() {
    let src = project("blocked", BUGGY);
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-blk-{}", std::process::id()));
    let mut s = spec(src.clone(), scratch, true);
    s.contract.checks.clear();
    let mut model = Scripted(vec![]);
    let report = run_task(&s, &mut model, &[], &mut DenyAll).unwrap();
    assert!(matches!(report.outcome, Outcome::Blocked(_)));
    assert_eq!(report.kernel.model_calls, 0);
    let _ = fs::remove_dir_all(&src);
}

#[test]
fn new_file_is_refused_by_default() {
    let src = project("newfile", BUGGY);
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-new-{}", std::process::id()));
    let s = spec(src.clone(), scratch, true);
    let mut model = Scripted(vec![
        r#"{"tool":"edit","args":{"path":"src/calc.py","old":"(len(xs) + 1)","new":"len(xs)"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let report = run_task(&s, &mut model, &[], &mut DenyAll).unwrap();
    // The fix is in scope and passes, so this run is Done. The new-file rule is tested in verify.rs.
    assert_eq!(report.outcome, Outcome::Done);
    let _ = fs::remove_dir_all(&src);
}

#[test]
fn done_without_apply_writes_the_patch_and_leaves_the_original_alone() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let src = project("patch", BUGGY);
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-patch-{}", std::process::id()));
    let patch = std::env::temp_dir().join(format!("ceo-e2e-patch-{}.diff", std::process::id()));
    let mut model = Scripted(vec![
        r#"{"tool":"edit","args":{"path":"src/calc.py","old":"(len(xs) + 1)","new":"len(xs)"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let mut s = spec(src.clone(), scratch, false);
    s.patch = Some(patch.clone());
    let report = run_task(&s, &mut model, &[], &mut DenyAll).unwrap();
    assert_eq!(report.outcome, Outcome::Done, "{:?}", report.checks);
    assert!(report.applied.is_empty());
    assert_eq!(report.fresh_pass, Some(true));
    assert_eq!(report.patch_path.as_deref(), Some(patch.as_path()));
    let text = fs::read_to_string(&patch).unwrap();
    assert!(text.starts_with("--- a/src/calc.py\n+++ b/src/calc.py\n"), "{text}");
    assert!(text.contains("-    return sum(xs) / (len(xs) + 1)\n+    return sum(xs) / len(xs)\n"), "{text}");
    assert_eq!(fs::read_to_string(src.join("src/calc.py")).unwrap(), BUGGY);
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_file(&patch);
}

#[test]
fn done_and_failed_runs_keep_patch_and_candidate_under_the_ledger_folder() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let src = project("keep", BUGGY);
    let runs = std::env::temp_dir().join(format!("ceo-e2e-runs-{}", std::process::id()));
    let _ = fs::remove_dir_all(&runs);
    let run = |run_id: &str, script: Vec<String>| {
        let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-{run_id}-{}", std::process::id()));
        let mut s = spec(src.clone(), scratch, false);
        s.ledger = Some(runs.join("ledger.jsonl"));
        s.run_id = run_id.into();
        run_task(&s, &mut Scripted(script), &[], &mut DenyAll).unwrap()
    };

    let done = run("done", vec![
        r#"{"tool":"edit","args":{"path":"src/calc.py","old":"(len(xs) + 1)","new":"len(xs)"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    assert_eq!(done.outcome, Outcome::Done, "{:?}", done.checks);
    assert_eq!(done.patch_path, Some(runs.join("done/change.patch")));
    assert_eq!(done.candidate_path, Some(runs.join("done/candidate")));
    assert!(fs::read_to_string(runs.join("done/change.patch")).unwrap().contains("+    return sum(xs) / len(xs)\n"));
    assert!(fs::read_to_string(runs.join("done/candidate/src/calc.py")).unwrap().ends_with("/ len(xs)\n"));

    // Edits, then never calls finish: the verifier never runs, the edit must still be kept.
    let failed = run("failed", vec![r#"{"tool":"edit","args":{"path":"src/calc.py","old":"+ 1","new":"+ 2"}}"#.into()]);
    assert!(!failed.outcome.is_success(), "{:?}", failed.outcome);
    assert!(fs::read_to_string(runs.join("failed/candidate/src/calc.py")).unwrap().contains("+ 2"));
    assert!(runs.join("failed/change.patch").is_file());

    assert_eq!(fs::read_to_string(src.join("src/calc.py")).unwrap(), BUGGY);
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&runs);
}

struct Yes;
impl bribey_harness::Approver for Yes {
    fn approve(&mut self, _: &str) -> bool {
        true
    }
}

/// The candidate weakens the test instead of fixing the code: the original test decides.
#[test]
fn an_edited_test_cannot_pass_a_run_without_its_own_approval() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let src = project("cheat", BUGGY);
    let test = || fs::read_to_string(src.join("tests/test_calc.py")).unwrap();
    let original = test();
    let run = |approver: &mut dyn bribey_harness::Approver| {
        let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-cheat-{}", std::process::id()));
        let mut s = spec(src.clone(), scratch, true);
        s.contract.allowed = vec!["src".into(), "tests".into()];
        s.contract.protected = vec![];
        let mut model = Scripted(vec![
            r#"{"tool":"edit","args":{"path":"tests/test_calc.py","old":"3)","new":"2)"}}"#.into(),
            r#"{"tool":"finish","args":{}}"#.into(),
        ]);
        run_task(&s, &mut model, &[], approver).unwrap()
    };

    let refused = run(&mut DenyAll);
    assert!(matches!(refused.outcome, Outcome::NotDone(_)) && refused.tests_required, "{:?}", refused.outcome);
    assert_eq!(refused.fresh_pass, Some(false));
    assert!(refused.applied.is_empty());
    assert_eq!(test(), original);

    let approved = run(&mut Yes);
    assert_eq!(approved.outcome, Outcome::Done);
    assert_eq!(approved.applied, vec!["tests/test_calc.py".to_string()]);
    assert_ne!(test(), original);
    let _ = fs::remove_dir_all(&src);
}

#[test]
fn without_approval_only_the_code_fix_is_applied() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let src = project("split", BUGGY);
    let original = fs::read_to_string(src.join("tests/test_calc.py")).unwrap();
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-split-{}", std::process::id()));
    let mut s = spec(src.clone(), scratch, true);
    s.contract.allowed = vec!["src".into(), "tests".into()];
    s.contract.protected = vec![];
    let mut model = Scripted(vec![
        r#"{"tool":"edit","args":{"path":"src/calc.py","old":"(len(xs) + 1)","new":"len(xs)"}}"#.into(),
        r#"{"tool":"edit","args":{"path":"tests/test_calc.py","old":"[2, 4]), 3","new":"[4, 2]), 3"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let report = run_task(&s, &mut model, &[], &mut DenyAll).unwrap();
    assert_eq!(report.outcome, Outcome::Done, "{:?}", report.checks);
    assert_eq!(report.applied, vec!["src/calc.py".to_string()]);
    assert_eq!(fs::read_to_string(src.join("tests/test_calc.py")).unwrap(), original);
    let _ = fs::remove_dir_all(&src);
}

/// No saved run means no undo data, so even an approved test change is not applied.
#[test]
fn a_failed_save_blocks_an_approved_test_change() {
    if std::process::Command::new("python3").arg("--version").output().is_err() {
        return;
    }
    let src = project("nosave", BUGGY);
    let original = fs::read_to_string(src.join("tests/test_calc.py")).unwrap();
    let base = std::env::temp_dir().join(format!("ceo-e2e-nosave-base-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("runs/test")).unwrap();
    let mut s = spec(src.clone(), base.join("scratch"), true);
    s.contract.allowed = vec!["tests".into()];
    s.contract.protected = vec![];
    s.ledger = Some(base.join("runs/ledger.jsonl"));
    let mut model = Scripted(vec![
        r#"{"tool":"edit","args":{"path":"tests/test_calc.py","old":"3)","new":"2)"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let report = run_task(&s, &mut model, &[], &mut Yes).unwrap();
    assert!(matches!(report.outcome, Outcome::Error(_)), "{:?}", report.outcome);
    assert!(report.applied.is_empty() && report.verified.is_none() && !report.tests_required);
    assert_eq!(fs::read_to_string(src.join("tests/test_calc.py")).unwrap(), original);
    let _ = fs::remove_dir_all(&src);
    let _ = fs::remove_dir_all(&base);
}

/// A check that writes `started` in its folder, then runs for about thirty seconds unless it is killed first.
fn sleeping_check() -> Vec<String> {
    if cfg!(windows) {
        // `ping` waits on every Windows host; `sleep` is Git's and not always on the PATH.
        let script = r"type nul > started & ping -n 31 127.0.0.1 >nul";
        vec!["cmd".into(), "/c".into(), script.into()]
    } else {
        vec!["sh".into(), "-c".into(), "touch started; sleep 30".into()]
    }
}

/// Waits until a check has written its `started` file in one of the folders, or ten seconds pass.
fn wait_until_started(folders: &[PathBuf]) {
    let until = std::time::Instant::now() + Duration::from_secs(10);
    while !folders.iter().any(|f| f.join("started").exists()) && std::time::Instant::now() < until {
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The sandbox probe runs once per process and takes seconds on a cold start. It is warmed here so the timed
/// window measures the cancel itself.
fn warm_sandbox_probe() {
    let _ = bribey_harness::verify::sandbox_mode();
}

/// Esc in `/task`: both the model's `run_check` and the verifier's check are stopped.
#[test]
fn cancel_stops_a_running_check_and_the_task_ends_cancelled() {
    use std::sync::atomic::{AtomicBool, Ordering};
    warm_sandbox_probe();
    let src = project("cancel", BUGGY);
    for tool in ["run_check", "finish"] {
        let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-cancel-{tool}-{}", std::process::id()));
        let mut s = spec(src.clone(), scratch.clone(), true);
        s.contract.checks = vec![sleeping_check()];
        let cancel = std::sync::Arc::new(AtomicBool::new(false));
        s.limits.cancel = Some(cancel.clone());
        let mut fresh = scratch.clone().into_os_string();
        fresh.push("-fresh");
        let folders = [scratch, PathBuf::from(fresh)];
        let setter = std::thread::spawn(move || {
            wait_until_started(&folders);
            cancel.store(true, Ordering::SeqCst);
        });
        let started = std::time::Instant::now();
        let mut model = Scripted(vec![format!(r#"{{"tool":"{tool}","args":{{}}}}"#)]);
        let report = run_task(&s, &mut model, &[], &mut Yes).unwrap();
        setter.join().unwrap();
        assert!(started.elapsed() < Duration::from_secs(3), "{tool}: {:?}", started.elapsed());
        assert_eq!(report.outcome, Outcome::Cancelled, "{tool}: {:?}", report.outcome);
        assert!(report.applied.is_empty() && report.fresh_pass.is_none(), "{tool}");
    }
    let _ = fs::remove_dir_all(&src);
}

#[test]
fn cancel_during_the_fresh_copy_check_ends_cancelled_and_applies_nothing() {
    use std::sync::atomic::{AtomicBool, Ordering};
    warm_sandbox_probe();
    let src = project("cancel-fresh", BUGGY);
    let scratch = std::env::temp_dir().join(format!("ceo-e2e-scratch-cancel-fresh-{}", std::process::id()));
    let mut s = spec(src.clone(), scratch.clone(), true);
    // Passes on the working copy and sleeps on the fresh one.
    s.contract.checks = vec![if cfg!(windows) {
        let script = r"cd | findstr /E /C:-fresh >nul && (type nul > started & ping -n 31 127.0.0.1 >nul) || exit 0";
        vec!["cmd".into(), "/c".into(), script.into()]
    } else {
        let script = r#"case "$PWD" in *-fresh) touch started; sleep 30;; esac"#;
        vec!["sh".into(), "-c".into(), script.into()]
    }];
    let cancel = std::sync::Arc::new(AtomicBool::new(false));
    s.limits.cancel = Some(cancel.clone());
    let mut fresh = scratch.into_os_string();
    fresh.push("-fresh");
    let setter = std::thread::spawn(move || {
        wait_until_started(&[PathBuf::from(fresh)]);
        cancel.store(true, Ordering::SeqCst);
        std::time::Instant::now()
    });
    let mut model = Scripted(vec![
        r#"{"tool":"edit","args":{"path":"src/calc.py","old":"(len(xs) + 1)","new":"len(xs)"}}"#.into(),
        r#"{"tool":"finish","args":{}}"#.into(),
    ]);
    let report = run_task(&s, &mut model, &[], &mut Yes).unwrap();
    assert!(setter.join().unwrap().elapsed() < Duration::from_secs(2));
    assert_eq!(report.outcome, Outcome::Cancelled);
    assert!(report.applied.is_empty() && report.fresh_pass.is_none());
    assert_eq!(fs::read_to_string(src.join("src/calc.py")).unwrap(), BUGGY);
    let _ = fs::remove_dir_all(&src);
}
