//! Local preview routing. Keep candidates structured until the final display.
use super::{checked, entries, ChatTools, MAX_FILES};
use crate::{
    permission::{self, Action, Mode},
    workspace::safe_rel,
};
use serde_json::json;
use std::{
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
};

#[derive(Clone, Copy, PartialEq)]
pub enum Target {
    Any,
    File,
    Folder,
}

fn score(query: &str, folded: &str, terms: &[&str], path: &str) -> usize {
    let leaf = path.rsplit('/').next().unwrap_or(path);
    if query == leaf {
        return 100;
    }
    let name = leaf.to_lowercase();
    let query = folded;
    if name == query {
        return 90;
    }
    if name.split('.').next() == Some(query) {
        return 80;
    }
    let lower = path.to_lowercase();

    if terms.is_empty() || !terms.iter().all(|t| lower.contains(t)) {
        return 0;
    }
    if terms.iter().all(|t| name.contains(t)) {
        50
    } else {
        20
    }
}

impl ChatTools {
    pub fn locate(
        &mut self,
        query: &str,
        kind: Target,
        approve: &mut dyn FnMut(&str) -> bool,
        cancel: &AtomicBool,
    ) -> Result<Vec<(usize, String, bool)>, String> {
        let query = safe_rel(query)?;
        self.gate("glob")?;
        self.permit(
            Action::Search,
            &query,
            false,
            &format!("find {query}?"),
            approve,
            cancel,
        )?;
        let root = self.env.borrow().root.clone();
        let folded = query.to_lowercase();
        let terms: Vec<_> = folded.split_whitespace().collect();
        let mut hits = Vec::new();
        let mut stack = vec![String::new()];
        let mut seen = 0;
        let rules = self.policy.has_rules();
        while let Some(folder) = stack.pop() {
            if cancel.load(Ordering::SeqCst) {
                return Err("cancelled".into());
            }
            let entries = if self.private_navigation {
                checked(&root, &folder)?;
                Arc::new(entries(&root, &folder).map_err(|_| "Cannot list project folder")?)
            } else {
                cached_entries(&root, &folder)?
            };
            for (path, dir) in entries.iter() {
                seen += 1;
                if seen > MAX_FILES {
                    return Err("Search incomplete. Use /open with an exact path.".into());
                }
                // entries already validates safe_rel and excludes .bribey.
                if rules && !self.policy.may_read(path) {
                    continue;
                }
                if *dir {
                    stack.push(path.clone());
                }
                if (*dir && kind == Target::File) || (!*dir && kind == Target::Folder) {
                    continue;
                }
                let rank = score(&query, &folded, &terms, path);
                if rank > 0 {
                    hits.push((rank, path.clone(), *dir));
                }
            }
        }
        hits.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        hits.truncate(21);
        Ok(hits)
    }

    pub fn preview(
        &mut self,
        raw: &str,
        kind: Target,
        approve: &mut dyn FnMut(&str) -> bool,
        cancel: &AtomicBool,
    ) -> Result<(String, String), String> {
        let root = self.env.borrow().root.clone();
        let input = Path::new(raw);
        let mut path = if raw == "." || input == root {
            ".".into()
        } else {
            safe_rel(
                input
                    .strip_prefix(&root)
                    .unwrap_or(input)
                    .to_str()
                    .ok_or("Invalid path")?,
            )?
        };
        if path != "."
            && input.components().count() == 1
            && self.policy.may_read(&path)
            && match std::fs::symlink_metadata(root.join(&path)) {
                Err(e) => e.kind() == std::io::ErrorKind::NotFound,
                Ok(m) => {
                    (kind == Target::Folder && m.is_file()) || (kind == Target::File && m.is_dir())
                }
            }
        {
            let hits = self.locate(&path, kind, approve, cancel)?;
            let Some((best, candidate, _)) = hits.first() else {
                return Err(if self.private_navigation {
                    format!("No visible match for {path}")
                } else {
                    format!("No visible project match for {path}. For software try /apps {path} or /tool {path}.")
                });
            };
            if *best < 80 || hits.get(1).is_some_and(|h| h.0 == *best) {
                return Err(format!(
                    "Choose an exact path with /open PATH\n{}",
                    choices(&hits)
                ));
            }
            path = candidate.clone();
        }
        // A direct path can require explicit approval. Avoid probing metadata until it is authorized.
        let dir = match kind {
            Target::Folder => true,
            Target::File => false,
            Target::Any if self.policy.may_read(&path) => checked(&root, &path)?.is_dir(),
            Target::Any => false,
        };
        let body = if dir {
            self.run("list", &json!({"path":path,"depth":1}), approve, cancel)?
        } else {
            self.run("read", &json!({"path":path}), approve, cancel)?
        };
        Ok((path, body))
    }

