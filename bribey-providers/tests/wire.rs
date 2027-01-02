//! Wire contract and retry tests. A local TcpListener plays the provider; no network leaves the machine.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bribey_core::{Message, Model, Role, ToolSpec};
use bribey_providers::{Access, Profile, ProviderModel, Wire};
use serde_json::{json, Value};

struct Mock {
    url: String,
    requests: Arc<Mutex<Vec<String>>>,
}

/// Serves `replies` in order as (status, JSON body). Requests are recorded raw (head and body).
/// The readiness probe that `ready()` makes opens a connection with no bytes; it is skipped and not recorded.
fn serve(replies: Vec<(u16, String)>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    std::thread::spawn(move || {
        let mut queue = replies.into_iter();
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let Some(raw) = read_request(&mut stream) else { continue };
            log.lock().unwrap().push(raw);
            let Some((code, body)) = queue.next() else { break };
            let resp = format!(
                "HTTP/1.1 {code} Status\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    });
    Mock { url, requests }
}

fn read_request(stream: &mut TcpStream) -> Option<String> {
    let mut reader = BufReader::new(stream.try_clone().ok()?);
    let mut head = String::new();
    let mut len = 0usize;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).ok()? == 0 {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            len = v.trim().parse().ok()?;
        }
        let end = line == "\r\n";
        head.push_str(&line);
        if end {
            break;
        }
    }
    if head.is_empty() {
        return None;
    }
    let mut body = vec![0u8; len];
    reader.read_exact(&mut body).ok()?;
    Some(format!("{head}{}", String::from_utf8_lossy(&body)))
}

fn profile(url: &str, wire: Wire) -> Profile {
    Profile {
        name: "mock".into(), access: Access::Local, wire, model: "test-model".into(), url: url.into(),
        key_env: String::new(), bin: String::new(), args: vec![], login: vec![], auth_file: String::new(), status: vec![], auth_header: String::new(), token_cmd: vec![], model_path: String::new(), n_gpu_layers: 0, n_ctx: 0,
        hint: String::new(), unverified: false, reasoning_effort: None, max_output_tokens: None, vision: false,
    }
}

fn model(p: Profile) -> ProviderModel {
    let mut m = ProviderModel::new(p, Duration::from_secs(5));
    m.retry.sleep = |_| {}; // retry tests run instantly
    m
}

fn body_of(raw: &str) -> Value {
    serde_json::from_str(raw.split("\r\n\r\n").nth(1).unwrap_or("")).unwrap_or_else(|e| panic!("request body not JSON: {e}\n{raw}"))
}

fn user(text: &str) -> Vec<Message> {
    vec![Message { role: Role::System, content: "be brief".into() }, Message { role: Role::User, content: text.into() }]
}

fn read_tool() -> ToolSpec {
    ToolSpec { name: "read".into(), description: "read a file".into(), schema: json!({"type": "object", "properties": {"path": {"type": "string"}}}) }
}

fn openai_tool_reply() -> String {
    json!({"choices": [{"message": {"content": null, "tool_calls": [{"id": "c1", "type": "function",
        "function": {"name": "read", "arguments": "{\"path\":\"a.py\"}"}}]}}],
        "usage": {"prompt_tokens": 21, "completion_tokens": 9}})
        .to_string()
}

#[test]
fn openai_contract_request_shape_and_tool_reply_with_null_content() {
    let mock = serve(vec![(200, openai_tool_reply())]);
    let mut p = profile(&mock.url, Wire::OpenAi);
    p.reasoning_effort = Some("high".into());
    let reply = model(p).complete(&user("hi"), &[read_tool()], 77).unwrap();

    let raw = mock.requests.lock().unwrap()[0].clone();
    assert!(raw.starts_with("POST /v1/chat/completions "), "{raw}");
    let body = body_of(&raw);
    assert_eq!(body["model"], "test-model");
    assert_eq!(body["max_tokens"], 77);
    assert_eq!(body["reasoning_effort"], "high");
    assert_eq!(body["messages"][1]["content"], "hi");
    assert_eq!(body["tools"][0]["type"], "function");
    assert_eq!(body["tools"][0]["function"]["name"], "read");
    assert_eq!(body["tools"][0]["function"]["parameters"]["type"], "object");

    let call = reply.tool_call.expect("tool call");
    assert_eq!((call.name.as_str(), call.args["path"].as_str()), ("read", Some("a.py")));
    assert_eq!((reply.prompt_tokens, reply.completion_tokens, reply.cost_usd), (Some(21), Some(9), None));
}

#[test]
fn openai_contract_omits_reasoning_effort_when_unset() {
    let mock = serve(vec![(200, json!({"choices": [{"message": {"content": "ok"}}]}).to_string())]);
    model(profile(&mock.url, Wire::OpenAi)).complete(&user("hi"), &[], 5).unwrap();
    let body = body_of(&mock.requests.lock().unwrap()[0]);
    assert!(body.get("reasoning_effort").is_none());
    assert!(body.get("tools").is_none());
}

#[test]
fn anthropic_contract_request_shape_and_tool_use_reply() {
    let reply_body = json!({"content": [{"type": "text", "text": "reading"},
        {"type": "tool_use", "id": "t1", "name": "read", "input": {"path": "a.py"}}],
        "usage": {"input_tokens": 30, "output_tokens": 12}})
        .to_string();
    let mock = serve(vec![(200, reply_body)]);
    let reply = model(profile(&mock.url, Wire::Anthropic)).complete(&user("hi"), &[read_tool()], 99).unwrap();

    let raw = mock.requests.lock().unwrap()[0].clone();
    assert!(raw.starts_with("POST /v1/messages "), "{raw}");
    assert!(raw.to_lowercase().contains("anthropic-version: 2023-06-01"), "{raw}");
    let body = body_of(&raw);
    assert_eq!(body["max_tokens"], 99);
    assert_eq!(body["system"], "be brief");
    assert_eq!(body["messages"].as_array().unwrap().len(), 1, "system goes to its own field");
    assert_eq!(body["tools"][0]["input_schema"]["type"], "object");
    assert!(body["tools"][0].get("parameters").is_none());

    assert_eq!(reply.text, "reading");
    let call = reply.tool_call.expect("tool_use block");
    assert_eq!(call.name, "read");
    assert_eq!((reply.prompt_tokens, reply.completion_tokens), (Some(30), Some(12)));
}

#[test]
fn rate_limited_then_ok_is_retried_exactly_once() {
    let ok = json!({"choices": [{"message": {"content": "done"}}]}).to_string();
    let mock = serve(vec![(429, "{}".into()), (200, ok)]);
    let reply = model(profile(&mock.url, Wire::OpenAi)).complete(&user("hi"), &[], 5).unwrap();
    assert_eq!(reply.text, "done");
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
}

#[test]
fn server_errors_are_retried_up_to_three_attempts_then_fail() {
    let mock = serve(vec![(503, "{}".into()), (500, "{}".into()), (502, "{}".into())]);
    let err = model(profile(&mock.url, Wire::OpenAi)).complete(&user("hi"), &[], 5).unwrap_err();
    assert!(err.message.contains("HTTP 502"), "{err}");
    assert_eq!(mock.requests.lock().unwrap().len(), 3);
}

#[test]
fn a_connection_that_drops_in_the_middle_of_a_reply_is_retried() {
    let whole = json!({"choices": [{"message": {"content": "done"}}]}).to_string();
    // The first body is valid HTTP but ends inside the JSON.
    let mock = serve(vec![(200, whole[..20].to_string()), (200, whole)]);
    assert_eq!(model(profile(&mock.url, Wire::OpenAi)).complete(&user("hi"), &[], 5).unwrap().text, "done");
    assert_eq!(mock.requests.lock().unwrap().len(), 2);
}

#[test]
fn auth_failure_is_never_retried() {
    let mock = serve(vec![(401, "{}".into()), (200, "{}".into())]);
    assert!(model(profile(&mock.url, Wire::OpenAi)).complete(&user("hi"), &[], 5).is_err());
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

#[test]
fn bad_request_is_never_retried() {
    let mock = serve(vec![(400, "{}".into()), (200, "{}".into())]);
    assert!(model(profile(&mock.url, Wire::Anthropic)).complete(&user("hi"), &[], 5).is_err());
    assert_eq!(mock.requests.lock().unwrap().len(), 1);
}

static SLEEPS: Mutex<Vec<Duration>> = Mutex::new(Vec::new());

fn record_sleep(d: Duration) {
    SLEEPS.lock().unwrap().push(d);
}

fn set_test_key() {
    // SAFETY: test-only variable name that no other test reads or writes.
    unsafe { std::env::set_var("CEO_WIRE_TEST_KEY", "test-key") };
}

fn api_profile(url: &str, wire: Wire) -> Profile {
    let mut p = profile(url, wire);
    p.access = Access::Api;
    p.key_env = "CEO_WIRE_TEST_KEY".into();
    p
}

#[test]
fn connection_refused_is_retried_with_backoff_then_reported() {
    set_test_key();
    let mut m = ProviderModel::new(api_profile("http://127.0.0.1:1/v1", Wire::OpenAi), Duration::from_secs(5));
    m.retry.sleep = record_sleep;
    let err = m.complete(&user("hi"), &[], 5).unwrap_err();
    assert!(err.message.contains("unreachable"), "{err}");
    // Three attempts: waits of 1s then 2s between them.
    let waits: Vec<Duration> = SLEEPS.lock().unwrap().clone();
    assert!(waits.ends_with(&[Duration::from_secs(1), Duration::from_secs(2)]), "{waits:?}");
}

#[test]
fn api_routes_send_the_key_in_the_wire_specific_header() {
    set_test_key();
    let ok = json!({"choices": [{"message": {"content": "ok"}}]}).to_string();
    let mock = serve(vec![(200, ok)]);
    model(api_profile(&mock.url, Wire::OpenAi)).complete(&user("hi"), &[], 5).unwrap();
    assert!(mock.requests.lock().unwrap()[0].contains("Authorization: Bearer test-key"));

    let reply = json!({"content": [{"type": "text", "text": "ok"}], "usage": {"input_tokens": 1, "output_tokens": 1}}).to_string();
    let mock = serve(vec![(200, reply)]);
    model(api_profile(&mock.url, Wire::Anthropic)).complete(&user("hi"), &[], 5).unwrap();
    assert!(mock.requests.lock().unwrap()[0].to_lowercase().contains("x-api-key: test-key"));
}

#[test]
fn profile_output_cap_limits_the_request_budget() {
    let ok = json!({"choices": [{"message": {"content": "ok"}}]}).to_string();
    let mock = serve(vec![(200, ok)]);
    let mut p = profile(&mock.url, Wire::OpenAi);
    p.max_output_tokens = Some(10);
    model(p).complete(&user("hi"), &[], 500).unwrap();
    assert_eq!(body_of(&mock.requests.lock().unwrap()[0])["max_tokens"], 10);
}

#[test]
fn a_body_that_stalls_after_headers_is_a_timeout_and_is_retried() {
    // Sends headers promising a body, then stalls past the client timeout. Three connections, three attempts.
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", listener.local_addr().unwrap());
    let hits = Arc::new(Mutex::new(0usize));
    let counter = hits.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut stream) = conn else { continue };
            let counter = counter.clone();
            // One thread per connection, so a stalled attempt does not hold up the next one.
            std::thread::spawn(move || {
                let Some(_) = read_request(&mut stream) else { return };
                *counter.lock().unwrap() += 1;
                let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 500\r\n\r\n{\"choices\":");
                std::thread::sleep(Duration::from_secs(2));
            });
        }
    });
    let mut m = ProviderModel::new(profile(&url, Wire::OpenAi), Duration::from_millis(300));
    m.retry.sleep = |_| {};
    let err = m.complete(&user("hi"), &[], 5).unwrap_err();
    // Checked by kind, not by text: Windows and Linux word a stalled socket differently (the task is to keep tests portable).
    assert_eq!(err.kind, bribey_providers::ErrorKind::Timeout, "{err}");
    assert_eq!(*hits.lock().unwrap(), 3);
}

