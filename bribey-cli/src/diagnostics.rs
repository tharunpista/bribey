//! `bribey doctor` checks the setup. `bribey stats` totals every attempt in the ledger, failed ones included.

use std::collections::BTreeMap;
use std::net::{TcpStream, ToSocketAddrs};
use std::path::PathBuf;
use std::time::Duration;

use bribey_harness::skills;
use bribey_providers::default_profiles;
use serde_json::{json, Value};

/// The file `bin` runs as. Windows also finds `.cmd` shims (npm's `codex.cmd`) and, for `python3`, `python`, as checks do.
fn resolve_bin(bin: &str) -> Option<PathBuf> {
    let found = bribey_providers::program::resolve(bin);
    if found.is_some() || !cfg!(windows) || bin != "python3" {
        return found;
    }
    bribey_providers::program::resolve("python")
}

fn line(status: &str, what: &str, detail: &str) {
    println!("{status:5} {what:20} {detail}");
}

/// Prints one line per check. Returns an error if any check is a hard failure.
pub fn doctor() -> Result<(), String> {
    let mut failures = 0;
    line("OK", "bribey", &format!("version {}", env!("CARGO_PKG_VERSION")));
    let mode = bribey_harness::verify::sandbox_mode();
    line(if mode == "none" { "WARN" } else { "OK" }, "platform", &bribey_harness::verify::platform_line(mode));
    match bribey_harness::winshell::status() {
        Some(Ok(notice)) => line("WARN", "shell", &format!("{notice}; the shell itself can read any file you can, secret files too")),
        Some(Err(e)) => {
            failures += 1;
            line("FAIL", "shell", &e);
        }
        None => {}
    }
    for bin in ["python3", "git", "claude", "codex"] {
        if let Some(path) = resolve_bin(bin) {
            let shown = if cfg!(windows) { format!(" ({})", path.display()) } else { String::new() };
            line("OK", bin, &format!("on PATH{shown}"));
        } else {
            line("WARN", bin, "not on PATH (only needed for checks or the subscription providers)");
        }
    }
    #[cfg(target_os = "linux")]
    if bribey_providers::direct::available() {
        if bribey_providers::direct::gpu_available() {
            line("OK", "local GPU", "llama.cpp detected a GPU. Actual offload is checked at model load.");
        } else if std::path::Path::new("/proc/driver/nvidia/gpus").exists() && !std::path::Path::new("/dev/nvidiactl").exists() {
            line("WARN", "local GPU", "NVIDIA driver information visible but /dev/nvidiactl missing. Run Bribey with GPU device access.");
        } else {
            line("WARN", "local GPU", "llama.cpp found no GPU. Check driver access and CUDA runtime libraries.");
        }
    }
    match std::net::TcpListener::bind(("127.0.0.1", 0)) {
        Ok(_) => line("OK", "loopback", "TCP bind allowed. External access is unverified."),
        Err(e) => line("WARN", "loopback", &format!("cannot bind local TCP socket ({e})")),
    }
    match bribey_harness::search::status() {
        Ok(detail) => line("OK", "web search", &detail),
        Err(detail) => line("WARN", "web search", &detail),
    }
    for p in default_profiles() {
        match p.ready() {
            Ok(why) => line("OK", &format!("provider {}", p.name), &why),
            Err(why) => line("WARN", &format!("provider {}", p.name), &why),
        }
    }
    if let Some(addr) = default_profiles().iter().find(|p| p.name == "local").map(|p| p.url.clone()) {
        let host = addr.trim_start_matches("http://").split('/').next().unwrap_or("").to_string();
        let reachable = host
            .to_socket_addrs()
            .ok()
            .and_then(|mut a| a.next())
            .map(|sa| TcpStream::connect_timeout(&sa, Duration::from_millis(800)).is_ok())
            .unwrap_or(false);
        if reachable {
            line("OK", "local model", &format!("answering at {host}"));
        } else {
            line("WARN", "local model", &format!("nothing listening at {host}"));
        }
    }
    match skills::load_dir(&PathBuf::from("skills")) {
        Ok(list) => line("OK", "skills", &format!("{} loaded from ./skills", list.len())),
        Err(e) => {
            failures += 1;
            line("FAIL", "skills", &e);
        }
    }
    plugins();
    match bribey_harness::hooks::load(&PathBuf::from("."), bribey_harness::permission::home().as_deref()) {
        Ok(h) => match &h.untrusted {
            Some(why) => line("WARN", "hooks", why),
            None => line("OK", "hooks", if h.is_empty() { "none" } else { "configured" }),
        },
        Err(e) => {
            failures += 1;
            line("FAIL", "hooks", &e);
        }
    }
    let ledger = PathBuf::from("runs/ledger.jsonl");
    // runs/ is created on first use; a fresh folder must not fail the check for lacking it.
    let opened = std::fs::create_dir_all("runs").and_then(|()| std::fs::OpenOptions::new().create(true).append(true).open(&ledger));
    match opened {
        Ok(_) => line("OK", "ledger", &format!("writable: {}", ledger.display())),
        Err(e) => {
            failures += 1;
            line("FAIL", "ledger", &e.to_string());
        }
    }
    if failures > 0 {
        Err(format!("{failures} check(s) failed"))
    } else {
        Ok(())
    }
}