    pub fn search_text(
        &mut self,
        text: &str,
        approve: &mut dyn FnMut(&str) -> bool,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        self.run(
            "grep",
            &json!({"pattern":regex::escape(text),"ignore_case":true,"context":1}),
            approve,
            cancel,
        )
    }
}

pub fn choices(hits: &[(usize, String, bool)]) -> String {
    if hits.is_empty() {
        return "No visible matches".into();
    }
    let mut lines: Vec<_> = hits
        .iter()
        .take(20)
        .map(|(_, path, dir)| format!("{path}{}", if *dir { "/" } else { "" }))
        .collect();
    if hits.len() > 20 {
        lines.push("[more matches omitted]".into());
    }
    lines.join("\n")
}

pub const COMMANDS: &[(&str, &str)] = &[
    ("/open", "preview a project file or list a folder"),
    ("/find", "rank files and folders by name or keywords"),
    ("/search", "search project text literally, ignoring case"),
    ("/read", "read a file or refresh the current preview"),
    ("/close", "clear the current file selection"),
    ("/app", "launch a desktop app by exact name"),
    ("/apps", "list installed apps or filter by name"),
    ("/tool", "locate an executable on PATH"),
    ("/run", "run a command through the existing shell policy"),
    ("/browse", "open an HTTP(S) URL in your desktop browser"),
    ("/web", "search using your configured web endpoint"),
    ("/inspect", "inspect a local page in the headless browser"),
];

pub enum Request {
    Close,
    External(String, String, Option<String>),
    Search(Option<String>, Option<String>),
    Read(String, Target),
    Locate(String, Target, Option<String>),
    Content(String, Option<String>),
}

pub fn request(text: &str, active: Option<&str>) -> Option<Request> {
    let mut text = text.trim();
    for prefix in ["can you ", "could you ", "would you ", "please "] {
        if text.to_ascii_lowercase().starts_with(prefix) {
            text = text[prefix.len()..].trim().trim_end_matches('?').trim();
        }
    }
    let lower = text.to_ascii_lowercase();
    if lower == "/apps" {
        return Some(Request::External(
            "/apps".into(),
            String::new(),
            active.map(String::from),
        ));
    }
    if matches!(
        lower.as_str(),
        "list root files"
            | "list project files"
            | "list files"
            | "show root files"
            | "list files in the project root"
    ) {
        return Some(Request::Search(None, active.map(String::from)));
    }
    if matches!(
        lower.as_str(),
        "/close" | "close file" | "close the file" | "close it" | "close"
    ) {
        return Some(Request::Close);
    }
    if matches!(
        lower.as_str(),
        "read it" | "read" | "/read" | "read the file"
    ) {
        return Some(Request::Read(
            active
                .map(|p| if p == "." { p.into() } else { format!("./{p}") })
                .unwrap_or_default(),
            Target::Any,
        ));
    }
    if matches!(
        lower.as_str(),
        "open project root" | "open root" | "open the project root"
    ) {
        return Some(Request::Read(".".into(), Target::Folder));
    }
    let (verb, arg) = text.split_once(char::is_whitespace)?;
    let verb = verb.to_ascii_lowercase();
    let mut arg = arg.trim();
    let active_copy = || active.map(String::from);
    let route = match verb.as_str() {
        "/apps" | "/app" | "/tool" | "/run" | "/browse" | "/web" | "/inspect" => {
            Some(verb.as_str())
        }
        "open" | "/open" if arg.contains("://") => Some("/browse"),
        "open" | "launch" if arg.starts_with("app ") => {
            arg = arg[4..].trim();
            Some("/app")
        }
        "find" if arg.starts_with("app ") => {
            arg = arg[4..].trim();
            Some("/apps")
        }
        "find" if arg.starts_with("tool ") => {
            arg = arg[5..].trim();
            Some("/tool")
        }
        "launch" => Some("/app"),
        _ => None,
    };
    if let Some(route) = route {
        return Some(Request::External(route.into(), arg.into(), active_copy()));
    }
    if arg.is_empty() || arg.contains("://") {
        return None;
    }
    if matches!(verb.as_str(), "/search" | "search") || lower.starts_with("find text ") {
        if verb == "find" {
            arg = arg.get(5..)?.trim();
        }
        if verb == "search" {
            arg = arg.strip_prefix("for ").unwrap_or(arg);
        }
        let term = arg.trim_matches('"').trim();
        // A sentence ("search for bugs and fix them") is a request for the model, not a literal text search.
        if verb == "search" && !arg.starts_with('"') && term.contains(char::is_whitespace) {
            return None;
        }
        return (!term.is_empty()).then(|| Request::Content(term.into(), active.map(String::from)));
    }
    if !matches!(
        verb.as_str(),
        "open" | "read" | "find" | "/open" | "/read" | "/find"
    ) {
        return None;
    }
    let mut kind = Target::Any;
    if !verb.starts_with('/') {
        arg = arg.strip_prefix("the ").unwrap_or(arg);
        for (label, target) in [
            ("folder", Target::Folder),
            ("directory", Target::Folder),
            ("file", Target::File),
        ] {
            if let Some(name) = arg
                .strip_prefix(&format!("{label} "))
                .or_else(|| arg.strip_suffix(&format!(" {label}")))
            {
                kind = target;
                arg = name.trim();
                break;
            }
        }
    }
    let quoted = arg.strip_prefix('"').and_then(|s| s.strip_suffix('"'));
    if !verb.starts_with('/')
        && quoted.is_none()
        && arg.contains(char::is_whitespace)
        && (kind == Target::Any
            || arg
                .split_whitespace()
                .any(|w| matches!(w, "and" | "then" | "explain")))
    {
        return None;
    }
    let path = quoted.unwrap_or(arg);
    if path.is_empty() {
        return None;
    }
    if matches!(verb.as_str(), "find" | "/find") {
        if path.contains(['*', '?']) || (path.contains('.') && kind == Target::Any) {
            return Some(Request::Search(Some(path.into()), active.map(String::from)));
        }
        return Some(Request::Locate(path.into(), kind, active.map(String::from)));
    }
    Some(Request::Read(path.into(), kind))
}

