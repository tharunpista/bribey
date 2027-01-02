//! `browser_*`: a headless browser the chat can open a local page in, driven over the Chrome DevTools protocol.
//!
//! The protocol runs over `--remote-debugging-pipe` (file descriptors 3 and 4), not a port: no other local process can
//! attach, and the browser exits when this process does. On Windows the two descriptors are handed over the way the C
//! runtime passes them to children, with only those two pipe ends inherited, and the browser runs in a job object that
//! is killed when its last handle closes. The browser is NOT in the file sandbox. Its network is cut to localhost and
//! 127.0.0.1 by pointing every other address at a proxy that does not exist.
//!
//! `browser_web` is a second browser next to it, never the same one: a visible window on the public internet with
//! Bribey's own profile, which is kept. It has its own approval (`Action::Web` to open, `Action::App` to act) and cannot
//! open files. Nothing above changes for `browser_*`.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use bribey_core::ToolSpec;
use serde_json::{json, Value};

#[cfg(any(target_os = "linux", windows))]
use crate::permission::{Action, Confirm, Risk};
use crate::desktop::no_secret;
#[cfg(any(target_os = "linux", windows))]
use crate::desktop::{describe, line, numbered, pick, typed, Control};
#[cfg(any(target_os = "linux", windows))]
use crate::permission::password_label;
use crate::permission::{Asker, Policy};
use crate::workspace::safe_rel;

pub const NAMES: [&str; 6] = ["browser_open", "browser_text", "browser_screenshot", "browser_key", "browser_eval", "browser_inspect"];

/// Every spawn in this process takes this lock while a browser's pipe ends are inheritable (see `os::with_inheritable`).
/// Windows hands a child every inheritable handle unless a handle list is given, so an unlocked spawn inside that window
/// would receive the pipe ends.
#[cfg(windows)]
pub(crate) static SPAWN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

// Used only by the Linux and Windows implementations below; other platforms get a stub.
#[cfg(any(target_os = "linux", windows))]
const MAX_TEXT_BYTES: usize = 8000;
#[cfg(any(target_os = "linux", windows))]
const MAX_EVAL_BYTES: usize = 2000;
const MAX_JS_BYTES: usize = 4000;
#[cfg(any(target_os = "linux", windows))]
const MAX_HOLD_MS: u64 = 10_000;
#[cfg(any(target_os = "linux", windows))]
const NO_PAGE: &str = "no page is open; call browser_open first";

pub fn specs() -> Vec<ToolSpec> {
    let text = json!({"type": "string"});
    let spec = |name: &str, description: &str, properties: Value, required: &[&str]| ToolSpec {
        name: name.into(),
        description: description.into(),
        schema: json!({"type": "object", "properties": properties, "required": required}),
    };
    vec![
        spec("browser_open", "Open a page in a headless browser: a file:// URL in the project, or http(s) on localhost/127.0.0.1. No public internet. The browser runs outside the file sandbox, with loopback network only.", json!({"url": text}), &["url"]),
        spec("browser_text", "Visible text of the open page (at most 8000 bytes).", json!({}), &[]),
        spec("browser_screenshot", "Save a PNG of the open page. Returns image_ref; call read with it to see the image.", json!({}), &[]),
        spec("browser_key", "Press a key on the open page: ArrowLeft/Right/Up/Down, Space, Enter, Escape, Tab, Backspace, a letter or digit. hold_ms holds it, at most 10000.", json!({"key": text, "hold_ms": {"type": "integer"}}), &["key"]),
        spec("browser_inspect", "Check the open page without pixels. JSON: title, url, text_length, console_errors [{level,text}], failed_requests [{url,status}] (status 0: no response), element_count, canvas {width,height,nonblank_pixels: alpha above 0} or null.", json!({}), &[]),
        spec("browser_eval", "Read a value from the open page with JavaScript; returns JSON (at most 2000 bytes). No network, cookie or storage writes (a text check, not a sandbox).", json!({"js": text}), &["js"]),
    ]
}

pub fn web_spec() -> ToolSpec {
    let text = json!({"type": "string"});
    ToolSpec {
        name: "browser_web".into(),
        description: "Use any website in a visible browser window with Bribey's own profile (not the user's logins; the user can sign in there). action: open a url; read lists the page's text and controls by number (find: only controls whose label has this text); click, type (replaces the field's text; picks an option by its text) and key (Enter, Escape, Tab, arrows...) act on control, a number from the last list. Each returns the page as it is now: check it before you go on.".into(),
        schema: json!({"type": "object", "properties": {"action": {"type": "string", "enum": ["open", "read", "click", "type", "key"]}, "url": text, "find": text, "control": {"type": "integer"}, "text": text, "key": text}, "required": ["action"]}),
    }
}

/// A web address `browser_web` and `open` may be given.
pub(crate) fn public_url(raw: &str) -> Result<url::Url, String> {
    let url = url::Url::parse(raw.trim()).map_err(|e| format!("bad url: {e}"))?;
    if !matches!(url.scheme(), "http" | "https") || url.host_str().is_none() {
        return Err("only http:// and https:// addresses can be opened".into());
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err("addresses with a user name or password are not opened".into());
    }
    no_secret(raw)?;
    Ok(url)
}

/// An address on this computer or the local network, where a page can reach routers and development servers.
// shortcut: judged by name, so a public name that resolves to a local address passes; check the address if that matters.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn local(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Domain(name)) => !name.trim_end_matches('.').contains('.') || [".local", ".localhost", ".internal", ".lan", ".home"].iter().any(|end| name.ends_with(end)),
        _ => true,
    }
}

/// One `browser_web` call. `home` is Bribey's own folder, which holds the profile.
pub(crate) fn web(ask: &mut Asker, home: Option<&Path>, args: &Value) -> Result<String, String> {
    #[cfg(any(target_os = "linux", windows))]
    return imp::web(ask, &home.ok_or("no Bribey home folder for the browser profile")?.join("browser-profile"), args);
    #[cfg(not(any(target_os = "linux", windows)))]
    {
        let _ = (ask, home, args);
        Err("the web browser is not supported yet on this system".into())
    }
}

/// The URL as the browser gets it, if it may be shown. Also run on the page's own address before it is read, since
/// a page can navigate itself.
fn allowed(raw: &str, root: &Path, policy: &Policy) -> Result<String, String> {
    let url = url::Url::parse(raw).map_err(|e| format!("bad url: {e}"))?;
    match url.scheme() {
        "file" => {
            // On Windows a host names a network share (\\host\share), which would be an SMB connection outside the proxy.
            if cfg!(windows) && share(raw) {
                return Err("refused: a file:// URL with a host names a network share".into());
            }
            let path = url.to_file_path().map_err(|()| "not a local file URL".to_string())?;
            let path = std::fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let rel = path.strip_prefix(root).map_err(|_| "refused: the file is outside the project folder")?;
            let rel = safe_rel(&rel.to_string_lossy())?;
            if !policy.may_read(&rel) {
                return Err(format!("permission denied: reading {rel} is not allowed without asking"));
            }
            let mut real = url::Url::from_file_path(&path).map_err(|()| "not a local file URL".to_string())?;
            real.set_query(url.query());
            real.set_fragment(url.fragment());
            Ok(real.into())
        }
        "http" | "https" if matches!(url.host_str(), Some("localhost" | "127.0.0.1")) && url.username().is_empty() && url.password().is_none() => Ok(url.into()),
        _ => Err("refused: only file:// URLs in the project and http(s) on localhost or 127.0.0.1".into()),
    }
}

/// A file:// URL with a host names a network share: on Windows that is an SMB connection. `localhost` is this machine.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
fn share(url: &str) -> bool {
    url.strip_prefix("file://")
        .and_then(|rest| rest.split('/').next())
        .is_some_and(|host| !host.is_empty() && !host.eq_ignore_ascii_case("localhost"))
}

/// A policy check on the text, not a sandbox: an expression can be written to get past it.
fn check_js(js: &str) -> Result<(), String> {
    if js.len() > MAX_JS_BYTES {
        return Err(format!("js is too long: the limit is {MAX_JS_BYTES} bytes"));
    }
    let packed: String = js.chars().filter(|c| !c.is_whitespace()).collect();
    let mut banned = ["fetch", "XMLHttpRequest", "WebSocket", "import(", "document.cookie"].into_iter().find(|w| packed.contains(w));
    if packed.split("localStorage").skip(1).any(|after| ![".getItem(", ".length", ".key("].iter().any(|ok| after.starts_with(ok))) {
        banned = Some("localStorage writes");
    }
    banned.map_or(Ok(()), |w| Err(format!("refused by policy: {w} is not allowed in browser_eval")))
}

#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
struct Key {
    key: String,
    code: String,
    vk: u32,
    text: String,
}

#[cfg(any(target_os = "linux", windows))]
fn key(name: &str) -> Result<Key, String> {
    let named = |key: &str, code: &str, vk, text: &str| Key { key: key.into(), code: code.into(), vk, text: text.into() };
    let mut chars = name.chars();
    Ok(match (name, chars.next(), chars.next()) {
        ("ArrowLeft", ..) => named(name, name, 37, ""),
        ("ArrowUp", ..) => named(name, name, 38, ""),
        ("ArrowRight", ..) => named(name, name, 39, ""),
        ("ArrowDown", ..) => named(name, name, 40, ""),
        ("Space" | "space" | " ", ..) => named(" ", "Space", 32, " "),
        ("Enter", ..) => named(name, name, 13, "\r"),
        ("Escape", ..) => named(name, name, 27, ""),
        ("Tab", ..) => named(name, name, 9, ""),
        ("Backspace", ..) => named(name, name, 8, ""),
        (_, Some(c), None) if c.is_ascii_alphabetic() => named(name, &format!("Key{}", c.to_ascii_uppercase()), c.to_ascii_uppercase() as u32, name),
        (_, Some(c), None) if c.is_ascii_digit() => named(name, &format!("Digit{c}"), c as u32, name),
        _ => return Err("unknown key: use an arrow key, Space, Enter, Escape, Tab, Backspace, a letter or a digit".into()),
    })
}

#[cfg(any(target_os = "linux", windows))]
fn cut(mut text: String, max: usize) -> String {
    const MARK: &str = "\n[cut]";
    if text.len() > max {
        let mut end = max - MARK.len();
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        text.truncate(end);
        text.push_str(MARK);
    }
    text
}

