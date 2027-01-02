//! bribey-providers: the I/O layer. Implements `bribey_core::Model` for three access kinds:
//!   api          key from an environment variable, HTTPS (OpenAI-style or Anthropic-style)
//!   local        OpenAI-compatible loopback server (llama.cpp, Ollama, LM Studio)
//!   subscription a signed-in CLI (`claude -p`, `codex exec`, or any catalog CLI)
//! Response parsing is pure and tested without network access. Every HTTP call and every CLI call is bounded by a timeout.

use std::io::{Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream, ToSocketAddrs};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bribey_core::{Message, Model, ModelError, Reply, Role, ToolCall, ToolSpec};

pub mod asr;
pub mod catalog;
pub mod direct;
pub mod embed;
pub mod image;
pub mod keys;
pub mod probe;
pub mod secret_scan;
pub mod program;
pub mod route;
pub use route::auto_lead;
use serde_json::{json, Value};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Access {
    Api,
    Local,
    Subscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Wire {
    OpenAi,
    Anthropic,
    ClaudeCli,
    CodexCli,
    /// Any CLI described in the catalog: `bin` with `args`, `{prompt}` replaced by the conversation.
    GenericCli,
    /// A GGUF file loaded in-process by llama.cpp (see `direct`). No server process.
    Gguf,
}

#[derive(Debug, Clone)]
pub struct Profile {
    pub name: String,
    pub access: Access,
    pub wire: Wire,
    pub model: String,
    pub url: String,
    pub key_env: String,
    /// "bearer" (default) sends `Authorization: Bearer KEY`; "api-key" sends `api-key: KEY` (Azure OpenAI).
    pub auth_header: String,
    /// Gguf routes: the model file, how many layers go to the GPU, and the context length.
    pub model_path: String,
    pub n_gpu_layers: i32,
    pub n_ctx: i32,
    /// argv that prints a short-lived bearer token on stdout (for example `gcloud auth print-access-token`).
    pub token_cmd: Vec<String>,
    /// CLI routes only.
    pub bin: String,
    pub args: Vec<String>,
    /// The command that signs in, as argv. Empty when the vendor's own sign-in is used or none is known.
    pub login: Vec<String>,
    /// A file whose presence shows a sign-in happened. Its contents are never read.
    pub auth_file: String,
    /// argv of a read-only sign-in status check; exit 0 means signed in. Empty when there is none.
    pub status: Vec<String>,
    pub hint: String,
    /// True when the route's endpoint or flags are not confirmed on this machine. Such a route is never reported ready.
    pub unverified: bool,
    /// OpenAI-style wire only: sent as `reasoning_effort` when set.
    pub reasoning_effort: Option<String>,
    /// Upper bound on output tokens for this route. The caller's budget still applies when smaller.
    pub max_output_tokens: Option<u32>,
    /// The endpoint takes images. Off unless the catalog says so.
    pub vision: bool,
}

pub use bribey_core::model::{classify_status, classify_transport, ErrorKind};

/// An attempt's failure, kept with its category until it leaves the provider layer as a ModelError.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Failure {
    pub kind: ErrorKind,
    pub msg: String,
}

impl Failure {
    fn new(kind: ErrorKind, msg: impl Into<String>) -> Self {
        Self { kind, msg: msg.into() }
    }
    fn other(msg: impl Into<String>) -> Self {
        Self::new(ErrorKind::Other, msg)
    }
}

impl From<Failure> for ModelError {
    fn from(f: Failure) -> Self {
        ModelError::new(f.kind, f.msg)
    }
}

/// Retry policy for model calls. `sleep` is injected so tests run without waiting.
#[derive(Debug, Clone, Copy)]
pub struct Retry {
    pub attempts: u32,
    pub base: Duration,
    pub sleep: fn(Duration),
}

impl Default for Retry {
    fn default() -> Self {
        Self { attempts: 3, base: Duration::from_secs(1), sleep: std::thread::sleep }
    }
}

impl Profile {
    /// Whether an image can reach the model: only the two HTTP wires can carry one.
    pub fn accepts_images(&self) -> bool {
        self.vision && matches!(self.wire, Wire::OpenAi | Wire::Anthropic)
    }

    /// What a call itself needs. A local server is only connected to: its answer to the call says the rest, and asking
    /// for its model list before every call would cost a request.
    fn callable(&self) -> Result<(), String> {
        if !self.unverified && self.access == Access::Local && self.wire != Wire::Gguf {
            return reachable(&self.url);
        }
        self.ready().map(|_| ())
    }

    /// Presence check only. The one network use is a local route: a TCP connect and its model list.
    pub fn ready(&self) -> Result<String, String> {
        if self.unverified {
            return Err(format!("`{}` is not verified on this machine; see the hint for the next step", self.name));
        }
        match self.access {
            Access::Api if !self.token_cmd.is_empty() => {
                token_from_cmd(&self.token_cmd).map(|_| format!("token from `{}`", self.token_cmd.join(" ")))
            }
            Access::Api => {
                if keys::available(&self.key_env) {
                    Ok("key available (environment or vault)".into())
                } else {
                    Err(format!("no key: run `bribey key set {}` (or export {})", self.key_env, self.key_env))
                }
            }
            Access::Local if self.wire == Wire::Gguf => self.gguf_ready(),
            // Another web server on the port accepts connections too: a model server lists its models.
            Access::Local => reachable(&self.url).and_then(|_| match self.list_models() {
                Ok(ids) if !ids.is_empty() => Ok(format!("local server answers at {}", self.url)),
                _ => Err(format!("{} answers but lists no models: it is not a model server, or none is loaded", self.url)),
            }),
            Access::Subscription => match self.wire {
                Wire::ClaudeCli | Wire::CodexCli => self.signed_in(),
                _ => self.generic_ready(),
            },
        }
    }
}

/// The server's host and port accept a connection now. A cheap first check: `ready` then asks for the model list.
fn reachable(url: &str) -> Result<(), String> {
    let hostport = url.split("://").nth(1).unwrap_or(url).split('/').next().unwrap_or("");
    let addr = hostport
        .to_socket_addrs()
        .ok()
        .and_then(|mut a| a.next())
        .ok_or_else(|| format!("cannot resolve {hostport}"))?;
    TcpStream::connect_timeout(&addr, Duration::from_millis(800))
        .map(|_| ())
        .map_err(|_| format!("no server answers at {hostport}; start it, then run setup again"))
}

/// Appends a path to an endpoint URL. A query string on the base (Azure's `?api-version=`) stays at the end.
pub fn endpoint(url: &str, path: &str) -> String {
    match url.split_once('?') {
        Some((base, query)) => format!("{}{}?{}", base.trim_end_matches('/'), path, query),
        None => format!("{}{}", url.trim_end_matches('/'), path),
    }
}

/// Runs a token command and returns its trimmed stdout. A failure is a readable reason, never an empty token.
/// HTTP agent that never follows redirects, so a key is never resent to another host.
fn no_redirects() -> ureq::Agent {
    ureq::AgentBuilder::new().redirects(0).build()
}

/// Replaces every header value sent with the key in `text`, so an error message never shows a key.
pub fn redact(text: &str, sent: &[(&str, String)]) -> String {
    let mut out = text.to_string();
    for (_, v) in sent {
        if v.len() >= 6 {
            out = out.replace(v.as_str(), "[redacted]");
        }
    }
    out
}

/// Children never inherit the vault passphrase or any API key from the environment: a model-written
/// program run by a child could otherwise read them from /proc.
pub fn scrub_env(cmd: &mut Command) {
    cmd.env_remove("BRIBEY_VAULT_PASSPHRASE");
    for p in default_profiles() {
        if !p.key_env.is_empty() {
            cmd.env_remove(&p.key_env);
        }
    }
}

/// A credential command that runs longer than this is killed and reported as failed.
const TOKEN_TIMEOUT: Duration = Duration::from_secs(20);

pub fn token_from_cmd(argv: &[String]) -> Result<String, String> {
    let (bin, args) = argv.split_first().ok_or("empty token command")?;
    let bin = catalog::expand_home(bin).display().to_string();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let out = run_bounded(&bin, &args, "", TOKEN_TIMEOUT, None).map_err(|f| f.msg)?;
    let token = out.stdout.trim().to_string();
    if !out.ok || token.is_empty() {
        let detail = out.stderr.trim();
        let detail = if detail.is_empty() { String::new() } else { format!(": {}", detail.chars().take(200).collect::<String>()) };
        return Err(format!("`{}` gave no token (run its sign-in first){detail}", argv.join(" ")));
    }
    Ok(token)
}

impl Profile {
    /// Headers that authenticate an API request. Keys are read from the environment at call time and never stored.
    pub fn auth_headers(&self) -> Result<Vec<(&'static str, String)>, ModelError> {
        if !self.token_cmd.is_empty() {
            let t = token_from_cmd(&self.token_cmd).map_err(ModelError::other)?;
            return Ok(vec![("Authorization", format!("Bearer {t}"))]);
        }
        if self.key_env.is_empty() {
            return Ok(vec![]);
        }
        let key = keys::lookup_secret(&self.key_env).ok_or_else(|| ModelError::other(format!("no key for {}: {}", self.key_env, keys::missing_hint(&self.key_env))))?;
        if self.wire == Wire::Anthropic {
            Ok(vec![("x-api-key", key.expose().to_string())])
        } else if self.auth_header == "api-key" {
            Ok(vec![("api-key", key.expose().to_string())])
        } else {
            Ok(vec![("Authorization", format!("Bearer {}", key.expose()))])
        }
    }

    /// The model picked for a CLI route; None for the CLI's own default. A leading `-` would read as a flag.
    pub fn chosen_model(&self) -> Option<&str> {
        Some(self.model.as_str()).filter(|m| !m.is_empty() && !m.ends_with("-cli-default") && !m.starts_with('-'))
    }

    /// The model name to print for this route. A CLI default is a placeholder, not a model.
    pub fn model_label(&self) -> &str {
        if self.access == Access::Subscription && self.chosen_model().is_none() { "CLI default (not pinned)" } else { &self.model }
    }

    /// The model this route's request names; None when no model flag is sent.
    fn requested(&self) -> Option<&str> {
        match self.wire {
            _ if self.access == Access::Local => Some(&self.model),
            Wire::GenericCli if !self.is_agy() => None,
            _ => self.chosen_model(),
        }
    }