/// The plugins of this folder and the user: loaded, waiting for trust, or broken.
fn plugins() {
    let found = bribey_harness::plugins::load(&PathBuf::from("."), bribey_harness::permission::home().as_deref());
    for p in &found.loaded {
        let tools: Vec<&str> = p.tools.iter().map(|t| t.spec.name.as_str()).collect();
        line("OK", &format!("plugin {}", p.name), &format!("{} loaded, tools: {}", p.version, tools.join(", ")));
    }
    for p in &found.untrusted {
        let runs: Vec<String> = p.tools.iter().map(|t| format!("{} runs {:?}", t.spec.name, t.command)).collect();
        line("WARN", &format!("plugin {}", p.name), &format!("untrusted, not loaded; {}", runs.join("; ")));
        let how = if found.trust_tracked {
            "git tracks .bribey/plugins-trusted, so it is ignored; untrack it, then list".to_string()
        } else {
            "to trust it, add to .bribey/plugins-trusted the line".to_string()
        };
        line("", "", &format!("{how}: {} {}", p.name, p.hash));
    }
    for (dir, why) in &found.invalid {
        line("WARN", "plugin", &format!("{}: {}", dir.display(), why.replace('\n', " ")));
    }
    if found.loaded.is_empty() && found.untrusted.is_empty() && found.invalid.is_empty() {
        line("OK", "plugins", "none");
    }
}

#[derive(Default)]
struct Attempt {
    outcome: String,
    provider: String,
    tokens_in: u64,
    tokens_out: u64,
    unreported: bool,
    identity: Value,
}

#[derive(Default)]
struct Totals {
    attempts: u64,
    accepted: u64,
    tokens_in: u64,
    tokens_out: u64,
    identity: Value,
}

/// Totals over every run in the ledger, per provider. Failed and blocked attempts are counted, not dropped.
pub fn stats(args: &[String]) -> Result<(), String> {
    let path = match args {
        [flag, file] if flag == "--ledger" => PathBuf::from(file),
        [] => PathBuf::from("runs/ledger.jsonl"),
        _ => return Err("usage: bribey stats [--ledger FILE]".into()),
    };
    let text = std::fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let mut runs: BTreeMap<String, Attempt> = BTreeMap::new();
    // Lines written before run ids existed have no "run" field. Each "kernel" or "blocked" event starts a new
    // attempt for them, and the "finished" event that follows belongs to that attempt.
    let mut legacy_key = String::new();
    for (n, line) in text.lines().enumerate() {
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        let run = match v["run"].as_str() {
            Some(r) => r.to_string(),
            None => {
                if matches!(v["event"].as_str(), Some("kernel") | Some("blocked")) {
                    legacy_key = format!("legacy-{n}");
                }
                legacy_key.clone()
            }
        };
        let a = runs.entry(run).or_default();
        if let Some(p) = v["provider"].as_str() {
            a.provider = p.to_string();
        }
        match v["event"].as_str() {
            Some("kernel") => {
                a.tokens_in += v["prompt_tokens"].as_u64().unwrap_or(0);
                a.tokens_out += v["completion_tokens"].as_u64().unwrap_or(0);
                a.unreported |= v["tokens_unreported_calls"].as_u64().unwrap_or(0) > 0;
            }
            Some("blocked") => a.outcome = "BLOCKED".into(),
            Some("finished") => {
                a.outcome = v["outcome"].as_str().unwrap_or("").to_string();
                if !v["identity"].is_null() {
                    a.identity = v["identity"].clone();
                }
            }
            _ => {}
        }
    }
    let mut by_provider: BTreeMap<String, Totals> = BTreeMap::new();
    for a in runs.values() {
        let name = if a.provider.is_empty() { "unknown".to_string() } else { a.provider.clone() };
        let t = by_provider.entry(name).or_default();
        t.attempts += 1;
        t.accepted += u64::from(a.outcome == "DONE" || a.outcome == "ALREADY_SATISFIED");
        t.tokens_in += a.tokens_in;
        t.tokens_out += a.tokens_out;
        if !a.identity.is_null() {
            t.identity = a.identity.clone();
        }
    }
    let attempts = runs.len() as u64;
    let accepted: u64 = by_provider.values().map(|t| t.accepted).sum();
    let total_in: u64 = by_provider.values().map(|t| t.tokens_in).sum();
    let total_out: u64 = by_provider.values().map(|t| t.tokens_out).sum();
    let unreported = runs.values().filter(|a| a.unreported).count();
    let providers: Value = by_provider
        .iter()
        .map(|(name, t)| {
            let per_accepted = (t.tokens_in + t.tokens_out).checked_div(t.accepted);
            (
                name.clone(),
                json!({
                    "attempts": t.attempts,
                    "accepted": t.accepted,
                    "failed_or_blocked": t.attempts - t.accepted,
                    "tokens_in": t.tokens_in,
                    "tokens_out": t.tokens_out,
                    "tokens_per_accepted_outcome": per_accepted,
                    "identity": t.identity,
                }),
            )
        })
        .collect::<serde_json::Map<String, Value>>()
        .into();
    let summary = json!({
        "ledger": path.display().to_string(),
        "attempts": attempts,
        "accepted": accepted,
        "failed_or_blocked": attempts - accepted,
        "success_rate": if attempts > 0 { accepted as f64 / attempts as f64 } else { 0.0 },
        "tokens_in_all_attempts": total_in,
        "tokens_out_all_attempts": total_out,
        "runs_with_unreported_tokens": unreported,
        "by_provider": providers,
        "note": "every attempt is counted, including failures; cached tokens are not separated for local runs",
    });
    println!("{}", serde_json::to_string_pretty(&summary).map_err(|e| e.to_string())?);
    Ok(())
}
