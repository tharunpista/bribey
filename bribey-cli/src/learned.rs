//! Lessons: the user's own corrections, and (with their yes) commands that worked after others failed. Plain
//! files the user edits or deletes: `<home>/learned/global.md` and `<home>/learned/<project>.md`, one dated line
//! each. Only lines that share words with a request are sent with it (global ones always). No model call.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use bribey_core::events;
use bribey_core::model::{Message, Role};
use bribey_harness::permission::{self, Action, Confirm, Mode, Policy, Risk};
use bribey_harness::retrieve::{Doc, keywords, words};
use serde_json::{Value, json};

use crate::context::head;
use crate::memory;
use crate::tui::sessions;

const ENTRIES: usize = 40;
const TEXT_BYTES: usize = 300;
const SHOWN: usize = 5;
/// Words most corrections and saved commands have: they do not tell one from another. As `words` gives them ("alway").
const COMMON: [&str; 17] = ["worked", "after", "failed", "don", "never", "alway", "use", "instead", "actually", "wrong", "stop", "remember", "all", "any",
    "said", "no", "from"];

fn telling(text: &str) -> BTreeSet<String> {
    words(text).into_iter().filter(|w| !COMMON.contains(&w.as_str())).collect()
}
fn file(home: &Path, root: Option<&Path>) -> PathBuf {
    let name = root.map(|r| events::project_dir(home, r)).and_then(|d| d.file_name().map(|n| n.to_string_lossy().into_owned()));
    home.join("learned").join(format!("{}.md", name.as_deref().unwrap_or("global")))
}

