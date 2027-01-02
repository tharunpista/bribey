//! Per-turn tool discovery. Authorization stays in the harness.
use bribey_core::ToolSpec;
use bribey_harness::tools::ChatTools;
use serde_json::{Value, json};
use std::collections::{BTreeSet, HashSet};

/// Tools whose schema is sent only once a turn asks for them: name, the words that ask, what `tool_search` says of it.
/// Every other tool is always sent.
pub(super) const DEFERRED: [(&str, &str, &str); 23] = [
    (
        "deep_research",
        "deep_research",
        "check two related web questions and compare evidence",
    ),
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
    let intent = intent_text(&text);
    let local = local_only(&intent);
    for (name, keys, _) in DEFERRED {
        if keywords
            && local
            && matches!(name, "web_read" | "web_search" | "browser_web")
            && !words.contains(name)
        {
            continue;
        }
        if words.contains(name) || (keywords && keys.split(' ').any(|k| words.contains(k))) {
            active.insert(name);
        }
    }
    if keywords {
        let has = |phrase: &str| intent.contains(&format!(" {phrase} "));
        let code = [
            "function",
            "codebase",
            "repo",
            "repository",
            "bug",
            "module",
            "code",
            "method",
            "symbol",
            "class",
            "implementation",
        ]
        .iter()
        .any(|w| has(w));
        if [
            "calls",
            "call sites",
            "invokes",
            "trace the",
            "codebase",
            "called from",
            "used by",
        ]
        .iter()
        .any(|p| has(p))
            || (code
                && ["how", "trace", "investigate", "explain", "impact"]
                    .iter()
                    .any(|p| has(p)))
        {
            active.extend(["find_symbol", "find_references"]);
        }
        if deep(&intent) {
            active.insert("deep_research");
        }
        if deep(&intent) || (!local && !code && (has("research") || has("investigate"))) {
            active.extend(["web_search", "web_read", "task"]);
        }
        if !local && active.contains("web_search") {
            active.insert("web_read");
        }
    }
}

pub(super) fn intent_text(text: &str) -> String {
    let words: Vec<_> = text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .collect();
    format!(" {} ", words.join(" ").to_lowercase())
}

fn local_only(intent: &str) -> bool {
    [
        " offline ",
        " no web ",
        " without internet ",
        " local only ",
        " codebase ",
        " repository ",
        " repo ",
        " local files ",
    ]
    .iter()
    .any(|p| intent.contains(p))
}

pub(super) fn deep(intent: &str) -> bool {
    [
        " deep research ",
        " deep search ",
        " compare sources ",
        " fact check ",
    ]
    .iter()
    .any(|p| intent.contains(p))
        && !local_only(intent)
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
            "Load by exact name or use query to discover matching tools. Returns schemas and offers them next step. Tools: {}.",
            list.join(", ")
        ),
        schema: json!({"type": "object", "properties": {"name": {"type": "string"}, "query": {"type": "string"}}}),
    }
}

pub(super) fn tool_search(
    specs: &[ToolSpec],
    active: &mut BTreeSet<&'static str>,
    args: &Value,
) -> Result<String, String> {
    if let Some(query) = args.get("query") {
        if args.get("name").is_some() {
            return Err("provide name or query, not both".into());
        }
        let query = query
            .as_str()
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .ok_or("query must be nonempty text")?;
        let mut matches = BTreeSet::new();
        activate(&mut matches, query, true);
        let terms = intent_text(query);
        let mut ranked = Vec::new();
        for tool in specs.iter().filter(|s| s.name != "tool_search") {
            let words = intent_text(&format!("{} {}", tool.name, tool.description));
            let query_terms: BTreeSet<_> =
                terms.split_whitespace().filter(|t| t.len() > 2).collect();
            let matched = query_terms
                .iter()
                .filter(|t| words.split_whitespace().any(|w| w == **t))
                .count();
            let score = matched + 3 * usize::from(matches.contains(tool.name.as_str()));
            if score > 0 {
                ranked.push((std::cmp::Reverse(score), tool));
            }
        }
        ranked.sort_by_key(|r| r.0);
        if ranked.is_empty() {
            return Err("no matching tools in this mode".into());
        }
        let best = ranked[0].0.0;
        let found: Vec<_> = ranked
            .into_iter()
            .filter(|(score, _)| score.0 >= best.saturating_sub(1))
            .take(3)
            .map(|(_, s)| {
                activate(active, &s.name, false);
                json!({"name": s.name, "description": s.description, "parameters": s.schema})
            })
            .collect();
        return Ok(json!(found).to_string());
    }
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

#[cfg(test)]
mod routing_tests {
    use super::*;

    #[test]
    fn code_relationship_requests_offer_both_navigation_tools() {
        let mut active = BTreeSet::new();
        activate(&mut active, "Who calls this function?", true);
        assert!(active.contains("find_symbol"));
        assert!(active.contains("find_references"));
    }

    #[test]
    fn local_research_does_not_request_network_tools() {
        let mut active = BTreeSet::new();
        activate(&mut active, "Deep-search the codebase offline", true);
        assert!(active.contains("find_references"));
        assert!(!active.contains("web_read") && !active.contains("web_search"));
    }

    #[test]
    fn research_requests_offer_search_and_read_together() {
        let mut active = BTreeSet::new();
        activate(&mut active, "Investigate and compare sources", true);
        assert!(active.contains("web_search"));
        assert!(active.contains("web_read"));
    }

    #[test]
    fn tool_search_routes_delegation_to_task_and_filters_mode() {
        let specs = vec![
            ToolSpec {
                name: "task".into(),
                description: "read-only subagent for research".into(),
                schema: json!({"type":"object"}),
            },
            ToolSpec {
                name: "read".into(),
                description: "read file".into(),
                schema: json!({"type":"object"}),
            },
        ];
        let mut active = BTreeSet::new();
        let out: Value = serde_json::from_str(
            &tool_search(
                &specs,
                &mut active,
                &json!({"query":"delegate a read only subagent"}),
            )
            .unwrap(),
        )
        .unwrap();
        assert!(
            out.as_array().unwrap().iter().any(|v| v["name"] == "task"),
            "{out}"
        );
        assert!(active.contains("task"));
        let mut active = BTreeSet::new();
        assert!(tool_search(&specs, &mut active, &json!({"query":"web search"})).is_err());
    }
}
