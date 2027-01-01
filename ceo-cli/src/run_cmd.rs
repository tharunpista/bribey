//! `ceo run`: one task on a workspace. The model never sees the checks' hidden content and never edits the original.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use ceo_core::kernel::parse_action;
use ceo_core::model::{ModelError, ToolSpec};
use ceo_core::{Limits, Message, Model, Reply};
use ceo_harness::ledger::Ledger;
use ceo_harness::{run_task, skills, Approver, Contract, TaskReport, TaskSpec, TerminalApprover};
use ceo_providers::{default_profiles, Profile, ProviderModel};
use serde_json::json;

pub struct RunArgs {
    pub provider: String,
    pub workspace: PathBuf,
    pub goal: String,
    pub checks: Vec<Vec<String>>,
    pub allowed: Vec<String>,
    pub protected: Vec<String>,
    pub apply: bool,
    pub allow_new_files: bool,
    pub allow_delete: bool,
    /// Refuse to run checks unless an OS sandbox is active.
    pub require_sandbox: bool,
    pub max_steps: u32,
    pub skills_dir: PathBuf,
    pub keep_recent: Option<usize>,
    pub token_budget: Option<u64>,
    /// Wall-clock limit in seconds; default 600.
    pub time_limit: Option<u64>,
    pub old_bytes: Option<usize>,
    pub patch: Option<PathBuf>,
}

/// Adds who answered to the report and appends it, with the cost, to the ledger. Unknown values stay null.
fn record_route(report: &mut TaskReport, model: &ProviderModel, spec: &TaskSpec) -> Result<(), String> {
    report.kernel.served_by = model.served_by.clone();
    let Some(path) = &spec.ledger else { return Ok(()) };
    Ledger::open(path)
        .and_then(|l| l.record("route", json!({
            "run": spec.run_id, "provider": spec.provider,
            "requested_model": model.profile.chosen_model(),
            "served_by": report.kernel.served_by, "cost_usd": report.kernel.cost_usd,
        })))
        .map_err(|e| format!("ledger: {e}"))
}

static CANCEL: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// First Ctrl-C during the model loop asks it to stop. A second one, or one outside the loop (staging, fresh
/// check, approval, apply), kills the process as usual, because nothing there reads the flag.
// shortcut: a check already running finishes (or times out) first; pass the flag to the harness to stop it.
#[cfg(target_os = "linux")]
extern "C" fn on_interrupt(_: libc::c_int) {
    // Only atomics, signal and raise: all safe inside a signal handler.
    let watched = ceo_core::kernel::ACTIVE.load(Ordering::SeqCst);
    if !watched || CANCEL.get().is_none_or(|c| c.swap(true, Ordering::SeqCst)) {
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
    }
}

fn cancel_on_ctrl_c() -> Arc<AtomicBool> {
    let flag = CANCEL.get_or_init(Arc::default).clone();
    #[cfg(target_os = "linux")]
    unsafe {
        libc::signal(libc::SIGINT, on_interrupt as *const () as libc::sighandler_t);
    }
    flag
}

/// Forwards to the real model and reports each requested tool action (name and target, never file contents).
struct Watched<'a> {
    model: ProviderModel,
    started: bool,
    progress: &'a mut dyn FnMut(String),
    /// The task list last reported, so an unchanged one is not printed again.
    plan: String,
}

impl Model for Watched<'_> {
    fn supports_tools(&self) -> bool {
        self.model.supports_tools()
    }

    fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], max_tokens: u32) -> Result<Reply, ModelError> {
        if !std::mem::replace(&mut self.started, true) {
            (self.progress)("project staged; model working".into());
        }
        let reply = self.model.complete(messages, tools, max_tokens)?;
        let action = match &reply.tool_call {
            Some(tc) => Some((tc.name.clone(), tc.args.clone())),
            None => parse_action(&reply.text).map(|v| (v["tool"].as_str().unwrap_or("?").to_string(), v["args"].clone())),
        };
        let report = match action {
            Some((name, _)) if name == "finish" => "finish: running checks".into(),
            Some((name, args)) if name == "todo" => match ceo_harness::tools::todo(&args) {
                Ok(list) if list == self.plan => return Ok(reply),
                Ok(list) => {
                    let line = format!("plan: {}", list.lines().last().unwrap_or_default());
                    self.plan = list;
                    line
                }
                Err(e) => format!("tool todo -> {e}"),
            },
            Some((name, args)) => {
                let target = ["path", "text", "name"].iter().find_map(|k| args[k].as_str()).unwrap_or("");
                format!("tool {name} {}", target.chars().take(80).collect::<String>())
            }
            None => "invalid reply from the model".into(),
        };
        (self.progress)(report);
        Ok(reply)
    }
}