/// `YYYY-MM-DD` of a Unix time (UTC).
fn date(secs: u64) -> String {
    let z = secs as i64 / 86_400 + 719_468;
    let (era, doe) = (z / 146_097, z % 146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    format!("{:04}-{month:02}-{:02}", yoe + era * 400 + i64::from(month <= 2), doy - (153 * mp + 2) / 5 + 1)
}

/// The lesson's own words: what follows the `(source)` tag of an entry line.
fn body(line: &str) -> &str {
    line.split_once(") ").map_or(line, |(_, t)| t)
}

/// Adds one dated entry. An older one saying mostly the same (or the opposite) is replaced, not kept beside it.
/// Returns what to tell the user.
fn add(home: &Path, root: Option<&Path>, source: &str, local: bool, text: &str) -> Result<String, String> {
    let text = head(text.trim(), TEXT_BYTES).replace(char::is_control, " ");
    if memory::secret(&text).is_some() {
        return Err("not remembered: it looks like a secret".into());
    }
    let path = file(home, root);
    let old = match std::fs::read_to_string(&path) {
        Ok(old) => old,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(format!("{}: {e}", path.display())),
    };
    // The context a correction was said in does not make two lessons the same.
    let said = |t: &str| telling(t.split(" [said after").next().unwrap_or(t));
    let new = said(&text);
    let same = |line: &str| {
        let other = said(body(line));
        let (shared, all) = (new.intersection(&other).count(), new.union(&other).count());
        line.starts_with("- ") && (body(line) == text || (shared >= 2 && shared * 3 >= all * 2))
    };
    let replaced: Vec<&str> = old.lines().filter(|l| same(l)).collect();
    let mut lines: Vec<&str> = old.lines().filter(|l| !same(l)).collect();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let entry = format!("- {} ({source}{}) {text}", date(now), if local { ", local" } else { "" });
    lines.push(&entry);
    // The oldest entries go first; the user's own headings stay.
    let mut extra = lines.iter().filter(|l| l.starts_with("- ")).count().saturating_sub(ENTRIES);
    lines.retain(|l| {
        let drop = extra > 0 && l.starts_with("- ");
        extra -= usize::from(drop);
        !drop
    });
    permission::memory_audit(home, "learned.save", "", source)?;
    sessions::write(&path, &(lines.join("\n") + "\n"))?;
    let gone: Vec<&str> = replaced.iter().map(|l| body(l)).collect();
    let gone = if gone.is_empty() { String::new() } else { format!(" (replaces: {})", gone.join("; ")) };
    Ok(format!("remembered{gone} in {}", path.display()))
}

/// Saves the user's message when it corrects the agent or states a standing wish. Only their own words.
// shortcut: matched on how the sentence starts; a correction worded another way is missed.
pub(crate) fn correction(home: &Path, root: &Path, history: &[Message], message: &str, local: bool) -> Option<String> {
    let text = message.trim();
    let lower = text.to_lowercase();
    if text.len() > TEXT_BYTES || text.contains('\n') || text.ends_with('?') {
        return None;
    }
    let previous = history.iter().rev().find(|m| m.role == Role::User);
    // These only mean something as a reply to an answer.
    let reply = ["no,", "no.", "wrong", "that's wrong", "that is wrong", "not that", "actually,", "instead"].iter().any(|m| lower.starts_with(m))
        || lower.contains(" instead");
    // "stop the server" and "don't run it yet" are orders for now, not standing rules.
    let standing = ["never ", "always ", "remember ", "remember:", "i prefer ", "from now on"].iter().any(|m| lower.starts_with(m))
        || lower.strip_prefix("stop ").is_some_and(|r| r.split_whitespace().next().is_some_and(|w| w.ends_with("ing")))
        || (lower.starts_with("don't ") || lower.starts_with("do not ")) && [" again", " anymore", " ever", "from now on"].iter().any(|m| lower.contains(m));
    if !(standing || reply && previous.is_some()) {
        return None;
    }
    let everywhere = ["everywhere", "all projects", "every project", "globally"].iter().any(|m| lower.contains(m));
    let text = match previous.filter(|_| reply) {
        Some(p) => format!("{text} [said after: {}]", head(events::first_line(&p.content), 100)),
        None => text.to_string(),
    };
    Some(add(home, Some(root).filter(|_| !everywhere), "user", local, &text).unwrap_or_else(|e| e))
}

/// Two commands about the same thing share a word; `ls x` then `git status` do not.
fn related(a: &str, b: &str) -> bool {
    let parts = |c: &str| c.split_whitespace().filter(|w| w.len() >= 2 && !w.starts_with('-')).map(String::from).collect::<BTreeSet<_>>();
    !parts(a).is_disjoint(&parts(b))
}

/// Follows the commands of one turn for a success after a failure.
#[derive(Default)]
pub(crate) struct Tracker {
    failed: Option<String>,
    pub found: Option<String>,
}

impl Tracker {
    /// A command's failure is its exit line; a refused or impossible call teaches nothing.
    pub(crate) fn saw(&mut self, name: &str, args: &Value, result: &Result<String, String>) {
        let (true, Ok(out)) = (name == "shell", result) else { return };
        let argv = args["argv"].as_array().map(|a| a.iter().filter_map(Value::as_str).collect::<Vec<_>>().join(" "));
        let Some(command) = args["command"].as_str().map(String::from).or(argv).filter(|c| !c.contains('\n')) else { return };
        if !out.starts_with("exit ") {
        } else if !out.starts_with("exit 0") {
            self.failed = Some(command);
        } else if let Some(bad) = self.failed.take().filter(|bad| *bad != command && related(bad, &command)) {
            self.found = Some(format!("`{command}` worked after `{bad}` failed"));
        }
    }
}

/// The procedure found in a turn, saved only on the user's yes to its exact text.
pub(crate) fn procedure(home: &Path, root: &Path, question: &str, found: &str, local: bool, approve: &mut dyn FnMut(&str) -> bool) -> Option<String> {
    let text = format!("for \"{}\": {found}", head(events::first_line(question), 100));
    // The same gate as a memory change: the text is cleaned for display and the answer is logged.
    let policy = Policy { mode: Mode::Ask, rules: Default::default(), log: Some(home.join("audit.log")) };
    let question = format!("Remember this for later? {text}");
    let ask = Confirm { question: &question, approve, cancel: &Default::default() };
    policy.permit(Action::Consent, "memory", "", Risk::Always, Some(ask)).ok()?;
    Some(add(home, Some(root), "procedure", local, &text).unwrap_or_else(|e| e))
}

/// The lessons this route may see, newest first, each with whether it is a global one.
fn lessons(home: &Path, root: &Path, cloud: bool) -> Vec<(bool, String)> {
    let mut found = Vec::new();
    for (global, path) in [(true, file(home, None)), (false, file(home, Some(root)))] {
        for line in std::fs::read_to_string(path).unwrap_or_default().lines().filter(|l| l.starts_with("- ")) {
            let local = line.split_once(") ").is_some_and(|(tag, _)| tag.ends_with(", local"));
            if !(cloud && local) && memory::secret(line).is_none() {
                found.push((global, head(line, TEXT_BYTES + 40).to_string()));
            }
        }
    }
    found.reverse();
    found
}

/// The lessons as documents for `find` by meaning.
pub(crate) fn docs(home: &Path, root: &Path, cloud: bool) -> Vec<Doc> {
    lessons(home, root, cloud).into_iter().map(|(_, text)| Doc { name: "lesson from the user".into(), text }).collect()
}

/// The lessons that bear on `question`: by shared words, then the global ones.
// shortcut: words only, since this runs before every message; `find` with meaning also matches them by sense.
pub(crate) fn relevant(home: &Path, root: &Path, question: &str, cloud: bool) -> String {
    let all = lessons(home, root, cloud);
    let asked = telling(question).into_iter().collect::<Vec<_>>().join(" ");
    let mut shown = keywords(&asked, &all.iter().map(|l| body(&l.1).to_string()).collect::<Vec<_>>());
    shown.extend((0..all.len()).filter(|i| all[*i].0 && !shown.contains(i)).collect::<Vec<_>>());
    if shown.is_empty() {
        return String::new();
    }
    let lines: Vec<&str> = shown.into_iter().take(SHOWN).map(|i| all[i].1.as_str()).collect();
    format!("[What the user taught you before; follow it unless this message says otherwise]\n{}\n\n", lines.join("\n"))
}

/// An event log as a saved conversation: the requests and the first line of each answer, which is all it holds.
pub(crate) fn from_log(path: &Path, cloud: bool) -> Value {
    let mut messages: Vec<Value> = Vec::new();
    let unanswered = || json!({"role": "assistant", "content": "[no answer was recorded]"});
    let waiting = |m: &[Value]| m.last().is_some_and(|m| m["role"] == "user");
    for e in events::read(path).into_iter().filter(|e| !(cloud && e["local"] == true)) {
        let text = e["text"].as_str().unwrap_or("");
        match e["event"].as_str() {
            Some("request") => {
                if waiting(&messages) {
                    messages.push(unanswered());
                }
                messages.push(json!({"role": "user", "content": text}));
            }
            Some("answer") if waiting(&messages) => messages.push(json!({"role": "assistant", "content": text})),
            _ => {}
        }
    }
    if waiting(&messages) {
        messages.push(unanswered());
    }
    let title = messages.first().and_then(|m| m["content"].as_str()).unwrap_or("").to_string();
    json!({"title": title, "messages": messages})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bribey-learned-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("p")).unwrap();
        dir
    }

    #[test]
    fn a_correction_is_recorded_reused_replaced_and_deletable() {
        let d = temp("fix");
        let (home, root) = (d.join("home"), d.join("p"));
        assert!(correction(&home, &root, &[], "list the files", false).is_none());
        assert!(correction(&home, &root, &[], "no, that one", false).is_none(), "nothing to correct yet");
        let said = correction(&home, &root, &[], "always install packages with pnpm", false).unwrap();
        assert!(said.starts_with("remembered in "), "{said}");
        let found = relevant(&home, &root, "install the chart packages", true);
        assert!(found.contains("with pnpm"), "{found}");
        assert_eq!(relevant(&home, &root, "rename this variable, always use snake case", true), "", "irrelevant");
        assert!(docs(&home, &root, true)[0].text.contains("with pnpm"));
        let said = correction(&home, &root, &[], "never install packages with pnpm", false).unwrap();
        assert!(said.contains("replaces: always install"), "{said}");
        let text = std::fs::read_to_string(file(&home, Some(&root))).unwrap();
        assert!(text.contains("never install") && !text.contains("always"), "{text}");
        std::fs::write(file(&home, Some(&root)), "").unwrap();
        correction(&home, &root, &[], "always use tabs in rust files", false).unwrap();
        assert!(!correction(&home, &root, &[], "never edit rust files", false).unwrap().contains("replaces"));
        assert!(correction(&home, &root, &[], "stop the server", false).is_none() && correction(&home, &root, &[], "don't run it yet", false).is_none());
        std::fs::write(file(&home, Some(&root)), "").unwrap();
        assert_eq!(relevant(&home, &root, "install packages", false), "", "deleted stays deleted");
        correction(&home, &root, &[], "always answer in French in all projects", true).unwrap();
        assert!(relevant(&home, &d, "anything", false).contains("French") && relevant(&home, &d, "anything", true).is_empty());
        assert!(docs(&home, &d, false).len() == 1 && docs(&home, &d, true).is_empty());
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn a_success_after_a_failure_is_saved_only_on_yes() {
        let d = temp("proc");
        let (home, root) = (d.join("home"), d.join("p"));
        let mut t = Tracker::default();
        t.saw("shell", &json!({"command": "pytest"}), &Ok("exit 127\nnot found".into()));
        t.saw("shell", &json!({"command": "ls"}), &Err("the user did not approve".into()));
        t.saw("shell", &json!({"argv": ["python3", "-m", "pytest"]}), &Ok("exit 0\nok".into()));
        let found = t.found.unwrap();
        assert_eq!(found, "`python3 -m pytest` worked after `pytest` failed");
        assert!(procedure(&home, &root, "run the tests", &found, false, &mut |_| false).is_none() && !home.join("learned").exists());
        procedure(&home, &root, "run the tests", &found, false, &mut |_| true).unwrap();
        assert!(relevant(&home, &root, "run the tests again", true).contains("python3 -m pytest"));
        std::fs::remove_dir_all(d).unwrap();
    }

    #[test]
    fn dates_and_event_logs_read_back() {
        assert_eq!((date(0).as_str(), date(1_798_880_801).as_str()), ("1970-01-01", "2027-01-02"));
        let d = temp("log");
        let path = d.join("1.jsonl");
        std::fs::write(&path, "{\"event\":\"request\",\"text\":\"fix it\"}\n{\"event\":\"answer\",\"text\":\"done\"}\n{\"event\":\"request\",\"text\":\"private\",\"local\":true}\n").unwrap();
        let v = from_log(&path, true);
        assert_eq!((v["messages"].as_array().unwrap().len(), v["title"].as_str()), (2, Some("fix it")));
        assert_eq!(from_log(&path, false)["messages"].as_array().unwrap().len(), 4);
        std::fs::remove_dir_all(d).unwrap();
    }
}
