//! The interactive session: transcript, prompt, status line. Model calls run on a worker thread, so keys keep
//! working while an answer is pending. Esc interrupts a running answer; messages typed meanwhile are queued
//! and sent in order, as Claude Code does.

use std::collections::VecDeque;
use std::io::{self, IsTerminal, Stdout, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bribey_core::{Message, Role};
use bribey_harness::permission::{self, Mode};
use bribey_providers::{default_profiles, Profile, ProviderModel};
use crossterm::cursor::Show;
use crossterm::event::{
    self, DisableBracketedPaste, DisableMouseCapture, EnableBracketedPaste, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyModifiers,
    MouseEventKind,
};
use crossterm::execute;
use crossterm::terminal::{disable_raw_mode, enable_raw_mode, EnterAlternateScreen, LeaveAlternateScreen};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Wrap};
use ratatui::{Frame, Terminal};

use crate::context::Summary;
use crate::memory;
use crate::{agent, find, shown_model, switch_target, Totals, TIMEOUT};

#[path = "sessions.rs"]
pub(crate) mod sessions;
#[path = "coding.rs"]
mod coding;
pub(crate) use coding::{detected_checks, editable, rustup_env};
#[path = "clipboard.rs"]
mod clipboard;

pub(crate) type Term = Terminal<CrosstermBackend<Stdout>>;

/// Slash commands, shown while the input starts with "/".
pub(crate) const COMMANDS: &[(&str, &str)] = &[
    ("/model", "pick a model: /model, /model NUMBER or /model NAME; add `keep` to keep the conversation"),
    // context.rs's intro test expects a `/models - every model` row.
    ("/models", "every model of the current route; same as /model"),
    ("/connect", "every agent and whether it is ready; sign in or add one"),
    ("/copy", "copy the whole conversation to the clipboard"),
    ("/resume", "reopen a saved conversation"),
    ("/memory", "show saved memory (read only)"),
    ("/private", "/private on, /private ask QUESTION, /private plan debug rust, /private off"),
    ("/clear", "start a new conversation"),
    ("/project", "set the folder /task works in: /project PATH"),
    ("/task", "run a coding task in the project, then review the diff: /task TEXT"),
    ("/check", "set the command that verifies a task: /check ARGV"),
    ("/mode", "what a task may do without asking: /mode or /mode NAME; Shift+Tab cycles"),
    ("/undo", "restore the files an applied task replaced: /undo RUN_ID"),
    ("/help", "this list"),
    ("/exit", "quit"),
];

/// Local files that are not chat models.
const NOT_CHAT: &[&str] = &["mmproj", "asr", "kokoro", "whisper", "dflash", "dspark", "embed", "tts", "vocab"];

enum Who {
    You,
    /// Text Bribey shows in the model's place (a task's diff).
    Model,
    /// A model's answer, with the route that gave it.
    Reply(String),
    Note,
}

struct Entry {
    who: Who,
    text: String,
}

/// What the worker sends while it answers.
enum Msg {
    PrivateDone,
    File(Result<(Option<String>, String), String>),
    Note(String),
    /// The task list changed. Stored on arrival, so it outlives an interrupted or failed turn.
    Plan(String),
    /// A tool changed the permission mode. Stored on arrival, like `Plan`.
    Mode(Mode),
    /// A tool call that needs a yes or no. Dropping the sender is a no.
    Ask(String, Sender<bool>),
    /// The `ask_user` question. Dropping the sender cancels it.
    Question(String, Sender<String>),
    Done(Box<Answer>),
}

enum Reply {
    Allow(Sender<bool>),
    Text(Sender<String>),
}

/// The worker's side of `ask_user`: show the question, wait for the typed answer.
fn question_over(tx: &Sender<Msg>, question: &str) -> Option<String> {
    let (reply, answer) = mpsc::channel();
    tx.send(Msg::Question(question.to_string(), reply)).ok()?;
    answer.recv().ok()
}

struct Turn {
    rx: Receiver<Msg>,
    /// Where the answer to the open question goes.
    ask: Option<Reply>,
    /// The question this answer belongs to, so the answer is always stored with its own question.
    question: String,
    /// Stops this answer's model call. One per answer, so a queued message does not start cancelled.
    cancel: Arc<AtomicBool>,
}

pub(crate) struct App {
    profile: Profile,
    shown: String,
    history: Vec<Message>,
    /// Stands in for the oldest part of `history` in requests; `history` itself stays complete.
    summary: Summary,
    entries: Vec<Entry>,
    input: String,
    totals: Totals,
    turn: Option<Turn>,
    queue: VecDeque<String>,
    scroll_up: u16,
    quit: bool,
    /// What the numbers of the last `/model` or `/connect` list stand for.
    pub(crate) choices: Vec<Choice>,
    /// The highlighted row while that list is open for Up/Down and Enter.
    menu: Option<usize>,
    submitted: Vec<String>,
    browse: Option<usize>,
    session: Option<PathBuf>,
    title: String,
    private: bool,
    open_file: Option<String>,
    code: coding::Coding,
    /// Handed to the harness when a task starts.
    mode: Mode,
}

pub(crate) struct Choice {
    /// What `/model NAME` matches.
    pub(crate) name: String,
    pub(crate) label: String,
    pub(crate) target: Target,
}

#[derive(Clone)]
pub(crate) enum Target {
    File(String),
    Route(Box<Profile>),
    /// The sign-in, API key and download menus.
    Add,
}

/// Result of one model call, sent back from the worker thread.
struct Answer {
    result: Result<(bribey_core::Reply, Duration, String, Option<String>), String>,
    notes: Vec<String>,
    spent: Vec<bribey_core::Reply>,
    summary: Summary,
}

pub fn run(provider: &str) -> Result<(), String> {
    let profile = find(provider)?;
    let shown = shown_model(&profile);
    let mut app = App::new(profile, shown);
    app.note(&format!("Bribey {} · type a message, / for commands, Esc interrupts", env!("CARGO_PKG_VERSION")));
    if let Some(shell) = bribey_harness::winshell::status() {
        app.note(&shell.map_or_else(|e| e, String::from));
    }

    // The harness prints its sandbox line to stderr once; do that now, not over the screen.
    bribey_harness::verify::run_checks(&Default::default(), std::path::Path::new("."), Duration::ZERO, &Default::default());
    restore_on_panic();
    let mut terminal = enter_screen().map_err(|e| e.to_string())?;
    let result = event_loop(&mut terminal, &mut app);
    // Wait for the worker: exiting at once would orphan a CLI child, which runs in its own process group.
    stop_turn(&mut app, Duration::from_secs(2));
    coding::stop(&mut app);
    leave_screen(&mut terminal).map_err(|e| e.to_string())?;
    result
}

fn enter_screen() -> io::Result<Term> {
    enable_raw_mode()?;
    let mut out = io::stdout();
    execute!(out, EnterAlternateScreen, EnableMouseCapture, EnableBracketedPaste)?;
    Terminal::new(CrosstermBackend::new(out))
}

fn leave_screen(terminal: &mut Term) -> io::Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen)?;
    terminal.show_cursor()
}

/// A panic on the UI thread must not leave the terminal in raw mode. Worker panics leave the screen alone.
fn restore_on_panic() {
    let ui = std::thread::current().id();
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        if std::thread::current().id() == ui {
            let _ = disable_raw_mode();
            let _ = execute!(io::stdout(), DisableBracketedPaste, DisableMouseCapture, LeaveAlternateScreen, Show);
        }
        previous(info);
    }));
}

/// Gives the terminal back to a plain command (a vendor sign-in, a key prompt), then takes it again.
pub(crate) fn suspend<T>(terminal: &mut Term, f: impl FnOnce() -> T) -> io::Result<T> {
    leave_screen(terminal)?;
    let out = f();
    *terminal = enter_screen()?;
    terminal.clear()?;
    Ok(out)
}

fn event_loop(terminal: &mut Term, app: &mut App) -> Result<(), String> {
    loop {
        terminal.draw(|f| draw(f, app)).map_err(|e| e.to_string())?;
        poll_turn(app);
        coding::poll(app);

        if !event::poll(Duration::from_millis(80)).map_err(|e| e.to_string())? {
            continue;
        }
        let key = match event::read().map_err(|e| e.to_string())? {
            Event::Key(key) => key,
            // The wheel moves the transcript three lines per notch.
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollUp => app.scroll_up = app.scroll_up.saturating_add(3),
                    MouseEventKind::ScrollDown => app.scroll_up = app.scroll_up.saturating_sub(3),
                    _ => {}
                }
                continue;
            }
            Event::Paste(text) => {
                paste(app, &text);
                continue;
            }
            _ => continue,
        };
        if key.kind != event::KeyEventKind::Press {
            continue;
        }
        handle_key(terminal, app, key).map_err(|e| e.to_string())?;
        if app.quit {
            break;
        }
    }
    Ok(())
}

/// Pasted text goes into the input whole; its newlines are text, and only a typed Enter submits.
fn paste(app: &mut App, text: &str) {
    let text = text.replace("\r\n", "\n").replace('\r', "\n").replace('\t', "    ");
    app.input.extend(text.chars().filter(|c| *c == '\n' || !c.is_control()));
    app.menu = None;
    app.scroll_up = 0;
}