pub fn execute(
    req: Request,
    private: bool,
    root: &Path,
    mode: Mode,
    approve: &mut dyn FnMut(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<(Option<String>, String), String> {
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    if matches!(req, Request::Close) {
        return Ok((None, "Selection cleared.".into()));
    }
    let mut tools = ChatTools::init(root, mode, permission::home().as_deref(), false)?;
    tools.private_navigation = private;
    if private && matches!(req, Request::External(..)) {
        return Err("Private mode permits project navigation only.".into());
    }
    match req {
        Request::External(route, arg, active) => {
            Ok((active, external(&mut tools, &route, &arg, approve, cancel)?))
        }
        Request::Search(pattern, active) => {
            let out = match pattern {
                Some(pattern) => tools.run(
                    "glob",
                    &json!({"pattern":safe_rel(&pattern)?}),
                    approve,
                    cancel,
                )?,
                None => tools.run("list", &json!({"path":".","depth":1}), approve, cancel)?,
            };
            Ok((active, out))
        }
        Request::Locate(query, kind, active) => Ok((
            active,
            choices(&tools.locate(&query, kind, approve, cancel)?),
        )),
        Request::Content(query, active) => {
            Ok((active, tools.search_text(&query, approve, cancel)?))
        }
        Request::Read(raw, kind) => {
            if raw.is_empty() {
                return Err("Choose a file with /open PATH.".into());
            }
            let (path, body) = tools.preview(&raw, kind, approve, cancel)?;
            Ok((Some(path.clone()), format!("{path}\n{body}")))
        }
        Request::Close => unreachable!(),
    }
}

use std::{
    collections::HashMap,
    fs,
    path::PathBuf,
    sync::{Arc, Mutex, OnceLock},
    time::SystemTime,
};

type Names = Arc<Vec<(String, bool)>>;
type Cache = HashMap<(PathBuf, String), (SystemTime, Names)>;

fn cached_entries(root: &Path, folder: &str) -> Result<Names, String> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    checked(root, folder)?;
    let dir = root.join(folder);
    let stamp = || fs::symlink_metadata(&dir).and_then(|m| m.modified()).ok();
    let before = stamp();
    let cache = CACHE.get_or_init(Default::default);
    if let Some(time) = before {
        if let Some((old, names)) = cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(root.to_owned(), folder.to_owned()))
        {
            if *old == time {
                return Ok(names.clone());
            }
        }
    }
    let names = Arc::new(
        entries(root, folder).map_err(|_| "Search incomplete. Use /open with an exact path.")?,
    );
    if let Some(time) = before.filter(|t| Some(*t) == stamp()) {
        let mut map = cache.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() >= 1024 {
            map.clear()
        }
        map.insert((root.to_owned(), folder.to_owned()), (time, names.clone()));
    }
    Ok(names)
}

