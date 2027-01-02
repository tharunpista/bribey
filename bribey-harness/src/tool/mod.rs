//! The chat's tools, one file each. A `Def` is the contract; this file holds what they share: the registry, which path a call means, and the one output limit.

mod ask;
mod browser;
mod desktop;
mod edit;
mod find;
mod grep;
mod open;
mod read;
mod shell;
mod task;
#[cfg(test)]
mod tests;
mod todo;
mod web;
mod write;
#[cfg(target_os = "linux")]
mod x11;

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use bribey_core::ToolSpec;
use serde_json::{json, Value};

use crate::permission::{Action, Asker, Risk};
use crate::tools::ChatTools;
use crate::workspace::{external, safe_rel};

pub use ask::{Ask, AskTool};
pub use todo::{todo, TodoTool};

pub(crate) struct Def {
    pub name: &'static str,
    /// Text routes send only this and the argument names, so it says the shapes and the usual mistake.
    pub description: fn() -> &'static str,
    pub schema: fn() -> Value,
    /// Runs in plan mode and in a subagent.
    pub read_only: bool,
    pub run: fn(&mut Call, &Value) -> Result<String, String>,
}

const REGISTRY: [&Def; 13] = [
    &read::DEF, &find::DEF, &grep::DEF, &edit::DEF, &write::DEF, &shell::DEF, &web::DEF, &open::DEF, &desktop::DEF, &browser::DEF, &todo::DEF, &ask::DEF, &task::DEF,
];

/// Former names that still run, each as the tool that took over its job. They are not offered.
const ALIASES: [(&str, &str); 5] = [("list", "read"), ("glob", "find"), ("multi_edit", "edit"), ("shell_output", "shell"), ("shell_stop", "shell")];

pub(crate) fn get(name: &str) -> Option<&'static Def> {
    let name = ALIASES.iter().find(|a| a.0 == name).map_or(name, |a| a.1);
    REGISTRY.into_iter().find(|d| d.name == name)
}

pub(crate) fn specs() -> Vec<ToolSpec> {
    REGISTRY.iter().map(|d| ToolSpec { name: d.name.into(), description: (d.description)().into(), schema: (d.schema)() }).collect()
}

/// One call from the chat.
pub(crate) struct Call<'a> {
    pub chat: &'a mut ChatTools,
    pub approve: &'a mut dyn FnMut(&str) -> bool,
    pub cancel: &'a AtomicBool,
}

pub(crate) fn run(call: &mut Call, name: &str, args: &Value) -> Result<String, String> {
    let def = get(name).ok_or_else(|| format!("unknown tool: {name}"))?;
    if name == "shell_stop" {
        let mut args = args.clone();
        args["stop"] = true.into();
        return (def.run)(call, &args);
    }
    (def.run)(call, args)
}

pub(crate) fn arg<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key).and_then(Value::as_str).ok_or_else(|| format!("missing string argument '{key}'"))
}

pub(crate) fn flag(args: &Value, key: &str) -> bool {
    args.get(key).and_then(Value::as_bool).unwrap_or(false)
}

pub(crate) fn object(properties: Value, required: &[&str]) -> Value {
    json!({"type": "object", "properties": properties, "required": required})
}

/// Where a path argument points.
pub(crate) struct Place {
    /// The project, or for an outside path the folder that is opened.
    pub base: PathBuf,
    /// Below `base`, checked by `safe_rel`; empty for `base` itself.
    pub rel: String,
    /// As it is named to the user and in rules.
    pub name: String,
    /// In the project. Outside, the user was already asked.
    pub inside: bool,
}

