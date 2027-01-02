//! Per-turn tool discovery. Authorization stays in the harness.
use bribey_core::ToolSpec;
use bribey_harness::tools::ChatTools;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};

/// Tools whose schema is sent only once a turn asks for them: name, the words that ask, what `tool_search` says of it.
/// Every other tool is always sent.
pub(super) const DEFERRED: [(&str, &str, &str); 22] = [
    (
        "web_read",
        "web internet online search url http https latest news docs website",
        "search and read the web: relevant passages with address and date",
    ),
    (
        "browser_open",
        "browser page webpage html game screenshot render",
        "open a local page in a headless browser",
    ),
    (
        "browser_text",
        "browser page webpage html game screenshot render",
        "visible text of the open page",
    ),
    (
        "browser_screenshot",
        "browser page webpage html game screenshot render",
        "save a picture of the open page",
    ),
    (
        "browser_key",
        "browser page webpage html game screenshot render",
        "press a key on the open page",
    ),
    (
        "browser_eval",
        "browser page webpage html game screenshot render",
        "read a value from the open page",
    ),
    (
        "browser_inspect",
        "browser page webpage html game screenshot render console error",
        "errors, failed requests and canvas of the open page",
    ),
    ("enter_plan_mode", "plan", "plan before changing anything"),
    (
        "task",
        "subagent delegate",
        "a read-only subagent for research",
    ),
    (
        "open",
        "open launch start app application browser program website file folder",
        "open an app, web address, file or folder",
    ),
    (
        "desktop",
        "desktop window windows app application screen click press button open launch",
        "read and operate the windows of any app",
    ),
    (
        "browser_web",
        "browser website site web online page internet url http https www com click login form",
        "use any website in a visible browser",
    ),
    (
        "web_search",
        "web online internet google news latest",
        "search the web",
    ),
    (
        "multi_edit",
        "rename refactor multiple several replacements",
        "several edits to one file",
    ),
    (
        "shell_output",
        "background output log logs",
        "output of a background command",
    ),
    (
        "shell_stop",
        "background stop kill job",
        "stop a background command",
    ),
    (
        "find_symbol",
        "define defined defines definition declared declaration symbol",
        "where a name is defined",
    ),
    (
        "find_references",
        "reference references usage usages caller callers used uses",
        "every use of a name",
    ),
    (
        "git_status",
        "git status changed changes untracked uncommitted commit",
        "changed files",
    ),
    (
        "git_diff",
        "git diff changed changes uncommitted commit",
        "unstaged changes",
    ),
    (
        "run_check",
        "check checks test tests verify build",
        "run the project's tests",
    ),
    (
        "memory",
        "remember forget memory prefer preference always never",
        "save or read notes kept across chats",
    ),
];

pub(super) fn deferred(name: &str) -> bool {
    DEFERRED.iter().any(|d| d.0 == name)
}

/// Turns on the deferred tools that `text` names, or, with `keywords`, asks for in other words.
pub(super) fn activate(active: &mut BTreeSet<&'static str>, text: &str, keywords: bool) {
    let text = text.to_lowercase();
    let words: HashSet<&str> = text
        .split(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
        .collect();
    for (name, keys, _) in DEFERRED {
        if words.contains(name) || (keywords && keys.split(' ').any(|k| words.contains(k))) {
            active.insert(name);
        }
    }
}

pub(super) fn tool_search_spec(specs: &[ToolSpec]) -> ToolSpec {
    let list: Vec<String> = DEFERRED
        .iter()
        .filter(|d| specs.iter().any(|s| s.name == d.0))
        .map(|d| format!("{} ({})", d.0, d.2))
        .collect();
    ToolSpec {
        name: "tool_search".into(),
        description: format!(
            "Load a tool that is not loaded yet: returns its schema and offers it from the next step. Tools: {}.",
            list.join(", ")
        ),
        schema: json!({"type": "object", "properties": {"name": {"type": "string"}}, "required": ["name"]}),
    }
}

pub(super) fn tool_search(
    specs: &[ToolSpec],
    active: &mut BTreeSet<&'static str>,
    args: &Value,
) -> Result<String, String> {
    let name = args["name"]
        .as_str()
        .ok_or("missing string argument 'name'")?;
    let spec = specs
        .iter()
        .find(|s| s.name == name)
        .ok_or_else(|| format!("there is no tool named {name}"))?;
    activate(active, name, false);
    Ok(
        json!({"name": spec.name, "description": spec.description, "parameters": spec.schema})
            .to_string(),
    )
}

/// The specs to send this step.
pub(super) fn offered(specs: &[ToolSpec], active: &BTreeSet<&'static str>) -> Vec<ToolSpec> {
    specs
        .iter()
        .filter(|s| !deferred(&s.name) || active.contains(s.name.as_str()))
        .cloned()
        .collect()
}

/// Drops what the mode, or being a subagent, does not offer.
pub(super) fn visible(mut specs: Vec<ToolSpec>, tools: Option<&ChatTools>) -> Vec<ToolSpec> {
    specs.retain(|s| s.name == "tool_search" || tools.is_none_or(|t| t.offers(&s.name)));
    // Its description lists what can be loaded, so it must not name what was just dropped.
    if let Some(i) = specs.iter().position(|s| s.name == "tool_search") {
        specs[i] = tool_search_spec(&specs);
    }
    specs
}

/// Build the searchable catalog before shrinking the current request.
pub(super) fn for_step(
    specs: &[ToolSpec],
    active: &BTreeSet<&'static str>,
    tools: Option<&ChatTools>,
) -> Vec<ToolSpec> {
    let allowed = visible(specs.to_vec(), tools);
    offered(&allowed, active)
}
