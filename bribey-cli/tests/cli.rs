//! Binary-level tests: run the real `bribey` executable against a scripted local model.
//! No vendor is contacted. The model is a tiny HTTP server on 127.0.0.1 that answers in OpenAI chat format.
//! Checks are written in Rust (examples/check_file.rs), so nothing here needs a shell or Unix tools.

use std::collections::VecDeque;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::{Arc, Mutex};
use std::thread;

use serde_json::{json, Value};

const BUGGY: &str = "def add(a, b):\n    return a-b\n";
const FIXED_NEEDLE: &str = "a+b";

/// A fresh directory for one test, under cargo's per-test temporary target folder.
fn fresh_dir(tag: &str) -> PathBuf {
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("cli-{tag}-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create test dir");
    dir
}

/// The check helper, compiled once with rustc from examples/check_file.rs. Compiling it here, rather than relying
/// on cargo to build the example, means this test target works when run on its own.
fn check_helper() -> PathBuf {
    static BUILT: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();
    BUILT
        .get_or_init(|| {
            let out = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("check_file{}", std::env::consts::EXE_SUFFIX));
            let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("examples").join("check_file.rs");
            let status = Command::new("rustc")
                .args(["--edition", "2021", "-O"])
                .arg(&src)
                .arg("-o")
                .arg(&out)
                .status()
                .expect("run rustc for the check helper");
            assert!(status.success(), "building the check helper failed");
            out
        })
        .clone()
}

/// A mock model. Each chat request gets the next scripted action (as the model's text), or "finish" when the
/// script runs out. Every chat request body is recorded, so a test can count model calls.
struct Mock {
    url: String,
    chat_requests: Arc<Mutex<Vec<String>>>,
}

fn mock_model(actions: Vec<(&str, Value)>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let url = format!("http://{}/v1", listener.local_addr().expect("addr"));
    let chat_requests = Arc::new(Mutex::new(Vec::new()));
    let log = chat_requests.clone();
    let script: VecDeque<(String, Value)> = actions.into_iter().map(|(name, args)| (name.to_string(), args)).collect();
    let script = Arc::new(Mutex::new(script));
    thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let (method, body) = read_request(&mut stream);
            // A connection that sent no request (a client opening and closing a socket) gets no reply and uses no script.
            if method.is_empty() {
                continue;
            }
            let reply = if method == "GET" {
                json!({"data": [{"id": "mock"}]})
            } else if body.contains("\"content\":\"hi\"") {
                // The route's readiness probe (a one-word ping). Answer it without using up the script.
                json!({"choices": [{"index": 0, "finish_reason": "stop", "message": {"role": "assistant", "content": "ok"}}]})
            } else {
                log.lock().expect("log").push(body);
                let (name, args) = script.lock().expect("script").pop_front().unwrap_or(("finish".into(), json!({})));
                // The OpenAI wire reads actions from native tool calls, as a real server would send them.
                json!({
                    "choices": [{"index": 0, "finish_reason": "tool_calls", "message": {
                        "role": "assistant", "content": null,
                        "tool_calls": [{"id": "call_1", "type": "function", "function": {"name": name, "arguments": args.to_string()}}]
                    }}],
                    "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
                })
            };
            let text = reply.to_string();
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                text.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(text.as_bytes());
        }
    });
    Mock { url, chat_requests }
}

/// A mock that answers each chat request with the next assistant message, as written.
fn mock_messages(messages: Vec<Value>) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock");
    let url = format!("http://{}/v1", listener.local_addr().expect("addr"));
    let chat_requests = Arc::new(Mutex::new(Vec::new()));
    let log = chat_requests.clone();
    let mut script: VecDeque<Value> = messages.into();
    thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let (method, body) = read_request(&mut stream);
            if method.is_empty() {
                continue;
            }
            let reply = if method == "GET" {
                json!({"data": [{"id": "mock"}]})
            } else {
                log.lock().expect("log").push(body);
                let message = script.pop_front().unwrap_or_else(|| json!({"role": "assistant", "content": "done"}));
                json!({"choices": [{"index": 0, "finish_reason": "stop", "message": message}]})
            };
            let text = reply.to_string();
            let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{text}", text.len());
        }
    });
    Mock { url, chat_requests }
}

