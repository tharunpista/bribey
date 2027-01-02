//! bribey: terminal front end. Parses commands, picks a provider, and drives the harness.
//! Usage:
//!   bribey [--version] [--help]
//!   bribey chat  [--provider NAME]
//!   bribey ask   [--provider NAME] TEXT
//!   bribey ceo   REQUEST
//!   bribey run   --workspace DIR --goal TEXT --check CMD --allow PATH ...
//!   bribey models [--auto] | login NAME | setup | key set|list|remove | doctor | stats [--ledger FILE]

use std::io::{self, BufRead, Write};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use bribey_core::{Message, Role};
use bribey_providers::{default_profiles, Profile, ProviderModel};

mod agent;
mod ceo_cmd;
mod context;
mod diagnostics;
mod connect;
mod keys_cmd;
mod learned;
mod memory;
mod work;
mod tui;
mod run_cmd;

pub(crate) const TIMEOUT: Duration = Duration::from_secs(600);

pub(crate) fn find(name: &str) -> Result<Profile, String> {
    default_profiles()
        .into_iter()
        .find(|p| p.name == name)
        .ok_or_else(|| format!("unknown provider {name}; run `bribey models`"))
}

/// Running token totals for one chat session. Missing counts are kept as unknown, never added as zero.
#[derive(Default)]
pub(crate) struct Totals {
    fresh_in: u64,
    cached: u64,
    out: u64,
    unreported_replies: u32,
    pub(crate) cost: bribey_harness::cost::Total,
}

impl Totals {
    pub(crate) fn add(&mut self, reply: &bribey_core::Reply) {
        match (reply.prompt_tokens, reply.completion_tokens) {
            (Some(i), Some(o)) => {
                self.fresh_in += i;
                self.out += o;
                self.cached += reply.cached_prompt_tokens.unwrap_or(0);
            }
            _ => self.unreported_replies += 1,
        }
    }

    pub(crate) fn line(&self) -> String {
        let unknown = if self.unreported_replies > 0 { format!(", {} reply(ies) unreported", self.unreported_replies) } else { String::new() };
        format!("session: {} in / {} out / {} cached{unknown} · {}", self.fresh_in, self.out, self.cached, self.cost.line())
    }
}

/// Runs the published installer, the same one as the install line in the README. It verifies the download's
/// checksum and replaces the installed binary only if the new one runs. Nothing is installed if the download fails.
fn cmd_update() -> Result<(), String> {
    let installer = "https://raw.githubusercontent.com/tharunpista/bribey/main/install.sh";
    let fetch = std::process::Command::new("curl")
        .args(["--proto", "=https", "--tlsv1.2", "-fsSL", installer])
        .output()
        .map_err(|e| format!("curl is needed to update: {e}"))?;
    if !fetch.status.success() {
        return Err("could not download the installer; check your connection and try again".into());
    }
    let mut sh = std::process::Command::new("sh")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("sh is needed to run the installer: {e}"))?;
    if let Some(mut stdin) = sh.stdin.take() {
        use std::io::Write;
        stdin.write_all(&fetch.stdout).map_err(|e| e.to_string())?;
    }
    let status = sh.wait().map_err(|e| e.to_string())?;
    if status.success() { Ok(()) } else { Err("the update did not finish; the installed bribey is unchanged".into()) }
}

fn usage_line(p: &Profile, shown_model: &str, reply: &bribey_core::Reply, took: Duration) -> String {
    let counts = match (reply.prompt_tokens, reply.completion_tokens) {
        (Some(i), Some(o)) => format!("{i} in / {o} out"),
        _ => "tokens not reported".into(),
    };
    format!("[{} · {:?} · {} · {counts} · {:.2}s]", p.name, p.access, shown_model, took.as_secs_f64())
}

/// The model that answers. A local server that does not list the configured name answers with what it has loaded.
pub(crate) fn shown_model(p: &Profile) -> String {
    if p.access != bribey_providers::Access::Local {
        return p.model_label().to_string();
    }
    let ids = p.list_models().unwrap_or_default();
    let name = ids.iter().find(|id| **id == p.model).or_else(|| ids.first()).unwrap_or(&p.model);
    name.rsplit('/').next().unwrap_or(name).to_string()
}

