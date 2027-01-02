//! `/project`, `/check` and `/task` in the terminal: one run on a worker thread through the `bribey run` path,
//! progress lines, then a diff review. Verified code-only changes can apply automatically in dont-ask mode.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, TryRecvError};
use std::sync::Arc;
use std::time::Duration;

use bribey_harness::changes::{self, Kind, Verified};
use bribey_harness::workspace::{self, Snapshot};
use bribey_harness::{DenyAll, TaskReport};
use bribey_providers::Profile;
use serde_json::Value;

use super::{App, Entry, Who};
use crate::run_cmd::{self, RunArgs};

const FILE_LINES: usize = 30;
const DIFF_LINES: usize = 80;
/// Short enough not to wrap on an 80-column terminal, which would push the prompt off screen.
const DIFF_WIDTH: usize = 78;

pub(super) struct Coding {
    pub(super) project: PathBuf,
    /// Set by `/check`; otherwise the checks are read from the project's files.
    check: Option<Vec<String>>,
    ledger: PathBuf,
    task: Option<Task>,
    review: Option<Review>,
}

struct Task {
    automatic: bool,
    rx: Receiver<Msg>,
    cancel: Arc<AtomicBool>,
    run_id: String,
    /// How far the ledger has been read for stage lines.
    read: u64,
    project: PathBuf,
    /// Where the answer to an open `ask_user` question goes.
    ask: Option<mpsc::Sender<String>>,
}

enum Msg {
    Line(String),
    Question(String, mpsc::Sender<String>),
    Done(Box<Result<Finished, String>>),
}

struct Finished {
    before: Snapshot,
    report: TaskReport,
    warning: Option<String>,
}

struct Review {
    project: PathBuf,
    before: Snapshot,
    changes: changes::Changes,
    tests: changes::Changes,
    tests_required: bool,
    tests_approved: bool,
    verified: Verified,
    candidate: PathBuf,
    saved: String,
}

impl Default for Coding {
    fn default() -> Self {
        let launch = std::env::current_dir().unwrap_or_else(|_| ".".into());
        Coding { ledger: launch.join("runs/ledger.jsonl"), project: launch, check: None, task: None, review: None }
    }
}

impl Coding {
    pub(super) fn running(&self) -> bool {
        self.task.is_some()
    }

    pub(super) fn asking(&self) -> bool {
        self.task.as_ref().is_some_and(|t| t.ask.is_some())
    }

    pub(super) fn reviewing(&self) -> bool {
        self.review.is_some()
    }

    pub(super) fn project_label(&self) -> String {
        match home().and_then(|h| self.project.strip_prefix(h).ok()) {
            Some(rest) => Path::new("~").join(rest).display().to_string(),
            None => self.project.display().to_string(),
        }
    }
}

fn home() -> Option<PathBuf> {
    bribey_providers::keys::user_home()
}

/// Model output and file text must not carry terminal escape codes onto the screen.
fn clean(text: &str, width: usize) -> String {
    let mut out: String = text.replace('\t', "    ").chars().map(|c| if c.is_control() { '?' } else { c }).collect();
    if out.chars().count() > width {
        out = out.chars().take(width - 1).chain(['…']).collect();
    }
    out
}

/// True when the line was a coding command, or one that has to wait for the task or the review.
pub(super) fn command(app: &mut App, cmd: &str, arg: &str) -> bool {
    let ours = matches!(cmd, "/project" | "/check" | "/task");
    if (ours || matches!(cmd, "/clear" | "/resume" | "/models" | "/connect")) && (app.code.running() || app.code.reviewing()) {
        let why = if app.code.running() { "the task finishes (Esc cancels it)" } else { "you answer apply? y/n" };
        app.note(&format!("{cmd} waits until {why}"));
        return true;
    }
    match cmd {
        "/project" => set_project(app, arg),
        "/check" => {
            if !arg.is_empty() {
                app.code.check = Some(arg.split_whitespace().map(String::from).collect());
            }
            match checks(&app.code) {
                Ok((list, _)) => {
                    for argv in list {
                        app.note(&format!("check: {}", argv.join(" ")));
                    }
                }
                Err(e) => app.note(&e),
            }
        }
        "/task" => start(app, arg),
        _ => {}
    }
    ours
}

fn set_project(app: &mut App, arg: &str) {
    if arg.is_empty() {
        app.note(&format!("project: {}", app.code.project.display()));
        return;
    }
    let path = match (arg.strip_prefix('~'), home()) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => h.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(arg),
    };
    match std::fs::canonicalize(&path) {
        Ok(p) if p.is_dir() => {
            // A `/check` belongs to the project it was typed for.
            app.code.check = None;
            app.open_file = None;
            app.code.project = p;
            app.note(&format!("project: {}", app.code.project.display()));
        }
        _ => app.note(&format!("not an existing folder: {arg}; project unchanged")),
    }
}

