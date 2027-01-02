//! What each chat call sends: one system message (instructions, user and project files, memory index, first
//! request, summary), the newest whole exchanges, then the question. Past a fraction of the route's room, old tool
//! output is stubbed and then older turns are summarized. The caller's history is never edited.

use bribey_core::{events, Message, Model, ModelError, Reply, Role};
use bribey_harness::run::{project_notes, NOTES_CAP};
use bribey_providers::{Access, Profile, Wire};
use serde_json::{json, Value};
use std::path::Path;

use crate::memory;
use crate::work::Work;

/// Room for a whole file in one `write` call.
pub(crate) const REPLY_TOKENS: u32 = 8_192;
const SUMMARY_TOKENS: usize = 800;
const GOAL_TOKENS: usize = 200;
/// Messages that stay verbatim through a compaction.
pub(crate) const KEEP: usize = 6;
const COMPACT_AT: f64 = 0.8;

const INSTRUCTIONS: &str = "You are Bribey, a helpful assistant in a terminal. The first request and summary below, if any, \
describe earlier parts of this conversation that are no longer shown.";
pub(crate) const RULES: &str = "Files are only changed through tools in a run (`bribey run`); this chat cannot edit files or run commands.";
const SUMMARIZE: &str = "Summarize this conversation as notes for yourself, under these headings: Goal, Decisions, \
Files touched, Open tasks, Errors. Write \"none\" under an empty one. Keep exact file names and the user's \
constraints. Under 300 words. Reply with the notes only.";

fn commands() -> String {
    crate::tui::COMMANDS.iter()
        .map(|(name, help)| format!("\n{name} - {help}")).collect()
}

/// Bytes of the summary of earlier sessions.
pub(crate) const PAST_CAP: usize = 1500;

/// The start of every chat system message, read from disk each time: instructions, commands, the file rule, the
/// user's and the project's instruction files, and the memory index.
pub(crate) fn intro(p: &Profile, dir: &Path, user_home: Option<&Path>, bribey_home: Option<&Path>) -> String {
    // A quarter of the route's room (bytes / 3 = tokens), so a small local model can still take a question.
    let shared = budget(p) * 3 / 4;
    let memory = memory::block(bribey_home, !memory::on_this_machine(p), NOTES_CAP.min(shared / 3));
    let cap = NOTES_CAP.min(shared.saturating_sub(memory.len()));
    let user = bribey_home.map_or_else(String::new, |h| project_notes(h, None, cap));
    let project = project_notes(dir, user_home, cap.saturating_sub(user.len()));
    let cloud = !memory::on_this_machine(p);
    let past = bribey_home.map_or_else(String::new, |h| events::summary(&events::project_dir(h, dir), cloud, PAST_CAP.min(shared / 8)));
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let today = format!(
        "Today is {}. What you learned in training is older than that. For anything that changes (versions, prices, news, \
         who holds a role, what exists now) look it up with the web tool before answering, put the current year in the \
         search, and say the date of the source. If you cannot look it up, say your answer may be out of date.",
        bribey_harness::retrieve::date(now)
    );
    format!("{INSTRUCTIONS}\n\nSlash commands:{}\n{today}\n{RULES}\n{user}{project}{memory}{past}", commands())
}

/// Stands in for `history[..covered]`. Saved with the session.
#[derive(Default, Clone, Debug, PartialEq)]
pub(crate) struct Summary {
    pub text: String,
    pub covered: usize,
    /// The `todo` tool's list as rendered; empty when there is none. It lasts as long as the conversation.
    pub todo: String,
    /// Tool results and files of this conversation, so they are not read again.
    pub work: Work,
}

impl Summary {
    pub(crate) fn to_json(&self) -> Value {
        json!({"text": self.text, "covered": self.covered, "todo": self.todo, "work": self.work.to_json()})
    }