#[cfg(unix)]
#[test]
fn a_subscription_cli_that_hangs_is_killed_at_the_profile_timeout() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("ceo-timeout-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("fake-cli.sh");
    std::fs::write(&script, "#!/bin/sh\nsleep 5\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

    let p = Profile {
        name: "fake".into(), access: Access::Subscription, wire: Wire::GenericCli, model: "m".into(), url: String::new(),
        key_env: String::new(), bin: script.to_string_lossy().into_owned(), args: vec!["{prompt}".into()], login: vec![],
        auth_file: String::new(), hint: String::new(), status: vec![], auth_header: String::new(), token_cmd: vec![], model_path: String::new(), n_gpu_layers: 0, n_ctx: 0, unverified: false, reasoning_effort: None, max_output_tokens: None, vision: false,
    };
    let mut m = ProviderModel::new(p, Duration::from_millis(300));
    let started = std::time::Instant::now();
    let err = m.complete(&user("hi"), &[], 5).unwrap_err();
    let _ = std::fs::remove_dir_all(&dir);

    assert!(err.message.contains("did not finish"), "{err}");
    assert!(started.elapsed() < Duration::from_secs(3), "took {:?}", started.elapsed());
}

#[cfg(unix)]
#[test]
fn partial_output_survives_a_grandchild_that_holds_the_pipe() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("ceo-grandchild-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = dir.join("leaky-cli.sh");
    std::fs::write(&script, "#!/bin/sh\necho hi\nsleep 5 &\n").unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let p = Profile {
        name: "leaky".into(), access: Access::Subscription, wire: Wire::GenericCli, model: "m".into(), url: String::new(),
        key_env: String::new(), bin: script.to_string_lossy().into_owned(), args: vec![], login: vec![],
        auth_file: String::new(), hint: String::new(), status: vec![], auth_header: String::new(), token_cmd: vec![], model_path: String::new(), n_gpu_layers: 0, n_ctx: 0, unverified: false, reasoning_effort: None, max_output_tokens: None, vision: false,
    };
    let started = std::time::Instant::now();
    let reply = ProviderModel::new(p, Duration::from_secs(10)).complete(&user("hi"), &[], 5);
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(reply.unwrap().text, "hi");
    assert!(started.elapsed() < Duration::from_secs(4), "took {:?}", started.elapsed());
}