fn cmd_models() {
    for p in default_profiles() {
        let mut model = p.model_label().to_string();
        if model != p.model {
            model = "CLI default (not pinned; served model unknown until the reply)".into();
        }
        match p.ready() {
            Ok(why) => println!("{:12} {:14?} {model:22} ready      {why}", p.name, p.access),
            Err(why) => println!("{:12} {:14?} {model:22} not ready  {why}", p.name, p.access),
        }
    }
}

/// Guided sign-in. Subscription routes run the vendor's own login in this terminal, then re-check.
/// API keys stay in the environment: Bribey never writes them to disk.
pub(crate) fn cmd_login(name: &str) -> Result<(), String> {
    login(name, None)
}

/// `email` pre-fills the vendor's sign-in page where the vendor CLI supports it (Claude only).
pub(crate) fn login(name: &str, email: Option<&str>) -> Result<(), String> {
    let p = find(name)?;
    match p.login_command() {
        Some((bin, mut args)) => {
            if let Some(e) = email.filter(|_| p.wire == bribey_providers::Wire::ClaudeCli) {
                args.push(format!("--email={e}"));
            }
            if !std::io::IsTerminal::is_terminal(&io::stdin()) {
                return Err(format!("run `{bin} {}` in a terminal to sign in", args.join(" ")));
            }
            println!("starting `{bin} {}` (follow its prompts)...", args.join(" "));
            let mut command = std::process::Command::new(&bin);
            bribey_providers::scrub_env(&mut command);
            let status = command.args(&args).status().map_err(|e| format!("cannot start {bin}: {e}"))?;
            if !status.success() {
                return Err(format!("`{bin}` did not finish signing in"));
            }
        }
        None if p.access == bribey_providers::Access::Api => {
            println!("API keys live in the encrypted vault (bribey key set NAME) or in environment variables.");
            println!("Set it in your shell, then run `bribey setup`:");
            println!("  export {}=<your key>", p.key_env);
        }
        None if p.access == bribey_providers::Access::Subscription => {
            println!("{} has no automatic sign-in. Do this, then run `bribey login {}` again:", p.name, p.name);
            println!("  {}", p.sign_in_hint());
        }
        None => {
            println!("{} is a local server, not a sign-in. Start it, then run `bribey setup`:", p.name);
            println!("  {}", p.sign_in_hint());
        }
    }
    match p.ready() {
        Ok(why) => println!("[ready] {}: {why}", p.name),
        Err(why) => println!("[not ready] {}: {why}", p.name),
    }
    Ok(())
}

/// Lists every route with its state, its models, and the next step. Probes run concurrently, each with a timeout,
/// so one slow or dead server cannot hold up the others.
fn cmd_setup() -> Result<(), String> {
    let rt = tokio::runtime::Builder::new_multi_thread().enable_all().build().map_err(|e| e.to_string())?;
    rt.block_on(setup_async())
}

