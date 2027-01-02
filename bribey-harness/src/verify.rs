//! The trusted contract and the outcome decision. The model never chooses the checks or the outcome.
//! Checks run in their own process group with an allowlisted environment, a time limit and capped output.

use std::ffi::OsString;
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use bribey_core::Outcome;

use crate::changes::{self, Changes, Kind};
use crate::{sandbox, workspace};

#[derive(Debug, Clone, Default)]
pub struct Contract {
    /// Each check is an argv run with no shell. A first item of `hidden:` marks an acceptance check: it runs only
    /// on the fresh copy, after the model has finished. List the files it uses in `protected` too.
    pub checks: Vec<Vec<String>>,
    /// Files or directories the model may edit.
    pub allowed: Vec<String>,
    /// Files or directories the model may never read, search or edit.
    /// An `ro:` prefix (`ro:tests`) instead means readable but immutable.
    pub protected: Vec<String>,
    /// Fail when nothing changed.
    pub require_change: bool,
    /// Creating new files is denied unless the task allows it.
    pub allow_new_files: bool,
}

impl Contract {
    pub fn is_protected(&self, rel: &str) -> bool {
        self.protected.iter().any(|p| under(&crate::workspace::fold_case(p), &crate::workspace::fold_case(rel)))
    }

    pub fn is_immutable(&self, rel: &str) -> bool {
        self.protected.iter().filter_map(|p| p.strip_prefix(IMMUTABLE)).any(|p| under(&crate::workspace::fold_case(p), &crate::workspace::fold_case(rel)))
    }

    fn visible_checks(&self) -> impl Iterator<Item = &Vec<String>> {
        self.checks.iter().filter(|a| !is_hidden(a))
    }
}

const IMMUTABLE: &str = "ro:";
const HIDDEN: &str = "hidden:";