impl Call<'_> {
    pub fn permit(&mut self, action: Action, target: &str, risk: Risk, question: &str) -> Result<(), String> {
        Asker { policy: &self.chat.policy, logged: &mut self.chat.logged, approve: &mut *self.approve, cancel: self.cancel }.permit(action, target, risk, question)
    }

    /// Whether file text may go to the model in an error, without asking.
    pub fn may_show(&self, place: &Place) -> bool {
        if place.inside {
            self.chat.policy.may_read(&place.rel)
        } else {
            !self.chat.policy.denies(Action::Read, &place.name)
        }
    }

    /// Resolves `path`. A path outside the project is asked about here, with `question`, before anything opens it.
    pub fn place(&mut self, tool: &str, path: &str, action: Action, question: impl Fn(&str) -> String) -> Result<Place, String> {
        let root = self.chat.root();
        let reading = action == Action::Read;
        let plain = |rel: &str| if reading && matches!(rel, "" | "." | "./") { Ok(String::new()) } else { safe_rel(rel) };
        // A folder the user opened with `--allow-read`.
        if let (true, Some(Ok((base, rel)))) = (reading, external(path)) {
            self.permit(Action::Read, path, Risk::Routine, &format!("{tool} {path}?"))?;
            return Ok(Place { base, rel, name: path.into(), inside: false });
        }
        if path.is_empty() || matches!(external(path), Some(Ok(_))) {
            return Ok(Place { rel: plain(path)?, name: path.into(), base: root, inside: true });
        }
        let spelled = crate::workspace::spelled(&root, path);
        // A link or `/proc/self/cwd` can name a project file another way; project rules must still meet it.
        let real = crate::workspace::real(&spelled);
        if let Ok(inside) = spelled.strip_prefix(&root).or_else(|_| real.strip_prefix(&root)) {
            if let Some(why) = self.chat.broad().then(|| self.chat.policy.openable(&real).err()).flatten() {
                self.chat.logged = true;
                self.chat.policy.record(tool, path, "deny", &why)?;
                return Err(why);
            }
            let respelled = path.starts_with('~') || Path::new(path).is_absolute() || path.contains("..");
            let name = match (respelled, inside.as_os_str().is_empty()) {
                (false, _) => path.to_string(),
                (true, true) => ".".into(),
                (true, false) => inside.to_string_lossy().into_owned(),
            };
            return Ok(Place { rel: plain(&name)?, name, base: root, inside: true });
        }
        let shown = real.to_str().ok_or("the path is not valid text")?.to_string();
        self.permit(action, &shown, Risk::Beyond, &question(&shown))?;
        let base = if reading && real.is_dir() { real.as_path() } else { real.parent().and_then(|p| p.ancestors().find(|a| a.is_dir())).ok_or("no such folder")? };
        let rel = real.strip_prefix(base).map_err(|e| e.to_string())?.to_string_lossy().into_owned();
        Ok(Place { rel: plain(&rel)?, base: base.to_path_buf(), name: shown, inside: false })
    }

    /// The one output limit: 2,000 lines and 50 KB, less for a model with little room.
    pub fn limit(&self) -> usize {
        self.chat.max_result.min(MAX_BYTES)
    }

    /// Text within the limit as it is. Longer text is saved whole and cut, and the saved file is named.
    pub fn bounded(&self, text: String) -> String {
        let max = self.limit();
        // Room for the marker.
        let keep = max.saturating_sub(300).max(100);
        if text.len() <= max && text.lines().count() <= MAX_LINES {
            return text;
        }
        clip(self.chat, &text, keep - keep / 5, keep / 5, 0)
    }
}

const MAX_BYTES: usize = 50 * 1024;
pub(crate) const MAX_LINES: usize = 2000;

/// At most `head` bytes (and half the line limit) from the start and `tail` from the end, around a line that
/// says how much is gone and where the whole text is.
pub(crate) fn clip(chat: &ChatTools, text: &str, head: usize, tail: usize, dropped: usize) -> String {
    let (head, tail) = (head.min(text.len()), tail.min(text.len()));
    let line_end = |n: usize| text.match_indices('\n').nth(n - 1).map_or(text.len(), |m| m.0 + 1);
    let mut head = head.min(line_end(MAX_LINES / 2));
    while !text.is_char_boundary(head) {
        head -= 1;
    }
    let mut from = (text.len() - tail).max(head);
    if let Some((at, _)) = text.rmatch_indices('\n').nth(MAX_LINES / 2) {
        from = from.max(at + 1);
    }
    while !text.is_char_boundary(from) {
        from += 1;
    }
    let kept = match chat.save_output(text) {
        Ok(file) if dropped == 0 => format!("full output saved to {}", file.display()),
        Ok(file) => format!("the first {dropped} bytes were lost; the rest is saved to {}", file.display()),
        Err(e) => format!("the full output could not be saved: {e}"),
    };
    format!("{}\n[{} bytes cut; {kept}]\n{}", &text[..head], from - head + dropped, &text[from..])
}