async fn setup_async() -> Result<(), String> {
    use tokio::task::JoinSet;
    use std::time::Duration;

    let profiles = default_profiles();
    let mut probes = JoinSet::new();
    for (i, p) in profiles.iter().cloned().enumerate() {
        probes.spawn(async move {
            let job = tokio::task::spawn_blocking(move || (p.ready(), p.list_models()));
            // None means the probe timed out or panicked; the route is then reported as not answering.
            let done = tokio::time::timeout(Duration::from_secs(10), job).await.ok().and_then(|r| r.ok());
            (i, done)
        });
    }
    type Probe = (Result<String, String>, Result<Vec<String>, String>);
    let mut results: Vec<Option<Probe>> = (0..profiles.len()).map(|_| None).collect();
    while let Some(joined) = probes.join_next().await {
        if let Ok((i, done)) = joined {
            results[i] = done;
        }
    }
    let scan = tokio::task::spawn_blocking(find_model_files);

    let mut ready = 0;
    for (p, result) in profiles.iter().zip(results) {
        match result {
            Some((Ok(why), models)) => {
                ready += 1;
                println!("[ready]     {:12} {:14?} {:22} {why}", p.name, p.access, p.model);
                match models {
                    Ok(ids) if !ids.is_empty() => println!("            models: {}", short_names(&ids, 4)),
                    Ok(_) => println!("            models: none listed"),
                    Err(e) => println!("            models: could not list ({e})"),
                }
            }
            Some((Err(why), _)) => {
                println!("[not ready] {:12} {:14?} {:22} {why}", p.name, p.access, p.model);
                println!("            to sign in: {}", p.sign_in_hint());
            }
            None => {
                println!("[not ready] {:12} {:14?} {:22} no answer within 10 s", p.name, p.access, p.model);
                println!("            to sign in: {}", p.sign_in_hint());
            }
        }
    }
    let files = scan.await.map_err(|e| e.to_string())?;
    if !files.is_empty() {
        println!("model files on this machine (not necessarily loaded):");
        for (path, mb) in files.iter().take(8) {
            let name = std::path::Path::new(path).file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_default();
            println!("  {name} ({mb} MB)");
        }
    }
    println!("(sign-in state is checked live; a subscription route is ready only when its CLI reports a signed-in account)");
    println!("{ready} route(s) ready. Pick one with `bribey run --provider NAME` or `/model NAME` in chat.");
    Ok(())
}

fn short_names(ids: &[String], n: usize) -> String {
    ids.iter().take(n).map(|m| m.rsplit('/').next().unwrap_or(m).to_string()).collect::<Vec<_>>().join(", ")
}

/// Finds GGUF model files in the usual download locations. Depth-limited, read-only, and never opens the files.
/// Stores which account a route signs in with. Only the email is written, never a key or token.
pub(crate) fn save_account(route: &str, email: &str) -> Result<(), String> {
    let dir = bribey_providers::keys::config_dir().ok_or("no home folder is set")?;
    std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let path = dir.join("accounts.toml");
    let mut lines: Vec<String> = std::fs::read_to_string(&path)
        .unwrap_or_default()
        .lines()
        .filter(|l| !l.starts_with(&format!("{route} =")))
        .map(String::from)
        .collect();
    lines.push(format!("{route} = \"{email}\""));
    std::fs::write(&path, lines.join("\n") + "\n").map_err(|e| e.to_string())
}

pub(crate) fn find_model_files() -> Vec<(String, u64)> {
    let Some(home) = bribey_providers::keys::user_home() else { return vec![] };
    let roots = [home.join(".cache/huggingface/hub"), home.join("models"), home.join(".unsloth")];
    let mut found = Vec::new();
    for root in roots {
        walk(&root, 0, &mut found);
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.1));
    found
}

fn walk(dir: &std::path::Path, depth: u32, out: &mut Vec<(String, u64)>) {
    if depth > 6 {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let path = e.path();
        if path.is_dir() {
            walk(&path, depth + 1, out);
        } else if path.extension().is_some_and(|x| x == "gguf") {
            // Follow symlinks: Hugging Face cache entries are links to the real blobs.
            let mb = std::fs::metadata(&path).map(|m| m.len() / 1_048_576).unwrap_or(0);
            out.push((path.display().to_string(), mb));
        }
    }
}

/// One question with read-only tools on the current folder. Only the answer goes to stdout.
fn cmd_ask(provider: &str, text: &str) -> Result<(), String> {
    let profile = find(provider)?;
    let mut model = ProviderModel::new(profile.clone(), TIMEOUT);
    let started = Instant::now();
    let dir = std::env::current_dir().map_err(|e| format!("current folder: {e}"))?;
    let user_home = bribey_providers::keys::user_home();
    let intro = || context::intro(&profile, &dir, user_home.as_deref(), memory::home().as_deref());
    let home = bribey_harness::permission::home();
    let asked = agent::ask(&mut model, &profile, &intro, &dir, home.as_deref(), text, &mut |n| eprintln!("{n}"))?;
    let took = started.elapsed();
    let mut reply = asked.reply?;
    println!("{}", reply.text);
    // Every tool step was its own model call; a count one of them did not report makes the sum unknown.
    for r in &asked.spent {
        reply.prompt_tokens = reply.prompt_tokens.zip(r.prompt_tokens).map(|(a, b)| a + b);
        reply.completion_tokens = reply.completion_tokens.zip(r.completion_tokens).map(|(a, b)| a + b);
    }
    eprintln!("{}", usage_line(&profile, &shown_model(&profile), &reply, took));
    eprintln!("{}", profile.served_line(model.served_by.as_deref()));
    Ok(())
}