/// One `browser_*` call from the chat. Arguments and URL are checked first, then the user is asked (as for shell),
/// then the browser is touched.
#[allow(clippy::too_many_arguments)]
pub(crate) fn call(
    policy: &Policy,
    logged: &mut bool,
    root: &Path,
    outputs: Option<&Path>,
    vision: bool,
    name: &str,
    args: &Value,
    approve: &mut dyn FnMut(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<String, String> {
    attempt(policy, logged, root, outputs, vision, name, args, approve, cancel).map_err(|message| {
        let (code, next) = classify(&message);
        json!({"error": code, "message": message, "next": next}).to_string()
    })
}

/// The code and next step for a failure's message. Matched on how it starts: the rest can carry page or path text.
fn classify(message: &str) -> (&'static str, &'static str) {
    const REOPEN: &str = "call browser_open again";
    const ARGS: &str = "fix the argument and call again";
    const TABLE: [(&str, &str, &str); 17] = [
        ("the script failed", "SCRIPT_ERROR", "fix the script"),
        ("the page did not load", "LOAD_FAILED", "start the server or check the URL"),
        ("/", "LOAD_FAILED", "check that the file exists"),
        ("the page is now at", "REFUSED", REOPEN),
        ("the page did not finish", "TIMEOUT", REOPEN),
        ("the browser did not answer", "TIMEOUT", REOPEN),
        ("no page is open", "NO_PAGE", "call browser_open"),
        ("browser tools are not built", "UNSUPPORTED_PLATFORM", "check the page with read or shell instead"),
        ("no browser found", "NO_BROWSER", "ask the user to install Brave, Chrome or Chromium"),
        ("the user did not approve", "DENIED", "do not retry; ask the user"),
        ("permission denied", "DENIED", "do not retry; ask the user"),
        ("refused", "REFUSED", "use a project file:// URL, localhost, or a read-only script"),
        ("cancelled", "CANCELLED", "stop"),
        ("missing string argument", "BAD_ARGS", ARGS),
        ("unknown key", "BAD_ARGS", ARGS),
        ("js is too long", "BAD_ARGS", ARGS),
        ("bad url", "BAD_ARGS", ARGS),
    ];
    TABLE.iter().find(|t| message.starts_with(t.0)).map_or(("BROWSER_ERROR", "read message, fix the cause, then call browser_open again"), |t| (t.1, t.2))
}

/// One line per call in `runs/<id>/browser.jsonl`, for review. Query strings and scripts can carry secrets, so a
/// URL is cut before them and a script is only counted. A log that cannot be written does not fail the call.
pub(crate) fn log(root: &Path, action: &str, args: &Value, out: &Result<String, String>) {
    static ID: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    let now = || std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let id = ID.get_or_init(|| format!("browser-{}-{}", now(), std::process::id()));
    let mut kept = serde_json::Map::new();
    if let Some(url) = args["url"].as_str() {
        let url = url.split(['?', '#']).next().unwrap_or_default();
        // A user name or password before the host is dropped too.
        let url = match url.split_once("://") {
            Some((scheme, rest)) if rest.split('/').next().is_some_and(|host| host.contains('@')) => format!("{scheme}://[redacted]"),
            _ => url.to_string(),
        };
        kept.insert("url".into(), json!(url));
    }
    if let Some(js) = args["js"].as_str() {
        kept.insert("js_bytes".into(), json!(js.len()));
    }
    for k in ["key", "hold_ms"] {
        if !args[k].is_null() {
            kept.insert(k.into(), args[k].clone());
        }
    }
    let result = match out {
        Ok(_) => "OK".to_string(),
        Err(e) => serde_json::from_str::<Value>(e).ok().and_then(|v| v["error"].as_str().map(String::from)).unwrap_or_else(|| "DENIED".into()),
    };
    let (runs, dir) = (root.join("runs"), root.join("runs").join(id));
    let file = dir.join("browser.jsonl");
    // The project is writable by commands: a link planted here must not send the line elsewhere.
    let linked = |p: &Path| std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
    if linked(&runs) || std::fs::create_dir_all(&dir).is_err() || linked(&dir) || linked(&file) {
        return;
    }
    if let Ok(mut f) = std::fs::OpenOptions::new().append(true).create(true).open(file) {
        let line = json!({"at": now(), "action": action, "args": kept, "result": result});
        let _ = std::io::Write::write_all(&mut f, format!("{line}\n").as_bytes());
    }
}

/// No browser off Linux and Windows. The URL and script are still checked, so a refusal reads the same everywhere.
#[cfg(not(any(target_os = "linux", windows)))]
#[allow(clippy::too_many_arguments)]
fn attempt(
    policy: &Policy,
    _: &mut bool,
    root: &Path,
    _: Option<&Path>,
    _: bool,
    name: &str,
    args: &Value,
    _: &mut dyn FnMut(&str) -> bool,
    _: &AtomicBool,
) -> Result<String, String> {
    let arg = |k: &str| args.get(k).and_then(Value::as_str).ok_or_else(|| format!("missing string argument '{k}'"));
    match name {
        "browser_open" => drop(allowed(arg("url")?, root, policy)?),
        "browser_eval" => check_js(arg("js")?)?,
        _ => {}
    }
    Err("browser tools are not built for this platform yet".into())
}

#[cfg(any(target_os = "linux", windows))]
#[allow(clippy::too_many_arguments)]
fn attempt(
    policy: &Policy,
    logged: &mut bool,
    root: &Path,
    outputs: Option<&Path>,
    vision: bool,
    name: &str,
    args: &Value,
    approve: &mut dyn FnMut(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let arg = |k: &str| args.get(k).and_then(Value::as_str).ok_or_else(|| format!("missing string argument '{k}'"));
    let op = match name {
        "browser_open" => Op::Open(allowed(arg("url")?, root, policy)?),
        "browser_text" => Op::Text,
        "browser_screenshot" => Op::Screenshot(outputs.map(Path::to_path_buf), vision),
        "browser_inspect" => Op::Inspect,
        "browser_key" => Op::Key(key(arg("key")?)?, args.get("hold_ms").and_then(Value::as_u64).unwrap_or(50).min(MAX_HOLD_MS)),
        "browser_eval" => {
            let js = arg("js")?;
            check_js(js)?;
            Op::Eval(js.into())
        }
        other => return Err(format!("unknown tool: {other}")),
    };
    let target = match &op {
        Op::Open(url) => format!("{name} {url}"),
        Op::Key(k, ms) => format!("{name} {} {ms}ms", k.code),
        Op::Eval(js) => format!("{name} {js}"),
        _ => name.to_string(),
    };
    // As for fetch: a query string can carry a token, so it is not logged.
    let in_log = match &op {
        Op::Open(_) => target.split(['?', '#']).next().unwrap_or_default().to_string(),
        _ => target.clone(),
    };
    let mut permit = || {
        *logged = true;
        let question = format!("run a headless browser (not sandboxed): {target}?");
        // It runs outside the sandbox, so no mode or allow rule starts it unasked.
        policy.permit(Action::Shell, &target, &in_log, Risk::Always, Some(Confirm { question: &question, approve: &mut *approve, cancel }))
    };
    imp::run(op, root, &|url| allowed(url, root, policy), &mut permit, cancel)
}

// Platforms other than Linux and Windows parse no operation; the fields are read only by the implementations.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
enum Op {
    Open(String),
    Text,
    Screenshot(Option<PathBuf>, bool),
    Inspect,
    Key(Key, u64),
    Eval(String),
}

#[cfg(any(target_os = "linux", windows))]
mod imp {
    use std::fs;
    use std::io::{BufRead, BufReader, Write};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
    use std::sync::Mutex;
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use super::*;

    const TIMEOUT: Duration = Duration::from_secs(10);
    const MAX_MESSAGE_BYTES: u64 = 32 * 1024 * 1024;

    /// One page, kept between turns. Never dropped at exit: the closed pipe ends the browser then.
    // shortcut: its profile folder stays in the temp folder after exit; sweep old ones if that adds up.
    static SESSION: Mutex<Option<Session>> = Mutex::new(None);

    /// The command line shared by every platform. Everything but the two pipe names goes to a proxy nothing listens on.
    pub(super) fn switches(dir: &Path) -> Vec<String> {
        [
            "--headless",
            "--remote-debugging-pipe",
            "--no-first-run",
            "--window-size=1280,720",
            "--proxy-server=http://127.0.0.1:1",
            "--proxy-bypass-list=<-loopback>;localhost;127.0.0.1",
            "--force-webrtc-ip-handling-policy=disable_non_proxied_udp",
        ]
        .into_iter()
        .map(String::from)
        .chain([format!("--user-data-dir={}", dir.display())])
        .collect()
    }

    /// The visible browser: its own kept profile, no proxy, and never the desktop's keyring.
    fn web_switches(dir: &Path) -> Vec<String> {
        ["--remote-debugging-pipe", "--no-first-run", "--no-default-browser-check", "--password-store=basic", "--disable-sync"]
            .into_iter()
            .map(String::from)
            .chain([format!("--user-data-dir={}", dir.display())])
            .collect()
    }

    fn unique(prefix: &str) -> String {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
        format!("{prefix}-{stamp}-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst))
    }

    /// A new folder only this user can enter (on Windows the temp folder's own permissions apply).
    #[cfg(unix)]
    fn create_private_dir(dir: &Path) -> std::io::Result<()> {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(dir)
    }

    #[cfg(not(unix))]
    fn create_private_dir(dir: &Path) -> std::io::Result<()> {
        fs::create_dir(dir)
    }

    /// A new file only this user can read (on Windows the folder's own permissions apply).
    fn create_private(path: &Path) -> std::io::Result<fs::File> {
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        options.open(path)
    }

    struct Session {
        proc: os::Proc,
        dir: PathBuf,
        root: PathBuf,
        tx: fs::File,
        rx: Receiver<Value>,
        id: u64,
        target: Option<String>,
        seen: Seen,
        /// The profile is kept: the visible browser's.
        keep: bool,
        /// The user approved a local address as the last one opened.
        local_ok: bool,
        /// The script world that holds the numbered elements, out of the page's reach, and the controls in it.
        world: Value,
        controls: Vec<Control>,
    }

    const MAX_ENTRIES: usize = 20;
    const MAX_ENTRY_BYTES: usize = 200;
    const MAX_REPORT_BYTES: usize = 6000;

    /// What the page reported since it was opened.
    // shortcut: events between calls wait in an unbounded channel; drain on a thread if a noisy page grows it.
    #[derive(Default)]
    struct Seen {
        console: Vec<Value>,
        failed: Vec<Value>,
        /// Requests still open: id to URL.
        open: std::collections::HashMap<String, String>,
    }

    impl Seen {
        fn error(&mut self, level: &str, text: &str) {
            if self.console.len() < MAX_ENTRIES {
                self.console.push(json!({"level": level, "text": cut(text.to_string(), MAX_ENTRY_BYTES)}));
            }
        }

        fn fail(&mut self, url: &str, status: u64) {
            if self.failed.len() < MAX_ENTRIES {
                self.failed.push(json!({"url": cut(url.to_string(), MAX_ENTRY_BYTES), "status": status}));
            }
        }

        fn note(&mut self, message: &Value) {
            let p = &message["params"];
            let id = p["requestId"].as_str().unwrap_or_default();
            match message["method"].as_str().unwrap_or_default() {
                "Runtime.consoleAPICalled" if matches!(p["type"].as_str(), Some("error" | "assert")) => {
                    let words: Vec<String> = p["args"].as_array().into_iter().flatten().map(|a| match (a["value"].as_str(), a["description"].as_str()) {
                        (Some(text), _) | (None, Some(text)) => text.to_string(),
                        _ => a["value"].to_string(),
                    }).collect();
                    self.error("error", &words.join(" "));
                }
                "Runtime.exceptionThrown" => {
                    let e = &p["exceptionDetails"];
                    self.error("exception", e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or("error"));
                }
                // Network entries are already in `failed`.
                "Log.entryAdded" if p["entry"]["level"] == "error" && p["entry"]["source"] != "network" => self.error("error", p["entry"]["text"].as_str().unwrap_or_default()),
                "Network.requestWillBeSent" if self.open.len() < 1000 => {
                    self.open.insert(id.into(), p["request"]["url"].as_str().unwrap_or_default().into());
                }
                "Network.responseReceived" => {
                    if let Some(status) = p["response"]["status"].as_u64().filter(|s| *s >= 400) {
                        self.fail(p["response"]["url"].as_str().unwrap_or_default(), status);
                    }
                }
                "Network.loadingFinished" => {
                    self.open.remove(id);
                }
                "Network.loadingFailed" => {
                    if let Some(url) = self.open.remove(id) {
                        self.fail(&url, 0);
                    }
                }
                _ => {}
            }
        }
    }

    impl Drop for Session {
        fn drop(&mut self) {
            if self.keep {
                // Let it save its profile; it closes the pipe when done.
                let until = Instant::now() + Duration::from_secs(3);
                let _ = self.write(None, "Browser.close", json!({}));
                while Instant::now() < until && !matches!(self.rx.recv_timeout(Duration::from_millis(50)), Err(RecvTimeoutError::Disconnected)) {}
            }
            self.proc.kill();
            if !self.keep {
                let _ = fs::remove_dir_all(&self.dir);
            }
        }
    }

    impl Session {
        /// `profile` starts the visible browser on that folder; without it, the headless one on a new folder.
        fn start(bin: &Path, root: &Path, profile: Option<&Path>, cancel: &AtomicBool) -> Result<Session, String> {
            let fail = |e: std::io::Error| format!("cannot start the browser: {e}");
            let dir = profile.map_or_else(|| std::env::temp_dir().join(unique("bribey-browser")), Path::to_path_buf);
            if profile.is_none() || !dir.is_dir() {
                create_private_dir(&dir).map_err(fail)?;
            }
            let switches = if profile.is_some() { web_switches(&dir) } else { switches(&dir) };
            let (proc, tx, rx) = os::launch(bin, &dir, &switches).map_err(fail)?;
            let (send, receive) = mpsc::channel();
            std::thread::spawn(move || {
                let mut reader = BufReader::new(rx);
                loop {
                    let mut message = Vec::new();
                    let read = std::io::Read::take(&mut reader, MAX_MESSAGE_BYTES).read_until(0, &mut message);
                    if read.is_err() || message.pop() != Some(0) {
                        return;
                    }
                    let Ok(value) = serde_json::from_slice(&message) else { return };
                    if send.send(value).is_err() {
                        return;
                    }
                }
            });
            let mut s = Session { proc, dir, root: root.into(), tx, rx: receive, id: 0, target: None, seen: Seen::default(), keep: profile.is_some(), local_ok: false, world: Value::Null, controls: Vec::new() };
            // A tab of our own: the startup one may not be there yet.
            let page = s.send("Target.createTarget", json!({"url": "about:blank"}), TIMEOUT, cancel)?;
            let attached = s.send("Target.attachToTarget", json!({"targetId": page["targetId"], "flatten": true}), TIMEOUT, cancel)?;
            s.send("Browser.setDownloadBehavior", json!({"behavior": "deny"}), TIMEOUT, cancel)?;
            s.target = Some(attached["sessionId"].as_str().ok_or("cannot attach to the page")?.into());
            if cfg!(windows) {
                // Windows would connect to a file:// share (SMB, outside the proxy). Every page and frame, popups
                // included, is paused at its first file:// request and answered by `answer`.
                s.request(None, "Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}), TIMEOUT, cancel)?;
                s.send("Fetch.enable", json!({"patterns": [{"urlPattern": "file://*"}]}), TIMEOUT, cancel)?;
            }
            for domain in ["Page.enable", "Runtime.enable", "Log.enable", "Network.enable"] {
                s.send(domain, json!({}), TIMEOUT, cancel)?;
            }
            Ok(s)
        }

        fn write(&mut self, session: Option<&str>, method: &str, params: Value) -> Result<u64, String> {
            self.id += 1;
            let mut message = json!({"id": self.id, "method": method, "params": params});
            if let Some(session) = session {
                message["sessionId"] = json!(session);
            }
            self.tx.write_all(format!("{message}\0").as_bytes()).map_err(|e| format!("the browser is gone: {e}"))?;
            Ok(self.id)
        }

        /// A new page or frame starts paused: it gets the same file:// check as the first page, then runs.
        fn attached(&mut self, message: &Value) -> Result<(), String> {
            let Some(session) = message["params"]["sessionId"].as_str().map(String::from) else { return Ok(()) };
            self.write(Some(&session), "Fetch.enable", json!({"patterns": [{"urlPattern": "file://*"}]}))?;
            self.write(Some(&session), "Runtime.runIfWaitingForDebugger", json!({}))?;
            Ok(())
        }

        /// Answers a paused file:// request: a share (a host in the URL) is failed, so it never reaches the network.
        fn answer(&mut self, message: &Value) -> Result<(), String> {
            let id = message["params"]["requestId"].clone();
            let url = message["params"]["request"]["url"].as_str().unwrap_or_default();
            let session = message["sessionId"].as_str().map(String::from);
            let (method, params) = if share(url) {
                ("Fetch.failRequest", json!({"requestId": id, "errorReason": "AccessDenied"}))
            } else {
                ("Fetch.continueRequest", json!({"requestId": id}))
            };
            self.write(session.as_deref(), method, params).map(drop)
        }

        /// Handles one incoming message, waiting a short while for it.
        fn pump(&mut self, until: Instant, cancel: &AtomicBool) -> Result<Option<Value>, String> {
            if cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }
            if Instant::now() > until {
                return Err("the browser did not answer in time".into());
            }
            let message = match self.rx.recv_timeout(Duration::from_millis(50)) {
                Ok(m) => m,
                Err(RecvTimeoutError::Timeout) => return Ok(None),
                Err(RecvTimeoutError::Disconnected) => return Err("the browser closed".into()),
            };
            self.seen.note(&message);
            // An open alert blocks the page.
            if message["method"] == "Page.javascriptDialogOpening" {
                let page = self.target.clone();
                self.write(page.as_deref(), "Page.handleJavaScriptDialog", json!({"accept": false}))?;
            }
            match message["method"].as_str() {
                Some("Target.attachedToTarget") => self.attached(&message)?,
                Some("Fetch.requestPaused") => self.answer(&message)?,
                _ => {}
            }
            Ok(Some(message))
        }

        fn send(&mut self, method: &str, params: Value, wait: Duration, cancel: &AtomicBool) -> Result<Value, String> {
            let session = self.target.clone();
            self.request(session.as_deref(), method, params, wait, cancel)
        }

        /// A command to the browser (no session) or to one page, waiting for its answer.
        fn request(&mut self, session: Option<&str>, method: &str, params: Value, wait: Duration, cancel: &AtomicBool) -> Result<Value, String> {
            let id = self.write(session, method, params)?;
            let until = Instant::now() + wait;
            loop {
                if let Some(mut m) = self.pump(until, cancel)? {
                    if m["id"].as_u64() == Some(id) {
                        return match m["error"]["message"].as_str() {
                            Some(why) => Err(format!("browser: {why}")),
                            None => Ok(m["result"].take()),
                        };
                    }
                }
            }
        }

        fn evaluate(&mut self, js: &str, cancel: &AtomicBool) -> Result<Value, String> {
            let mut out = self.send("Runtime.evaluate", json!({"expression": js, "returnByValue": true, "timeout": 5000}), TIMEOUT, cancel)?;
            if let Some(e) = out.get("exceptionDetails") {
                let why = e["exception"]["description"].as_str().or(e["text"].as_str()).unwrap_or("error");
                return Err(cut(format!("the script failed: {why}"), MAX_EVAL_BYTES));
            }
            Ok(out["result"]["value"].take())
        }

        /// Refuses to go on when the page has moved somewhere `browser_open` would not have opened.
        fn here(&mut self, allowed: &dyn Fn(&str) -> Result<String, String>, cancel: &AtomicBool) -> Result<(), String> {
            let tree = self.send("Page.getFrameTree", json!({}), TIMEOUT, cancel)?;
            let url = tree["frameTree"]["frame"]["url"].as_str().unwrap_or_default();
            allowed(url).map(drop).map_err(|why| format!("the page is now at an address that cannot be read ({why}); call browser_open again"))
        }

        fn open(&mut self, url: &str, cancel: &AtomicBool) -> Result<String, String> {
            let until = Instant::now() + TIMEOUT;
            // Leave the old page first and read what it still had queued, so none of it is counted for the new one.
            self.send("Page.navigate", json!({"url": "about:blank"}), TIMEOUT, cancel)?;
            self.evaluate("0", cancel)?;
            self.seen = Seen::default();
            let went = self.send("Page.navigate", json!({"url": url}), TIMEOUT, cancel)?;
            if let Some(why) = went["errorText"].as_str() {
                return Err(format!("the page did not load: {why}"));
            }
            // Polled, not the load event: one left over from the page before would end the wait early.
            while self.evaluate("document.readyState", cancel)? != "complete" {
                if Instant::now() > until {
                    return Err("the page did not finish loading in 10 s".into());
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let title = self.evaluate("document.title", cancel)?;
            let size = self.send("Page.getLayoutMetrics", json!({}), TIMEOUT, cancel)?;
            let title = cut(title.as_str().unwrap_or_default().to_string(), 300);
            Ok(json!({"title": title, "width": size["cssContentSize"]["width"], "height": size["cssContentSize"]["height"]}).to_string())
        }

        fn inspect(&mut self, cancel: &AtomicBool) -> Result<String, String> {
            // Give requests still in flight a moment, then report what is known.
            // The evaluate reads what is already queued; then wait for open requests.
            self.evaluate("0", cancel)?;
            let until = Instant::now() + Duration::from_secs(2);
            while !self.seen.open.is_empty() && Instant::now() < until {
                self.pump(until + TIMEOUT, cancel)?;
            }
            // The largest canvas. It is copied first, so its own context is not touched; a tainted one cannot be read.
            const PAGE: &str = "(() => {
                const c = [...document.querySelectorAll('canvas')].sort((a, b) => b.width * b.height - a.width * a.height)[0];
                let canvas = null;
                if (c) {
                    canvas = {width: c.width, height: c.height, nonblank_pixels: null};
                    try {
                        const t = document.createElement('canvas');
                        t.width = c.width; t.height = c.height;
                        const x = t.getContext('2d');
                        x.drawImage(c, 0, 0);
                        const d = x.getImageData(0, 0, c.width, c.height).data;
                        let n = 0;
                        for (let i = 3; i < d.length; i += 4) if (d[i]) n++;
                        canvas.nonblank_pixels = n;
                    } catch (e) {}
                }
                return {title: document.title.slice(0, 300), url: location.href.slice(0, 500),
                    text_length: document.body ? document.body.innerText.length : 0,
                    element_count: document.getElementsByTagName('*').length, canvas};
            })()";
            let mut page = self.evaluate(PAGE, cancel)?;
            page["console_errors"] = json!(self.seen.console);
            page["failed_requests"] = json!(self.seen.failed);
            // Whole entries are dropped so the result stays valid JSON under the tool limit.
            while page.to_string().len() > MAX_REPORT_BYTES {
                let longer = if self_len(&page, "console_errors") >= self_len(&page, "failed_requests") { "console_errors" } else { "failed_requests" };
                if page[longer].as_array_mut().and_then(Vec::pop).is_none() {
                    break;
                }
            }
            Ok(page.to_string())
        }

        /// The address of the page, if `browser_web` may show it.
        fn web_here(&mut self, denied: &dyn Fn(&str) -> bool, cancel: &AtomicBool) -> Result<(String, Value), String> {
            let tree = self.send("Page.getFrameTree", json!({}), TIMEOUT, cancel)?;
            let frame = &tree["frameTree"]["frame"];
            let url = frame["url"].as_str().unwrap_or_default().to_string();
            if !(url.starts_with("https://") || url.starts_with("http://")) || denied(&url) {
                return Err("refused: the page is now at an address that may not be read; open another url".into());
            }
            if !self.local_ok && url::Url::parse(&url).map_or(true, |u| local(&u)) {
                return Err("refused: the page moved to an address on this computer or network; open that url if the user wants it".into());
            }
            Ok((url, frame["id"].clone()))
        }

        fn in_world(&mut self, js: &str, cancel: &AtomicBool) -> Result<Value, String> {
            let params = json!({"expression": js, "contextId": self.world, "returnByValue": true, "userGesture": true, "timeout": 5000});
            let out = self.send("Runtime.evaluate", params, TIMEOUT, cancel)?;
            if out.get("exceptionDetails").is_some() {
                return Err("the page could not be read; read it again".into());
            }
            Ok(out["result"]["value"].clone())
        }

        /// Waits for a page that is loading, but shows a slow one as it is.
        fn settle(&mut self, cancel: &AtomicBool) -> Result<(), String> {
            let until = Instant::now() + TIMEOUT;
            loop {
                std::thread::sleep(Duration::from_millis(400));
                match self.evaluate("document.readyState", cancel) {
                    Ok(state) if state == "complete" => return Ok(()),
                    // The script's page can go away under it.
                    Err(e) if gone(&e) || e == "cancelled" => return Err(e),
                    _ if Instant::now() > until => return Ok(()),
                    _ => {}
                }
            }
        }

        fn web_read(&mut self, find: &str, denied: &dyn Fn(&str) -> bool, cancel: &AtomicBool) -> Result<String, String> {
            self.controls.clear();
            let (_, frame) = self.web_here(denied, cancel)?;
            let world = self.send("Page.createIsolatedWorld", json!({"frameId": frame, "worldName": "bribey"}), TIMEOUT, cancel)?;
            self.world = world["executionContextId"].clone();
            self.in_world(include_str!("browser_page.js"), cancel)?;
            let page = self.in_world(&format!("bribey.read({}, {})", json!(find), crate::desktop::MAX_CONTROLS), cancel)?;
            // Checked after the read too: the page can move in between.
            let (url, _) = self.web_here(denied, cancel)?;
            let controls: Vec<Control> = serde_json::from_value(page["controls"].clone()).map_err(|_| "the page could not be read; read it again")?;
            self.controls = controls.into_iter().map(|mut c| {
                c.secret |= c.role.ends_with("field") && password_label(&c.label);
                c.tidy()
            }).collect();
            let text = cut(crate::tools::visible_text(page["text"].as_str().unwrap_or_default()), 3000);
            let more = if page["more"] == true { "[more controls not shown: read again with find]\n" } else { "" };
            // Long lists are cut by the tool's own limit, so the controls come first.
            Ok(format!("{} ({})\ncontrols:\n{}{more}text:\n{text}", line(page["title"].as_str().unwrap_or_default(), 200), line(&url, 300), numbered(&self.controls)))
        }

        fn web_act(&mut self, action: &str, i: usize, args: &Value, cancel: &AtomicBool) -> Result<(), String> {
            let c = self.controls[i].clone();
            let text = args["text"].as_str().unwrap_or_default();
            let call = format!("bribey.act({i}, {}, {})", json!(action), json!(text));
            let was = self.in_world(&format!("bribey.control({i})"), cancel).unwrap_or_default();
            let now = serde_json::from_value::<Control>(was).map(Control::tidy).ok();
            if now.is_none_or(|now| !now.same(&c)) {
                return Err("that control changed since it was read; read the page again".into());
            }
            match self.in_world(&call, cancel)?.as_str() {
                Some("done") => Ok(()),
                Some("focused") if action == "key" => self.press(&key(args["key"].as_str().unwrap_or_default())?, 50, cancel),
                Some("focused") if text.is_empty() => self.press(&key("Backspace")?, 50, cancel),
                Some("focused") => self.send("Input.insertText", json!({"text": text}), TIMEOUT, cancel).map(drop),
                _ => Err("this control does not take that action".into()),
            }
        }

        fn press(&mut self, k: &Key, ms: u64, cancel: &AtomicBool) -> Result<(), String> {
            let event = |kind: &str, text: &str| json!({"type": kind, "key": k.key, "code": k.code, "windowsVirtualKeyCode": k.vk, "text": text});
            self.send("Input.dispatchKeyEvent", event("keyDown", &k.text), TIMEOUT, cancel)?;
            let until = Instant::now() + Duration::from_millis(ms);
            while Instant::now() < until && !cancel.load(Ordering::SeqCst) {
                std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
            }
            self.send("Input.dispatchKeyEvent", event("keyUp", ""), TIMEOUT, cancel).map(drop)
        }

        fn act(&mut self, op: &Op, allowed: &dyn Fn(&str) -> Result<String, String>, cancel: &AtomicBool) -> Result<String, String> {
            match op {
                Op::Open(url) => {
                    let out = self.open(url, cancel)?;
                    self.here(allowed, cancel)?;
                    Ok(out)
                }
                Op::Key(k, ms) => {
                    self.press(k, *ms, cancel)?;
                    Ok(format!("held {} for {ms} ms", k.code))
                }
                // The address is checked on both sides of the read: the page can move between them.
                Op::Text => {
                    self.here(allowed, cancel)?;
                    let text = self.evaluate("document.body ? document.body.innerText : ''", cancel)?;
                    self.here(allowed, cancel)?;
                    Ok(cut(text.as_str().unwrap_or_default().to_string(), MAX_TEXT_BYTES))
                }
                Op::Eval(js) => {
                    self.here(allowed, cancel)?;
                    let value = self.evaluate(js, cancel)?;
                    self.here(allowed, cancel)?;
                    Ok(cut(value.to_string(), MAX_EVAL_BYTES))
                }
                Op::Inspect => {
                    self.here(allowed, cancel)?;
                    let out = self.inspect(cancel)?;
                    self.here(allowed, cancel)?;
                    Ok(out)
                }
                Op::Screenshot(folder, vision) => {
                    self.here(allowed, cancel)?;
                    let shot = self.send("Page.captureScreenshot", json!({"format": "png"}), TIMEOUT, cancel)?;
                    self.here(allowed, cancel)?;
                    let png = base64(shot["data"].as_str().ok_or("the browser sent no image")?).ok_or("the browser sent a bad image")?;
                    let folder = folder.clone().unwrap_or_else(std::env::temp_dir);
                    // Canonical, so the path is the one `read` recognises.
                    let path = fs::create_dir_all(&folder)
                        .and_then(|()| fs::canonicalize(&folder))
                        .map_err(|e| format!("cannot save the screenshot: {e}"))?
                        .join(format!("{}.png", unique("screenshot")));
                    create_private(&path)
                        .and_then(|mut f| f.write_all(&png))
                        .map_err(|e| format!("cannot save the screenshot: {e}"))?;
                    Ok(json!({"image_ref": path, "path": path, "bytes": png.len(), "image_for_user": true, "image_sent_to_model": vision}).to_string())
                }
            }
        }
    }

    fn self_len(page: &Value, key: &str) -> usize {
        page[key].as_array().map_or(0, Vec::len)
    }

    fn base64(text: &str) -> Option<Vec<u8>> {
        let (mut out, mut bits, mut have) = (Vec::with_capacity(text.len() / 4 * 3), 0u32, 0);
        for c in text.bytes().take_while(|c| *c != b'=') {
            let six = match c {
                b'A'..=b'Z' => c - b'A',
                b'a'..=b'z' => c - b'a' + 26,
                b'0'..=b'9' => c - b'0' + 52,
                b'+' => 62,
                b'/' => 63,
                _ => return None,
            };
            bits = (bits << 6) | u32::from(six);
            have += 6;
            if have >= 8 {
                have -= 8;
                out.push((bits >> have) as u8);
            }
        }
        Some(out)
    }

    pub(super) fn run(
        op: Op,
        root: &Path,
        allowed: &dyn Fn(&str) -> Result<String, String>,
        permit: &mut dyn FnMut() -> Result<(), String>,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        let mut slot = SESSION.lock().unwrap_or_else(|e| e.into_inner());
        // Another project's page is not this project's to read.
        if slot.as_ref().is_some_and(|s| s.root != root) {
            *slot = None;
        }
        let bin = match (&op, slot.is_some()) {
            (Op::Open(_), false) => Some(os::find()?),
            (_, false) => return Err(NO_PAGE.into()),
            _ => None,
        };
        permit()?;
        if let Some(bin) = bin {
            *slot = Some(Session::start(&bin, root, None, cancel)?);
        }
        let session = slot.as_mut().ok_or(NO_PAGE)?;
        let out = session.act(&op, allowed, cancel);
        // A hung or dead browser is not reused.
        if out.as_ref().is_err_and(|e| gone(e)) {
            *slot = None;
        }
        out
    }

    /// The last: the user closed the tab.
    fn gone(e: &str) -> bool {
        ["did not answer", "browser closed", "is gone", "Session with given id not found"].iter().any(|why| e.contains(why))
    }

    /// The visible browser, kept between turns next to the headless one.
    static WEB: Mutex<Option<Session>> = Mutex::new(None);

    pub(super) fn web(ask: &mut Asker, profile: &Path, args: &Value) -> Result<String, String> {
        let action = args["action"].as_str().ok_or("missing string argument 'action'")?;
        let (policy, cancel) = (ask.policy, ask.cancel);
        // A page that a rule denies is not read, however the browser got there.
        let denied = |url: &str| policy.denies(Action::Web, url);
        let mut slot = WEB.lock().unwrap_or_else(|e| e.into_inner());
        if action == "open" {
            let url = public_url(args["url"].as_str().ok_or("missing string argument 'url'")?)?;
            let bin = if slot.is_none() { Some(os::find()?) } else { None };
            // The first page also takes the browser off the local network guard, so that is always asked once.
            let start = if bin.is_some() { "start Bribey's own browser with internet access, " } else { "" };
            ask.permit(Action::Web, url.as_str(), if bin.is_some() || local(&url) { Risk::Always } else { Risk::Routine }, &format!("{start}open {url} and send the page's text to the model?"))?;
            if let Some(bin) = bin {
                let session = Session::start(&bin, Path::new(""), Some(profile), cancel);
                *slot = Some(session.map_err(|e| if gone(&e) { "the browser did not start; its profile is in use by another Bribey, or by one that is just closing. Close that one or try again".into() } else { e })?);
            }
            let session = slot.as_mut().ok_or(NO_WEB)?;
            session.local_ok = local(&url);
            let out = (|| {
                let went = session.send("Page.navigate", json!({"url": url.as_str()}), Duration::from_secs(30), cancel)?;
                if let Some(why) = went["errorText"].as_str() {
                    return Err(format!("the page did not load: {why}"));
                }
                session.settle(cancel)?;
                session.web_read("", &denied, cancel)
            })();
            return finish(&mut slot, out);
        }
        if !matches!(action, "read" | "click" | "type" | "key") {
            return Err("action must be open, read, click, type or key".into());
        }
        let session = slot.as_mut().ok_or(NO_WEB)?;
        let out = (|| {
            let (url, _) = session.web_here(&denied, cancel)?;
            let at = url.split(['?', '#']).next().unwrap_or_default().to_string();
            if action == "read" {
                ask.permit(Action::App, &format!("read {at}"), Risk::Routine, &format!("read {at} and send its text to the model?"))?;
                return session.web_read(args["find"].as_str().unwrap_or_default(), &denied, cancel);
            }
            let (i, control) = pick(&session.controls, args)?;
            let name = args["key"].as_str().unwrap_or_default();
            match action {
                "type" => drop(typed(args)?),
                "key" => drop(key(name)?),
                _ => {}
            }
            let (target, shown) = describe(action, control, args);
            let risk = if control.confirm(action, name) { Risk::Always } else { Risk::Routine };
            ask.permit(Action::App, &format!("{target} on {at}"), risk, &format!("{shown} on {at} and send the new page to the model?"))?;
            session.web_act(action, i, args, cancel)?;
            session.settle(cancel)?;
            Ok(format!("done: {target}\n{}", session.web_read("", &denied, cancel)?))
        })();
        finish(&mut slot, out)
    }

    const NO_WEB: &str = "no page is open; call browser_web with action open first";

    fn finish(slot: &mut Option<Session>, out: Result<String, String>) -> Result<String, String> {
        match out {
            Err(e) if gone(&e) => {
                *slot = None;
                Err("the browser window was closed; call browser_web with action open again".into())
            }
            out => out,
        }
    }

    #[cfg(target_os = "linux")]
    pub(super) mod os {
        use std::fs;
        use std::io;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        use std::path::{Path, PathBuf};
        use std::process::{Child, Command, Stdio};

        pub(in crate::browser::imp) fn find() -> Result<PathBuf, String> {
            const BRAVE: &str = "/opt/brave.com/brave/brave";
            const ON_PATH: [&str; 2] = ["google-chrome", "chromium"];
            let path = std::env::var_os("PATH").unwrap_or_default();
            std::iter::once(PathBuf::from(BRAVE))
                .chain(ON_PATH.iter().flat_map(|bin| std::env::split_paths(&path).filter(|d| d.is_absolute()).map(move |d| d.join(bin))))
                .find(|p| p.is_file())
                .ok_or_else(|| format!("no browser found: looked at {BRAVE}, then {} on PATH", ON_PATH.join(" and ")))
        }

        fn pipe() -> io::Result<(OwnedFd, OwnedFd)> {
            let mut fds = [0; 2];
            // SAFETY: pipe2 fills the two-element array.
            if unsafe { libc::pipe2(fds.as_mut_ptr(), libc::O_CLOEXEC) } != 0 {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: both are new descriptors owned by nothing else. Moved above 4 so the dup2 below cannot collide.
            let high = |fd| unsafe {
                let old = OwnedFd::from_raw_fd(fd);
                match libc::fcntl(old.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 10) {
                    -1 => Err(io::Error::last_os_error()),
                    new => Ok(OwnedFd::from_raw_fd(new)),
                }
            };
            Ok((high(fds[0])?, high(fds[1])?))
        }

        /// The browser process, in its own process group. It is killed with the group.
        pub(in crate::browser::imp) struct Proc(Child);

        impl Proc {
            pub(in crate::browser::imp) fn kill(&mut self) {
                // SAFETY: the child leads its own process group and has not been waited for.
                unsafe { libc::killpg(self.0.id() as i32, libc::SIGKILL) };
                let _ = self.0.wait();
            }
        }

        /// Starts the browser with its pipe as descriptors 3 and 4. Returns the browser, the write end and the read end.
        pub(in crate::browser::imp) fn launch(bin: &Path, dir: &Path, switches: &[String]) -> io::Result<(Proc, fs::File, fs::File)> {
            let (child_in, tx) = pipe()?;
            let (rx, child_out) = pipe()?;
            let (a, b) = (child_in.as_raw_fd(), child_out.as_raw_fd());
            let mut command = Command::new(bin);
            command
                .args(switches)
                // No provider keys or tokens for the browser.
                .env_clear()
                // The rest only says where the screen is.
                .envs(["PATH", "LANG", "LC_ALL", "DISPLAY", "XAUTHORITY", "WAYLAND_DISPLAY", "XDG_RUNTIME_DIR"].iter().filter_map(|k| std::env::var_os(k).map(|v| (k, v))))
                .env("HOME", dir)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .process_group(0);
            // SAFETY: dup2 is async-signal-safe and the descriptors stay open until spawn returns.
            unsafe {
                command.pre_exec(move || {
                    if libc::dup2(a, 3) < 0 || libc::dup2(b, 4) < 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = command.spawn()?;
            drop((child_in, child_out));
            Ok((Proc(child), fs::File::from(tx), fs::File::from(rx)))
        }
    }

    #[cfg(windows)]
    pub(super) mod os {
        use std::ffi::{c_void, OsStr};
        use std::fs;
        use std::io;
        use std::mem::{size_of, size_of_val, zeroed};
        use std::os::windows::ffi::OsStrExt;
        use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
        use std::path::{Path, PathBuf};
        use std::ptr::{null, null_mut};

        use crate::browser::SPAWN_LOCK;
        use windows_sys::Win32::Foundation::{SetHandleInformation, HANDLE, HANDLE_FLAG_INHERIT, INVALID_HANDLE_VALUE};
        use windows_sys::Win32::Security::SECURITY_ATTRIBUTES;
        use windows_sys::Win32::System::JobObjects::{
            AssignProcessToJobObject, CreateJobObjectW, JobObjectExtendedLimitInformation, SetInformationJobObject, TerminateJobObject,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
        };
        use windows_sys::Win32::System::Pipes::CreatePipe;
        use windows_sys::Win32::System::Threading::{
            CreateProcessW, DeleteProcThreadAttributeList, InitializeProcThreadAttributeList, ResumeThread, UpdateProcThreadAttribute,
            WaitForSingleObject, CREATE_NO_WINDOW, CREATE_SUSPENDED, CREATE_UNICODE_ENVIRONMENT, EXTENDED_STARTUPINFO_PRESENT,
            LPPROC_THREAD_ATTRIBUTE_LIST, PROCESS_INFORMATION, STARTUPINFOEXW,
        };

        /// PROC_THREAD_ATTRIBUTE_HANDLE_LIST: the child inherits only the handles listed, not every inheritable one.
        const PROC_THREAD_ATTRIBUTE_HANDLE_LIST: usize = 0x0002_0002;
        /// The C runtime's descriptor flags: open, and a pipe.
        const FOPEN_PIPE: u8 = 0x01 | 0x08;
        const WAIT_MS: u32 = 5000;

        const INSTALLED: [&str; 3] = [r"Google\Chrome\Application\chrome.exe", r"Microsoft\Edge\Application\msedge.exe", r"Chromium\Application\chrome.exe"];
        const ON_PATH: [&str; 3] = ["chrome.exe", "msedge.exe", "chromium.exe"];

        /// Chrome, then Edge, then Chromium: the install folders first, then absolute PATH folders.
        pub(in crate::browser) fn find() -> Result<PathBuf, String> {
            let install: Vec<PathBuf> = ["ProgramFiles", "ProgramFiles(x86)", "LOCALAPPDATA"].iter().filter_map(std::env::var_os).map(PathBuf::from).collect();
            let path = std::env::var_os("PATH").unwrap_or_default();
            search(&install, &path).ok_or_else(|| "no browser found: looked for Chrome, Edge or Chromium under Program Files, Program Files (x86), LOCALAPPDATA and PATH".into())
        }

        pub(in crate::browser) fn search(install: &[PathBuf], path: &OsStr) -> Option<PathBuf> {
            let folders: Vec<PathBuf> = std::env::split_paths(path).filter(|d| d.is_absolute()).collect();
            install
                .iter()
                .flat_map(|root| INSTALLED.iter().map(move |rel| root.join(rel)))
                .chain(folders.iter().flat_map(|dir| ON_PATH.iter().map(move |bin| dir.join(bin))))
                .find(|p| p.is_file())
        }

        fn last_error() -> io::Error {
            io::Error::last_os_error()
        }

        /// (read, write). Neither end is inheritable: `with_inheritable` makes the child's end inheritable for one spawn.
        fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
            let attributes = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 0 };
            let (mut read, mut write) = (null_mut(), null_mut());
            // SAFETY: both out-pointers are valid and the attributes live through the call.
            if unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) } == 0 {
                return Err(last_error());
            }
            // SAFETY: fresh handles that nothing else owns.
            Ok(unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) })
        }

        /// Runs `spawn` with `handles` inheritable, under SPAWN_LOCK, and clears the flag before the lock is released.
        /// The flag is cleared even when the spawn fails.
        fn with_inheritable<T>(handles: &[HANDLE], spawn: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
            let _spawn = SPAWN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let set = |flag: u32| -> io::Result<()> {
                for &handle in handles {
                    // SAFETY: the handles are open pipe ends owned by the caller; only their inherit flag changes.
                    if unsafe { SetHandleInformation(handle, HANDLE_FLAG_INHERIT, flag) } == 0 {
                        return Err(last_error());
                    }
                }
                Ok(())
            };
            let spawned = set(HANDLE_FLAG_INHERIT).and_then(|()| spawn());
            let cleared = set(0);
            let value = spawned?;
            cleared?;
            Ok(value)
        }

        /// A job that kills its processes when the last handle to it closes. This process holds the only handle.
        fn job() -> io::Result<OwnedHandle> {
            // SAFETY: null attributes and name are allowed.
            let handle = unsafe { CreateJobObjectW(null(), null()) };
            if handle.is_null() {
                return Err(last_error());
            }
            // SAFETY: a fresh handle that nothing else owns.
            let job = unsafe { OwnedHandle::from_raw_handle(handle) };
            // SAFETY: zeroed is a valid value for this plain struct.
            let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { zeroed() };
            limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
            // SAFETY: the struct is the type this information class expects, and lives through the call.
            let set = unsafe {
                SetInformationJobObject(handle, JobObjectExtendedLimitInformation, (&limits as *const JOBOBJECT_EXTENDED_LIMIT_INFORMATION).cast(), size_of_val(&limits) as u32)
            };
            if set == 0 {
                return Err(last_error());
            }
            Ok(job)
        }

        /// The browser and its job. Dropping the last handle to the job kills the browser, even if this process dies.
        pub(in crate::browser::imp) struct Proc {
            job: OwnedHandle,
            process: OwnedHandle,
        }

        impl Proc {
            pub(in crate::browser::imp) fn kill(&mut self) {
                // SAFETY: both handles are open and owned by this struct.
                unsafe {
                    TerminateJobObject(self.job.as_raw_handle(), 1);
                    WaitForSingleObject(self.process.as_raw_handle(), WAIT_MS);
                }
            }
        }

        /// A PROC_THREAD_ATTRIBUTE_LIST naming the handles the child may inherit, and nothing else.
        struct Attributes {
            buf: Vec<usize>,
        }

        impl Attributes {
            fn new(handles: &[HANDLE]) -> io::Result<Attributes> {
                let mut size = 0usize;
                // SAFETY: a size query: a null list reports the bytes needed.
                unsafe { InitializeProcThreadAttributeList(null_mut(), 1, 0, &mut size) };
                let mut buf = vec![0usize; size.div_ceil(size_of::<usize>())];
                // SAFETY: `buf` holds `size` bytes, aligned for pointers.
                if unsafe { InitializeProcThreadAttributeList(buf.as_mut_ptr().cast(), 1, 0, &mut size) } == 0 {
                    return Err(last_error());
                }
                // Initialised: from here on Drop deletes the list.
                let mut attributes = Attributes { buf };
                // SAFETY: the list is initialised and has room for one attribute; `handles` lives through the call.
                let updated = unsafe {
                    UpdateProcThreadAttribute(
                        attributes.list(),
                        0,
                        PROC_THREAD_ATTRIBUTE_HANDLE_LIST,
                        handles.as_ptr().cast(),
                        size_of_val(handles),
                        null_mut(),
                        null(),
                    )
                };
                if updated == 0 {
                    return Err(last_error());
                }
                Ok(attributes)
            }

            fn list(&mut self) -> LPPROC_THREAD_ATTRIBUTE_LIST {
                self.buf.as_mut_ptr().cast()
            }
        }

        impl Drop for Attributes {
            fn drop(&mut self) {
                let list = self.list();
                // SAFETY: the list was initialised in `new` and is deleted once.
                unsafe { DeleteProcThreadAttributeList(list) };
            }
        }

        /// The C runtime's block for descriptors 0 to 4, as Node passes its stdio: an i32 count, one flag byte per
        /// descriptor, then one handle per descriptor. Descriptors 0 to 2 are closed; 3 and 4 are the pipe ends.
        fn crt_block(read: HANDLE, write: HANDLE) -> Vec<u8> {
            let handles = [INVALID_HANDLE_VALUE, INVALID_HANDLE_VALUE, INVALID_HANDLE_VALUE, read, write];
            let flags = [0, 0, 0, FOPEN_PIPE, FOPEN_PIPE];
            let mut block = (handles.len() as i32).to_ne_bytes().to_vec();
            block.extend_from_slice(&flags);
            for handle in handles {
                block.extend_from_slice(&(handle as isize).to_ne_bytes());
            }
            block
        }

        /// The command line, each argument quoted so the C runtime reads it back unchanged.
        fn command_line(program: &Path, args: &[String]) -> Vec<u16> {
            let mut line = String::new();
            for arg in std::iter::once(program.display().to_string()).chain(args.iter().cloned()) {
                if !line.is_empty() {
                    line.push(' ');
                }
                line.push('"');
                line.push_str(&arg.replace('"', "\\\""));
                line.push('"');
            }
            line.encode_utf16().chain(std::iter::once(0)).collect()
        }

        /// The browser's environment: only what Windows needs to start it, with the profile folder as the temp folder.
        /// Pointing USERPROFILE, APPDATA or LOCALAPPDATA at the profile makes the browser refuse the pipe (tested on Edge).
        fn environment(dir: &Path) -> Vec<u16> {
            let kept = ["PATH", "SYSTEMROOT", "SYSTEMDRIVE"].into_iter().filter_map(|k| std::env::var_os(k).map(|v| (k, v)));
            let temp = ["TEMP", "TMP"].into_iter().map(|k| (k, dir.as_os_str().to_os_string()));
            let mut block = Vec::new();
            for (key, value) in kept.chain(temp) {
                block.extend(OsStr::new(key).encode_wide());
                block.push(u16::from(b'='));
                block.extend(value.encode_wide());
                block.push(0);
            }
            block.push(0);
            block
        }

        /// The browser, suspended, with only the two pipe ends inherited. Returns its process and first thread.
        fn create_suspended(program: &Path, dir: &Path, switches: &[String], read: HANDLE, write: HANDLE) -> io::Result<(OwnedHandle, OwnedHandle)> {
            let application: Vec<u16> = program.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut line = command_line(program, switches);
            let mut crt = crt_block(read, write);
            let mut attributes = Attributes::new(&[read, write])?;
            // SAFETY: zeroed is a valid value for this plain struct.
            let mut startup: STARTUPINFOEXW = unsafe { zeroed() };
            startup.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
            startup.StartupInfo.cbReserved2 = crt.len() as u16;
            startup.StartupInfo.lpReserved2 = crt.as_mut_ptr();
            startup.lpAttributeList = attributes.list();
            // SAFETY: zeroed is a valid value for this plain struct; CreateProcessW fills it.
            let mut info: PROCESS_INFORMATION = unsafe { zeroed() };
            let environment = environment(dir);
            let flags = EXTENDED_STARTUPINFO_PRESENT | CREATE_SUSPENDED | CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW;
            with_inheritable(&[read, write], || {
                // SAFETY: every pointer names a NUL-terminated block or a struct that lives through the call. Handles are
                // inherited only through the handle list, and the pipe ends are inheritable only for this call.
                let created = unsafe {
                    CreateProcessW(
                        application.as_ptr(),
                        line.as_mut_ptr(),
                        null(),
                        null(),
                        1,
                        flags,
                        environment.as_ptr().cast::<c_void>(),
                        null(),
                        (&startup as *const STARTUPINFOEXW).cast(),
                        &mut info,
                    )
                };
                if created == 0 {
                    return Err(last_error());
                }
                Ok(())
            })?;
            // SAFETY: CreateProcessW returned two fresh handles that nothing else owns.
            Ok(unsafe { (OwnedHandle::from_raw_handle(info.hProcess), OwnedHandle::from_raw_handle(info.hThread)) })
        }

        /// Starts the browser in a new job with the pipe as its descriptors 3 and 4. Returns the browser, the write end
        /// and the read end. The job is assigned while the browser is still suspended, so it never runs outside it.
        pub(in crate::browser::imp) fn launch(bin: &Path, dir: &Path, switches: &[String]) -> io::Result<(Proc, fs::File, fs::File)> {
            let (child_in, tx) = pipe()?;
            let (rx, child_out) = pipe()?;
            let job = job()?;
            let (process, thread) = create_suspended(bin, dir, switches, child_in.as_raw_handle(), child_out.as_raw_handle())?;
            // From here on the job owns the browser: a failure below drops it and the job kills it.
            let proc = Proc { job, process };
            // SAFETY: both handles are open; the browser is still suspended.
            if unsafe { AssignProcessToJobObject(proc.job.as_raw_handle(), proc.process.as_raw_handle()) } == 0 {
                return Err(last_error());
            }
            // SAFETY: the thread handle is open; the browser was created suspended.
            if unsafe { ResumeThread(thread.as_raw_handle()) } == u32::MAX {
                return Err(last_error());
            }
            drop((child_in, child_out, thread));
            Ok((proc, fs::File::from(tx), fs::File::from(rx)))
        }

        #[cfg(test)]
        mod window {
            use std::sync::mpsc;
            use std::time::Duration;

            use windows_sys::Win32::Foundation::GetHandleInformation;

            use super::*;

            fn inherits(handle: HANDLE) -> bool {
                let mut flags = 0;
                // SAFETY: the handle is open in these tests; `flags` is a valid out-pointer.
                assert!(unsafe { GetHandleInformation(handle, &mut flags) } != 0, "{:?}", last_error());
                flags & HANDLE_FLAG_INHERIT != 0
            }

            #[test]
            fn pipe_ends_are_inheritable_only_inside_the_spawn_window() {
                let (read, write) = pipe().unwrap();
                let (r, w) = (read.as_raw_handle(), write.as_raw_handle());
                assert!(!inherits(r) && !inherits(w));
                with_inheritable(&[r, w], || {
                    assert!(inherits(r) && inherits(w));
                    Ok(())
                })
                .unwrap();
                assert!(!inherits(r) && !inherits(w));
            }

            /// The browser's spawn holds SPAWN_LOCK while the ends are inheritable. Another spawn that takes the lock must
            /// wait, and then it must see the ends closed. Without the lock it would see them inheritable mid-window.
            /// The real launch goes through the same `with_inheritable` call in `create_suspended`.
            #[test]
            fn a_spawn_from_another_thread_waits_for_the_window_and_does_not_see_the_ends() {
                let (read, write) = pipe().unwrap();
                // usize so the raw handles can cross into the scoped thread.
                let (r, w) = (read.as_raw_handle() as usize, write.as_raw_handle() as usize);
                let (entered, inside) = mpsc::channel();
                std::thread::scope(|s| {
                    s.spawn(move || {
                        with_inheritable(&[r as HANDLE, w as HANDLE], || {
                            entered.send(()).unwrap();
                            std::thread::sleep(Duration::from_millis(300));
                            Ok(())
                        })
                        .unwrap()
                    });
                    inside.recv().unwrap();
                    let seen_by_other_spawn = with_inheritable(&[], || Ok(inherits(r as HANDLE) || inherits(w as HANDLE))).unwrap();
                    assert!(!seen_by_other_spawn, "a spawn ran while the pipe ends were inheritable");
                });
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;
    use crate::permission::Mode;
    use crate::tools::ChatTools;

    fn project(name: &str) -> (PathBuf, ChatTools) {
        let base = std::env::temp_dir().join(format!("bribey-browser-test-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("ws/.bribey")).unwrap();
        let base = fs::canonicalize(base).unwrap();
        fs::write(base.join("outside.html"), "SECRET").unwrap();
        fs::write(base.join("ws/private.html"), "SECRET").unwrap();
        fs::write(base.join("ws/.bribey/permissions.toml"), "[[rule]]\naction = \"read\"\npattern = \"private.html\"\neffect = \"deny\"\n").unwrap();
        let tools = ChatTools::new(&base.join("ws"), Mode::Ask, Some(&base.join("home"))).unwrap();
        (base, tools)
    }

    /// There is one browser session per process, so tests that open pages take turns.
    #[cfg(target_os = "linux")]
    static ONE_BROWSER: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn run(t: &mut ChatTools, name: &str, args: Value, yes: bool) -> (Result<String, String>, usize) {
        let mut asked = 0;
        let out = t.run(name, &args, &mut |_| { asked += 1; yes }, &AtomicBool::new(false));
        (out, asked)
    }

    fn file(path: &Path) -> String {
        url::Url::from_file_path(path).unwrap().into()
    }

    #[test]
    fn refusals_neither_ask_nor_open_anything() {
        let (base, mut t) = project("refuse");
        #[cfg(unix)]
        std::os::unix::fs::symlink(base.join("outside.html"), base.join("ws/link.html")).unwrap();
        let mut urls = vec![
            "http://example.com".to_string(),
            "https://127.0.0.1.example.com/".into(),
            "http://user@127.0.0.1/".into(),
            "data:text/html,hi".into(),
            "file://server/share/x.html".into(),
            file(&base.join("outside.html")),
            file(&base.join("ws/private.html")),
            file(&base.join("ws/.bribey/permissions.toml")),
        ];
        if cfg!(unix) {
            urls.push(file(&base.join("ws/link.html")));
        }
        for url in urls {
            let (out, asked) = run(&mut t, "browser_open", json!({"url": url}), true);
            assert!(out.is_err() && asked == 0, "{url}: {out:?}");
        }
        for js in ["fetch ('http://x')", "new XMLHttpRequest()", "new WebSocket('ws://x')", "import ('x')", "document.cookie", "localStorage.setItem('a', 1)", "localStorage.a = 1"] {
            let (out, asked) = run(&mut t, "browser_eval", json!({"js": js}), true);
            assert!(out.unwrap_err().contains("refused by policy") && asked == 0, "{js}");
        }
        assert!(check_js("localStorage.getItem('a')").is_ok());
        fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn a_file_url_with_a_host_is_a_share_and_a_local_path_is_not() {
        assert!(share("file://server/share/x.html") && share("file://127.0.0.1/C$/Windows/win.ini"));
        assert!(!share("file:///C:/x.html") && !share("file://localhost/C:/x.html") && !share("https://example.com/"));
    }

    #[test]
    #[cfg(any(target_os = "linux", windows))]
    fn keys_map_to_the_names_the_page_reads() {
        let left = key("ArrowLeft").unwrap();
        assert_eq!((left.key.as_str(), left.code.as_str(), left.vk), ("ArrowLeft", "ArrowLeft", 37));
        let space = key("Space").unwrap();
        assert_eq!((space.key.as_str(), space.code.as_str(), space.text.as_str()), (" ", "Space", " "));
        let letter = key("a").unwrap();
        assert_eq!((letter.code.as_str(), letter.vk), ("KeyA", 65));
        assert_eq!(key("7").unwrap().code, "Digit7");
        assert!(key("F13").is_err() && key("ab").is_err());
    }

    #[test]
    #[cfg(any(target_os = "linux", windows))]
    fn the_browser_is_started_with_the_pipe_and_no_port() {
        let args = imp::switches(Path::new("C:/work/profile"));
        assert!(args.contains(&"--remote-debugging-pipe".to_string()));
        assert!(!args.iter().any(|a| a.starts_with("--remote-debugging-port")));
        assert!(args.contains(&"--proxy-server=http://127.0.0.1:1".to_string()));
        assert!(args.iter().any(|a| a.starts_with("--user-data-dir=") && a.ends_with("profile")));
    }

    #[test]
    #[cfg(windows)]
    fn windows_finds_chrome_edge_or_chromium_in_the_install_folders_and_on_path() {
        use std::ffi::OsStr;
        let root = std::env::temp_dir().join(format!("bribey-browser-find-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let edge = root.join(r"Microsoft\Edge\Application");
        fs::create_dir_all(&edge).unwrap();
        fs::write(edge.join("msedge.exe"), "").unwrap();
        fs::create_dir_all(root.join("bin")).unwrap();
        fs::write(root.join("bin/chromium.exe"), "").unwrap();
        // The install folder wins over PATH; with nothing installed and no PATH entry, there is no browser.
        let install = [root.clone()];
        assert_eq!(imp::os::search(&install, OsStr::new("")), Some(edge.join("msedge.exe")));
        let on_path = std::env::join_paths([root.join("bin")]).unwrap();
        assert_eq!(imp::os::search(&[], &on_path), Some(root.join("bin/chromium.exe")));
        assert_eq!(imp::os::search(&[], OsStr::new("relative\\dir")), None);
        assert_eq!(imp::os::search(&[root.join("nothing")], OsStr::new("")), None);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    #[cfg(windows)]
    fn a_page_is_opened_read_played_and_kept_inside_on_windows() {
        use std::net::TcpListener;
        let browser = match imp::os::find() {
            Ok(path) => path,
            // On CI a missing browser is a failure, not a skip.
            Err(why) if std::env::var_os("GITHUB_ACTIONS").is_some() => panic!("CI has no browser: {why}"),
            Err(why) => {
                eprintln!("SKIPPED: {why}");
                return;
            }
        };
        eprintln!("browser under test: {}", browser.display());
        let (base, mut t) = project("page-win");
        let ok = |t: &mut ChatTools, name: &str, args: Value| run(t, name, args, true).0.unwrap_or_else(|e| panic!("{name}: {e}"));
        let game = base.join("ws/game.html");
        fs::write(&game, include_str!("../tests/fixtures/stick.html")).unwrap();
        fs::write(base.join("ws/words.html"), "<title>T1</title><p>visible words</p><p style=display:none>hidden</p>").unwrap();

        // Refused by the user: nothing runs, so there is still no page.
        let (out, asked) = run(&mut t, "browser_open", json!({"url": file(&game)}), false);
        assert!(out.is_err() && asked == 1);
        let (out, asked) = run(&mut t, "browser_text", json!({}), true);
        assert!(out.unwrap_err().contains("browser_open first") && asked == 0);

        let opened = ok(&mut t, "browser_open", json!({"url": file(&base.join("ws/words.html"))}));
        assert!(opened.contains(r#""title":"T1""#) && opened.contains(r#""width":"#), "{opened}");
        assert_eq!(ok(&mut t, "browser_text", json!({})), "visible words");

        ok(&mut t, "browser_open", json!({"url": file(&game)}));
        let x = |t: &mut ChatTools| ok(t, "browser_eval", json!({"js": "window.player.x"})).parse::<f64>().unwrap();
        let start = x(&mut t);
        ok(&mut t, "browser_key", json!({"key": "ArrowRight", "hold_ms": 500}));
        let right = x(&mut t);
        ok(&mut t, "browser_key", json!({"key": "ArrowLeft", "hold_ms": 500}));
        assert!(right > start + 5.0 && x(&mut t) < right - 5.0, "{start} {right}");

        let shot: Value = serde_json::from_str(&ok(&mut t, "browser_screenshot", json!({}))).unwrap();
        let path = PathBuf::from(shot["path"].as_str().unwrap());
        assert!(path.starts_with(base.join("home/outputs")) && fs::read(&path).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));

        // A page that leaves for a file outside the project cannot be read.
        // The navigation can commit before the eval returns, so the refusal may come from this call already.
        let _ = run(&mut t, "browser_eval", json!({"js": format!("location.href = '{}'", file(&base.join("outside.html")))}), true);
        std::thread::sleep(std::time::Duration::from_millis(500));
        for (name, args) in [("browser_text", json!({})), ("browser_eval", json!({"js": "document.body.innerText"})), ("browser_screenshot", json!({}))] {
            let why = run(&mut t, name, args, true).0.unwrap_err();
            assert!(why.contains("cannot be read") && !why.contains("SECRET"), "{why}");
        }

        // Loopback is reachable; another 127/8 address stands in for everything else.
        let near = TcpListener::bind("127.0.0.1:0").unwrap();
        let far = TcpListener::bind("127.0.0.2:0").unwrap();
        near.set_nonblocking(true).unwrap();
        far.set_nonblocking(true).unwrap();
        let (a, b) = (near.local_addr().unwrap(), far.local_addr().unwrap());
        fs::write(base.join("ws/net.html"), format!("<img src='http://{b}/x'><img src='http://{a}/x'>")).unwrap();
        let _ = run(&mut t, "browser_open", json!({"url": file(&base.join("ws/net.html"))}), true);
        assert!(near.accept().is_ok(), "loopback is reachable");
        assert!(far.accept().is_err(), "nothing else is");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn a_page_is_opened_read_played_and_kept_inside() {
        let _one = ONE_BROWSER.lock().unwrap_or_else(|e| e.into_inner());
        use std::net::TcpListener;
        if !has_browser() {
            eprintln!("SKIPPED: no browser installed");
            return;
        }
        let (base, mut t) = project("page");
        let ok = |t: &mut ChatTools, name: &str, args: Value| run(t, name, args, true).0.unwrap_or_else(|e| panic!("{name}: {e}"));
        let game = base.join("ws/game.html");
        fs::write(&game, include_str!("../tests/fixtures/stick.html")).unwrap();
        fs::write(base.join("ws/words.html"), "<title>T1</title><p>visible words</p><p style=display:none>hidden</p>").unwrap();

        // Refused by the user: nothing runs, so there is still no page.
        let (out, asked) = run(&mut t, "browser_open", json!({"url": file(&game)}), false);
        assert!(out.is_err() && asked == 1);
        let (out, asked) = run(&mut t, "browser_text", json!({}), true);
        assert!(out.unwrap_err().contains("browser_open first") && asked == 0);

        let opened = ok(&mut t, "browser_open", json!({"url": file(&base.join("ws/words.html"))}));
        assert!(opened.contains(r#""title":"T1""#) && opened.contains(r#""width":"#), "{opened}");
        assert_eq!(ok(&mut t, "browser_text", json!({})), "visible words");

        ok(&mut t, "browser_open", json!({"url": file(&game)}));
        let x = |t: &mut ChatTools| ok(t, "browser_eval", json!({"js": "window.player.x"})).parse::<f64>().unwrap();
        let start = x(&mut t);
        ok(&mut t, "browser_key", json!({"key": "ArrowRight", "hold_ms": 500}));
        let right = x(&mut t);
        ok(&mut t, "browser_key", json!({"key": "ArrowLeft", "hold_ms": 500}));
        assert!(right > start + 5.0 && x(&mut t) < right - 5.0, "{start} {right}");

        let shot: Value = serde_json::from_str(&ok(&mut t, "browser_screenshot", json!({}))).unwrap();
        let path = PathBuf::from(shot["path"].as_str().unwrap());
        assert!(path.starts_with(base.join("home/outputs")) && fs::read(&path).unwrap().starts_with(b"\x89PNG\r\n\x1a\n"));

        // A page that leaves for a file outside the project cannot be read.
        // The navigation can commit before eval's second address check, so its own result may be the refusal.
        let _ = run(&mut t, "browser_eval", json!({"js": format!("location.href = '{}'", file(&base.join("outside.html")))}), true);
        let until = std::time::Instant::now() + std::time::Duration::from_secs(5);
        while !run(&mut t, "browser_text", json!({}), true).0.is_err_and(|e| e.contains("cannot be read")) {
            assert!(std::time::Instant::now() < until, "the page never left");
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        for (name, args) in [("browser_text", json!({})), ("browser_eval", json!({"js": "document.body.innerText"})), ("browser_screenshot", json!({}))] {
            let why = run(&mut t, name, args, true).0.unwrap_err();
            assert!(why.contains("cannot be read") && !why.contains("SECRET"), "{why}");
        }

        // 127.0.0.2 is this machine too, but not an allowed name: it stands in for everything else.
        let near = TcpListener::bind("127.0.0.1:0").unwrap();
        let far = TcpListener::bind("127.0.0.2:0").unwrap();
        near.set_nonblocking(true).unwrap();
        far.set_nonblocking(true).unwrap();
        let (a, b) = (near.local_addr().unwrap(), far.local_addr().unwrap());
        fs::write(base.join("ws/net.html"), format!("<img src='http://{b}/x'><img src='http://{a}/x'>")).unwrap();
        // The images never answer, so the load times out; only who was called matters.
        let _ = run(&mut t, "browser_open", json!({"url": file(&base.join("ws/net.html"))}), true);
        assert!(near.accept().is_ok(), "loopback is reachable");
        assert!(far.accept().is_err(), "nothing else is");
        let _ = fs::remove_dir_all(base);
    }

    /// 8x4, three quarters red and one quarter blue, made with Python's zlib and using four PNG filter types.
    const PNG: [u8; 87] = [
        137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 8, 0, 0, 0, 4, 8, 2, 0, 0, 0, 60, 175, 233, 167, 0, 0, 0, 30, 73, 68, 65, 84,
        120, 156, 99, 248, 207, 192, 128, 134, 32, 52, 35, 152, 133, 2, 24, 193, 178, 76, 24, 226, 80, 192, 130, 75, 2, 0, 62, 156, 9, 255, 69, 102, 108, 143,
        0, 0, 0, 0, 73, 69, 78, 68, 174, 66, 96, 130,
    ];

    #[test]
    fn an_image_on_a_text_only_route_is_refused_with_size_and_colours() {
        let (base, mut t) = project("textonly");
        fs::write(base.join("ws/two.png"), PNG).unwrap();
        let err: Value = serde_json::from_str(&run(&mut t, "read", json!({"path": "two.png"}), true).0.unwrap_err()).unwrap();
        assert_eq!((err["error"].as_str(), err["bytes"].as_u64()), (Some("IMAGE_NOT_SUPPORTED"), Some(87)), "{err}");
        assert_eq!((err["width"].as_u64(), err["height"].as_u64()), (Some(8), Some(4)), "{err}");
        assert_eq!(err["dominant_colours"], json!([{"hex": "#ff0000", "share": 0.75}, {"hex": "#0000ff", "share": 0.25}]));
        assert!(err["next"].is_string(), "{err}");
        fs::remove_dir_all(base).unwrap();
    }

    #[cfg(target_os = "linux")]
    fn has_browser() -> bool {
        ["/opt/brave.com/brave/brave", "/usr/bin/google-chrome", "/usr/bin/chromium"].iter().any(|p| Path::new(p).is_file())
    }

    /// Serves `page` at / and 404 for everything else, until the test process ends.
    #[cfg(target_os = "linux")]
    fn serve(page: &'static str) -> String {
        use std::io::{Read, Write};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                std::thread::spawn(move || {
                    let mut buf = [0; 4096];
                    let n = stream.read(&mut buf).unwrap_or(0);
                    let home = buf[..n].starts_with(b"GET / ") || buf[..n].starts_with(b"GET /?");
                    let (status, body) = if home { ("200 OK", page) } else { ("404 Not Found", "no") };
                    let _ = write!(stream, "HTTP/1.1 {status}\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                });
            }
        });
        url
    }

    #[test]
    #[cfg(target_os = "linux")]
    fn inspect_reports_errors_failures_and_canvas_and_the_screenshot_ref_opens() {
        if !has_browser() {
            eprintln!("SKIPPED: no browser installed");
            return;
        }
        let _one = ONE_BROWSER.lock().unwrap_or_else(|e| e.into_inner());
        let (base, mut t) = project("inspect");
        let ok = |t: &mut ChatTools, name: &str, args: Value| -> Value { serde_json::from_str(&run(t, name, args, true).0.unwrap_or_else(|e| panic!("{name}: {e}"))).unwrap() };
        let url = serve("<title>Fix</title><p>hello</p><canvas width=20 height=10></canvas><script>document.querySelector('canvas').getContext('2d').fillRect(0,0,10,5);console.error('boom', 7);fetch('/missing?token=hunter2');setTimeout(()=>{throw new Error('late')},0)</script>");
        ok(&mut t, "browser_open", json!({"url": format!("{url}?key=hunter2")}));
        let page = ok(&mut t, "browser_inspect", json!({}));
        let keys: Vec<&str> = page.as_object().unwrap().keys().map(String::as_str).collect();
        assert_eq!(keys, ["canvas", "console_errors", "element_count", "failed_requests", "text_length", "title", "url"]);
        assert_eq!((page["title"].as_str(), page["text_length"].as_u64()), (Some("Fix"), Some(5)), "{page}");
        assert!(page["element_count"].as_u64().unwrap() >= 4, "{page}");
        assert_eq!(page["canvas"], json!({"width": 20, "height": 10, "nonblank_pixels": 50}));
        let errors = page["console_errors"].as_array().unwrap();
        assert!(errors.iter().any(|e| e["level"] == "error" && e["text"] == "boom 7"), "{page}");
        assert!(errors.iter().any(|e| e["level"] == "exception" && e["text"].as_str().unwrap().contains("late")), "{page}");
        let failed = page["failed_requests"].as_array().unwrap();
        assert!(failed.iter().any(|f| f["url"].as_str().unwrap().contains("/missing") && f["status"] == 404), "{page}");

        // A new page starts with empty lists.
        fs::write(base.join("ws/calm.html"), "<title>Calm</title>").unwrap();
        ok(&mut t, "browser_open", json!({"url": file(&base.join("ws/calm.html"))}));
        let calm = ok(&mut t, "browser_inspect", json!({}));
        assert_eq!((&calm["console_errors"], &calm["failed_requests"], &calm["canvas"]), (&json!([]), &json!([]), &Value::Null), "{calm}");

        let shot = ok(&mut t, "browser_screenshot", json!({}));
        assert_eq!(shot["image_sent_to_model"], false);
        let image_ref = shot["image_ref"].as_str().unwrap().to_string();
        let err: Value = serde_json::from_str(&run(&mut t, "read", json!({"path": image_ref}), false).0.unwrap_err()).unwrap();
        assert_eq!((err["error"].as_str(), err["width"].as_u64().is_some_and(|w| w > 0)), (Some("IMAGE_NOT_SUPPORTED"), true), "{err}");

        t.set_vision(true);
        assert_eq!(ok(&mut t, "browser_screenshot", json!({}))["image_sent_to_model"], true);
        let seen = ok(&mut t, "read", json!({"path": image_ref}));
        assert_eq!(bribey_providers::image::attached(seen["image_id"].as_str().unwrap()).len(), 1, "{seen}");

        // Every call left a line, without query strings.
        let runs: Vec<_> = fs::read_dir(base.join("ws/runs")).unwrap().flatten().collect();
        let log = fs::read_to_string(runs[0].path().join("browser.jsonl")).unwrap();
        let lines: Vec<Value> = log.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
        assert_eq!(lines.len(), 6, "{log}");
        assert_eq!((lines[0]["action"].as_str(), lines[0]["result"].as_str()), (Some("browser_open"), Some("OK")));
        assert!(!log.contains("hunter2"), "{log}");
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn each_failure_gets_the_code_for_its_cause() {
        for (message, code) in [
            ("the page did not load: net::ERR_CONNECTION_REFUSED", "LOAD_FAILED"),
            ("the script failed: Error: permission denied, did not", "SCRIPT_ERROR"),
            ("the browser did not answer in time", "TIMEOUT"),
            ("the user did not approve this (ask mode); not run", "DENIED"),
            ("refused by policy: fetch is not allowed in browser_eval", "REFUSED"),
            ("unknown key: use an arrow key", "BAD_ARGS"),
        ] {
            assert_eq!(classify(message).0, code, "{message}");
        }
    }

    /// The same two causes from real calls, so a reworded message cannot slip past the table.
    #[test]
    #[cfg(target_os = "linux")]
    fn a_closed_port_and_a_refusal_are_not_timeouts() {
        if !has_browser() {
            eprintln!("SKIPPED: no browser installed");
            return;
        }
        let _one = ONE_BROWSER.lock().unwrap_or_else(|e| e.into_inner());
        let (base, mut t) = project("codes");
        let closed = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap();
        for (yes, code) in [(false, "DENIED"), (true, "LOAD_FAILED")] {
            let out = run(&mut t, "browser_open", json!({"url": format!("http://{closed}/")}), yes).0.unwrap_err();
            assert_eq!(serde_json::from_str::<Value>(&out).unwrap()["error"], code, "{out}");
        }
        let _ = fs::remove_dir_all(base);
    }

    #[test]
    fn a_browser_error_has_a_code_and_a_next_step_and_is_logged() {
        let (base, mut t) = project("errors");
        let err: Value = serde_json::from_str(&run(&mut t, "browser_inspect", json!({}), true).0.unwrap_err()).unwrap();
        if cfg!(target_os = "linux") {
            assert_eq!(err["error"], "NO_PAGE", "{err}");
        }
        assert!(err["next"].is_string() && err["message"].is_string());
        fs::remove_dir_all(base).unwrap();
    }
}
