//! The loop: ask the model for one JSON action, check budgets, run the tool, record, repeat.
//! `finish` never ends the task by itself: the caller's verifier decides the outcome.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use serde_json::Value;

use crate::limits::Limits;
use crate::model::{Message, Model, Role, ToolSpec};
use crate::outcome::Outcome;

/// A tool the model may call. Errors become observations, so a bad call costs a step, not the process.
pub trait Tool {
    fn name(&self) -> &str;
    fn description(&self) -> &str {
        ""
    }
    /// JSON schema of the arguments. The default accepts any object.
    fn schema(&self) -> Value {
        serde_json::json!({"type": "object"})
    }
    /// False for a name that is only answered with a refusal: the model is not told about it.
    fn offered(&self) -> bool {
        true
    }
    fn run(&mut self, args: &Value) -> Result<String, String>;
}

#[derive(Debug, Clone, PartialEq, Default)]
pub struct Report {
    pub outcome: Option<Outcome>,
    pub steps: u32,
    pub model_calls: u32,
    pub invalid_actions: u32,
    /// First 300 characters of each invalid reply, so the cause can be read from the ledger.
    pub invalid_samples: Vec<String>,
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    /// Cache reads reported by the provider. Not part of the task budget.
    pub cached_prompt_tokens: u64,
    pub tokens_unreported_calls: u32,
    pub prompt_bytes: u64,
    /// Bytes of tool schemas sent with every call (counted once per call, they are resent each time).
    pub schema_bytes: u64,
    /// Tool results that were cut before being sent to the model.
    pub observations_cut: u32,
    /// Tool calls that failed (bad path, edit not unique, unknown tool, bad arguments). Each one cost a step.
    pub tool_errors: u32,
    pub tool_output_bytes: u64,
    /// Model that actually answered. The kernel cannot see it through `Model`; the caller fills it in.
    pub served_by: Option<String>,
    /// Sum of the costs the provider reported. None when no call reported one.
    pub cost_usd: Option<f64>,
    /// The `message` of the accepted `finish`: an answer, or a stated assumption.
    pub message: Option<String>,
    /// One entry per model step when `Limits::trace` is set: names, sizes and error heads, never values; only a
    /// failed check adds its (redacted) command and output as `detail`.
    pub trace: Vec<Value>,
}

/// Pull the first JSON object out of a reply, ignoring any prose around it.
pub fn parse_action(text: &str) -> Option<Value> {
    // Subscription CLIs often wrap the JSON in a code fence. The fence is not part of the action.
    let text = text.trim().trim_start_matches("```json").trim_start_matches("```").trim_end_matches("```");
    let start = text.find('{')?;
    serde_json::Deserializer::from_str(&text[start..])
        .into_iter::<Value>()
        .next()?
        .ok()
        .filter(|v| v.get("tool").and_then(Value::as_str).is_some())
}

fn clip(text: String, max: usize) -> String {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}\n[truncated: {} bytes omitted]", &text[..end], text.len() - end)
}

/// Estimated tokens of one message.
// shortcut: 3 bytes a token; text denser than that reaches the provider's own limit check. Use the model's
// tokenizer if that happens.
pub fn estimate(text: &str) -> usize {
    text.len() / 3 + 8
}

/// Tokens of the window left unused, for the chat template and estimate error.
const CONTEXT_MARGIN: usize = 200;
/// What is left of a message cut to fit the window, and of an invalid reply kept in the history.
const STUB_BYTES: usize = 200;

/// Cuts `view` (built from `messages`) until it is within `limit` tokens: old tool results and replies first,
/// oldest first, then the recent tool results. The system message and the goal are never cut, and no message is
/// removed, so indexes stay valid. The error names the parts when even that is not enough.
fn fit(view: &mut [Message], messages: &[Message], observation_at: &[usize], limits: &Limits, limit: usize, report: &mut Report) -> Result<(), String> {
    let total = |v: &[Message]| v.iter().map(|m| estimate(&m.content)).sum::<usize>();
    let recent = &observation_at[observation_at.len().saturating_sub(limits.keep_recent_observations)..];
    let order = (2..view.len()).filter(|i| !recent.contains(i)).chain(recent.iter().copied());
    for i in order {
        let over = total(view).saturating_sub(limit);
        if over == 0 {
            return Ok(());
        }
        // 80 bytes for the marker.
        let keep = view[i].content.len().saturating_sub(over * 3 + 80).max(STUB_BYTES);
        let label = if observation_at.contains(&i) { "[earlier tool result, cut] " } else { "[earlier reply, cut] " };
        let original = messages[i].content.clone();
        if original.len() > keep {
            let cut = format!("{label}{}", clip(original, keep));
            if cut.len() < view[i].content.len() {
                view[i].content = cut;
                report.observations_cut += 1;
            }
        }
    }
    let all = total(view);
    if all <= limit {
        return Ok(());
    }
    let (system, goal) = (estimate(&view[0].content), estimate(&view[1].content));
    Err(format!(
        "not sent: the prompt needs about {all} tokens and this model's context leaves {limit} for it after the reply \
         (system and tools {system}, goal and notes {goal}, history after cutting {}). Shorten the goal or the project \
         notes, or use a model with a larger context",
        all - system - goal
    ))
}

/// True when the reply holds a JSON object that never ends.
fn unfinished_json(text: &str) -> bool {
    text.find('{').is_some_and(|start| {
        matches!(serde_json::Deserializer::from_str(&text[start..]).into_iter::<Value>().next(), Some(Err(e)) if e.is_eof())
    })
}

