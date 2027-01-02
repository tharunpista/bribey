//! `shell`: a sandboxed command, kept working folder, and background jobs.

use std::fs;
use std::path::PathBuf;
use std::time::Duration;

use serde_json::{json, Value};

use super::{flag, object, Call, Def};
use crate::permission::{Action, Mode, Risk};
use crate::tools::{bash, command_argv, command_text, CWD_MARK, SHELL_TIMEOUT};
use crate::workspace::safe_rel;

/// What is shown of output longer than the limit: the start and, more of it, the end.
const HEAD: usize = 2048;
const TAIL: usize = 4096;

pub(super) const DEF: Def = Def {
    name: "shell",
    description,
    schema: || {
        object(
            json!({
                "command": {"type": "string", "description": "The command line"},
                "workdir": {"type": "string", "description": "Folder in the project to run in, for this call only"},
                "timeout": {"type": "integer", "description": "Seconds (default 120, at most 600)"},
                "background": {"type": "boolean", "description": "For servers and long builds: return a job number at once"},
                "job": {"type": "integer", "description": "Without command: show this background job's output"},
                "stop": {"type": "boolean", "description": "With job: end it"},
            }),
            &[],
        )
    },
    read_only: false,
    run,
};

fn description() -> &'static str {
    if cfg!(target_os = "linux") {
        "Run a bash command line (pipes, &&, redirects, globs; cd is kept) in a sandbox with no network. Use read, grep, find and edit for files; shell is for running programs and tests. timeout: seconds (default 120, at most 600). background true returns a job number; then {\"job\":N} shows its output and {\"job\":N,\"stop\":true} ends it."
    } else {
        crate::winshell::description(crate::winshell::unconfined())
    }
}

fn run(call: &mut Call, args: &Value) -> Result<String, String> {
    let root = call.chat.shell_root()?;
    if args.get("command").is_none_or(Value::is_null) && args.get("argv").is_none_or(Value::is_null) {
        return job(call, &root, args);
    }
    let workdir: Option<PathBuf> = match args.get("workdir").and_then(Value::as_str).filter(|w| !matches!(*w, "" | ".")) {
        Some(_) if !cfg!(target_os = "linux") => return Err("workdir works only on Linux; put cd in the command".into()),
        Some(w) => {
            let rel = match std::path::Path::new(w).strip_prefix(&root) {
                Ok(inside) => inside.to_string_lossy().into_owned(),
                Err(_) => w.to_string(),
            };
            let dir = crate::tools::checked(&root, &safe_rel(&rel)?)?;
            if !dir.is_dir() {
                return Err(format!("workdir {w} is not a folder in the project"));
            }
            Some(dir)
        }
        None => None,
    };
    let kept = call.chat.cwd.clone().filter(|d| d.starts_with(&root) && d.is_dir());
    let cwd = workdir.clone().or(kept).unwrap_or_else(|| root.clone());
    // A `command` with shell syntax goes to bash; one plain command runs as it did, without one.
    let script = args.get("command").and_then(Value::as_str).filter(|c| {
        cfg!(target_os = "linux") && args.get("argv").is_none_or(Value::is_null)
            && (cwd != root || c.contains(|c: char| ";|&<>()$`*?[~{}#=\n".contains(c)) || c.split_whitespace().next() == Some("cd"))
    });
    let argv = match script {
        Some(script) => bash(script, &cwd, true)?,
        None => command_argv(args)?,
    };
    // Quoted from the argv that runs, so the rule, the question, the log and the process agree.
    let command = match script {
        Some(script) => script.to_string(),
        None => command_text(&argv)?,
    };
    let timeout = args.get("timeout").and_then(Value::as_u64).map_or(SHELL_TIMEOUT, |s| Duration::from_secs(s.clamp(1, 600)));
    let background = flag(args, "background");
    let unconfined = crate::winshell::unconfined();
    let how = crate::winshell::how(unconfined, background);
    let place = if call.chat.broad() || cwd != root { format!(" in {}", cwd.display()) } else { String::new() };
    let question = format!("run {how}{place}: {command}?");
    // Unconfined, every command is asked about: an allow rule does not skip it.
    let destructive = script.map_or_else(|| crate::permission::needs_confirmation(&argv), crate::permission::destructive);
    let risk = if unconfined {
        Risk::Always
    } else if !cfg!(target_os = "linux") && !destructive {
        Risk::Transfer
    } else {
        script.map_or(Risk::Command(&argv), Risk::Script)
    };
    call.permit(Action::Shell, &command, risk, &question)?;
    call.chat.keep_before()?;
    // The deletion guard, for what dont-ask runs unasked.
    let protect = call.chat.mode() == Mode::DontAsk && cfg!(target_os = "linux") && !unconfined && !destructive;
    if background {
        // A job outlives the call, so it does not move the kept folder.
        let argv = match script {
            Some(script) => bash(script, &cwd, false)?,
            None => argv,
        };
        let out = call.chat.new_output().map_err(|e| format!("cannot save the output: {e}"))?;
        let file = out.0.clone();
        let job = crate::background::start(&argv, &root, out, call.cancel, protect).inspect_err(|_| {
            let _ = fs::remove_file(file);
        })?;
        return Ok(format!("started background job {job}; shell with job {job} reads it, with stop true ends it"));
    }
    let mut out = crate::sandbox::run_guarded(&argv, &root, timeout, call.cancel, protect)?;
    if script.is_some() {
        if let Some(at) = out.output.rfind(CWD_MARK) {
            let ended = fs::canonicalize(out.output[at + CWD_MARK.len()..].trim_end_matches('\n'));
            // The sandbox only reaches the project, so a folder outside it is not kept.
            if workdir.is_none() {
                call.chat.cwd = ended.ok().filter(|d| d.starts_with(&root));
            }
            out.output.truncate(at);
        }
    }
    let status = match (out.timed_out, out.code) {
        (true, _) => "timed out".to_string(),
        (_, Some(code)) => format!("exit {code}"),
        _ => "killed".to_string(),
    };
    let max = call.chat.max_shell;
    let mut output = if out.output.len() <= max && out.dropped == 0 && out.output.lines().count() <= super::MAX_LINES {
        out.output
    } else {
        super::clip(call.chat, &out.output, (max / 4).min(HEAD), (max / 2).min(TAIL), out.dropped)
    };
    if out.timed_out {
        if !output.is_empty() && !output.ends_with('\n') {
            output.push('\n');
        }
        output.push_str(&format!("[stopped after {} s; pass a larger timeout (at most 600), or background true]", timeout.as_secs()));
    }
    Ok(format!("{status}\n{output}"))
}

/// A page of a background job's output, or its end.
fn job(call: &mut Call, root: &std::path::Path, args: &Value) -> Result<String, String> {
    let job = args.get("job").and_then(Value::as_u64).ok_or("missing string argument 'command' (or a number argument 'job')")?;
    let stop = flag(args, "stop");
    call.chat.logged = true;
    // No question: both only touch a job that was approved when it started.
    let (action, name) = if stop { ("shell", "shell_stop") } else { ("read", "shell_output") };
    call.chat.policy.record(action, &format!("{name} job {job}"), "allow", "an approved background job")?;
    if stop {
        return crate::background::stop(job, root);
    }
    let (status, text) = crate::background::output(job, root)?;
    let page = super::read::page(text.as_bytes(), args, call.limit().saturating_sub(60)).map_err(|e| e.to_string())?;
    let page = if text.is_empty() { String::new() } else { page };
    Ok(format!("job {job} {status}\n{page}"))
}