fn apps(query: &str) -> Vec<(String, PathBuf)> {
    let mut dirs = vec![
        PathBuf::from("/usr/share/applications"),
        PathBuf::from("/usr/local/share/applications"),
        PathBuf::from("/var/lib/flatpak/exports/share/applications"),
        PathBuf::from("/var/lib/snapd/desktop/applications"),
    ];
    if let Some(home) = bribey_providers::keys::user_home() {
        dirs.push(home.join(".local/share/applications"));
    }
    apps_in(&dirs, query)
}

/// Desktop entries in `dirs` whose name, file name, keywords or generic name contain every word of `query`.
fn apps_in(dirs: &[PathBuf], query: &str) -> Vec<(String, PathBuf)> {
    let mut found = Vec::new();
    let words: Vec<String> = query.to_lowercase().split_whitespace().map(String::from).collect();
    for dir in dirs {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "desktop")
                || !path
                    .metadata()
                    .is_ok_and(|m| m.is_file() && m.len() < 262144)
            {
                continue;
            }
            let Ok(text) = fs::read_to_string(&path) else {
                continue;
            };
            let Some((_, body)) = text.split_once("[Desktop Entry]") else {
                continue;
            };
            let section = body.split("\n[").next().unwrap_or("");
            if !section.lines().any(|l| l == "Type=Application")
                || section
                    .lines()
                    .any(|l| matches!(l, "Hidden=true" | "NoDisplay=true"))
            {
                continue;
            }
            let Some(name) = section.lines().find_map(|l| l.strip_prefix("Name=")) else {
                continue;
            };
            let field = |key: &str| section.lines().find_map(|l| l.strip_prefix(key)).unwrap_or("");
            let stem = path.file_stem().unwrap_or_default().to_string_lossy().to_string();
            let haystack = format!("{name} {stem} {} {}", field("Keywords="), field("GenericName=")).to_lowercase();
            if words.iter().all(|w| haystack.contains(w.as_str())) {
                found.push((name.to_owned(), path));
            }
        }
    }
    found.sort();
    found
}

