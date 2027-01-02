//! Read-only subagents. The chat's `task` and a coding run share the prompt, the limits, how a call is read
//! from a reply and how an answer is capped. A coding run also gets its own loop and parallel fan-out here
//! (the chat keeps its loop in `bribey-cli`, which compacts history).

use std::cell::RefCell;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bribey_core::kernel::estimate;
use bribey_core::model::ToolSpec;
use bribey_core::{Message, Model, Reply, Role, Tool};
use serde_json::{json, Value};

use crate::cost::Total;
use crate::permission::{self, Action, Confirm, Mode, Policy, Risk, Rules};
use crate::tools::{self, default_tools, Env};
use crate::verify::Contract;

/// Prompt and reply tokens after which a subagent is told to answer; that one answering call may go past it.
pub const TASK_TOKENS: u64 = 50_000;
pub const MAX_ANSWER_BYTES: usize = 4000;
pub const SUBAGENT: &str = "You are a subagent with read-only tools. Do the one job in the message, then reply with your \
findings in plain text, briefly. Only that reply is passed on.";
pub const MAX_PARALLEL: usize = 3;
pub(crate) const DEFAULT_STEPS: u64 = 8;
pub(crate) const MAX_STEPS: u64 = 12;
const READ_ONLY: [&str; 8] = ["read", "list", "glob", "grep", "find_symbol", "find_references", "git_status", "git_diff"];
const DROPPED: &str = "[earlier tool message dropped to fit]";

/// The answer after a reasoning model's thinking; empty when the thinking never finished.
pub fn without_thinking(s: &str) -> &str {
    match s.rsplit_once("</think>") {
        Some((_, answer)) => answer.trim(),
        None if s.contains("<think>") => "",
        None => s.trim(),
    }
}

/// A structured call, or a reply that is nothing but one JSON call of a known tool. JSON quoted inside an answer
/// is part of the answer and runs nothing.
pub fn action(reply: &Reply, specs: &[ToolSpec]) -> Option<(String, Value)> {
    actions(reply, specs).into_iter().next()
}

/// The only tools that run when bare JSON calls follow prose: they look, or change project files that /undo restores.
/// Anything that runs a command or reaches outside the project must be the whole reply.
const AFTER_PROSE: [&str; 15] = ["read", "list", "glob", "grep", "find_symbol", "find_references", "git_status", "git_diff", "todo", "write", "edit", "multi_edit", "find", "ask", "task"];

/// Every call in a reply. Without a structured one, the text must be calls alone, as JSON objects or `<tool_call>`
/// blocks. After prose, calls must end the reply, outside any code fence: `<tool_call>` blocks are the model's own
/// call format (a server with native tools parses them), while JSON objects run only for the tools in `AFTER_PROSE`.
pub fn actions(reply: &Reply, specs: &[ToolSpec]) -> Vec<(String, Value)> {
    if let Some(call) = &reply.tool_call {
        return vec![(call.name.clone(), call.args.clone())];
    }
    let text = without_thinking(&reply.text);
    let bare = unfenced(text);
    if let Some(calls) = calls(bare, specs) {
        return calls;
    }
    // Prose first. An open code fence before the call means it is a quotation.
    // `<tool_call>` is the model's own marker, so it may follow prose on the same line; a JSON object may not.
    // Either key order: the history the model is shown writes `args` first.
    let json = ["\n{\"tool\"", "\n{\"args\""].iter().filter_map(|m| text.find(m)).min().map(|i| i + 1);
    let Some(at) = [text.find("<tool_call>"), json].into_iter().flatten().min() else {
        return Vec::new();
    };
    match calls(&text[at..], specs) {
        Some(calls) if text[..at].matches("```").count().is_multiple_of(2) && (text[at..].starts_with('<') || calls.iter().all(|c| AFTER_PROSE.contains(&c.0.as_str()))) => calls,
        _ => Vec::new(),
    }
}

/// A reply that is one fenced block, without the fence.
fn unfenced(text: &str) -> &str {
    let inside = text.strip_prefix("```").map_or(text, |t| t.trim_start_matches(|c: char| c.is_ascii_alphabetic()));
    inside.trim_end_matches("```").trim()
}