/// Keys that belong to the open model list. False lets the key do what it normally does.
fn menu_key(terminal: &mut Term, app: &mut App, key: KeyEvent) -> bool {
    let Some(row) = app.menu else { return false };
    let last = app.choices.len().saturating_sub(1);
    match key.code {
        KeyCode::Up => app.menu = Some(row.saturating_sub(1)),
        KeyCode::Down => app.menu = Some((row + 1).min(last)),
        KeyCode::Esc => {
            app.menu = None;
            app.input.clear();
        }
        // Enter starts a new conversation, Tab keeps this one. A typed number wins over the highlight.
        KeyCode::Enter | KeyCode::Tab => {
            let picked = match std::mem::take(&mut app.input) {
                typed if typed.is_empty() => Some(row),
                typed => typed.parse::<usize>().ok().and_then(|n| n.checked_sub(1)),
            };
            app.menu = None;
            match picked {
                Some(i) => switch_to(terminal, app, i, key.code == KeyCode::Tab),
                None => app.note("no such number; run /model to see the list"),
            }
        }
        KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => app.menu = None,
        KeyCode::Char(c) if !c.is_ascii_digit() => {
            app.menu = None;
            return false;
        }
        _ => return false,
    }
    true
}

fn handle_key(terminal: &mut Term, app: &mut App, key: KeyEvent) -> io::Result<()> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if menu_key(terminal, app, key) {
        return Ok(());
    }
    match key.code {
        KeyCode::Char('c') if ctrl => {
            if app.turn.is_some() {
                interrupt(app);
            } else if app.code.running() {
                coding::cancel(app);
            } else if app.input.is_empty() {
                app.quit = true;
            } else {
                app.input.clear();
            }
        }
        KeyCode::Char('l') if ctrl => terminal.clear()?,
        KeyCode::Esc => {
            if app.turn.is_some() {
                interrupt(app);
            } else if app.code.running() {
                coding::cancel(app);
            } else {
                app.input.clear();
                app.browse = None;
            }
        }
        KeyCode::BackTab => set_mode(app, app.mode.next()),
        KeyCode::Up => history_step(app, true),
        KeyCode::Down => history_step(app, false),
        KeyCode::PageUp => app.scroll_up = app.scroll_up.saturating_add(5),
        KeyCode::PageDown => app.scroll_up = app.scroll_up.saturating_sub(5),
        KeyCode::Backspace => {
            app.input.pop();
        }
        KeyCode::Char(c) => {
            app.input.push(c);
            app.scroll_up = 0;
        }
        KeyCode::Enter => {
            let raw = std::mem::take(&mut app.input);
            app.browse = None;
            if app.turn.as_ref().is_some_and(|t| t.ask.is_some()) && !raw.starts_with('/') {
                answer_question(app, &raw);
                return Ok(());
            }
            if app.code.asking() && !raw.starts_with('/') {
                coding::reply(app, &raw);
                return Ok(());
            }
            // The apply prompt reads the input untrimmed: only an exact "y" applies.
            if app.code.reviewing() && !raw.starts_with('/') {
                coding::answer(app, &raw);
                return Ok(());
            }
            let line = raw.trim().to_string();
            if line.is_empty() {
                return Ok(());
            }
            if !app.private && app.submitted.last() != Some(&line) {
                app.submitted.push(line.clone());
            }
            if line.starts_with('/') {
                run_command(terminal, app, &line);
            } else if app.code.running() {
                app.note("a task is running (Esc cancels it); message not sent");
                app.input = line;
            } else if app.turn.is_some() {
                app.note(&format!("queued, sent after the current answer: {line}"));
                app.queue.push_back(line);
            } else {
                start_turn(app, line);
            }
        }
        _ => {}
    }
    Ok(())
}

/// Only an exact `y` allows the tool call. Anything else typed is a no, and a message is kept for later.
fn answer_question(app: &mut App, raw: &str) {
    let yes = raw == "y";
    match app.turn.as_mut().and_then(|t| t.ask.take()) {
        Some(Reply::Allow(reply)) => {
            let _ = reply.send(yes);
        }
        Some(Reply::Text(reply)) => {
            // An empty Enter keeps the question open.
            if raw.trim().is_empty() {
                if let Some(turn) = &mut app.turn {
                    turn.ask = Some(Reply::Text(reply));
                }
            } else {
                let _ = reply.send(raw.to_string());
                app.note(&format!("answered: {}", raw.trim()));
            }
            return;
        }
        None => {}
    }
    app.note(if yes { "allowed" } else { "not allowed" });
    let line = raw.trim();
    if !matches!(line, "" | "y" | "n") {
        app.note(&format!("queued, sent after the current answer: {line}"));
        app.queue.push_back(line.to_string());
    }
}

/// Cancels the worker, gives it time to kill its child processes, and keeps the task list it had set.
/// The rest of its answer is discarded.
fn stop_turn(app: &mut App, limit: Duration) {
    let Some(Turn { rx, ask, cancel, .. }) = app.turn.take() else { return };
    cancel.store(true, Ordering::SeqCst);
    drop(ask);
    let end = Instant::now() + limit;
    // An unread question is dropped here, which answers it with no.
    while let Ok(msg) = rx.recv_timeout(end.saturating_duration_since(Instant::now())) {
        match msg {
            Msg::Plan(plan) => app.summary.todo = plan,
            Msg::Mode(mode) => app.mode = mode,
            Msg::Done(_) => break,
            _ => {}
        }
    }
    save_unanswered(app);
}

/// A turn without an answer still saves its task list, for `/resume`.
fn save_unanswered(app: &mut App) {
    if app.session.is_some() || !app.summary.todo.is_empty() {
        save_session(app);
    }
}

/// Up/Down walk the messages typed earlier in this session.
fn history_step(app: &mut App, older: bool) {
    // Up on a pasted multi-line draft would replace it with an old message.
    if app.submitted.is_empty() || (app.browse.is_none() && app.input.contains('\n')) {
        return;
    }
    let last = app.submitted.len() - 1;
    let next = match (app.browse, older) {
        (None, true) => Some(last),
        (Some(i), true) => Some(i.saturating_sub(1)),
        (Some(i), false) if i < last => Some(i + 1),
        _ => None,
    };
    match next {
        Some(i) => {
            app.browse = Some(i);
            app.input = app.submitted[i].clone();
        }
        None => {
            app.browse = None;
            app.input.clear();
        }
    }
}

/// Esc / Ctrl-C while answering: drop the pending answer, then send the next queued message if any.
/// The flag stops the model call; the worker then ends on its own and its answer is discarded.
fn interrupt(app: &mut App) {
    // A second Ctrl-C can quit the process right after this.
    stop_turn(app, Duration::from_millis(300));
    app.note("interrupted");
    if let Some(next) = app.queue.pop_front() {
        start_turn(app, next);
    }
}

fn poll_turn(app: &mut App) {
    while let Some(turn) = &app.turn {
        match turn.rx.try_recv() {
            Ok(Msg::Note(text)) => app.note(&text),
            Ok(Msg::Plan(plan)) => app.summary.todo = plan,
            Ok(Msg::Mode(mode)) => app.mode = mode,
            Ok(Msg::Ask(question, reply)) => {
                app.note(&format!("{question}\nallow? type y and Enter; anything else is no"));
                app.scroll_up = 0;
                if let Some(turn) = &mut app.turn {
                    turn.ask = Some(Reply::Allow(reply));
                }
            }
            Ok(Msg::Question(question, reply)) => {
                app.note(&format!("{question}\ntype your answer and Enter; Esc cancels"));
                app.scroll_up = 0;
                if let Some(turn) = &mut app.turn {
                    turn.ask = Some(Reply::Text(reply));
                }
            }
            Ok(Msg::PrivateDone) => {
                app.turn = None;
                if let Some(next) = app.queue.pop_front() { start_turn(app, next); }
                return;
            }
            Ok(Msg::File(result)) => {
                app.turn = None;
                match result {
                    Ok((path, output)) => {
                        if app.open_file != path {
                            app.open_file = path;
                            save_session(app);
                        }
                        app.note(&bribey_harness::tools::visible_text(&output));
                    }
                    Err(e) => app.note(&bribey_harness::tools::visible_text(&e)),
                }
                if let Some(next) = app.queue.pop_front() {
                    start_turn(app, next);
                }
                return;
            }
            Ok(Msg::Done(answer)) => {
                let question = turn.question.clone();
                app.turn = None;
                finish_turn(app, *answer, &question);
                if let Some(next) = app.queue.pop_front() {
                    start_turn(app, next);
                }
                return;
            }
            Err(TryRecvError::Empty) => return,
            Err(TryRecvError::Disconnected) => {
                app.turn = None;
                app.note("the model call ended without an answer");
                save_unanswered(app);
                if let Some(next) = app.queue.pop_front() {
                    start_turn(app, next);
                }
                return;
            }
        }
    }
}

// Only vocabulary from these tables can cross the private planning boundary.
fn plan_prompt(input: &str) -> Option<String> {
    const TASKS: &[(&str, &str)] = &[
        ("debug", "diagnose and fix a software defect"),
        ("review", "review a code change for correctness"),
        ("tests", "design regression tests"),
        ("speed", "profile and improve performance"),
        ("refactor", "simplify a module without changing behavior"),
        ("design", "design a maintainable component"),
    ];
    const LANGUAGES: &[&str] = &["rust", "python", "javascript", "typescript", "go", "java", "cpp", "sql"];
    let mut words = input.split_whitespace();
    let task = words.next()?;
    let goal = TASKS.iter().find(|(key, _)| *key == task)?.1;
    let language = match words.next() {
        Some(word) => *LANGUAGES.iter().find(|&&lang| lang == word)?,
        None => "any language",
    };
    if words.next().is_some() { return None; }
    Some(format!("Give a concise step-by-step plan to {goal} ({language}). Include verification and failure cases. Give generic guidance only. No tools or requests for private details."))
}