fn is_hidden(argv: &[String]) -> bool {
    argv.first().is_some_and(|a| a == HIDDEN)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckResult {
    pub argv: Vec<String>,
    pub code: Option<i32>,
    pub timed_out: bool,
    pub output: String,
    /// Judged on the whole captured output, not just the tail kept in `output`.
    pub zero_tests: bool,
}

fn under(dir: &str, rel: &str) -> bool {
    let dir = dir.trim_end_matches('/');
    rel == dir || rel.starts_with(&format!("{dir}/"))
}

/// A change to a test or to a file the contract names as a check input. It needs its own approval.
pub fn is_test_path(c: &Contract, rel: &str) -> bool {
    let rel = &*crate::workspace::fold_case(rel);
    let (dirs, name) = rel.rsplit_once('/').unwrap_or(("", rel));
    let stem = name.split('.').next().unwrap_or(name);
    dirs.split('/').any(|d| matches!(d, "tests" | "test" | "__tests__" | "spec"))
        || (name.contains('.') && (stem.starts_with("test_") || name.contains("_test.")))
        || name.contains(".test.")
        || name.contains(".spec.")
        || name == "conftest.py"
        || c.protected.iter().any(|p| under(&crate::workspace::fold_case(p.strip_prefix(IMMUTABLE).unwrap_or(p)), rel))
}

/// (code changes, test changes)
pub fn split_tests(c: &Contract, changes: &Changes) -> (Changes, Changes) {
    changes.clone().into_iter().partition(|(path, _)| !is_test_path(c, path))
}

// Treat a mixed file as one approval unit. A changed Rust test section must
// never be part of the code-only candidate used to prove the original tests pass.
fn rust_test_section(text: &str) -> &str {
    static MARK: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let mark = MARK.get_or_init(|| regex::Regex::new(
        r"#\s*\[\s*(?:cfg\s*\([^\]]*\btest\b|(?:\w+::)*test\b)"
    ).expect("static Rust test pattern"));
    mark.find(text).map_or("", |m| &text[m.start()..])
}

pub(crate) fn split_candidate(c: &Contract, changes: &Changes, source: &Path, stage: &Path) -> (Changes, Changes) {
    let (mut code, mut tests) = split_tests(c, changes);
    code.retain(|path, kind| {
        if !path.ends_with(".rs") { return true; }
        let read = |root: &Path| -> Option<String> {
            let file = workspace::check_target(root, path).ok()?;
            match fs::read_to_string(file) {
                Ok(text) => Some(text),
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => Some(String::new()),
                Err(_) => None,
            }
        };
        let unchanged = read(source).zip(read(stage)).is_some_and(|(a,b)| rust_test_section(&a) == rust_test_section(&b));
        if !unchanged { tests.insert(path.clone(), *kind); }
        unchanged
    });
    (code, tests)
}

pub fn in_scope(c: &Contract, rel: &str) -> Result<(), String> {
    if c.is_protected(rel) {
        return Err(format!("{rel} is protected"));
    }
    if c.is_immutable(rel) {
        return Err(format!("{rel} is immutable"));
    }
    if c.allowed.iter().any(|a| under(a, rel)) {
        Ok(())
    } else {
        Err(format!("{rel} is outside the editable paths"))
    }
}

/// Zero-test runs look green but prove nothing. A run counts as empty only when some runner reported zero and none
/// reported a positive count: cargo prints "running 0 tests" for empty targets next to real ones.
pub fn ran_zero_tests(output: &str) -> bool {
    let mut zero = output.contains("no tests ran");
    for line in output.lines() {
        let words: Vec<&str> = line.split_whitespace().collect();
        let count = match words.as_slice() {
            ["running" | "Ran" | "collected", n, "test" | "tests" | "item" | "items", ..] => n,
            ["#" | "ℹ", "tests", n] | ["tests", n] => n,
            [n, "passing", ..] => n,
            [.., n, "passed" | "passed,", _, _] | [.., n, "passed" | "passed,", _, _, _] if line.starts_with('=') => n,
            _ => continue,
        };
        match count.parse::<u64>() {
            Ok(0) => zero = true,
            Ok(_) => return false,
            Err(_) => {}
        }
    }
    zero
}

/// True when every check ran to completion, exited 0 and did not run zero tests.
pub fn checks_pass(c: &Contract, results: &[CheckResult]) -> bool {
    results.len() == c.checks.len()
        && results.iter().all(|r| !r.timed_out && r.code == Some(0) && !r.zero_tests)
}

pub fn decide(c: &Contract, changes: &Changes, results: &[CheckResult]) -> Outcome {
    if c.checks.is_empty() {
        return Outcome::Blocked("no checks configured".into());
    }
    for (path, kind) in changes {
        if let Err(e) = in_scope(c, path) {
            return Outcome::NotDone(e);
        }
        if *kind == Kind::Delete {
            return Outcome::NotDone(format!("deleting {path} needs --allow-delete and an approval"));
        }
        if *kind == Kind::Add && !c.allow_new_files {
            return Outcome::NotDone(format!("creating {path} is not allowed for this task (add --allow-new-files)"));
        }
    }
    if results.len() != c.visible_checks().count() {
        return Outcome::NotDone("checks were not all run".into());
    }
    // Names the check by position; `run` adds the redacted command and output for the model.
    if let Some(i) = results.iter().position(|r| r.timed_out || r.code != Some(0)) {
        let what = if results[i].timed_out { "timed out" } else { "failed" };
        return Outcome::NotDone(format!("check {} of {} {what}", i + 1, results.len()));
    }
    if results.iter().any(|r| r.zero_tests) {
        return Outcome::NotDone("a check ran zero tests".into());
    }
    if changes.is_empty() {
        if !c.require_change {
            return Outcome::AlreadySatisfied;
        }
        let editable: Vec<&str> = c.allowed.iter().filter(|a| !c.is_protected(a) && !c.is_immutable(a)).take(8).map(String::as_str).collect();
        let editable = if editable.is_empty() { "no path is editable".to_string() } else { format!("editable: {}", editable.join(", ")) };
        return Outcome::NotDone(format!(
            "no change was made: change a file with edit or write ({editable}), then call finish again; a question that needs no change is run with --answer"
        ));
    }
    Outcome::Done
}

const DETAIL_BYTES: usize = 2000;

/// What the model is told about a failed check: the command, how it ended and the output from the first line that
/// looks like the failure, redacted. Also returns that line. None when every check passed.
pub fn failure_detail(root: &Path, c: &Contract, results: &[CheckResult]) -> Option<(String, String)> {
    // The same order as `decide`, so the detail is of the check the headline names.
    let r = results.iter().find(|r| r.timed_out || r.code != Some(0)).or_else(|| results.iter().find(|r| r.zero_tests))?;
    // `env K=V` only points rustup at the user's home: noise, and a private path.
    let skip = if r.argv.first().is_some_and(|a| a == "env") { 1 + r.argv[1..].iter().take_while(|a| a.contains('=')).count() } else { 0 };
    let command = redact(root, c, &r.argv[skip..].join(" "));
    let how = match (r.timed_out, r.code) {
        (true, _) => "timed out".to_string(),
        (_, Some(0)) => "exit code 0 but no tests ran".to_string(),
        (_, Some(code)) => format!("exit code {code}"),
        _ => "did not run".to_string(),
    };
    // A kept tail starts mid-line, and part of a protected line would slip past `redact`: drop that line.
    // The head ends on a newline, so it is whole and stays.
    let whole = match r.output.split_once(HEAD_MARK) {
        Some((head, tail)) => format!("{head}{HEAD_MARK}{}", tail.split_once('\n').map_or("", |(_, rest)| rest)),
        None => r.output.clone(),
    };
    let output = redact(root, c, &whole);
    let lines: Vec<&str> = output.lines().filter(|l| !l.trim().is_empty() && !crate::tools::progress(l)).collect();
    let marks = ["error", "fail", "panic", "assert", "not found", "exception", "traceback"];
    let err = lines.iter().position(|l| marks.iter().any(|m| l.to_ascii_lowercase().contains(m))).unwrap_or(0);
    // Start at the first error, or at the "earlier output omitted" note when that comes first, so the note is shown.
    let note = lines.iter().position(|l| l.contains("earlier output omitted"));
    let start = note.map_or(err, |n| n.min(err));
    let mut shown = lines.get(start..).unwrap_or_default().join("\n");
    if shown.len() > DETAIL_BYTES {
        let mut end = DETAIL_BYTES;
        while !shown.is_char_boundary(end) {
            end -= 1;
        }
        shown.truncate(end);
        shown.push_str("\n[truncated: output cut at 2000 bytes]");
    }
    let line: String = lines.get(err).map_or_else(|| format!("{command}: {how}"), |l| l.chars().take(200).collect());
    if shown.is_empty() {
        shown = "(no output)".into();
    }
    // From the whole output, not `shown`, which is cut.
    let mut tests = failed_tests(&output);
    if !tests.is_empty() {
        tests.push('\n');
    }
    Some((format!("command: {command}\n{how}\n{tests}output:\n{shown}"), line))
}

/// `FAILED_TESTS:` lines for a failed check's (redacted) output, or nothing when no known format matches.
pub(crate) fn failed_tests(output: &str) -> String {
    // (name, file:line); cargo names a test twice, so names are unique.
    let mut found: Vec<(String, Option<String>)> = Vec::new();
    let mut add = |name: &str, at: Option<String>| match found.iter_mut().find(|(n, _)| n == name) {
        Some(f) => f.1 = f.1.take().or(at),
        None => found.push((name.to_string(), at)),
    };
    // The cargo `---- name stdout ----` section or node `not ok` entry a location belongs to.
    let mut current: Option<String> = None;
    for line in output.lines() {
        let text = line.trim();
        if let Some(name) = text.strip_prefix("test ").and_then(|t| t.strip_suffix(" ... FAILED")) {
            add(name.strip_suffix(" - should panic").unwrap_or(name), None);
        } else if let Some(name) = text.strip_prefix("---- ").and_then(|t| t.strip_suffix(" stdout ----")) {
            add(name, None);
            current = Some(name.to_string());
        } else if let Some((_, rest)) = text.split_once("panicked at ").filter(|_| text.starts_with("thread ")) {
            // `file:line:col:` now; `'message', file:line:col` before Rust 1.73.
            let at = rest.rsplit(", ").next().and_then(|a| file_line(a.trim_end_matches(':')));
            if let (Some(name), Some(at)) = (&current, at) {
                add(name, Some(at));
            }
        } else if let Some(name) = text.strip_prefix("FAILED ").filter(|t| t.contains("::")) {
            add(name.split(" - ").next().unwrap_or(name), None);
        } else if let Some(rest) = text.strip_prefix("not ok ") {
            current = None;
            if !rest.contains("# TODO") && !rest.contains("# SKIP") {
                let name = rest.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches([' ', '-']);
                if !name.is_empty() {
                    add(name, None);
                    current = Some(name.to_string());
                }
            }
        } else if text.starts_with("ok ") {
            current = None;
        } else if let Some(at) = text.strip_prefix("location: ") {
            if let (Some(name), Some(at)) = (&current, file_line(at.trim_matches(['\'', '"']))) {
                add(name, Some(at));
            }
        }
    }
    if found.is_empty() {
        return String::new();
    }
    let mut out = String::from("FAILED_TESTS:");
    for (name, at) in found.iter().take(MAX_FAILED) {
        let name: String = name.chars().take(160).collect();
        out.push_str(&format!("\n{name}{}", at.as_ref().map(|a| format!(" {a}")).unwrap_or_default()));
    }
    if found.len() > MAX_FAILED {
        out.push_str(&format!("\nand {} more", found.len() - MAX_FAILED));
    }
    out
}

const MAX_FAILED: usize = 10;

/// `file:line` of a `file:line:col`.
fn file_line(at: &str) -> Option<String> {
    let (rest, col) = at.rsplit_once(':')?;
    let (file, line) = rest.rsplit_once(':')?;
    let number = |n: &str| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit());
    (number(line) && number(col) && !file.is_empty()).then(|| rest.to_string())
}