/// Whether a reply that holds no call `actions` can read was still meant as one: cut off, without the tool's name, in
/// an unknown form, or after prose where it does not run. A call quoted in a code fence or inside a line is not.
pub fn broken_call(text: &str) -> bool {
    if text.rfind("<tool_call>").is_some_and(|at| !text[at..].contains("</tool_call>")) {
        return true;
    }
    let text = without_thinking(text);
    let bare = unfenced(text);
    let keys = |t: &str| ["tool", "args"].iter().any(|k| t.strip_prefix('{').is_some_and(|t| t.trim_start().starts_with(&format!("\"{k}\""))));
    let whole = match serde_json::from_str::<Value>(bare) {
        Ok(v) => bribey_core::protocol::json_call(&v).is_some() || v["args"].is_object() && v.as_object().is_some_and(|o| o.len() == 1),
        Err(_) => keys(bare),
    };
    let mut fenced = false;
    let marked = |line: &str| {
        fenced ^= line.trim_start().starts_with("```");
        !fenced && ["<tool>", "<tool_call>", "<function="].iter().any(|m| line.trim_start().starts_with(m))
    };
    // A JSON call that ends a reply after other text did not run: it needs the whole reply.
    let trailing = text.rfind("\n{\"tool\"").map(|at| text[at..].trim_end().trim_end_matches("```"));
    whole || bare.lines().any(marked) || trailing.is_some_and(|t| serde_json::from_str::<Value>(t).is_ok_and(|v| v["args"].is_object()))
}

/// `text` as nothing but calls; None when anything else is in it.
fn calls(mut text: &str, specs: &[ToolSpec]) -> Option<Vec<(String, Value)>> {
    // Old and coding-only names are calls too: the harness refuses them and says why.
    let known = |name: &str| specs.iter().any(|s| s.name == name) || tools::known(name);
    let mut out = Vec::new();
    loop {
        text = text.trim_start();
        if text.is_empty() {
            return (!out.is_empty()).then_some(out);
        }
        if text.starts_with('{') {
            let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
            let value = values.next()?.ok()?;
            let call = match (value["tool"].as_str(), bribey_core::protocol::json_call(&value)) {
                (Some(name), _) if known(name) => (name.to_string(), value.get("args").cloned().unwrap_or_else(|| json!({}))),
                // Nothing but a tool and its arguments is a call, if to a tool that does not exist: the answer says which do.
                (tool, Some(call)) if known(&call.name) || (tool.is_some() && value.as_object().is_some_and(|o| o.len() == 2)) => (call.name, call.args),
                _ => return None,
            };
            out.push(call);
            text = &text[values.byte_offset()..];
        } else {
            let tagged = bribey_core::protocol::tagged_calls(text, specs)?;
            out.extend(tagged.into_iter().map(|c| (c.name, c.args)));
            return Some(out);
        }
    }
}

/// How tools are described to a model without native tool calls.
pub fn text_protocol(specs: &[ToolSpec]) -> String {
    let mut out = String::from(
        "\n\nTo use a tool, reply with only one JSON object {\"tool\": NAME, \"args\": {...}} and nothing else. You then \
         get its result and may use another. Several calls that do not depend on each other may go in one reply, one object \
         per line. To answer, reply in plain text.\nTools:",
    );
    out.push('\n');
    out.push_str(&bribey_core::protocol::signatures(specs));
    out
}

/// A subagent's answer as its parent gets it: no thinking, at most `MAX_ANSWER_BYTES`.
pub fn cap_answer(text: &str) -> String {
    const CUT: &str = "\n[answer cut]";
    let text = without_thinking(text);
    if text.len() <= MAX_ANSWER_BYTES {
        return text.to_string();
    }
    let mut end = MAX_ANSWER_BYTES - CUT.len();
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}{CUT}", &text[..end])
}

/// What a coding run needs to offer `task` to its lead model.
pub struct Subagents {
    /// Subagents the whole run may start.
    pub max_jobs: u32,
    /// How many run at once, 1 to `MAX_PARALLEL`.
    pub parallel: usize,
    /// A fresh model for one subagent. It should watch the run's cancel flag, to stop a call in flight.
    pub model: Box<dyn Fn() -> Box<dyn Model + Send>>,
}

/// What one subagent did and cost. Never its text.
#[derive(Debug, Clone)]
pub struct SubReport {
    pub id: String,
    /// Tool calls it ran.
    pub steps: u32,
    pub outcome: &'static str,
    /// One per model call, usage only; a failed call is one with no usage.
    pub replies: Vec<Reply>,
}