    /// "requested X, served by Y", with the mismatch marked. Y is only ever what the reply reported.
    pub fn served_line(&self, served_by: Option<&str>) -> String {
        let asked = self.requested();
        let label = asked.unwrap_or("CLI default (not pinned)");
        // `model = name` is the catalog's placeholder for "whatever the local server loaded".
        let asked = asked.filter(|a| !(self.access == Access::Local && *a == self.name));
        // A GGUF route adds where the weights run after the model's name.
        let name = |s: &str| if self.wire == Wire::Gguf { s.split(" on ").next().unwrap_or(s).to_string() } else { s.to_string() };
        match served_by {
            Some(s) if asked.is_some_and(|a| !same_model(self.wire, a, &name(s))) => format!("requested {label}, served by {s} (mismatch)"),
            Some(s) => format!("requested {label}, served by {s}"),
            None => format!("requested {label}, served by: not reported by {}", self.name),
        }
    }

    /// The models a signed-in subscription CLI offers. Claude has no list command, so its aliases are returned.
    pub fn subscription_models(&self) -> Result<Vec<String>, String> {
        let list = |args: &[&str]| -> Result<String, String> {
            let bin = self.cli();
            let out = run_bounded(&bin, args, "", LIST_TIMEOUT, None).map_err(|f| f.msg)?;
            // stderr is not echoed: a CLI may name the signed-in account there.
            if out.ok { Ok(out.stdout) } else { Err(format!("`{bin}` could not list models ({})", out.status)) }
        };
        match self.wire {
            Wire::ClaudeCli => Ok(["fable", "opus", "sonnet"].map(String::from).to_vec()),
            Wire::CodexCli => parse_codex_models(&list(&["debug", "models"])?),
            _ if self.is_agy() => parse_agy_models(&list(&["models"])?),
            _ => Err(format!("{} has no known model list", self.name)),
        }
    }

    fn is_agy(&self) -> bool {
        self.wire == Wire::GenericCli && std::path::Path::new(&self.bin).file_name().is_some_and(|n| n == "agy")
    }

    /// The program a subscription route runs: `bin` from the catalog, else the vendor's usual name.
    fn cli(&self) -> String {
        match self.wire {
            Wire::ClaudeCli if self.bin.is_empty() => "claude".into(),
            Wire::CodexCli if self.bin.is_empty() => "codex".into(),
            _ => self.bin_path(),
        }
    }

    /// The CLI command that signs a subscription route in. None for routes that sign in by key or by starting a server.
    pub fn login_command(&self) -> Option<(String, Vec<String>)> {
        if self.access != Access::Subscription {
            return None;
        }
        match self.wire {
            Wire::ClaudeCli => Some(("claude".into(), vec!["auth".into(), "login".into()])),
            Wire::CodexCli => Some(("codex".into(), vec!["login".into()])),
            _ => self.login.split_first().map(|(bin, rest)| (catalog::expand_home(bin).to_string_lossy().to_string(), rest.to_vec())),
        }
    }

    /// The binary to run. A bin that starts with `~/` is resolved against the home directory, so a catalog entry can name
    /// a tool that is not on PATH.
    fn gguf_ready(&self) -> Result<String, String> {
        if self.model_path.is_empty() {
            return Err("no model file set; add model_path to this route in providers.toml".into());
        }
        let path = catalog::expand_home(&self.model_path);
        if !path.is_file() {
            return Err(format!("model file not found: {}", path.display()));
        }
        if !direct::available() {
            return Err("this build has no in-process local runtime (llama.cpp was not found when Bribey was built)".into());
        }
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
        Ok(format!("{name}, loaded in-process"))
    }

    pub fn bin_path(&self) -> String {
        catalog::expand_home(&self.bin).to_string_lossy().to_string()
    }

    fn bin_exists(&self) -> bool {
        if self.bin.starts_with("~/") || self.bin.starts_with('/') {
            return catalog::expand_home(&self.bin).is_file();
        }
        on_path(&self.bin)
    }

    /// Generic CLI routes are ready when the CLI is installed and its sign-in file exists.
    fn generic_ready(&self) -> Result<String, String> {
        if !self.bin_exists() {
            return Err(format!("`{}` is not on PATH", self.bin));
        }
        if !self.status.is_empty() {
            return match run_bounded_argv(&self.status, Duration::from_secs(10)) {
                Ok(true) => Ok(format!("signed in (`{}` reports it)", self.status.join(" "))),
                Ok(false) => Err(format!("`{}` is installed but not signed in", self.bin)),
                Err(e) => Err(format!("sign-in check failed: {e}")),
            };
        }
        if !self.auth_file.is_empty() && !catalog::expand_home(&self.auth_file).exists() {
            return Err(format!("`{}` is installed but not signed in", self.bin));
        }
        Ok(format!("uses the `{}` CLI", self.bin))
    }

    /// Subscription routes are ready only when their CLI is installed and reports a signed-in account.
    pub fn signed_in(&self) -> Result<String, String> {
        let args: &[&str] = if self.wire == Wire::ClaudeCli { &["auth", "status"] } else { &["login", "status"] };
        let bin = self.cli();
        if !(on_path(&bin) || std::path::Path::new(&bin).is_file()) {
            return Err(format!("`{bin}` is not on PATH"));
        }
        let out = run_bounded(&bin, args, "", STATUS_TIMEOUT, None).map_err(|f| f.msg)?;
        if login_ok(self.wire, out.ok, &out.stdout, &out.stderr) {
            Ok(format!("signed in to the `{bin}` CLI"))
        } else {
            Err(format!("`{bin}` is installed but not signed in"))
        }
    }

    /// Model ids the route offers right now. Local and API routes are asked; subscription routes return the configured name.
    pub fn list_models(&self) -> Result<Vec<String>, String> {
        if self.access == Access::Subscription {
            return Ok(vec![self.model.clone()]);
        }
        let mut url = endpoint(&self.url, "/models");
        // Anthropic returns 20 per page unless asked. shortcut: one page of up to 1000, follow `has_more` if ever exceeded.
        if self.wire == Wire::Anthropic {
            url.push_str(if url.contains('?') { "&limit=1000" } else { "?limit=1000" });
        }
        let mut req = no_redirects().get(&url).timeout(if self.access == Access::Local { LOCAL_LIST_TIMEOUT } else { LIST_TIMEOUT });
        let mut sent: Vec<(&str, String)> = Vec::new();
        if self.access == Access::Api {
            for (k, v) in self.auth_headers().map_err(|e| e.message)? {
                req = req.set(k, &v);
                sent.push((k, v));
            }
            if self.wire == Wire::Anthropic {
                req = req.set("anthropic-version", "2023-06-01");
            }
        }
        let body: Value = req.call().map_err(|e| redact(&e.to_string(), &sent))?.into_json().map_err(|e| e.to_string())?;
        // OpenAI and Anthropic style: {"data":[{"id":..}]}; llama-server style: {"models":[{"model":..}]}.
        let ids = body["data"].as_array().map(|a| a.iter().filter_map(|m| m["id"].as_str()).map(String::from).collect::<Vec<_>>())
            .or_else(|| body["models"].as_array().map(|a| a.iter().filter_map(|m| m["model"].as_str()).map(String::from).collect()))
            .unwrap_or_default();
        Ok(ids)
    }

    /// The step a user takes to make this profile ready. Shown by `setup` when `ready` fails.
    pub fn sign_in_hint(&self) -> String {
        if !self.hint.is_empty() {
            return self.hint.clone();
        }
        match self.access {
            Access::Api => format!("run `bribey key set {}` and paste the key when asked (it is stored encrypted)", self.key_env),
            Access::Local => format!("start a local OpenAI-compatible server at {} (for example llama-server --port 8080 -m MODEL.gguf)", self.url),
            Access::Subscription if self.wire == Wire::ClaudeCli => "install Claude Code, run `claude` once and sign in with /login".into(),
            Access::Subscription => "run `codex login` and choose ChatGPT sign-in".into(),
        }
    }
}

/// The same model: equal, or the served id only adds a date or version digits. A Claude CLI alias ("sonnet") is one
/// segment of the served id. `[1m]` is a context-size suffix, not part of the name.
fn same_model(wire: Wire, asked: &str, served: &str) -> bool {
    let plain = |m: &str| m.split('[').next().unwrap_or_default().to_ascii_lowercase();
    let (asked, served) = (plain(asked), plain(served));
    let dated = served.strip_prefix(&asked).and_then(|r| r.strip_prefix('-')).is_some_and(|r| r.bytes().all(|b| b.is_ascii_digit() || b == b'-'));
    asked == served || dated || (wire == Wire::ClaudeCli && !asked.contains('-') && served.split('-').any(|part| part == asked))
}

/// `codex debug models`: the slugs the CLI itself shows in its picker.
fn parse_codex_models(text: &str) -> Result<Vec<String>, String> {
    let v: Value = serde_json::from_str(text).map_err(|_| "codex model list was not JSON".to_string())?;
    let models = v["models"].as_array().ok_or("codex model list has no `models`")?;
    Ok(models.iter().filter(|m| m["visibility"] == "list").filter_map(|m| m["slug"].as_str()).map(String::from).collect())
}

/// `agy models`: `id<TAB>name` lines. Anything else (the "Fetching..." banner) is skipped.
fn parse_agy_models(text: &str) -> Result<Vec<String>, String> {
    let ids: Vec<String> = text.lines().filter_map(|l| l.split_once('\t')).map(|(id, _)| id.trim().to_string()).filter(|id| !id.is_empty()).collect();
    if ids.is_empty() { Err("agy listed no models".into()) } else { Ok(ids) }
}

/// One signed-in vendor CLI as `/models` shows it.
#[derive(Debug)]
pub struct Vendor {
    pub profile: Profile,
    pub signed_in: bool,
    /// Model ids, or why there are none.
    pub models: Result<Vec<String>, String>,
}

/// Claude, Codex and Antigravity: sign-in state and models. Vendors are asked in parallel; every call has a timeout.
pub fn subscription_vendors(profiles: &[Profile]) -> Vec<Vendor> {
    let known = |p: &&Profile| p.access == Access::Subscription && !p.unverified && (matches!(p.wire, Wire::ClaudeCli | Wire::CodexCli) || p.is_agy());
    std::thread::scope(|s| {
        let jobs: Vec<_> = profiles
            .iter()
            .filter(known)
            .map(|p| {
                s.spawn(move || {
                    let state = p.ready();
                    let signed_in = state.is_ok();
                    Vendor { profile: p.clone(), signed_in, models: state.and_then(|_| p.subscription_models()) }
                })
            })
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    })
}