/// One run through the harness, for `bribey run` and the terminal's `/task`. Prints nothing itself; the second
/// value is a non-fatal ledger warning.
#[allow(clippy::too_many_arguments)]
pub(crate) fn execute(
    args: RunArgs,
    profile: Profile,
    cancel: Arc<AtomicBool>,
    approver: &mut dyn Approver,
    ledger: PathBuf,
    run_id: String,
    progress: &mut dyn FnMut(String),
) -> Result<(TaskReport, Option<String>), String> {
    if args.require_sandbox && ceo_harness::verify::sandbox_mode() == "none" {
        return Err("no OS sandbox is available here (bubblewrap cannot create namespaces), and --require-sandbox was given".into());
    }
    // Refuse before any model call is spent.
    ceo_harness::verify::check_gate()?;
    // Identity of the route that answers: access kind, wire, configured model.
    let identity = json!({
        "access": format!("{:?}", profile.access), "wire": format!("{:?}", profile.wire),
        "model_configured": profile.model,
        // Lands in the ledger's `finished` event.
        "sandbox": ceo_harness::verify::sandbox_label(),
    });
    let provider = profile.name.clone();
    let mut model = ProviderModel::for_actions(profile, Duration::from_secs(600));
    model.cancel = Some(cancel.clone());
    let available = skills::load_dir(&args.skills_dir).unwrap_or_default();
    // Per run, not per process: a second run must not wipe a staged copy kept after a failed save.
    let scratch = std::env::temp_dir().join(format!("ceo-run-{run_id}"));
    let spec = TaskSpec {
        goal: args.goal,
        source: args.workspace,
        contract: Contract {
            checks: args.checks,
            allowed: args.allowed,
            protected: args.protected,
            require_change: true,
            allow_new_files: args.allow_new_files,
        },
        apply: args.apply,
        limits: {
            let mut l = Limits { max_steps: args.max_steps, ..Limits::default() };
            if let Some(k) = args.keep_recent { l.keep_recent_observations = k; }
            if let Some(t) = args.token_budget { l.max_total_tokens = t; }
            if let Some(s) = args.time_limit { l.deadline = std::time::Duration::from_secs(s); }
            if let Some(b) = args.old_bytes { l.old_observation_bytes = b; }
            l.cancel = Some(cancel);
            l
        },
        check_timeout: Duration::from_secs(120),
        scratch,
        ledger: Some(ledger),
        patch: args.patch,
        provider,
        identity,
        run_id,
        allow_delete: args.allow_delete,
    };
    let mut watched = Watched { model, started: false, progress, plan: String::new() };
    let mut report = run_task(&spec, &mut watched, &available, approver)?;
    // Not fatal: the run may already be applied, so its summary must still be shown.
    let warning = record_route(&mut report, &watched.model, &spec).err();
    Ok((report, warning))
}

/// Unique within the process and across processes; groups a run's ledger events and names its folders.
pub(crate) fn new_run_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("{}-{millis}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst))
}