/// Each subagent's cost, and their sum. `model` is the price label, as for `Total::add_reply`.
pub fn totals(reports: &[SubReport], model: &str) -> (Vec<(String, Total)>, Total) {
    let mut all = Total::default();
    let each = reports
        .iter()
        .map(|r| {
            let mut own = Total::default();
            for reply in &r.replies {
                own.add_reply(model, reply);
                all.add_reply(model, reply);
            }
            (r.id.clone(), own)
        })
        .collect();
    (each, all)
}

/// What every subagent of one run shares. Owned data only, so each thread builds its own tools from it.
#[derive(Clone)]
pub(crate) struct Scope {
    pub root: PathBuf,
    /// With the hidden and protected files the lead cannot see.
    pub contract: Contract,
    pub rules: Rules,
    pub log: Option<PathBuf>,
    pub check_timeout: Duration,
    pub cancel: Arc<AtomicBool>,
    pub deadline: Instant,
    pub window: Option<usize>,
    pub max_output: u32,
}

struct Done {
    answer: Result<String, String>,
    outcome: &'static str,
    steps: u32,
    replies: Vec<Reply>,
}

impl Done {
    fn stopped(mut self, outcome: &'static str, why: &str) -> Done {
        self.answer = Ok(format!("[stopped: {why}]"));
        self.outcome = outcome;
        self
    }

    fn failed(mut self, outcome: &'static str, why: String) -> Done {
        self.answer = Err(why);
        self.outcome = outcome;
        self
    }
}

fn usage_only(reply: Option<&Reply>) -> Reply {
    Reply {
        text: String::new(),
        tool_call: None,
        cached_prompt_tokens: reply.and_then(|r| r.cached_prompt_tokens),
        prompt_tokens: reply.and_then(|r| r.prompt_tokens),
        completion_tokens: reply.and_then(|r| r.completion_tokens),
        cost_usd: reply.and_then(|r| r.cost_usd),
    }
}