const DENIALS: [&str; 5] = ["permission denied", "operation not permitted", "access is denied", "landlock", "seccomp"];

/// The path outside the project that a failed check was refused, if its output says so. A path must be named and
/// exist (so must its folder, for a file not yet made): a test that only prints "permission denied" is an ordinary
/// failure, and so is a denial an edit can fix: a path inside the project, or one an editable file names.
pub fn denied_path(root: &Path, c: &Contract, results: &[CheckResult]) -> Option<String> {
    let root = fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
    let refused = |word: &str| {
        let word = word.trim_end_matches([':', ',', '.', ';', ']']);
        let p = Path::new(word);
        let real = p.exists() || p.parent().is_some_and(|d| d.parent().is_some() && d.is_dir());
        (p.is_absolute() && real && !p.starts_with(&root) && !named_by_code(&root, c, word)).then(|| word.to_string())
    };
    // Programs and libraries the checks may run are not what was refused.
    let system = |word: &str| ["/usr/", "/bin/", "/sbin/", "/lib"].iter().any(|d| word.starts_with(d));
    for r in results.iter().filter(|r| !r.timed_out && r.code != Some(0)) {
        let output = redact(&root, c, &r.output);
        for line in output.lines() {
            let lower = line.to_ascii_lowercase();
            if !DENIALS.iter().any(|d| lower.contains(d)) && !line.contains("EACCES") && !line.contains("EPERM") {
                continue;
            }
            let named = line.split(|ch: char| ch.is_whitespace() || "'\"`()".contains(ch)).filter_map(refused).next_back();
            // Some programs do not say which file: then it is the one the check names outside the project.
            // The program itself only when it did not start: one that ran was not what was refused.
            let skip = usize::from(!matches!(r.code, None | Some(126)));
            let found = named.or_else(|| r.argv.iter().skip(skip).rev().filter(|a| !system(a)).find_map(|a| refused(a)));
            if found.is_some() {
                return found;
            }
        }
    }
    None
}

/// True when a file the model may edit holds the path.
fn named_by_code(root: &Path, c: &Contract, path: &str) -> bool {
    workspace::snapshot(root).is_ok_and(|files| {
        files.keys().filter(|f| in_scope(c, f).is_ok()).any(|f| fs::read_to_string(root.join(f)).is_ok_and(|text| text.contains(path)))
    })
}

/// What the model is told about such a refusal.
pub fn environment_denied(path: &str) -> String {
    format!(
        "CHECK_ENVIRONMENT_DENIED: the check sandbox refused {path:?}; editing code cannot fix this. Next: call finish \
         with status \"blocked\" and ask the user to move what the check needs into the project"
    )
}

/// Hides protected paths and the content of protected files from anything the model can see.
/// Only lines of 8+ characters are matched, so short common tokens are not blanked everywhere.
pub fn redact(root: &Path, c: &Contract, text: &str) -> String {
    let mut out = text.to_string();
    let Ok(files) = workspace::snapshot(root) else { return out };
    for rel in files.keys().filter(|r| c.is_protected(r)) {
        out = out.replace(rel.as_str(), "[protected]");
        if let Ok(body) = fs::read_to_string(root.join(rel)) {
            for line in body.lines().map(str::trim).filter(|l| l.len() >= 8) {
                out = out.replace(line, "[protected line]");
            }
        }
    }
    out
}

/// Re-runs the checks on a brand-new copy: the original plus the change set written into it.
/// A pass here means the change works on its own, not because of something left in the working copy.
pub fn fresh_check(
    source: &Path,
    staged: &Path,
    changes: &Changes,
    c: &Contract,
    timeout: Duration,
    cancel: &AtomicBool,
) -> Result<Vec<CheckResult>, String> {
    let mut name = staged.as_os_str().to_owned();
    name.push("-fresh");
    let dir = PathBuf::from(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let result = (|| {
        workspace::stage(source, &dir).map_err(|e| e.to_string())?;
        changes::apply(&dir, staged, changes)?;
        // Every check, hidden ones included: the model is finished and sees none of these results.
        announce_sandbox();
        let results = c.checks.iter().map(|argv| run_one(argv, &dir, timeout, cancel)).collect();
        if cancel.load(Ordering::SeqCst) { Err("check cancelled".into()) } else { Ok(results) }
    })();
    let _ = fs::remove_dir_all(&dir);
    result
}

/// Which isolation a check runs under: "landlock+seccomp" (Linux), "seatbelt" (macOS), or "none" (host filesystem
/// and network; the env allowlist still applies). Probed once per process by running `true` inside the sandbox.
pub fn sandbox_mode() -> &'static str {
    static MODE: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    MODE.get_or_init(|| {
        let probe = || {
            let mut probe = sandbox::wrap(&["true".into()], Path::new("/dev/null")).ok()?;
            probe.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
            probe.status().ok()
        };
        // On Windows `wrap` only builds a request that `spawn` confines, so the self-test stands in for this probe.
        let passed = cfg!(windows) || probe().is_some_and(|s| s.success());
        if sandbox::supported() && passed { sandbox::MODE } else { "none" }
    })
}

/// Windows: the temp, home and local-app-data variables name the run's scratch folder, the only folder a confined
/// command may write. Without LOCALAPPDATA the AppContainer launch fails.
#[cfg(windows)]
pub(crate) fn scratch_env(command: &mut Command, scratch: &Path) {
    command.env("TEMP", scratch).env("TMP", scratch).env("HOME", scratch).env("LOCALAPPDATA", scratch);
}

