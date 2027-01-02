//! `bribey run`: one task on a workspace. The model never sees the checks' hidden content and never edits the original.

use std::io::IsTerminal;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use bribey_core::kernel::parse_action;
use bribey_core::model::{ModelError, ToolSpec};
use bribey_core::{Limits, Message, Model, Reply};
use bribey_harness::ledger::Ledger;
use bribey_harness::tools::Ask;
use bribey_harness::subagents::{self, Subagents, MAX_PARALLEL};
use bribey_harness::{cost, skills, Approver, Contract, TaskReport, TaskSpec, TerminalApprover};
use bribey_providers::{default_profiles, Profile, ProviderModel, Wire};
use serde_json::json;

use crate::context;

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
    /// Read-only subagents the lead model may start; 0 offers none.
    pub subagents: u32,
    /// Write `trace.jsonl` into the run folder.
    pub trace: bool,
    /// The goal is a question: no change is needed.
    pub answer: bool,
    /// `ask_user` reads stdin even when it is not a terminal.
    pub interactive: bool,
}

/// The user of `bribey run`: the question on stderr (stdout carries the JSON), one line from stdin.
fn stdin_ask() -> Ask {
    Box::new(|question| {
        eprint!("{question}\nanswer> ");
        let mut line = String::new();
        (std::io::stdin().read_line(&mut line).ok()? > 0).then_some(line)
    })
}

/// What a run cost: the lead's calls, each subagent's, and the sum.
struct RunCost {
    lead: cost::Cost,
    each: Vec<(String, cost::Total)>,
    theirs: cost::Total,
    usd: Option<f64>,
    line: String,
    unreported: u32,
}

fn run_cost(label: &str, report: &TaskReport) -> RunCost {
    let (lead, lead_unreported) = cost::for_run(label, &report.kernel);
    let (each, theirs) = subagents::totals(&report.subagents, label);
    let (mut usd, mut line, mut unreported) = (lead.usd, lead.line(), lead_unreported);
    if !report.subagents.is_empty() {
        let mut run = theirs;
        // A lead with no usage at all is already counted as unreported, not also as unpriced.
        if lead.usd.is_some() || lead_unreported == 0 {
            run.add(&lead);
        }
        run.unreported += lead_unreported;
        (usd, line, unreported) = (run.dollars(), run.line(), run.unreported);
    }
    RunCost { lead, each, theirs, usd, line, unreported }
}

/// The name a run is priced under.
fn price_label<'a>(profile: &'a Profile, served_by: Option<&'a str>) -> &'a str {
    if profile.access == bribey_providers::Access::Local { "local" } else { served_by.or(profile.chosen_model()).unwrap_or("unknown") }
}

/// Adds who answered to the report and appends it, with the cost, to the ledger. Unknown values stay null.
fn record_route(report: &mut TaskReport, model: &ProviderModel, spec: &TaskSpec) -> Result<(), String> {
    report.kernel.served_by = model.served_by.clone();
    let Some(path) = &spec.ledger else { return Ok(()) };
    Ledger::open(path)
        .and_then(|l| l.record("route", json!({
            "run": spec.run_id, "provider": spec.provider,
            "requested_model": model.profile.chosen_model(),
            "served_by": report.kernel.served_by,
            "cost_usd": run_cost(price_label(&model.profile, report.kernel.served_by.as_deref()), report).usd,
        })))
        .map_err(|e| format!("ledger: {e}"))
}

static CANCEL: OnceLock<Arc<AtomicBool>> = OnceLock::new();

/// First Ctrl-C during the model loop or a check asks it to stop. A second one, or one anywhere else (staging,
/// approval, apply), kills the process as usual, because nothing there reads the flag.
#[cfg(unix)]
extern "C" fn on_interrupt(_: libc::c_int) {
    // Only atomics, signal and raise: all safe inside a signal handler.
    let watched = bribey_core::kernel::ACTIVE.load(Ordering::SeqCst) || bribey_harness::verify::CHECKING.load(Ordering::SeqCst) > 0;
    if !watched || CANCEL.get().is_none_or(|c| c.swap(true, Ordering::SeqCst)) {
        unsafe {
            libc::signal(libc::SIGINT, libc::SIG_DFL);
            libc::raise(libc::SIGINT);
        }
    }
}