#[test]
fn native_calls_run_and_a_call_printed_as_text_is_never_the_answer() {
    let say = |content: &str| json!({"role": "assistant", "content": content});
    let call = |id: &str, name: &str, args: Value| json!({"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}});
    for bare in [
        r#"{"args":{"path":"todo-app.html","content":"..."}}"#,
        r#"{"args":{"command":"open","argv":["todo-app.html"]}}"#,
        r#"{"args":{"name":"brave browser todo-app.html"}}"#,
    ] {
        let project = fresh_dir("bare-project");
        let home = fresh_dir("bare-home");
        let mock = mock_messages(vec![say(bare), say(bare)]);
        let providers = configure(&home, &mock.url);
        let out = text(&bribey(&project, &home, &providers, &["ask", "--provider", "local", "make a todo app"]));
        assert!(out.contains("named no tool") && !out.contains("todo-app.html"), "{out}");
    }
    let project = fresh_dir("two-project");
    fs::write(project.join("a.txt"), "alpha").expect("write");
    let home = fresh_dir("two-home");
    let two = json!({"role": "assistant", "content": null, "tool_calls": [call("x1", "list", json!({})), call("x2", "read", json!({"path": "a.txt"}))]});
    let mock = mock_messages(vec![two]);
    let providers = configure(&home, &mock.url);
    let out = text(&bribey(&project, &home, &providers, &["ask", "--provider", "local", "look"]));
    let requests = mock.chat_requests.lock().expect("log");
    assert_eq!(requests.len(), 2, "{out}");
    let sent: Value = serde_json::from_str(&requests[1]).expect("json");
    let messages = sent["messages"].as_array().expect("messages");
    let ids: Vec<&str> = messages.iter().filter_map(|m| m["tool_call_id"].as_str()).collect();
    let calls: Vec<&str> = messages.iter().filter_map(|m| m["tool_calls"][0]["id"].as_str()).collect();
    assert!(ids.len() == 2 && ids == calls && requests[1].contains("alpha") && sent["tools"].is_array(), "{sent}");
    assert!(!messages.iter().any(|m| m["content"].as_str().is_some_and(|c| c.starts_with("{\"args\""))), "{sent}");
}

/// Reads one HTTP request: its method and its body (as text).
fn read_request(stream: &mut std::net::TcpStream) -> (String, String) {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 4096];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => return (String::new(), String::new()),
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).to_string();
    let method = head.split_whitespace().next().unwrap_or_default().to_string();
    // Header names are case-insensitive, and clients send them in their own case.
    let length = head
        .lines()
        .find_map(|l| {
            let (name, value) = l.split_once(':')?;
            name.trim().eq_ignore_ascii_case("content-length").then(|| value.trim().parse::<usize>().ok())?
        })
        .unwrap_or(0);
    while buf.len() < header_end + length {
        match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
        }
    }
    let end = (header_end + length).min(buf.len());
    (method, String::from_utf8_lossy(&buf[header_end..end]).to_string())
}

/// A BRIBEY_HOME and a providers file that point the `local` route at the mock.
fn configure(home: &Path, url: &str) -> PathBuf {
    let providers = home.join("providers.toml");
    fs::write(
        &providers,
        format!("[[provider]]\nname = \"local\"\naccess = \"local\"\nwire = \"openai\"\nmodel = \"mock\"\nurl = \"{url}\"\nhint = \"test\"\n"),
    )
    .expect("write providers");
    providers
}

fn bribey(cwd: &Path, home: &Path, providers: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_bribey"))
        .args(args)
        .current_dir(cwd)
        .env("BRIBEY_HOME", home)
        .env("BRIBEY_PROVIDERS", providers)
        .env_remove("BRIBEY_VAULT_PASSPHRASE")
        .output()
        .expect("run bribey")
}

/// The JSON report printed by `run`: from its opening `{` line to the closing `}` line. Warnings may follow it.
#[cfg(windows)]
fn json_object(report: &str) -> String {
    let lines: Vec<&str> = report.lines().collect();
    let start = lines.iter().position(|l| l.trim_end() == "{").expect("run prints a JSON report");
    let end = lines[start..].iter().position(|l| l.trim_end() == "}").map_or(lines.len() - 1, |i| start + i);
    lines[start..=end].join("\n")
}