#[cfg(not(windows))]
pub(crate) fn scratch_env(_: &mut Command, _: &Path) {}

/// rustc, linkers and mktemp need a temp folder and /tmp is closed to checks. Outside Linux it sits under `target/`, which
/// snapshots skip, so leftovers never count as model changes.
#[cfg(not(target_os = "linux"))]
fn sandbox_tmp(root: &Path) -> std::io::Result<PathBuf> {
    let mut dir = fs::canonicalize(root)?;
    for part in ["target", ".ceo-tmp"] {
        dir.push(part);
        match fs::create_dir(&dir) {
            Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => return Err(e),
            // A check could have planted a symlink; never follow it.
            _ if !fs::symlink_metadata(&dir)?.is_dir() => return Err(std::io::Error::other("target is not a folder")),
            _ => {}
        }
    }
    Ok(dir)
}

/// The temp folder of one sandboxed check outside Linux. Dropped when the check has ended, it removes that folder and
/// `target/` when this check created it and it is empty, so no check leaves `target/.ceo-tmp` behind in the project.
#[cfg(not(target_os = "linux"))]
struct ScratchTmp {
    dir: PathBuf,
    made_target: bool,
}

#[cfg(not(target_os = "linux"))]
impl ScratchTmp {
    fn make(root: &Path) -> std::io::Result<Self> {
        let made_target = !fs::canonicalize(root)?.join("target").exists();
        Ok(Self { dir: sandbox_tmp(root)?, made_target })
    }
}

#[cfg(not(target_os = "linux"))]
impl Drop for ScratchTmp {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
        if let (true, Some(target)) = (self.made_target, self.dir.parent()) {
            // Fails, harmlessly, if the check left anything else in target/.
            let _ = fs::remove_dir(target);
        }
    }
}

// Unit-test builds of this crate start allowed, so tests run on hosts without bubblewrap. Release builds start refused.
static ALLOW_UNSANDBOXED: AtomicBool = AtomicBool::new(cfg!(test));

/// Only for the user's explicit `--allow-unsandboxed-checks`. Without it, no check runs when there is no sandbox.
pub fn allow_unsandboxed() {
    ALLOW_UNSANDBOXED.store(true, Ordering::SeqCst);
}

/// One line for `doctor`: the platform, its sandbox, and the tools that cannot run without one. Without one the
/// shell tools run only under the Windows opt-in (`winshell`); checks can be allowed by the user.
pub fn platform_line(mode: &str) -> String {
    let off = match mode {
        "none" if crate::winshell::unconfined() => "disabled: plugin tools; run_check needs --allow-unsandboxed-checks; shell tools are on with no file or network confinement",
        "none" if cfg!(windows) => "disabled: shell, shell_output, shell_stop, plugin tools; run_check needs --allow-unsandboxed-checks (the AppContainer self-test did not pass)",
        "none" => "disabled: shell, shell_output, shell_stop, plugin tools; run_check needs --allow-unsandboxed-checks",
        // Plugins are only wired up on Linux (plugins.rs).
        "seatbelt" => "disabled: plugin tools",
        _ => "disabled: none",
    };
    format!("{} {}; sandbox: {mode}; {off}", std::env::consts::OS, std::env::consts::ARCH)
}

fn gate(mode: &str, allowed: bool) -> Result<(), String> {
    if mode != "none" || allowed {
        return Ok(());
    }
    Err(format!(
        "refusing to run checks: no OS sandbox is available on this {} host (needs Linux with Landlock ABI 3+ and seccomp, or macOS with sandbox-exec), \
         and checks execute repository code. Either run on such a kernel, or pass --allow-unsandboxed-checks to run them on this host",
        std::env::consts::OS
    ))
}

/// Ok when checks may run here; the error says why not and what to do.
pub fn check_gate() -> Result<(), String> {
    gate(sandbox_mode(), ALLOW_UNSANDBOXED.load(Ordering::SeqCst))
}

fn label(mode: &'static str, allowed: bool) -> &'static str {
    if mode == "none" && allowed { "unsandboxed" } else { mode }
}

/// What to record for this process: the sandbox mode, or "unsandboxed" when the user opted into host checks.
pub fn sandbox_label() -> &'static str {
    label(sandbox_mode(), ALLOW_UNSANDBOXED.load(Ordering::SeqCst))
}

fn sandbox_line(mode: &str) -> String {
    if mode == "unsandboxed" {
        return "sandbox: none\nWARNING: unsandboxed: checks run repository code on this host with your files and network".into();
    }
    format!("sandbox: {mode}")
}

/// Printed once per process, to stderr so JSON on stdout stays clean.
fn announce_sandbox() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| eprintln!("{}", sandbox_line(sandbox_label())));
}

/// Run each visible check with no shell, in `root`, with a time limit. Hidden checks are left to `fresh_check`,
/// because these results reach the model.
/// When `cancel` turns true the running check's process group is killed and no later check starts; a cancelled
/// check has no exit code, so it never passes.
pub fn run_checks(c: &Contract, root: &Path, timeout: Duration, cancel: &AtomicBool) -> Vec<CheckResult> {
    announce_sandbox();
    c.visible_checks().map(|argv| run_one(argv, root, timeout, cancel)).collect()
}

/// One linter under the same gate, sandbox and limits as a check. Unlike a check it is told where the Rust
/// toolchain is (rustfmt is a rustup proxy) and keeps Python's bytecode out of the project.
pub(crate) fn run_lint(argv: &[String], root: &Path, timeout: Duration, cancel: &AtomicBool) -> CheckResult {
    announce_sandbox();
    spawn_one(argv, root, timeout, cancel, true)
}

/// Checks running now. A check has its own process group, so Ctrl-C must cancel it rather than kill only us.
pub static CHECKING: AtomicUsize = AtomicUsize::new(0);