/// Reads a CLI's sign-in report. Claude prints JSON on stdout; Codex prints its status on stderr or stdout.
fn login_ok(wire: Wire, success: bool, stdout: &str, stderr: &str) -> bool {
    if wire == Wire::ClaudeCli {
        return serde_json::from_str::<Value>(stdout).ok().and_then(|v| v["loggedIn"].as_bool()).unwrap_or(false);
    }
    let text = format!("{stdout}\n{stderr}").to_lowercase();
    success && text.contains("logged in") && !text.contains("not logged in")
}

/// Runs a status argv with a timeout and reports whether it exited 0. Output is discarded.
fn run_bounded_argv(argv: &[String], timeout: Duration) -> Result<bool, String> {
    let (bin, args) = argv.split_first().ok_or("empty status command")?;
    let bin_path = catalog::expand_home(bin);
    let bin = bin_path.display().to_string();
    let mut command = Command::new(program::spawn_name(&bin));
    scrub_env(&mut command);
    command.current_dir(empty_dir().map_err(|e| e.to_string())?);
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("cannot run {bin}: {e}"))?;
    let started = std::time::Instant::now();
    loop {
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            return Ok(status.success());
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(format!("{bin} did not answer within {}s", timeout.as_secs()));
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn on_path(bin: &str) -> bool {
    program::resolve(bin).is_some()
}

pub fn default_profiles() -> Vec<Profile> {
    match catalog::load() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("providers.toml: {e}; using the built-in catalog");
            catalog::builtin()
        }
    }
}

/// Turn a provider reply into text + counts. Missing usage stays `None`.
/// A reply with a tool call may have `"content": null`; that is text "".
/// Ends a reply that the length limit cut short.
pub const CUT: &str = "\n[cut off: the reply hit the length limit]";

/// A reply the server cut short says so.
fn marked(text: &str, cut: bool) -> String {
    // The space at a cut belongs to what comes next.
    if cut { format!("{}{CUT}", text.trim_start()) } else { text.trim().to_string() }
}

pub fn parse_openai(d: &Value) -> Result<Reply, ModelError> {
    let tool_call = parse_tool_call(d);
    let text = match d["choices"][0]["message"]["content"].as_str() {
        Some(t) => t,
        None if tool_call.is_some() || d["choices"][0]["finish_reason"] == "length" => "",
        None if d["choices"][0]["message"].is_object() => return Err(ModelError::new(ErrorKind::Empty, "the model sent an empty reply")),
        None => return Err(ModelError::other(format!("unexpected reply: {}", short(d)))),
    };
    Ok(Reply {
        text: marked(text, d["choices"][0]["finish_reason"] == "length"),
        tool_call,
        cached_prompt_tokens: None,
        prompt_tokens: d["usage"]["prompt_tokens"].as_u64(),
        completion_tokens: d["usage"]["completion_tokens"].as_u64(),
        cost_usd: None,
    })
}

/// Anthropic reply: the first `tool_use` block, if any.
pub fn parse_anthropic_tool(d: &Value) -> Option<ToolCall> {
    anthropic_calls(d).next()
}

fn anthropic_calls(d: &Value) -> impl Iterator<Item = ToolCall> + '_ {
    d["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use").filter_map(|b| {
        Some(ToolCall { name: b["name"].as_str()?.to_string(), args: b.get("input").cloned().unwrap_or_else(|| json!({})) })
    })
}

/// Anthropic tool schema: `input_schema` instead of OpenAI's `parameters`.
pub fn anthropic_tools(tools: &[ToolSpec]) -> Value {
    Value::Array(
        tools
            .iter()
            .map(|t| json!({"name": t.name, "description": t.description, "input_schema": t.schema}))
            .collect(),
    )
}

pub fn parse_anthropic(d: &Value) -> Result<Reply, ModelError> {
    let blocks = d["content"].as_array().ok_or_else(|| ModelError::other(format!("unexpected reply: {}", short(d))))?;
    let text: String = blocks
        .iter()
        .filter(|b| b["type"] == "text")
        .filter_map(|b| b["text"].as_str())
        .collect();
    Ok(Reply {
        text: marked(&text, d["stop_reason"] == "max_tokens"),
        tool_call: parse_anthropic_tool(d),
        cached_prompt_tokens: None,
        prompt_tokens: d["usage"]["input_tokens"].as_u64(),
        completion_tokens: d["usage"]["output_tokens"].as_u64(),
        cost_usd: None,
    })
}

/// `claude -p --output-format json`. Fresh input (new tokens plus cache writes) is the prompt cost.
/// Cache reads are reported separately: they are real but cheap, and the CLI sends a large cached prefix on every call.
pub fn parse_claude_cli(d: &Value) -> Reply {
    let u = &d["usage"];
    let (prompt, cached) = if u.is_object() {
        (
            Some(u["input_tokens"].as_u64().unwrap_or(0) + u["cache_creation_input_tokens"].as_u64().unwrap_or(0)),
            Some(u["cache_read_input_tokens"].as_u64().unwrap_or(0)),
        )
    } else {
        (None, None)
    };
    Reply {
        text: marked(d["result"].as_str().unwrap_or(""), d["stop_reason"] == "max_tokens"),
        tool_call: None,
        cached_prompt_tokens: cached,
        prompt_tokens: prompt,
        completion_tokens: u["output_tokens"].as_u64(),
        cost_usd: d["total_cost_usd"].as_f64(),
    }
}

/// The closing object of `claude`'s output (one JSON line per event) and the calls of the first message that
/// made any. Its own advisor is a `server_tool_use`, so every `tool_use` is meant for the program.
fn claude_stream(out: &str) -> (Option<Value>, Vec<ToolCall>) {
    let (mut result, mut calls, mut first) = (None, Vec::new(), None);
    for v in out.lines().filter_map(|l| serde_json::from_str::<Value>(l).ok()) {
        if v["type"] == "assistant" {
            for block in v["message"]["content"].as_array().into_iter().flatten().filter(|b| b["type"] == "tool_use") {
                // One message can arrive as several events; a later message is the CLI's model trying again.
                let id = v["message"]["id"].to_string();
                if *first.get_or_insert_with(|| id.clone()) == id && let Some(name) = block["name"].as_str() {
                    calls.push(ToolCall { name: name.to_string(), args: block["input"].clone() });
                }
            }
        } else if v["type"] == "result" || v["result"].is_string() {
            result = Some(v);
        }
    }
    (result, calls)
}

/// The CLI can list a small helper model next to the answering one: take the one that wrote the most.
fn main_model(v: &Value) -> Option<String> {
    let used = v["modelUsage"].as_object()?;
    used.iter().max_by_key(|(_, u)| u["outputTokens"].as_u64()).map(|(name, _)| name.clone())
}

fn short(v: &Value) -> String {
    let s = v.to_string();
    s.chars().take(300).collect()
}

/// Flatten the conversation for CLIs that take one prompt. Roles stay visible.
pub fn flatten(messages: &[Message]) -> String {
    messages
        .iter()
        .map(|m| {
            let role = match m.role {
                Role::System => "system",
                Role::User => "user",
                Role::Assistant => "assistant",
            };
            format!("[{role}]\n{}", m.content)
        })
        .collect::<Vec<_>>()
        .join("\n\n")
}

/// Build the OpenAI-style request body. Pure, so it is tested without a server.
/// With tools, the server returns structured calls. Without tools and with `json_actions`, it is asked for JSON text.
pub fn openai_body(model: &str, messages: Vec<Value>, max_tokens: u32, json_actions: bool, tools: &[ToolSpec], effort: Option<&str>) -> Value {
    let mut body = json!({"model": model, "messages": messages, "max_tokens": max_tokens});
    if !tools.is_empty() {
        body["tools"] = Value::Array(
            tools
                .iter()
                .map(|t| json!({"type": "function", "function": {
                    "name": t.name, "description": t.description, "parameters": t.schema}}))
                .collect(),
        );
    } else if json_actions {
        body["response_format"] = json!({"type": "json_object"});
    }
    if let Some(e) = effort {
        body["reasoning_effort"] = json!(e);
    }
    body
}

/// Read the first structured tool call from an OpenAI-style reply, if any.
pub fn parse_tool_call(d: &Value) -> Option<ToolCall> {
    openai_calls(d).next()
}

fn openai_calls(d: &Value) -> impl Iterator<Item = ToolCall> + '_ {
    d["choices"][0]["message"]["tool_calls"].as_array().into_iter().flatten().filter_map(|call| {
        let name = call["function"]["name"].as_str()?.to_string();
        let raw = call["function"]["arguments"].as_str().unwrap_or("{}");
        // Not valid JSON: a string of why, which `Runtime::execute` hands back to the model instead of running the tool.
        let args = match raw.trim() {
            "" => json!({}),
            raw => serde_json::from_str(raw).unwrap_or_else(|e| Value::String(format!("the arguments were not valid JSON ({e}), perhaps cut off; send the call again, in smaller parts if long"))),
        };
        Some(ToolCall { name, args })
    })
}

/// A model list request slower than this is reported as timed out.
const LIST_TIMEOUT: Duration = Duration::from_secs(20);
/// Local lists are asked on the interface thread, so a hung server must not freeze it for long.
const LOCAL_LIST_TIMEOUT: Duration = Duration::from_secs(5);

/// Sign-in status checks are quick; anything slower is treated as a hang.
const STATUS_TIMEOUT: Duration = Duration::from_secs(10);

/// Captured output of a finished child process.
struct Out {
    ok: bool,
    status: String,
    stdout: String,
    stderr: String,
}

/// A vendor CLI gives its service's error as text only. A used-up plan is no reason to try again in a second.
fn cli_failure(msg: String) -> Failure {
    let text = msg.to_lowercase();
    let code = |codes: &[&str]| text.split(|c: char| !c.is_ascii_alphanumeric()).any(|w| codes.contains(&w));
    let says = |parts: &[&str]| parts.iter().any(|p| text.contains(p));
    let kind = if says(&["usage limit", "limit reached", "hit your limit", "quota"]) {
        ErrorKind::Other
    } else if code(&["429"]) || says(&["rate limit", "rate_limit", "too many requests"]) {
        ErrorKind::RateLimited
    } else if code(&["500", "502", "503", "504", "529"]) || says(&["overloaded", "internal server error"]) {
        ErrorKind::Server
    } else if says(&["econnreset", "econnrefused", "etimedout", "enotfound", "eai_again", "fetch failed", "socket hang up", "connection error", "connection reset", "connection refused", "network error"]) {
        ErrorKind::Unavailable
    } else {
        ErrorKind::Other
    };
    Failure::new(kind, msg)
}