/// The messages sent to the model this call. Old tool results are cut; the newest stay whole.
/// `fit` cuts further when the context window is known.
pub fn compact_view(messages: &[Message], observation_at: &[usize], limits: &Limits, report: &mut Report) -> Vec<Message> {
    let keep_from = observation_at.len().saturating_sub(limits.keep_recent_observations);
    let old: std::collections::HashSet<usize> = observation_at[..keep_from].iter().copied().collect();
    messages
        .iter()
        .enumerate()
        .map(|(i, m)| {
            if old.contains(&i) && m.content.len() > limits.old_observation_bytes {
                report.observations_cut += 1;
                let head = clip(m.content.clone(), limits.old_observation_bytes);
                Message { role: m.role, content: format!("[earlier tool result, cut] {head}") }
            } else {
                m.clone()
            }
        })
        .collect()
}

fn cancelled(limits: &Limits) -> bool {
    limits.cancel.as_ref().is_some_and(|c| c.load(Ordering::SeqCst))
}

/// Tokens counted against the task budget. Saturating, so a huge provider value cannot wrap.
fn task_tokens(report: &Report) -> u64 {
    report.prompt_tokens.saturating_add(report.completion_tokens)
}

/// A verifier returns `NotDone(NO_REPAIR)` to end the run instead of feeding the failure back.
pub const NO_REPAIR: &str = "no repair after 3 failed checks";

/// A verifier returns `NotDone` starting with this to end the run: the sandbox refused the check, no edit helps.
pub const CHECK_DENIED: &str = "check blocked by sandbox: ";

pub const FINISH_DESCRIPTION: &str = "End the task. status done: the work is ready to be verified, call after your last \
     edit. blocked or cannot: you could not do it; say why in message. Never report done for work you did not do.";

pub fn finish_schema() -> Value {
    serde_json::json!({"type": "object", "properties": {
        "status": {"type": "string", "enum": ["done", "blocked", "cannot"]},
        "message": {"type": "string"},
    }})
}

/// A verifier's `NotDone` starting with this is a hook's refusal, which has its own limit: it is not a repeat.
pub const HOOK_BLOCKED: &str = "HOOK_BLOCKED: ";
/// A verifier returns this to end the run.
pub const STOP_REFUSED: &str = "stop hook refused 3 times";

/// Heads a `NotDone` from a verifier that refuses `finish` although nothing failed, so there is nothing to fix.
pub const NOT_REPRODUCED: &str = "REPRODUCE_FIRST_NOT_FAILING";

/// This many identical requests in a row end the run.
const MAX_REPEATS: u32 = 3;

const TRACE_ERROR_CHARS: usize = 120;

/// A name or key as written by the model, unless it does not look like one (prose, a path with `/`, content).
fn trace_name(s: &str) -> &str {
    let plain = !s.is_empty() && s.len() <= 64 && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b));
    if plain { s } else { "?" }
}

/// A model name for the trace. Wider than `trace_name`: ids carry `/`, `:` and `[1m]`.
fn model_name(name: Option<String>) -> String {
    let Some(name) = name else { return "unknown".into() };
    let plain = !name.is_empty() && name.len() <= 128 && name.bytes().all(|b| b.is_ascii_alphanumeric() || b"_-.:/[]".contains(&b));
    if plain { name } else { "?".into() }
}

/// Fills the current step's line. A wrong name or key is what a reader of the trace is looking for.
fn trace_action(report: &mut Report, name: &str, args: &Value) {
    let Some(line) = report.trace.last_mut() else { return };
    line["action"] = trace_name(name).into();
    line["arg_keys"] = args.as_object().map_or_else(Vec::new, |o| o.keys().map(|k| trace_name(k)).collect()).into();
    line["arg_bytes"] = args.to_string().len().into();
}

fn strings<'a>(v: &'a Value, out: &mut Vec<&'a str>) {
    match v {
        Value::String(s) => out.push(s),
        Value::Array(a) => a.iter().for_each(|v| strings(v, out)),
        Value::Object(o) => o.values().for_each(|v| strings(v, out)),
        _ => {}
    }
}

/// The first line of an error, with every argument string it repeats blanked. A path or sandbox refusal keeps its
/// path: it is a name, never file contents, and the reader of the trace needs it.
// shortcut: 1 and 2 byte values, and text an error derives from an argument or a file, are not recognised.
fn trace_error(why: &str, args: &Value) -> String {
    if why.starts_with("PATH_") || why.starts_with(CHECK_DENIED) {
        return why.lines().next().unwrap_or_default().chars().take(600).collect();
    }
    let mut values = Vec::new();
    strings(args, &mut values);
    values.sort_by_key(|v| std::cmp::Reverse(v.len()));
    let mut out = why.to_string();
    for v in values {
        for v in [v, v.trim_start_matches("./")] {
            if v.len() >= 3 {
                out = out.replace(v, "<arg>");
            }
        }
    }
    out.lines().next().unwrap_or_default().chars().take(TRACE_ERROR_CHARS).collect()
}

fn trace_result(report: &mut Report, kind: &str, bytes: usize, error: String) {
    let Some(line) = report.trace.last_mut() else { return };
    line["result"] = kind.into();
    line["result_bytes"] = bytes.into();
    line["error"] = error.into();
}