struct Checking;
impl Drop for Checking {
    fn drop(&mut self) {
        CHECKING.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The only variables a check sees. Everything else, API keys included, is dropped.
pub(crate) fn check_env(root: &Path) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = ["PATH", "LANG", "LC_ALL", "TERM", "CARGO_HOME"]
        .iter()
        .filter_map(|k| std::env::var_os(k).map(|v| (OsString::from(k), v)))
        .collect();
    env.push(("HOME".into(), root.as_os_str().to_os_string()));
    env.push(("PYTHONDONTWRITEBYTECODE".into(), "1".into()));
    // Windows programs fail to start without these. USERPROFILE is deliberately not passed: it would expose the real
    // profile (ssh keys, package-manager tokens) to repository code. RUSTUP_HOME and CARGO_HOME are passed explicitly.
    #[cfg(windows)]
    {
        env.extend(
            ["SystemRoot", "SystemDrive", "PATHEXT", "TEMP", "TMP", "COMSPEC", "RUSTUP_HOME"]
                .iter()
                .filter_map(|k| std::env::var_os(k).map(|v| (OsString::from(k), v))),
        );
    }
    env
}

const KEEP_OUTPUT: usize = 64 * 1024;
const SHOW_TAIL: usize = 4000;
/// Bytes of a check's output start kept, so an early error is still shown.
const SHOW_HEAD: usize = 1000;
const HEAD_MARK: &str = "\n[truncated: earlier output omitted]\n";
const DRAIN_WAIT: Duration = Duration::from_millis(500);

fn run_one(argv: &[String], root: &Path, timeout: Duration, cancel: &AtomicBool) -> CheckResult {
    spawn_one(argv, root, timeout, cancel, false)
}

fn spawn_one(argv: &[String], root: &Path, timeout: Duration, cancel: &AtomicBool, lint: bool) -> CheckResult {
    let full = argv;
    let fail = |output: String| CheckResult { argv: full.to_vec(), code: None, timed_out: false, output, zero_tests: false };
    // Before the sandbox probe, which runs once per process and can take seconds: a cancelled check never starts.
    if cancel.load(Ordering::SeqCst) {
        return fail("cancelled".into());
    }
    let argv = if is_hidden(argv) { &argv[1..] } else { argv };
    if argv.is_empty() {
        return fail("empty check".into());
    }
    // Windows: resolve the program through PATHEXT (npm -> npm.cmd) and apply its python3/sh fallbacks. Unix: unchanged.
    let resolved = match bribey_providers::program::check_argv(argv) {
        Ok(r) => r,
        Err(e) => return fail(e),
    };
    let argv = &resolved[..];
    // The single place a check is spawned, so the refusal lives here.
    if let Err(e) = check_gate() {
        return fail(e);
    }
    let sandboxed = sandbox_mode() != "none";
    // On Linux a check also gets loopback TCP and its own short temp folder, which `_tmp` removes on return.
    #[cfg(target_os = "linux")]
    let wrap = sandbox::wrap_check;
    #[cfg(not(target_os = "linux"))]
    let wrap = |argv: &[String], root: &Path| sandbox::wrap(argv, root).map(|c| (c, ()));
    let (mut command, _tmp) = if sandboxed {
        match wrap(argv, root) {
            Ok((c, tmp)) => (c, Some(tmp)),
            Err(e) => return fail(format!("cannot sandbox: {e}")),
        }
    } else {
        let mut host = Command::new(&argv[0]);
        host.args(&argv[1..]);
        (host, None)
    };
    command
        .current_dir(root)
        .env_clear()
        .envs(check_env(root))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "linux")]
    if let Some(tmp) = &_tmp {
        // HOME too: a browser's profile and caches there would count as files the model made.
        command.env("TMPDIR", tmp.path()).env("HOME", tmp.path());
    }
    #[cfg(not(target_os = "linux"))]
    let _scratch = if sandboxed {
        match ScratchTmp::make(root) {
            Ok(s) => {
                scratch_env(&mut command, &s.dir);
                command.env("TMPDIR", &s.dir);
                Some(s)
            }
            Err(e) => return fail(format!("cannot sandbox: {e}")),
        }
    } else {
        None
    };
    if lint {
        let home = std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" });
        if let Some(rustup) = std::env::var_os("RUSTUP_HOME").or_else(|| home.map(|h| PathBuf::from(h).join(".rustup").into())) {
            command.env("RUSTUP_HOME", rustup);
        }
        // The temp folder set above, else (unsandboxed) the system one.
        let tmp = command.get_envs().find(|(k, _)| *k == "TMPDIR").and_then(|(_, v)| v.map(PathBuf::from));
        command.env("PYTHONPYCACHEPREFIX", tmp.unwrap_or_else(std::env::temp_dir));
    }
    CHECKING.fetch_add(1, Ordering::SeqCst);
    let _checking = Checking;
    if cancel.load(Ordering::SeqCst) {
        return fail("cancelled".into());
    }
    // The tree handle lets a timeout kill everything the check started.
    let (mut child, tree) = match sandbox::spawn(&mut command) {
        Ok(c) => c,
        Err(e) => return fail(format!("cannot start: {e}")),
    };
    let output = Arc::new(Mutex::new(Vec::new()));
    let mut readers = Vec::new();
    if let Some(out) = child.stdout.take() {
        readers.push(pump(out, output.clone()));
    }
    if let Some(err) = child.stderr.take() {
        readers.push(pump(err, output.clone()));
    }

    let started = Instant::now();
    let mut cancelled = false;
    let (code, timed_out) = loop {
        if cancel.load(Ordering::SeqCst) {
            cancelled = true;
            break (None, false);
        }
        match child.try_wait() {
            Ok(Some(status)) => break (status.code(), false),
            Ok(None) if started.elapsed() >= timeout => break (None, true),
            Ok(None) => thread::sleep(Duration::from_millis(10)),
            Err(_) => break (None, false),
        }
    };
    // Kill what the check left behind, then give the pipes a moment to close.
    tree.kill();
    let _ = child.wait();
    let until = Instant::now() + DRAIN_WAIT;
    while readers.iter().any(|r| !r.load(Ordering::SeqCst)) && Instant::now() < until {
        thread::sleep(Duration::from_millis(5));
    }
    let bytes = output.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if cancelled {
        return fail("cancelled".into());
    }
    // Keep the head (the first error is often there) and the newest tail, within SHOW_TAIL in total.
    let kept = if bytes.len() > SHOW_TAIL {
        // The head must end on a newline: a cut line could hold part of a protected line that `redact` would miss.
        let head_end = bytes[..SHOW_HEAD].iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
        let tail = &bytes[bytes.len() - (SHOW_TAIL - head_end - HEAD_MARK.len())..];
        format!("{}{HEAD_MARK}{}", String::from_utf8_lossy(&bytes[..head_end]), String::from_utf8_lossy(tail))
    } else {
        String::from_utf8_lossy(&bytes).into_owned()
    };
    CheckResult {
        argv: full.to_vec(),
        code,
        timed_out,
        output: kept,
        zero_tests: ran_zero_tests(&String::from_utf8_lossy(&bytes)),
    }
}