/// A switch succeeds only when the target profile exists and is ready, so a switch never fails later at ask time.
pub(crate) fn switch_target(name: &str) -> Result<Profile, String> {
    switch_with(name, |p| p.ready())
}

fn switch_with(name: &str, ready: impl Fn(&Profile) -> Result<String, String>) -> Result<Profile, String> {
    if name.is_empty() {
        return Err("usage: /model NAME".into());
    }
    let p = find(name)?;
    ready(&p).map_err(|why| format!("cannot use {}: {why}", p.name))?;
    Ok(p)
}

/// The route an opened session starts on: the local model if it answers, else the first route that is ready.
fn default_route() -> String {
    let profiles = default_profiles();
    profiles
        .iter()
        .find(|p| p.name == "local" && p.ready().is_ok())
        .or_else(|| profiles.iter().find(|p| p.ready().is_ok()))
        .map(|p| p.name.clone())
        .unwrap_or_else(|| "local".into())
}

fn cmd_chat(provider: &str) -> Result<(), String> {
    if io::IsTerminal::is_terminal(&io::stdin()) && io::IsTerminal::is_terminal(&io::stdout()) {
        return tui::run(provider);
    }
    let mut profile = find(provider)?;
    let mut model = ProviderModel::new(profile.clone(), TIMEOUT);
    let mut history: Vec<Message> = Vec::new();
    let mut summary = context::Summary::default();
    let mut shown = shown_model(&profile);
    let mut totals = Totals::default();
    println!("Bribey {} · {} · {}", env!("CARGO_PKG_VERSION"), profile.name, shown);
    if let Some(shell) = bribey_harness::winshell::status() {
        println!("{}", shell.map_or_else(|e| e, String::from));
    }
    println!("type a message; /model NAME switches route, /model lists them, /help for more, /exit to quit");
    let stdin = io::stdin();
    loop {
        print!("bribey> ");
        io::stdout().flush().ok();
        let mut line = String::new();
        if stdin.lock().read_line(&mut line).map_err(|e| e.to_string())? == 0 {
            println!();
            break;
        }
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        match line {
            "/exit" | "/quit" => break,
            "/help" => println!("/model NAME  switch route (refused if not ready); /model lists them\n/clear       start a new conversation\n/mode NAME   ask, accept-edits, plan or dont-ask\n/undo        reverse the last turn's file changes"),
            "/model" => cmd_models(),
            "/undo" => println!("{}", tui::undo_last(&tui::launch_project())),
            l if l == "/mode" || l.starts_with("/mode ") => {
                use bribey_harness::permission::{mode, set_mode, Mode};
                if let Some(wanted) = Mode::parse(l["/mode".len()..].trim()) {
                    set_mode(wanted);
                }
                println!("mode: {}", mode().name());
            }
            "/clear" => {
                history.clear();
                summary = Default::default();
                println!("conversation cleared");
            }
            l if l.starts_with("/model ") => {
                match switch_target(l[7..].trim()) {
                    Ok(p) => {
                        profile = p;
                        model = ProviderModel::new(profile.clone(), TIMEOUT);
                        shown = shown_model(&profile);
                        history.clear();
                        summary = Default::default();
                        println!("provider: {} · {} (conversation cleared)", profile.name, shown);
                    }
                    // A refused switch keeps the current provider and conversation.
                    Err(e) => println!("{e}; still on {}", profile.name),
                }
            }
            l if l.starts_with('/') => println!("unknown command {l}"),
            text => {
                let root = tui::launch_project();
                let mut approve = |q: &str| bribey_harness::Approver::approve(&mut bribey_harness::TerminalApprover, q);
                // End of input counts as a cancel, and so does a pipe: its next line is a message, not an answer.
                let mut ask = |q: &str| {
                    if !std::io::IsTerminal::is_terminal(&io::stdin()) {
                        return None;
                    }
                    print!("{q}\nanswer> ");
                    io::stdout().flush().ok();
                    let mut answer = String::new();
                    (io::stdin().read_line(&mut answer).ok()? > 0).then_some(answer)
                };
                let mut ui = agent::Ui { approve: &mut approve, ask: &mut ask, note: &mut |n| println!("{n}"), plan: &mut |_| {}, work: &mut |_| {}, switched: &mut || None };
                let mode = bribey_harness::permission::mode();
                // Ctrl-C during a check stops the check; anywhere else in line mode it still quits.
                let cancel = run_cmd::cancel_on_ctrl_c();
                cancel.store(false, std::sync::atomic::Ordering::SeqCst);
                let (asked, took) = agent::turn(&mut model, &history, &mut summary, text, mode, &root, tui::detected_checks(&root), &mut ui, &cancel);
                asked.notes.iter().for_each(|n| println!("{n}"));
                let label = if profile.access == bribey_providers::Access::Local { "local".to_string() } else { model.served_by.clone().unwrap_or_else(|| shown.clone()) };
                asked.spent.iter().for_each(|r| {
                    totals.add(r);
                    totals.cost.add_reply(&label, r);
                });
                match asked.reply {
                    Ok(reply) => {
                        println!("{}", reply.text);
                        totals.add(&reply);
                        totals.cost.add_reply(&label, &reply);
                        println!("{}", usage_line(&profile, &shown, &reply, took));
                        println!("{}", profile.served_line(model.served_by.as_deref()));
                        println!("{}", totals.line());
                        history.push(Message { role: Role::User, content: text.to_string() });
                        history.push(Message { role: Role::Assistant, content: reply.text });
                    }
                    Err(e) => println!("error from {}: {e}", profile.name),
                }
            }
        }
    }
    Ok(())
}

