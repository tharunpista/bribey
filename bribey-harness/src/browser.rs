//! `browser_*`: a headless browser the chat can open a local page in, driven over the Chrome DevTools protocol.
//!
//! The protocol runs over `--remote-debugging-pipe` (file descriptors 3 and 4), not a port: no other local process can
//! attach, and the browser exits when this process does. On Windows the two descriptors are handed over the way the C
//! runtime passes them to children, with only those two pipe ends inherited, and the browser runs in a job object that
//! is killed when its last handle closes. The browser is NOT in the file sandbox. Its network is cut to localhost and
//! 127.0.0.1 by pointing every other address at a proxy that does not exist.

use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use bribey_core::ToolSpec;
use serde_json::{json, Value};

use crate::permission::{Action, Policy};
use crate::workspace::safe_rel;

pub const NAMES: [&str; 5] = ["browser_open", "browser_text", "browser_screenshot", "browser_key", "browser_eval"];

// Used only by the Linux and Windows implementations below; other platforms get a stub.
#[cfg(any(target_os = "linux", windows))]
const MAX_TEXT_BYTES: usize = 8000;
#[cfg(any(target_os = "linux", windows))]
const MAX_EVAL_BYTES: usize = 2000;
const MAX_JS_BYTES: usize = 4000;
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
        spec("browser_screenshot", "Save a PNG of the open page for the user. You get the path, not the image.", json!({}), &[]),
        spec("browser_key", "Press a key on the open page: ArrowLeft/Right/Up/Down, Space, Enter, Escape, Tab, Backspace, a letter or digit. hold_ms holds it, at most 10000.", json!({"key": text, "hold_ms": {"type": "integer"}}), &["key"]),
        spec("browser_eval", "Read a value from the open page with JavaScript; returns JSON (at most 2000 bytes). No network, cookie or storage writes (a text check, not a sandbox).", json!({"js": text}), &["js"]),
    ]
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
    name: &str,
    args: &Value,
    approve: &mut dyn FnMut(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let arg = |k: &str| args.get(k).and_then(Value::as_str).ok_or_else(|| format!("missing string argument '{k}'"));
    let op = match name {
        "browser_open" => Op::Open(allowed(arg("url")?, root, policy)?),
        "browser_text" => Op::Text,
        "browser_screenshot" => Op::Screenshot(outputs.map(Path::to_path_buf)),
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
        let question = crate::tools::visible_text(&format!("run a headless browser (not sandboxed): {target}?"));
        let mut ask = || approve(&question) && !cancel.load(std::sync::atomic::Ordering::SeqCst);
        policy.authorize(Action::Shell, &target, &in_log, false, &mut ask)
    };
    imp::run(op, root, &|url| allowed(url, root, policy), &mut permit, cancel)
}

// Platforms other than Linux and Windows parse no operation; the fields are read only by the implementations.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(dead_code))]
enum Op {
    Open(String),
    Text,
    Screenshot(Option<PathBuf>),
    Key(Key, u64),
    Eval(String),
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use super::*;