/// Reads a pipe into the shared buffer, keeping only the newest KEEP_OUTPUT bytes. The flag flips at EOF.
fn pump<R: Read + Send + 'static>(mut from: R, into: Arc<Mutex<Vec<u8>>>) -> Arc<AtomicBool> {
    let finished = Arc::new(AtomicBool::new(false));
    let flag = finished.clone();
    thread::spawn(move || {
        let mut chunk = [0u8; 8192];
        while let Ok(n) = from.read(&mut chunk) {
            if n == 0 {
                break;
            }
            let mut buf = into.lock().unwrap_or_else(|p| p.into_inner());
            buf.extend_from_slice(&chunk[..n]);
            if buf.len() > KEEP_OUTPUT {
                let excess = buf.len() - KEEP_OUTPUT;
                buf.drain(..excess);
            }
        }
        flag.store(true, Ordering::SeqCst);
    });
    finished
}

#[cfg(test)]
mod tests {
    #[test]
    fn inline_test_edits_are_separate_from_code() {
        let section = super::rust_test_section;
        assert_eq!(section("fn x() {}"), "");
        assert_eq!(section("old #[cfg(test)] mod tests {}"), section("new #[cfg(test)] mod tests {}"));
        assert_ne!(section("#[tokio::test] fn x(){assert!(false)}"), section("#[tokio::test] fn x(){}"));
        assert_ne!(section("# [ cfg ( test ) ] mod tests {}"), "");
    }
    #[test]
    fn failed_tests_are_named_for_cargo_pytest_and_node_only() {
        let cargo = "running 3 tests\ntest a::adds ... FAILED\ntest a::ok ... ok\ntest old ... FAILED\n\n---- a::adds stdout ----\n\nthread 'a::adds' (7) panicked at src/lib.rs:12:9:\nassertion failed\n---- old stdout ----\nthread 'old' panicked at 'boom, twice', src/old.rs:3:5\n";
        assert_eq!(failed_tests(cargo), "FAILED_TESTS:\na::adds src/lib.rs:12\nold src/old.rs:3");
        let pytest = "FAILED tests/test_a.py::test_x - assert 1 == 2\nFAILED to connect\n";
        assert_eq!(failed_tests(pytest), "FAILED_TESTS:\ntests/test_a.py::test_x");
        let node = "TAP version 13\nnot ok 1 - adds numbers\n  ---\n  location: '/w/a.test.js:4:1'\n  ...\nnot ok 2 - later # TODO\nok 3 - fine\n";
        assert_eq!(failed_tests(node), "FAILED_TESTS:\nadds numbers /w/a.test.js:4");
        assert_eq!(failed_tests("error: something failed\nFAIL x_test.go:3\n"), "");
        let many: String = (0..13).map(|i| format!("test t{i} ... FAILED\n")).collect();
        let out = failed_tests(&many);
        assert!(out.ends_with("t9\nand 3 more") && out.lines().count() == 12, "{out}");
    }

    #[test]
    fn a_failure_detail_carries_the_failed_tests() {
        let r = CheckResult { argv: vec!["cargo".into()], code: Some(101), timed_out: false, output: "test t ... FAILED\n".into(), zero_tests: false };
        let (detail, _) = failure_detail(std::path::Path::new("/nonexistent"), &Contract::default(), &[r]).unwrap();
        assert!(detail.contains("\nFAILED_TESTS:\nt\noutput:\n"), "{detail}");
    }

    use super::*;
    use std::collections::BTreeMap;

    fn contract() -> Contract {
        Contract {
            checks: vec![vec!["true".into()]],
            allowed: vec!["src".into()],
            protected: vec!["tests".into()],
            require_change: true,
            allow_new_files: false,
        }
    }

    fn one_change(path: &str) -> Changes {
        let mut m = BTreeMap::new();
        m.insert(path.to_string(), Kind::Modify);
        m
    }

    fn green() -> Vec<CheckResult> {
        vec![CheckResult { argv: vec!["true".into()], code: Some(0), timed_out: false, output: "ok".into(), zero_tests: false }]
    }