/// Windows console handler. Same rule as `on_interrupt`: the first Ctrl-C while a model call or check runs
/// sets the cancel flag and is handled (returns TRUE); anything else returns FALSE so Windows ends the process.
#[cfg(windows)]
unsafe extern "system" fn on_console_ctrl(event: u32) -> i32 {
    const CTRL_C_EVENT: u32 = 0;
    const CTRL_BREAK_EVENT: u32 = 1;
    if event != CTRL_C_EVENT && event != CTRL_BREAK_EVENT {
        return 0;
    }
    let watched = bribey_core::kernel::ACTIVE.load(Ordering::SeqCst) || bribey_harness::verify::CHECKING.load(Ordering::SeqCst) > 0;
    // Short-circuit like on_interrupt: the flag is only touched while something is watching it.
    if !watched {
        return 0;
    }
    i32::from(CANCEL.get().is_some_and(|c| !c.swap(true, Ordering::SeqCst)))
}

pub(crate) fn cancel_on_ctrl_c() -> Arc<AtomicBool> {
    let flag = CANCEL.get_or_init(Arc::default).clone();
    #[cfg(unix)]
    unsafe {
        libc::signal(libc::SIGINT, on_interrupt as *const () as libc::sighandler_t);
    }
    #[cfg(windows)]
    // SAFETY: the handler only reads and sets atomics, so it is safe to run on Windows' console thread.
    unsafe {
        windows_sys::Win32::System::Console::SetConsoleCtrlHandler(Some(on_console_ctrl), 1);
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
    /// The run ledger and id, for compaction events.
    log: (PathBuf, String),
    /// Message lengths of the last request, to log each cut once.
    sent: Vec<usize>,
}

impl Watched<'_> {
    /// The kernel cuts old tool results and replies in what it sends; this records the ones cut since the last request.
    fn record_cuts(&mut self, messages: &[Message]) {
        let (mut cuts, mut omitted, mut added) = (0, 0, 0);
        for (i, m) in messages.iter().enumerate() {
            if self.sent.get(i) == Some(&m.content.len()) {
                continue;
            }
            let Some(rest) = m.content.strip_prefix("[earlier tool result, cut] ").or_else(|| m.content.strip_prefix("[earlier reply, cut] ")) else { continue };
            let Some((head, n)) = rest.strip_suffix(" bytes omitted]").and_then(|r| r.rsplit_once("\n[truncated: ")) else { continue };
            let Ok(n) = n.parse::<usize>() else { continue };
            cuts += 1;
            omitted += head.len() + n;
            added += m.content.len();
        }
        self.sent = messages.iter().map(|m| m.content.len()).collect();
        if cuts == 0 {
            return;
        }
        let after: usize = self.sent.iter().sum();
        let mut event = context::compaction("cut", (messages.len(), messages.len()), (after + omitted - added, after), None);
        event["run"] = self.log.1.clone().into();
        if let Err(e) = Ledger::open(&self.log.0).and_then(|l| l.record("compaction", event)) {
            (self.progress)(format!("compaction not logged: {e}"));
        }
    }
}

