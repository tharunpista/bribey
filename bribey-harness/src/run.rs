//! One task, end to end: stage, run the kernel with the tools, verify in the staged copy, then re-verify on a
//! fresh copy. Only a run that passes both can be applied, and the originals must not have moved.

use std::cell::RefCell;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bribey_core::kernel::{self, NOTES_HEADING};
use bribey_core::{Limits, Model, Outcome, Report};
use serde_json::{json, Value};

use crate::approval::Approver;
use crate::changes::{self, Changes, Kind, Verified};
use crate::hooks::{self, Event, Refused};
use crate::ledger::Ledger;
use crate::permission::{self, Action, Confirm, Policy, Risk, Rules};
use crate::skills::{self, Skill};
use crate::subagents::{self, SubReport, Subagents, TaskTool};
use crate::tools::{default_tools, Ask, AskUserTool, Env};
use crate::verify::{self, CheckResult, Contract};
use crate::workspace::{self, Snapshot};

/// A yes from the user through the gate. A run has no cancel to race the answer.
fn consent(policy: &Policy, approver: &mut dyn Approver, what: &str, logged: &str, question: &str) -> bool {
    let ask = Confirm { question, approve: &mut |q| approver.approve(q), cancel: &Default::default() };
    policy.permit(Action::Consent, what, logged, Risk::Always, Some(ask)).is_ok()
}

pub struct TaskSpec {
    pub goal: String,
    pub source: PathBuf,
    pub contract: Contract,
    pub apply: bool,
    pub limits: Limits,
    pub check_timeout: Duration,
    pub scratch: PathBuf,
    pub ledger: Option<PathBuf>,
    /// Identifies this run in the ledger so attempts can be grouped (including failed ones).
    pub run_id: String,
    /// Deletions are refused unless this is set and a human approves each one.
    pub allow_delete: bool,
    /// When set, an accepted run also writes its unified diff here, whether or not it is applied.
    /// With a ledger, every run with changes keeps its patch and files in `<ledger folder>/<run_id>/` anyway.
    pub patch: Option<PathBuf>,
    /// Route name, recorded on every ledger event so stats can total per provider.
    pub provider: String,
    /// The identity block of the route that answered (access, wire, model). Recorded on the finished event.
    pub identity: Value,
}

pub struct TaskReport {
    pub outcome: Outcome,
    pub kernel: Report,
    pub manifest: Changes,
    pub applied: Vec<String>,
    pub checks: Vec<CheckResult>,
    pub skills_used: Vec<String>,
    pub wall_ms: u128,
    pub stage_ms: u128,
    pub verify_ms: u128,
    /// None when the fresh-copy check did not run (the run was not accepted by the kernel).
    pub fresh_pass: Option<bool>,
    pub patch_path: Option<PathBuf>,
    /// Folder holding the changed files: under the ledger folder, or the staged copy if saving there failed.
    pub candidate_path: Option<PathBuf>,
    /// What passed the fresh-copy check; None when nothing may be applied.
    pub verified: Option<Verified>,
    /// The part of `manifest` that needs its own approval (see `verify::is_test_path`).
    pub test_changes: Changes,
    /// The original tests fail on this change: it passes only with its own test edits.
    pub tests_required: bool,
    /// What each subagent did and cost; empty unless the run offered them.
    pub subagents: Vec<SubReport>,
    /// Hooks that failed or were not run, for the user.
    pub hook_errors: Vec<String>,
    /// Bug goals only: the first check ran on the unedited files and failed.
    pub reproduced: Option<bool>,
}

/// Write `candidate/` and `change.patch` into a new run folder. An earlier run's folder is never reused.
fn persist(spec: &TaskSpec, ledger: &Path, changes: &Changes, verified: Option<&Verified>) -> Result<PathBuf, String> {
    let dir = ledger.parent().unwrap_or(Path::new("")).join(&spec.run_id);
    let err = |e: std::io::Error| format!("saving result in {}: {e}", dir.display());
    fs::create_dir(&dir).map_err(err)?;
    // Files first: the patch needs the originals, which may have gone.
    changes::keep(&spec.scratch, changes, &dir.join("candidate")).map_err(err)?;
    let text = changes::patch(&spec.source, &spec.scratch, changes).map_err(err)?;
    fs::write(dir.join("change.patch"), text).map_err(err)?;
    if let Some(v) = verified {
        fs::write(dir.join("verified.json"), v.to_json()).map_err(err)?;
    }
    Ok(dir)
}

/// `<run folder>/trace.jsonl`, private to the user on Unix.
fn write_trace(dir: &Path, steps: &[Value], plugins: &[String]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut text = String::new();
    for step in steps {
        let mut step = step.clone();
        // A plugin's error is another program's output, which may quote files.
        if plugins.iter().any(|p| step["action"] == p.as_str()) {
            step["error"] = "".into();
        }
        text.push_str(&format!("{step}\n"));
    }
    std::io::Write::write_all(&mut options.open(dir.join("trace.jsonl"))?, text.as_bytes())
}

fn write_hook_log(dir: &Path, lines: &[Value]) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
    let mut file = fs::OpenOptions::new().create(true).append(true).open(dir.join("hooks.jsonl"))?;
    std::io::Write::write_all(&mut file, text.as_bytes())
}

fn unix_secs() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

pub const NOTES_CAP: usize = 25 * 1024;

/// Whole words, so `prefix` and `debug` do not count.
fn reports_a_bug(goal: &str) -> bool {
    goal.split(|c: char| !c.is_alphanumeric()).any(|w| ["fix", "bug", "fails", "broken", "error"].iter().any(|b| w.eq_ignore_ascii_case(b)))
}

const REPRODUCE: &str = "\n\nThis goal reports a bug: call run_check before editing anything, to see the failure. If it already passes, \
do not edit to guess: call finish with a message saying what you verified.";