fn text(out: &Output) -> String {
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

/// True when this host has no OS sandbox for checks (the refusal case). Reads the same line `doctor` prints.
fn host_has_no_sandbox(cwd: &Path, home: &Path, providers: &Path) -> bool {
    let out = bribey(cwd, home, providers, &["doctor"]);
    text(&out).contains("sandbox: none")
}

#[test]
fn doctor_reports_the_platform_and_a_writable_ledger_in_a_fresh_folder() {
    let project = fresh_dir("doctor-project");
    let home = fresh_dir("doctor-home");
    let providers = configure(&home, "http://127.0.0.1:9/v1");
    let out = bribey(&project, &home, &providers, &["doctor"]);
    let report = text(&out);
    assert!(report.lines().any(|l| l.starts_with("OK") && l.contains("bribey") && l.contains("version")), "{report}");
    assert!(report.lines().any(|l| l.contains("platform")), "{report}");
    assert!(report.lines().any(|l| l.starts_with("OK") && l.contains("ledger")), "ledger must be writable on a fresh folder:\n{report}");
    assert!(project.join("runs").join("ledger.jsonl").exists(), "doctor creates runs/ledger.jsonl");
}

#[test]
fn run_is_refused_without_a_sandbox_and_calls_no_model() {
    let project = fresh_dir("refuse-project");
    fs::create_dir_all(project.join("src")).expect("src");
    fs::write(project.join("src").join("calc.txt"), BUGGY).expect("write");
    let home = fresh_dir("refuse-home");
    let mock = mock_model(Vec::new());
    let providers = configure(&home, &mock.url);
    if !host_has_no_sandbox(&project, &home, &providers) {
        eprintln!("skipped: this host has an OS sandbox for checks, so there is no refusal to test");
        return;
    }
    // `doctor` probes the configured route, which is this mock: forget those probes before the run.
    mock.chat_requests.lock().expect("log").clear();
    let check = format!("{} src/calc.txt {FIXED_NEEDLE}", check_helper().display());
    let out = bribey(
        &project,
        &home,
        &providers,
        &["run", "--workspace", project.to_str().unwrap(), "--goal", "fix add", "--check", &check, "--allow", "src/calc.txt", "--provider", "local", "--max-steps", "3"],
    );
    let report = text(&out);
    assert!(!out.status.success(), "the run must exit non-zero:\n{report}");
    assert!(report.contains("refusing to run checks"), "{report}");
    let calls = mock.chat_requests.lock().expect("log").clone();
    assert_eq!(calls.len(), 0, "a refused run must not call the model; first bodies: {:?}", calls.iter().map(|b| b.chars().take(160).collect::<String>()).collect::<Vec<_>>());
    assert_eq!(fs::read_to_string(project.join("src").join("calc.txt")).unwrap(), BUGGY, "the project must be untouched");
}

#[cfg(windows)]
#[test]
fn run_applies_a_fix_and_undo_restores_the_original() {
    let project = fresh_dir("undo-project");
    fs::create_dir_all(project.join("src")).expect("src");
    fs::write(project.join("src").join("calc.txt"), BUGGY).expect("write");
    let home = fresh_dir("undo-home");
    let mock = mock_model(vec![
        ("edit", json!({"path": "src/calc.txt", "old": "a-b", "new": "a+b"})),
        ("finish", json!({})),
    ]);
    let providers = configure(&home, &mock.url);
    let check = format!("{} src/calc.txt {FIXED_NEEDLE}", check_helper().display());
    let run = bribey(
        &project,
        &home,
        &providers,
        &[
            "run", "--workspace", project.to_str().unwrap(), "--goal", "fix add", "--check", &check, "--allow", "src/calc.txt",
            "--provider", "local", "--max-steps", "6", "--allow-unsandboxed-checks", "--apply",
        ],
    );
    let report = text(&run);
    assert!(run.status.success(), "run failed:\n{report}");
    let result: Value = serde_json::from_str(&json_object(&report)).expect("parse run report");
    assert_eq!(result["outcome"], "DONE", "{report}");
    assert_eq!(result["applied"], true, "{report}");
    let run_id = result["run_id"].as_str().expect("run_id").to_string();
    assert!(fs::read_to_string(project.join("src").join("calc.txt")).unwrap().contains(FIXED_NEEDLE), "fix was not applied");

    let undo = bribey(&project, &home, &providers, &["undo", &run_id]);
    let undo_report = text(&undo);
    assert!(undo.status.success(), "undo failed:\n{undo_report}");
    assert!(undo_report.contains("restored"), "{undo_report}");
    assert_eq!(fs::read_to_string(project.join("src").join("calc.txt")).unwrap(), BUGGY, "undo must restore the original bytes");
}

#[test]
fn run_reads_from_every_allow_read_folder() {
    let project = fresh_dir("allow-read-project");
    fs::write(project.join("calc.txt"), BUGGY).expect("write");
    let (one, two) = (fresh_dir("allow-read-one"), fresh_dir("allow-read-two"));
    fs::write(one.join("n.txt"), "FIRSTBODY").expect("write");
    fs::write(two.join("n.txt"), "SECONDBODY").expect("write");
    let home = fresh_dir("allow-read-home");
    let mock = mock_model(vec![
        ("read", json!({"path": one.join("n.txt")})),
        ("read", json!({"path": two.join("n.txt")})),
        ("finish", json!({"status": "cannot", "message": "m"})),
    ]);
    let providers = configure(&home, &mock.url);
    let check = format!("{} calc.txt {FIXED_NEEDLE}", check_helper().display());
    let out = bribey(
        &project,
        &home,
        &providers,
        &[
            "run", "--workspace", project.to_str().unwrap(), "--goal", "g", "--check", &check, "--allow", "calc.txt",
            "--allow-read", one.to_str().unwrap(), "--allow-read", two.to_str().unwrap(),
            "--provider", "local", "--allow-unsandboxed-checks",
        ],
    );
    let calls = mock.chat_requests.lock().expect("log").clone();
    let last = calls.last().unwrap_or_else(|| panic!("no model call:\n{}", text(&out)));
    assert!(last.contains("FIRSTBODY") && last.contains("SECONDBODY"), "{last}");
}

#[test]
fn no_output_contains_a_secret_value() {
    let project = fresh_dir("secret-project");
    let home = fresh_dir("secret-home");
    let providers = configure(&home, "http://127.0.0.1:9/v1");
    let out = Command::new(env!("CARGO_BIN_EXE_bribey"))
        .args(["doctor"])
        .current_dir(&project)
        .env("BRIBEY_HOME", &home)
        .env("BRIBEY_PROVIDERS", &providers)
        .env("OPENAI_API_KEY", "sk-FAKE-0123456789abcdefghijklmnop")
        .output()
        .expect("run doctor");
    assert!(!text(&out).contains("sk-FAKE"), "a key value must never be printed");
}