fn error_kind(why: &str) -> &'static str {
    if why.starts_with("permission ") {
        "refused-by-permission"
    } else if why.starts_with("PATH_") || ["not allowed", "not available", "refusing", "is protected", "is immutable", "outside the editable", "read-only"].iter().any(|m| why.contains(m)) {
        "refused"
    } else {
        "error"
    }
}

/// True while `run` is looping, i.e. while somebody is watching `Limits::cancel`.
pub static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Heads the project notes a caller appends to the goal.
pub const NOTES_HEADING: &str = "Project notes (from BRIBEY.md)";

pub fn run(
    goal: &str,
    model: &mut dyn Model,
    tools: &mut [Box<dyn Tool>],
    limits: Limits,
    // Given the `finish` arguments.
    verify: &mut dyn FnMut(&Value) -> Outcome,
) -> Report {
    let started = Instant::now();
    let mut report = Report::default();
    // Index in `messages` of every tool result. The full history is kept; only the view sent to the model is cut.
    let mut observation_at: Vec<usize> = Vec::new();
    let mut runtime = crate::runtime::Runtime::default();
    let mut specs: Vec<ToolSpec> = tools
        .iter()
        .filter(|t| t.offered())
        .map(|t| ToolSpec { name: t.name().to_string(), description: t.description().to_string(), schema: t.schema() })
        .collect();
    specs.push(ToolSpec {
        name: "finish".into(),
        description: FINISH_DESCRIPTION.into(),
        schema: finish_schema(),
    });
    let schema_len = crate::protocol::schema_bytes(&specs) as u64;
    let tools_block = if model.supports_tools() {
        String::new()
    } else {
        format!("Tools:\n{}\n", crate::protocol::signatures(&specs))
    };
    // Notes are large: they go once, in the user message, not again in the system text.
    let task = goal.split_once(&format!("\n\n{NOTES_HEADING}:\n")).map_or(goal, |(task, _)| task);
    let mut messages = vec![
        Message {
            role: Role::System,
            content: format!(
                "You complete one task. Reply with exactly one JSON object: \
                 {{\"tool\": NAME, \"args\": {{...}}}}. One action per reply.\n\
                 {tools_block}Goal: {task}{}",
                limits.system_context
            ),
        },
        Message { role: Role::User, content: goal.to_string() },
    ];

    let _ = crate::events::emit("request", serde_json::json!({"text": task}));
    ACTIVE.store(true, Ordering::SeqCst);
    loop {
        if cancelled(&limits) {
            report.outcome = Some(Outcome::Cancelled);
            break;
        }
        if report.steps >= limits.max_steps {
            report.outcome = Some(Outcome::NotDone("step budget exhausted".into()));
            break;
        }
        if started.elapsed() >= limits.deadline {
            report.outcome = Some(Outcome::NotDone("time budget exhausted".into()));
            break;
        }
        if task_tokens(&report) >= limits.max_total_tokens {
            report.outcome = Some(Outcome::NotDone("token budget exhausted".into()));
            break;
        }
        let mut view = compact_view(&messages, &observation_at, &limits, &mut report);
        let mut max_output = limits.max_output_tokens;
        if let Some(window) = limits.context_tokens {
            // Native tool schemas travel beside the messages; otherwise they are already in the system text.
            let beside = if model.supports_tools() { schema_len as usize / 3 } else { 0 };
            let room = window.saturating_sub(CONTEXT_MARGIN + beside);
            let floor = (max_output as usize).min(window / 3);
            if let Err(why) = fit(&mut view, &messages, &observation_at, &limits, room.saturating_sub(floor), &mut report) {
                report.outcome = Some(Outcome::NotDone(why));
                break;
            }
            let used: usize = view.iter().map(|m| estimate(&m.content)).sum();
            max_output = u32::try_from(room - used).unwrap_or(u32::MAX);
        }
        report.steps = report.steps.saturating_add(1);
        report.model_calls = report.model_calls.saturating_add(1);
        report.prompt_bytes = report.prompt_bytes.saturating_add(view.iter().map(|m| m.content.len() as u64).sum::<u64>());
        report.schema_bytes = report.schema_bytes.saturating_add(schema_len);
        if limits.trace {
            report.trace.push(serde_json::json!({
                "step": report.steps, "action": "none", "arg_keys": [], "arg_bytes": 0,
                "result": "error", "result_bytes": 0, "error": "",
                "model": model_name(model.requested_model()), "served_by": "unknown",
            }));
        }

        let reply = match crate::events::model_call(model, &view, &specs, max_output) {
            Ok(r) => r,
            Err(e) => {
                trace_result(&mut report, "error", 0, trace_error(&format!("{:?}: {}", e.kind, e.message), &Value::Null));
                // The category leads the message, so the user sees "Auth: ..." and not a bare provider string.
                report.outcome = Some(if cancelled(&limits) {
                    Outcome::Cancelled
                } else {
                    Outcome::Error(format!("{:?}: {}", e.kind, e.message))
                });
                break;
            }
        };
        if let Some(line) = report.trace.last_mut() {
            line["served_by"] = model_name(model.served_by()).into();
        }
        match reply.prompt_tokens {
            Some(p) => report.prompt_tokens = report.prompt_tokens.saturating_add(p),
            None => report.tokens_unreported_calls = report.tokens_unreported_calls.saturating_add(1),
        }
        if let Some(c) = reply.cached_prompt_tokens {
            report.cached_prompt_tokens = report.cached_prompt_tokens.saturating_add(c);
        }
        if let Some(c) = reply.completion_tokens {
            report.completion_tokens = report.completion_tokens.saturating_add(c);
        }
        if let Some(c) = reply.cost_usd {
            report.cost_usd = Some(report.cost_usd.unwrap_or(0.0) + c);
        }
        // Checked on the call that crossed the line: its finish is not accepted and its tool does not run.
        if task_tokens(&report) > limits.max_total_tokens {
            trace_result(&mut report, "refused", 0, "token budget exceeded".into());
            report.outcome = Some(Outcome::NotDone("token budget exceeded".into()));
            break;
        }
        let shown = match &reply.tool_call {
            Some(tc) => format!("{{\"tool\": \"{}\", \"args\": {}}}", tc.name, tc.args),
            None => reply.text.clone(),
        };

        // Structured call first. Text JSON is only a fallback for servers without native tool calls.
        // A structured call with an empty name or non-object args is invalid, so it never reaches finish.
        let action = match &reply.tool_call {
            Some(tc) if tc.name.trim().is_empty() || !tc.args.is_object() => None,
            Some(tc) => Some(serde_json::json!({"tool": tc.name, "args": tc.args})),
            None => parse_action(&reply.text),
        };
        let Some(action) = action else {
            // A broken reply is not worth the room it takes: only its start stays in the history.
            let cut_off = reply.completion_tokens.is_some_and(|n| n >= u64::from(max_output)) || unfinished_json(&reply.text);
            messages.push(Message { role: Role::Assistant, content: clip(shown, STUB_BYTES) });
            report.invalid_actions = report.invalid_actions.saturating_add(1);
            let head = if cut_off { "reply cut off at the output limit" } else { "not a JSON action" };
            trace_result(&mut report, "error", 0, head.into());
            if report.invalid_samples.len() < 5 {
                report.invalid_samples.push(reply.text.chars().take(300).collect());
            }
            let why = if cut_off {
                "Your reply was cut off at the output limit, so nothing was run. Reply with the JSON object only, no other \
                 text. Make it much shorter: write a small first version, then add to it with edit."
            } else {
                "Invalid: reply with one JSON object {\"tool\": NAME, \"args\": {...}}."
            };
            messages.push(Message { role: Role::User, content: why.into() });
            continue;
        };
        messages.push(Message { role: Role::Assistant, content: shown });
        let name = action["tool"].as_str().unwrap_or_default().to_string();
        let args = action.get("args").cloned().unwrap_or(Value::Null);

        trace_action(&mut report, &name, &args);
        if cancelled(&limits) {
            report.outcome = Some(Outcome::Cancelled);
            break;
        }
        let repeats = runtime.track(&name, &args);
        // A repeated `finish` is judged after the verifier, which has its own limit for failed checks.
        if repeats >= MAX_REPEATS && name != "finish" {
            let why = format!("repeated action: {}", name.chars().take(64).collect::<String>());
            trace_result(&mut report, "refused", 0, format!("repeated action: {}", trace_name(&name)));
            report.outcome = Some(Outcome::NotDone(why));
            break;
        }
        if name == "finish" {
            match args.get("status").filter(|s| !s.is_null()).map(Value::as_str) {
                None | Some(Some("done")) => {}
                Some(Some("blocked" | "cannot")) => {
                    let said: String = args["message"].as_str().unwrap_or("no reason given").chars().take(200).collect();
                    let why = format!("model reports it cannot complete: {said}");
                    trace_result(&mut report, "error", why.len(), trace_error(&why, &args));
                    report.outcome = Some(Outcome::NotDone(why));
                    break;
                }
                Some(_) => {
                    let why = "FINISH_BAD_STATUS: status must be \"done\", \"blocked\" or \"cannot\". Next: call finish again with one of them";
                    trace_result(&mut report, "error", why.len(), why.into());
                    report.tool_errors = report.tool_errors.saturating_add(1);
                    if repeats >= MAX_REPEATS {
                        report.outcome = Some(Outcome::NotDone("repeated action: finish".into()));
                        break;
                    }
                    observation_at.push(messages.len());
                    messages.push(Message { role: Role::User, content: format!("Tool error: {why}") });
                    continue;
                }
            }
            let verdict = verify(&args);
            let _ = crate::events::emit("check", match &verdict {
                Outcome::NotDone(why) | Outcome::Blocked(why) | Outcome::Conflict(why) | Outcome::Error(why) => {
                    serde_json::json!({"ok": false, "detail": crate::events::first_line(why)})
                }
                other => serde_json::json!({"ok": other.is_success()}),
            });
            match verdict {
                // A failed check is shown to the model so it can repair the work. The run goes on while budgets last.
                Outcome::NotDone(why) if why != NO_REPAIR && why != STOP_REFUSED && !why.starts_with(CHECK_DENIED) => {
                    trace_result(&mut report, "error", why.len(), trace_error(&why, &args));
                    if why.contains('\n') && let Some(line) = report.trace.last_mut() {
                        line["detail"] = why.as_str().into();
                    }
                    if why.starts_with(HOOK_BLOCKED) {
                        runtime = Default::default();
                    }
                    if repeats >= MAX_REPEATS {
                        report.outcome = Some(Outcome::NotDone("repeated action: finish".into()));
                        break;
                    }
                    let observation = match why.starts_with(NOT_REPRODUCED) {
                        true => why,
                        false => format!("Verification failed: {why}\nFix it, then call finish again."),
                    };
                    observation_at.push(messages.len());
                    messages.push(Message { role: Role::User, content: observation });
                    continue;
                }
                outcome => {
                    match &outcome {
                        Outcome::NotDone(why) | Outcome::Blocked(why) | Outcome::Conflict(why) | Outcome::Error(why) => {
                            trace_result(&mut report, "error", why.len(), trace_error(why, &args))
                        }
                        _ => trace_result(&mut report, "ok", 0, String::new()),
                    }
                    if outcome.is_success() {
                        report.message = args["message"].as_str().filter(|m| !m.trim().is_empty()).map(str::to_string);
                    }
                    // A cancel during the checks must not end as Done, which would be applied.
                    report.outcome = Some(if cancelled(&limits) { Outcome::Cancelled } else { outcome });
                    break;
                }
            }
        }
        crate::events::tool_call(&name, &args);
        let reply = crate::runtime::Runtime::execute(&name, &args, |tool, input| {
            if cancelled(&limits) { return Err("cancelled".into()); }
            tools.iter_mut().find(|t| t.name() == tool)
                .ok_or_else(|| format!("Unknown tool: {tool}"))?.run(input)
        });
        crate::events::tool_result(&name, &args, &reply.result);
        let observation = match &reply.result {
            Ok(out) => {
                trace_result(&mut report, "ok", out.len(), String::new());
                reply.message()
            }
            Err(e) => {
                report.tool_errors = report.tool_errors.saturating_add(1);
                if e.starts_with("Unknown tool: ") {
                    trace_result(&mut report, "error", 0, "unknown tool".into());
                    e.clone()
                } else {
                    trace_result(&mut report, error_kind(e), e.len(), trace_error(e, &args));
                    reply.message()
                }
            }
        };
        let observation = clip(observation, limits.max_observation_bytes);
        report.tool_output_bytes = report.tool_output_bytes.saturating_add(observation.len() as u64);
        observation_at.push(messages.len());
        messages.push(Message { role: Role::User, content: observation });
    }
    ACTIVE.store(false, Ordering::SeqCst);
    let said = report.message.as_deref().map(crate::events::first_line);
    let _ = crate::events::emit("answer", serde_json::json!({"outcome": format!("{:?}", report.outcome), "text": said}));
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ModelError, Reply};
    use serde_json::json;

    struct Scripted(Vec<Result<Reply, ModelError>>);
    impl Model for Scripted {
        fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            if self.0.is_empty() {
                return Err(ModelError::other("script exhausted"));
            }
            self.0.remove(0)
        }
    }

    fn reply(text: &str) -> Result<Reply, ModelError> {
        Ok(Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: Some(10), completion_tokens: Some(5), cost_usd: None })
    }

    struct Echo;
    impl Tool for Echo {
        fn name(&self) -> &str {
            "echo"
        }
        fn run(&mut self, args: &Value) -> Result<String, String> {
            args["text"].as_str().map(str::to_string).ok_or_else(|| "missing text".into())
        }
    }

    fn go(script: Vec<Result<Reply, ModelError>>, limits: Limits, verdict: Outcome) -> Report {
        let mut model = Scripted(script);
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(Echo)];
        let mut v = move |_: &Value| verdict.clone();
        run("goal", &mut model, &mut tools, limits, &mut v)
    }

    /// Records the length of every message it was sent, so tests can check what the model actually saw.
    struct Recording {
        seen: std::rc::Rc<std::cell::RefCell<Vec<Vec<usize>>>>,
        script: Vec<Result<Reply, ModelError>>,
    }
    impl Model for Recording {
        fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.seen.borrow_mut().push(messages.iter().map(|m| m.content.len()).collect());
            self.script.remove(0)
        }
    }

    #[test]
    fn old_tool_results_are_cut_in_the_view_but_recent_ones_stay_whole() {
        let big = "x".repeat(3000);
        let limits = Limits { keep_recent_observations: 2, old_observation_bytes: 160, ..Limits::default() };
        // Five reads, each returning the big file, then finish.
        let mut script: Vec<Result<Reply, ModelError>> = (0..5)
            .map(|i| reply(&format!(r#"{{"tool":"big","args":{{"i":{i}}}}}"#)))
            .collect();
        script.push(reply(r#"{"tool":"finish","args":{}}"#));
        struct Big(String);
        impl Tool for Big {
            fn name(&self) -> &str { "big" }
            fn run(&mut self, _: &Value) -> Result<String, String> { Ok(self.0.clone()) }
        }
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let mut model = Recording { seen: seen.clone(), script };
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(Big(big.clone()))];
        let mut v = |_: &Value| Outcome::Done;
        let report = run("goal", &mut model, &mut tools, limits, &mut v);
        assert_eq!(report.outcome, Some(Outcome::Done));
        // The last call sees 5 results. The 3 oldest are cut to the limit, the 2 newest are whole.
        let last = seen.borrow().last().cloned().unwrap();
        let big_lens: Vec<usize> = last.iter().copied().filter(|l| *l > 1000).collect();
        assert_eq!(big_lens.len(), 2, "two newest results should be whole: {last:?}");
        assert!(report.observations_cut >= 3);
        assert!(report.schema_bytes > 0);
    }

    #[test]
    fn structured_tool_call_is_used_when_text_is_empty() {
        let call = Ok(Reply {
            text: String::new(),
            tool_call: Some(crate::model::ToolCall { name: "finish".into(), args: json!({}) }),
            cached_prompt_tokens: None,
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
            cost_usd: None,
        });
        let r = go(vec![call], Limits::default(), Outcome::Done);
        assert_eq!(r.outcome, Some(Outcome::Done));
        assert_eq!(r.invalid_actions, 0);
    }

    #[test]
    fn the_third_identical_request_stops_the_run_and_a_different_one_resets_the_count() {
        let a = || reply(r#"{"tool":"echo","args":{"text":"a"}}"#);
        let b = || reply(r#"{"tool":"echo","args":{"text":"b"}}"#);
        let done = || reply(r#"{"tool":"finish","args":{}}"#);
        let r = go(vec![a(), a(), a(), done()], Limits::default(), Outcome::Done);
        assert_eq!(r.outcome, Some(Outcome::NotDone("repeated action: echo".into())));
        // The third was not run.
        assert_eq!((r.steps, r.tool_output_bytes), (3, 2));
        let r = go(vec![a(), a(), b(), a(), a(), done()], Limits::default(), Outcome::Done);
        assert_eq!(r.outcome, Some(Outcome::Done));
    }

    #[test]
    fn a_trace_holds_names_and_sizes_but_no_values() {
        let script = || vec![
            reply(r#"{"tool":"echo","args":{"text":"SECRETVALUE"}}"#),
            reply(r#"{"tool":"Write","args":{"file_path":"SECRETPATH","SECRET prose key":"x"}}"#),
            reply("SECRETPROSE"),
            reply(r#"{"tool":"finish","args":{}}"#),
        ];
        let r = go(script(), Limits { trace: true, ..Limits::default() }, Outcome::Done);
        let text = serde_json::to_string(&r.trace).unwrap();
        assert!(!text.contains("SECRET"), "{text}");
        assert_eq!(r.trace.len(), 4);
        assert_eq!((&r.trace[0]["action"], &r.trace[0]["result"], &r.trace[0]["result_bytes"]), (&json!("echo"), &json!("ok"), &json!(11)));
        assert_eq!((&r.trace[1]["action"], &r.trace[1]["arg_keys"]), (&json!("Write"), &json!(["?", "file_path"])));
        assert_eq!((&r.trace[3]["step"], &r.trace[3]["action"], &r.trace[3]["result"]), (&json!(4), &json!("finish"), &json!("ok")));
        assert!(go(script(), Limits::default(), Outcome::Done).trace.is_empty());
        // An error that repeats an argument is blanked, then cut.
        assert_eq!(trace_error("SECRETPATH is protected\nSECOND", &json!({"path": "./SECRETPATH"})), "<arg> is protected");
        assert_eq!(trace_error(&"e".repeat(500), &Value::Null).len(), TRACE_ERROR_CHARS);
        assert_eq!(error_kind("permission denied: x"), "refused-by-permission");
        assert_eq!(error_kind("creating a is not allowed for this task"), "refused");
        assert_eq!(error_kind("old text not found"), "error");
    }

    #[test]
    fn finish_outcome_comes_from_the_verifier_not_the_model() {
        // A failed check is not the end: the model gets another call until the step budget runs out.
        let limits = Limits { max_steps: 2, ..Limits::default() };
        let script = vec![reply(r#"{"tool":"finish","args":{}}"#), reply(r#"{"tool":"finish","args":{}}"#)];
        let r = go(script, limits, Outcome::NotDone("checks red".into()));
        assert_eq!(r.outcome, Some(Outcome::NotDone("step budget exhausted".into())));
        assert_eq!(r.model_calls, 2);
    }

    #[test]
    fn verifier_blocked_ends_the_run_without_repair() {
        let r = go(vec![reply(r#"{"tool":"finish","args":{}}"#)], Limits::default(), Outcome::Blocked("no checks".into()));
        assert_eq!(r.outcome, Some(Outcome::Blocked("no checks".into())));
        assert_eq!(r.model_calls, 1);
    }

    #[test]
    fn tool_observation_is_fed_back_and_counted() {
        let r = go(
            vec![reply(r#"Sure. {"tool":"echo","args":{"text":"hi"}}"#), reply(r#"{"tool":"finish","args":{}}"#)],
            Limits::default(),
            Outcome::Done,
        );
        assert_eq!(r.outcome, Some(Outcome::Done));
        assert_eq!(r.tool_output_bytes, 2);
        assert_eq!((r.prompt_tokens, r.completion_tokens), (20, 10));
    }

    #[test]
    fn invalid_reply_costs_a_step_and_is_counted() {
        let r = go(vec![reply("no json here"), reply(r#"{"tool":"finish","args":{}}"#)], Limits::default(), Outcome::Done);
        assert_eq!(r.invalid_actions, 1);
        assert_eq!(r.steps, 2);
    }

    #[test]
    fn step_budget_stops_a_looping_model() {
        let limits = Limits { max_steps: 3, ..Limits::default() };
        // Different each time, or the repeat rule would stop it first.
        let script = (0..10).map(|i| reply(&format!(r#"{{"tool":"echo","args":{{"text":"{i}"}}}}"#))).collect();
        let r = go(script, limits, Outcome::Done);
        assert_eq!(r.steps, 3);
        assert_eq!(r.outcome, Some(Outcome::NotDone("step budget exhausted".into())));
    }

    #[test]
    fn token_budget_stops_before_the_next_call() {
        let limits = Limits { max_total_tokens: 15, ..Limits::default() };
        let script = vec![reply(r#"{"tool":"echo","args":{"text":"x"}}"#), reply(r#"{"tool":"finish","args":{}}"#)];
        let r = go(script, limits, Outcome::Done);
        assert_eq!(r.model_calls, 1);
        assert_eq!(r.outcome, Some(Outcome::NotDone("token budget exhausted".into())));
    }

    #[test]
    fn unreported_tokens_are_counted_as_unknown_not_zero() {
        let unreported = Ok(Reply { text: r#"{"tool":"finish","args":{}}"#.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None });
        let r = go(vec![unreported], Limits::default(), Outcome::Done);
        assert_eq!(r.tokens_unreported_calls, 1);
        assert_eq!((r.prompt_tokens, r.completion_tokens), (0, 0));
    }

    #[test]
    fn model_error_ends_the_task_with_error_outcome() {
        let r = go(vec![Err(ModelError::other("server down"))], Limits::default(), Outcome::Done);
        assert_eq!(r.outcome, Some(Outcome::Error("Other: server down".into())));
    }

    #[test]
    fn bad_tool_args_become_an_observation_not_a_crash() {
        let r = go(
            vec![reply(r#"{"tool":"echo","args":{}}"#), reply(r#"{"tool":"finish","args":{}}"#)],
            Limits::default(),
            Outcome::Done,
        );
        assert_eq!(r.outcome, Some(Outcome::Done));
        assert!(r.tool_output_bytes > 0);
    }

    #[test]
    fn large_observation_is_clipped_on_a_char_boundary() {
        let mut out = "é".repeat(10);
        out = clip(out, 5);
        assert!(out.starts_with("éé"));
        assert!(out.contains("truncated"));
    }

    #[test]
    fn parse_action_accepts_a_code_fence() {
        let text = "```json\n{\"tool\": \"finish\", \"args\": {}}\n```";
        assert_eq!(parse_action(text).unwrap()["tool"], json!("finish"));
    }

    #[test]
    fn parse_action_skips_prose_and_requires_tool_field() {
        assert!(parse_action(r#"{"args":{}}"#).is_none());
        assert_eq!(parse_action(r#"ok {"tool":"x","args":{}} trailing"#).unwrap()["tool"], json!("x"));
    }

    fn raw(text: &str, prompt: u64, completion: u64) -> Result<Reply, ModelError> {
        Ok(Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: Some(prompt), completion_tokens: Some(completion), cost_usd: None })
    }

    #[test]
    fn finish_that_crosses_the_token_budget_is_not_accepted() {
        // The finish call costs 15 tokens against a budget of 12. The verifier would pass, but must not be asked.
        let limits = Limits { max_total_tokens: 12, ..Limits::default() };
        let mut calls = 0;
        let mut model = Scripted(vec![reply(r#"{"tool":"finish","args":{}}"#)]);
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(Echo)];
        let mut v = |_: &Value| {
            calls += 1;
            Outcome::Done
        };
        let r = run("goal", &mut model, &mut tools, limits, &mut v);
        assert_eq!(calls, 0, "verifier must not run after the budget is exceeded");
        assert_eq!(r.outcome, Some(Outcome::NotDone("token budget exceeded".into())));
    }

    #[test]
    fn failed_verification_is_fed_back_and_the_model_repairs_the_work() {
        let fails = std::rc::Rc::new(std::cell::Cell::new(1));
        let f = fails.clone();
        let mut v = move |_: &Value| {
            if f.get() > 0 {
                f.set(f.get() - 1);
                Outcome::NotDone("check failed: cargo test".into())
            } else {
                Outcome::Done
            }
        };
        let seen = std::rc::Rc::new(std::cell::RefCell::new(Vec::new()));
        let script = vec![
            reply(r#"{"tool":"finish","args":{}}"#),
            reply(r#"{"tool":"echo","args":{"text":"fixed"}}"#),
            reply(r#"{"tool":"finish","args":{}}"#),
        ];
        let mut model = Recording { seen: seen.clone(), script };
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(Echo)];
        let r = run("goal", &mut model, &mut tools, Limits::default(), &mut v);
        assert_eq!(r.outcome, Some(Outcome::Done));
        assert_eq!(r.model_calls, 3);
        assert_eq!(fails.get(), 0);
        // Three calls, and the last one saw the verifier's failure message as an extra message.
        assert_eq!(seen.borrow().len(), 3);
        assert!(seen.borrow()[2].len() > seen.borrow()[1].len());
    }

    #[test]
    fn repair_loop_ends_as_not_done_when_steps_run_out() {
        let limits = Limits { max_steps: 2, ..Limits::default() };
        let mut v = |_: &Value| Outcome::NotDone("still red".into());
        let script = vec![reply(r#"{"tool":"finish","args":{}}"#), reply(r#"{"tool":"finish","args":{}}"#)];
        let mut model = Scripted(script);
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(Echo)];
        let r = run("goal", &mut model, &mut tools, limits, &mut v);
        assert_eq!(r.outcome, Some(Outcome::NotDone("step budget exhausted".into())));
    }

    #[test]
    fn structured_call_with_non_object_args_is_invalid_and_does_not_verify() {
        let bad = Ok(Reply {
            text: String::new(),
            tool_call: Some(crate::model::ToolCall { name: "finish".into(), args: json!("oops") }),
            cached_prompt_tokens: None,
            prompt_tokens: Some(1),
            completion_tokens: Some(1),
            cost_usd: None,
        });
        let mut calls = 0;
        let mut model = Scripted(vec![bad, reply(r#"{"tool":"finish","args":{}}"#)]);
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(Echo)];
        let mut v = |_: &Value| {
            calls += 1;
            Outcome::Done
        };
        let r = run("goal", &mut model, &mut tools, Limits::default(), &mut v);
        assert_eq!(r.invalid_actions, 1);
        assert_eq!(calls, 1, "only the valid finish reaches the verifier");
        assert_eq!(r.outcome, Some(Outcome::Done));
    }

    #[test]
    fn cancel_set_during_a_tool_stops_before_the_next_model_call() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct SetFlag(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Tool for SetFlag {
            fn name(&self) -> &str { "work" }
            fn run(&mut self, _: &Value) -> Result<String, String> {
                self.0.store(true, Ordering::SeqCst);
                Ok("done step".into())
            }
        }
        let limits = Limits { cancel: Some(flag.clone()), ..Limits::default() };
        let script = vec![reply(r#"{"tool":"work","args":{}}"#), reply(r#"{"tool":"finish","args":{}}"#)];
        let mut model = Scripted(script);
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(SetFlag(flag))];
        let mut v = |_: &Value| Outcome::Done;
        let r = run("goal", &mut model, &mut tools, limits, &mut v);
        assert_eq!(r.outcome, Some(Outcome::Cancelled));
        assert_eq!(r.model_calls, 1);
        assert_eq!(model.0.len(), 1, "no further model call after cancel");
    }

    #[test]
    fn cancel_set_during_a_model_call_stops_before_the_tool_runs() {
        let flag = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        struct Flagging(std::sync::Arc<std::sync::atomic::AtomicBool>);
        impl Model for Flagging {
            fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
                self.0.store(true, Ordering::SeqCst);
                raw(r#"{"tool":"echo","args":{"text":"x"}}"#, 1, 1)
            }
        }
        let runs = std::rc::Rc::new(std::cell::Cell::new(0));
        struct Counted(std::rc::Rc<std::cell::Cell<u32>>);
        impl Tool for Counted {
            fn name(&self) -> &str { "echo" }
            fn run(&mut self, _: &Value) -> Result<String, String> {
                self.0.set(self.0.get() + 1);
                Ok("x".into())
            }
        }
        let limits = Limits { cancel: Some(flag.clone()), ..Limits::default() };
        let mut model = Flagging(flag);
        let mut tools: Vec<Box<dyn Tool>> = vec![Box::new(Counted(runs.clone()))];
        let mut v = |_: &Value| Outcome::Done;
        let r = run("goal", &mut model, &mut tools, limits, &mut v);
        assert_eq!(r.outcome, Some(Outcome::Cancelled));
        assert_eq!(runs.get(), 0, "tool must not run after cancel");
    }

    #[test]
    fn a_cancelled_model_call_ends_as_cancelled_not_error() {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        struct Aborted(std::sync::Arc<AtomicBool>);
        impl Model for Aborted {
            fn complete(&mut self, _: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
                self.0.store(true, Ordering::SeqCst);
                Err(ModelError::other("cancelled"))
            }
        }
        let limits = Limits { cancel: Some(flag.clone()), ..Limits::default() };
        let r = run("goal", &mut Aborted(flag), &mut [], limits, &mut |_: &Value| Outcome::Done);
        assert_eq!(r.outcome, Some(Outcome::Cancelled));
    }

    #[test]
    fn cancel_during_verification_does_not_end_as_done() {
        let flag = std::sync::Arc::new(AtomicBool::new(false));
        let limits = Limits { cancel: Some(flag.clone()), ..Limits::default() };
        let mut model = Scripted(vec![reply(r#"{"tool":"finish","args":{}}"#)]);
        let mut verify = |_: &Value| {
            flag.store(true, Ordering::SeqCst);
            Outcome::Done
        };
        let r = run("goal", &mut model, &mut [], limits, &mut verify);
        assert_eq!(r.outcome, Some(Outcome::Cancelled));
    }

    #[test]
    fn zero_deadline_stops_before_the_first_model_call() {
        let limits = Limits { deadline: std::time::Duration::ZERO, ..Limits::default() };
        let r = go(vec![reply(r#"{"tool":"finish","args":{}}"#)], limits, Outcome::Done);
        assert_eq!(r.model_calls, 0);
        assert_eq!(r.outcome, Some(Outcome::NotDone("time budget exhausted".into())));
    }

    #[test]
    fn huge_token_counts_saturate_instead_of_wrapping() {
        let limits = Limits { max_total_tokens: 20_000, ..Limits::default() };
        let r = go(vec![raw(r#"{"tool":"finish","args":{}}"#, u64::MAX, 5)], limits, Outcome::Done);
        assert_eq!(r.prompt_tokens, u64::MAX);
        assert_eq!(r.outcome, Some(Outcome::NotDone("token budget exceeded".into())));
    }

    #[test]
    fn auth_failure_ends_the_run_at_once_with_its_category() {
        let r = go(vec![Err(ModelError::new(crate::model::ErrorKind::Auth, "bad key"))], Limits::default(), Outcome::Done);
        assert_eq!(r.model_calls, 1, "an auth failure must not be retried by the kernel");
        match r.outcome {
            Some(Outcome::Error(msg)) => assert_eq!(msg, "Auth: bad key"),
            other => panic!("expected Error, got {other:?}"),
        }
    }
}