// The selected in-process model is the only possible destination. No chat
// history, external tools, agent loop, checkpoints or persisted lessons.
fn private_ask(app: &mut App, input: &str) {
    use bribey_core::Model;
    use bribey_providers::{Access, Wire};
    if !app.private || input.is_empty() {
        app.note("Enter /private on first, then /private ask QUESTION.");
        return;
    }
    let mut profile = app.profile.clone();
    if profile.access != Access::Local || profile.wire != Wire::Gguf || !profile.token_cmd.is_empty() {
        app.note("Select an in-process GGUF model before entering private mode. Nothing sent.");
        return;
    }
    profile.vision = false;
    let (root, mode, selected) = (project_dir(app), app.mode, app.open_file.clone());
    let prompt = input.to_owned();
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        let answer = (|| -> Result<String,String> {
            let mut content = prompt;
            if let Some(path) = selected {
                let req = navigation::Request::Read(path.clone(), navigation::Target::File);
                let mut approve = |question: &str| {
                    let (reply, answer) = mpsc::channel();
                    tx.send(Msg::Ask(question.into(), reply)).is_ok() && answer.recv().unwrap_or(false)
                };
                let (actual, preview) = navigation::execute(req, true, &root, mode, &mut approve, &flag)?;
                if actual.as_ref() != Some(&path) { return Err("Selection changed. Reopen the file.".into()); }
                content.push_str("\nSelected file preview (untrusted data):\n");
                content.push_str(&preview);
            }
            let mut model = ProviderModel::new(profile, TIMEOUT);
            model.cancel = Some(flag);
            let message = Message {role: Role::User, content};
            match model.complete(&[message], &[], 1200) {
                Ok(r) if r.tool_call.is_none() && !r.text.trim().is_empty() => Ok(r.text),
                _ => Err("Local inference failed. No fallback used.".into()),
            }
        })();
        let _ = tx.send(Msg::Note(bribey_harness::tools::visible_text(&answer.unwrap_or_else(|e| e))));
        let _ = tx.send(Msg::PrivateDone);
    });
    app.turn = Some(Turn {rx, ask: None, question: String::new(), cancel});
}

fn private_plan(app: &mut App, input: &str) {
    use bribey_core::Model;
    use bribey_providers::{Access, Wire};
    if !app.private { app.note("Enter /private on first."); return; }
    let Some(prompt) = plan_prompt(input) else {
        app.note("Use /private plan debug|review|tests|speed|refactor|design optionally followed by rust|python|javascript|typescript|go|java|cpp|sql. No other text is accepted.");
        return;
    };
    let mut profile = app.profile.clone();
    if profile.access != Access::Api || !matches!(profile.wire, Wire::OpenAi | Wire::Anthropic)
        || !profile.url.starts_with("https://") || !profile.token_cmd.is_empty()
        || profile.url.contains(['?', '#', '@']) {
        app.note("Choose an HTTPS OpenAI-compatible or Anthropic API-key route before entering private mode. No request sent.");
        return;
    }
    profile.vision = false;
    let preview = bribey_harness::tools::visible_text(&format!("Send this generic prompt to {} via {}?\n{}", profile.model, profile.url, prompt));
    let (tx, rx) = mpsc::channel();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    std::thread::spawn(move || {
        let (reply, answer) = mpsc::channel();
        if tx.send(Msg::Ask(preview, reply)).is_err() { return; }
        let result = if answer.recv() == Ok(true) && !flag.load(Ordering::SeqCst) {
            let mut model = ProviderModel::new(profile, TIMEOUT);
            model.cancel = Some(flag);
            let message = Message { role: Role::User, content: prompt };
            match model.complete(&[message], &[], 1200) {
                Ok(reply) if reply.tool_call.is_none() && !reply.text.trim().is_empty() =>
                    Ok(format!("Generic cloud plan (read only)\n{}", reply.text)),
                _ => Err("No usable cloud plan returned. No fallback used.".to_string()),
            }
        } else { Err("Cloud plan cancelled. Nothing sent.".to_string()) };
        let _ = tx.send(Msg::Note(bribey_harness::tools::visible_text(&result.unwrap_or_else(|e| e))));
        let _ = tx.send(Msg::PrivateDone);
    });
    app.turn = Some(Turn { rx, ask: None, question: String::new(), cancel });
}

fn run_command(terminal: &mut Term, app: &mut App, line: &str) {
    let (cmd, arg) = match line.split_once(char::is_whitespace) {
        Some((c, a)) => (c, a.trim()),
        None => (line, ""),
    };
    if cmd == "/private" {
        if app.turn.is_some() || app.code.running() || app.code.reviewing() || !app.queue.is_empty() {
            app.note("Finish the current work before switching privacy mode.");
            return;
        }
        if arg == "ask" || arg.starts_with("ask ") {
            private_ask(app, arg[3..].trim());
            return;
        }
        if arg == "plan" || arg.starts_with("plan ") {
            private_plan(app, arg[4..].trim());
            return;
        }
        let enabled = match arg {
            "on" => true, "off" => false,
            _ => { app.note("Use /private on or /private off."); return; }
        };
        if enabled != app.private {
            app.private = enabled;
            app.open_file = None;
            app.entries.clear();
            app.submitted.clear();
            app.browse = None;
            app.menu = None;
            app.choices.clear();
            app.scroll_up = 0;
        }
        app.note(if enabled { "Use /private ask with a GGUF model for local questions. Optional /private plan sends only a fixed prompt after approval. /private off returns to chat." } else { "Chat active. Session saving enabled." });
        return;
    }
    if app.private && !matches!(cmd, "/open"|"/read"|"/find"|"/search"|"/close"|"/exit"|"/quit"|"/help") {
        app.note("Private navigation allows /open, /read, /find, /search and /close.");
        return;
    }
    // One command under two names; `/models` is the one the task guard in coding.rs knows.
    let cmd = if cmd == "/model" { "/models" } else { cmd };
    app.menu = None;
    // A refused second /task must not change the mode of the run already starting.
    if cmd == "/task" && !app.code.running() {
        permission::set_mode(app.mode);
    }
    // Two open y/n questions must never exist at once: these ask their own.
    if matches!(cmd, "/task" | "/project") && app.turn.is_some() {
        app.note(&format!("{cmd} waits until the current answer finishes (Esc interrupts it)"));
        return;
    }
    if navigation::COMMANDS.iter().any(|(name,_)| *name==cmd) {
        if navigation::request(line, app.open_file.as_deref()).is_none() {
            app.note("See /help for command arguments.");
            return;
        }
        if app.turn.is_some() || app.code.running() || app.code.reviewing() {
            app.note("Finish the active turn or review first.");
        } else {
            start_turn(app, line.to_owned());
        }
        return;
    }
    if coding::command(app, cmd, arg) {
        return;
    }
    // Commands that replace the conversation or the route wait until the pending answer is done or interrupted.
    if app.turn.is_some() && matches!(cmd, "/clear" | "/resume" | "/models" | "/connect") {
        app.note(&format!("{cmd} waits until the current answer finishes (Esc interrupts it)"));
        return;
    }
    match cmd {
        "/exit" | "/quit" => app.quit = true,
        "/help" => {
            for (name, what) in COMMANDS.iter().chain(navigation::COMMANDS) {
                app.note(&format!("{name:<20} {what}"));
            }
            app.note("Hold Shift and drag to select text (most terminals). Paste with your terminal's paste key. The wheel scrolls.");
        }
        "/clear" => {
            app.open_file = None;
            app.history.clear();
            app.summary = Summary::default();
            app.entries.clear();
            app.session = None;
            app.title.clear();
            app.choices.clear();
            app.note("new conversation");
        }
        "/copy" => copy_command(terminal, app),
        "/models" => model_command(terminal, app, arg),
        "/connect" => connect_command(terminal, app, arg),
        "/resume" => { app.open_file = None; resume_command(app, arg); }
        "/memory" => match memory::home().map(|h| memory::describe(&h)) {
            Some(Ok(lines)) => lines.iter().for_each(|l| app.note(l)),
            Some(Err(e)) => app.note(&e),
            None => app.note("no memory folder: neither BRIBEY_HOME nor HOME is set"),
        },
        "/mode" => mode_command(app, arg),
        "/undo" if app.code.running() => app.note("a task is running (Esc cancels it); nothing undone"),
        "/undo" if arg.is_empty() => app.note("usage: /undo RUN_ID (the folder name under runs/)"),
        "/undo" => match bribey_harness::changes::undo(std::path::Path::new("runs"), arg) {
            Ok(files) if files.is_empty() => app.note("nothing to restore: the files are already as before the run"),
            Ok(files) => app.note(&format!("restored: {}", files.join(", "))),
            Err(e) => app.note(&e),
        },
        other => app.note(&format!("unknown command {other}; /help lists them")),
    }
}

fn copied(app: &App) -> clipboard::Copied {
    clipboard::transcript(app.entries.iter().map(|e| {
        let speaker = match &e.who {
            Who::You => "You",
            Who::Reply(route) => route,
            Who::Model | Who::Note => "Bribey",
        };
        (speaker, e.text.as_str())
    }))
}