fn is_set(cancel: Option<&AtomicBool>) -> bool {
    cancel.is_some_and(|c| c.load(Ordering::SeqCst))
}

fn cancelled() -> Failure {
    Failure::other("cancelled")
}


/// Vendor CLIs start in an empty folder of their own, never in the project or Bribey's folders.
fn empty_dir() -> std::io::Result<std::path::PathBuf> {
    static DIR: std::sync::OnceLock<std::path::PathBuf> = std::sync::OnceLock::new();
    let dir = DIR.get_or_init(|| {
        let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
        std::env::temp_dir().join(format!("bribey-cli-{}-{nanos:x}", std::process::id()))
    });
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    // Calls run side by side, so one of them finding it there is fine.
    match builder.create(dir) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
        _ => {}
    }
    Ok(dir.clone())
}

/// Kills the child and, when it leads its own process group, everything it started.
/// Kills `pid` and what it started. Unix: the process group `pid` leads. Windows: `taskkill /T`, which finds
/// children only while `pid` is still running.
// shortcut: use a Windows job object if processes outliving a finished parent matter.
pub fn kill_tree(pid: u32) {
    #[cfg(unix)]
    {
        unsafe extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        const SIGKILL: i32 = 9;
        // SAFETY: a plain syscall on a group we created; a group already gone returns ESRCH.
        unsafe { kill(-(pid as i32), SIGKILL) };
    }
    #[cfg(windows)]
    {
        let _ = Command::new("taskkill").args(["/T", "/F", "/PID", &pid.to_string()])
            .stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
}

fn stop(child: &mut Child, group: bool) {
    // Windows has no process group to ask for, so the tree is always walked there.
    if group || cfg!(windows) {
        kill_tree(child.id());
    }
    let _ = child.kill();
    let _ = child.wait();
}

/// Runs `program` with `input` on stdin and kills it when `timeout` passes or `cancel` is set. Never hangs on pipes a
/// leftover grandchild holds open: output is collected for at most two seconds after the child exits.
fn run_bounded(program: &str, args: &[&str], input: &str, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Out, Failure> {
    if is_set(cancel) {
        return Err(cancelled());
    }
    let mut command = Command::new(program::spawn_name(program));
    scrub_env(&mut command);
    // Only a cancellable call gets its own group: a separate group no longer receives the terminal's Ctrl-C.
    let group = cancel.is_some();
    if group {
        #[cfg(unix)]
        std::os::unix::process::CommandExt::process_group(&mut command, 0);
    }
    command.current_dir(empty_dir().map_err(|e| Failure::other(e.to_string()))?);
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Failure::other(format!("cannot start {program}: {e}")))?;
    let stdin = child.stdin.take();
    let input = input.to_owned();
    // Written on its own thread so a child that never reads stdin cannot block the timeout.
    std::thread::spawn(move || {
        if let Some(mut s) = stdin {
            let _ = s.write_all(input.as_bytes());
        }
    });
    let out = drain(child.stdout.take());
    let err = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(s)) => break s,
            Ok(None) if is_set(cancel) => {
                stop(&mut child, group);
                return Err(cancelled());
            }
            Ok(None) if Instant::now() >= deadline => {
                stop(&mut child, group);
                return Err(Failure::new(
                    ErrorKind::Timeout,
                    format!("{program} did not finish within {}s and was killed", timeout.as_secs_f64()),
                ));
            }
            Ok(None) => std::thread::sleep(Duration::from_millis(10)),
            Err(e) => return Err(Failure::other(format!("{program} wait: {e}"))),
        }
    };
    // Wait for the readers to reach end of file, at most 2 s: a grandchild holding a pipe open cannot block this.
    let drained = Instant::now() + Duration::from_secs(2);
    while (Arc::strong_count(&out) > 1 || Arc::strong_count(&err) > 1) && Instant::now() < drained {
        std::thread::sleep(Duration::from_millis(5));
    }
    Ok(Out { ok: status.success(), status: status.to_string(), stdout: collect(&out), stderr: collect(&err) })
}

/// Reads a pipe on a thread into a shared buffer, so partial output survives even if the pipe never closes.
fn drain<R: Read + Send + 'static>(pipe: Option<R>) -> Arc<Mutex<Vec<u8>>> {
    let buf = Arc::new(Mutex::new(Vec::new()));
    let sink = buf.clone();
    std::thread::spawn(move || {
        let Some(mut p) = pipe else { return };
        let mut chunk = [0u8; 8192];
        while let Ok(n) = p.read(&mut chunk) {
            if n == 0 {
                break;
            }
            sink.lock().unwrap_or_else(|e| e.into_inner()).extend_from_slice(&chunk[..n]);
        }
    });
    buf
}

fn collect(buf: &Arc<Mutex<Vec<u8>>>) -> String {
    let bytes = buf.lock().unwrap_or_else(|e| e.into_inner());
    String::from_utf8_lossy(&bytes).into_owned()
}

/// The last 300 characters: a CLI's real error is at the end, after any banner.
fn tail(s: &str) -> String {
    let n = s.chars().count();
    s.chars().skip(n.saturating_sub(300)).collect()
}

pub struct ProviderModel {
    pub profile: Profile,
    pub timeout: Duration,
    /// Ask OpenAI-style servers for a JSON object. Without it, local servers returned empty replies
    /// (measured: content "" with finish "stop" on 3 of 3 plain requests; valid JSON on 3 of 3 with it).
    pub json_actions: bool,
    /// Retry policy. A CLI call is retried only when its service was busy or unreachable, never after a timeout.
    pub retry: Retry,
    /// The model that actually answered, when the reply says so (claude CLI, HTTP APIs). None otherwise.
    pub served_by: Option<String>,
    /// Structured calls of the last reply after its first.
    more: Vec<ToolCall>,
    /// Set to true from any thread to stop the call in flight: the connection is closed, the CLI's process group is
    /// killed, or local generation returns. Share the same flag with `Limits::cancel`.
    pub cancel: Option<Arc<AtomicBool>>,
}

/// ureq exposes no socket, so a cancellable request goes through a one-connection loopback relay that can be closed.
/// It is installed as the resolver: URL, Host header and TLS stay end to end with the real server.
fn relay(netloc: &str, timeout: Duration, cancel: Arc<AtomicBool>) -> std::io::Result<Vec<SocketAddr>> {
    let mut last = std::io::Error::other(format!("cannot resolve {netloc}"));
    // shortcut: DNS and connect are not interruptible (connect is bounded by `timeout`); use non-blocking connect if that matters.
    let upstream = netloc.to_socket_addrs()?.find_map(|a| TcpStream::connect_timeout(&a, timeout).map_err(|e| last = e).ok()).ok_or(last)?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let local = listener.local_addr()?;
    std::thread::spawn(move || {
        let Ok((client, _)) = listener.accept() else { return };
        let (Ok(client2), Ok(upstream2)) = (client.try_clone(), upstream.try_clone()) else { return };
        let flag = cancel.clone();
        std::thread::spawn(move || pump(upstream2, client2, &flag, false));
        pump(client, upstream, &cancel, true);
    });
    Ok(vec![local])
}

/// Copies one direction until end of stream, error or cancel. `close_both`: the end of this side ends the whole call.
fn pump(mut from: TcpStream, mut to: TcpStream, cancel: &AtomicBool, close_both: bool) {
    use std::io::ErrorKind as Io;
    let _ = from.set_read_timeout(Some(Duration::from_millis(50)));
    let mut chunk = [0u8; 8192];
    while !is_set(Some(cancel)) {
        match from.read(&mut chunk) {
            Ok(0) if !close_both => {
                let _ = to.shutdown(Shutdown::Write);
                return;
            }
            Ok(0) => break,
            Ok(n) => {
                if to.write_all(&chunk[..n]).is_err() {
                    break;
                }
            }
            Err(e) if matches!(e.kind(), Io::WouldBlock | Io::TimedOut | Io::Interrupted) => {}
            Err(_) => break,
        }
    }
    let _ = from.shutdown(Shutdown::Both);
    let _ = to.shutdown(Shutdown::Both);
}

impl ProviderModel {
    pub fn new(profile: Profile, timeout: Duration) -> Self {
        Self { profile, timeout, json_actions: false, retry: Retry::default(), served_by: None, more: Vec::new(), cancel: None }
    }

    /// For the task runner: every reply must be one JSON action.
    pub fn for_actions(profile: Profile, timeout: Duration) -> Self {
        Self { profile, timeout, json_actions: true, retry: Retry::default(), served_by: None, more: Vec::new(), cancel: None }
    }

    /// One HTTP attempt. Errors are categorised so the caller knows whether to retry.
    fn http_post_once(&self, url: &str, body: &Value, headers: &[(&str, String)]) -> Result<Value, Failure> {
        if is_set(self.cancel.as_deref()) {
            return Err(cancelled());
        }
        // Redirects are refused: a redirect to another host would carry the key along.
        let mut agent = ureq::AgentBuilder::new().redirects(0);
        if let Some(flag) = self.cancel.clone() {
            let connect = self.timeout.min(Duration::from_secs(30));
            agent = agent.resolver(move |netloc: &str| relay(netloc, connect, flag.clone()));
        }
        let mut req = agent.build().post(url).timeout(self.timeout).set("Content-Type", "application/json");
        for (k, v) in headers {
            req = req.set(k, v);
        }
        let result = match req.send_json(body.clone()) {
            Ok(resp) => resp.into_json::<Value>().map_err(|e| {
                // Windows reports a stalled body with a kind other than TimedOut, so the text is checked for a timeout too.
                let text = e.to_string();
                let kind = match classify_transport(&text) {
                    _ if e.kind() == std::io::ErrorKind::TimedOut => ErrorKind::Timeout,
                    // The connection dropped in the middle of the reply.
                    ErrorKind::Other if text.contains("EOF while parsing") || text.contains("closed before") => ErrorKind::Unavailable,
                    kind => kind,
                };
                Failure::new(kind, format!("bad or unfinished JSON from {url}: {e}"))
            }),
            Err(ureq::Error::Status(code, resp)) => {
                let detail: String = resp.into_string().unwrap_or_default().chars().take(300).collect();
                let detail = redact(&detail, headers);
                Err(Failure::new(classify_status(code), format!("{url} returned HTTP {code}: {detail}")))
            }
            Err(e) => {
                let msg = redact(&e.to_string(), headers);
                Err(Failure::new(classify_transport(&msg), format!("{url} unreachable: {msg}")))
            }
        };
        // A closed connection reads as a transport error; report the real reason so it is not retried.
        if is_set(self.cancel.as_deref()) { Err(cancelled()) } else { result }
    }