    pub(super) fn run(_: Op, _: &Path, _: &dyn Fn(&str) -> Result<String, String>, _: &mut dyn FnMut() -> Result<(), String>, _: &AtomicBool) -> Result<String, String> {
        Err("browser tools are not built for this platform yet".into())
    }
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
    }

    impl Drop for Session {
        fn drop(&mut self) {
            self.proc.kill();
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    impl Session {
        fn start(bin: &Path, root: &Path, cancel: &AtomicBool) -> Result<Session, String> {
            let fail = |e: std::io::Error| format!("cannot start the browser: {e}");
            let dir = std::env::temp_dir().join(unique("bribey-browser"));
            create_private_dir(&dir).map_err(fail)?;
            let (proc, tx, rx) = os::launch(bin, &dir).map_err(fail)?;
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
            let mut s = Session { proc, dir, root: root.into(), tx, rx: receive, id: 0, target: None };
            // A tab of our own: the startup one may not be there yet.
            let page = s.send("Target.createTarget", json!({"url": "about:blank"}), TIMEOUT, cancel)?;
            let attached = s.send("Target.attachToTarget", json!({"targetId": page["targetId"], "flatten": true}), TIMEOUT, cancel)?;
            s.send("Browser.setDownloadBehavior", json!({"behavior": "deny"}), TIMEOUT, cancel)?;
            s.target = Some(attached["sessionId"].as_str().ok_or("cannot attach to the page")?.into());
            s.send("Page.enable", json!({}), TIMEOUT, cancel)?;
            if cfg!(windows) {
                // Windows would connect to a file:// share (SMB, outside the proxy). Every page and frame, popups
                // included, is paused at its first file:// request and answered by `answer`.
                s.request(None, "Target.setAutoAttach", json!({"autoAttach": true, "waitForDebuggerOnStart": true, "flatten": true}), TIMEOUT, cancel)?;
                s.send("Fetch.enable", json!({"patterns": [{"urlPattern": "file://*"}]}), TIMEOUT, cancel)?;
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

        fn act(&mut self, op: &Op, allowed: &dyn Fn(&str) -> Result<String, String>, cancel: &AtomicBool) -> Result<String, String> {
            match op {
                Op::Open(url) => {
                    let out = self.open(url, cancel)?;
                    self.here(allowed, cancel)?;
                    Ok(out)
                }
                Op::Key(k, ms) => {
                    let event = |kind: &str, text: &str| json!({"type": kind, "key": k.key, "code": k.code, "windowsVirtualKeyCode": k.vk, "text": text});
                    self.send("Input.dispatchKeyEvent", event("keyDown", &k.text), TIMEOUT, cancel)?;
                    let until = Instant::now() + Duration::from_millis(*ms);
                    while Instant::now() < until && !cancel.load(Ordering::SeqCst) {
                        std::thread::sleep(until.saturating_duration_since(Instant::now()).min(Duration::from_millis(50)));
                    }
                    self.send("Input.dispatchKeyEvent", event("keyUp", ""), TIMEOUT, cancel)?;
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
                Op::Screenshot(folder) => {
                    self.here(allowed, cancel)?;
                    let shot = self.send("Page.captureScreenshot", json!({"format": "png"}), TIMEOUT, cancel)?;
                    self.here(allowed, cancel)?;
                    let png = base64(shot["data"].as_str().ok_or("the browser sent no image")?).ok_or("the browser sent a bad image")?;
                    let folder = folder.clone().unwrap_or_else(std::env::temp_dir);
                    let path = folder.join(format!("{}.png", unique("screenshot")));
                    fs::create_dir_all(&folder)
                        .and_then(|()| create_private(&path))
                        .and_then(|mut f| f.write_all(&png))
                        .map_err(|e| format!("cannot save the screenshot: {e}"))?;
                    Ok(json!({"path": path, "bytes": png.len(), "image_for_user": true, "image_sent_to_model": false}).to_string())
                }
            }
        }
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
            *slot = Some(Session::start(&bin, root, cancel)?);
        }
        let session = slot.as_mut().ok_or(NO_PAGE)?;
        let out = session.act(&op, allowed, cancel);
        // A hung or dead browser is not reused.
        if out.as_ref().is_err_and(|e| e.contains("did not answer") || e.contains("browser closed") || e.contains("is gone")) {
            *slot = None;
        }
        out
    }

    #[cfg(target_os = "linux")]
    pub(super) mod os {
        use std::fs;
        use std::io;
        use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
        use std::os::unix::process::CommandExt;
        use std::path::{Path, PathBuf};
        use std::process::{Child, Command, Stdio};

        use super::switches;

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
        pub(in crate::browser::imp) fn launch(bin: &Path, dir: &Path) -> io::Result<(Proc, fs::File, fs::File)> {
            let (child_in, tx) = pipe()?;
            let (rx, child_out) = pipe()?;
            let (a, b) = (child_in.as_raw_fd(), child_out.as_raw_fd());
            let mut command = Command::new(bin);
            command
                .args(switches(dir))
                // No provider keys or tokens for the browser.
                .env_clear()
                .envs(["PATH", "LANG", "LC_ALL"].iter().filter_map(|k| std::env::var_os(k).map(|v| (k, v))))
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

        use super::switches;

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

        /// (read, write), both inheritable until the caller clears the side it keeps.
        fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
            let attributes = SECURITY_ATTRIBUTES { nLength: size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: null_mut(), bInheritHandle: 1 };
            let (mut read, mut write) = (null_mut(), null_mut());
            // SAFETY: both out-pointers are valid and the attributes live through the call.
            if unsafe { CreatePipe(&mut read, &mut write, &attributes, 0) } == 0 {
                return Err(last_error());
            }
            // SAFETY: fresh handles that nothing else owns.
            Ok(unsafe { (OwnedHandle::from_raw_handle(read), OwnedHandle::from_raw_handle(write)) })
        }

        /// The parent's end of a pipe: a child must not inherit it, or the pipe never reports its end.
        fn not_inherited(handle: &OwnedHandle) -> io::Result<()> {
            // SAFETY: the handle is open; clearing its inherit flag changes nothing else.
            if unsafe { SetHandleInformation(handle.as_raw_handle(), HANDLE_FLAG_INHERIT, 0) } == 0 {
                return Err(last_error());
            }
            Ok(())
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
        fn create_suspended(program: &Path, dir: &Path, read: HANDLE, write: HANDLE) -> io::Result<(OwnedHandle, OwnedHandle)> {
            let application: Vec<u16> = program.as_os_str().encode_wide().chain(std::iter::once(0)).collect();
            let mut line = command_line(program, &switches(dir));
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
            // SAFETY: every pointer names a NUL-terminated block or a struct that lives through the call. Handles are
            // inherited only through the handle list.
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
            // SAFETY: CreateProcessW returned two fresh handles that nothing else owns.
            Ok(unsafe { (OwnedHandle::from_raw_handle(info.hProcess), OwnedHandle::from_raw_handle(info.hThread)) })
        }

        /// Starts the browser in a new job with the pipe as its descriptors 3 and 4. Returns the browser, the write end
        /// and the read end. The job is assigned while the browser is still suspended, so it never runs outside it.
        pub(in crate::browser::imp) fn launch(bin: &Path, dir: &Path) -> io::Result<(Proc, fs::File, fs::File)> {
            let (child_in, tx) = pipe()?;
            let (rx, child_out) = pipe()?;
            not_inherited(&tx)?;
            not_inherited(&rx)?;
            let job = job()?;
            let (process, thread) = create_suspended(bin, dir, child_in.as_raw_handle(), child_out.as_raw_handle())?;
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
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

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
        if let Err(why) = imp::os::find() {
            eprintln!("SKIPPED: {why}");
            return;
        }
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
        use std::net::TcpListener;
        if !["/opt/brave.com/brave/brave", "/usr/bin/google-chrome", "/usr/bin/chromium"].iter().any(|p| Path::new(p).is_file()) {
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
        ok(&mut t, "browser_eval", json!({"js": format!("location.href = '{}'", file(&base.join("outside.html")))}));
        std::thread::sleep(std::time::Duration::from_millis(500));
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
}
