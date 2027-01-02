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