    /// HTTP POST, retried.
    fn http_post(&self, url: &str, body: &Value, headers: &[(&str, String)]) -> Result<Value, Failure> {
        // Checked once, before any attempt: a refused body is never sent, not even on retry.
        if let Some(kind) = secret_scan::scan(&image::without_data(body.to_string()), &secret_scan::loaded_secrets()) {
            return Err(Failure::new(
                ErrorKind::Other,
                format!("refusing to send: the request contains {kind}; remove it from the prompt and try again"),
            ));
        }
        self.retried(true, || self.http_post_once(url, body, headers))
    }

    /// Runs `call` again, with bounded exponential backoff, after a failure that may pass.
    fn retried<T>(&self, timeouts: bool, call: impl Fn() -> Result<T, Failure>) -> Result<T, Failure> {
        let mut attempt = 1;
        loop {
            match call() {
                Err(f) if f.kind.retryable() && (timeouts || f.kind != ErrorKind::Timeout) && attempt < self.retry.attempts => {
                    let mut left = self.retry.base * 2u32.pow(attempt - 1);
                    // A cancellable wait is sliced so Esc is seen during backoff.
                    let slice = if self.cancel.is_some() { Duration::from_millis(50) } else { left };
                    while !left.is_zero() && !is_set(self.cancel.as_deref()) {
                        let step = left.min(slice);
                        (self.retry.sleep)(step);
                        left -= step;
                    }
                    attempt += 1;
                }
                Err(mut f) if attempt > 1 => {
                    if f.msg != "cancelled" {
                        f.msg.push_str(&format!(" (tried {attempt} times)"));
                    }
                    return Err(f);
                }
                other => return other,
            }
        }
    }

    /// Subscription CLI call, bounded by the profile timeout. A non-zero exit is an error.
    /// Stdout and stderr of a CLI that exited 0.
    fn run_cli(&self, program: &str, args: &[&str], input: &str) -> Result<(String, String), Failure> {
        self.retried(false, || {
            let out = run_bounded(program, args, input, self.timeout, self.cancel.as_deref())?;
            if !out.ok {
                // Some CLIs report their real error on stdout, not stderr.
                let err = if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() };
                return Err(cli_failure(format!("{program} exited {}: {}", out.status, tail(err))));
            }
            Ok((out.stdout, out.stderr))
        })
    }
}

const AGY_PREFACE: &str = "You are only a text model behind another program. You have no tools of your own in this session: never run commands, read or write files, or call any built-in tool, because they are disabled and the reply would be lost. The program runs tools for you.\n\n";

const BARE_SYSTEM: &str = "You are a model behind a program. Follow the instructions in the message. You cannot invoke any tool or function yourself, and any tool list of your own (an advisor, for example) is unrelated: ignore it. The tools listed in the message are real and are run by the program: to use one, write its JSON object as your plain text reply, and the program sends you the result. Never say a listed tool is unavailable, or that you cannot read, write or run something it can do.";

fn check_cli_messages(wire: Wire, messages: &[Message]) -> Result<(), ModelError> {
    if matches!(wire, Wire::ClaudeCli | Wire::CodexCli | Wire::GenericCli) {
        let loaded = secret_scan::loaded_secrets();
        if messages.iter().any(|m| secret_scan::scan(&m.content, &loaded).is_some()) {
            return Err(ModelError::other("refusing to send a possible credential to a CLI provider"));
        }
    }
    Ok(())
}

impl Model for ProviderModel {
    fn supports_tools(&self) -> bool {
        // In-process models: the Qwen family's own tool format is written and read here; others get the text protocol.
        matches!(self.profile.wire, Wire::OpenAi | Wire::Anthropic) || (self.profile.wire == Wire::Gguf && self.profile.model.to_lowercase().contains("qwen"))
    }

    fn accepts_images(&self) -> bool {
        self.profile.accepts_images()
    }

    fn requested_model(&self) -> Option<String> {
        Some(self.profile.requested().unwrap_or("cli-default").to_string())
    }

    fn served_by(&self) -> Option<String> {
        self.served_by.clone()
    }

    fn more_calls(&mut self) -> Vec<ToolCall> {
        std::mem::take(&mut self.more)
    }

    fn complete(&mut self, messages: &[Message], tools: &[ToolSpec], max_tokens: u32) -> Result<Reply, ModelError> {
        self.more.clear();
        if is_set(self.cancel.as_deref()) {
            return Err(cancelled().into());
        }
        check_cli_messages(self.profile.wire, messages)?;
        self.profile.callable().map_err(ModelError::other)?;
        // The readiness check can run a status command for seconds.
        if is_set(self.cancel.as_deref()) {
            return Err(cancelled().into());
        }
        let p = self.profile.clone();
        let max_tokens = p.max_output_tokens.map_or(max_tokens, |cap| cap.min(max_tokens));
        match p.wire {
            Wire::OpenAi => {
                let msgs = wire_messages(&p, messages, !tools.is_empty());
                let mut headers = Vec::new();
                headers.extend(p.auth_headers()?);
                let body = openai_body(&p.model, msgs, max_tokens, self.json_actions, tools, p.reasoning_effort.as_deref());
                let d = self.http_post(&endpoint(&p.url, "/chat/completions"), &body, &headers)?;
                self.served_by = d["model"].as_str().map(String::from);
                self.more = openai_calls(&d).skip(1).collect();
                Ok(parse_openai(&d)?)
            }
            Wire::Anthropic => {
                let system: String = messages.iter().filter(|m| m.role == Role::System).map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n\n");
                let turns: Vec<Value> = wire_messages(&p, messages, !tools.is_empty()).into_iter().filter(|m| m["role"] != "system").collect();
                let mut body = json!({"model": p.model, "max_tokens": max_tokens, "messages": turns});
                if !system.is_empty() {
                    body["system"] = json!(system);
                }
                if !tools.is_empty() {
                    body["tools"] = anthropic_tools(tools);
                }
                let mut headers = p.auth_headers()?;
                headers.push(("anthropic-version", "2023-06-01".into()));
                let d = self.http_post(&format!("{}/messages", p.url.trim_end_matches('/')), &body, &headers)?;
                self.served_by = d["model"].as_str().map(String::from);
                self.more = anthropic_calls(&d).skip(1).collect();
                Ok(parse_anthropic(&d)?)
            }
            Wire::ClaudeCli => {
                // A bare model: without these the CLI adds the user's CLAUDE.md, plugins, hooks and MCP tools to every call.
                // `stream-json` shows a call made through the CLI's own tool interface, which it cannot run; one turn
                // stops it there and the call is run here.
                let mut args = vec!["-p", "--tools", "", "--output-format", "stream-json", "--verbose", "--max-turns", "1", "--safe-mode", "--system-prompt", BARE_SYSTEM];
                if let Some(m) = p.chosen_model() {
                    args.extend(["--model", m]);
                }
                let prompt = flatten(messages);
                let (v, mut calls) = self.retried(false, || {
                    let out = run_bounded(&p.cli(), &args, &prompt, self.timeout, self.cancel.as_deref())?;
                    let (v, calls) = claude_stream(&out.stdout);
                    if calls.is_empty() {
                        if !out.ok {
                            let why = v.as_ref().and_then(|v| v["result"].as_str()).unwrap_or(if out.stderr.trim().is_empty() { out.stdout.trim() } else { out.stderr.trim() });
                            return Err(cli_failure(format!("{} exited {}: {}", p.cli(), out.status, tail(why))));
                        }
                        let v = v.as_ref().ok_or_else(|| Failure::other("claude output was not JSON"))?;
                        if v["is_error"].as_bool() == Some(true) {
                            return Err(cli_failure(format!("claude reported an error: {}", tail(v["result"].as_str().unwrap_or("no message")))));
                        }
                    }
                    Ok((v, calls))
                })?;
                let v = v.unwrap_or_default();
                // modelUsage names the model that really ran; record it so the interface can show it.
                self.served_by = main_model(&v);
                let mut reply = parse_claude_cli(&v);
                if !calls.is_empty() {
                    reply.text = String::new();
                    reply.tool_call = Some(calls.remove(0));
                    self.more = calls;
                } else if reply.text.is_empty() {
                    return Err(ModelError::new(ErrorKind::Empty, "claude returned no answer"));
                }
                Ok(reply)
            }
            Wire::Gguf => {
                let path = catalog::expand_home(&p.model_path).display().to_string();
                let turns = qwen_messages(messages, tools);
                let msgs: Vec<(&str, &str)> = turns.iter().map(|(role, text)| (role_name(*role), text.as_str())).collect();
                let thinking = p.reasoning_effort.as_deref().is_some_and(|e| e != "none");
                let a = direct::chat(&path, p.n_gpu_layers, p.n_ctx, &msgs, max_tokens as i32, thinking, self.timeout, self.cancel.as_deref())?;
                self.served_by = Some(format!("{} on {}", p.model, a.device));
                let (text, mut calls) = tagged_reply(a.text, tools);
                let text = marked(&text, a.completion_tokens >= u64::from(max_tokens));
                let tool_call = (!calls.is_empty()).then(|| calls.remove(0));
                self.more = calls;
                Ok(Reply {
                    text,
                    tool_call,
                    cached_prompt_tokens: (a.reused_tokens > 0).then_some(a.reused_tokens),
                    prompt_tokens: Some(a.prompt_tokens),
                    completion_tokens: Some(a.completion_tokens),
                    cost_usd: None,
                })
            }
            Wire::GenericCli => {
                // Argv only: the prompt is one argument, never a shell string. Token counts are not reported.
                let mut prompt = flatten(messages);
                if p.is_agy() {
                    prompt.insert_str(0, AGY_PREFACE);
                }
                let mut args: Vec<String> = p.args.iter().map(|a| a.replace("{prompt}", &prompt)).collect();
                if p.is_agy() {
                    // Its own tools stay off: in print mode they are denied and the answer is lost.
                    args.insert(0, "--sandbox".to_string());
                }
                // Only Antigravity's model flag is known; other generic CLIs keep their default.
                if let Some(m) = p.chosen_model().filter(|_| p.is_agy()) {
                    // First: a flag after the prompt may be ignored.
                    args.splice(0..0, ["--model".to_string(), m.to_string()]);
                }
                let refs: Vec<&str> = args.iter().map(String::as_str).collect();
                let (out, err) = self.run_cli(&p.bin_path(), &refs, "")?;
                if out.trim().is_empty() {
                    return Err(ModelError::other(format!("{} exited 0 but gave no answer: {}", p.bin_path(), tail(&err))));
                }
                Ok(text_reply(out.trim()))
            }
            Wire::CodexCli => {
                // Read-only sandbox; the last message is written to a file. Token counts are not reported here.
                // One folder per call, so an interrupted call cannot share or delete another call's answer file.
                static CALL: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let n = CALL.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
                let dir = std::env::temp_dir().join(format!("bribey-codex-{}-{stamp}-{n}", std::process::id()));
                std::fs::create_dir_all(&dir).map_err(|e| ModelError::other(e.to_string()))?;
                let file = dir.join("last.txt");
                let file_s = file.to_string_lossy().to_string();
                let mut args = vec!["exec", "--skip-git-repo-check", "--sandbox", "read-only", "-o", &file_s];
                if let Some(m) = p.chosen_model() {
                    args.extend(["-m", m]);
                }
                args.push("-");
                let result = self.run_cli(&p.cli(), &args, &flatten(messages));
                let text = std::fs::read_to_string(&file);
                let _ = std::fs::remove_dir_all(&dir);
                result?;
                let text = text.map_err(|_| ModelError::other("codex exited 0 but wrote no answer file"))?;
                if text.trim().is_empty() {
                    return Err(ModelError::new(ErrorKind::Empty, "codex exited 0 but gave no answer"));
                }
                Ok(text_reply(text.trim()))
            }
        }
    }
}

