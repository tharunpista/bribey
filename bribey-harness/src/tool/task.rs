//! `task`: a read-only helper with a history of its own.

use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use super::{object, Def};
use crate::permission::{Action, Confirm, Risk};
use crate::subagents::{DEFAULT_STEPS, MAX_STEPS};
use crate::tools::ChatTools;

pub(super) const DEF: Def = Def {
    name: "task",
    description: || "Give a read-only helper one research job that spans many project files; only its answer comes back, so what it reads does not fill this chat. It sees nothing but prompt: say where to look, the question and what to return. Read one or two files yourself.",
    schema: || {
        object(
            json!({
                "prompt": {"type": "string", "description": "The whole job"},
                "max_steps": {"type": "integer", "description": "Tool calls, 1 to 12 (default 8)"},
            }),
            &["prompt"],
        )
    },
    read_only: false,
    // The chat runs the model loop itself, with what `ChatTools::task` returns.
    run: |_, _| Err("task needs a model; it runs only from the chat".into()),
};

impl ChatTools {
    /// The `task` call, checked like a read: the prompt, the step cap and the tools the helper runs with.
    /// The model loop is the caller's. The prompt is never logged.
    pub fn task(&mut self, args: &Value, approve: &mut dyn FnMut(&str) -> bool, cancel: &AtomicBool) -> Result<(String, u32, ChatTools), String> {
        self.gate("task")?;
        let prompt = args.get("prompt").and_then(Value::as_str).filter(|p| !p.trim().is_empty());
        let Some(prompt) = prompt else {
            self.policy.record("task", "", "invalid", "bad arguments")?;
            return Err("missing string argument 'prompt'".into());
        };
        let steps = args.get("max_steps").and_then(Value::as_u64).unwrap_or(DEFAULT_STEPS).clamp(1, MAX_STEPS) as u32;
        let ask = Confirm { question: "start a read-only helper?", approve, cancel };
        self.policy.permit(Action::Read, ".", "task", Risk::Routine, Some(ask))?;
        Ok((prompt.to_string(), steps, self.read_only_copy()))
    }
}