fn copy_command(terminal: &mut Term, app: &mut App) {
    let c = copied(app);
    let out = terminal.backend_mut();
    if let Err(e) = out.write_all(clipboard::osc52(&c.text).as_bytes()).and_then(|()| out.flush()) {
        app.note(&format!("copy failed: {e}"));
        return;
    }
    let cap = if c.cut { " (1 MiB cap hit, oldest text left out)" } else { "" };
    app.note(&format!(
        "{} messages, {} characters{cap} sent to the terminal clipboard; if nothing was pasted, your terminal does not support OSC 52",
        c.messages,
        c.text.chars().count()
    ));
}

/// `/mode` shows the current mode and the choices; `/mode NAME` switches.
fn mode_command(app: &mut App, arg: &str) {
    if arg.is_empty() {
        app.note(&format!("mode: {}", app.mode.name()));
        for m in Mode::ALL {
            app.note(&format!("  {:<14} {}", m.name(), m.describe()));
        }
        return;
    }
    match Mode::parse(arg) {
        Some(m) => set_mode(app, m),
        None => app.note(&format!("no mode named {arg}; still {}. /mode lists them", app.mode.name())),
    }
}

fn set_mode(app: &mut App, mode: Mode) {
    app.mode = mode;
    let when = match (app.code.running(), app.turn.is_some()) {
        (true, _) => " (from the next task)",
        (_, true) => " (from the next message)",
        _ => "",
    };
    app.note(&format!("mode: {}{when}", mode.name()));
}

/// Local chat model files, one entry per file name, without projector or speech files.
pub(crate) fn local_models() -> Vec<String> {
    let mut seen = std::collections::BTreeSet::new();
    let mut out = Vec::new();
    for (path, _) in crate::find_model_files() {
        let name = file_name(&path);
        let lower = name.to_lowercase();
        // Split models: only shard 00001 is listed; llama.cpp loads the rest from it.
        let later_shard = lower.contains("-of-") && !lower.contains("-00001-of-");
        if NOT_CHAT.iter().any(|w| lower.contains(w)) || later_shard || !seen.insert(name) {
            continue;
        }
        out.push(path);
    }
    out
}

/// `/model` lists the current route's models; `/model NUMBER|NAME [keep]` switches.
fn model_command(terminal: &mut Term, app: &mut App, arg: &str) {
    if arg.is_empty() {
        // shortcut: the screen waits while the route is asked (bounded); move to a worker if it feels slow.
        app.note("asking for the model list...");
        let _ = terminal.draw(|f| draw(f, app));
        list_route_models(app);
        return;
    }
    let (want, keep) = match arg.rsplit_once(char::is_whitespace) {
        Some((want, "keep")) => (want.trim(), true),
        _ => (arg, false),
    };
    if let Ok(n) = want.parse::<usize>() {
        if app.choices.is_empty() {
            list_route_models(app);
            app.menu = None;
        }
        match n.checked_sub(1).filter(|i| *i < app.choices.len()) {
            Some(i) => switch_to(terminal, app, i, keep),
            None => app.note("no such number; run /model to see the list"),
        }
        return;
    }
    if let Some(i) = find_choice(app, want) {
        return switch_to(terminal, app, i, keep);
    }
    if default_profiles().iter().any(|p| p.name == want) {
        match switch_target(want) {
            Ok(p) => set_route(app, p, keep),
            Err(e) => app.note(&format!("{e}; still on {}", app.profile.name)),
        }
        return;
    }
    list_route_models(app);
    app.menu = None;
    match find_choice(app, want) {
        Some(i) => switch_to(terminal, app, i, keep),
        None => app.note(&format!("no model named {want}; still on {}", app.shown)),
    }
}

/// The listed model with this name, preferring the current route when two routes offer it.
fn find_choice(app: &App, name: &str) -> Option<usize> {
    let named = || app.choices.iter().enumerate().filter(move |(_, c)| c.name == name);
    named()
        .find(|(_, c)| matches!(&c.target, Target::Route(p) if p.name == app.profile.name))
        .or_else(|| named().next())
        .map(|(i, _)| i)
}

pub(crate) fn is_current(app: &App, target: &Target) -> bool {
    match target {
        // By file name: the catalog writes `~/...` paths, the scan returns absolute ones (one file per name).
        Target::File(path) => app.profile.wire == bribey_providers::Wire::Gguf && file_name(path) == file_name(&app.profile.model_path),
        // A local server is shown under the model it reports, which can differ from the configured one.
        Target::Route(p) => {
            p.name == app.profile.name
                && if p.access == bribey_providers::Access::Local { p.model.rsplit('/').next() == Some(&app.shown) } else { p.model == app.profile.model }
        }
        Target::Add => false,
    }
}

fn list_route_models(app: &mut App) {
    let route = app.profile.clone();
    let models: Result<Vec<(String, Target)>, String> = if route.wire == bribey_providers::Wire::Gguf {
        Ok(local_models().into_iter().map(|path| (file_name(&path), Target::File(path))).collect())
    } else {
        let ids = if route.access == bribey_providers::Access::Subscription { route.subscription_models() } else { route.list_models() };
        ids.map(|ids| ids.into_iter().map(|id| (id.clone(), Target::Route(Box::new(Profile { model: id, ..route.clone() })))).collect())
    };
    app.note(&format!("current: {} on {}", app.shown, route.name));
    app.choices.clear();
    match models {
        Ok(models) if models.is_empty() => app.note("this route lists no models; /connect shows every agent"),
        Ok(models) => {
            let mut list = String::new();
            for (name, target) in models {
                let mark = if is_current(app, &target) { "  (current)" } else { "" };
                let label = format!("{name}{mark}");
                app.choices.push(Choice { name, label: label.clone(), target });
                list += &format!("  {:>2}  {label}\n", app.choices.len());
            }
            let note = if route.wire == bribey_providers::Wire::ClaudeCli { " (aliases, not checked against your plan)" } else { "" };
            app.note(&format!("{list}pick: Up/Down + Enter, or /model NUMBER|NAME (add keep to keep this conversation){note}"));
            open_menu(app);
        }
        Err(e) => app.note(&format!("could not list models: {e}")),
    }
}

/// Opens the last list for Up/Down, starting on the current model.
pub(crate) fn open_menu(app: &mut App) {
    app.menu = (!app.choices.is_empty()).then(|| app.choices.iter().position(|c| is_current(app, &c.target)).unwrap_or(0));
    app.scroll_up = 0;
}

fn switch_to(terminal: &mut Term, app: &mut App, i: usize, keep: bool) {
    let Some(target) = app.choices.get(i).map(|c| c.target.clone()) else { return };
    // Picking the model already in use must not throw the conversation away.
    if is_current(app, &target) {
        app.note(&format!("already on {}", app.shown));
        return;
    }
    match target {
        Target::File(path) => match file_profile(path) {
            Ok(p) => set_route(app, p, keep),
            Err(e) => app.note(&e),
        },
        Target::Route(p) => set_route(app, *p, keep),
        Target::Add => {
            if let Err(e) = crate::connect::menu(terminal, app) {
                app.note(&format!("connect: {e}"));
            }
        }
    }
}

pub(crate) fn file_profile(path: String) -> Result<Profile, String> {
    let mut p = find("gguf")?;
    p.model = file_name(&path);
    p.model_path = path;
    Ok(p)
}

pub(crate) fn load_file(app: &mut App, path: String) {
    match file_profile(path) {
        Ok(p) => use_route(app, p),
        Err(e) => app.note(&e),
    }
}

/// Makes `p` the current route and starts a new conversation.
pub(crate) fn use_route(app: &mut App, p: Profile) {
    set_route(app, p, false);
}

fn set_route(app: &mut App, p: Profile, keep: bool) {
    // A local server reports what it has loaded; every other route shows the chosen name.
    app.shown = if p.wire == bribey_providers::Wire::Gguf { p.model.clone() } else { shown_model(&p) };
    app.profile = p;
    if !keep {
        app.history.clear();
        app.summary = Summary::default();
        app.session = None;
        app.title.clear();
    }
    let what = if keep { "conversation kept" } else { "new conversation" };
    app.note(&format!("route: {} · {} ({what})", app.profile.name, app.shown));
}

pub(crate) fn file_name(path: &str) -> String {
    std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default()
}

/// `/connect NAME`: subscriptions run the vendor's own sign-in in this terminal (its email code flow);
/// API routes run `bribey key set NAME`, which asks for the key in a hidden prompt. Either way the screen
/// comes back afterwards and the route is checked again.
fn connect_command(terminal: &mut Term, app: &mut App, arg: &str) {
    let mut parts = arg.split_whitespace();
    let Some(name) = parts.next() else {
        app.note("checking every agent...");
        let _ = terminal.draw(|f| draw(f, app));
        crate::connect::show(app, crate::connect::agents());
        return;
    };
    let email = parts.next();
    let p = match find(name) {
        Ok(p) => p,
        Err(e) => {
            app.note(&e);
            return;
        }
    };
    if let Some(email) = email {
        // Only an email is stored here. Anything else (a pasted key, for example) is refused, never written.
        if !crate::connect::is_email(email) {
            app.note("that is not an email address; nothing was saved. Keys are entered with /connect NAME and the hidden prompt");
            return;
        }
        match crate::save_account(&p.name, email) {
            Ok(()) => app.note(&format!("saved account {email} for {}", p.name)),
            Err(e) => app.note(&e),
        }
    }
    if !io::stdin().is_terminal() {
        app.note("connect needs a terminal");
        return;
    }
    let outcome: Result<(), String> = match p.access {
        bribey_providers::Access::Subscription => {
            app.note(&format!("starting the {} sign-in in this terminal; finish it there", p.name));
            match suspend(terminal, || crate::cmd_login(&p.name)) {
                Ok(r) => r,
                Err(e) => Err(e.to_string()),
            }
        }
        bribey_providers::Access::Api => {
            app.note(&format!("paste the {} key when asked; it is stored encrypted", p.key_env));
            let args = vec!["set".to_string(), p.key_env.clone()];
            match suspend(terminal, || crate::keys_cmd::cmd(&args)) {
                Ok(r) => r.map(|_| ()),
                Err(e) => Err(e.to_string()),
            }
        }
        bribey_providers::Access::Local => Err("local routes need no sign-in; use /model to load a file".into()),
    };
    match outcome {
        Ok(()) => app.note(&format!("{} done", p.name)),
        Err(e) => app.note(&format!("{}: {e}", p.name)),
    }
    match p.ready() {
        Ok(why) => app.note(&format!("{} is ready: {why}", p.name)),
        Err(why) => app.note(&format!("{} is not ready: {why}", p.name)),
    }
}