fn desktop(
    tools: &mut ChatTools,
    action: Action,
    target: &str,
    program: &str,
    args: &[&str],
    approve: &mut dyn FnMut(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<String, String> {
    use std::process::{Command, Stdio};
    tools.gate("shell")?;
    let prompt = super::visible_text(&format!("Launch outside the sandbox: {target}?"));
    tools.policy.authorize(
        action,
        target,
        target.split(['?', '#']).next().unwrap_or(""),
        tools.mode() != Mode::DontAsk || action == Action::Web,
        &mut || approve(&prompt) && !cancel.load(Ordering::SeqCst),
    )?;
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err("No desktop display available in this session.".into());
    }
    let mut child = Command::new(program)
        .args(args)
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok("Launch request sent to the desktop.".into())
}

fn external(
    t: &mut ChatTools,
    route: &str,
    arg: &str,
    approve: &mut dyn FnMut(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<String, String> {
    if bribey_providers::secret_scan::scan(arg, &bribey_providers::secret_scan::loaded_secrets())
        .is_some()
    {
        return Err(
            "Request contains a possible credential. Remove it before using external tools.".into(),
        );
    }
    match route {
        "/run" => t.run("shell", &json!({"command":arg}), approve, cancel),
        "/web" => t.run("web_search", &json!({"query":arg}), approve, cancel),
        "/inspect" => {
            t.run("browser_open", &json!({"url":arg}), approve, cancel)?;
            t.run("browser_inspect", &json!({}), approve, cancel)
        }
        "/browse" => {
            let url = url::Url::parse(arg).map_err(|_| "Use a full http:// or https:// address")?;
            if !matches!(url.scheme(), "http" | "https")
                || !url.username().is_empty()
                || url.password().is_some()
                || arg.chars().any(char::is_whitespace)
            {
                return Err(
                    "Only one HTTP(S) address without embedded credentials is supported".into(),
                );
            }
            desktop(
                t,
                Action::Web,
                url.as_str(),
                "/usr/bin/xdg-open",
                &[url.as_str()],
                approve,
                cancel,
            )
        }
        "/tool" => {
            if arg.is_empty()
                || !arg
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || b"_-+.".contains(&c))
            {
                return Err("Use /tool NAME".into());
            }
            t.permit(
                Action::Search,
                arg,
                false,
                "Search executable names?",
                approve,
                cancel,
            )?;
            for dir in std::env::split_paths(&std::env::var_os("PATH").unwrap_or_default())
                .filter(|d| d.is_absolute())
            {
                let path = dir.join(arg);
                if !path.is_file() {
                    continue;
                }
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    if !path
                        .metadata()
                        .is_ok_and(|m| m.permissions().mode() & 0o111 != 0)
                    {
                        continue;
                    }
                }
                return Ok(format!("{} (use /run for commands)", path.display()));
            }
            Err(format!("No executable named {arg} on PATH"))
        }
        "/app" | "/apps" => {
            t.permit(
                Action::Search,
                arg,
                false,
                "Search installed application names?",
                approve,
                cancel,
            )?;
            let found = apps(arg);
            if found.is_empty() {
                return Err(format!(
                    "No desktop application matching {arg:?}. Try /apps or /tool NAME."
                ));
            }
            if route == "/app" {
                // An exact name wins; otherwise a single match for every word of the request launches.
                let exact: Vec<_> = found
                    .iter()
                    .filter(|(name, p)| {
                        name.eq_ignore_ascii_case(arg)
                            || p.file_stem().is_some_and(|s| s.eq_ignore_ascii_case(arg))
                    })
                    .collect();
                let pick: Vec<_> = if exact.is_empty() { found.iter().collect() } else { exact };
                if let [(name, path)] = pick.as_slice() {
                    let file = path.to_str().ok_or("Invalid application path")?;
                    return desktop(
                        t,
                        Action::Shell,
                        &format!("gio launch {file} ({name})"),
                        "/usr/bin/gio",
                        &["launch", file],
                        approve,
                        cancel,
                    );
                }
            }
            Ok(format!(
                "Use /app with an exact name or ID.\n{}",
                found
                    .iter()
                    .take(50)
                    .map(|(n, p)| format!(
                        "{n} ({})",
                        p.file_stem().unwrap_or_default().to_string_lossy()
                    ))
                    .collect::<Vec<_>>()
                    .join("\n")
            ))
        }
        _ => Err("Unknown route".into()),
    }
}

#[test]
fn file_cycle() {
    use std::fs;
    let root = std::env::temp_dir().join(format!(
        "bribey-file-cycle-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    fs::create_dir(&root).unwrap();
    fs::create_dir(root.join("src")).unwrap();
    fs::write(root.join("README.md"), "top").unwrap();
    fs::write(root.join("src/README.md"), "nested").unwrap();
    fs::write(root.join("src/lib.rs"), "unique").unwrap();
    let run = |cmd, active| {
        execute(
            request(cmd, active).unwrap(),
            false,
            &root,
            Mode::Ask,
            &mut |_| panic!("unexpected approval"),
            &AtomicBool::new(false),
        )
    };
    let (_, listing) = run("Can you please list root files?", None).unwrap();
    assert!(listing.contains("README.md") && !listing.contains("src/lib.rs"));
    let (selected, matches) = run("Please find README.md", Some("src/lib.rs")).unwrap();
    assert_eq!(selected.as_deref(), Some("src/lib.rs"));
    assert!(matches.contains("src/README.md") && !matches.contains("nested"));
    assert!(run("Could you open README.md?", None)
        .unwrap()
        .1
        .contains("top"));
    assert!(run("open README.md", None).unwrap().1.contains("top"));
    let (path, body) = run("read lib.rs", None).unwrap();
    assert!(body.contains("unique"));
    assert_eq!(path.as_deref(), Some("src/lib.rs"));
    fs::write(root.join("src/lib.rs"), "updated").unwrap();
    assert!(run("read it", path.as_deref())
        .unwrap()
        .1
        .contains("updated"));
    assert!(run("/close", path.as_deref()).unwrap().0.is_none());
    fs::create_dir(root.join("other")).unwrap();
    fs::write(root.join("other/lib.rs"), "other").unwrap();
    assert!(run("open lib.rs", None).unwrap_err().contains("src/lib.rs"));
    assert!(run("read ../outside.txt", None).is_err());
    assert!(request("read lib.rs and explain it", None).is_none());
    fs::remove_file(root.join("README.md")).unwrap();
    assert!(run("read it", Some("README.md")).is_err());
    fs::create_dir(root.join("src/login")).unwrap();
    fs::write(root.join("src/login/form.rs"), "check_permission(user)").unwrap();
    assert!(run("open the login folder", None)
        .unwrap()
        .1
        .contains("form.rs"));
    assert_eq!(
        run("open form", None).unwrap().0.as_deref(),
        Some("src/login/form.rs")
    );
    assert!(run("/search permission(user)", None)
        .unwrap()
        .1
        .contains("src/login/form.rs"));
    assert!(run("/find login form", None)
        .unwrap()
        .1
        .contains("src/login/form.rs"));
    assert!(run("open src", None).unwrap().1.contains("login/"));
    assert!(run("open project root", None).unwrap().1.contains("src/"));
    fs::create_dir(root.join("other/login")).unwrap();
    assert!(run("open login folder", None)
        .unwrap_err()
        .contains("other/login/"));
    let mut prompts = 0;
    let mut check = |cmd: &str, private| {
        execute(
            request(cmd, None).unwrap(),
            private,
            &root,
            Mode::Ask,
            &mut |_| {
                prompts += 1;
                false
            },
            &AtomicBool::new(false),
        )
    };
    for cmd in [
        "/browse https://example.org",
        "/run echo hello",
        "/web example",
        "/app Browser",
        "/inspect http://localhost",
    ] {
        assert!(check(cmd, true).unwrap_err().contains("Private mode"));
    }
    assert!(check("/browse file:///etc/passwd", false).is_err());
    assert!(check("/tool bribey-nonexistent-73466", false).is_err());
    assert!(check("open https://example.org", false)
        .unwrap_err()
        .contains("did not approve"));
    assert_eq!(prompts, 1);
    let home = root.with_extension("private-home");
    let mut tools = ChatTools::init(&root, Mode::Ask, Some(&home), false).unwrap();
    tools.private_navigation = true;
    tools
        .search_text("permission(user)", &mut |_| false, &AtomicBool::new(false))
        .unwrap();
    let audit = fs::read_to_string(home.join("audit.log")).unwrap();
    assert!(audit.contains("[private]") && !audit.contains("permission(user)"));
    fs::remove_dir_all(home).unwrap();
    fs::remove_dir_all(root).unwrap();
}

#[test]
fn unslashed_search_sentences_go_to_the_model() {
    assert!(request("search for bugs and fix them", None).is_none());
    assert!(request("search the web for rust news", None).is_none());
    assert!(matches!(request("search for login", None), Some(Request::Content(t, _)) if t == "login"));
    assert!(matches!(request("search \"login flow\"", None), Some(Request::Content(t, _)) if t == "login flow"));
    assert!(matches!(request("/search login flow", None), Some(Request::Content(t, _)) if t == "login flow"));
}

#[test]
fn app_match_uses_every_word_of_the_request() {
    let dir = std::env::temp_dir().join(format!("bribey-apps-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let entry = |file: &str, name: &str, extra: &str| fs::write(dir.join(file), format!("[Desktop Entry]\nType=Application\nName={name}\n{extra}\n")).unwrap();
    entry("brave-browser.desktop", "Brave Web Browser", "Keywords=internet;web;");
    entry("firefox.desktop", "Firefox", "GenericName=Web Browser");
    entry("hidden.desktop", "Brave Hidden", "NoDisplay=true");
    let dirs = [dir.clone()];
    let names = |q: &str| apps_in(&dirs, q).into_iter().map(|(n, _)| n).collect::<Vec<_>>();
    assert_eq!(names("brave browser"), ["Brave Web Browser"]);
    assert_eq!(names("web browser"), ["Brave Web Browser", "Firefox"]);
    assert_eq!(names("brave"), ["Brave Web Browser"]);
    assert!(names("brave editor").is_empty());
    let _ = fs::remove_dir_all(&dir);
}