/// Checks run with HOME set to the staged copy, so rustup needs to be told where its toolchains are.
pub(crate) fn rustup_env() -> Vec<String> {
    // Windows has no `env` program. check_env passes RUSTUP_HOME and CARGO_HOME to checks there instead.
    if cfg!(windows) {
        return Vec::new();
    }
    let mut out = vec!["env".to_string()];
    for (key, dir) in [("RUSTUP_HOME", ".rustup"), ("CARGO_HOME", ".cargo")] {
        if let Some(p) = std::env::var_os(key).map(PathBuf::from).or_else(|| home().map(|h| h.join(dir))) {
            out.push(format!("{key}={}", p.display()));
        }
    }
    out
}

/// What the chat's `run_check` runs: the `/check` command, else what `/task` would find, else why there is none.
pub(super) fn chat_checks(code: &Coding) -> Result<Vec<Vec<String>>, String> {
    checks(code).map(|(list, _)| list)
}

/// The same for a folder where no `/check` can be typed.
pub(crate) fn detected_checks(project: &Path) -> Result<Vec<Vec<String>>, String> {
    chat_checks(&Coding { project: project.to_path_buf(), ..Default::default() }).map_err(|e| e.replace("; set one with /check ARGV", ""))
}

/// The checks, and the files that define them (made read-only so the model cannot rewrite its own test).
fn checks(code: &Coding) -> Result<(Vec<Vec<String>>, Vec<String>), String> {
    if let Some(argv) = &code.check {
        let argv = if argv[0] == "cargo" { rustup_env().into_iter().chain(argv.iter().cloned()).collect() } else { argv.clone() };
        return Ok((vec![argv], vec![]));
    }
    let read = |name: &str| std::fs::read_to_string(code.project.join(name)).ok();
    let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let (mut list, mut defining) = (Vec::new(), Vec::new());
    if read("Cargo.toml").is_some() {
        let mut cargo = rustup_env();
        cargo.extend(argv(&["cargo", "test"]));
        list.push(cargo);
        defining.push("Cargo.toml".into());
    }
    if let Some(text) = read("package.json") {
        let json: Value = serde_json::from_str(&text).map_err(|e| format!("package.json: {e}"))?;
        if json["scripts"]["test"].as_str().is_some_and(|s| !s.contains("no test specified")) {
            list.push(argv(&["npm", "test"]));
            defining.push("package.json".into());
        }
    }
    if let Some(text) = read("pyproject.toml") {
        let runner = if text.contains("pytest") { "pytest" } else { "unittest" };
        list.push(argv(&["python3", "-m", runner]));
        defining.push("pyproject.toml".into());
    }
    if list.is_empty() {
        return Err("no test command found (Cargo.toml, package.json scripts.test, pyproject.toml); set one with /check ARGV".into());
    }
    Ok((list, defining))
}

/// Every top-level entry: the harness has no "whole project" scope.
pub(crate) fn editable(project: &Path) -> Result<Vec<String>, String> {
    let entries = std::fs::read_dir(project).map_err(|e| format!("{}: {e}", project.display()))?;
    let mut out: Vec<String> = entries
        .filter_map(|e| e.ok())
        .filter_map(|e| workspace::safe_rel(&e.file_name().to_string_lossy()).ok())
        .collect();
    // `cargo test` writes a missing lock file, which would otherwise fail the run as out of scope.
    if project.join("Cargo.toml").is_file() && !out.iter().any(|n| n == "Cargo.lock") {
        out.push("Cargo.lock".into());
    }
    Ok(out)
}

