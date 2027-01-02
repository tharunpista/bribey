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
    lines.join("\n")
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
        let rest = text.strip_prefix("<tool_call>")?.trim_start().strip_prefix("<function=")?;
        let (name, mut rest) = rest.split_once('>')?;
        let name = name.trim();
        let schema = specs.iter().find(|s| s.name == name).map(|s| &s.schema);
        let mut args = serde_json::Map::new();
        while let Some(parameter) = rest.trim_start().strip_prefix("<parameter=") {
            let (key, value) = parameter.split_once('>')?;
            let (value, after) = value.split_once("</parameter>")?;
            let value = value.strip_prefix('\n').unwrap_or(value);
            let value = value.strip_suffix('\n').unwrap_or(value);
            let string = schema.is_some_and(|s| s["properties"][key]["type"] == "string");
            let parsed = if string { None } else { serde_json::from_str(value).ok() };
            args.insert(key.to_string(), parsed.unwrap_or_else(|| value.into()));
            rest = after;
        }
        text = rest.trim_start().strip_prefix("</function>")?.trim_start().strip_prefix("</tool_call>")?;
        out.push(crate::model::ToolCall { name: name.to_string(), args: args.into() });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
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