pub fn run(args: RunArgs) -> Result<i32, String> {
    let profile = default_profiles()
        .into_iter()
        .find(|p| p.name == args.provider)
        .ok_or_else(|| format!("unknown provider {}", args.provider))?;
    let ledger = std::env::current_dir().map_err(|e| e.to_string())?.join("runs/ledger.jsonl");
    let run_id = new_run_id();
    let (report, warning) =
        execute(args, profile.clone(), cancel_on_ctrl_c(), &mut TerminalApprover, ledger, run_id.clone(), &mut |_| {})?;
    if let Some(e) = warning {
        eprintln!("warning: {e}");
    }
    let k = &report.kernel;
    // Identity of the route that answered: access kind, wire, configured model, and whether the provider reported tokens.
    let token_source = if k.model_calls == 0 || k.tokens_unreported_calls >= k.model_calls {
        "none"
    } else if k.tokens_unreported_calls == 0 {
        "reported"
    } else {
        "partial"
    };
    let fresh_check = match report.fresh_pass {
        Some(true) => "PASS",
        Some(false) => "FAIL",
        None => "NOT_RUN",
    };
    let summary = json!({
        "run_id": run_id,
        "provider": profile.name,
        "sandbox": ceo_harness::verify::sandbox_label(),
        "identity": {
            "access": format!("{:?}", profile.access), "wire": format!("{:?}", profile.wire),
            "model_configured": profile.model, "token_source": token_source,
        },
        "requested_model": profile.chosen_model(),
        "served_by": k.served_by,
        "cost_usd": k.cost_usd,
        "outcome": report.outcome.label(),
        "fresh_check": fresh_check,
        "applied": !report.applied.is_empty(),
        "patch": report.patch_path.as_ref().map(|p| p.display().to_string()),
        "reason": match &report.outcome {
            ceo_core::Outcome::NotDone(r) | ceo_core::Outcome::Blocked(r) | ceo_core::Outcome::Conflict(r) | ceo_core::Outcome::Error(r) => r.clone(),
            _ => String::new(),
        },
        "applied_files": report.applied,
        "manifest": report.manifest.iter().map(|(p, k)| format!("{k:?} {p}")).collect::<Vec<_>>(),
        "skills_used": report.skills_used,
        "kernel": {
            "steps": k.steps, "model_calls": k.model_calls, "invalid_actions": k.invalid_actions,
            "prompt_tokens": k.prompt_tokens, "completion_tokens": k.completion_tokens,
            "tokens_unreported_calls": k.tokens_unreported_calls,
            "prompt_bytes": k.prompt_bytes, "tool_output_bytes": k.tool_output_bytes,
            "schema_bytes": k.schema_bytes, "observations_cut": k.observations_cut,
            "cached_prompt_tokens": k.cached_prompt_tokens, "tool_errors": k.tool_errors,
        },
        "timing_ms": {"wall": report.wall_ms as u64, "stage": report.stage_ms as u64, "verify": report.verify_ms as u64},
        "checks": report.checks.iter().map(|c| json!({"argv": c.argv, "code": c.code, "timed_out": c.timed_out})).collect::<Vec<_>>(),
    });
    println!("{}", serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?);
    Ok(if report.outcome.is_success() { 0 } else { 1 })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    #[test]
    fn an_unchanged_task_list_is_printed_once() {
        let dir = std::env::temp_dir().join(format!("bribey-plan-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("claude.sh");
        std::fs::write(&cli, r#"#!/bin/sh
if [ "$1" = auth ]; then echo '{"loggedIn": true}'; exit 0; fi
cat >/dev/null
printf '%s\n' '{"result":"{\"tool\":\"todo\",\"args\":{\"items\":[{\"text\":\"a\",\"status\":\"doing\"}]}}"}'
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut profile = default_profiles().into_iter().find(|p| format!("{:?}", p.wire) == "ClaudeCli").unwrap();
        profile.bin = cli.display().to_string();
        let model = ProviderModel::for_actions(profile, Duration::from_secs(20));
        let mut lines = Vec::new();
        let mut progress = |l: String| lines.push(l);
        let mut watched = Watched { model, started: true, progress: &mut progress, plan: String::new() };
        let ask = [Message { role: ceo_core::Role::User, content: "go".into() }];
        for _ in 0..2 {
            watched.complete(&ask, &[], 100).unwrap();
        }
        assert_eq!(lines, ["plan: 0 of 1 done"]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_run_report_and_ledger_carry_served_by_and_summed_cost() {
        let dir = std::env::temp_dir().join(format!("bribey-route-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("src")).unwrap();
        // A fake `claude`: answers the sign-in check, then always says "finish".
        let cli = dir.join("claude.sh");
        std::fs::write(&cli, r#"#!/bin/sh
if [ "$1" = auth ]; then echo '{"loggedIn": true}'; exit 0; fi
cat >/dev/null
printf '%s\n' '{"result":"{\"tool\":\"finish\",\"args\":{}}","total_cost_usd":0.25,"modelUsage":{"claude-fake":{"outputTokens":5}}}'
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut profile = default_profiles().into_iter().find(|p| format!("{:?}", p.wire) == "ClaudeCli").unwrap();
        profile.bin = cli.display().to_string();
        profile.model = "opus".into();
        let mut model = ProviderModel::for_actions(profile, Duration::from_secs(20));
        let spec = TaskSpec {
            goal: "g".into(),
            source: dir.join("src"),
            contract: Contract { checks: vec![vec!["true".into()]], allowed: vec![], protected: vec![], require_change: true, allow_new_files: false },
            apply: false,
            limits: Limits { max_steps: 2, ..Limits::default() },
            check_timeout: Duration::from_secs(20),
            scratch: dir.join("scratch"),
            ledger: Some(dir.join("runs/ledger.jsonl")),
            patch: None,
            provider: "fake".into(),
            identity: json!({}),
            run_id: "r1".into(),
            allow_delete: false,
        };
        let mut report = run_task(&spec, &mut model, &[], &mut TerminalApprover).unwrap();
        record_route(&mut report, &model, &spec).unwrap();
        assert_eq!(report.kernel.served_by.as_deref(), Some("claude-fake"), "{:?}", report.outcome.label());
        assert_eq!(report.kernel.cost_usd, Some(0.5));
        let ledger = std::fs::read_to_string(dir.join("runs/ledger.jsonl")).unwrap();
        let last: serde_json::Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
        assert_eq!((&last["requested_model"], &last["served_by"], &last["cost_usd"]), (&json!("opus"), &json!("claude-fake"), &json!(0.5)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