fn start(app: &mut App, goal: &str) {
    if goal.is_empty() {
        app.note("usage: /task TEXT");
        return;
    }
    if app.turn.is_some() {
        app.note("/task waits until the current answer finishes (Esc interrupts it)");
        return;
    }
    let project = app.code.project.clone();
    // The whole project is copied for the run.
    if project.parent().is_none() || home().is_some_and(|h| h == project) {
        app.note("the project is your home or root folder; choose one with /project PATH");
        return;
    }
    let (checks, defining) = match checks(&app.code) {
        Ok(c) => c,
        Err(e) => return app.note(&e),
    };
    let allowed = match editable(&project) {
        Ok(a) => a,
        Err(e) => return app.note(&e),
    };
    app.entries.push(Entry { who: Who::You, text: format!("/task {goal}") });
    app.scroll_up = 0;
    for argv in &checks {
        app.note(&format!("check: {}", argv.join(" ")));
    }
    app.note(&format!("staging {}", project.display()));
    let args = RunArgs {
        provider: app.profile.name.clone(),
        workspace: project.clone(),
        goal: goal.to_string(),
        checks,
        allowed,
        protected: defining.iter().map(|f| format!("ro:{f}")).collect(),
        // Applying is the user's decision, after the review.
        apply: false,
        // New files are shown in the review like any other change.
        allow_new_files: true,
        allow_delete: false,
        require_sandbox: false,
        max_steps: 12,
        skills_dir: PathBuf::from("skills"),
        keep_recent: None,
        token_budget: None,
        time_limit: None,
        old_bytes: None,
        patch: None,
        subagents: 0,
        trace: false,
        answer: false,
        interactive: false,
    };
    let profile: Profile = app.profile.clone();
    let ledger = app.code.ledger.clone();
    let read = std::fs::metadata(&ledger).map_or(0, |m| m.len());
    let run_id = run_cmd::new_run_id();
    let cancel = Arc::new(AtomicBool::new(false));
    let (tx, rx) = mpsc::channel();
    let (flag, id, source) = (cancel.clone(), run_id.clone(), project.clone());
    std::thread::spawn(move || {
        let lines = tx.clone();
        let questions = tx.clone();
        let ask: bribey_harness::tools::Ask = Box::new(move |question| {
            let (reply, answer) = mpsc::channel();
            questions.send(Msg::Question(question.to_string(), reply)).ok()?;
            answer.recv().ok()
        });
        // Taken before staging: any later edit to the originals shows up as a conflict at apply time.
        let result = workspace::snapshot(&source).map_err(|e| format!("reading the project: {e}")).and_then(|before| {
            let mut progress = |line: String| {
                let _ = lines.send(Msg::Line(line));
            };
            run_cmd::execute(args, profile, flag, &mut DenyAll, ledger, id, &mut progress, Some(ask), None)
                .map(|(report, warning)| Finished { before, report, warning })
        });
        let _ = tx.send(Msg::Done(Box::new(result)));
    });
    app.code.task = Some(Task { automatic: app.mode == bribey_harness::permission::Mode::DontAsk, rx, cancel, run_id, read, project, ask: None });
}

/// Stage results the model wrapper cannot see, from this run's new ledger lines.
fn stages(ledger: &Path, task: &mut Task) -> Vec<String> {
    let mut text = String::new();
    if let Ok(mut f) = std::fs::File::open(ledger)
        && f.seek(SeekFrom::Start(task.read)).is_ok()
    {
        let _ = f.read_to_string(&mut text);
    }
    // Only whole lines; a half-written one is read next time.
    let whole = text.rfind('\n').map_or(0, |i| i + 1);
    task.read += whole as u64;
    text[..whole]
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .filter(|v| v["run"] == task.run_id.as_str())
        .filter_map(|v| match v["event"].as_str()? {
            "kernel" if v["outcome"] == "DONE" => Some("checks passed; re-checking on a fresh copy".to_string()),
            "kernel" => Some(format!("model loop ended: {}", v["outcome"].as_str().unwrap_or("?"))),
            "fresh_check" => Some(format!("fresh-copy check: {}", v["result"].as_str().unwrap_or("?"))),
            _ => None,
        })
        .collect()
}

pub(super) fn poll(app: &mut App) {
    let Some(task) = &mut app.code.task else { return };
    // Ledger first, channel second: every tool line sent before a stage was logged is then shown before it.
    let stage_lines = stages(&app.code.ledger, task);
    let mut lines = Vec::new();
    let mut question = None;
    let done = loop {
        match task.rx.try_recv() {
            Ok(Msg::Line(l)) => lines.push(l),
            Ok(Msg::Question(q, reply)) => question = Some((q, reply)),
            Ok(Msg::Done(result)) => break Some(*result),
            Err(TryRecvError::Empty) => break None,
            Err(TryRecvError::Disconnected) => break Some(Err("the task ended without a report".into())),
        }
    };
    lines.extend(stage_lines);
    // The last stages may have been logged after the read above.
    if done.is_some() {
        lines.extend(stages(&app.code.ledger, task));
    }
    for line in lines {
        app.note(&format!("  {}", clean(&line, 100)));
    }
    // After a cancel the sender is dropped instead, which frees the worker.
    if let Some((q, reply)) = question
        && let Some(task) = app.code.task.as_mut().filter(|t| !t.cancel.load(Ordering::SeqCst))
    {
        task.ask = Some(reply);
        for line in q.lines() {
            app.note(&clean(line, 300));
        }
        app.note("type your answer and Enter; Esc cancels the task");
    }
    let Some(result) = done else { return };
    let Some(task) = app.code.task.take() else { return };
    match result {
        Ok(finished) => report(app, task, finished),
        Err(e) => {
            app.note(&format!("task failed: {e}"));
            if e.contains("no OS sandbox") {
                app.note("the terminal has no unsandboxed option; use `bribey run --allow-unsandboxed-checks`, or enable bubblewrap");
            }
        }
    }
}