/// One subagent: a fresh history, the read tools, until it answers or a limit stops it.
fn run_one(model: &mut dyn Model, scope: &Scope, prompt: &str, cap: u32) -> Done {
    let mut done = Done { answer: Ok(String::new()), outcome: "answered", steps: 0, replies: Vec::new() };
    let env = Rc::new(RefCell::new(Env {
        vision: model.accepts_images(),
        root: scope.root.clone(),
        contract: scope.contract.clone(),
        read_only: true,
        check_timeout: scope.check_timeout,
        max_search_hits: 30,
        cancel: scope.cancel.clone(),
        lint: Ok(Default::default()),
        first_check: None,
    }));
    let policy = Rc::new(Policy { mode: Mode::Plan, rules: scope.rules.clone(), log: scope.log.clone() });
    // The same gated tools as the lead, minus everything that is not a read: the rest does not exist here.
    let mut tools: Vec<Box<dyn Tool>> = permission::gate(default_tools(env.clone()), &env, policy.clone());
    tools.retain(|t| READ_ONLY.contains(&t.name()));
    let specs: Vec<ToolSpec> = tools.iter().map(|t| ToolSpec { name: t.name().into(), description: t.description().into(), schema: t.schema() }).collect();
    let native = model.supports_tools();
    let system = if native { SUBAGENT.to_string() } else { format!("{SUBAGENT}{}", text_protocol(&specs)) };
    let mut msgs = vec![Message { role: Role::System, content: system }, Message { role: Role::User, content: prompt.to_string() }];
    let beside: &[ToolSpec] = if native { &specs } else { &[] };
    let held: usize = beside.iter().map(|t| (t.name.len() + t.description.len() + t.schema.to_string().len()) / 3).sum();
    let (mut used, mut over) = (0u64, false);
    loop {
        if scope.cancel.load(Ordering::SeqCst) {
            return done.failed("cancelled", "cancelled".into());
        }
        if Instant::now() >= scope.deadline {
            return done.stopped("time_budget", "time budget used up");
        }
        let mut max_output = scope.max_output;
        // As the kernel does: with a known window the reply gets the room the prompt leaves.
        if let Some(window) = scope.window {
            let all = window.saturating_sub(held + 200);
            let room = all.saturating_sub((scope.max_output as usize).min(window / 3));
            let size = |m: &[Message]| m.iter().map(|m| estimate(&m.content)).sum::<usize>();
            // Oldest tool results first; they sit at every other index after the prompt.
            for i in (3..msgs.len()).step_by(2) {
                if size(&msgs) <= room {
                    break;
                }
                msgs[i].content = DROPPED.into();
            }
            if size(&msgs) > room {
                return done.stopped("context_full", "the context is full");
            }
            max_output = u32::try_from(all - size(&msgs)).unwrap_or(u32::MAX);
        }
        let reply = match bribey_core::events::model_call(model, &msgs, beside, max_output) {
            Ok(r) => r,
            Err(e) => {
                done.replies.push(usage_only(None));
                if scope.cancel.load(Ordering::SeqCst) {
                    return done.failed("cancelled", "cancelled".into());
                }
                return done.failed("model_error", format!("{:?}: {}", e.kind, e.message));
            }
        };
        done.replies.push(usage_only(Some(&reply)));
        let sent: usize = msgs.iter().map(|m| estimate(&m.content)).sum::<usize>() + held;
        used += reply.prompt_tokens.unwrap_or(sent as u64) + reply.completion_tokens.unwrap_or(estimate(&reply.text) as u64);
        let Some((name, args)) = action(&reply, &specs) else {
            let text = cap_answer(&reply.text);
            if text.is_empty() {
                return done.failed("empty_answer", "the subagent gave no answer".into());
            }
            done.answer = Ok(text);
            return done;
        };
        if over {
            return done.stopped("token_budget", "token budget used up");
        }
        if done.steps >= cap {
            return done.stopped("step_limit", &format!("step limit of {cap} tool calls reached"));
        }
        if scope.cancel.load(Ordering::SeqCst) {
            return done.failed("cancelled", "cancelled".into());
        }
        done.steps += 1;
        bribey_core::events::tool_call(&name, &args);
        let result = match tools.iter_mut().find(|t| t.name() == name) {
            Some(tool) => {
                let ran = tool.run(&args);
                bribey_core::events::tool_result(&name, &args, &ran);
                ran.unwrap_or_else(|e| format!("Tool error: {e}"))
            }
            None => {
                // Only registry names are logged; anything else is the model's own text.
                let target = if tools::known(&name) { name.as_str() } else { "" };
                match policy.record("unknown", target, "deny", "a subagent") {
                    Ok(()) => format!("Tool error: permission denied: {name} is not available in a subagent"),
                    Err(e) => format!("Tool error: {e}"),
                }
            }
        };
        over = used >= TASK_TOKENS;
        let mut result = cap_answer_bytes(result);
        if over || done.steps == cap {
            result.push_str("\nNo more tool calls: answer now in plain text.");
        }
        msgs.push(Message { role: Role::Assistant, content: json!({"tool": name, "args": args}).to_string() });
        msgs.push(Message { role: Role::User, content: result });
    }
}

/// A tool result inside a subagent, cut like the lead's.
fn cap_answer_bytes(mut text: String) -> String {
    if text.len() > MAX_ANSWER_BYTES {
        let mut end = MAX_ANSWER_BYTES;
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str("\n[truncated]");
    }
    text
}

/// The lead's `task` tool in a coding run.
pub(crate) struct TaskTool {
    pub subagents: Subagents,
    pub scope: Scope,
    pub run_id: String,
    pub started: u32,
    pub reports: Rc<RefCell<Vec<SubReport>>>,
}

impl TaskTool {
    /// Enough room for a full call's answers, so the kernel's cut does not drop the later ones.
    pub const RESULT_BYTES: usize = MAX_PARALLEL * MAX_ANSWER_BYTES + 600;

    fn policy(&self) -> Policy {
        Policy { mode: Mode::Plan, rules: self.scope.rules.clone(), log: self.scope.log.clone() }
    }
}

impl Tool for TaskTool {
    fn name(&self) -> &str {
        "task"
    }

    fn description(&self) -> &str {
        "Delegate research to read-only subagents that run at the same time. Each sees only its own prompt and returns \
         its answer. jobs: [{prompt, max_steps: 1 to 12}]."
    }

    fn schema(&self) -> Value {
        json!({"type": "object", "properties": {"jobs": {"type": "array", "maxItems": MAX_PARALLEL, "items": {"type": "object",
            "properties": {"prompt": {"type": "string"}, "max_steps": {"type": "integer"}}, "required": ["prompt"]}}}, "required": ["jobs"]})
    }