/// The history as an HTTP wire takes it. The chat loop keeps a call as an assistant message holding only
/// `{"tool", "args"}` and its result as the user message after it; with tools offered, each such pair is sent as a
/// real call and result joined by an id.
fn wire_messages(p: &Profile, messages: &[Message], tools: bool) -> Vec<Value> {
    let mut out = Vec::new();
    let mut i = 0;
    while let Some(m) = messages.get(i) {
        let call = (tools && m.role == Role::Assistant).then(|| past_call(&m.content)).flatten();
        let result = messages.get(i + 1).filter(|r| r.role == Role::User);
        let (Some((name, args)), Some(result)) = (call, result) else {
            out.push(json!({"role": role_name(m.role), "content": content(p, m)}));
            i += 1;
            continue;
        };
        // Nine letters and digits: the strictest server (Mistral) takes only that.
        let id = format!("call{i:05}");
        // A result that names pictures goes as the text, with the pictures in a message after it.
        let shown = content(p, result);
        let pictures = (!shown.is_string()).then_some(shown);
        let result = json!(result.content);
        if p.wire == Wire::Anthropic {
            out.push(json!({"role": "assistant", "content": [{"type": "tool_use", "id": id, "name": name, "input": args}]}));
            // The chat loop starts a failed call's result this way.
            let failed = result.as_str().is_some_and(|r| r.starts_with("Tool error:"));
            out.push(json!({"role": "user", "content": [{"type": "tool_result", "tool_use_id": id, "content": result, "is_error": failed}]}));
        } else {
            out.push(json!({"role": "assistant", "content": Value::Null, "tool_calls": [{"id": id, "type": "function", "function": {"name": name, "arguments": args.to_string()}}]}));
            out.push(json!({"role": "tool", "tool_call_id": id, "content": result}));
        }
        out.extend(pictures.map(|c| json!({"role": "user", "content": c})));
        i += 2;
    }
    out
}

/// The history as a Qwen chat template lays out tool use: the schemas after the system text, past calls as
/// `<tool_call>` blocks and their results in `<tool_response>`.
fn qwen_messages(messages: &[Message], tools: &[ToolSpec]) -> Vec<(Role, String)> {
    let mut out: Vec<(Role, String)> = messages.iter().map(|m| (m.role, m.content.clone())).collect();
    if tools.is_empty() {
        return out;
    }
    for i in 0..out.len() {
        let Some((name, args)) = (out[i].0 == Role::Assistant).then(|| past_call(&out[i].1)).flatten() else { continue };
        let parameters: String = args.as_object().into_iter().flatten()
            .map(|(k, v)| format!("<parameter={k}>\n{}\n</parameter>\n", v.as_str().map_or_else(|| v.to_string(), String::from)))
            .collect();
        out[i].1 = format!("<tool_call>\n<function={name}>\n{parameters}</function>\n</tool_call>");
        if let Some(result) = out.get_mut(i + 1).filter(|r| r.0 == Role::User) {
            result.1 = format!("<tool_response>\n{}\n</tool_response>", result.1);
        }
    }
    let schemas: String = tools.iter().map(|t| format!("\n{}", json!({"type": "function", "function": {"name": t.name, "description": t.description, "parameters": t.schema}}))).collect();
    let help = format!("\n\n# Tools\n\nYou have access to the following functions:\n\n<tools>{schemas}\n</tools>\n\nTo call a function reply in this format, one block per call, with nothing after the last block:\n<tool_call>\n<function=NAME>\n<parameter=KEY>\nVALUE\n</parameter>\n</function>\n</tool_call>");
    match out.first_mut().filter(|m| m.0 == Role::System) {
        Some(system) => system.1.push_str(&help),
        None => out.insert(0, (Role::System, help)),
    }
    out
}

/// Splits an in-process reply into its prose and its calls. Calls must end the reply, outside any code fence.
fn tagged_reply(text: String, tools: &[ToolSpec]) -> (String, Vec<ToolCall>) {
    if tools.is_empty() {
        return (text, Vec::new());
    }
    let answer = text.rsplit_once("</think>").map_or(text.as_str(), |t| t.1);
    let found = answer.find("<tool_call>").filter(|&at| answer[..at].matches("```").count().is_multiple_of(2));
    match found.and_then(|at| Some((answer[..at].trim().to_string(), bribey_core::protocol::tagged_calls(&answer[at..], tools)?))) {
        Some(split) => split,
        None => (text, Vec::new()),
    }
}

fn past_call(text: &str) -> Option<(String, Value)> {
    let v: Value = serde_json::from_str(text).ok()?;
    let object = v.as_object().filter(|o| o.len() == 2)?;
    let args = object.get("args").filter(|a| a.is_object())?;
    Some((object.get("tool")?.as_str()?.to_string(), args.clone()))
}

/// A message's content on an HTTP wire: its text, plus the images a tool result in it names.
fn content(p: &Profile, m: &Message) -> Value {
    let images = if m.role == Role::User && p.accepts_images() { image::attached(&m.content) } else { Vec::new() };
    if images.is_empty() {
        return json!(m.content);
    }
    let mut blocks = vec![json!({"type": "text", "text": m.content})];
    blocks.extend(images.iter().map(|i| match p.wire {
        Wire::Anthropic => json!({"type": "image", "source": {"type": "base64", "media_type": i.media_type, "data": i.data}}),
        _ => json!({"type": "image_url", "image_url": {"url": format!("data:{};base64,{}", i.media_type, i.data)}}),
    }));
    Value::Array(blocks)
}