fn report(app: &mut App, task: Task, finished: Finished) {
    let Finished { before, report, warning } = finished;
    if let Some(w) = warning {
        app.note(&format!("warning: {w}"));
    }
    // A cancel that arrived after the last point the harness reads it still counts: nothing is offered.
    let cancelled = task.cancel.load(Ordering::SeqCst);
    let reason = match &report.outcome {
        bribey_core::Outcome::NotDone(r) | bribey_core::Outcome::Blocked(r) | bribey_core::Outcome::Conflict(r) | bribey_core::Outcome::Error(r) => format!(": {r}"),
        _ => String::new(),
    };
    let label = if cancelled { "CANCELLED" } else { report.outcome.label() };
    app.note(&clean(&format!("task {label}{reason}"), 300));
    for c in report.checks.iter().filter(|c| c.code != Some(0) || c.timed_out) {
        let tail: Vec<&str> = c.output.lines().rev().take(5).collect();
        for line in tail.iter().rev() {
            app.note(&format!("  {}", clean(line, 100)));
        }
    }
    let saved = match (&report.patch_path, &report.candidate_path) {
        (Some(p), Some(c)) => format!("patch: {}\ncandidate files: {}", p.display(), c.display()),
        (None, Some(c)) => format!("candidate files: {}", c.display()),
        _ => String::new(),
    };
    for line in report.kernel.message.iter().flat_map(|m| m.lines()) {
        app.note(&clean(line, 300));
    }
    if report.manifest.is_empty() {
        app.note("no files changed");
        return;
    }
    for (path, kind) in &report.manifest {
        app.note(&clean(&format!("  {kind:?} {path}"), 100));
    }
    let offer = (report.outcome.is_success() || report.tests_required) && !cancelled;
    match (report.candidate_path, report.verified) {
        (Some(candidate), Some(verified)) if offer => {
            let tests = report.test_changes;
            let mut code = report.manifest.clone();
            code.retain(|path, _| !tests.contains_key(path));
            show_diff(app, &task.project, &candidate, &code);
            if !tests.is_empty() {
                app.note("TEST CHANGES (not applied unless you type the line `apply tests: yes`):");
                for path in tests.keys() {
                    app.note(&clean(&format!("  {path}"), 100));
                }
                show_diff(app, &task.project, &candidate, &tests);
                if report.tests_required {
                    app.note("the ORIGINAL tests fail on this change; it passes only with its own test edits");
                }
            }
            app.note(&saved);
            let automatic = task.automatic && app.mode == bribey_harness::permission::Mode::DontAsk
                && report.fresh_pass == Some(true) && report.outcome.is_success()
                && tests.is_empty() && !code.values().any(|k| *k == Kind::Delete);
            if !automatic { app.note("apply? y/n"); }
            // Anything typed while the task ran must not answer the prompt.
            app.input.clear();
            app.scroll_up = 0;
            app.code.review = Some(Review {
                project: task.project,
                before,
                changes: report.manifest,
                tests,
                tests_required: report.tests_required,
                tests_approved: false,
                verified,
                candidate,
                saved,
            });
            if automatic { answer(app, "y"); }
        }
        _ => app.note(&format!("not applied\n{saved}")),
    }
}

/// Each class of change gets its own diff, so a long one cannot push the other out of the cut.
fn show_diff(app: &mut App, project: &Path, candidate: &Path, set: &changes::Changes) {
    if set.is_empty() {
        return;
    }
    match changes::patch(project, candidate, set) {
        Ok(patch) => app.entries.push(Entry { who: Who::Model, text: short_diff(&patch) }),
        Err(e) => app.note(&format!("cannot show the diff: {e}")),
    }
}

fn short_diff(patch: &str) -> String {
    let (mut out, mut in_file, mut hidden) = (Vec::new(), 0, 0);
    for line in patch.lines() {
        if line.starts_with("--- ") {
            in_file = 0;
        }
        in_file += 1;
        if in_file > FILE_LINES || out.len() >= DIFF_LINES {
            hidden += 1;
        } else {
            out.push(clean(line, DIFF_WIDTH));
        }
    }
    if hidden > 0 {
        out.push(format!("[diff cut: {hidden} more lines, see the patch file]"));
    }
    out.join("\n")
}

/// The answer to `apply? y/n`, or the separate `apply tests: yes` line before it.
pub(super) fn answer(app: &mut App, raw: &str) {
    if raw == "apply tests: yes"
        && let Some(review) = app.code.review.as_mut().filter(|r| !r.tests.is_empty())
    {
        review.tests_approved = true;
        app.note("test changes approved\napply? y/n");
        return;
    }
    if raw != "y" && raw != "n" {
        app.note("apply? y/n");
        return;
    }
    let Some(review) = app.code.review.take() else { return };
    if raw == "n" {
        app.note(&format!("not applied\n{}", review.saved));
        return;
    }
    let mut set = review.changes.clone();
    if !review.tests_approved {
        set.retain(|path, _| !review.tests.contains_key(path));
        if review.tests_required || set.is_empty() {
            app.note("nothing applied: this needs the line `apply tests: yes` first (or n)");
            app.code.review = Some(review);
            return;
        }
    }
    match apply(&review, &set) {
        Ok(files) => {
            app.note(&format!("applied {} file(s) to {}", files.len(), review.project.display()));
            if !review.tests_approved && !review.tests.is_empty() {
                let held: Vec<&str> = review.tests.keys().map(String::as_str).collect();
                app.note(&clean(&format!("test changes NOT applied: {}", held.join(", ")), 300));
            }
            // The candidate sits in the run's folder, whose name is the run id.
            if let Some(id) = review.candidate.parent().and_then(Path::file_name) {
                app.note(&format!("to restore them: /undo {}", id.to_string_lossy()));
            }
        }
        Err(e) => app.note(&format!("not applied: {e}\n{}", review.saved)),
    }
}