    /// Anything missing or not matching the history length is dropped; it is rebuilt when needed.
    pub(crate) fn from_json(v: &Value, history_len: usize) -> Self {
        let todo = v["todo"].as_str().unwrap_or("").to_string();
        let work = Work::from_json(&v["work"]);
        match (v["text"].as_str(), v["covered"].as_u64()) {
            (Some(t), Some(n)) if n as usize <= history_len => Self { text: t.into(), covered: n as usize, todo, work },
            _ => Self { todo, work, ..Self::default() },
        }
    }
}

pub(crate) struct Asked {
    pub reply: Result<Reply, String>,
    /// Transcript lines about compaction, to show even when the call failed.
    pub notes: Vec<String>,
    /// Summary calls, so their tokens are counted too.
    pub spent: Vec<Reply>,
}

pub(crate) fn reply_tokens(p: &Profile) -> u32 {
    // A local model's window also holds the prompt: a reply takes at most a quarter of it.
    let most = match p.wire {
        Wire::Gguf => (p.n_ctx.max(0) as u32 / 4).clamp(1_200, REPLY_TOKENS),
        _ => REPLY_TOKENS,
    };
    p.max_output_tokens.map_or(most, |cap| cap.min(most))
}

/// Estimated prompt tokens the route may receive.
pub(crate) fn budget(p: &Profile) -> usize {
    match p.wire {
        Wire::Gguf => (p.n_ctx.max(0) as usize).saturating_sub(reply_tokens(p) as usize + 200),
        // The whole prompt is one argv string, which Linux caps at 128 KiB.
        Wire::GenericCli => 30_000,
        // shortcut: a local server's context length is unknown; a too-long error halves the history once.
        _ if p.access == Access::Local => 24_000,
        _ => 100_000,
    }
}

pub(crate) use bribey_core::kernel::estimate;

pub(crate) fn total(msgs: &[Message]) -> usize {
    msgs.iter().map(|m| estimate(&m.content)).sum()
}