/// A reply that carries only text, with no usage or cost reported.
fn text_reply(text: &str) -> Reply {
    Reply { text: text.to_string(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None }
}

fn role_name(r: Role) -> &'static str {
    match r {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn profile(access: Access, wire: Wire) -> Profile {
        Profile {
            name: "t".into(), access, wire, model: "m".into(), url: "http://127.0.0.1:9".into(), key_env: String::new(),
            auth_header: String::new(), token_cmd: vec![], model_path: String::new(), n_gpu_layers: 0, n_ctx: 0,
            bin: String::new(), args: vec![], login: vec![], auth_file: String::new(), status: vec![], hint: String::new(), unverified: false,
            reasoning_effort: None, max_output_tokens: None, vision: false,
        }
    }

    #[test]
    fn only_a_vision_http_route_gets_the_image_block() {
        let mut png = vec![137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13];
        png.extend(b"IHDR");
        png.extend([0, 0, 0, 1, 0, 0, 0, 1, 8, 2, 0, 0, 0]);
        let out: Value = serde_json::from_str(&image::read("a.png", &png, true).unwrap()).unwrap();
        let message = Message { role: Role::User, content: format!("Result of read: {out}") };
        let mut p = profile(Access::Api, Wire::OpenAi);
        assert!(content(&p, &message).is_string(), "vision is off by default");
        p.vision = true;
        assert!(content(&p, &message)[1]["image_url"]["url"].as_str().unwrap().starts_with("data:image/png;base64,iVBOR"));
        assert!(content(&p, &Message { role: Role::Assistant, ..message.clone() }).is_string());
        p.wire = Wire::Anthropic;
        assert_eq!(content(&p, &message)[1]["source"]["media_type"], "image/png");
        p.wire = Wire::ClaudeCli;
        assert!(content(&p, &message).is_string() && !p.accepts_images());
    }

    #[test]
    fn a_mismatch_is_a_different_model_not_a_longer_spelling() {
        for (wire, asked, served, same) in [
            (Wire::ClaudeCli, "sonnet", "claude-sonnet-5-6", true),
            (Wire::ClaudeCli, "sonnet[1m]", "claude-sonnet-5-6", true),
            (Wire::ClaudeCli, "sonnet", "claude-haiku-5-5", false),
            (Wire::OpenAi, "gpt-4.1-mini", "gpt-4.1-mini-2025-04-14", true),
            (Wire::Anthropic, "claude-sonnet-5-6", "claude-sonnet-5-6-20260101", true),
            (Wire::OpenAi, "gpt-5", "gpt-5-mini", false),
        ] {
            assert_eq!(same_model(wire, asked, served), same, "{asked} / {served}");
        }
    }

    #[test]
    fn a_local_route_reports_what_was_sent_and_the_placeholder_is_never_a_mismatch() {
        let mut p = profile(Access::Local, Wire::OpenAi);
        (p.name, p.model) = ("local".into(), "local".into());
        assert_eq!(p.served_line(Some("qwen.gguf")), "requested local, served by qwen.gguf");
        p.model = "a".into();
        assert_eq!(p.served_line(Some("a")), "requested a, served by a");
        assert_eq!(p.served_line(Some("b")), "requested a, served by b (mismatch)");
    }

    #[test]
    fn codex_catalog_keeps_only_listed_slugs() {
        let ids = parse_codex_models(r#"{"models":[{"slug":"a","visibility":"list"},{"slug":"b","visibility":"hide"}]}"#).unwrap();
        assert_eq!(ids, ["a"]);
        assert!(parse_codex_models("oops").is_err());
    }

    #[test]
    fn agy_list_keeps_only_ids_from_tab_lines() {
        let ids = parse_agy_models("Fetching available models...\ng-high\tG (High)\n\ng-low\tG (Low)\n").unwrap();
        assert_eq!(ids, ["g-high", "g-low"]);
        assert!(parse_agy_models("Fetching available models...\n").is_err());
    }

    #[test]
    fn default_and_flag_shaped_model_names_are_not_passed_to_a_cli() {
        let mut p = profile(Access::Subscription, Wire::CodexCli);
        for (name, want) in [("codex-cli-default", None), ("--yolo", None), ("gpt-x", Some("gpt-x"))] {
            p.model = name.into();
            assert_eq!(p.chosen_model(), want);
        }
    }

    #[test]
    fn openai_reply_keeps_missing_usage_as_none() {
        let r = parse_openai(&json!({"choices":[{"message":{"content":" hi "}}]})).unwrap();
        assert_eq!(r.text, "hi");
        assert_eq!((r.prompt_tokens, r.completion_tokens), (None, None));
    }

    #[test]
    fn cut_replies_and_broken_arguments_are_not_hidden() {
        let d = json!({"choices":[{"finish_reason":"length","message":{"content":null,"tool_calls":[{"function":{"name":"write","arguments":"{\"path\":\"a"}}]}}]});
        let r = parse_openai(&d).unwrap();
        assert!(r.text.contains("cut off") && r.tool_call.unwrap().args.as_str().unwrap().contains("not valid JSON"));
        let d = json!({"stop_reason":"max_tokens","content":[{"type":"text","text":"half"}]});
        assert!(parse_anthropic(&d).unwrap().text.ends_with("length limit]"));
    }

    #[test]
    fn openai_reply_reads_usage() {
        let r = parse_openai(&json!({"choices":[{"message":{"content":"a"}}],"usage":{"prompt_tokens":7,"completion_tokens":3}})).unwrap();
        assert_eq!((r.prompt_tokens, r.completion_tokens), (Some(7), Some(3)));
    }

    #[test]
    fn openai_error_body_is_an_error_not_a_panic() {
        assert!(parse_openai(&json!({"error":"nope"})).is_err());
    }

    #[test]
    fn openai_null_content_with_a_valid_tool_call_parses() {
        let d = json!({"choices":[{"message":{"content":null,"tool_calls":[{"id":"c1","type":"function",
            "function":{"name":"read","arguments":"{\"path\":\"a.py\"}"}}]}}],"usage":{"prompt_tokens":2,"completion_tokens":1}});
        let r = parse_openai(&d).unwrap();
        let call = r.tool_call.expect("tool call");
        assert_eq!((call.name.as_str(), call.args["path"].as_str()), ("read", Some("a.py")));
        assert_eq!(r.text, "");
    }

    #[test]
    fn openai_null_content_without_a_tool_call_is_still_an_error() {
        assert!(parse_openai(&json!({"choices":[{"message":{"content":null}}]})).is_err());
    }

    #[test]
    fn past_calls_go_out_as_calls_with_ids_and_every_call_in_a_reply_is_read() {
        let say = |role, content: &str| Message { role, content: content.into() };
        let history = [say(Role::User, "go"), say(Role::Assistant, r#"{"args":{"path":"a"},"tool":"read"}"#), say(Role::User, "text")];
        let p = profile(Access::Api, Wire::OpenAi);
        let sent = wire_messages(&p, &history, true);
        assert_eq!((sent[1]["tool_calls"][0]["id"].as_str(), sent[2]["role"].as_str(), sent[2]["tool_call_id"].as_str()), (Some("call00001"), Some("tool"), Some("call00001")));
        assert_eq!(wire_messages(&p, &history, false)[1]["role"], "assistant");
        assert!(wire_messages(&p, &history, false)[1]["tool_calls"].is_null());
        let sent = wire_messages(&profile(Access::Api, Wire::Anthropic), &history, true);
        assert_eq!((sent[1]["content"][0]["type"].as_str(), sent[2]["content"][0]["tool_use_id"].as_str()), (Some("tool_use"), Some("call00001")));
        let two = json!({"content": [{"type": "tool_use", "name": "read", "input": {}}, {"type": "tool_use", "name": "list", "input": {}}]});
        assert_eq!(anthropic_calls(&two).count(), 2);
    }

    #[test]
    fn an_in_process_qwen_gets_its_own_tool_format_both_ways() {
        let say = |role, content: &str| Message { role, content: content.into() };
        let tools = [ToolSpec { name: "read".into(), description: "d".into(), schema: json!({"properties": {"path": {"type": "string"}}}) }];
        let history = [say(Role::System, "s"), say(Role::Assistant, r#"{"tool":"read","args":{"path":"a"}}"#), say(Role::User, "body")];
        let sent = qwen_messages(&history, &tools);
        assert!(sent[0].1.contains("<tools>") && sent[1].1.contains("<function=read>\n<parameter=path>\na\n") && sent[2].1 == "<tool_response>\nbody\n</tool_response>", "{sent:?}");
        let (text, calls) = tagged_reply(format!("<think>x</think>Look.{}", sent[1].1), &tools);
        assert_eq!((text.as_str(), calls.len(), calls[0].args["path"].as_str()), ("Look.", 1, Some("a")));
    }

    #[test]
    fn a_native_tool_use_from_claude_is_the_call() {
        let out = [
            r#"{"type":"system","subtype":"init"}"#,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"server_tool_use","name":"advisor","input":{}}]}}"#,
            r#"{"type":"assistant","message":{"id":"m1","content":[{"type":"tool_use","name":"write","input":{"path":"a","content":"b"}}]}}"#,
            r#"{"type":"user","message":{"content":[{"type":"tool_result","content":"No such tool available: write"}]}}"#,
            r#"{"type":"assistant","message":{"id":"m2","content":[{"type":"tool_use","name":"write","input":{"path":"again"}}]}}"#,
            r#"{"type":"result","subtype":"error_max_turns","is_error":true,"usage":{"input_tokens":3,"output_tokens":4}}"#,
        ]
        .join("\n");
        let (result, calls) = claude_stream(&out);
        assert_eq!((calls.len(), calls[0].name.as_str(), calls[0].args["path"].as_str()), (1, "write", Some("a")));
        assert_eq!(parse_claude_cli(&result.unwrap()).completion_tokens, Some(4));
        // A plain answer, and the single object the older format prints.
        assert_eq!(claude_stream(r#"{"result":"hi"}"#).0.unwrap()["result"], "hi");
    }

    #[test]
    fn anthropic_joins_text_blocks_only() {
        let r = parse_anthropic(&json!({"content":[{"type":"text","text":"ok"},{"type":"tool_use"}],"usage":{"input_tokens":5,"output_tokens":2}})).unwrap();
        assert_eq!(r.text, "ok");
        assert_eq!((r.prompt_tokens, r.completion_tokens), (Some(5), Some(2)));
    }

    #[test]
    fn claude_cli_counts_fresh_input_and_reports_cache_reads_apart() {
        let r = parse_claude_cli(&json!({"result":"done","usage":{"input_tokens":4,"cache_creation_input_tokens":3,"cache_read_input_tokens":10,"output_tokens":2}}));
        assert_eq!(r.text, "done");
        assert_eq!((r.prompt_tokens, r.cached_prompt_tokens, r.completion_tokens), (Some(7), Some(10), Some(2)));
    }

    #[test]
    fn claude_cli_captures_total_cost_usd() {
        assert_eq!(parse_claude_cli(&json!({"result":"x","total_cost_usd":0.0123})).cost_usd, Some(0.0123));
        assert_eq!(parse_claude_cli(&json!({"result":"x"})).cost_usd, None);
    }

    #[test]
    fn served_by_is_the_model_that_wrote_the_most_not_the_first_listed() {
        let v = json!({"modelUsage": {"claude-haiku": {"outputTokens": 9}, "claude-opus": {"outputTokens": 900}}});
        assert_eq!(main_model(&v).as_deref(), Some("claude-opus"));
        assert_eq!(main_model(&json!({})), None);
    }

    #[test]
    fn claude_cli_without_usage_is_unreported() {
        let r = parse_claude_cli(&json!({"result":"x"}));
        assert_eq!((r.prompt_tokens, r.completion_tokens), (None, None));
    }

    #[test]
    fn api_profile_without_key_is_refused_before_any_request() {
        let mut p = profile(Access::Api, Wire::OpenAi);
        p.key_env = "CEO_TEST_MISSING_KEY_XYZ".into();
        // SAFETY: test-only, single-threaded use of this variable name.
        unsafe { std::env::remove_var("CEO_TEST_MISSING_KEY_XYZ") };
        assert!(p.ready().unwrap_err().contains("CEO_TEST_MISSING_KEY_XYZ"));
    }

    #[test]
    fn unverified_profile_is_never_ready_even_for_api_routes() {
        let mut p = profile(Access::Api, Wire::OpenAi);
        p.unverified = true;
        assert!(p.ready().unwrap_err().contains("not verified"));
    }

    #[test]
    fn json_actions_request_sets_response_format_and_plain_does_not() {
        let plain = openai_body("m", vec![], 10, false, &[], None);
        assert!(plain.get("response_format").is_none());
        let actions = openai_body("m", vec![], 10, true, &[], None);
        assert_eq!(actions["response_format"]["type"], "json_object");
    }

    #[test]
    fn reasoning_effort_is_sent_only_when_set() {
        assert_eq!(openai_body("m", vec![], 10, false, &[], Some("high"))["reasoning_effort"], "high");
        assert!(openai_body("m", vec![], 10, false, &[], None).get("reasoning_effort").is_none());
    }

    #[test]
    fn anthropic_tool_use_block_becomes_a_structured_call() {
        let d = json!({"content":[{"type":"text","text":""},{"type":"tool_use","id":"t1","name":"read","input":{"path":"a.py"}}],"usage":{"input_tokens":3,"output_tokens":4}});
        let call = parse_anthropic_tool(&d).unwrap();
        assert_eq!((call.name.as_str(), call.args["path"].as_str()), ("read", Some("a.py")));
        assert!(parse_anthropic_tool(&json!({"content":[{"type":"text","text":"hi"}]})).is_none());
    }

    #[test]
    fn anthropic_tools_use_input_schema_key() {
        let t = ToolSpec { name: "finish".into(), description: "d".into(), schema: json!({"type":"object"}) };
        let v = anthropic_tools(&[t]);
        assert_eq!(v[0]["input_schema"]["type"], "object");
        assert!(v[0].get("parameters").is_none());
    }

    #[test]
    fn status_codes_map_to_the_taxonomy() {
        assert_eq!(classify_status(429), ErrorKind::RateLimited);
        assert_eq!(classify_status(401), ErrorKind::Auth);
        assert_eq!(classify_status(403), ErrorKind::Auth);
        assert_eq!(classify_status(400), ErrorKind::BadRequest);
        assert_eq!(classify_status(404), ErrorKind::BadRequest);
        assert_eq!(classify_status(500), ErrorKind::Server);
        assert_eq!(classify_status(503), ErrorKind::Server);
        assert_eq!(classify_status(302), ErrorKind::Other);
    }

    #[test]
    fn transport_text_maps_to_timeout_or_unavailable() {
        assert_eq!(classify_transport("Connection Failed: Connection refused (os error 111)"), ErrorKind::Unavailable);
        assert_eq!(classify_transport("Connection Failed: connect timed out"), ErrorKind::Timeout);
        assert_eq!(classify_transport("Timeout: timed out reading response"), ErrorKind::Timeout);
        // Windows socket timeout text, with no "timed out" in it.
        assert_eq!(
            classify_transport("A connection attempt failed because the connected party did not properly respond after a period of time. (os error 10060)"),
            ErrorKind::Timeout
        );
        assert_eq!(classify_transport("certificate verify failed"), ErrorKind::Other);
    }

    #[test]
    fn only_transient_kinds_are_retried() {
        let retry: Vec<ErrorKind> = [ErrorKind::Timeout, ErrorKind::RateLimited, ErrorKind::Server, ErrorKind::Unavailable,
            ErrorKind::Auth, ErrorKind::BadRequest, ErrorKind::Other].into_iter().filter(|k| k.retryable()).collect();
        assert_eq!(retry, vec![ErrorKind::Timeout, ErrorKind::RateLimited, ErrorKind::Server, ErrorKind::Unavailable]);
    }

    #[test]
    fn bounded_cli_kills_a_child_that_outlives_the_timeout() {
        let started = Instant::now();
        assert!(run_bounded("pwd", &[], "", Duration::from_secs(5), None).ok().unwrap().stdout.contains("bribey-cli-"));
        let err = run_bounded("sleep", &["5"], "", Duration::from_millis(200), None).err().expect("timeout");
        assert_eq!(err.kind, ErrorKind::Timeout);
        assert!(started.elapsed() < Duration::from_secs(4));
    }

    #[test]
    fn flatten_keeps_roles_visible() {
        let s = flatten(&[Message { role: Role::System, content: "s".into() }, Message { role: Role::User, content: "u".into() }]);
        assert_eq!(s, "[system]\ns\n\n[user]\nu");
    }
}

#[cfg(test)]
mod hint_tests {
    use super::*;

    #[test]
    fn only_subscription_routes_have_a_login_command() {
        for p in default_profiles() {
            // Subscription routes with a known login command; API and local routes have none.
            let has = p.login_command().is_some();
            let expected = p.access == Access::Subscription && (matches!(p.wire, Wire::ClaudeCli | Wire::CodexCli) || !p.login.is_empty());
            assert_eq!(has, expected, "{}", p.name);
        }
    }

    #[test]
    fn every_profile_has_a_sign_in_hint() {
        for p in default_profiles() {
            assert!(!p.sign_in_hint().is_empty(), "{}", p.name);
        }
    }
}

#[cfg(test)]
mod reach_tests {
    use super::*;

    #[test]
    fn closed_port_is_not_ready() {
        // Port 1 on loopback is closed in any normal environment.
        let err = reachable("http://127.0.0.1:1/v1").unwrap_err();
        assert!(err.contains("no server answers"), "{err}");
    }
}

#[cfg(test)]
mod login_tests {
    use super::*;

    #[test]
    fn codex_status_on_stderr_counts_as_signed_in() {
        assert!(login_ok(Wire::CodexCli, true, "", "Logged in using ChatGPT"));
    }

    #[test]
    fn codex_not_logged_in_is_refused_even_with_exit_zero() {
        assert!(!login_ok(Wire::CodexCli, true, "", "Not logged in"));
        assert!(!login_ok(Wire::CodexCli, false, "", "Logged in"));
    }

    #[test]
    fn claude_needs_logged_in_true() {
        assert!(login_ok(Wire::ClaudeCli, true, r#"{"loggedIn": true}"#, ""));
        assert!(!login_ok(Wire::ClaudeCli, true, r#"{"loggedIn": false}"#, ""));
        assert!(!login_ok(Wire::ClaudeCli, true, "not json", ""));
    }
}

#[cfg(test)]
mod cancel_tests {
    use super::*;

    fn profile(access: Access, wire: Wire, url: String, bin: String) -> Profile {
        Profile {
            name: "t".into(), access, wire, model: "m".into(), url, key_env: String::new(), auth_header: String::new(),
            token_cmd: vec![], model_path: String::new(), n_gpu_layers: 0, n_ctx: 0, bin, args: vec![], login: vec![],
            auth_file: String::new(), status: vec![], hint: String::new(), unverified: false, reasoning_effort: None, max_output_tokens: None, vision: false,
        }
    }

    #[test]
    fn cli_secret_guard_runs_before_provider_startup() {
        for wire in [Wire::ClaudeCli, Wire::CodexCli, Wire::GenericCli] {
            let message = Message { role: Role::User, content: "-----BEGIN PRIVATE KEY-----".into() };
            let err = check_cli_messages(wire, &[message]).unwrap_err();
            assert!(err.message.contains("possible credential") && !err.message.contains("BEGIN"));
        }
    }

    /// Runs one call, sets the flag once `started` fires, and returns the error and the time from cancel to return.
    /// Tests call the CLI and HTTP paths directly: going through `complete` would link llama.cpp into this test binary.
    fn cancel_once_started(
        started: std::sync::mpsc::Receiver<()>,
        call: impl FnOnce(ProviderModel) -> Failure + Send + 'static,
    ) -> (Failure, Duration) {
        let flag = Arc::new(AtomicBool::new(false));
        let mut m = ProviderModel::new(profile(Access::Local, Wire::OpenAi, String::new(), String::new()), Duration::from_secs(30));
        m.cancel = Some(flag.clone());
        let call = std::thread::spawn(move || call(m));
        started.recv_timeout(Duration::from_secs(10)).expect("the call never reached the provider");
        let at = Instant::now();
        flag.store(true, Ordering::SeqCst);
        (call.join().unwrap(), at.elapsed())
    }

    #[cfg(unix)]
    #[test]
    fn a_cancelled_cli_child_and_its_grandchild_are_killed() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("bribey-cancel-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (script, ready, survived) = (dir.join("cli.sh"), dir.join("ready"), dir.join("survived"));
        let body = format!("#!/bin/sh\n(sleep 2; touch '{}') &\ntouch '{}'\nsleep 20\n", survived.display(), ready.display());
        std::fs::write(&script, body).unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            while !ready.exists() {
                std::thread::sleep(Duration::from_millis(10));
            }
            let _ = tx.send(());
        });
        let bin = script.display().to_string();
        let (err, took) = cancel_once_started(rx, move |m| m.run_cli(&bin, &[], "").unwrap_err());
        std::thread::sleep(Duration::from_secs(3));
        let alive = survived.exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(err.msg, "cancelled");
        assert!(took < Duration::from_secs(2), "took {took:?}");
        assert!(!alive, "the grandchild outlived the cancel");
    }

    /// A server that reads and never answers. Returns quickly on cancel, sends one request, and sees it disconnect.
    fn cancel_against_a_silent_server(scheme: &str) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("{scheme}://{}/v1/chat/completions", listener.local_addr().unwrap());
        let (started_tx, started) = std::sync::mpsc::channel();
        let (closed_tx, closed) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            for conn in listener.incoming() {
                let (mut conn, started, closed) = (conn.unwrap(), started_tx.clone(), closed_tx.clone());
                std::thread::spawn(move || {
                    let mut chunk = [0u8; 4096];
                    if !matches!(conn.read(&mut chunk), Ok(n) if n > 0) {
                        return;
                    }
                    let _ = started.send(());
                    while matches!(conn.read(&mut chunk), Ok(n) if n > 0) {}
                    let _ = closed.send(());
                });
            }
        });
        let (err, took) = cancel_once_started(started, move |m| m.http_post(&url, &json!({}), &[]).unwrap_err());
        assert_eq!(err.msg, "cancelled");
        assert!(took < Duration::from_secs(2), "took {took:?}");
        closed.recv_timeout(Duration::from_secs(2)).expect("the server never saw the connection close");
    }

    #[test]
    fn a_cancelled_http_call_returns_quickly_and_closes_the_connection() {
        cancel_against_a_silent_server("http");
    }

    #[test]
    fn a_cancelled_https_call_stuck_in_the_handshake_is_closed() {
        cancel_against_a_silent_server("https");
    }

    /// Needs the network: an unauthenticated request proves TLS and the certificate check still work through the relay.
    #[test]
    #[ignore]
    fn https_works_through_the_relay() {
        let mut m = ProviderModel::new(profile(Access::Api, Wire::OpenAi, String::new(), String::new()), Duration::from_secs(20));
        m.cancel = Some(Arc::new(AtomicBool::new(false)));
        let err = m.http_post_once("https://api.anthropic.com/v1/messages", &json!({}), &[]).unwrap_err();
        assert!(err.msg.contains("returned HTTP"), "{}", err.msg);
    }
}