/// The harness's own conflict check and all-or-nothing apply, on the saved candidate.
fn apply(r: &Review, set: &changes::Changes) -> Result<Vec<String>, String> {
    if set.values().any(|k| *k == Kind::Delete) {
        return Err("the terminal does not apply deletions".into());
    }
    let now = workspace::snapshot(&r.project).map_err(|e| format!("reading originals: {e}"))?;
    let moved = changes::conflicts(&now, &r.before, set);
    if !moved.is_empty() {
        return Err(format!("originals changed since the run: {}", moved.join(", ")));
    }
    let drift = r.verified.candidate_drift(&r.candidate)?;
    if !drift.is_empty() {
        return Err(changes::changed_since_verified(&drift));
    }
    changes::apply_verified(&r.project, &r.candidate, set, &r.verified)
}

/// The typed answer to `ask_user`; an empty Enter keeps the question open.
pub(super) fn reply(app: &mut App, raw: &str) {
    if raw.trim().is_empty() {
        return;
    }
    if let Some(reply) = app.code.task.as_mut().and_then(|t| t.ask.take()) {
        let _ = reply.send(raw.to_string());
        app.note(&format!("answered: {}", raw.trim()));
    }
}

pub(super) fn cancel(app: &mut App) {
    if let Some(task) = &mut app.code.task
        && !task.cancel.swap(true, Ordering::SeqCst)
    {
        task.ask = None;
        app.note("cancelling (a running check is stopped)");
    }
}