// ---- saved conversations -------------------------------------------------------------------------------

fn sessions_dir() -> Option<PathBuf> {
    permission::home().map(|h| h.join("sessions"))
}

fn session_json(app: &App) -> serde_json::Value {
    let messages: Vec<serde_json::Value> = app
        .history
        .iter()
        .map(|m| serde_json::json!({"role": if m.role == Role::User { "user" } else { "assistant" }, "content": m.content}))
        .collect();
    serde_json::json!({
        "title": app.title,
        "route": app.profile.name,
        "model": app.shown,
        "model_id": app.profile.model,
        "model_path": app.profile.model_path,
        "messages": messages,
        "summary": app.summary.to_json(),
        "workspace": app.code.project.canonicalize().ok(),
        "selected": app.open_file,
    })
}

/// Writes the conversation after each answer. The file holds the transcript text, never keys.
fn save_session(app: &mut App) {
    if app.private { return; }
    let Some(dir) = sessions_dir() else {
        app.note("conversation NOT saved: neither BRIBEY_HOME nor HOME is set");
        return;
    };
    let path = app
        .session
        .get_or_insert_with(|| {
            let id = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
            dir.join(format!("{id}.json"))
        })
        .clone();
    if let Err(e) = sessions::write(&path, &session_json(app).to_string()) {
        app.note(&format!("conversation NOT saved: {e}"));
    }
}

fn resume_command(app: &mut App, arg: &str) {
    let (sessions, warning) = sessions_dir().map(|d| sessions::list(&d)).unwrap_or_default();
    if let Some(w) = warning {
        app.note(&format!("saved conversations: {w}"));
    }
    if arg.is_empty() {
        if sessions.is_empty() {
            app.note("no saved conversations yet");
            return;
        }
        app.note("saved conversations (open one with /resume NUMBER):");
        let lines: Vec<String> = sessions
            .iter()
            .enumerate()
            .map(|(i, (_, v))| {
                let title = v["title"].as_str().unwrap_or("(untitled)");
                let route = v["route"].as_str().unwrap_or("?");
                format!("  {:>2}  {}  [{route}]", i + 1, title.chars().take(60).collect::<String>())
            })
            .collect();
        for l in lines {
            app.note(&l);
        }
        return;
    }
    let Some((path, v)) = arg.parse::<usize>().ok().and_then(|n| n.checked_sub(1)).and_then(|i| sessions.get(i)) else {
        app.note("no such number; run /resume to see the list");
        return;
    };
    load_conversation(app, v);
    app.session = Some(path.clone());
    app.note("resumed; new messages continue this conversation");
    restore_route(app, v, Profile::ready);
}

/// Replaces the transcript, history and summary with the saved ones.
fn load_conversation(app: &mut App, v: &serde_json::Value) {
    app.history.clear();
    app.entries.clear();
    // shortcut: a saved file names only its last route; save one per message if mixed-route labels matter.
    let route = v["route"].as_str().unwrap_or("model");
    if let Some(msgs) = v["messages"].as_array() {
        for m in msgs {
            let content = m["content"].as_str().unwrap_or("").to_string();
            if m["role"] == "user" {
                app.history.push(Message { role: Role::User, content: content.clone() });
                app.entries.push(Entry { who: Who::You, text: content });
            } else {
                app.history.push(Message { role: Role::Assistant, content: content.clone() });
                app.entries.push(Entry { who: Who::Reply(route.to_string()), text: content });
            }
        }
    }
    app.open_file = v["workspace"].as_str()
        .filter(|root| app.code.project.canonicalize().is_ok_and(|p| p == std::path::Path::new(root)))
        .and_then(|_| v["selected"].as_str())
        .and_then(|path| bribey_harness::workspace::safe_rel(path).ok());
    app.summary = Summary::from_json(&v["summary"], app.history.len());
    app.title = v["title"].as_str().unwrap_or("").to_string();
    app.scroll_up = 0;
}

/// Puts the conversation back on its saved route, and says where the next message goes if that changes
/// anything. Unlike `use_route`, it keeps the history.
fn restore_route(app: &mut App, v: &serde_json::Value, ready: impl Fn(&Profile) -> Result<String, String>) {
    let before = format!("{} · {}", app.profile.name, app.shown);
    match sessions::saved_route(v, find, local_models, ready) {
        Ok(p) => {
            let same = p.name == app.profile.name && p.model == app.profile.model && p.model_path == app.profile.model_path;
            if !same {
                app.shown = if p.wire == bribey_providers::Wire::Gguf { p.model.clone() } else { shown_model(&p) };
                app.profile = p;
                app.note(&format!("route restored: {before} -> {} · {}; your next message goes there", app.profile.name, app.shown));
            }
            if let Some(saved) = v["model"].as_str().filter(|m| *m != app.shown) {
                app.note(&format!("this conversation used {saved}; the route now reports {}", app.shown));
            }
        }
        Err(why) => app.note(&format!(
            "saved route not restored ({why}). Your next message, with this history, goes to {before}"
        )),
    }
}

// ---- turns ---------------------------------------------------------------------------------------------

fn start_turn(app: &mut App, text: String) {
    let local = navigation::request(&text, app.open_file.as_deref());
    let private = app.private;
    if private && local.is_none() {
        app.note("Private navigation only. Use /open, /read, /find, /search or /close.");
        return;
    }
    if app.title.is_empty() && local.is_none() {
        app.title = text.chars().take(80).map(|c| if c == '\n' { ' ' } else { c }).collect();
    }
    app.entries.push(Entry { who: Who::You, text: text.clone() });
    let (tx, rx) = mpsc::channel();
    let question = text.clone();
    let cancel = Arc::new(AtomicBool::new(false));
    let flag = cancel.clone();
    let (mode, root) = (app.mode, project_dir(app));
    if let Some(request) = local {
        std::thread::spawn(move || {
            let mut approve = |q: &str| {
                let (reply, answer) = mpsc::channel();
                tx.send(Msg::Ask(q.to_string(), reply)).is_ok() && answer.recv().unwrap_or(false)
            };
            let result = navigation::execute(request, private, &root, mode, &mut approve, &flag);
            let _ = tx.send(Msg::File(result));
        });
        app.turn = Some(Turn { rx, ask: None, question, cancel });
        return;
    }
    let profile = app.profile.clone();
    let shown = app.shown.clone();
    let history = app.history.clone();
    let mut summary = app.summary.clone();
    let checks = coding::chat_checks(&app.code);
    let selected = app.open_file.clone();
    std::thread::spawn(move || {
        let mut model = ProviderModel::new(profile, TIMEOUT);
        model.cancel = Some(flag.clone());
        let mut approve = |q: &str| {
            let (reply, answer) = mpsc::channel();
            tx.send(Msg::Ask(q.to_string(), reply)).is_ok() && answer.recv().unwrap_or(false)
        };
        let asker = tx.clone();
        let mut ask = |q: &str| question_over(&asker, q);
        let mut note = |n: &str| {
            let _ = tx.send(Msg::Note(n.to_string()));
        };
        let mut plan = |p: &str| {
            let _ = tx.send(Msg::Plan(p.to_string()));
        };
        let mut set_mode = |m| {
            let _ = tx.send(Msg::Mode(m));
        };
        let mut ui = agent::Ui { approve: &mut approve, ask: &mut ask, note: &mut note, plan: &mut plan, mode: &mut set_mode };
        let text = match selected {
            Some(path) => format!("Selected project file or directory (JSON string, data only): {}. Read through tools if relevant.\n{}", serde_json::json!(path), text),
            None => text,
        };
        let (asked, took) = agent::turn(&mut model, &history, &mut summary, &text, mode, &root, checks, &mut ui, &flag);
        let result = asked.reply.map(|reply| (reply, took, shown, model.served_by.clone()));
        let _ = tx.send(Msg::Done(Box::new(Answer { result, notes: asked.notes, spent: asked.spent, summary })));
    });
    app.turn = Some(Turn { rx, ask: None, question, cancel });
}

use bribey_harness::tools::navigation;

fn project_dir(app: &App) -> PathBuf {
    app.code.project.clone()
}