/// BRIBEY.md (else AGENTS.md) from `start` and each parent up to `home`, root first, under a heading; empty
/// when there is none. Symlinks and other non-regular files are skipped. The file text is at most `cap` bytes.
pub fn project_notes(start: &Path, home: Option<&Path>, cap: usize) -> String {
    const CLOSE: &str = "\n</notes>\n";
    const CUT: &str = "\n[truncated]";
    let start = fs::canonicalize(start).unwrap_or_else(|_| start.to_path_buf());
    // Outside the home folder only `start` is read: /tmp/BRIBEY.md could be anyone's.
    let home = home.and_then(|h| fs::canonicalize(h).ok()).filter(|h| start.starts_with(h));
    let top = home.as_deref().unwrap_or(&start);
    let mut found = Vec::new();
    let mut left = cap;
    // Nearest first, so the cap cuts the most general notes.
    for dir in start.ancestors().take_while(|d| d.starts_with(top)) {
        let regular = |p: &PathBuf| fs::symlink_metadata(p).is_ok_and(|m| m.is_file());
        let Some(path) = ["BRIBEY.md", "AGENTS.md"].iter().map(|n| dir.join(n)).find(regular) else { continue };
        let mut bytes = Vec::new();
        if fs::File::open(&path).and_then(|f| f.take(cap as u64 + 1).read_to_end(&mut bytes)).is_err() {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let open = format!("<notes path=\"{}\">\n", path.display());
        let room = left.saturating_sub(open.len() + CLOSE.len());
        let body = if text.len() <= room {
            text.into_owned()
        } else if room > CUT.len() {
            let mut end = room - CUT.len();
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            format!("{}{CUT}", &text[..end])
        } else {
            break;
        };
        left -= open.len() + body.len() + CLOSE.len();
        found.push(format!("{open}{body}{CLOSE}"));
    }
    if found.is_empty() {
        return String::new();
    }
    found.reverse();
    format!("\n\n{NOTES_HEADING}:\n{}", found.concat())
}

pub fn run_task(
    spec: &TaskSpec,
    model: &mut dyn Model,
    available_skills: &[Skill],
    approver: &mut dyn Approver,
) -> Result<TaskReport, String> {
    run_task_with(spec, model, available_skills, approver, None, None)
}

/// `run_task`, where the lead model may also delegate research to read-only subagents, and `ask` (when the run has
/// a user to reach) answers `ask_user`.
pub fn run_task_with(
    spec: &TaskSpec,
    model: &mut dyn Model,
    available_skills: &[Skill],
    approver: &mut dyn Approver,
    subagents: Option<Subagents>,
    ask: Option<Ask>,
) -> Result<TaskReport, String> {
    run_task_limited(spec, model, available_skills, approver, subagents, None, ask, None)
}

/// `run_task_with`, offering only the tools in `only` (`None`: all of them). It comes with the user's own request,
/// because the goal built around it (roles, skills, an earlier failure) may hold bug words the user never wrote.
#[allow(clippy::too_many_arguments)]
pub fn run_task_limited(
    spec: &TaskSpec,
    model: &mut dyn Model,
    available_skills: &[Skill],
    approver: &mut dyn Approver,
    subagents: Option<Subagents>,
    only: Option<(&[String], &str)>,
    ask: Option<Ask>,
    checkpoint: Option<Box<dyn crate::checkpoint::Store>>,
) -> Result<TaskReport, String> {
    let started = Instant::now();
    let started_at = unix_secs();
    // Read from the originals, before anything runs: a bad rules file stops the run.
    let (home_dir, mode) = (permission::home(), permission::mode());
    let rules = Rules::load(home_dir.as_deref(), &spec.source)?;
    // The rules folder is never shown to the model, and a change to it is never accepted.
    let mut contract = spec.contract.clone();
    contract.protected.push(".bribey".into());
    let ledger = match &spec.ledger {
        Some(p) => Some(Ledger::open(p).map_err(|e| e.to_string())?),
        None => None,
    };
    let log = |event: &str, mut fields: Value| {
        if let Some(l) = &ledger {
            fields["run"] = json!(spec.run_id);
            fields["provider"] = json!(spec.provider);
            let _ = l.record(event, fields);
        }
    };
    let empty_report = |outcome: Outcome, stage_ms: u128| TaskReport {
        outcome,
        kernel: Report::default(),
        manifest: Changes::new(),
        applied: vec![],
        checks: vec![],
        skills_used: vec![],
        wall_ms: started.elapsed().as_millis(),
        stage_ms,
        verify_ms: 0,
        fresh_pass: None,
        patch_path: None,
        candidate_path: None,
        verified: None,
        test_changes: Changes::new(),
        tests_required: false,
        subagents: vec![],
        hook_errors: vec![],
        reproduced: None,
    };

    if spec.contract.checks.is_empty() {
        log("blocked", json!({"reason": "no checks configured"}));
        return Ok(empty_report(Outcome::Blocked("no checks configured".into()), 0));
    }

    let lint = crate::lint::load(home_dir.as_deref());
    // From the originals, like the rules: nothing the run writes can add a plugin.
    let plugins = crate::plugins::load(&spec.source, home_dir.as_deref());
    let hooks = hooks::load(&spec.source, home_dir.as_deref())?;

    // Checks that may not run end the task here: nothing is copied and no model call is spent.
    let policy = Rc::new(Policy { mode, rules, log: home_dir.map(|h| h.join("audit.log")) });
    if let Err(why) = policy.permit_checks(&contract.checks) {
        let why = if mode == permission::Mode::Plan { format!("{why} (plan mode)") } else { why };
        log("blocked", json!({"reason": why}));
        return Ok(empty_report(Outcome::Blocked(why), 0));
    }

    let stage_started = Instant::now();
    let _ = fs::remove_dir_all(&spec.scratch);
    fs::create_dir_all(&spec.scratch).map_err(|e| e.to_string())?;
    let before: Snapshot = workspace::stage(&spec.source, &spec.scratch).map_err(|e| format!("staging: {e}"))?;
    let stage_ms = stage_started.elapsed().as_millis();
    log("staged", json!({"files": before.len(), "ms": stage_ms as u64}));

    let chosen: Vec<&Skill> = skills::select(available_skills, &spec.goal);
    let skills_used: Vec<String> = chosen.iter().map(|s| format!("{}@{}", s.name, s.version)).collect();
    let mut goal = spec.goal.clone();
    for s in &chosen {
        goal.push_str(&format!("\n\nSkill {} (v{}): {}\n{}", s.name, s.version, s.description, s.guidance));
    }
    log("skills", json!({"used": skills_used}));
    // Only the request counts: recorded "Project history" lessons mention fixes and errors in every project.
    let request = only.map_or(spec.goal.as_str(), |(_, request)| request);
    let bug = reports_a_bug(request.split("\nProject history: ").next().unwrap_or(request));
    if bug && only.is_none_or(|(o, _)| o.iter().any(|n| n == "run_check")) {
        goal.push_str(REPRODUCE);
    }
    let home = std::env::var_os("HOME").map(PathBuf::from);
    // A quarter of a known window (bytes / 3 = tokens), so the notes cannot crowd out the task.
    let notes_cap = spec.limits.context_tokens.map_or(NOTES_CAP, |w| NOTES_CAP.min(w * 3 / 4));
    goal.push_str(&project_notes(&spec.source, home.as_deref(), notes_cap));
    // An allowed folder holding the project, the staged copy or Bribey's own files would open what is hidden there.
    let mut readable = Vec::new();
    for open in workspace::read_roots() {
        for private in [Some(&spec.source), Some(&spec.scratch), policy.log.as_ref().and_then(|l| l.parent().map(Path::to_path_buf)).as_ref()].into_iter().flatten() {
            if fs::canonicalize(private).is_ok_and(|p| p.starts_with(&open) || open.starts_with(&p)) {
                return Err(format!("--allow-read {} overlaps {}; name a narrower folder outside it", open.display(), private.display()));
            }
        }
        readable.push(open.display().to_string());
    }
    if !readable.is_empty() {
        goal.push_str(&format!("\n\nAlso readable with read, list, grep and glob (absolute paths, read-only): {}", readable.join(", ")));
    }

    let env = Rc::new(RefCell::new(Env {
        vision: model.accepts_images(),
        cancel: spec.limits.cancel.clone().unwrap_or_default(),
        root: spec.scratch.clone(),
        contract: {
            // Files a rule keeps from being read are also kept out of search, listings and git.
            let hidden = before.keys().filter(|p| !policy.may_read(p));
            let mut seen = contract.clone();
            seen.protected.extend(hidden.cloned());
            seen
        },
        read_only: false,
        check_timeout: spec.check_timeout,
        max_search_hits: 30,
        lint,
        first_check: bug.then(Default::default),
    }));
    let mut tools = permission::gate(default_tools(env.clone()), &env, policy.clone());
    let added = crate::plugins::for_run(&plugins, &env, &policy);
    let plugin_names: Vec<String> = added.iter().map(|t| t.name().to_string()).collect();
    tools.extend(added);
    if ask.is_some() {
        tools.retain(|t| t.name() != "ask_user");
        tools.extend(permission::gate(vec![Box::new(AskUserTool(ask))], &env, policy.clone()));
    }
    if let Some((only, _)) = only {
        tools.retain(|t| only.iter().any(|n| n == t.name()));
    }
    let untrusted = hooks.untrusted.clone();
    let runner = (!hooks.is_empty()).then(|| Rc::new(hooks::Runner::new(hooks, env.clone(), spec.source.clone(), spec.run_id.clone())));
    let mut hook_errors: Vec<String> = untrusted.into_iter().collect();
    let mut limits = spec.limits.clone();
    // A subagent's tools do not pass through the hooks, so a `pre_tool` gate turns subagents off.
    let gated = runner.as_ref().is_some_and(|r| r.has(Event::PreTool));
    if gated && subagents.is_some() {
        hook_errors.push("subagents are off: pre_tool hooks do not reach them".into());
    }
    let sub_reports: Rc<RefCell<Vec<SubReport>>> = Default::default();
    if let Some(subagents) = subagents.filter(|s| s.max_jobs > 0 && !gated) {
        let scope = subagents::Scope {
            root: spec.scratch.clone(),
            contract: env.borrow().contract.clone(),
            rules: policy.rules.clone(),
            log: policy.log.clone(),
            check_timeout: spec.check_timeout,
            cancel: env.borrow().cancel.clone(),
            deadline: started + spec.limits.deadline,
            window: spec.limits.context_tokens,
            max_output: spec.limits.max_output_tokens,
        };
        // In place of the entry that only refuses `task`.
        tools.retain(|t| t.name() != "task");
        tools.push(Box::new(TaskTool { subagents, scope, run_id: spec.run_id.clone(), started: 0, reports: sub_reports.clone() }));
        limits.max_observation_bytes = limits.max_observation_bytes.max(TaskTool::RESULT_BYTES);
    }
    if let Some(r) = &runner {
        tools = hooks::wrap(tools, r, limits.max_observation_bytes);
        limits.system_context = r.session_context();
    }
    if let Some(store) = checkpoint {
        if runner.is_some() || !plugin_names.is_empty() {
            return Err("Edit checkpoints require a run without hooks or plugins".into());
        }
        let count = crate::checkpoint::attach(store, spec, &before, &mut tools)?;
        log("checkpoint", json!({"restored_edits": count}));
        if count > 0 {
            limits.system_context.push_str(&format!("\nRestored {count} staged edits. Inspect current files before continuing. Re-run checks."));
        }
    }
    let mut refusals = 0u32;

    let mut verify_ms = 0u128;
    let mut checks_out: Vec<CheckResult> = Vec::new();
    let mut manifest_out = Changes::new();
    let scratch = spec.scratch.clone();
    let verified = contract.clone();
    let timeout = spec.check_timeout;
    let cancel = spec.limits.cancel.clone().unwrap_or_default();
    // The copy as the last failed check left it with that failure's first line, and the `finish` calls since an edit.
    let (mut failed, mut strikes): (Option<(Snapshot, String)>, u32) = (None, 0);
    let mut verifier = |args: &Value| {
        // `finish` runs the checks too. Blocked ends the run: the model cannot repair a refusal.
        if let Err(why) = policy.permit_checks(&verified.checks) {
            return Outcome::Blocked(why);
        }
        if let Some((_, line)) = failed.as_ref().filter(|(seen, _)| workspace::snapshot(&scratch).is_ok_and(|now| now == *seen)) {
            strikes += 1;
            return Outcome::NotDone(if strikes >= 3 { kernel::NO_REPAIR.into() } else { format!("edit before finishing: {line}") });
        }
        // Before the checks, so they see whatever a hook left behind.
        if let Some(r) = &runner {
            if refusals >= 3 {
                return Outcome::NotDone(kernel::STOP_REFUSED.into());
            }
            match r.gate(Event::Stop, "", &json!({})) {
                Ok(()) => {}
                Err(Refused::Blocked(reason)) => {
                    refusals += 1;
                    return Outcome::NotDone(reason);
                }
                Err(Refused::Failed(why)) => return Outcome::Blocked(why),
            }
        }
        let t = Instant::now();
        // The model has already been shown a check result, by run_check or a refused finish.
        let checked_before = env.borrow().first_check.as_ref().is_some_and(|c| c.get().is_some());
        let seen = env.borrow().before_first_check();
        // Only a bug run needs to know whether anything was edited before these checks.
        let unedited = bug && workspace::snapshot(&scratch).is_ok_and(|now| now == before);
        let results = verify::run_checks(&verified, &scratch, timeout, &cancel);
        env.borrow().first_checked(seen, &results);
        let after = workspace::snapshot(&scratch).unwrap_or_default();
        let changes = changes::manifest(&before, &after);
        let mut outcome = verify::decide(&verified, &changes, &results);
        failed = None;
        let passing = unedited
            && results.iter().all(|r| r.code == Some(0) && !r.zero_tests)
            && env.borrow().first_check.as_ref().and_then(|c| c.get()).is_some_and(|(failed, seen)| !failed && *seen == before);
        if passing && matches!(outcome, Outcome::NotDone(_) | Outcome::AlreadySatisfied) {
            let explained = args["message"].as_str().is_some_and(|m| !m.trim().is_empty());
            outcome = if checked_before && explained {
                Outcome::AlreadySatisfied
            } else {
                Outcome::NotDone(format!(
                    "{}: the check already passes; state what was verified or finish with status done and a message",
                    kernel::NOT_REPRODUCED
                ))
            };
        }
        // The env contract also hides what read rules keep from the model.
        if let Outcome::NotDone(why) = &mut outcome {
            if let Some(path) = why.starts_with("check ").then(|| verify::denied_path(&scratch, &env.borrow().contract, &results)).flatten() {
                *why = format!("{}{path}\n{}", kernel::CHECK_DENIED, verify::environment_denied(&path));
            }
            // A denial is the whole reason: there is nothing in the output to repair.
            let failure = (!why.starts_with(kernel::CHECK_DENIED) && (why.starts_with("check ") || why.starts_with("a check ")))
                .then(|| verify::failure_detail(&scratch, &env.borrow().contract, &results))
                .flatten();
            if let Some((detail, line)) = failure {
                why.push('\n');
                why.push_str(&detail);
                (failed, strikes) = (Some((after, line)), 1);
            }
        }
        verify_ms += t.elapsed().as_millis();
        checks_out = results;
        manifest_out = changes;
        outcome
    };

    let step = runner.as_ref().map(|r| r.step.clone()).unwrap_or_default();
    let report = kernel::run(&goal, &mut hooks::Counted { model, step }, &mut tools, limits, &mut verifier);
    let mut hook_log = Vec::new();
    if let Some(r) = &runner {
        hook_log = r.log.take();
        hook_errors.append(&mut r.errors.borrow_mut());
    }
    for e in &hook_errors {
        log("hook_error", json!({"error": e}));
    }
    let sub_reports = sub_reports.take();
    let reproduced = bug.then(|| env.borrow().first_check.as_ref().and_then(|c| c.get()).is_some_and(|(failed, seen)| *failed && *seen == before));
    for s in &sub_reports {
        let sum = |f: fn(&bribey_core::Reply) -> Option<u64>| s.replies.iter().filter_map(f).sum::<u64>();
        log("subagent", json!({
            "id": s.id, "steps": s.steps, "outcome": s.outcome, "model_calls": s.replies.len(),
            "prompt_tokens": sum(|r| r.prompt_tokens), "completion_tokens": sum(|r| r.completion_tokens),
        }));
    }
    let outcome = report.outcome.clone().unwrap_or(Outcome::Error("kernel ended without an outcome".into()));
    log("kernel", json!({
        "outcome": outcome.label(), "steps": report.steps, "model_calls": report.model_calls,
        "invalid_actions": report.invalid_actions, "invalid_samples": report.invalid_samples,
        "prompt_tokens": report.prompt_tokens,
        "completion_tokens": report.completion_tokens, "tokens_unreported_calls": report.tokens_unreported_calls,
        "prompt_bytes": report.prompt_bytes, "tool_output_bytes": report.tool_output_bytes,
        "schema_bytes": report.schema_bytes, "observations_cut": report.observations_cut,
        "cached_prompt_tokens": report.cached_prompt_tokens, "tool_errors": report.tool_errors,
    }));

    let mut final_outcome = outcome;
    let mut applied = Vec::new();
    let mut fresh_pass = None;
    let mut patch_path = None;

    let mut verified = None;
    let mut test_changes = Changes::new();
    let mut tests_required = false;
    if final_outcome.is_success() {
        let (code, tests) = verify::split_candidate(&contract, &manifest_out, &spec.source, &spec.scratch);
        let cancel = spec.limits.cancel.clone().unwrap_or_default();
        let fresh = |set: &Changes| {
            verify::fresh_check(&spec.source, &spec.scratch, set, &contract, spec.check_timeout, &cancel)
                .map(|results| verify::checks_pass(&spec.contract, &results))
        };
        // Sealed before the checks, so a later change to the copy can never count as verified.
        let checked = Verified::seal(&spec.scratch, &manifest_out).and_then(|seal| {
            // Acceptance: the code changes alone, against the original tests.
            let original = fresh(&code)?;
            log("fresh_check", json!({"result": if original { "PASS" } else { "FAIL" }}));
            // Test edits are only offered if the whole change passes too.
            let whole = if tests.is_empty() {
                original
            } else {
                let pass = fresh(&manifest_out)?;
                log("tests_check", json!({"result": if pass { "PASS" } else { "FAIL" }}));
                pass
            };
            Ok((seal, original, whole))
        });
        match checked {
            Ok((seal, original, whole)) => {
                fresh_pass = Some(original && whole);
                if whole {
                    verified = Some(seal);
                }
                if !whole {
                    final_outcome = Outcome::NotDone("fresh-copy check failed: the change does not pass on its own".into());
                } else if !original {
                    tests_required = true;
                    let names: Vec<&str> = tests.keys().map(String::as_str).collect();
                    final_outcome = Outcome::NotDone(format!(
                        "the original tests fail; it passes only with its test changes ({}), which need approval",
                        names.join(", ")
                    ));
                }
                test_changes = tests;
            }
            Err(_) if spec.limits.cancel.as_ref().is_some_and(|c| c.load(std::sync::atomic::Ordering::SeqCst)) => {
                final_outcome = Outcome::Cancelled;
            }
            Err(e) => final_outcome = Outcome::Error(format!("fresh copy: {e}")),
        }
    }

    // A run that was not accepted may have edited after (or without) the last verification: look again.
    let mut keep_scratch = false;
    if !report.outcome.as_ref().is_some_and(Outcome::is_success) {
        match workspace::snapshot(&spec.scratch) {
            Ok(after) => manifest_out = changes::manifest(&before, &after),
            Err(_) => keep_scratch = true,
        }
    }
    // Saved before apply, while the originals are still unmodified.
    let mut candidate_path = keep_scratch.then(|| spec.scratch.clone());
    if let Some(l) = &spec.ledger {
        if !keep_scratch && (final_outcome.is_success() || !manifest_out.is_empty()) {
            match persist(spec, l, &manifest_out, verified.as_ref()) {
                Ok(dir) => {
                    patch_path = Some(dir.join("change.patch"));
                    candidate_path = Some(dir.join("candidate"));
                }
                Err(e) => {
                    log("save_failed", json!({"error": e}));
                    keep_scratch = true;
                    candidate_path = Some(spec.scratch.clone());
                    // Unsaved means no undo data: nothing may be applied or offered.
                    verified = None;
                    if final_outcome.is_success() || std::mem::take(&mut tests_required) {
                        final_outcome = Outcome::Error(format!("{e}; staged copy kept at {}", spec.scratch.display()));
                    }
                }
            }
        }
    }

    // After `persist`, which insists on creating the run folder itself.
    if let Some(l) = spec.ledger.as_ref().filter(|_| !hook_log.is_empty()) {
        if let Err(e) = write_hook_log(&l.parent().unwrap_or(Path::new("")).join(&spec.run_id), &hook_log) {
            log("hook_error", json!({"error": format!("hooks.jsonl: {e}")}));
        }
    }
    if let Some(l) = spec.ledger.as_ref().filter(|_| spec.limits.trace) {
        if let Err(e) = write_trace(&l.parent().unwrap_or(Path::new("")).join(&spec.run_id), &report.trace, &plugin_names) {
            log("trace_failed", json!({"error": e.to_string()}));
        }
    }

    if final_outcome.is_success() || tests_required {
        if let Some(p) = &spec.patch {
            let written = changes::patch(&spec.source, &spec.scratch, &manifest_out)
                .map_err(|e| format!("patch: {e}"))
                .and_then(|text| fs::write(p, text).map_err(|e| format!("patch file {}: {e}", p.display())));
            match written {
                Ok(()) => patch_path = Some(p.clone()),
                Err(e) => {
                    tests_required = false;
                    final_outcome = Outcome::Error(e);
                }
            }
        }
    }

    if (final_outcome.is_success() || tests_required) && spec.apply {
        let now = workspace::snapshot(&spec.source).map_err(|e| format!("reading originals: {e}"))?;
        let moved = changes::conflicts(&now, &before, &manifest_out);
        let deletions: Vec<String> = manifest_out
            .iter()
            .filter(|(_, k)| **k == Kind::Delete)
            .map(|(p, _)| p.clone())
            .collect();
        if !moved.is_empty() {
            final_outcome = Outcome::Conflict(format!("originals changed since staging: {}", moved.join(", ")));
        } else if !deletions.is_empty() && !spec.allow_delete {
            final_outcome = Outcome::NotDone(format!("deleting {} needs --allow-delete", deletions.join(", ")));
        } else if deletions.iter().any(|p| {
            let approved = consent(&policy, approver, "delete", p, &format!("Delete {p} in {}?", spec.source.display()));
            log("approval", json!({"action": "delete", "path": p, "approved": approved}));
            !approved
        }) {
            final_outcome = Outcome::NotDone("a deletion was not approved".into());
        } else if let Some(seal) = &verified {
            let mut set = manifest_out.clone();
            let mut approved = false;
            if !test_changes.is_empty() {
                let names: Vec<&str> = test_changes.keys().map(String::as_str).collect();
                let shown = names.join(", ");
                approved = consent(&policy, approver, "apply_tests", &shown, &format!("Apply the test changes too? {shown}"));
                log("approval", json!({"action": "tests", "paths": names, "approved": approved}));
                if !approved {
                    set.retain(|path, _| !test_changes.contains_key(path));
                }
            }
            if set.is_empty() && !test_changes.is_empty() {
                if !tests_required {
                    final_outcome = Outcome::NotDone("test changes were not approved; nothing was applied".into());
                }
            } else if (approved || !tests_required) && !set.is_empty() {
                match changes::apply_verified(&spec.source, &spec.scratch, &set, seal) {
                    Ok(list) => {
                        applied = list;
                        final_outcome = Outcome::Done;
                    }
                    Err(e) => final_outcome = Outcome::Error(e),
                }
            }
        }
    }
    log("finished", json!({
        "outcome": final_outcome.label(),
        "applied": applied.len(),
        "fresh_check": match fresh_pass { Some(true) => "PASS", Some(false) => "FAIL", None => "NOT_RUN" },
        "patch": patch_path.as_ref().map(|p| p.display().to_string()),
        "candidate": candidate_path.as_ref().map(|p| p.display().to_string()),
        "run_id": spec.run_id,
        "reproduced": reproduced,
        "started_at": started_at,
        "finished_at": unix_secs(),
        "identity": spec.identity,
        "wall_ms": started.elapsed().as_millis() as u64,
    }));
    if !keep_scratch {
        let _ = fs::remove_dir_all(&spec.scratch);
    }

    Ok(TaskReport {
        outcome: final_outcome,
        kernel: report,
        manifest: manifest_out,
        applied,
        checks: checks_out,
        skills_used,
        wall_ms: started.elapsed().as_millis(),
        stage_ms,
        verify_ms,
        fresh_pass,
        patch_path,
        candidate_path,
        verified,
        test_changes,
        tests_required,
        subagents: sub_reports,
        hook_errors,
        reproduced,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bribey_core::model::{ModelError, ToolSpec};
    use bribey_core::{Message, Reply};

    fn tree(name: &str) -> PathBuf {
        let root = std::env::temp_dir().join(format!("bribey-notes-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("a/b")).unwrap();
        root
    }

    #[test]
    fn notes_come_from_parents_root_first_up_to_home() {
        let root = tree("parents");
        fs::write(root.join("AGENTS.md"), "from-root").unwrap();
        fs::write(root.join("a/b/BRIBEY.md"), "from-leaf").unwrap();
        fs::write(root.join("a/b/AGENTS.md"), "shadowed").unwrap();
        let notes = project_notes(&root.join("a/b"), Some(&root), NOTES_CAP);
        assert!(notes.find("from-root").unwrap() < notes.find("from-leaf").unwrap(), "{notes}");
        // The path is printed with the OS separator, so build it from components.
        let leaf_note = format!("{}\">", Path::new("a").join("b").join("BRIBEY.md").display());
        assert!(notes.contains(&leaf_note) && !notes.contains("shadowed"), "{notes}");
        assert!(!project_notes(&root.join("a/b"), Some(&root.join("a")), NOTES_CAP).contains("from-root"));
        assert!(!project_notes(&root.join("a/b"), None, NOTES_CAP).contains("from-root"));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn no_notes_file_is_empty() {
        let root = tree("missing");
        assert_eq!(project_notes(&root.join("a/b"), Some(&root), NOTES_CAP), "");
        assert_eq!(project_notes(&root.join("no/such"), None, NOTES_CAP), "");
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn oversized_notes_are_cut_with_a_marker() {
        let root = tree("big");
        fs::write(root.join("BRIBEY.md"), "é".repeat(NOTES_CAP)).unwrap();
        let notes = project_notes(&root, None, NOTES_CAP);
        assert!(notes.contains("[truncated]") && notes.len() <= NOTES_CAP + 64, "{}", notes.len());
        fs::remove_dir_all(&root).unwrap();
    }

    /// Edits the file a rule denies, then gives up.
    struct Edits(u32);

    impl Model for Edits {
        fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.0 += 1;
            if self.0 > 1 {
                return Err(ModelError::other("stop"));
            }
            let text = r#"{"tool":"edit","args":{"path":"x.txt","old":"old","new":"new"}}"#.into();
            Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    #[test]
    fn a_project_rule_denies_the_tool_call_and_a_bad_rules_file_stops_the_run() {
        let root = tree("rules");
        let source = root.join("a");
        fs::create_dir_all(source.join(".bribey")).unwrap();
        fs::write(source.join("x.txt"), "old").unwrap();
        let rules = source.join(".bribey/permissions.toml");
        fs::write(&rules, "[[rule]]\naction = \"edit\"\npattern = \"x.*\"\neffect = \"deny\"\n").unwrap();
        let spec = TaskSpec {
            goal: "g".into(),
            source: source.clone(),
            scratch: root.join("scratch"),
            contract: Contract { checks: vec![vec!["true".into()]], allowed: vec!["x.txt".into()], ..Default::default() },
            limits: Limits::default(),
            apply: true,
            allow_delete: false,
            ledger: None,
            run_id: "t".into(),
            provider: "t".into(),
            patch: None,
            check_timeout: Duration::from_secs(5),
            identity: Value::Null,
        };
        let report = run_task(&spec, &mut Edits(0), &[], &mut crate::DenyAll).unwrap();
        assert_eq!(report.kernel.tool_errors, 1);
        assert!(report.manifest.is_empty());
        assert_eq!(fs::read_to_string(source.join("x.txt")).unwrap(), "old");

        fs::write(&rules, "nonsense").unwrap();
        let err = run_task(&spec, &mut Edits(0), &[], &mut crate::DenyAll).err().unwrap();
        assert!(err.contains("permissions.toml"), "{err}");
        fs::remove_dir_all(&root).unwrap();
    }

    struct Finishes(u32);

    impl Model for Finishes {
        fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.0 += 1;
            let text = r#"{"tool":"finish","args":{}}"#.into();
            Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    /// A check that creates `path` when it runs, with the rule that matches it and the text the audit log records.
    fn creating_check(path: &Path) -> (Vec<String>, &'static str, String) {
        let p = path.display().to_string();
        if cfg!(windows) {
            // `copy NUL` creates an empty file, as `touch` does on Unix.
            (["cmd", "/C", "copy", "NUL", &p].map(String::from).to_vec(), "cmd /C copy *", format!("cmd /C copy NUL {p}"))
        } else {
            (["touch", &p].map(String::from).to_vec(), "touch *", format!("touch {p}"))
        }
    }

    #[test]
    fn a_denied_check_does_not_run_on_finish() {
        let root = tree("check");
        let source = root.join("a");
        fs::create_dir_all(source.join(".bribey")).unwrap();
        let ran = root.join("ran");
        let (argv, pattern, audited) = creating_check(&ran);
        let rule = format!("[[rule]]\naction = \"check\"\npattern = \"{pattern}\"\neffect = \"deny\"\n");
        fs::write(source.join(".bribey/permissions.toml"), rule).unwrap();
        let spec = TaskSpec {
            goal: "g".into(),
            source,
            scratch: root.join("scratch"),
            contract: Contract { checks: vec![argv], ..Default::default() },
            limits: Limits::default(),
            apply: false,
            allow_delete: false,
            ledger: None,
            run_id: "t".into(),
            provider: "t".into(),
            patch: None,
            check_timeout: Duration::from_secs(5),
            identity: Value::Null,
        };
        let mut model = Finishes(0);
        let report = run_task(&spec, &mut model, &[], &mut crate::DenyAll).unwrap();
        assert!(matches!(report.outcome, Outcome::Blocked(_)), "{:?}", report.outcome);
        // A denied check ends the task before any model call is spent.
        assert!(model.0 == 0 && !ran.exists() && report.checks.is_empty());
        // Nor is the project copied and left behind.
        assert!(!spec.scratch.exists());
        let log = fs::read_to_string(permission::home().unwrap().join("audit.log")).unwrap();
        // The log is JSON, so Windows backslashes in the path appear escaped.
        let quoted = serde_json::to_string(&audited).unwrap();
        let escaped = &quoted[1..quoted.len() - 1];
        assert!(log.lines().any(|l| l.contains(escaped) && l.contains(r#""decision":"deny""#)), "{log}");
        fs::remove_dir_all(&root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_notes_file_is_refused() {
        let root = tree("link");
        fs::write(root.join("secret"), "do-not-read").unwrap();
        std::os::unix::fs::symlink(root.join("secret"), root.join("BRIBEY.md")).unwrap();
        assert_eq!(project_notes(&root, None, NOTES_CAP), "");
        fs::remove_dir_all(&root).unwrap();
    }

    /// Replaces one file and creates another, then finishes.
    struct Writes(u32);

    impl Model for Writes {
        fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.0 += 1;
            let text = match self.0 {
                1 => r#"{"tool":"write","args":{"path":"x.txt","content":"new","overwrite":true}}"#,
                2 => r#"{"tool":"write","args":{"path":"y.txt","content":"new"}}"#,
                _ => r#"{"tool":"finish","args":{}}"#,
            };
            Ok(Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn a_write_in_a_run_reaches_only_the_staged_copy() {
        let root = tree("staged-write");
        let source = root.join("a");
        fs::write(source.join("x.txt"), "old").unwrap();
        let spec = TaskSpec {
            goal: "g".into(),
            source: source.clone(),
            scratch: root.join("scratch"),
            contract: Contract { checks: vec![vec!["true".into()]], allowed: vec!["x.txt".into(), "y.txt".into()], allow_new_files: true, ..Default::default() },
            limits: Limits::default(),
            apply: false,
            allow_delete: false,
            ledger: None,
            run_id: "t".into(),
            provider: "t".into(),
            patch: None,
            check_timeout: Duration::from_secs(5),
            identity: Value::Null,
        };
        let report = run_task(&spec, &mut Writes(0), &[], &mut crate::DenyAll).unwrap();
        assert_eq!((report.outcome, report.kernel.tool_errors, report.manifest.len()), (Outcome::Done, 0, 2));
        assert_eq!(fs::read_to_string(source.join("x.txt")).unwrap(), "old");
        assert!(!source.join("y.txt").exists());
        fs::remove_dir_all(&root).unwrap();
    }

    /// Calls an old name, then stops; keeps the last request.
    struct Old(Vec<Message>, Vec<ToolSpec>);

    impl Model for Old {
        fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            let first = self.0.is_empty();
            (self.0, self.1) = (messages.to_vec(), tools.to_vec());
            if !first {
                return Err(ModelError::other("stop"));
            }
            let text = r#"{"tool":"search","args":{"text":"x"}}"#.into();
            Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    #[test]
    fn a_run_offers_the_new_names_and_points_an_old_one_to_them() {
        let root = tree("old-name");
        let spec = TaskSpec {
            goal: "g".into(),
            source: root.join("a"),
            scratch: root.join("scratch"),
            contract: Contract { checks: vec![vec!["true".into()]], ..Default::default() },
            limits: Limits::default(),
            apply: false,
            allow_delete: false,
            ledger: None,
            run_id: "t".into(),
            provider: "t".into(),
            patch: None,
            check_timeout: Duration::from_secs(5),
            identity: Value::Null,
        };
        let mut model = Old(vec![], vec![]);
        run_task(&spec, &mut model, &[], &mut crate::DenyAll).unwrap();
        assert!(model.0.last().unwrap().content.contains("search was renamed: use grep"));
        let offered: Vec<&str> = model.1.iter().map(|t| t.name.as_str()).collect();
        assert!(offered.contains(&"grep"), "{offered:?}");
        for gone in ["search", "create_file", "list_dir", "shell", "shell_output", "shell_stop", "fetch"] {
            assert!(!offered.contains(&gone), "{gone}");
        }
        let system = &model.0[0].content;
        assert!(system.lines().any(|l| l.starts_with("- grep (") && l.contains("pattern")), "{system}");
        fs::remove_dir_all(&root).unwrap();
    }

    struct Seen(Vec<Message>);

    impl Model for Seen {
        fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.0 = messages.to_vec();
            Err(ModelError::other("stop"))
        }
    }

    #[test]
    fn a_run_sends_the_notes_once() {
        let root = tree("run");
        fs::write(root.join("a/BRIBEY.md"), "run-note").unwrap();
        let spec = TaskSpec {
            goal: "g".into(),
            source: root.join("a"),
            scratch: root.join("scratch"),
            contract: Contract { checks: vec![vec!["true".into()]], allowed: vec![], protected: vec![], allow_new_files: false, require_change: false },
            limits: Limits::default(),
            apply: false,
            allow_delete: false,
            ledger: None,
            run_id: "t".into(),
            provider: "t".into(),
            patch: None,
            check_timeout: Duration::from_secs(5),
            identity: Value::Null,
        };
        let mut model = Seen(vec![]);
        run_task(&spec, &mut model, &[], &mut crate::DenyAll).unwrap();
        let all: String = model.0.iter().map(|m| m.content.as_str()).collect();
        assert_eq!(all.matches("run-note").count(), 1, "{all}");
        assert!(all.contains("Project notes (from BRIBEY.md):"));
        fs::remove_dir_all(&root).unwrap();
    }

    /// Never finishes: lists the folder again and again.
    struct Loops(u32);

    impl Model for Loops {
        fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.0 += 1;
            let text = format!(r#"{{"tool":"list","args":{{"depth":{}}}}}"#, self.0);
            Ok(Reply { text, tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    /// Edits one file twice in one call, then finishes.
    struct Multi;

    impl Model for Multi {
        fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            let text = if messages.len() == 2 {
                r#"{"tool":"multi_edit","args":{"path":"x.txt","edits":[{"old":"one","new":"1"},{"old":"two","new":"2"}]}}"#
            } else {
                r#"{"tool":"finish","args":{}}"#
            };
            Ok(Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    fn plain_spec(root: &Path) -> TaskSpec {
        TaskSpec {
            goal: "g".into(),
            source: root.join("a"),
            scratch: root.join("scratch"),
            contract: Contract { checks: vec![vec!["true".into()]], allowed: vec!["x.txt".into()], ..Default::default() },
            limits: Limits { max_steps: 3, ..Limits::default() },
            apply: true,
            allow_delete: false,
            ledger: None,
            run_id: "t".into(),
            provider: "t".into(),
            patch: None,
            check_timeout: Duration::from_secs(5),
            identity: Value::Null,
        }
    }

    /// Writes a file that does not exist, then finishes.
    struct Creates(u32);

    impl Model for Creates {
        fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.0 += 1;
            let text = if self.0 == 1 {
                r#"{"tool":"write","args":{"path":"x.txt","content":"FILEBODY"}}"#
            } else {
                assert!(messages.iter().any(|m| m.content.contains("--allow-new-files")));
                r#"{"tool":"finish","args":{}}"#
            };
            Ok(Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    #[test]
    fn the_trace_file_is_private_holds_no_values_and_is_only_written_when_asked() {
        let root = tree("trace");
        let mut spec = plain_spec(&root);
        spec.ledger = Some(root.join("runs/ledger.jsonl"));
        spec.apply = false;
        run_task(&spec, &mut Creates(0), &[], &mut crate::DenyAll).unwrap();
        assert!(!root.join("runs/t/trace.jsonl").exists());
        let _ = fs::remove_dir_all(root.join("runs"));
        spec.limits.trace = true;
        run_task(&spec, &mut Creates(0), &[], &mut crate::DenyAll).unwrap();
        let file = root.join("runs/t/trace.jsonl");
        let text = fs::read_to_string(&file).unwrap();
        assert!(!text.contains("FILEBODY") && !text.contains("x.txt"), "{text}");
        let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!((&first["action"], &first["arg_keys"], &first["result"]), (&json!("write"), &json!(["content", "path"]), &json!("refused")), "{text}");
        assert_eq!(first["error"], "creating <arg> is not allowed for this task (add --allow-new-files)");
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&file).unwrap().permissions()) & 0o777, 0o600);
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn a_looping_model_stops_at_the_step_cap() {
        let root = tree("loops");
        let mut model = Loops(0);
        let report = run_task(&plain_spec(&root), &mut model, &[], &mut crate::DenyAll).unwrap();
        assert_eq!(report.outcome, Outcome::NotDone("step budget exhausted".into()));
        assert_eq!((model.0, report.kernel.steps), (3, 3));
        fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn a_run_can_multi_edit() {
        let root = tree("multi");
        fs::write(root.join("a/x.txt"), "one two").unwrap();
        let report = run_task(&plain_spec(&root), &mut Multi, &[], &mut crate::DenyAll).unwrap();
        assert_eq!((report.outcome, report.kernel.tool_errors), (Outcome::Done, 0));
        assert_eq!(fs::read_to_string(root.join("a/x.txt")).unwrap(), "1 2");
        fs::remove_dir_all(&root).unwrap();
    }
    /// Plays its script, then repeats the last action; keeps the last request.
    struct Script(Vec<&'static str>, Vec<String>);

    impl Model for Script {
        fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.1 = messages.iter().map(|m| m.content.clone()).collect();
            let text = if self.0.len() > 1 { self.0.remove(0) } else { self.0[0] };
            Ok(Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    const FINISH: &str = r#"{"tool":"finish","args":{}}"#;
    const EXPLAINED: &str = r#"{"tool":"finish","args":{"message":"ran the check: it passes"}}"#;

    fn reproduce(name: &str, goal: &str, check: &[&str], script: Vec<&'static str>) -> (TaskReport, Vec<String>) {
        let root = tree(name);
        fs::write(root.join("a/x.txt"), "old").unwrap();
        let mut spec = plain_spec(&root);
        spec.goal = goal.into();
        spec.limits.max_steps = 6;
        spec.contract.checks = vec![check.iter().map(|s| s.to_string()).collect()];
        spec.contract.require_change = true;
        let mut model = Script(script, vec![]);
        let report = run_task(&spec, &mut model, &[], &mut crate::DenyAll).unwrap();
        fs::remove_dir_all(&root).unwrap();
        (report, model.1)
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses sh/true")]
    fn a_bug_goal_whose_check_already_passes_is_refused_until_the_model_says_what_it_verified() {
        let (report, seen) = reproduce("passing", "Fix the crash", &["true"], vec![FINISH, EXPLAINED]);
        assert!(seen[1].contains("call run_check before editing"), "{}", seen[1]);
        let refusal = seen.iter().find(|m| m.contains("REPRODUCE_FIRST_NOT_FAILING")).unwrap();
        assert!(refusal.contains("the check already passes; state what was verified or finish with status done and a message"), "{refusal}");
        assert!(!refusal.contains("Fix it"), "{refusal}");
        assert_eq!((report.outcome, report.reproduced, report.kernel.steps), (Outcome::AlreadySatisfied, Some(false), 2));
        assert_eq!(report.kernel.message.as_deref(), Some("ran the check: it passes"));
        // Without a message it stays refused.
        let (report, _) = reproduce("silent", "the build is broken", &["true"], vec![FINISH]);
        assert!(!report.outcome.is_success(), "{:?}", report.outcome);
        // Having run the check itself, the model may explain at once.
        let (report, _) = reproduce("told", "it fails", &["true"], vec![r#"{"tool":"run_check","args":{}}"#, EXPLAINED]);
        assert_eq!((report.outcome, report.kernel.steps), (Outcome::AlreadySatisfied, 2));
        // Without a message it is refused.
        let (report, _) = reproduce("ran", "it fails", &["true"], vec![r#"{"tool":"run_check","args":{}}"#, FINISH, EXPLAINED]);
        assert_eq!((report.outcome, report.reproduced, report.kernel.steps), (Outcome::AlreadySatisfied, Some(false), 3));
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses sh/true")]
    fn a_blocked_finish_ends_a_bug_run_that_reproduced_nothing() {
        const BLOCKED: &str = r#"{"tool":"finish","args":{"status":"blocked","message":"cannot see the failure"}}"#;
        let (report, _) = reproduce("blocked", "fix this bug", &["true"], vec![BLOCKED]);
        assert!(matches!(&report.outcome, Outcome::NotDone(w) if w.contains("cannot see the failure")), "{:?}", report.outcome);
        assert_eq!((report.reproduced, report.kernel.steps), (Some(false), 1));
        // Also right after the refusal.
        let (report, _) = reproduce("refused-blocked", "fix this bug", &["true"], vec![FINISH, BLOCKED]);
        assert!(matches!(&report.outcome, Outcome::NotDone(w) if w.contains("cannot see the failure")), "{:?}", report.outcome);
        assert_eq!((report.reproduced, report.kernel.steps), (Some(false), 2));
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses grep")]
    fn a_reproduced_bug_is_recorded_and_other_goals_are_left_alone() {
        const RUN: &str = r#"{"tool":"run_check","args":{}}"#;
        const EDIT: &str = r#"{"tool":"edit","args":{"path":"x.txt","old":"old","new":"new"}}"#;
        let (report, _) = reproduce("red", "fix this bug", &["grep", "-q", "new", "x.txt"], vec![RUN, EDIT, FINISH]);
        assert_eq!((report.outcome, report.reproduced), (Outcome::Done, Some(true)));
        // Edited first: a later green check reproduces nothing, and the change is still judged as usual.
        let (report, _) = reproduce("late", "fix this bug", &["true"], vec![EDIT, FINISH]);
        assert_eq!((report.outcome, report.reproduced), (Outcome::Done, Some(false)));
        // `prefix` and `debug` are not bug words.
        let (report, seen) = reproduce("plain", "add a prefix to the debug output", &["true"], vec![EDIT, FINISH]);
        assert_eq!((report.outcome, report.reproduced), (Outcome::Done, None));
        assert!(!seen[1].contains("run_check before editing"), "{}", seen[1]);
    }

}