    fn scratch(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ceo-verify-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn no_checks_is_blocked_before_anything_else() {
        let mut c = contract();
        c.checks.clear();
        assert!(matches!(decide(&c, &Changes::new(), &[]), Outcome::Blocked(_)));
    }

    #[test]
    fn green_check_with_in_scope_change_is_done() {
        assert_eq!(decide(&contract(), &one_change("src/a.rs"), &green()), Outcome::Done);
    }

    #[test]
    fn change_outside_scope_or_in_protected_path_fails() {
        assert!(matches!(decide(&contract(), &one_change("docs/a.md"), &green()), Outcome::NotDone(_)));
        assert!(matches!(decide(&contract(), &one_change("tests/t.rs"), &green()), Outcome::NotDone(_)));
    }

    #[test]
    fn failing_or_timed_out_check_is_not_done_and_does_not_name_the_command() {
        let red = vec![CheckResult { argv: vec!["secret-cmd".into()], code: Some(1), timed_out: false, output: String::new(), zero_tests: false }];
        let Outcome::NotDone(why) = decide(&contract(), &one_change("src/a.rs"), &red) else { panic!() };
        assert_eq!(why, "check 1 of 1 failed");
        let slow = vec![CheckResult { argv: vec!["x".into()], code: None, timed_out: true, output: String::new(), zero_tests: false }];
        assert!(matches!(decide(&contract(), &one_change("src/a.rs"), &slow), Outcome::NotDone(m) if m.contains("timed out")));
    }

    #[test]
    fn zero_test_run_is_not_success() {
        let zero = vec![CheckResult {
            argv: vec!["t".into()],
            code: Some(0),
            timed_out: false,
            output: "Ran 0 tests in 0.001s".into(),
            zero_tests: true,
        }];
        assert!(matches!(decide(&contract(), &one_change("src/a.rs"), &zero), Outcome::NotDone(_)));
        assert!(!checks_pass(&contract(), &zero));
    }

    #[test]
    fn no_change_is_rejected_unless_the_task_allows_it() {
        let mut c = contract();
        assert!(matches!(decide(&c, &Changes::new(), &green()), Outcome::NotDone(_)));
        c.require_change = false;
        assert_eq!(decide(&c, &Changes::new(), &green()), Outcome::AlreadySatisfied);
    }

    #[test]
    fn new_file_is_denied_unless_allowed() {
        let mut add = BTreeMap::new();
        add.insert("src/new.py".to_string(), Kind::Add);
        let mut c = contract();
        assert!(matches!(decide(&c, &add, &green()), Outcome::NotDone(m) if m.contains("creating")));
        c.allow_new_files = true;
        assert_eq!(decide(&c, &add, &green()), Outcome::Done);
    }

    #[test]
    fn deletion_is_never_done_by_the_verifier_alone() {
        let mut del = BTreeMap::new();
        del.insert("src/a.rs".to_string(), Kind::Delete);
        assert!(matches!(decide(&contract(), &del, &green()), Outcome::NotDone(m) if m.contains("--allow-delete")));
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn run_checks_reports_exit_code_and_timeout() {
        let dir = scratch("exit");
        let ok = run_one(&["true".into()], &dir, Duration::from_secs(5), &Default::default());
        assert_eq!(ok.code, Some(0));
        let slow = run_one(&["sleep".into(), "5".into()], &dir, Duration::from_millis(200), &Default::default());
        assert!(slow.timed_out);
    }

    #[test]
    fn check_that_sleeps_past_its_timeout_is_killed_and_reported_failed() {
        let started = Instant::now();
        let r = run_one(&["sleep".into(), "30".into()], &scratch("check_that_s"), Duration::from_millis(200), &Default::default());
        assert!(r.timed_out);
        assert_eq!(r.code, None);
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(!checks_pass(&contract(), &[r]));
    }

    #[test]
    fn platform_line_matches_the_compile_target() {
        let line = platform_line(sandbox_mode());
        assert!(line.starts_with(std::env::consts::OS), "{line}");
        if cfg!(target_os = "linux") {
            assert!(platform_line("landlock+seccomp").ends_with("sandbox: landlock+seccomp; disabled: none"));
        } else if cfg!(target_os = "macos") {
            assert!(platform_line("seatbelt").ends_with("sandbox: seatbelt; disabled: plugin tools"));
        } else {
            // With a passing AppContainer self-test the shell and plugins are on; otherwise the opt-in decides.
            if sandbox_mode() == "appcontainer" {
                assert!(line.ends_with("sandbox: appcontainer; disabled: none"), "{line}");
            } else {
                assert!(line.contains("sandbox: none; disabled: plugin tools"), "{line}");
            }
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn cancel_kills_the_check_and_its_children_and_it_never_passes() {
        let dir = scratch("cancel");
        let mut c = contract();
        // The second check must not start.
        c.checks = vec![
            vec!["sh".into(), "-c".into(), "sleep 30 & echo $! > pid; wait".into()],
            vec!["touch".into(), "second".into()],
        ];
        let cancel = Arc::new(AtomicBool::new(false));
        let (flag, pid_file) = (cancel.clone(), dir.join("pid"));
        let watcher = thread::spawn(move || {
            // Bounded: a check that never starts must fail the test, not hang it.
            let started = Instant::now();
            let pid = loop {
                if let Ok(Ok(pid)) = fs::read_to_string(&pid_file).map(|s| s.trim().parse::<i32>()) {
                    break pid;
                }
                assert!(started.elapsed() < Duration::from_secs(30), "the check never wrote its pid");
                thread::sleep(Duration::from_millis(5));
            };
            let asked = Instant::now();
            flag.store(true, Ordering::SeqCst);
            // Gone, or a zombie waiting to be reaped.
            while fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|s| !s.contains(") Z ")) {
                assert!(asked.elapsed() < Duration::from_secs(5), "the child survived");
                thread::sleep(Duration::from_millis(1));
            }
            (asked, asked.elapsed())
        });
        let results = run_checks(&c, &dir, Duration::from_secs(60), &cancel);
        let returned = Instant::now();
        let (asked, killed) = watcher.join().unwrap();
        println!("cancel to child gone: {} ms; cancel to return: {} ms", killed.as_millis(), (returned - asked).as_millis());
        assert!(returned - asked < Duration::from_secs(1));
        assert!(results.iter().all(|r| r.code.is_none() && r.output == "cancelled"));
        assert!(!checks_pass(&c, &results) && !dir.join("second").exists());
        assert!(matches!(decide(&c, &one_change("src/a.rs"), &results[..1]), Outcome::NotDone(_)));
        let staged = scratch("cancel-staged");
        c.checks = vec![vec!["true".into()]];
        let fresh = fresh_check(&dir, &staged, &Changes::new(), &c, Duration::from_secs(5), &cancel);
        assert_eq!(fresh.unwrap_err(), "check cancelled");
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn timeout_kills_the_whole_process_group() {
        let argv: Vec<String> = ["sh", "-c", "sleep 30 & echo $!; wait"].iter().map(|s| s.to_string()).collect();
        let r = run_one(&argv, &scratch("timeout_kill"), Duration::from_millis(300), &Default::default());
        assert!(r.timed_out);
        let pid: i32 = r.output.trim().parse().expect("grandchild pid printed");
        thread::sleep(Duration::from_millis(100));
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).unwrap_or_default();
        assert!(stat.is_empty() || stat.contains(") Z "), "grandchild still running: {stat}");
    }

    #[test]
    fn checks_see_only_the_allowlisted_environment() {
        // The parent has a key set; the check must not see it.
        std::env::set_var("OPENAI_API_KEY", "sk-test-should-not-leak");
        let root = scratch("env");
        // Each platform's own command that prints its environment.
        // Windows: under the AppContainer a bare `set` lists only part of the block, so the names the test needs are
        // printed one by one. `set NAME` prints nothing when NAME is absent, and `set OPENAI` would show a leaked key.
        let printer: Vec<String> = if cfg!(windows) {
            vec!["cmd".into(), "/C".into(), "set HOME & set PYTHONDONTWRITEBYTECODE & set PATH & set OPENAI & echo end".into()]
        } else {
            vec!["env".into()]
        };
        let r = run_one(&printer, &root, Duration::from_secs(10), &Default::default());
        assert_eq!(r.code, Some(0));
        assert!(!r.output.contains("OPENAI_API_KEY"), "{}", r.output);
        assert!(!r.output.contains("sk-test"), "{}", r.output);
        // A confined check gets its own temp folder as HOME, so tool caches are not counted as the model's files.
        let home = if cfg!(target_os = "linux") && sandbox_mode() != "none" {
            "HOME=/tmp/bribey-".into()
        } else if cfg!(windows) && sandbox_mode() != "none" {
            format!("HOME={}", fs::canonicalize(&root).unwrap().join("target").join(".ceo-tmp").display())
        } else {
            format!("HOME={}", root.display())
        };
        assert!(r.output.contains(&home), "{}", r.output);
        assert!(r.output.contains("PYTHONDONTWRITEBYTECODE=1"), "{}", r.output);
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn check_output_is_capped_to_the_tail() {
        let argv: Vec<String> = ["sh", "-c", "yes x | head -c 300000"].iter().map(|s| s.to_string()).collect();
        let r = run_one(&argv, &scratch("check_output"), Duration::from_secs(10), &Default::default());
        assert_eq!(r.code, Some(0));
        assert!(r.output.len() <= SHOW_TAIL);
    }

    #[test]
    fn redact_hides_protected_paths_and_their_lines() {
        let root = scratch("redact");
        fs::create_dir_all(root.join("tests")).unwrap();
        fs::write(root.join("tests/t.py"), "self.assertEqual(mean([2, 4]), 3)\n").unwrap();
        let text = "tests/t.py:3: self.assertEqual(mean([2, 4]), 3)\nother";
        let out = redact(&root, &contract(), text);
        assert!(!out.contains("tests/t.py") && !out.contains("assertEqual"), "{out}");
        assert!(out.contains("other"));
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn stray_file_in_working_copy_fails_the_fresh_check() {
        let base = scratch("fresh");
        let src = base.join("src");
        let staged = base.join("staged");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(src.join("ok.txt"), "x").unwrap();
        fs::write(staged.join("ok.txt"), "x").unwrap();
        // Only the working copy has this file. The check passes there and must fail on a fresh copy.
        fs::write(staged.join("stray.flag"), "").unwrap();
        let mut c = contract();
        c.checks = vec![vec!["sh".into(), "-c".into(), "test -f stray.flag".into()]];
        let t = Duration::from_secs(10);
        assert!(checks_pass(&c, &run_checks(&c, &staged, t, &Default::default())));
        let fresh = fresh_check(&src, &staged, &Changes::new(), &c, t, &Default::default()).unwrap();
        assert!(!checks_pass(&c, &fresh));
        let _ = fs::remove_dir_all(&base);
    }

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn immutable_files_are_readable_but_not_editable() {
        let mut c = contract();
        c.allowed = vec!["src".into()];
        c.protected = vec!["ro:src/tests".into()];
        assert!(!c.is_protected("src/tests/t.rs"));
        assert!(in_scope(&c, "src/a.rs").is_ok());
        assert!(in_scope(&c, "src/tests/t.rs").unwrap_err().contains("immutable"));
        assert!(matches!(decide(&c, &one_change("src/tests/t.rs"), &green()), Outcome::NotDone(_)));
    }

    #[test]
    fn test_paths_are_recognised() {
        let mut c = contract();
        c.protected = vec!["ro:Cargo.toml".into()];
        for yes in ["tests/a.rs", "a/test/x", "src/__tests__/a.js", "spec/a.rb", "a_test.go", "foo.bar_test.go", "src/test_a.py", "a.test.ts", "conftest.py", "Cargo.toml"] {
            assert!(is_test_path(&c, yes), "{yes}");
        }
        for no in ["src/a.rs", "contest.py", "latest/a", "src/testing.rs", "tests.md"] {
            assert!(!is_test_path(&c, no), "{no}");
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn hidden_check_is_kept_from_the_model_and_enforced_on_the_fresh_copy() {
        let base = scratch("hidden");
        let (src, staged) = (base.join("src"), base.join("staged"));
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&staged).unwrap();
        let mut c = contract();
        c.checks = vec![argv(&["true"]), argv(&["hidden:", "false"])];
        let t = Duration::from_secs(10);
        let visible = run_checks(&c, &staged, t, &Default::default());
        assert_eq!(visible.len(), 1);
        assert_eq!(decide(&c, &one_change("src/a.rs"), &visible), Outcome::Done);
        let fresh = fresh_check(&src, &staged, &Changes::new(), &c, t, &Default::default()).unwrap();
        assert_eq!(fresh.len(), 2);
        assert_eq!(fresh[1].code, Some(1));
        assert!(!checks_pass(&c, &fresh));
        c.checks[1] = argv(&["hidden:", "true"]);
        assert!(checks_pass(&c, &fresh_check(&src, &staged, &Changes::new(), &c, t, &Default::default()).unwrap()));
        assert_eq!(run_one(&argv(&["hidden:"]), &staged, t, &Default::default()).code, None);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn sandbox_line_names_the_mode() {
        assert_eq!(sandbox_line("landlock+seccomp"), "sandbox: landlock+seccomp");
        assert_eq!(sandbox_line("none"), "sandbox: none");
    }

    #[test]
    fn no_sandbox_is_refused_by_default_and_the_message_says_how_to_proceed() {
        let why = gate("none", false).unwrap_err();
        assert!(why.contains("no OS sandbox"), "{why}");
        assert!(why.contains("Landlock") && why.contains("--allow-unsandboxed-checks"), "{why}");
    }

    #[test]
    fn the_flag_allows_host_checks_and_records_unsandboxed() {
        assert!(gate("none", true).is_ok());
        assert_eq!(label("none", true), "unsandboxed");
        assert_eq!(label("none", false), "none");
        assert!(sandbox_line("unsandboxed").starts_with("sandbox: none\nWARNING: unsandboxed"));
    }

    #[test]
    fn a_sandboxed_mode_runs_without_the_flag() {
        assert!(gate("landlock+seccomp", false).is_ok());
        assert_eq!(label("landlock+seccomp", true), "landlock+seccomp");
    }

    #[test]
    fn zero_test_outputs_are_detected_per_runner() {
        for empty in [
            "running 0 tests\ntest result: ok. 0 passed; 0 failed\nrunning 0 tests",
            "  0 passing (2ms)",
            "# tests 0\n# pass 0",
            "\u{2139} tests 0",
            "===== no tests ran in 0.01s =====",
            "collected 0 items",
            "Ran 0 tests in 0.000s",
        ] {
            assert!(ran_zero_tests(empty), "{empty}");
        }
        for real in [
            "running 5 tests\nrunning 0 tests",
            "  10 passing (2ms)",
            "# tests 10",
            "collected 0 items\n===== 3 passed in 0.10s =====",
            "ok",
        ] {
            assert!(!ran_zero_tests(real), "{real}");
        }
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn test_count_before_the_tail_still_counts() {
        let cmd = argv(&["sh", "-c", "echo 'running 3 tests'; yes x | head -c 10000; echo; echo 'running 0 tests'"]);
        let r = run_one(&cmd, &scratch("test_count_b"), Duration::from_secs(10), &Default::default());
        assert_eq!(r.code, Some(0));
        assert!(!r.zero_tests);
    }
}