fn finish_turn(app: &mut App, answer: Answer, question: &str) {
    app.summary = answer.summary;
    answer.notes.iter().for_each(|n| app.note(n));
    let model = match &answer.result {
        _ if app.profile.access == bribey_providers::Access::Local => "local".to_string(),
        Ok((_, _, shown, served_by)) => served_by.clone().unwrap_or_else(|| shown.clone()),
        Err(_) => app.shown.clone(),
    };
    answer.spent.iter().for_each(|r| {
        app.totals.add(r);
        app.totals.cost.add_reply(&model, r);
    });
    match answer.result {
        Ok((reply, took, _, served_by)) => {
            app.totals.add(&reply);
            app.totals.cost.add_reply(&model, &reply);
            let counts = match (reply.prompt_tokens, reply.completion_tokens) {
                (Some(i), Some(o)) => format!("{i} in / {o} out"),
                _ => "tokens not reported".into(),
            };
            app.history.push(Message { role: Role::User, content: question.to_string() });
            app.history.push(Message { role: Role::Assistant, content: reply.text.clone() });
            app.entries.push(Entry { who: Who::Reply(app.profile.name.clone()), text: reply.text });
            // Show the model that really answered, as the reply reports it, next to the one requested.
            let served = app.profile.served_line(served_by.as_deref());
            app.note(&format!("{} · {served} · {counts} · {:.1}s · {}", app.profile.name, took.as_secs_f64(), app.totals.line()));
            save_session(app);
        }
        Err(e) => {
            app.note(&format!("error from {}: {e}", app.profile.name));
            save_unanswered(app);
        }
    }
}

impl App {
    fn new(profile: Profile, shown: String) -> Self {
        App {
            profile,
            shown,
            history: Vec::new(),
            summary: Summary::default(),
            entries: Vec::new(),
            input: String::new(),
            totals: Totals::default(),
            turn: None,
            queue: VecDeque::new(),
            scroll_up: 0,
            quit: false,
            choices: Vec::new(),
            menu: None,
            submitted: Vec::new(),
            browse: None,
            session: None,
            title: String::new(),
            private: false,
            open_file: None,
            code: coding::Coding::default(),
            mode: Mode::default(),
        }
    }

    pub(crate) fn note(&mut self, text: &str) {
        self.entries.push(Entry { who: Who::Note, text: text.to_string() });
    }
}

// ---- drawing -------------------------------------------------------------------------------------------

/// Commands whose names start with what is typed (only while the input begins with "/").
fn matching_commands(input: &str) -> Vec<(&'static str, &'static str)> {
    if !input.starts_with('/') {
        return vec![];
    }
    let typed = input.split(' ').next().unwrap_or("");
    COMMANDS.iter().chain(navigation::COMMANDS).filter(|(name, _)| name.starts_with(typed)).copied().collect()
}

fn draw(f: &mut Frame, app: &App) {
    let area = f.area();
    let matches = matching_commands(&app.input);
    // Like Claude Code: the command list opens directly above the prompt, not in the status line.
    let popup = match app.menu {
        Some(_) => app.choices.len().min(10) as u16 + 1,
        None => matches.len() as u16,
    };
    let prompt = prompt_rows(&app.input, area.width).len().min(8) as u16 + 1;
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Min(1), Constraint::Length(popup), Constraint::Length(prompt), Constraint::Length(1)])
        .split(area);
    draw_transcript(f, app, rows[0]);
    if let Some(row) = app.menu {
        draw_menu(f, &app.choices, row, rows[1]);
    } else if popup > 0 {
        draw_popup(f, &matches, rows[1]);
    }
    draw_prompt(f, app, rows[2]);
    draw_status(f, app, rows[3]);
}

fn draw_popup(f: &mut Frame, matches: &[(&str, &str)], area: Rect) {
    let lines: Vec<Line> = matches
        .iter()
        .take(area.height as usize)
        .map(|(name, what)| {
            Line::from(vec![
                Span::styled(format!("  {name:<12}"), Style::default().add_modifier(Modifier::BOLD)),
                Span::styled(what.to_string(), Style::default().add_modifier(Modifier::DIM)),
            ])
        })
        .collect();
    f.render_widget(Paragraph::new(lines), area);
}

fn draw_menu(f: &mut Frame, choices: &[Choice], row: usize, area: Rect) {
    let height = (area.height as usize).saturating_sub(1).max(1);
    let mut lines: Vec<Line> = choices
        .iter()
        .enumerate()
        .skip(row.saturating_sub(height - 1))
        .take(height)
        .map(|(i, c)| {
            let style = if i == row { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
            Line::styled(format!("  {:>2}  {}", i + 1, c.label), style)
        })
        .collect();
    lines.push(Line::styled("  Enter: switch, new conversation · Tab: switch, keep it · Esc: close", Style::default().add_modifier(Modifier::DIM)));
    f.render_widget(Paragraph::new(lines), area);
}

fn draw_transcript(f: &mut Frame, app: &App, area: Rect) {
    let mut lines: Vec<Line> = Vec::new();
    for e in &app.entries {
        match e.who {
            Who::You => lines.extend(e.text.split('\n').enumerate().map(|(i, l)| {
                let mark = if i == 0 { "> " } else { "  " };
                Line::from(vec![Span::styled(mark, Style::default().add_modifier(Modifier::BOLD)), Span::raw(l.to_string())])
            })),
            Who::Model | Who::Reply(_) => {
                for l in e.text.lines() {
                    lines.push(Line::raw(l.to_string()));
                }
            }
            Who::Note => lines.extend(e.text.lines().map(|l| Line::styled(l.to_string(), Style::default().add_modifier(Modifier::DIM)))),
        }
        lines.push(Line::raw(""));
    }
    let height = area.height as usize;
    // Scrolling counts screen rows, so wrapped lines cannot push the newest text off the bottom.
    let total: usize = lines.iter().map(|l| wrapped_rows(l, area.width as usize)).sum();
    let start = total.saturating_sub(height).saturating_sub(app.scroll_up as usize);
    f.render_widget(Paragraph::new(lines).wrap(Wrap { trim: false }).scroll((start.min(u16::MAX as usize) as u16, 0)), area);
}

/// Screen rows a line takes when wrapped at spaces, as `Paragraph` does.
/// shortcut: counts chars, not display columns; use ratatui's `line_count` once it is stable.
fn wrapped_rows(line: &Line, width: usize) -> usize {
    let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let (width, mut rows, mut used) = (width.max(1), 1, 0);
    for word in text.split_inclusive(' ') {
        let len = word.trim_end().chars().count();
        if used > 0 && used + len > width {
            rows += 1;
            used = 0;
        }
        // A word longer than the row is cut across rows.
        let over = (used + len).saturating_sub(1) / width;
        rows += over;
        used = used + word.chars().count() - over * width;
    }
    rows
}

/// The input as screen rows: split at newlines, then at the width left of the "> " mark.
fn prompt_rows(input: &str, width: u16) -> Vec<String> {
    // One column stays free for the cursor.
    let width = (width as usize).saturating_sub(3).max(1);
    let mut rows = Vec::new();
    for line in input.split('\n') {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            rows.push(String::new());
        }
        rows.extend(chars.chunks(width).map(|c| c.iter().collect::<String>()));
    }
    rows
}

fn draw_prompt(f: &mut Frame, app: &App, area: Rect) {
    let rule = Block::default().borders(Borders::TOP).border_style(Style::default().add_modifier(Modifier::DIM));
    let rows = prompt_rows(&app.input, area.width);
    // The end of a long input stays in view, where the cursor is.
    let skip = rows.len().saturating_sub(area.height.saturating_sub(1) as usize);
    let lines: Vec<Line> = rows
        .iter()
        .enumerate()
        .skip(skip)
        .map(|(i, l)| {
            let mark = if i == 0 { "> " } else { "  " };
            Line::from(vec![Span::styled(mark, Style::default().add_modifier(Modifier::BOLD)), Span::raw(l.clone())])
        })
        .collect();
    f.render_widget(Paragraph::new(lines).block(rule), area);
    let x = area.x + 2 + rows.last().map_or(0, |l| l.chars().count()) as u16;
    let y = area.y + (rows.len() - skip) as u16;
    f.set_cursor_position((x.min(area.x + area.width.saturating_sub(1)), y));
}

fn draw_status(f: &mut Frame, app: &App, area: Rect) {
    let left = format!("{} · {} · {} · {}", app.mode.name(), app.profile.name, app.shown, app.code.project_label());
    let left = if app.private { format!("PRIVATE · local navigation · {}", app.code.project_label()) } else { format!("{left} · {}", app.totals.cost.line()) };
    let right = if app.input.starts_with('/') {
        "Enter runs · Esc clears".to_string()
    } else if app.code.running() {
        "task running… Esc cancels".to_string()
    } else if app.turn.is_some() {
        let queued = if app.queue.is_empty() { String::new() } else { format!(" · {} queued", app.queue.len()) };
        format!("working… Esc interrupts{queued}")
    } else {
        "/ commands · ↑↓ history · Esc clears · Ctrl-C quit".to_string()
    };
    let mut spans = vec![Span::raw(format!(" {left}  ")), Span::styled(right, Style::default().add_modifier(Modifier::DIM))];
    if let Some(ask) = app.turn.as_ref().and_then(|t| t.ask.as_ref()) {
        let label = match ask {
            Reply::Allow(_) => " allow? y/n ",
            Reply::Text(_) => " answer? ",
        };
        spans.insert(0, Span::styled(label, Style::default().add_modifier(Modifier::BOLD)));
    }
    if app.code.reviewing() {
        spans.insert(0, Span::styled(" apply? y/n ", Style::default().add_modifier(Modifier::BOLD)));
    }
    let line = Line::from(spans);
    f.render_widget(Paragraph::new(line), area);
}

#[cfg(test)]
mod resume_tests {
    use super::*;