    fn run(&mut self, args: &Value) -> Result<String, String> {
        let policy = self.policy();
        let jobs = args["jobs"].as_array().filter(|j| !j.is_empty() && j.len() <= MAX_PARALLEL);
        let Some(jobs) = jobs else {
            policy.record("task", "", "invalid", "bad arguments")?;
            return Err(format!("'jobs' must be an array of 1 to {MAX_PARALLEL} objects with a prompt"));
        };
        let never = Default::default();
        policy.permit(Action::Read, ".", "task", Risk::Routine, Some(Confirm { question: "", approve: &mut |_| false, cancel: &never }))?;

        let mut results: Vec<Result<String, String>> = Vec::new();
        // (position in `results`, id, prompt, step cap)
        let mut ready: Vec<(usize, String, String, u32)> = Vec::new();
        for (at, job) in jobs.iter().enumerate() {
            let prompt = job["prompt"].as_str().filter(|p| !p.trim().is_empty());
            results.push(match prompt {
                None => Err("missing string argument 'prompt'".into()),
                Some(_) if self.started >= self.subagents.max_jobs => Err(format!("no subagents left: this run allows {}", self.subagents.max_jobs)),
                Some(p) => {
                    self.started += 1;
                    let cap = job["max_steps"].as_u64().unwrap_or(DEFAULT_STEPS).clamp(1, MAX_STEPS) as u32;
                    ready.push((at, format!("{}-s{}", self.run_id, self.started), p.to_string(), cap));
                    Err("did not run".into())
                }
            });
        }

        for batch in ready.chunks(self.subagents.parallel.clamp(1, MAX_PARALLEL)) {
            // An unlogged subagent does not start.
            let mut starting = Vec::new();
            for job in batch {
                match policy.record("subagent_start", &job.1, "allow", "0 steps") {
                    Ok(()) => starting.push((job, (self.subagents.model)())),
                    Err(e) => results[job.0] = Err(e),
                }
            }
            let scope = &self.scope;
            let finished: Vec<_> = std::thread::scope(|threads| {
                let running: Vec<_> = starting
                    .into_iter()
                    .map(|((at, id, prompt, cap), mut model)| {
                        let scope = scope.clone();
                        let log = bribey_core::events::handle();
                        let run = move || {
                            let _log = bribey_core::events::adopt(log);
                            run_one(model.as_mut(), &scope, prompt, *cap)
                        };
                        (*at, id, threads.spawn(run))
                    })
                    .collect();
                running.into_iter().map(|(at, id, thread)| (at, id, thread.join())).collect()
            });
            for (at, id, joined) in finished {
                let done = joined.unwrap_or_else(|_| Done {
                    answer: Err("the subagent crashed".into()),
                    outcome: "crashed",
                    steps: 0,
                    replies: vec![usage_only(None)],
                });
                let logged = policy.record("subagent_finish", id, done.outcome, &format!("{} steps", done.steps));
                self.reports.borrow_mut().push(SubReport { id: id.clone(), steps: done.steps, outcome: done.outcome, replies: done.replies });
                results[at] = logged.and(done.answer);
            }
        }

        let failed = results.iter().all(Result::is_err);
        let text = results
            .into_iter()
            .enumerate()
            .map(|(i, r)| match r {
                Ok(answer) => format!("Job {}:\n{answer}", i + 1),
                Err(e) => format!("Job {} failed: {e}", i + 1),
            })
            .collect::<Vec<_>>()
            .join("\n\n");
        if failed {
            return Err(text);
        }
        Ok(tools::result_text("task", &text))
    }
}

#[cfg(test)]
mod call_tests {
    use super::*;