/// At most `bytes` of `s`, never splitting a character.
pub(crate) fn head(s: &str, bytes: usize) -> &str {
    let mut end = bytes.min(s.len());
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub(crate) fn is_context_error(e: &str) -> bool {
    let e = e.to_lowercase();
    ["longer than the model context", "context_length_exceeded", "maximum context length", "prompt is too long", "input is too long", "exceeds the context window", "reduce the length of the messages", "available context size", "exceed_context_size"]
        .iter()
        .any(|p| e.contains(p))
}

pub(crate) use bribey_harness::subagents::without_thinking;

fn fraction(setting: Option<&str>) -> f64 {
    setting.and_then(|s| s.trim().parse().ok()).filter(|f| (0.1..=COMPACT_AT).contains(f)).unwrap_or(COMPACT_AT)
}

/// The tokens past which a request is compacted: `BRIBEY_COMPACT_AT` (0.1 to 0.8, default 0.8) of the budget.
/// Never higher: the rest is the room tool results need.
pub(crate) fn trigger(budget: usize) -> usize {
    (budget as f64 * fraction(std::env::var("BRIBEY_COMPACT_AT").ok().as_deref())) as usize
}

/// Stage 1, no model call: replaces those tool outputs (at `outputs` in `msgs`) that are older than the last
/// `KEEP` messages with a stub. Returns how many.
/// A tool output the model still needs to repair from: a failed check, an error or a denied action. Kept whole,
/// because a stub would hide the exact failure and the model would repeat the same attempt.
/// shortcut: matched on words in the text, not on the tool that produced it; upgrade when tools return a status field.
pub(crate) fn needed_for_repair(content: &str) -> bool {
    const MARKS: [&str; 7] = ["FAILED", "panicked", "error:", "not approved", "did not approve", "denied", "refused"];
    MARKS.iter().any(|m| content.contains(m))
}

pub(crate) fn stub_outputs(msgs: &mut [Message], outputs: &[usize]) -> usize {
    let old = msgs.len().saturating_sub(KEEP);
    let mut stubbed = 0;
    for &i in outputs.iter().filter(|i| **i < old) {
        if needed_for_repair(&msgs[i].content) {
            continue;
        }
        if !msgs[i].content.starts_with("[tool output removed, ") {
            msgs[i].content = format!("[tool output removed, {} bytes]", msgs[i].content.len());
            stubbed += 1;
        }
    }
    stubbed
}

/// The fields of one compaction: counts only, never message text. `model` is set for summaries.
pub(crate) fn compaction(stage: &str, messages: (usize, usize), bytes: (usize, usize), model: Option<&str>) -> Value {
    let time = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let mut event = json!({"time": time, "event": "compaction", "stage": stage,
        "messages_before": messages.0, "messages_after": messages.1, "bytes_before": bytes.0, "bytes_after": bytes.1});
    if let Some(model) = model {
        event["model"] = model.into();
    }
    event
}

/// The durable record of one compaction, in the event log.
pub(crate) fn log_compaction(event: &Value) -> Result<(), String> {
    events::emit("compaction", event.clone()).map_err(|e| format!("cannot write the event log: {e}"))
}

/// Logs the event and returns the transcript line, which says so if the log failed.
pub(crate) fn record(line: String, event: &Value) -> String {
    match log_compaction(event) {
        Err(e) => format!("{line}; {e}"),
        Ok(()) => line,
    }
}

/// The first exchange boundary at or after `from` whose tail fits in `room`; the history length when none does.
fn cut_for(history: &[Message], from: usize, room: usize) -> usize {
    (from..history.len()).find(|&i| (i == 0 || history[i].role == Role::User) && total(&history[i..]) <= room).unwrap_or(history.len())
}

fn system(intro: &str, history: &[Message], summary: &Summary, goal_cap: usize, sum_cap: usize) -> String {
    let mut out = intro.to_string();
    if summary.covered > 0 {
        // Kept word for word, so it does not depend on the summary.
        if let Some(first) = history.iter().find(|m| m.role == Role::User) {
            out.push_str(&format!("\n\nFirst request:\n{}", head(&first.content, goal_cap * 3)));
        }
        if !summary.text.is_empty() {
            out.push_str(&format!("\n\nSummary of earlier messages:\n{}", head(&summary.text, sum_cap * 3)));
        }
    }
    out
}

/// Makes the answering call on the compacted messages; summary calls it adds to `spent` are counted.
pub(crate) type Call<'a> = dyn FnMut(&mut dyn Model, Vec<Message>, &mut Vec<Reply>) -> Result<Reply, ModelError> + 'a;

/// Builds the system message from disk; called again after a compaction.
pub(crate) type Intro<'a> = &'a dyn Fn() -> String;

/// Asks `model` the question with as much of the history as the route can take.
pub(crate) fn ask(model: &mut dyn Model, profile: &Profile, intro: Intro, history: &[Message], summary: &mut Summary, question: &str) -> Asked {
    ask_with(model, profile, intro, history, summary, question, 0, &mut |model, msgs, _| events::model_call(model, &msgs, &[], reply_tokens(profile)))
}

/// As `ask`, with `reserve` tokens of the budget left free for what `call` adds.
#[allow(clippy::too_many_arguments)]
pub(crate) fn ask_with(
    model: &mut dyn Model,
    profile: &Profile,
    intro: Intro,
    history: &[Message],
    summary: &mut Summary,
    question: &str,
    reserve: usize,
    call: &mut Call,
) -> Asked {
    let mut notes = Vec::new();
    let mut spent = Vec::new();
    let before = summary.clone();
    let reply = send(model, profile, (intro, history), summary, question, &mut notes, &mut spent, (reserve, call));
    // A server that is down must not replace a written summary with a trimmed one for good.
    if reply.as_ref().is_err_and(|e| !is_context_error(e)) && notes.iter().any(|n| n.contains("(trimmed)")) {
        *summary = before;
    }
    Asked { reply, notes, spent }
}

#[allow(clippy::too_many_arguments)]
fn send(
    model: &mut dyn Model,
    profile: &Profile,
    (reload, history): (Intro, &[Message]),
    summary: &mut Summary,
    question: &str,
    notes: &mut Vec<String>,
    spent: &mut Vec<Reply>,
    (reserve, call): (usize, &mut Call),
) -> Result<Reply, String> {
    let budget = budget(profile).saturating_sub(reserve);
    let mut intro = reload();
    let fixed = estimate(&intro) + estimate(question);
    if fixed > budget {
        return Err(format!(
            "your message is about {} tokens and this route has room for about {}. It was not sent and not cut: shorten it or switch to a larger model",
            estimate(question),
            budget.saturating_sub(estimate(&intro)),
        ));
    }
    let (goal_cap, sum_cap) = (GOAL_TOKENS.min((budget - fixed) / 3), SUMMARY_TOKENS.min((budget - fixed) / 3));
    // What history may take before it is compacted.
    let room = trigger(self::budget(profile)).saturating_sub(reserve + fixed);
    let tail_room = room.saturating_sub(goal_cap + sum_cap);
    let mut halved = None;
    loop {
        summary.covered = summary.covered.min(history.len());
        let extras = system("", history, summary, goal_cap, sum_cap).len() / 3;
        if halved.is_some() || total(&history[summary.covered..]) + extras > room {
            let cut = match halved {
                Some(h) => cut_for(history, summary.covered, tail_room.min(h)),
                None => {
                    // The last `KEEP` messages stay; fewer only when they do not fit.
                    let from = history.len().saturating_sub(KEEP).max(summary.covered);
                    match cut_for(history, from, usize::MAX) {
                        keep if total(&history[keep..]) <= tail_room => keep,
                        _ => match cut_for(history, from, tail_room / 2) {
                            end if end == history.len() => cut_for(history, from, tail_room),
                            cut => cut,
                        },
                    }
                }
            };
            if cut > summary.covered {
                compact(model, profile, history, summary, (cut, sum_cap), (notes, spent))?;
                intro = reload();
            }
        }
        let sent = &history[summary.covered..];
        let mut msgs = vec![Message { role: Role::System, content: system(&intro, history, summary, goal_cap, sum_cap) }];
        msgs.extend_from_slice(sent);
        msgs.push(Message { role: Role::User, content: question.to_string() });
        match call(model, msgs, spent) {
            Ok(reply) => return Ok(reply),
            Err(e) if halved.is_none() && !sent.is_empty() && is_context_error(&e.message) => {
                notes.push("the model reported the context is too long; retrying with half the history".into());
                halved = Some(total(sent) / 2);
            }
            Err(e) => return Err(e.message),
        }
    }
}

/// Folds `history[..cut]` into the summary: written by the same model, or trimmed when that fails.
fn compact(
    model: &mut dyn Model,
    profile: &Profile,
    history: &[Message],
    summary: &mut Summary,
    (cut, sum_cap): (usize, usize),
    (notes, spent): (&mut Vec<String>, &mut Vec<Reply>),
) -> Result<(), String> {
    let budget = budget(profile);
    let new = &history[summary.covered..cut];
    let previous = if summary.covered > 0 { format!("Earlier notes: {}\n", head(&summary.text, sum_cap * 3)) } else { String::new() };
    // shortcut: an input too big for one call clips every message to an equal share; summarize in chunks if that loses too much.
    let avail = (budget.saturating_sub(estimate(SUMMARIZE) + 100) * 3).saturating_sub(previous.len());
    let fits = new.iter().map(|m| m.content.len() + 12).sum::<usize>() <= avail;
    let share = if fits { usize::MAX } else { avail / new.len() };
    let mut material = previous;
    for m in new {
        let (who, text) = if m.role == Role::User { ("user", m.content.as_str()) } else { ("assistant", without_thinking(&m.content)) };
        material.push_str(&format!("{who}: {}\n", head(text, share.saturating_sub(12))));
    }
    let request = [Message { role: Role::System, content: SUMMARIZE.into() }, Message { role: Role::User, content: material }];
    let written = match events::model_call(model, &request, &[], reply_tokens(profile)) {
        Ok(reply) => {
            let text = head(without_thinking(&reply.text), sum_cap * 3).to_string();
            spent.push(reply);
            text
        }
        Err(e) if e.message == "cancelled" => return Err(e.message),
        Err(_) => String::new(),
    };
    let how = if written.is_empty() { "trimmed" } else { "summary" };
    let count = cut - summary.covered;
    // Sizes of what is sent for the history: the summary text plus the messages after it.
    let size = |text: &str, from: usize| text.len() + history[from..].iter().map(|m| m.content.len()).sum::<usize>();
    let (stage, name) = if written.is_empty() { ("fallback", None) } else { ("summary", Some(profile.chosen_model().unwrap_or(&profile.model))) };
    let after = if written.is_empty() { &summary.text } else { &written };
    let event = compaction(
        stage,
        (history.len() - summary.covered, history.len() - cut),
        (size(&summary.text, summary.covered), size(after, cut)),
        name,
    );
    notes.push(record(format!("compacted {count} older messages ({how})"), &event));
    // Without a model the earlier summary stays; the first request and recent turns are sent as they are.
    if !written.is_empty() {
        summary.text = written;
    }
    summary.covered = cut;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use bribey_core::model::{ModelError, ToolSpec};
    use std::collections::VecDeque;

    fn ask(m: &mut dyn Model, p: &Profile, h: &[Message], s: &mut Summary, q: &str) -> Asked {
        super::ask(m, p, &|| INSTRUCTIONS.to_string(), h, s, q)
    }

    /// Records every request; answers from the script, then "ok".
    #[derive(Default)]
    struct Fake {
        script: VecDeque<Result<&'static str, &'static str>>,
        seen: Vec<Vec<Message>>,
    }

    impl Model for Fake {
        fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
            self.seen.push(messages.to_vec());
            match self.script.pop_front().unwrap_or(Ok("ok")) {
                Ok(t) => Ok(Reply { text: t.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None }),
                Err(e) => Err(ModelError::other(e)),
            }
        }
    }

    fn fake(script: &[Result<&'static str, &'static str>]) -> Fake {
        Fake { script: script.iter().cloned().collect(), seen: vec![] }
    }

    fn gguf(n_ctx: i32) -> Profile {
        let mut p = bribey_providers::default_profiles().into_iter().find(|p| p.wire == Wire::Gguf).unwrap();
        (p.n_ctx, p.max_output_tokens) = (n_ctx, None);
        p
    }

    fn msg(role: Role, content: impl Into<String>) -> Message {
        Message { role, content: content.into() }
    }

    #[test]
    fn a_failed_check_output_is_kept_whole_and_the_rest_is_stubbed() {
        // Six messages: two old tool outputs (index 1 plain, index 3 a failed check), then KEEP recent ones.
        let mut msgs = vec![msg(Role::User, "q"), msg(Role::User, "ok output"), msg(Role::Assistant, "a"),
            msg(Role::User, "FAILED: test_x panicked at src/lib.rs:4")];
        msgs.extend((0..KEEP).map(|i| msg(Role::User, format!("recent {i}"))));
        let stubbed = stub_outputs(&mut msgs, &[1, 3]);
        assert_eq!(stubbed, 1);
        assert!(msgs[1].content.starts_with("[tool output removed, "));
        assert_eq!(msgs[3].content, "FAILED: test_x panicked at src/lib.rs:4");
        assert!(needed_for_repair("error: cannot find value"));
        assert!(!needed_for_repair("wrote 12 lines to src/main.rs"));
    }

    fn long_history() -> Vec<Message> {
        let mut h = vec![
            msg(Role::User, "build a parser for src/lib.rs, see https://example.com/spec\n- Use no regex\nuser notes"),
            msg(Role::Assistant, "sure"),
        ];
        for i in 0..20 {
            h.push(msg(Role::User, format!("question {i} {}", "x".repeat(300))));
            h.push(msg(Role::Assistant, format!("answer {i} {}", "y".repeat(300))));
        }
        h
    }

    fn temp(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("bribey-context-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("project")).unwrap();
        std::fs::create_dir_all(dir.join("home")).unwrap();
        dir
    }

    #[test]
    fn instruction_files_load_user_first_and_are_capped() {
        let base = temp("files");
        let (dir, home) = (base.join("project"), base.join("home"));
        std::fs::write(home.join("BRIBEY.md"), "user-rule").unwrap();
        std::fs::write(dir.join("AGENTS.md"), "project-rule").unwrap();
        let big = gguf(100_000);
        let text = intro(&big, &dir, None, Some(&home));
        assert!(text.find("user-rule").unwrap() < text.find("project-rule").unwrap(), "{text}");
        for part in ["\n/model - pick", "\n/help - this list", RULES] {
            assert!(text.contains(part), "{part}");
        }
        std::fs::write(home.join("BRIBEY.md"), "u".repeat(20_000)).unwrap();
        std::fs::write(dir.join("AGENTS.md"), "~".repeat(20_000)).unwrap();
        let text = intro(&big, &dir, None, Some(&home));
        let files = text.split_once(RULES).unwrap().1;
        assert!(files.len() <= NOTES_CAP + 200 && files.contains("[truncated]") && files.matches('~').count() > 1000, "{}", files.len());
        // A small model still takes a question.
        let small = gguf(8192);
        let mut m = fake(&[]);
        let reload = || intro(&small, &dir, None, Some(&home));
        assert!(super::ask(&mut m, &small, &reload, &[], &mut Summary::default(), "hi").reply.is_ok());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn instruction_files_are_read_again_after_a_compaction() {
        struct Edits(std::path::PathBuf, Vec<String>);
        impl Model for Edits {
            fn complete(&mut self, messages: &[Message], _: &[ToolSpec], _: u32) -> Result<Reply, ModelError> {
                // The user edits the file while the summary is being written.
                if self.1.is_empty() {
                    std::fs::write(&self.0, "new-rule").unwrap();
                }
                self.1.push(messages[0].content.clone());
                fake(&[]).complete(messages, &[], 0)
            }
        }
        let base = temp("reload");
        let dir = base.join("project");
        std::fs::write(dir.join("BRIBEY.md"), "old-rule").unwrap();
        let p = gguf(3400);
        let mut m = Edits(dir.join("BRIBEY.md"), vec![]);
        let reload = || std::fs::read_to_string(dir.join("BRIBEY.md")).unwrap();
        assert!(super::ask(&mut m, &p, &reload, &long_history(), &mut Summary::default(), "next").reply.is_ok());
        assert_eq!(m.1.len(), 2);
        assert!(m.1[1].starts_with("new-rule") && !m.1[1].contains("old-rule"), "{}", m.1[1]);
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn budgets_per_route() {
        assert_eq!((reply_tokens(&gguf(8192)), budget(&gguf(8192))), (2048, 8192 - 2048 - 200));
        assert_eq!((reply_tokens(&gguf(4096)), reply_tokens(&gguf(131_072))), (1200, REPLY_TOKENS));
        let mut capped = gguf(8192);
        capped.max_output_tokens = Some(500);
        assert_eq!((reply_tokens(&capped), budget(&capped)), (500, 8192 - 500 - 200));
        assert_eq!(budget(&gguf(100)), 0);
        for p in bribey_providers::default_profiles().into_iter().filter(|p| p.wire != Wire::Gguf) {
            assert!(budget(&p) >= 24_000, "{}", p.name);
            assert!(p.wire != Wire::GenericCli || budget(&p) * 3 < 131_072, "{}", p.name);
        }
    }

    #[test]
    fn a_short_history_is_sent_whole() {
        let h = long_history();
        let (mut m, mut s) = (fake(&[]), Summary::default());
        let asked = ask(&mut m, &gguf(100_000), &h, &mut s, "next");
        assert!(asked.notes.is_empty() && m.seen.len() == 1 && m.seen[0].len() == h.len() + 2);
        assert_eq!(m.seen[0][0].content, INSTRUCTIONS);
    }

    #[test]
    fn a_summary_keeps_the_last_six_messages_and_the_first_request() {
        let h = long_history();
        let p = gguf(3400);
        let (mut m, mut s) = (fake(&[Ok("<think>hidden</think>the notes")]), Summary::default());
        let asked = ask(&mut m, &p, &h, &mut s, "next");
        assert_eq!(asked.reply.unwrap().text, "ok");
        assert_eq!(asked.notes, [format!("compacted {} older messages (summary)", h.len() - KEEP)]);
        assert_eq!((asked.spent.len(), s.covered, s.text.as_str()), (1, h.len() - KEEP, "the notes"));
        assert!(m.seen[0][0].content.contains("Files touched"));
        assert!(total(&m.seen[0]) <= budget(&p), "the summary request fits too");
        let sent = &m.seen[1];
        assert!(total(sent) <= budget(&p));
        assert_eq!(&sent[1..sent.len() - 1], &h[h.len() - KEEP..]);
        assert!(sent[0].content.contains("First request:\nbuild a parser") && sent[0].content.contains("the notes"));
        // The next turn fits without another summary call.
        let again = ask(&mut m, &p, &h, &mut s, "more");
        assert!(again.notes.is_empty() && m.seen.len() == 3);
    }

    #[test]
    fn the_trigger_fraction_and_the_stubs() {
        assert_eq!((fraction(None), fraction(Some("0.5")), fraction(Some("7")), fraction(Some("x"))), (0.8, 0.5, 0.8, 0.8));
        assert_eq!(fraction(Some("1.0")), 0.8);
        let mut msgs: Vec<Message> = (0..10).map(|i| msg(Role::User, format!("output {i}"))).collect();
        assert_eq!(stub_outputs(&mut msgs, &[1, 3, 5, 7]), 2, "indexes 5 and 7 are among the last six");
        assert_eq!((msgs[1].content.as_str(), msgs[5].content.as_str()), ("[tool output removed, 8 bytes]", "output 5"));
        assert_eq!(stub_outputs(&mut msgs, &[1, 3, 5, 7]), 0);
    }

    #[test]
    fn an_oversized_question_is_refused_before_any_call() {
        let mut m = fake(&[]);
        let asked = ask(&mut m, &gguf(2000), &long_history(), &mut Summary::default(), &"q".repeat(5000));
        assert!(asked.reply.unwrap_err().contains("not sent and not cut"));
        assert!(m.seen.is_empty());
    }

    #[test]
    fn without_a_model_the_first_request_and_recent_turns_are_kept() {
        for first in [Err("boom"), Ok("  ")] {
            let h = long_history();
            let (mut m, mut s) = (fake(&[first]), Summary::default());
            let asked = ask(&mut m, &gguf(3400), &h, &mut s, "next");
            assert!(asked.reply.is_ok());
            assert!(asked.notes[0].ends_with("(trimmed)"), "{:?}", asked.notes);
            assert_eq!((s.covered, s.text.as_str()), (h.len() - KEEP, ""));
            let sent = &m.seen[1];
            assert!(sent[0].content.contains("First request:\nbuild a parser") && !sent[0].content.contains("Summary of"));
            assert_eq!(&sent[1..sent.len() - 1], &h[s.covered..]);
        }
    }

    #[test]
    fn a_summary_input_that_fits_is_not_clipped() {
        let mut h = vec![msg(Role::User, format!("{} MARKER", "w".repeat(1500)))];
        h.push(msg(Role::Assistant, "a"));
        for _ in 0..40 {
            h.push(msg(Role::User, "short question"));
            h.push(msg(Role::Assistant, "short answer"));
        }
        let mut m = fake(&[Ok("notes")]);
        assert!(ask(&mut m, &gguf(2800), &h, &mut Summary::default(), "next").reply.is_ok());
        assert!(m.seen.len() == 2 && m.seen[0][1].content.contains("MARKER"));
    }

    #[test]
    fn an_outage_keeps_the_earlier_summary() {
        let before = Summary { text: "good notes".into(), covered: 2, ..Default::default() };
        let mut s = before.clone();
        let asked = ask(&mut fake(&[Err("boom"), Err("boom")]), &gguf(3400), &long_history(), &mut s, "next");
        assert!(asked.reply.is_err() && asked.notes[0].ends_with("(trimmed)"));
        assert_eq!(s, before);
    }

    #[cfg(unix)]
    fn compactions(dir: &Path) -> (std::path::PathBuf, Vec<Value>) {
        let file = std::fs::read_dir(dir).unwrap().next().unwrap().unwrap().path();
        let found = events::read(&file).into_iter().filter(|e| e["event"] == "compaction").collect();
        (file, found)
    }

    #[cfg(unix)]
    #[test]
    fn each_compaction_writes_one_private_event_without_message_text() {
        use std::os::unix::fs::PermissionsExt;
        for (reply, stage) in [(Ok("SECRET-notes"), "summary"), (Err("boom"), "fallback")] {
            let base = temp(&format!("event-{stage}"));
            let dir = base.join("events");
            let _log = events::start(&dir, "test", false, std::sync::Arc::new(|_: &str| None));
            let mut h = long_history();
            h[2].content.push_str("SECRET-history");
            let (mut m, mut s) = (fake(&[reply]), Summary::default());
            let p = gguf(3400);
            assert!(ask(&mut m, &p, &h, &mut s, "next").reply.is_ok());
            let (log, found) = compactions(&dir);
            assert_eq!(found.len(), 1, "{found:?}");
            let e = &found[0];
            let bytes = |from: usize| h[from..].iter().map(|m| m.content.len()).sum::<usize>();
            assert_eq!(
                (e["stage"].as_str(), e["messages_before"].as_u64(), e["messages_after"].as_u64()),
                (Some(stage), Some(h.len() as u64), Some(KEEP as u64))
            );
            assert_eq!(e["bytes_before"].as_u64(), Some(bytes(0) as u64));
            assert_eq!(e["bytes_after"].as_u64(), Some((bytes(h.len() - KEEP) + s.text.len()) as u64));
            assert_eq!(e["model"].as_str().is_some(), stage == "summary");
            assert!(e["time"].as_u64().unwrap() > 0 && !std::fs::read_to_string(&log).unwrap().contains("SECRET"));
            let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
            assert_eq!((mode(log.parent().unwrap()), mode(&log)), (0o700, 0o600));
            std::fs::remove_dir_all(base).unwrap();
        }
    }

    #[test]
    fn thinking_is_not_stored_as_the_summary() {
        assert_eq!(without_thinking("<think>hm</think>\n notes"), "notes");
        assert_eq!(without_thinking("hm</think> notes"), "notes");
        assert_eq!(without_thinking("<think>never ends"), "");
    }

    #[test]
    fn cancel_during_the_summary_stops_the_turn() {
        let (mut m, mut s) = (fake(&[Err("cancelled")]), Summary::default());
        let asked = ask(&mut m, &gguf(3400), &long_history(), &mut s, "next");
        assert_eq!((asked.reply.unwrap_err().as_str(), m.seen.len(), s), ("cancelled", 1, Summary::default()));
    }

    #[test]
    fn a_context_error_retries_once_with_less_history() {
        let h = long_history();
        let err = Err("the conversation is longer than the model context; start a new conversation with /clear");
        let mut m = fake(&[err, Ok("notes"), Ok("done")]);
        let asked = ask(&mut m, &gguf(100_000), &h, &mut Summary::default(), "next");
        assert_eq!(asked.reply.unwrap().text, "done");
        assert_eq!(m.seen.len(), 3, "call, summary, retry");
        assert!(total(&m.seen[2]) < total(&m.seen[0]) * 3 / 4);
        let mut m = fake(&[err, Ok("notes"), err]);
        assert!(ask(&mut m, &gguf(100_000), &h, &mut Summary::default(), "next").reply.is_err());
        assert_eq!(m.seen.len(), 3, "only one retry");
    }
}