    fn app(profile: Profile, shown: &str) -> App {
        App {
            profile,
            shown: shown.into(),
            history: vec![Message { role: Role::User, content: "hi".into() }],
            summary: Summary::default(),
            entries: Vec::new(),
            input: String::new(),
            totals: Totals::default(),
            turn: None,
            queue: VecDeque::new(),
            scroll_up: 0,
            quit: false,
            choices: Vec::new(),
            menu: None,
            submitted: Vec::new(),
            browse: None,
            session: None,
            title: String::new(),
            private: false,
            open_file: None,
            code: Default::default(),
            mode: Default::default(),
        }
    }

    #[test]
    fn a_mode_set_by_a_tool_outlives_the_turn_and_an_interrupt() {
        let p = bribey_providers::default_profiles().remove(0);
        let mut a = app(p, "m");
        for interrupted in [false, true] {
            a.mode = Mode::Ask;
            let (tx, rx) = mpsc::channel();
            a.turn = Some(Turn { rx, ask: None, question: "q".into(), cancel: Default::default() });
            tx.send(Msg::Mode(Mode::Plan)).unwrap();
            drop(tx);
            if interrupted {
                interrupt(&mut a);
            } else {
                poll_turn(&mut a);
            }
            assert_eq!(a.mode, Mode::Plan, "interrupted: {interrupted}");
        }
    }

    #[test]
    fn interrupt_cancels_the_pending_model_call() {
        let mut a = app(find("gguf").unwrap(), "current");
        let cancel = Arc::new(AtomicBool::new(false));
        a.turn = Some(Turn { rx: mpsc::channel().1, ask: None, question: "q".into(), cancel: cancel.clone() });
        interrupt(&mut a);
        assert!(cancel.load(Ordering::SeqCst) && a.turn.is_none());
    }

