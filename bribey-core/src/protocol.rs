//! Model-facing tool descriptions shared by every agent loop. No I/O or policy.
use crate::model::{ToolCall, ToolSpec};
use serde_json::Value;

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

/// A call as one JSON object, under any of the key names models use for it: `{"tool", "args"}`, `{"name", "arguments"}`.
pub fn json_call(v: &Value) -> Option<ToolCall> {
    let name = ["tool", "name", "function"].iter().find_map(|k| v[*k].as_str())?;
    let args = ["args", "arguments", "parameters", "input"].iter().find_map(|k| v.get(*k))?;
    // Some models write the arguments as JSON inside a string.
    let args = args.as_str().and_then(|s| serde_json::from_str(s).ok()).unwrap_or_else(|| args.clone());
    args.is_object().then(|| ToolCall { name: name.to_string(), args })
}

/// The JSON object `text` starts with, and the rest.
fn leading_json(text: &str) -> Option<(Value, &str)> {
    let mut values = serde_json::Deserializer::from_str(text).into_iter::<Value>();
    let value = values.next()?.ok().filter(Value::is_object)?;
    Some((value, &text[values.byte_offset()..]))
}

/// `text` as nothing but tagged calls; None when anything else is in it. The forms: `<function=NAME><parameter=KEY>`,
/// which Qwen models are trained on, and a JSON call, both inside `<tool_call>`; the first also bare; and
/// `<tool>NAME</tool>` with the arguments as JSON after it. A parameter the tool's schema calls a string stays as written.
pub fn tagged_calls(mut text: &str, specs: &[ToolSpec]) -> Option<Vec<ToolCall>> {
    let mut out = Vec::new();
    loop {
        text = text.trim_start();
        if text.is_empty() {
            return (!out.is_empty()).then_some(out);
        }
        if let Some(rest) = text.strip_prefix("<tool>") {
            let (name, rest) = rest.split_once("</tool>")?;
            let rest = rest.trim_start();
            let (open, rest) = rest.strip_prefix("<args>").map_or((false, rest), |r| (true, r));
            let (args, rest) = if rest.is_empty() { (Value::Object(Default::default()), rest) } else { leading_json(rest.trim_start())? };
            text = if open { rest.trim_start().strip_prefix("</args>")? } else { rest };
            out.push(ToolCall { name: name.trim().to_string(), args });
            continue;
        }
        let (wrapped, rest) = text.strip_prefix("<tool_call>").map_or((false, text), |r| (true, r.trim_start()));
        let (call, rest) = match leading_json(rest).filter(|_| wrapped) {
            Some((value, rest)) => (json_call(&value)?, rest),
            None => function(rest, specs)?,
        };
        out.push(call);
        text = if wrapped { rest.trim_start().strip_prefix("</tool_call>")? } else { rest };
    }
}

/// `<function=NAME><parameter=KEY>value</parameter></function>` at the start of `text`, and the rest.
fn function<'a>(text: &'a str, specs: &[ToolSpec]) -> Option<(ToolCall, &'a str)> {
    let (name, mut rest) = text.strip_prefix("<function=")?.split_once('>')?;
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
    Some((ToolCall { name: name.to_string(), args: args.into() }, rest.trim_start().strip_prefix("</function>")?))
}

/// `args` as the tool's schema wants them: nulls dropped, and a number or flag written as text read as one. Otherwise
/// what is wrong, with the signature, so the next call can be right.
pub fn fit_args(spec: &ToolSpec, args: &Value) -> Result<Value, String> {
    let wrong = |what: String| format!("{what}. Nothing ran; send the call again like this:\n{}", signatures(std::slice::from_ref(spec)));
    let mut args = match args {
        Value::Null => Default::default(),
        Value::Object(args) => args.clone(),
        _ => return Err(wrong("the arguments must be one JSON object".into())),
    };
    args.retain(|_, v| !v.is_null());
    for (key, field) in spec.schema["properties"].as_object().into_iter().flatten() {
        let kind = field["type"].as_str().unwrap_or("");
        let Some(value) = args.get_mut(key) else {
            if spec.schema["required"].as_array().is_some_and(|r| r.iter().any(|v| v == key.as_str())) {
                return Err(wrong(format!("missing {kind} argument '{key}'")));
            }
            continue;
        };
        if let (Some(text), "integer" | "boolean" | "array" | "object") = (value.as_str(), kind) {
            *value = serde_json::from_str(text.trim()).unwrap_or_else(|_| text.into());
        }
        if let Some(whole) = value.as_f64().filter(|f| kind == "integer" && !value.is_i64() && !value.is_u64() && f.fract() == 0.0) {
            *value = (whole as i64).into();
        }
        let fits = match kind {
            "string" => value.is_string(),
            "integer" => value.is_i64() || value.is_u64(),
            "boolean" => value.is_boolean(),
            "array" => value.is_array(),
            "object" => value.is_object(),
            _ => true,
        };
        if !fits {
            return Err(wrong(format!("argument '{key}' must be {kind}")));
        }
    }
    Ok(args.into())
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

    #[test]
    fn every_known_call_form_is_read_and_anything_else_is_not() {
        let forms = [
            "<tool>web</tool>\n{\"query\": \"a b\"}",
            "<tool>web</tool><args>{\"query\": \"a b\"}</args>",
            "<tool_call>\n{\"name\": \"web\", \"arguments\": {\"query\": \"a b\"}}\n</tool_call>",
            "<tool_call>{\"name\": \"web\", \"arguments\": \"{\\\"query\\\": \\\"a b\\\"}\"}</tool_call>",
            "<function=web>\n<parameter=query>\na b\n</parameter>\n</function>",
        ];
        for form in forms {
            let calls = tagged_calls(form, &[]).expect(form);
            assert!(calls.len() == 1 && calls[0].name == "web" && calls[0].args["query"] == "a b", "{form}: {calls:?}");
            assert!(tagged_calls(&format!("{form}\nis the form"), &[]).is_none(), "{form}");
        }
        assert!(tagged_calls("<tool>web</tool>\n{\"query\": \"cut", &[]).is_none());
    }

    #[test]
    fn arguments_are_fitted_to_the_schema_or_refused_with_it() {
        let spec = ToolSpec {
            name: "read".into(),
            description: "View file".into(),
            schema: serde_json::json!({"properties":{"path":{"type":"string"},"limit":{"type":"integer"},"all":{"type":"boolean"}},"required":["path"]}),
        };
        let fit = |args: Value| fit_args(&spec, &args);
        assert_eq!(fit(serde_json::json!({"path":"a","limit":"5","all":null})).unwrap(), serde_json::json!({"path":"a","limit":5}));
        assert_eq!(fit(serde_json::json!({"path":"a","limit":5.0,"all":"true"})).unwrap(), serde_json::json!({"path":"a","limit":5,"all":true}));
        for (bad, why) in [(serde_json::json!({}), "missing string argument 'path'"), (serde_json::json!({"path":1}), "'path' must be string"), (serde_json::json!({"path":"a","limit":"ten"}), "'limit' must be integer"), (serde_json::json!([1]), "one JSON object")] {
            let err = fit(bad).unwrap_err();
            assert!(err.contains(why) && err.contains("- read (all?:boolean, limit?:integer, path:string)"), "{err}");
        }
    }
}
