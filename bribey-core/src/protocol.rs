//! Model-facing tool descriptions shared by every agent loop. No I/O or policy.
use crate::ToolSpec;

pub fn schema_bytes(specs: &[ToolSpec]) -> usize {
    specs
        .iter()
        .map(|t| t.name.len() + t.description.len() + t.schema.to_string().len())
        .sum()
}

/// Compact signatures for models without native tool calling.
pub fn signatures(specs: &[ToolSpec]) -> String {
    let mut lines = Vec::new();
    for tool in specs {
        let required = tool.schema["required"].as_array();
        let mut args = Vec::new();
        for (key, field) in tool.schema["properties"].as_object().into_iter().flatten() {
            let optional = if required.is_some_and(|r| r.iter().any(|v| v == key.as_str())) {
                ""
            } else {
                "?"
            };
            let kind = field["type"].as_str().unwrap_or("any");
            args.push(format!("{key}{optional}:{kind}"));
        }
        lines.push(format!(
            "- {} ({}): {}",
            tool.name,
            args.join(", "),
            tool.description
        ));
    }
    format!(
        "{}\nArgument types are strict JSON types. For boolean fields write true or false without quotes. For integer fields use digits. Never write yes or no as JSON strings.",
        lines.join("\n")
    )
}

/// `text` as nothing but `<tool_call><function=NAME><parameter=KEY>` blocks, the form Qwen models are trained on;
/// None when anything else is in it. A parameter the tool's schema calls a string stays as written.
pub fn tagged_calls(mut text: &str, specs: &[ToolSpec]) -> Option<Vec<crate::model::ToolCall>> {
    let mut out = Vec::new();
    loop {
        text = text.trim_start();
        if text.is_empty() {
            return (!out.is_empty()).then_some(out);
        }
        let rest = text.strip_prefix("<tool_call>")?.trim_start();
        let (name, mut rest, shorthand) = if let Some(function) = rest.strip_prefix("<function=") {
            let (name, rest) = function.split_once('>')?;
            (name.trim(), rest, false)
        } else {
            let end = rest.find(['>', '\n'])?;
            let (name, rest) = rest.split_at(end);
            let rest = &rest[1..];
            (name.trim().trim_start_matches('<'), rest, true)
        };
        let schema = specs.iter().find(|s| s.name == name).map(|s| &s.schema);
        if shorthand && schema.is_none() { return None; }
        let mut args = serde_json::Map::new();
        while let Some(parameter) = rest.trim_start().strip_prefix("<parameter=") {
            let (key, value) = parameter.split_once('>')?;
            let (value, after) = value.split_once("</parameter>")?;
            let value = value.strip_prefix('\n').unwrap_or(value);
            let value = value.strip_suffix('\n').unwrap_or(value);
            let string = schema.is_some_and(|s| s["properties"][key]["type"] == "string");
            let parsed = if string {
                None
            } else if schema.is_some_and(|s| s["properties"][key]["type"] == "boolean") {
                let literal = value.trim();
                let unquoted = serde_json::from_str::<String>(literal).ok();
                match unquoted.as_deref().unwrap_or(literal).to_ascii_lowercase().as_str() {
                    "true" | "yes" | "y" => Some(serde_json::Value::Bool(true)),
                    "false" | "no" | "n" => Some(serde_json::Value::Bool(false)),
                    _ => serde_json::from_str(value).ok(),
                }
            } else {
                serde_json::from_str(value).ok()
            };
            args.insert(key.to_string(), parsed.unwrap_or_else(|| value.into()));
            rest = after;
        }
        let rest = rest.trim_start();
        let rest = if shorthand { rest.strip_prefix("</function>").unwrap_or(rest) }
            else { rest.strip_prefix("</function>")? };
        text = rest.trim_start().strip_prefix("</tool_call>")?;
        out.push(crate::model::ToolCall {
            name: name.to_string(),
            args: args.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn qwen_shorthand_calls_and_boolean_words_are_parsed() {
        let specs = [ToolSpec {
            name: "find_references".into(),
            description: String::new(),
            schema: serde_json::json!({"properties":{"name":{"type":"string"},"calls_only":{"type":"boolean"}},"required":["name"]}),
        }];
        let calls = tagged_calls("<tool_call>find_references>\n<parameter=name>target</parameter>\n<parameter=calls_only>yes</parameter>\n</function>\n</tool_call>", &specs).unwrap();
        assert_eq!(calls[0].name, "find_references");
        assert_eq!(calls[0].args["name"], "target");
        assert_eq!(calls[0].args["calls_only"], true);
        let observed = "<tool_call>\nfind_references\n<parameter=name>alpha</parameter>\n<parameter=calls_only>true</parameter>\n</tool_call>";
        assert_eq!(tagged_calls(observed, &specs).unwrap()[0].args["name"], "alpha");
        assert!(tagged_calls(observed, &[]).is_none());
        let quoted = observed.replace(">true<", ">\"true\"<");
        assert_eq!(tagged_calls(&quoted, &specs).unwrap()[0].args["calls_only"], true);
    }

    #[test]
    fn text_agents_can_distinguish_required_inputs() {
        let text = signatures(&[ToolSpec {
            name: "read".into(),
            description: "View file".into(),
            schema: serde_json::json!({"properties":{"path":{"type":"string"},"offset":{"type":"integer"}},"required":["path"]}),
        }]);
        assert!(text.contains("path:string") && text.contains("offset?:integer"));
    }
}