/// On quit: cancel, and give the worker a moment to kill its CLI child.
pub(super) fn stop(app: &mut App) {
    if let Some(mut task) = app.code.task.take() {
        task.ask = None;
        task.cancel.store(true, Ordering::SeqCst);
        while let Ok(Msg::Line(_)) = task.rx.recv_timeout(Duration::from_secs(3)) {}
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::time::Instant;

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::backend::CrosstermBackend;
    use ratatui::layout::Rect;
    use ratatui::{Terminal, TerminalOptions, Viewport};

    use super::super::{handle_key, Term};
    use super::*;

    struct Fixture {
        dir: PathBuf,
        app: App,
        term: Term,
    }

    /// A project holding `a.txt`, and a fake `claude` CLI as the model. `act` is its shell body for a model call.
    fn fixture(name: &str, act: &str) -> Fixture {
        bribey_harness::verify::allow_unsandboxed();
        let dir = std::env::temp_dir().join(format!("bribey-coding-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("project")).unwrap();
        std::fs::write(dir.join("project/a.txt"), "old\n").unwrap();
        let cli = dir.join("claude.sh");
        let script = format!("#!/bin/sh\nif [ \"$1\" = auth ]; then echo '{{\"loggedIn\": true}}'; exit 0; fi\ncat >/dev/null\nD={}\n{act}\n", dir.display());
        std::fs::write(&cli, script).unwrap();
        std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut profile = bribey_providers::default_profiles().into_iter().find(|p| p.wire == bribey_providers::Wire::ClaudeCli).unwrap();
        profile.bin = cli.display().to_string();
        let mut app = App::new(profile, "fake".into());
        app.code.ledger = dir.join("runs/ledger.jsonl");
        let options = TerminalOptions { viewport: Viewport::Fixed(Rect::new(0, 0, 80, 24)) };
        let term = Terminal::with_options(CrosstermBackend::new(std::io::stdout()), options).unwrap();
        Fixture { dir, app, term }
    }

    /// First call edits a.txt, second says finish.
    const EDIT: &str = r#"if [ -e $D/called ]; then rm $D/called; A='{\"tool\":\"finish\",\"args\":{}}'
else touch $D/called; A='{\"tool\":\"edit\",\"args\":{\"path\":\"a.txt\",\"old\":\"old\",\"new\":\"new\"}}'; fi
printf '{"result":"%s"}\n' "$A""#;

    impl Fixture {
        fn key(&mut self, code: KeyCode) {
            handle_key(&mut self.term, &mut self.app, KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
        }
        fn enter(&mut self, line: &str) {
            self.app.input = line.into();
            self.key(KeyCode::Enter);
        }
        fn wait(&mut self) {
            let start = Instant::now();
            while self.app.code.running() {
                assert!(start.elapsed() < Duration::from_secs(20), "task hung:\n{}", self.text());
                poll(&mut self.app);
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        fn run_edit(&mut self) {
            let project = self.dir.join("project");
            self.enter(&format!("/project {}", project.display()));
            self.enter("/check grep -q new a.txt");
            self.enter("/task change old to new");
            self.wait();
        }
        fn text(&self) -> String {
            self.app.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>().join("\n")
        }
        fn file(&self) -> String {
            std::fs::read_to_string(self.dir.join("project/a.txt")).unwrap()
        }
    }

    #[test]
    fn dont_ask_applies_verified_code_without_prompt() {
        let mut f = fixture("auto-apply", EDIT);
        f.app.mode = bribey_harness::permission::Mode::DontAsk;
        f.run_edit();
        assert_eq!(f.file(), "new\n", "{}", f.text());
        assert!(!f.app.code.reviewing() && !f.text().contains("apply? y/n"));
    }

    #[test]
    fn a_task_shows_progress_and_only_an_exact_y_applies() {
        let mut f = fixture("apply", EDIT);
        f.run_edit();
        let text = f.text();
        let order = ["project staged", "tool edit a.txt", "running checks", "fresh-copy check: PASS", "task DONE", "Modify a.txt", "-old\n+new", "apply? y/n"];
        let at: Vec<usize> = order.iter().map(|s| text.find(s).unwrap_or_else(|| panic!("no {s:?} in\n{text}"))).collect();
        assert!(at.is_sorted(), "{text}");
        assert_eq!(f.file(), "old\n");
        for wrong in ["", "Y", "yes", " y", "y ", "yn", "apply"] {
            f.enter(wrong);
            assert!(f.app.code.reviewing() && f.file() == "old\n", "{wrong:?} was taken as an answer");
        }
        for blocked in ["/task again", "/clear", "/project /tmp"] {
            f.enter(blocked);
            assert!(f.app.code.reviewing() && !f.app.code.running(), "{blocked}");
        }
        f.enter("y");
        assert_eq!(f.file(), "new\n", "{}", f.text());
        assert!(!f.app.code.reviewing() && f.text().contains("applied 1 file(s)") && f.text().contains("to restore them: /undo "));
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    #[test]
    fn n_keeps_the_candidate_and_a_changed_original_is_not_overwritten() {
        let mut f = fixture("keep", EDIT);
        f.run_edit();
        f.enter("n");
        assert_eq!(f.file(), "old\n");
        let candidate = f.text().rsplit_once("candidate files: ").unwrap().1.lines().next().unwrap().to_string();
        assert_eq!(std::fs::read_to_string(Path::new(&candidate).join("a.txt")).unwrap(), "new\n");

        f.run_edit();
        std::fs::write(f.dir.join("project/a.txt"), "mine\n").unwrap();
        f.enter("y");
        assert_eq!(f.file(), "mine\n");
        assert!(f.text().contains("originals changed since the run: a.txt"), "{}", f.text());
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    /// Edits `a.txt`, then `tests/want`, then finishes.
    const EDIT_BOTH: &str = r#"N=$(cat $D/n 2>/dev/null || echo 0); echo $(((N+1)%3)) > $D/n
case $N in
0) A='{\"tool\":\"edit\",\"args\":{\"path\":\"a.txt\",\"old\":\"old\",\"new\":\"new\"}}';;
1) A='{\"tool\":\"edit\",\"args\":{\"path\":\"tests/want\",\"old\":\"old\",\"new\":\"new\"}}';;
*) A='{\"tool\":\"finish\",\"args\":{}}';;
esac
printf '{"result":"%s"}\n' "$A""#;

    fn both(name: &str, check: &str) -> Fixture {
        let mut f = fixture(name, EDIT_BOTH);
        let project = f.dir.join("project");
        std::fs::create_dir_all(project.join("tests")).unwrap();
        std::fs::write(project.join("tests/want"), "old\n").unwrap();
        f.enter(&format!("/project {}", project.display()));
        f.enter(check);
        f.enter("/task change old to new");
        f.wait();
        f
    }

    fn want(f: &Fixture) -> String {
        std::fs::read_to_string(f.dir.join("project/tests/want")).unwrap()
    }

    #[test]
    fn a_plain_y_leaves_test_changes_out() {
        let mut f = both("tests-held", "/check grep -q new a.txt");
        assert!(f.text().contains("TEST CHANGES"), "{}", f.text());
        f.enter("y");
        assert_eq!((f.file(), want(&f)), ("new\n".into(), "old\n".into()), "{}", f.text());
        assert!(f.text().contains("test changes NOT applied: tests/want"));
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    /// The check reads its expectation from `tests/want`: on the original one the new code fails.
    #[test]
    fn a_change_that_needs_its_test_edit_waits_for_the_separate_approval() {
        let mut f = both("tests-needed", "/check grep -q -f tests/want a.txt");
        assert!(f.text().contains("the ORIGINAL tests fail") && f.app.code.reviewing(), "{}", f.text());
        f.enter("y");
        assert_eq!((f.file(), want(&f)), ("old\n".into(), "old\n".into()));
        assert!(f.app.code.reviewing(), "{}", f.text());
        f.enter("apply tests: yes");
        assert_eq!(f.file(), "old\n");
        f.enter("y");
        assert_eq!((f.file(), want(&f)), ("new\n".into(), "new\n".into()), "{}", f.text());
        let id = f.text().rsplit_once("/undo ").unwrap().1.lines().next().unwrap().to_string();
        assert_eq!(changes::undo(&f.dir.join("runs"), &id).unwrap().len(), 2);
        assert_eq!((f.file(), want(&f)), ("old\n".into(), "old\n".into()));
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    #[test]
    fn a_candidate_altered_after_verification_is_not_applied() {
        let mut f = fixture("altered", EDIT);
        f.run_edit();
        let review = f.app.code.review.as_ref().unwrap();
        let candidate = review.candidate.clone();
        assert!(candidate.parent().unwrap().join("verified.json").is_file());
        std::fs::write(candidate.join("a.txt"), "evil\n").unwrap();
        std::fs::write(candidate.join("more.txt"), "evil\n").unwrap();
        f.enter("y");
        assert_eq!(f.file(), "old\n");
        assert!(f.text().contains("since it was verified: a.txt, more.txt; rerun the task"), "{}", f.text());
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    fn screen(app: &App, width: u16) -> Vec<String> {
        let mut term = Terminal::new(ratatui::backend::TestBackend::new(width, 24)).unwrap();
        term.draw(|f| super::super::draw(f, app)).unwrap();
        let cells: Vec<&str> = term.backend().buffer().content.iter().map(|c| c.symbol()).collect();
        cells.chunks(width as usize).map(|row| row.concat()).collect()
    }

    #[test]
    fn the_prompt_and_saved_paths_are_readable_on_screen() {
        let mut f = fixture("screen", EDIT);
        f.app.shown = "a-very-long-model-file-name-Q4_K_M-00001-of-00002.gguf".into();
        f.run_edit();
        assert!(screen(&f.app, 80)[23].starts_with(" apply? y/n "), "{:?}", screen(&f.app, 80));
        f.enter("n");
        let rows = screen(&f.app, 300);
        let row = |s: &str| rows.iter().position(|r| r.starts_with(s)).unwrap_or_else(|| panic!("no {s:?} in {rows:#?}"));
        assert!(row("patch: ") < row("candidate files: "));
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    #[test]
    fn a_chat_message_can_run_the_command_set_with_check() {
        let act = r#"if [ -e $D/called ]; then A=done; else touch $D/called; A='{\"tool\":\"run_check\",\"args\":{}}'; fi
printf '{"result":"%s"}\n' "$A""#;
        let mut f = fixture("chat-check", act);
        let project = f.dir.join("project");
        f.enter(&format!("/project {}", project.display()));
        let word = format!("wired{}", std::process::id());
        f.enter(&format!("/check grep -c {word} a.txt"));
        f.enter("is it green?");
        let start = Instant::now();
        while f.app.turn.is_some() {
            assert!(start.elapsed() < Duration::from_secs(20), "{}", f.text());
            super::super::poll_turn(&mut f.app);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(f.text().contains("tool: run_check") && !f.text().contains("tool: run_check  ->"), "{}", f.text());
        let log = std::fs::read_to_string(bribey_harness::permission::home().unwrap().join("audit.log")).unwrap();
        assert!(log.contains(&format!("grep -c {word} a.txt")), "{log}");
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    /// Asks the user, then records what came back.
    const ASKS: &str = r#"input=$(cat); if [ -e $D/called ]; then echo "$input" >$D/second; A='{\"tool\":\"finish\",\"args\":{}}'
else touch $D/called; A='{\"tool\":\"ask_user\",\"args\":{\"question\":\"which color?\"}}'; fi
printf '{"result":"%s"}\n' "$A""#;

    #[test]
    fn a_task_question_is_shown_and_the_typed_answer_reaches_the_model() {
        // The fixture drains stdin itself; `ASKS` needs it.
        let mut f = fixture("ask", "exit 1");
        let cli = f.dir.join("claude.sh");
        let script = std::fs::read_to_string(&cli).unwrap().replace("cat >/dev/null\n", "").replace("exit 1", ASKS);
        std::fs::write(&cli, script).unwrap();
        let project = f.dir.join("project");
        f.enter(&format!("/project {}", project.display()));
        f.enter("/check true");
        f.enter("/task paint it");
        let start = Instant::now();
        while !f.app.code.asking() {
            assert!(start.elapsed() < Duration::from_secs(10) && f.app.code.running(), "{}", f.text());
            poll(&mut f.app);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(f.text().contains("which color?"), "{}", f.text());
        f.enter("teal-answer");
        while !f.dir.join("second").exists() {
            assert!(start.elapsed() < Duration::from_secs(20), "{}", f.text());
            poll(&mut f.app);
            std::thread::sleep(Duration::from_millis(10));
        }
        assert!(std::fs::read_to_string(f.dir.join("second")).unwrap().contains("teal-answer"));
        f.key(KeyCode::Esc);
        f.wait();
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    #[test]
    fn esc_cancels_a_running_task() {
        let mut f = fixture("cancel", "touch $D/called; sleep 30");
        let project = f.dir.join("project");
        f.enter(&format!("/project {}", project.display()));
        f.enter("/check true");
        f.enter("/task hang");
        let start = Instant::now();
        while !f.dir.join("called").exists() {
            assert!(start.elapsed() < Duration::from_secs(10), "{}", f.text());
            std::thread::sleep(Duration::from_millis(10));
        }
        f.enter("hello");
        assert!(f.app.turn.is_none(), "chat must not start during a task");
        f.key(KeyCode::Esc);
        f.wait();
        assert!(f.text().contains("task CANCELLED") && !f.app.code.reviewing(), "{}", f.text());
        assert_eq!(f.file(), "old\n");
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    #[test]
    fn project_must_exist_and_checks_come_from_files_or_the_user() {
        let mut f = fixture("checks", "exit 1");
        let project = f.dir.join("project");
        f.enter(&format!("/project {}", project.display()));
        let chosen = f.app.code.project.clone();
        f.enter("/project /no/such/folder");
        f.enter(&format!("/project {}", project.join("a.txt").display()));
        assert_eq!(f.app.code.project, chosen);
        f.enter("/task x");
        assert!(!f.app.code.running() && f.text().contains("set one with /check"), "{}", f.text());

        std::fs::write(project.join("package.json"), r#"{"scripts":{"test":"echo \"Error: no test specified\""}}"#).unwrap();
        assert!(checks(&f.app.code).is_err());
        std::fs::write(project.join("package.json"), r#"{"scripts":{"test":"node t.js"}}"#).unwrap();
        std::fs::write(project.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
        let (list, defining) = checks(&f.app.code).unwrap();
        assert_eq!(list, [vec!["npm", "test"], vec!["python3", "-m", "pytest"]]);
        assert_eq!(defining, ["package.json", "pyproject.toml"]);
        f.enter("/check make test");
        assert_eq!(checks(&f.app.code).unwrap().0, [vec!["make", "test"]]);
        std::fs::remove_dir_all(&f.dir).unwrap();
    }

    /// The detected cargo command works under the real check runner (HOME moved to the staged copy).
    #[test]
    fn the_detected_cargo_check_runs() {
        let mut f = fixture("cargo", "exit 1");
        let project = f.dir.join("project");
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("Cargo.toml"), "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(project.join("src/lib.rs"), "#[test]\nfn t() {}\n").unwrap();
        f.app.code.project = project.clone();
        let contract = bribey_harness::Contract { checks: checks(&f.app.code).unwrap().0, ..Default::default() };
        let results = bribey_harness::verify::run_checks(&contract, &project, Duration::from_secs(60), &Default::default());
        assert!(bribey_harness::verify::checks_pass(&contract, &results), "{}", results[0].output);
        f.enter("/check cargo test");
        let contract = bribey_harness::Contract { checks: checks(&f.app.code).unwrap().0, ..Default::default() };
        let results = bribey_harness::verify::run_checks(&contract, &project, Duration::from_secs(60), &Default::default());
        assert!(bribey_harness::verify::checks_pass(&contract, &results), "{}", results[0].output);
        std::fs::remove_dir_all(&f.dir).unwrap();
    }
}

#[cfg(all(test, windows))]
mod windows_check_tests {
    use super::*;

    #[test]
    fn cargo_check_has_no_env_prefix_on_windows() {
        let dir = std::env::temp_dir().join(format!("bribey-checks-cargo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("Cargo.toml"), "[package]\nname = \"x\"\n").unwrap();
        let code = Coding { project: dir.clone(), ..Default::default() };
        let (list, _) = checks(&code).unwrap();
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(list, vec![vec!["cargo".to_string(), "test".to_string()]]);
    }

    #[test]
    fn explicit_cargo_check_has_no_env_prefix_on_windows() {
        let code = Coding { check: Some(vec!["cargo".into(), "test".into(), "-q".into()]), ..Default::default() };
        let (list, _) = checks(&code).unwrap();
        assert_eq!(list, vec![vec!["cargo".to_string(), "test".to_string(), "-q".to_string()]]);
    }
}