impl Model for Watched<'_> {
    fn supports_tools(&self) -> bool {
        self.model.supports_tools()
    }

    fn accepts_images(&self) -> bool {
        self.model.accepts_images()
    }

    fn requested_model(&self) -> Option<String> {
        self.model.requested_model()
    }

    fn served_by(&self) -> Option<String> {
        self.model.served_by()
    }

    fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], max_tokens: u32) -> Result<Reply, ModelError> {
        if !std::mem::replace(&mut self.started, true) {
            (self.progress)("project staged; model working".into());
        }
        self.record_cuts(messages);
        let reply = self.model.complete(messages, tools, max_tokens)?;
        let action = match &reply.tool_call {
            Some(tc) => Some((tc.name.clone(), tc.args.clone())),
            None => parse_action(&reply.text).map(|v| (v["tool"].as_str().unwrap_or("?").to_string(), v["args"].clone())),
        };
        let report = match action {
            Some((name, _)) if name == "finish" => "finish: running checks".into(),
            Some((name, args)) if name == "todo" => match bribey_harness::tools::todo(&args) {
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

/// One run through the harness, for `bribey run`. Prints nothing itself; the second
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
    ask: Option<Ask>,
    checkpoint: Option<String>,
) -> Result<(TaskReport, Option<String>), String> {
    if matches!(profile.wire, bribey_providers::Wire::ClaudeCli | bribey_providers::Wire::CodexCli | bribey_providers::Wire::GenericCli) {
        if let Some(home) = bribey_harness::permission::home() {
            bribey_harness::permission::route_audit(&home, &profile.name);
        }
    }
    if args.require_sandbox && bribey_harness::verify::sandbox_mode() == "none" {
        return Err(format!("no OS sandbox is available on this {} host (needs Linux with Landlock ABI 3+ and seccomp, or macOS with sandbox-exec), and --require-sandbox was given", std::env::consts::OS));
    }
    // Refuse before any model call is spent.
    bribey_harness::verify::check_gate()?;
    // Identity of the route that answers: access kind, wire, configured model.
    let identity = json!({
        "access": format!("{:?}", profile.access), "wire": format!("{:?}", profile.wire),
        "model_configured": profile.model,
        // Lands in the ledger's `finished` event.
        "sandbox": bribey_harness::verify::sandbox_label(),
    });
    let provider = profile.name.clone();
    // Only an in-process model's window is known.
    let window = (profile.wire == Wire::Gguf).then(|| profile.n_ctx.max(0) as usize);
    // A subagent answers in plain text, so no JSON mode. One at a time for an in-process model.
    let subagents = (args.subagents > 0).then(|| {
        let (profile, cancel) = (profile.clone(), cancel.clone());
        Subagents {
            max_jobs: args.subagents,
            parallel: if profile.wire == Wire::Gguf { 1 } else { MAX_PARALLEL },
            model: Box::new(move || {
                let mut model = ProviderModel::new(profile.clone(), Duration::from_secs(600));
                model.cancel = Some(cancel.clone());
                Box::new(model) as Box<dyn Model + Send>
            }),
        }
    });
    let home = bribey_harness::permission::home();
    let _events = crate::memory::open_events(home.as_deref(), &args.workspace, &profile);
    let mut model = ProviderModel::for_actions(profile, Duration::from_secs(600));
    model.cancel = Some(cancel.clone());
    let available = skills::load_dir(&args.skills_dir).unwrap_or_default();
    // Per run, not per process: a second run must not wipe a staged copy kept after a failed save.
    let scratch = std::env::temp_dir().join(format!("ceo-run-{run_id}"));
    let memory = bribey_harness::company::dir().filter(|_| !args.answer);
    let history = memory.as_ref().filter(|_|checkpoint.is_none()).map(|d| bribey_harness::company::learning::recall(d, &args.workspace)).unwrap_or_default();
    let spec = TaskSpec {
        goal: if args.answer { args.goal + bribey_harness::company::ceo::ANSWER_NOTE } else { args.goal + &history },
        source: args.workspace,
        contract: Contract {
            checks: args.checks,
            allowed: args.allowed,
            protected: args.protected,
            require_change: !args.answer,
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
            l.context_tokens = window;
            l.trace = args.trace;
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
    let log = (spec.ledger.clone().unwrap_or_default(), spec.run_id.clone());
    let mut watched = Watched { model, started: false, progress, plan: String::new(), log, sent: Vec::new() };
    let store = checkpoint.map(|name| EditStore::open(&name, &spec.source, spec.apply)).transpose()?;
    let mut report = bribey_harness::run::run_task_limited(&spec, &mut watched, &available, approver, subagents, None, ask, store)?;
    if !report.applied.is_empty() {
        let _ = bribey_core::events::emit("changed", json!({"files": report.applied}));
    }
    // Not fatal: the run may already be applied, so its summary must still be shown.
    let mut warnings = report.hook_errors.clone();
    if let Some(dir)=memory {
        warnings.extend(bribey_harness::company::learning::observe(&dir,&spec.source,&report,true).err());
    }
    warnings.extend(record_route(&mut report, &watched.model, &spec).err());
    let warning = (!warnings.is_empty()).then(|| warnings.join("; "));
    Ok((report, warning))
}

/// The end of each check's stdout and stderr, where a failure says why, at most 2000 bytes.
fn checks_json(checks: &[bribey_harness::verify::CheckResult]) -> Vec<serde_json::Value> {
    const MAX: usize = 2000;
    let entry = |c: &bribey_harness::verify::CheckResult| {
        let mut from = c.output.len().saturating_sub(MAX);
        while !c.output.is_char_boundary(from) {
            from += 1;
        }
        json!({"argv": c.argv, "code": c.code, "timed_out": c.timed_out, "output": &c.output[from..], "output_truncated": from > 0})
    };
    checks.iter().map(entry).collect()
}

/// Unique within the process and across processes; groups a run's ledger events and names its folders.
pub(crate) fn new_run_id() -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let millis = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
    format!("{}-{millis}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst))
}

pub fn run(args: RunArgs, checkpoint: Option<String>) -> Result<i32, String> {
    let profile = default_profiles()
        .into_iter()
        .find(|p| p.name == args.provider)
        .ok_or_else(|| format!("unknown provider {}", args.provider))?;
    let ledger = std::env::current_dir().map_err(|e| e.to_string())?.join("runs/ledger.jsonl");
    let run_id = new_run_id();
    let terminal = std::io::stdin().is_terminal() && std::io::stderr().is_terminal();
    let ask = (args.interactive || terminal).then(stdin_ask);
    let (report, warning) =
        execute(args, profile.clone(), cancel_on_ctrl_c(), &mut TerminalApprover, ledger, run_id.clone(), &mut |_| {}, ask, checkpoint)?;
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
    let cost = run_cost(price_label(&profile, k.served_by.as_deref()), &report);
    let delegated = (!report.subagents.is_empty()).then(|| json!({
        "lead_cost_line": cost.lead.line(),
        "cost_line": cost.theirs.line(),
        "jobs": report.subagents.iter().zip(&cost.each).map(|(s, (id, own))| json!({
            "id": id, "steps": s.steps, "outcome": s.outcome, "model_calls": s.replies.len(),
            "cost_usd": own.dollars(), "cost_line": own.line(), "cost_unreported_calls": own.unreported,
        })).collect::<Vec<_>>(),
    }));
    let summary = json!({
        "run_id": run_id,
        "provider": profile.name,
        "sandbox": bribey_harness::verify::sandbox_label(),
        "identity": {
            "access": format!("{:?}", profile.access), "wire": format!("{:?}", profile.wire),
            "model_configured": profile.model, "token_source": token_source,
        },
        "requested_model": profile.chosen_model(),
        "served_by": k.served_by,
        "cost_usd": cost.usd, "cost_basis": cost.lead.basis, "cost_line": cost.line, "cost_unreported_calls": cost.unreported,
        "subagents": delegated,
        "outcome": report.outcome.label(),
        "answer": k.message,
        "fresh_check": fresh_check,
        "reproduced": report.reproduced,
        "applied": !report.applied.is_empty(),
        "patch": report.patch_path.as_ref().map(|p| p.display().to_string()),
        "reason": match &report.outcome {
            bribey_core::Outcome::NotDone(r) | bribey_core::Outcome::Blocked(r) | bribey_core::Outcome::Conflict(r) | bribey_core::Outcome::Error(r) => r.clone(),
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
        "checks": checks_json(&report.checks),
    });
    println!("{}", serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?);
    Ok(if report.outcome.is_success() { 0 } else { 1 })
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;
    use bribey_harness::run_task;

    #[test]
    fn checkpoint_storage_is_exclusive_private_and_reopens() {
        let name = format!("test-{}", new_run_id());
        let root = std::env::temp_dir().join(&name);
        std::fs::create_dir_all(&root).unwrap();
        let open = || EditStore::open(&name, &root, false);
        let store = open().unwrap();
        assert!(open().is_err());
        assert!(store.load().unwrap().is_none());
        let state = json!({"edits":[{"tool":"write"}]});
        store.save(&state).unwrap();
        drop(store);
        assert_eq!(open().unwrap().load().unwrap(), Some(state));
        let path = bribey_harness::permission::home().unwrap().join("checkpoints").join(format!("edit-{name}.json"));
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o077, 0);
        std::fs::remove_file(path.with_extension("lock")).unwrap();
        std::fs::remove_file(path).unwrap();
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The window of an in-process route reaches the kernel: a task too large for it is refused, not sent.
    #[test]
    fn a_gguf_route_runs_with_its_window() {
        let dir = std::env::temp_dir().join(format!("bribey-window-route-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        bribey_harness::verify::allow_unsandboxed();
        let mut profile = default_profiles().into_iter().find(|p| p.name == "gguf").unwrap();
        profile.n_ctx = 300;
        let args = RunArgs {
            provider: "gguf".into(), workspace: dir.join("ws"), goal: "go".into(), checks: vec![vec!["true".into()]], allowed: vec![],
            protected: vec![], apply: false, allow_new_files: true, allow_delete: false, require_sandbox: false, max_steps: 2,
            skills_dir: dir.join("none"), keep_recent: None, token_budget: None, time_limit: None, old_bytes: None, patch: None, subagents: 0, trace: false, answer: false, interactive: false,
        };
        let (report, _) = execute(args, profile, Arc::default(), &mut TerminalApprover, dir.join("ledger.jsonl"), new_run_id(), &mut |_| {}, None, None).unwrap();
        assert_eq!(report.kernel.model_calls, 0);
        assert!(matches!(&report.outcome, bribey_core::Outcome::NotDone(why) if why.starts_with("not sent: ")), "{:?}", report.outcome);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `bribey run --subagents`: `execute` offers them, and the ledger's route cost includes theirs.
    #[test]
    fn a_delegating_run_records_the_lead_and_subagent_costs() {
        let dir = std::env::temp_dir().join(format!("bribey-sub-route-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        bribey_harness::verify::allow_unsandboxed();
        let cli = dir.join("claude.sh");
        // A subagent answers at $0.25; the lead delegates once, then asks to finish, at $0.50 a call.
        std::fs::write(&cli, r#"#!/bin/sh
if [ "$1" = auth ]; then echo '{"loggedIn": true}'; exit 0; fi
input=$(cat)
case "$input" in
  *"You are a subagent"*) echo '{"result":"found","total_cost_usd":0.25,"usage":{"input_tokens":10,"output_tokens":5}}' ;;
  *"Job 1:"*) echo '{"result":"{\\"tool\\":\\"finish\\",\\"args\\":{}}","total_cost_usd":0.5,"usage":{"input_tokens":10,"output_tokens":5}}' ;;
  *) echo '{"result":"{\\"tool\\":\\"task\\",\\"args\\":{\\"jobs\\":[{\\"prompt\\":\\"a\\"},{\\"prompt\\":\\"b\\"}]}}","total_cost_usd":0.5,"usage":{"input_tokens":10,"output_tokens":5}}' ;;
esac
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut profile = default_profiles().into_iter().find(|p| format!("{:?}", p.wire) == "ClaudeCli").unwrap();
        profile.bin = cli.display().to_string();
        let args = RunArgs {
            provider: profile.name.clone(), workspace: dir.join("ws"), goal: "go".into(), checks: vec![vec!["true".into()]], allowed: vec![],
            protected: vec![], apply: false, allow_new_files: true, allow_delete: false, require_sandbox: false, max_steps: 2,
            skills_dir: dir.join("none"), keep_recent: None, token_budget: None, time_limit: None, old_bytes: None, patch: None, subagents: 2, trace: true, answer: false, interactive: false,
        };
        let ledger = dir.join("ledger.jsonl");
        let (report, _) = execute(args, profile.clone(), Arc::default(), &mut TerminalApprover, ledger.clone(), "traced".into(), &mut |_| {}, None, None).unwrap();
        assert!(dir.join("traced/trace.jsonl").exists(), "--trace did not reach the run");
        assert_eq!(report.subagents.len(), 2, "{:?}", report.outcome);
        assert_eq!(report.kernel.cost_usd, Some(1.0));
        let cost = run_cost("opus", &report);
        assert_eq!((cost.usd, cost.theirs.usd, cost.unreported), (Some(1.5), 0.5, 0), "{}", cost.line);
        let lines = std::fs::read_to_string(&ledger).unwrap();
        let route: serde_json::Value = lines.lines().map(|l| serde_json::from_str(l).unwrap()).find(|v: &serde_json::Value| v["event"] == "route").unwrap();
        assert_eq!(route["cost_usd"], json!(1.5));

        // A lead that reported nothing is unreported once, not also "unknown price".
        let mut silent = report;
        (silent.kernel.cost_usd, silent.kernel.tokens_unreported_calls) = (None, silent.kernel.model_calls);
        assert_eq!(run_cost("unpriced-model", &silent).line, "cost $0.5000 (2 priced, 2 unreported)");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// `--answer` needs no change, and the message reaches the report.
    #[test]
    fn an_answer_run_is_done_without_edits() {
        let dir = std::env::temp_dir().join(format!("bribey-answer-run-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("ws")).unwrap();
        bribey_harness::verify::allow_unsandboxed();
        let cli = dir.join("claude.sh");
        std::fs::write(&cli, r#"#!/bin/sh
if [ "$1" = auth ]; then echo '{"loggedIn": true}'; exit 0; fi
cat >/dev/null
printf '%s\n' '{"result":"{\"tool\":\"finish\",\"args\":{\"message\":\"it is empty\"}}"}'
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut profile = default_profiles().into_iter().find(|p| format!("{:?}", p.wire) == "ClaudeCli").unwrap();
        profile.bin = cli.display().to_string();
        let args = RunArgs {
            provider: profile.name.clone(), workspace: dir.join("ws"), goal: "what is here?".into(), checks: vec![vec!["true".into()]], allowed: vec![],
            protected: vec![], apply: false, allow_new_files: false, allow_delete: false, require_sandbox: false, max_steps: 2,
            skills_dir: dir.join("none"), keep_recent: None, token_budget: None, time_limit: None, old_bytes: None, patch: None, subagents: 0, trace: false,
            answer: true, interactive: false,
        };
        let (report, _) = execute(args, profile, Arc::default(), &mut TerminalApprover, dir.join("ledger.jsonl"), new_run_id(), &mut |_| {}, None, None).unwrap();
        assert!(report.outcome.is_success(), "{:?}", report.outcome);
        assert_eq!(report.kernel.message.as_deref(), Some("it is empty"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_report_shows_the_end_of_a_checks_output() {
        let check = |output: String| bribey_harness::verify::CheckResult { argv: vec!["x".into()], code: Some(1), timed_out: false, output, zero_tests: false };
        let json = checks_json(&[check("why it failed".into()), check(format!("{}END", "é".repeat(1500)))]);
        assert_eq!((&json[0]["output"], &json[0]["output_truncated"], &json[0]["code"]), (&json!("why it failed"), &json!(false), &json!(1)));
        let long = json[1]["output"].as_str().unwrap();
        assert!(long.len() <= 2000 && long.ends_with("END") && json[1]["output_truncated"] == true, "{}", long.len());
    }

    #[test]
    fn an_unchanged_task_list_is_printed_once() {
        let dir = std::env::temp_dir().join(format!("bribey-plan-run-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let cli = dir.join("claude.sh");
        std::fs::write(&cli, r#"#!/bin/sh
if [ "$1" = auth ]; then echo '{"loggedIn": true}'; exit 0; fi
echo "$*" >"$0.args"
cat >/dev/null
printf '%s\n' '{"result":"{\"tool\":\"todo\",\"args\":{\"items\":[{\"text\":\"a\",\"status\":\"doing\"}]}}"}'
"#).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut profile = default_profiles().into_iter().find(|p| format!("{:?}", p.wire) == "ClaudeCli").unwrap();
        profile.bin = cli.display().to_string();
        let model = ProviderModel::for_actions(profile, Duration::from_secs(20));
        let mut lines = Vec::new();
        let mut progress = |l: String| lines.push(l);
        let log = dir.join("ledger.jsonl");
        let mut watched = Watched { model, started: true, progress: &mut progress, plan: String::new(), log: (log.clone(), "r1".into()), sent: vec![] };
        let ask = [Message { role: bribey_core::Role::User, content: "go".into() }];
        for _ in 0..2 {
            watched.complete(&ask, &[], 100).unwrap();
        }
        // Two requests with the same cut result: one event.
        let limits = Limits { keep_recent_observations: 0, old_observation_bytes: 10, ..Limits::default() };
        let full = [ask[0].clone(), Message { role: bribey_core::Role::User, content: "SECRET".repeat(100) }];
        let view = bribey_core::kernel::compact_view(&full, &[1], &limits, &mut Default::default());
        for _ in 0..2 {
            watched.complete(&view, &[], 100).unwrap();
        }
        let text = std::fs::read_to_string(&log).unwrap();
        let e: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!((&e["event"], &e["stage"], &e["run"], &e["bytes_before"]), (&json!("compaction"), &json!("cut"), &json!("r1"), &json!(602)));
        assert_eq!(e["bytes_after"], json!(2 + view[1].content.len()));
        assert!(!text.contains("SECRET"));
        assert_eq!(lines, ["plan: 0 of 1 done"]);
        // A bare model: the user's CLAUDE.md, plugins and MCP tools stay out of the request.
        let argv = std::fs::read_to_string(format!("{}.args", cli.display())).unwrap();
        assert!(argv.contains("--safe-mode --system-prompt You are a model behind a program."), "{argv}");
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
            limits: Limits { max_steps: 2, trace: true, ..Limits::default() },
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
        let trace = std::fs::read_to_string(dir.join("runs/r1/trace.jsonl")).unwrap();
        let step: serde_json::Value = serde_json::from_str(trace.lines().next().unwrap()).unwrap();
        assert_eq!((&step["model"], &step["served_by"]), (&json!("opus"), &json!("claude-fake")), "{step}");
        let ledger = std::fs::read_to_string(dir.join("runs/ledger.jsonl")).unwrap();
        let last: serde_json::Value = serde_json::from_str(ledger.lines().last().unwrap()).unwrap();
        assert_eq!((&last["requested_model"], &last["served_by"], &last["cost_usd"]), (&json!("opus"), &json!("claude-fake"), &json!(0.5)));
        let _ = std::fs::remove_dir_all(&dir);
    }
}

struct EditStore {
    path: PathBuf,
    _lock: std::fs::File,
}
impl EditStore {
    fn open(name: &str, source: &std::path::Path, apply: bool) -> Result<Box<dyn bribey_harness::checkpoint::Store>, String> {
        if name.is_empty() || name.len()>64 || !name.bytes().all(|c|c.is_ascii_alphanumeric() || matches!(c,b'-'|b'_')) {
            return Err("Use 1–64 letters, digits, underscores or hyphens for a checkpoint".into());
        }
        if apply { return Err("Checkpoint runs require patch review. Omit --apply.".into()); }
        let home = bribey_harness::permission::home().ok_or("No settings directory")?;
        let dir = home.join("checkpoints");
        let root = source.canonicalize().map_err(|e|e.to_string())?;
        if dir.starts_with(&root) { return Err("Keep checkpoint storage outside the project".into()); }
        bribey_vault::create_private_dir(&dir).map_err(|e|e.to_string())?;
        if dir.canonicalize().map_err(|e|e.to_string())?.starts_with(root) {return Err("Checkpoint storage overlaps project".into())}
        let path = dir.join(format!("edit-{name}.json"));
        let lock = std::fs::OpenOptions::new().create(true).truncate(false).write(true).open(path.with_extension("lock")).map_err(|e|e.to_string())?;
        lock.try_lock().map_err(|e|format!("Cannot lock checkpoint: {e}"))?;
        Ok(Box::new(Self{path,_lock:lock}))
    }
}
impl bribey_harness::checkpoint::Store for EditStore {
    fn load(&self)->Result<Option<serde_json::Value>,String>{
        match std::fs::symlink_metadata(&self.path) {
            Err(e) if e.kind()==std::io::ErrorKind::NotFound=>Ok(None),
            Ok(m) if m.is_file() && m.len()<=16*1024*1024=> {
                let data=std::fs::read(&self.path).map_err(|e|e.to_string())?;
                serde_json::from_slice(&data).map(Some).map_err(|_|"Invalid checkpoint JSON".into())
            }
            _=>Err("Cannot open checkpoint as a regular file under 16 MiB".into())
        }
    }
    fn save(&self,state:&serde_json::Value)->Result<(),String>{
        let body=state.to_string();
        if body.len()>16*1024*1024 {return Err("Checkpoint exceeds 16 MiB".into())}
        crate::tui::sessions::write(&self.path,&body)
    }
}