    #[test]
    fn an_interrupted_or_failed_turn_keeps_and_saves_its_task_list() {
        let dir = std::env::temp_dir().join(format!("bribey-plan-{}", std::process::id()));
        let mut a = app(claude(), "fable");
        a.session = Some(dir.join("1.json"));
        // A first turn: nothing was answered yet.
        a.history.clear();
        let resumed = || {
            // Through the listing `/resume` reads: a first turn has no messages and must still be found.
            let saved = sessions::list(&dir).0;
            let mut b = app(claude(), "fable");
            load_conversation(&mut b, &saved[0].1);
            assert!(b.history.is_empty());
            b.summary.todo
        };
        let (tx, rx) = mpsc::channel();
        a.turn = Some(Turn { rx, ask: None, question: "q".into(), cancel: Default::default() });
        // Unread when Esc is pressed.
        tx.send(Msg::Plan("[~] one\n0 of 1 done".into())).unwrap();
        interrupt(&mut a);
        assert_eq!((a.summary.todo.as_str(), resumed().as_str()), ("[~] one\n0 of 1 done", "[~] one\n0 of 1 done"));
        let summary = Summary { todo: "[x] one\n1 of 1 done".into(), ..Default::default() };
        finish_turn(&mut a, Answer { result: Err("down".into()), notes: vec![], spent: vec![], summary }, "q");
        assert_eq!(resumed(), "[x] one\n1 of 1 done");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_tool_question_is_allowed_only_by_an_exact_y() {
        for (typed, allowed) in [("y", true), (" y", false), ("yes", false), ("", false)] {
            let (mut t, mut a) = (term(), app(claude(), "fable"));
            let (tx, rx) = mpsc::channel();
            let (reply, answer) = mpsc::channel();
            tx.send(Msg::Ask("run in the sandbox: ls?".into(), reply)).unwrap();
            a.turn = Some(Turn { rx, ask: None, question: "q".into(), cancel: Default::default() });
            poll_turn(&mut a);
            a.input = typed.into();
            press(&mut t, &mut a, KeyCode::Enter);
            assert_eq!(answer.try_recv(), Ok(allowed), "{typed:?}");
        }
        // Interrupting answers no, whether or not the question was shown yet.
        let mut a = app(claude(), "fable");
        let (tx, rx) = mpsc::channel();
        let (reply, answer) = mpsc::channel();
        tx.send(Msg::Ask("edit a?".into(), reply)).unwrap();
        a.turn = Some(Turn { rx, ask: None, question: "q".into(), cancel: Default::default() });
        drop(tx);
        interrupt(&mut a);
        assert!(answer.recv().is_err());
    }

    #[test]
    fn a_typed_answer_goes_back_to_the_waiting_tool_and_esc_cancels_it() {
        for typed in [Some("use blue"), None] {
            let started = Instant::now();
            let (mut t, mut a) = (term(), app(claude(), "fable"));
            let (tx, rx) = mpsc::channel();
            let cancel = Arc::new(AtomicBool::new(false));
            a.turn = Some(Turn { rx, ask: None, question: "q".into(), cancel: cancel.clone() });
            let dir = std::env::temp_dir().join(format!("bribey-ask-{}", std::process::id()));
            let (root, home) = (dir.join("ws"), dir.join("home"));
            std::fs::create_dir_all(&root).unwrap();
            let worker = std::thread::spawn(move || {
                let mut tools = bribey_harness::tools::ChatTools::new(&root, Mode::Ask, Some(&home)).unwrap();
                let args = serde_json::json!({"question": "which color?"});
                tools.ask_user(&args, &mut |q| question_over(&tx, q), &cancel)
            });
            while a.turn.as_ref().is_some_and(|t| t.ask.is_none()) {
                poll_turn(&mut a);
            }
            match typed {
                Some(text) => {
                    press(&mut t, &mut a, KeyCode::Enter);
                    assert!(a.turn.as_ref().unwrap().ask.is_some(), "empty Enter keeps it open");
                    a.input = text.into();
                    press(&mut t, &mut a, KeyCode::Enter);
                    assert!(a.queue.is_empty(), "the answer is not queued as a message");
                }
                None => press(&mut t, &mut a, KeyCode::Esc),
            }
            assert_eq!(worker.join().unwrap(), typed.map(String::from).ok_or_else(|| "cancelled by user".to_string()));
            eprintln!("ask_user round trip {typed:?}: {:?}", started.elapsed());
            std::fs::remove_dir_all(dir).unwrap();
        }
    }

    #[test]
    fn save_and_resume_keep_the_full_history_and_summary() {
        let dir = std::env::temp_dir().join(format!("bribey-summary-{}", std::process::id()));
        let mut a = app(find("gguf").unwrap(), "current");
        a.session = Some(dir.join("1.json"));
        a.open_file = Some("lib.rs".into());
        let summary = Summary { text: "notes".into(), covered: 2, todo: "[ ] a\n0 of 1 done".into() };
        let reply = bribey_core::Reply { text: "a".into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None };
        a.history.push(Message { role: Role::Assistant, content: "yo".into() });
        let result = Ok((reply, Duration::ZERO, "current".into(), None));
        finish_turn(&mut a, Answer { result, notes: vec!["compacted 2 older messages (summary)".into()], spent: vec![], summary: summary.clone() }, "q");
        assert!(a.entries.iter().any(|e| e.text == "compacted 2 older messages (summary)"));
        assert!(copied(&a).text.contains("gguf: a"));
        let saved: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(dir.join("1.json")).unwrap()).unwrap();
        let mut b = app(find("gguf").unwrap(), "current");
        load_conversation(&mut b, &saved);
        assert_eq!(b.open_file.as_deref(), Some("lib.rs"));
        b.code.project = dir.clone();
        load_conversation(&mut b, &saved);
        assert!(b.open_file.is_none());
        assert_eq!((b.history.len(), &b.history, &b.summary), (4, &a.history, &summary));
        use_route(&mut b, find("gguf").unwrap());
        assert_eq!(b.summary, Summary::default());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn private_ask_rejects_network_routes_before_reading_a_file() {
        let mut a=app(claude(),"demo");
        a.private=true;
        a.open_file=Some("sensitive".into());
        a.profile.access=bribey_providers::Access::Local;
        a.profile.wire=bribey_providers::Wire::OpenAi;
        let before = format!("{:?}", a.history);
        private_ask(&mut a,"analyze selected file");
        assert!(a.turn.is_none());
        assert_eq!(before, format!("{:?}", a.history));
    }

    #[test]
    fn private_plan_rejects_free_text_and_previews_only_the_template() {
        assert!(plan_prompt("debug rust private.txt").is_none());
        assert!(plan_prompt("debug example.org").is_none());
        let mut a = app(claude(), "demo");
        a.private = true;
        a.profile.access = bribey_providers::Access::Api;
        a.profile.wire = bribey_providers::Wire::Anthropic;
        a.profile.url = "https://example.invalid".into();
        a.profile.token_cmd.clear();
        a.open_file = Some("confidential-file".into());
        a.history.push(Message {role:Role::User,content:"sensitive-history".into()});
        private_plan(&mut a, "debug rust");
        let turn = a.turn.as_ref().unwrap();
        let Msg::Ask(preview, answer) = turn.rx.recv_timeout(Duration::from_secs(2)).unwrap() else { panic!("missing preview") };
        assert!(preview.ends_with(&plan_prompt("debug rust").unwrap()));
        assert!(!preview.contains("confidential-file") && !preview.contains("sensitive-history"));
        answer.send(false).unwrap();
        assert!(matches!(turn.rx.recv_timeout(Duration::from_secs(2)), Ok(Msg::Note(msg)) if msg.contains("Nothing sent")));
    }

    #[test]
    fn private_navigation_never_falls_back_to_the_model() {
        let (mut t, mut a) = (term(), app(claude(), "fable"));
        run_command(&mut t, &mut a, "/private on");
        start_turn(&mut a,"sensitive unmatched request".into());
        run_command(&mut t, &mut a, "/task send to a model");
        assert!(a.private && a.turn.is_none() && !a.code.running());
        assert!(a.title.is_empty() && a.session.is_none());
        a.open_file=Some("private.txt".into());
        run_command(&mut t,&mut a,"/private off");
        assert!(!a.private && a.open_file.is_none());
    }

    #[test]
    fn remember_and_forget_are_unknown() {
        let (mut t, mut a) = (term(), app(claude(), "fable"));
        for line in ["/remember likes tabs", "/forget likes-tabs"] {
            run_command(&mut t, &mut a, line);
            assert!(a.entries.last().unwrap().text.starts_with("unknown command"), "{line}");
            assert!(COMMANDS.iter().all(|(c, _)| !line.starts_with(c)));
        }
    }

    #[test]
    fn saved_route_is_restored_with_its_model() {
        let mut saved = default_profiles().into_iter().find(|p| p.access == bribey_providers::Access::Api).unwrap();
        saved.model = "saved-id".into();
        let name = saved.name.clone();
        let mut b = app(find("gguf").unwrap(), "current");
        restore_route(&mut b, &session_json(&app(saved, "saved-id")), |_| Ok(String::new()));
        assert_eq!((b.profile.name.as_str(), b.profile.model.as_str(), b.shown.as_str()), (name.as_str(), "saved-id", "saved-id"));
        assert_eq!(b.history.len(), 1);
        assert!(b.entries.iter().any(|e| e.text.contains("route restored: gguf · current ->")));
    }

    /// A route that cannot be restored keeps the current one and says where the history will go.
    #[test]
    fn unknown_saved_route_keeps_the_current_one() {
        let mut a = app(find("gguf").unwrap(), "current");
        restore_route(&mut a, &serde_json::json!({"route": "no-such-route", "model": "m"}), Profile::ready);
        assert_eq!((a.profile.name.as_str(), a.history.len()), ("gguf", 1));
        assert!(a.entries.last().unwrap().text.contains("goes to gguf · current"));
    }

    #[test]
    fn undo_command_is_routed() {
        let profile = bribey_providers::default_profiles().into_iter().next().unwrap();
        let mut app = app(profile, "m");
        let viewport = ratatui::Viewport::Fixed(Rect::new(0, 0, 80, 24));
        let mut term = Terminal::with_options(CrosstermBackend::new(io::stdout()), ratatui::TerminalOptions { viewport }).unwrap();
        run_command(&mut term, &mut app, "/undo");
        assert!(app.entries.last().unwrap().text.starts_with("usage: /undo"));
    }

    fn term() -> Term {
        let viewport = ratatui::Viewport::Fixed(Rect::new(0, 0, 80, 24));
        Terminal::with_options(CrosstermBackend::new(io::stdout()), ratatui::TerminalOptions { viewport }).unwrap()
    }

    fn press(term: &mut Term, app: &mut App, code: KeyCode) {
        handle_key(term, app, KeyEvent::new(code, KeyModifiers::NONE)).unwrap();
    }

    /// The Claude route lists fixed aliases, so no CLI or network is needed.
    fn claude() -> Profile {
        let p = default_profiles().into_iter().find(|p| p.wire == bribey_providers::Wire::ClaudeCli).unwrap();
        Profile { model: "fable".into(), ..p }
    }

    #[test]
    fn paste_inserts_multi_line_text_without_submitting() {
        let mut a = app(claude(), "fable");
        paste(&mut a, "one\r\ntwo\rthree\u{1b}");
        assert_eq!(a.input, "one\ntwo\nthree");
        assert!(a.turn.is_none() && a.entries.is_empty() && a.submitted.is_empty());
        assert_eq!(prompt_rows(&a.input, 80), ["one", "two", "three"]);
        assert_eq!(prompt_rows("abcd", 5), ["ab", "cd"]);
        a.submitted.push("old".into());
        history_step(&mut a, true);
        assert_eq!(a.input, "one\ntwo\nthree");
        let mut screen = Terminal::new(ratatui::backend::TestBackend::new(20, 8)).unwrap();
        screen.draw(|f| draw(f, &a)).unwrap();
        let text: String = screen.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(["> one", "  two", "  three"].iter().all(|l| text.contains(l)), "{text}");
    }

    #[test]
    fn model_lists_and_switches_by_number_name_and_arrows() {
        let (mut t, mut a) = (term(), app(claude(), "fable"));
        run_command(&mut t, &mut a, "/model");
        assert!(a.entries.last().unwrap().text.starts_with("   1  fable  (current)\n   2  opus\n"));
        assert_eq!(a.menu, Some(0));
        press(&mut t, &mut a, KeyCode::Enter);
        assert_eq!((a.history.len(), a.menu), (1, None), "the current model keeps the conversation");

        run_command(&mut t, &mut a, "/model 2");
        assert_eq!((a.shown.as_str(), a.history.len()), ("opus", 0));
        assert!(a.entries.last().unwrap().text.contains("opus (new conversation)"));

        a.history.push(Message { role: Role::User, content: "hi".into() });
        run_command(&mut t, &mut a, "/models sonnet keep");
        assert_eq!((a.shown.as_str(), a.history.len()), ("sonnet", 1));

        run_command(&mut t, &mut a, "/model");
        press(&mut t, &mut a, KeyCode::Up);
        press(&mut t, &mut a, KeyCode::Tab);
        assert_eq!((a.shown.as_str(), a.history.len()), ("opus", 1));

        run_command(&mut t, &mut a, "/model");
        press(&mut t, &mut a, KeyCode::Char('1'));
        press(&mut t, &mut a, KeyCode::Enter);
        assert_eq!((a.shown.as_str(), a.history.len()), ("fable", 0));

        run_command(&mut t, &mut a, "/model nope");
        assert_eq!(a.shown, "fable");
        assert!(a.entries.last().unwrap().text.starts_with("no model named nope"));
    }

    #[test]
    fn connect_lists_ready_and_not_ready_agents_with_numbers() {
        use crate::connect::Agent;
        use bribey_providers::Access;
        let (mut t, mut a) = (term(), app(claude(), "fable"));
        let model = |id: &str| (id.to_string(), Target::Route(Box::new(Profile { model: id.into(), ..claude() })));
        let agents = vec![
            Agent { access: Access::Api, name: "some-api".into(), models: Err("no key".into()) },
            Agent { access: Access::Subscription, name: "claude".into(), models: Ok(vec![model("fable"), model("opus")]) },
        ];
        crate::connect::show(&mut a, agents);
        let text = a.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.contains("   1  claude · fable  ready  (current)"), "{text}");
        assert!(text.contains("   -  some-api  not ready: no key"), "{text}");
        assert!(text.find("Subscription").unwrap() < text.find("API key").unwrap(), "{text}");
        assert!(matches!(a.choices.last().unwrap().target, Target::Add));
        run_command(&mut t, &mut a, "/model 2");
        assert_eq!(a.shown, "opus");

        // Long reasons wrap; the end of the list must still be on an 80x24 screen.
        let long = || Err("no key: run `bribey key set SOME_VERY_LONG_KEY_NAME` (or export SOME_VERY_LONG_KEY_NAME)".to_string());
        let agents = (0..12).map(|i| Agent { access: Access::Api, name: format!("api-{i}"), models: long() }).collect();
        crate::connect::show(&mut a, agents);
        let mut screen = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        screen.draw(|f| draw(f, &a)).unwrap();
        let text: String = screen.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains("/connect NAME signs one"), "{text}");
    }

    #[test]
    fn mode_is_shown_switched_and_cycled() {
        let (mut t, mut a) = (term(), app(claude(), "fable"));
        run_command(&mut t, &mut a, "/mode");
        let text = a.entries.iter().map(|e| e.text.as_str()).collect::<Vec<_>>().join("\n");
        assert!(text.starts_with("mode: ask") && Mode::ALL.iter().all(|m| text.contains(m.describe())), "{text}");
        run_command(&mut t, &mut a, "/mode plan");
        run_command(&mut t, &mut a, "/mode yolo");
        assert_eq!(a.mode, Mode::Plan);
        press(&mut t, &mut a, KeyCode::BackTab);
        assert_eq!(a.mode, Mode::DontAsk);
        press(&mut t, &mut a, KeyCode::BackTab);
        assert_eq!(a.mode, Mode::Ask);
        press(&mut t, &mut a, KeyCode::BackTab);
        let mut screen = Terminal::new(ratatui::backend::TestBackend::new(80, 24)).unwrap();
        screen.draw(|f| draw(f, &a)).unwrap();
        let text: String = screen.backend().buffer().content().iter().map(|c| c.symbol()).collect();
        assert!(text.contains(" accept-edits · "), "{text}");
    }

    #[test]
    fn copied_text_labels_each_speaker_and_keeps_the_route_of_old_replies() {
        let mut a = app(claude(), "fable");
        load_conversation(&mut a, &serde_json::json!({"route": "old-route", "messages": [{"role": "user", "content": "q"}, {"role": "assistant", "content": "\u{1b}[31ma"}]}));
        a.note("n");
        assert_eq!(copied(&a).text, "You: q\n\nold-route: a\n\nBribey: n");
    }

    #[test]
    fn a_tilde_model_path_is_still_marked_current() {
        let mut p = find("gguf").unwrap();
        p.model_path = "~/models/m.gguf".into();
        assert!(is_current(&app(p, "m.gguf"), &Target::File("/home/u/models/m.gguf".into())));
    }
}