fn run(args: &[String]) -> Result<i32, String> {
    match args.first().map(String::as_str) {
        Some("--version" | "-V") => {
            println!("bribey {}", env!("CARGO_PKG_VERSION"));
            return Ok(0);
        }
        Some("--help" | "-h" | "help") => {
            println!("{USAGE}");
            return Ok(0);
        }
        _ => {}
    }
    // `bribey` with no arguments opens the interactive session, like typing `claude`.
    if args.first().map(String::as_str) == Some("key") {
        return keys_cmd::cmd(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("update") {
        return cmd_update().map(|_| 0);
    }
    if args.first().map(String::as_str) == Some("undo") {
        return cmd_undo(&args[1..]).map(|_| 0);
    }
    // `--local` uses no key, so the vault stays locked.
    if args.first().map(String::as_str) == Some("ceo") && (args.iter().any(|a| a == "--local") || ceo_cmd::maintenance(&args[1..])) {
        return ceo_cmd::run(&args[1..]);
    }
    keys_cmd::unlock_if_stored();
    if args.first().map(String::as_str) == Some("ceo") {
        return ceo_cmd::run(&args[1..]);
    }
    if args.is_empty() {
        return tui::run(&default_route()).map(|_| 0);
    }
    if args.first().map(String::as_str) == Some("run") {
        return cmd_run(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("hooks") {
        return cmd_hooks(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("doctor") {
        return diagnostics::doctor().map(|_| 0);
    }
    if args.first().map(String::as_str) == Some("stats") {
        return diagnostics::stats(&args[1..]).map(|_| 0);
    }
    let mut provider = "local".to_string();
    let mut rest: Vec<String> = Vec::new();
    let mut i = 0;
    while i < args.len() {
        if args[i] == "--provider" {
            provider = args.get(i + 1).cloned().ok_or("--provider needs a name")?;
            i += 2;
        } else {
            rest.push(args[i].clone());
            i += 1;
        }
    }
    match rest.first().map(String::as_str) {
        Some("models") if rest.len() == 2 && rest[1] == "--auto" => {
            let c = bribey_providers::auto_lead()?;
            // The choice carries the model it will send; only the configured route says whether the user pinned it.
            let unpinned = c.profile.access == bribey_providers::Access::Subscription && find(&c.profile.name)?.chosen_model().is_none();
            let model = match unpinned {
                true => format!("requests model {} (not pinned; served model unknown until the reply)", c.profile.model),
                false => c.profile.model.clone(),
            };
            println!("CEO: {} · {model}\nwhy: {}", c.profile.name, c.reason);
            if let Some(w) = c.warning {
                println!("warning: {w}");
            }
            Ok(0)
        }
        Some("models") => {
            cmd_models();
            Ok(0)
        }
        Some("login") => match rest.get(1) {
            Some(name) => cmd_login(name).map(|_| 0),
            None => Err("usage: bribey login NAME".into()),
        },
        Some("setup") => cmd_setup().map(|_| 0),
        Some("ask") if rest.len() >= 2 => cmd_ask(&provider, &rest[1..].join(" ")).map(|_| 0),
        Some("chat") => cmd_chat(&provider).map(|_| 0),
        _ => Err(USAGE.into()),
    }
}

const USAGE: &str = "usage:
  bribey                       interactive session (same as chat in a terminal)
  bribey update                download the latest release (checksum checked) and install it
  bribey chat  [--provider NAME]
  bribey ask   [--provider NAME] TEXT
  bribey run   --workspace DIR --goal TEXT --check 'CMD ARGS' [--check ...]
               --allow PATH [--allow ...] [--protect PATH ...] [--apply] [--max-steps N]
               [--allow-new-files] [--allow-read DIR]... [--allow-delete] [--checkpoint NAME] [--patch FILE] [--provider NAME] [--skills DIR]
               [--subagents N]  the model may start up to N read-only subagents, 3 at a time
               [--trace]  one line per model step (no values but a failed check's output) in runs/RUN_ID/trace.jsonl
               [--answer]  the goal is a question: finish with no change is done
               [--interactive]  read the answers to ask from stdin (on by default in a terminal)
  bribey ceo --approve-skill NAME REVIEWER
  bribey ceo --create rust|web|review NAME
  bribey ceo --brief REQUEST | --status | --learn
  bribey ceo [--local] [--allow-unsandboxed-checks] REQUEST
                               the strongest ranked model plans, builds and checks on a copy; writes a patch, not your files
                               a paid model needs ceo_daily_cap_usd in SETTINGS/settings.toml; --local: GGUF only
  bribey undo RUN_ID           restore what an applied run replaced (from the folder holding runs/)
  bribey models [--auto]      --auto: which model the CEO would use, and why (no model call)
  bribey login NAME
  bribey setup
  bribey key set NAME | key list | key remove NAME
  bribey hooks trust [DIR]     review a project's hooks and trust them (terminal only; saved in SETTINGS/hook_trust.toml)
  bribey doctor
  bribey stats [--ledger FILE]
  bribey --version

in the session, type the task; /undo reverses the last turn; /mode [ask|accept-edits|plan|dont-ask] or Shift+Tab sets what runs without asking;
dont-ask allows routine actions and confirms downloads and removals.
rules: SETTINGS/permissions.toml and DIR/.bribey/permissions.toml (a project file may only ask or deny)
memory: saved automatically from chat; notes in SETTINGS/memory/
SETTINGS: $BRIBEY_HOME, else ~/.config/bribey (Linux, macOS) or %APPDATA%\\bribey (Windows)

platform limits (`bribey doctor` shows this machine):
  Linux    shell and checks run under Landlock+seccomp (needs Landlock ABI 3+); without it they are refused
  macOS    shell and checks run under Seatbelt (/usr/bin/sandbox-exec); without it they are refused
  Windows  no sandbox: shell, shell_output, shell_stop are off unless SETTINGS/settings.toml has the line
           windows_shell = \"job-object\" (no file or network confinement); checks need --allow-unsandboxed-checks and run in a
           Job Object (kills the process tree; does not limit files or network); also no 0600: files are only as private as their folder, so keep BRIBEY_HOME inside your
           user profile; subscription
           CLIs must be .exe files on PATH; Ctrl-C does not cancel gracefully
  the in-process llama.cpp and speech-to-text routes are built on Linux only";

fn cmd_undo(args: &[String]) -> Result<(), String> {
    let [id] = args else { return Err("usage: bribey undo RUN_ID".into()) };
    let files = bribey_harness::changes::undo(std::path::Path::new("runs"), id)?;
    match files.is_empty() {
        true => println!("nothing to restore: the files are already as before the run"),
        false => println!("restored: {}", files.join(", ")),
    }
    Ok(())
}

/// The only way trust is granted: the user reads each hook and types yes on a terminal. Exit 2 when still pending.
fn cmd_hooks(args: &[String]) -> Result<i32, String> {
    let dir = match args {
        [sub] if sub == "trust" => ".",
        [sub, dir] if sub == "trust" => dir,
        _ => return Err("usage: bribey hooks trust [DIR]".into()),
    };
    let home = bribey_harness::permission::home().ok_or("no settings folder; set BRIBEY_HOME")?;
    let Some(pending) = bribey_harness::hooks::pending(std::path::Path::new(dir), &home)? else {
        println!("no hooks to trust: this project has none, or they are already trusted");
        return Ok(0);
    };
    println!("project hooks in {dir:?} (they run commands on a copy of the project, in the sandbox):");
    for line in &pending.shown {
        println!("  {line}");
    }
    if !std::io::IsTerminal::is_terminal(&io::stdin()) {
        eprintln!("not trusted: run `bribey hooks trust` in a terminal");
        return Ok(2);
    }
    print!("trust these hooks? type yes: ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut answer = String::new();
    io::stdin().lock().read_line(&mut answer).map_err(|e| e.to_string())?;
    if answer.trim() != "yes" {
        println!("not trusted");
        return Ok(2);
    }
    bribey_harness::hooks::trust(&home, &pending)?;
    println!("trusted");
    Ok(0)
}

/// Split a check string on spaces. No shell: quotes and pipes are not interpreted.
fn cmd_run(args: &[String]) -> Result<i32, String> {
    let mut checkpoint = None;
    let mut r = run_cmd::RunArgs {
        provider: "local".into(),
        workspace: PathBuf::new(),
        goal: String::new(),
        checks: vec![],
        allowed: vec![],
        protected: vec![],
        apply: false,
        allow_new_files: false,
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
    let mut it2 = args.iter();
    while let Some(flag) = it2.next() {
        match flag.as_str() {
            "--provider" => r.provider = it2.next().cloned().ok_or("--provider needs a value")?,
            "--workspace" => r.workspace = PathBuf::from(it2.next().cloned().ok_or("--workspace needs a value")?),
            "--goal" => r.goal = it2.next().cloned().ok_or("--goal needs a value")?,
            "--check" => {
                let s = it2.next().cloned().ok_or("--check needs a value")?;
                r.checks.push(s.split_whitespace().map(String::from).collect());
            }
            "--allow" => r.allowed.push(it2.next().cloned().ok_or("--allow needs a value")?),
            "--protect" => r.protected.push(it2.next().cloned().ok_or("--protect needs a value")?),
            "--apply" => r.apply = true,
            "--trace" => r.trace = true,
            "--answer" => r.answer = true,
            "--interactive" => r.interactive = true,
            "--allow-new-files" => r.allow_new_files = true,
            "--allow-read" => bribey_harness::workspace::allow_read(std::path::Path::new(it2.next().ok_or("--allow-read needs a folder")?))?,
            "--keep-recent" => r.keep_recent = Some(it2.next().and_then(|v| v.parse().ok()).ok_or("--keep-recent needs a number")?),
            "--token-budget" => r.token_budget = Some(it2.next().and_then(|v| v.parse().ok()).ok_or("--token-budget needs a number")?),
            "--time-limit" => r.time_limit = Some(it2.next().and_then(|v| v.parse().ok()).ok_or("--time-limit needs seconds")?),
            "--old-bytes" => r.old_bytes = Some(it2.next().and_then(|v| v.parse().ok()).ok_or("--old-bytes needs a number")?),
            "--allow-delete" => r.allow_delete = true,
            "--subagents" => r.subagents = it2.next().and_then(|v| v.parse().ok()).ok_or("--subagents needs a number")?,
            "--require-sandbox" => r.require_sandbox = true,
            "--allow-unsandboxed-checks" => bribey_harness::verify::allow_unsandboxed(),
            "--checkpoint" => checkpoint = Some(it2.next().cloned().ok_or("--checkpoint needs a name")?),
            "--patch" => r.patch = Some(PathBuf::from(it2.next().cloned().ok_or("--patch needs a file")?)),
            "--max-steps" => r.max_steps = it2.next().and_then(|v| v.parse().ok()).ok_or("--max-steps needs a number")?,
            "--skills" => r.skills_dir = PathBuf::from(it2.next().cloned().ok_or("--skills needs a value")?),
            other => return Err(format!("unknown option {other}\n{USAGE}")),
        }
    }
    if r.workspace.as_os_str().is_empty() || r.goal.is_empty() || (r.allowed.is_empty() && !r.answer) {
        return Err(format!("run needs --workspace, --goal and at least one --allow\n{USAGE}"));
    }
    run_cmd::run(r, checkpoint)
}

fn main() {
    // Other processes cannot read this one's memory (and no core dump holds the passphrase or keys).
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
        Ok(code) => std::process::exit(code),
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    }
}

#[cfg(test)]
mod switch_tests {
    use super::*;

    #[test]
    fn empty_name_is_a_usage_error() {
        assert_eq!(switch_with("", |_| Ok(String::new())).unwrap_err(), "usage: /model NAME");
    }

    #[test]
    fn every_hint_names_a_real_subcommand() {
        fn sources(dir: &std::path::Path, out: &mut String) {
            for path in std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path()) {
                if path.is_dir() && !path.ends_with("target") {
                    sources(&path, out);
                } else if path.extension().is_some_and(|x| x == "rs") {
                    out.push_str(&std::fs::read_to_string(path).unwrap());
                }
            }
        }
        let mut text = String::new();
        sources(&std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join(".."), &mut text);
        assert!(!text.contains(concat!("`", "ceo ")), "the command is `bribey`, not `ceo`");
        for hint in text.split(concat!("`", "bribey ")).skip(1) {
            let word: String = hint.chars().take_while(|c| c.is_ascii_alphabetic() || *c == '-').collect();
            assert!(word.is_empty() || USAGE.contains(&format!("  bribey {word}")), "no subcommand `{word}`");
        }
    }

    #[test]
    fn unknown_name_is_refused() {
        assert!(switch_with("no-such-provider", |_| Ok(String::new())).unwrap_err().contains("unknown"));
    }

    #[test]
    fn unready_provider_is_refused_with_its_reason() {
        let err = switch_with("openai", |_| Err("set OPENAI_API_KEY".into())).unwrap_err();
        assert_eq!(err, "cannot use openai: set OPENAI_API_KEY");
    }

    #[test]
    fn a_local_server_with_several_models_shows_the_chosen_one() {
        use std::io::Read;
        let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut p = find("local").unwrap();
        p.url = format!("http://{}/v1", server.local_addr().unwrap());
        std::thread::spawn(move || {
            for mut c in server.incoming().flatten() {
                let _ = c.read(&mut [0; 2048]);
                let body = r#"{"data":[{"id":"first"},{"id":"dir/second"}]}"#;
                let _ = write!(c, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
            }
        });
        p.model = "dir/second".into();
        assert_eq!(shown_model(&p), "second");
        p.model = "not-listed".into();
        assert_eq!(shown_model(&p), "first");
    }

    #[test]
    fn ready_provider_is_accepted() {
        assert_eq!(switch_with("local", |_| Ok("ok".into())).unwrap().name, "local");
    }
}