    fn names(text: &str) -> Vec<String> {
        let reply = Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None };
        actions(&reply, &tools::registry()).into_iter().map(|c| format!("{} {}", c.0, c.1)).collect()
    }

    #[test]
    fn calls_are_read_from_both_forms_and_quotations_run_nothing_that_changes() {
        let xml = "<tool_call>\n<function=read>\n<parameter=path>\n12\n</parameter>\n<parameter=limit>\n5\n</parameter>\n</function>\n</tool_call>";
        assert_eq!(names(xml), [r#"read {"limit":5,"path":"12"}"#]);
        assert_eq!(names(&format!("Let me look.\n\n{xml}")).len(), 1);
        assert_eq!(names(&format!("Let me look.{xml}")).len(), 1);
        assert!(names(&format!("Like so:\n```\n{xml}")).is_empty() && names(&format!("{xml}\nis the form")).is_empty());
        assert_eq!(names("{\"tool\": \"list\", \"args\": {}}\n{\"tool\": \"shell\", \"args\": {}}").len(), 2);
        assert_eq!(names("Searching.\n{\"tool\": \"glob\", \"args\": {}}").len(), 1);
        assert_eq!(names("Now the CSS.\n\n{\"tool\":\"write\",\"args\":{\"path\":\"a\",\"content\":\"x\"}}").len(), 1);
        assert_eq!(names("Let me ask.\n{\"tool\":\"ask\",\"args\":{}}\n{\"tool\":\"task\",\"args\":{}}").len(), 2);
        assert!(names("Like so:\n{\"tool\":\"web\",\"args\":{}}").is_empty());
        for quoted in ["Use this:\n{\"tool\": \"shell\", \"args\": {}}", "Like so:\n```\n{\"tool\": \"list\", \"args\": {}}", "{\"tool\": \"list\"} is how"] {
            assert!(names(quoted).is_empty(), "{quoted}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bribey_core::model::{ModelError, ToolCall};
    use std::fs;
    use std::sync::atomic::AtomicUsize;
    use std::sync::Mutex;

    type Script = Arc<dyn Fn(&[Message], &[ToolSpec]) -> Result<Reply, ModelError> + Send + Sync>;

    struct Fake(Script);

    impl Model for Fake {
        fn supports_tools(&self) -> bool {
            true
        }
        fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            (self.0)(messages, tools)
        }
    }

    fn say(text: &str) -> Reply {
        Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: Some(100), completion_tokens: Some(10), cost_usd: Some(0.25) }
    }

    fn call(name: &str, args: Value) -> Reply {
        Reply { tool_call: Some(ToolCall { name: name.into(), args }), ..say("") }
    }

    struct Setup {
        base: PathBuf,
        tool: TaskTool,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.base);
        }
    }

    impl Setup {
        fn audit(&self) -> String {
            fs::read_to_string(self.base.join("audit.log")).unwrap()
        }
    }

    fn setup(name: &str, max_jobs: u32, script: Script) -> Setup {
        let base = std::env::temp_dir().join(format!("bribey-sub-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let root = base.join("ws");
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join("a.txt"), "alpha\n").unwrap();
        let scope = Scope {
            root,
            contract: Contract { allow_new_files: true, checks: vec![vec!["true".into()]], ..Default::default() },
            rules: Rules::default(),
            log: Some(base.join("audit.log")),
            check_timeout: Duration::from_secs(5),
            cancel: Default::default(),
            deadline: Instant::now() + Duration::from_secs(60),
            window: None,
            max_output: 500,
        };
        let subagents = Subagents { max_jobs, parallel: 3, model: Box::new(move || Box::new(Fake(script.clone()))) };
        let tool = TaskTool { subagents, scope, run_id: "r".into(), started: 0, reports: Default::default() };
        Setup { base, tool }
    }

    fn jobs(prompts: &[&str]) -> Value {
        json!({"jobs": prompts.iter().map(|p| json!({"prompt": p})).collect::<Vec<_>>()})
    }

    #[test]
    fn a_subagent_has_only_the_read_tools() {
        const BANNED: [&str; 7] = ["edit", "multi_edit", "write", "shell", "web", "run_check", "task"];
        let seen = Arc::new(Mutex::new((Vec::<String>::new(), Vec::<String>::new())));
        let log = seen.clone();
        let mut s = setup("readonly", 1, Arc::new(move |msgs, specs| {
            let mut seen = log.lock().unwrap();
            seen.0 = specs.iter().map(|t| t.name.clone()).collect();
            let asked = (msgs.len() - 2) / 2;
            if asked > 0 {
                seen.1.push(msgs.last().unwrap().content.clone());
            }
            Ok(match BANNED.get(asked) {
                Some(n) => call(n, json!({"path": "a.txt", "content": "x", "overwrite": true, "old": "alpha", "new": "beta", "command": "touch b", "url": "https://example.com"})),
                None => say("done"),
            })
        }));
        s.tool.run(&json!({"jobs": [{"prompt": "p", "max_steps": 12}]})).unwrap();
        let seen = seen.lock().unwrap();
        let mut offered = seen.0.clone();
        offered.sort();
        let mut wanted = READ_ONLY.map(String::from).to_vec();
        wanted.sort();
        assert_eq!(offered, wanted);
        assert_eq!(seen.1.len(), BANNED.len());
        for (name, result) in BANNED.iter().zip(&seen.1) {
            assert!(result.contains(&format!("{name} is not available in a subagent")), "{name}: {result}");
        }
        assert_eq!(fs::read_to_string(s.base.join("ws/a.txt")).unwrap(), "alpha\n");
        assert!(!s.base.join("ws/b").exists());
    }

    #[test]
    fn parallel_subagents_run_at_once_and_return_in_request_order() {
        let arrived = Arc::new(AtomicUsize::new(0));
        let n = arrived.clone();
        let mut s = setup("order", 3, Arc::new(move |msgs, _| {
            let prompt = msgs[1].content.clone();
            n.fetch_add(1, Ordering::SeqCst);
            let end = Instant::now() + Duration::from_secs(5);
            // Only passes when all three are in a call at the same time.
            while n.load(Ordering::SeqCst) < 3 {
                if Instant::now() > end {
                    return Err(ModelError::other("ran alone"));
                }
                std::thread::sleep(Duration::from_millis(5));
            }
            // The first requested finishes last.
            std::thread::sleep(Duration::from_millis(match prompt.as_str() { "one" => 60, "two" => 30, _ => 0 }));
            Ok(say(&format!("answer-{prompt}")))
        }));
        let out = s.tool.run(&jobs(&["one", "two", "three"])).unwrap();
        assert!(out.ends_with("Job 1:\nanswer-one\n\nJob 2:\nanswer-two\n\nJob 3:\nanswer-three"), "{out}");
    }

    #[test]
    fn one_failing_subagent_does_not_cancel_the_others() {
        let mut s = setup("fail", 3, Arc::new(|msgs, _| match msgs[1].content.as_str() {
            "boom" => Err(ModelError::other("server broke")),
            "panic" => panic!("boom"),
            _ => Ok(say("fine")),
        }));
        let out = s.tool.run(&jobs(&["boom", "ok", "panic"])).unwrap();
        assert!(out.contains("Job 1 failed: Other: server broke"), "{out}");
        assert!(out.contains("Job 2:\nfine"), "{out}");
        assert!(out.contains("Job 3 failed: the subagent crashed"), "{out}");
        let outcomes: Vec<_> = s.tool.reports.borrow().iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, ["model_error", "answered", "crashed"]);
    }

    #[test]
    fn the_step_cap_stops_a_looping_subagent() {
        let calls = Arc::new(AtomicUsize::new(0));
        let n = calls.clone();
        let mut s = setup("cap", 2, Arc::new(move |_, _| {
            n.fetch_add(1, Ordering::SeqCst);
            Ok(call("read", json!({"path": "a.txt"})))
        }));
        for (asked, cap) in [(Value::Null, 8), (json!(99), 12)] {
            calls.store(0, Ordering::SeqCst);
            s.tool.started = 0;
            let out = s.tool.run(&json!({"jobs": [{"prompt": "p", "max_steps": asked}]})).unwrap();
            assert!(out.contains(&format!("[stopped: step limit of {cap} tool calls reached]")), "{out}");
            assert_eq!((calls.load(Ordering::SeqCst), s.tool.reports.borrow().last().unwrap().steps), (cap as usize + 1, cap));
        }
    }

    #[test]
    fn a_long_answer_is_capped_and_the_run_allows_only_max_jobs() {
        let mut s = setup("jobs", 2, Arc::new(|_, _| Ok(say(&"é".repeat(5000)))));
        let out = s.tool.run(&jobs(&["a", "b", "c"])).unwrap();
        assert!(out.contains("Job 3 failed: no subagents left: this run allows 2"), "{out}");
        let first = out.split("Job 1:\n").nth(1).unwrap().split("\n\nJob 2").next().unwrap();
        assert!(first.len() <= MAX_ANSWER_BYTES && first.ends_with("[answer cut]"));
        assert!(s.tool.run(&jobs(&["d"])).unwrap_err().contains("no subagents left"));
        assert_eq!(s.tool.reports.borrow().len(), 2);
    }

    #[test]
    fn the_cancel_flag_stops_every_subagent() {
        let flag: Arc<AtomicBool> = Default::default();
        let after = Arc::new(Mutex::new(std::collections::HashMap::<String, u32>::new()));
        let started = Arc::new(AtomicUsize::new(0));
        let (f, a, n) = (flag.clone(), after.clone(), started.clone());
        let mut s = setup("cancel", 3, Arc::new(move |msgs, _| {
            let prompt = msgs[1].content.clone();
            if f.load(Ordering::SeqCst) {
                *a.lock().unwrap().entry(prompt.clone()).or_default() += 1;
            }
            // Cancel once all three are looping.
            if n.fetch_add(1, Ordering::SeqCst) == 5 {
                f.store(true, Ordering::SeqCst);
            }
            std::thread::sleep(Duration::from_millis(10));
            Ok(call("read", json!({"path": "a.txt"})))
        }));
        s.tool.scope.cancel = flag;
        let out = s.tool.run(&jobs(&["a", "b", "c"])).unwrap_err();
        assert_eq!(out.matches("failed: cancelled").count(), 3, "{out}");
        assert!(after.lock().unwrap().values().all(|&calls| calls <= 1));
        assert!(started.load(Ordering::SeqCst) <= 9);
    }

    struct Limit(Arc<AtomicUsize>);
    impl Model for Limit {
        fn complete(&mut self, _: &[Message], _: &[ToolSpec], max_tokens: u32) -> Result<Reply, ModelError> {
            self.0.store(max_tokens as usize, Ordering::SeqCst);
            Ok(say("ok"))
        }
    }

    #[test]
    fn a_known_window_sets_the_reply_limit() {
        let s = setup("window", 1, Arc::new(|_, _| Ok(say("unused"))));
        let sent = Arc::new(AtomicUsize::new(0));
        for (window, fits) in [(1500, true), (32_000, false)] {
            let scope = Scope { window: Some(window), ..s.tool.scope.clone() };
            assert_eq!(run_one(&mut Limit(sent.clone()), &scope, "p", 1).outcome, "answered");
            let limit = sent.load(Ordering::SeqCst);
            // A small window leaves less than its size; a large one lets the reply use far more than 500.
            if fits {
                assert!(limit > 0 && limit < window, "{limit}");
            } else {
                assert!(limit > 28_000 && limit < window, "{limit}");
            }
        }
    }

    #[test]
    fn the_run_total_is_the_sum_of_the_subagent_costs() {
        let mut s = setup("cost", 3, Arc::new(|msgs, _| match msgs[1].content.as_str() {
            "two-calls" if msgs.len() == 2 => Ok(call("read", json!({"path": "a.txt"}))),
            "broken" => Err(ModelError::other("no")),
            _ => Ok(say("x")),
        }));
        s.tool.run(&jobs(&["two-calls", "one-call", "broken"])).unwrap();
        let (each, all) = totals(&s.tool.reports.borrow(), "some-model");
        let usd: Vec<f64> = each.iter().map(|e| e.1.usd).collect();
        assert_eq!(usd, [0.5, 0.25, 0.0]);
        assert_eq!(all.usd, usd.iter().sum::<f64>());
        assert_eq!((all.priced, all.unreported), (3, 1));
        assert_eq!((each[2].1.unreported, each[2].1.dollars()), (1, None));
    }

    #[test]
    fn audit_lines_name_each_subagent_and_carry_no_text() {
        let mut s = setup("audit", 2, Arc::new(|msgs, _| {
            if msgs[1].content == "SECRETPROMPT-b" {
                return Err(ModelError::other("SECRETERROR"));
            }
            Ok(if msgs.len() == 2 { call("read", json!({"path": "a.txt"})) } else { say("SECRETANSWER") })
        }));
        s.tool.run(&jobs(&["SECRETPROMPT-a", "SECRETPROMPT-b"])).unwrap();
        let log = s.audit();
        assert!(!log.contains("SECRET") && !log.contains("alpha"), "{log}");
        let lines: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        let pick = |action: &str| -> Vec<(String, String, String)> {
            let text = |v: &Value, k: &str| v[k].as_str().unwrap().to_string();
            lines.iter().filter(|v| v["action"] == action).map(|v| (text(v, "target"), text(v, "decision"), text(v, "reason"))).collect()
        };
        let line = |a: &str, b: &str, c: &str| (a.to_string(), b.to_string(), c.to_string());
        assert_eq!(pick("subagent_start"), [line("r-s1", "allow", "0 steps"), line("r-s2", "allow", "0 steps")]);
        assert_eq!(pick("subagent_finish"), [line("r-s1", "answered", "1 steps"), line("r-s2", "model_error", "0 steps")]);
    }
}
