//! `ask`: one question to the user.

use std::sync::atomic::{AtomicBool, Ordering};

use bribey_core::Tool;
use serde_json::{json, Value};

use super::{arg, object, Def};
use crate::tools::{head_cut, visible_text, ChatTools};

const MAX_QUESTION_CHARS: usize = 300;
const MAX_CHOICES: usize = 4;
const MAX_CHOICE_CHARS: usize = 80;
const NO_USER: &str = "no user is available in this run; choose the most reasonable option and state the assumption in finish";

pub(crate) const DEF: Def = Def {
    name: "ask",
    description: || "Ask the user one question and wait for the answer. Only for a choice you cannot look up or sensibly decide yourself; never for permission, which the app asks for.",
    schema: || {
        object(
            json!({
                "question": {"type": "string", "description": "At most 300 characters"},
                "choices": {"type": "array", "items": {"type": "string"}, "description": "Up to 4 short answers to pick from"},
            }),
            &["question"],
        )
    },
    read_only: false,
    // The chat calls `ChatTools::ask` with its prompt; through here there is none, which is a cancel.
    run: |call, args| {
        call.chat.logged = true;
        call.chat.ask(args, &mut |_| None, call.cancel)
    },
};

/// Shows a question to the user and waits; None when there is no answer.
pub type Ask = Box<dyn FnMut(&str) -> Option<String>>;

impl ChatTools {
    /// The `ask` call. `ask` shows the text and waits; None means the user cancelled. Changes nothing; the audit
    /// line has no question text.
    pub fn ask(&mut self, args: &Value, ask: &mut dyn FnMut(&str) -> Option<String>, cancel: &AtomicBool) -> Result<String, String> {
        if cancel.load(Ordering::SeqCst) {
            return Err("cancelled by user".into());
        }
        let (question, choices) = match question(args) {
            Ok(parsed) => parsed,
            Err(why) => {
                self.policy.record("ask", "", "invalid", "bad arguments")?;
                return Err(why);
            }
        };
        self.policy.record("ask", "", "allow", "changes no files")?;
        let answer = ask(&shown(question, &choices)).filter(|_| !cancel.load(Ordering::SeqCst)).ok_or("cancelled by user")?;
        Ok(head_cut(picked(&answer, &choices).to_string(), self.max_result))
    }
}

/// The question as shown, one line a choice, so a choice cannot pose as another.
fn shown(question: &str, choices: &[&str]) -> String {
    let mut shown = question.to_string();
    for (i, choice) in choices.iter().enumerate() {
        shown.push_str(&format!("\n  {}. {}", i + 1, choice.replace('\n', " ")));
    }
    visible_text(&shown)
}

/// A listed number stands for its choice.
fn picked<'a>(answer: &'a str, choices: &[&'a str]) -> &'a str {
    let answer = answer.trim();
    let listed = answer.parse::<usize>().ok().and_then(|n| choices.get(n.checked_sub(1)?));
    listed.copied().unwrap_or(if answer.is_empty() { "(no answer)" } else { answer })
}

/// The checked arguments: the question and its choices.
fn question(args: &Value) -> Result<(&str, Vec<&str>), String> {
    let question = arg(args, "question")?;
    if question.trim().is_empty() {
        return Err("the question is empty".into());
    }
    if question.chars().count() > MAX_QUESTION_CHARS {
        return Err(format!("the question is too long: the limit is {MAX_QUESTION_CHARS} characters"));
    }
    let choices = match args.get("choices") {
        None | Some(Value::Null) => vec![],
        Some(v) => v
            .as_array()
            .and_then(|list| list.iter().map(Value::as_str).collect::<Option<Vec<_>>>())
            .ok_or("choices must be an array of strings")?,
    };
    if choices.len() > MAX_CHOICES {
        return Err(format!("too many choices: the limit is {MAX_CHOICES}"));
    }
    if choices.iter().any(|c| c.chars().count() > MAX_CHOICE_CHARS) {
        return Err(format!("a choice is too long: the limit is {MAX_CHOICE_CHARS} characters"));
    }
    Ok((question, choices))
}

/// The same tool in a coding run: offered only when the caller has a way to reach the user.
pub struct AskTool(pub Option<Ask>);
impl Tool for AskTool {
    fn name(&self) -> &str {
        DEF.name
    }
    fn offered(&self) -> bool {
        self.0.is_some()
    }
    fn run(&mut self, args: &Value) -> Result<String, String> {
        let (question, choices) = question(args)?;
        let answer = self.0.as_mut().and_then(|ask| ask(&shown(question, &choices)));
        Ok(answer.map_or_else(|| NO_USER.into(), |a| picked(&a, &choices).to_string()))
    }
}
