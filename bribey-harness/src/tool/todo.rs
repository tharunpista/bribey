//! `todo`: the model's task list. The whole list comes with each call, so there is no other state.

use bribey_core::Tool;
use serde_json::{json, Value};

use super::{arg, object, Call, Def};

const MAX_TODOS: usize = 30;
const MAX_TODO_CHARS: usize = 200;

pub(crate) const DEF: Def = Def {
    name: "todo",
    description: || "Your task list for work of three or more steps; the user sees it. items: [{text, status: pending|doing|done}]; each call replaces the whole list. Mark an item doing before you start it and done when it is finished.",
    schema: || {
        let item = json!({
            "text": {"type": "string", "description": "The step"},
            "status": {"type": "string", "enum": ["pending", "doing", "done"]},
        });
        object(json!({"items": {"type": "array", "description": "All steps, at most 30", "items": object(item, &["text", "status"])}}), &["items"])
    },
    read_only: true,
    run,
};

/// Changes no file, so no mode or rule asks; it still leaves its audit line, without the item text.
fn run(call: &mut Call, args: &Value) -> Result<String, String> {
    // A refused list is left to `ChatTools::run`, which logs it as invalid.
    let out = todo(args)?;
    call.chat.logged = true;
    call.chat.policy.record("todo", "", "allow", "changes no files")?;
    Ok(out)
}

/// The list as short lines, ending with "N of M done".
pub fn todo(args: &Value) -> Result<String, String> {
    let items = args.get("items").and_then(Value::as_array).ok_or("missing array argument 'items'")?;
    if items.len() > MAX_TODOS {
        return Err(format!("too many items: the limit is {MAX_TODOS}"));
    }
    let (mut out, mut done) = (String::new(), 0);
    for item in items {
        let text = arg(item, "text")?;
        let mark = match arg(item, "status")? {
            "pending" => ' ',
            "doing" => '~',
            "done" => {
                done += 1;
                'x'
            }
            _ => return Err("status must be pending, doing or done".into()),
        };
        // A line break in a text must not read as another item.
        let mut short: String = text.chars().take(MAX_TODO_CHARS).map(|c| if c.is_control() { ' ' } else { c }).collect();
        if text.chars().count() > MAX_TODO_CHARS {
            short.push_str(&format!(" (truncated to {MAX_TODO_CHARS} characters)"));
        }
        out.push_str(&format!("[{mark}] {short}\n"));
    }
    out.push_str(&format!("{done} of {} done", items.len()));
    Ok(out)
}

/// The same tool in a coding run.
pub struct TodoTool;
impl Tool for TodoTool {
    fn name(&self) -> &str {
        DEF.name
    }
    fn run(&mut self, args: &Value) -> Result<String, String> {
        todo(args)
    }
}
