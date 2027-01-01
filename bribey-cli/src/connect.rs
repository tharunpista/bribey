//! `/connect`: Subscription, API key or Local. Menus are drawn here; vendor sign-ins, the hidden key prompt and
//! downloads get the plain terminal through `suspend`.

use std::io::{self, Write};
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bribey_providers::probe::{self, Probe};
use bribey_providers::{Access, Profile, default_profiles, keys, scrub_env};
use crossterm::event::{self, Event, KeyCode, KeyEventKind, KeyModifiers};
use ratatui::style::{Modifier, Style};
use ratatui::text::Line;
use ratatui::widgets::Paragraph;

use crate::tui::{App, Choice, Target, Term, file_name, file_profile, is_current, load_file, local_models, open_menu, suspend, use_route};

enum Picked {
    Item(usize),
    Typed(String),
}

/// A number picks that row; other text filters, and Enter takes the first match, else the text itself.
fn resolve(typed: &str, items: &[String]) -> Option<Picked> {
    if let Ok(n) = typed.parse::<usize>() {
        return n.checked_sub(1).filter(|i| *i < items.len()).map(Picked::Item);
    }
    match matching(typed, items).first() {
        Some(i) => Some(Picked::Item(*i)),
        None => (!typed.is_empty()).then(|| Picked::Typed(typed.to_string())),
    }
}

/// Row numbers that stay on screen for what is typed. Digits are a row number, not a filter.
fn matching(typed: &str, items: &[String]) -> Vec<usize> {
    let want = if typed.parse::<usize>().is_ok() { String::new() } else { typed.to_lowercase() };
    (0..items.len()).filter(|&i| items[i].to_lowercase().contains(&want)).collect()
}

/// A full-screen list (or, with no items, a text question). None when Esc or Ctrl-C cancels.
fn pick(terminal: &mut Term, title: &str, items: &[String]) -> io::Result<Option<Picked>> {
    let (mut typed, mut cursor) = (String::new(), 0usize);
    loop {
        let shown = matching(&typed, items);
        cursor = cursor.min(shown.len().saturating_sub(1));
        terminal.draw(|f| {
            let height = (f.area().height as usize).saturating_sub(4).max(1);
            let mut lines = vec![Line::styled(title.to_string(), Style::default().add_modifier(Modifier::BOLD)), Line::raw("")];
            for (row, &i) in shown.iter().enumerate().skip(cursor.saturating_sub(height - 1)).take(height) {
                let style = if row == cursor { Style::default().add_modifier(Modifier::REVERSED) } else { Style::default() };
                lines.push(Line::styled(format!(" {:>3}  {}", i + 1, items[i]), style));
            }
            lines.push(Line::raw(format!("> {typed}")));
            lines.push(Line::styled("Enter picks · type to filter · Tab uses the typed text · Esc cancels", Style::default().add_modifier(Modifier::DIM)));
            f.render_widget(Paragraph::new(lines), f.area());
        })?;
        let key = match event::read()? {
            Event::Key(key) => key,
            // An email or model id pasted with its trailing newline is still one line.
            Event::Paste(text) => {
                typed.extend(text.chars().filter(|c| !c.is_control()));
                cursor = 0;
                continue;
            }
            _ => continue,
        };
        if key.kind != KeyEventKind::Press {
            continue;
        }
        match key.code {
            KeyCode::Esc => return Ok(None),
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(None),
            KeyCode::Tab if !typed.is_empty() => return Ok(Some(Picked::Typed(typed))),
            KeyCode::Up => cursor = cursor.saturating_sub(1),
            KeyCode::Down => cursor += 1,
            KeyCode::Backspace => {
                typed.pop();
            }
            KeyCode::Char(c) => {
                typed.push(c);
                cursor = 0;
            }
            KeyCode::Enter => {
                // Arrows move the highlight; without them it is on the first match.
                if typed.parse::<usize>().is_err()
                    && let Some(&i) = shown.get(cursor) {
                        return Ok(Some(Picked::Item(i)));
                    }
                if let Some(p) = resolve(&typed, items) {
                    return Ok(Some(p));
                }
            }
            _ => {}
        }
    }
}

fn choose(terminal: &mut Term, title: &str, items: &[String]) -> io::Result<Option<usize>> {
    loop {
        match pick(terminal, title, items)? {
            Some(Picked::Item(i)) => return Ok(Some(i)),
            Some(Picked::Typed(_)) => {}
            None => return Ok(None),
        }
    }
}

fn wait_screen(terminal: &mut Term, text: &str) -> io::Result<()> {
    terminal.draw(|f| f.render_widget(Paragraph::new(text), f.area()))?;
    Ok(())
}

/// One line of `/connect`: a route or a local file, with its models or why it is not ready.
pub(crate) struct Agent {
    pub(crate) access: Access,
    pub(crate) name: String,
    pub(crate) models: Result<Vec<(String, Target)>, String>,
}

/// Every route and local model file. Routes are checked in parallel.
pub(crate) fn agents() -> Vec<Agent> {
    let profiles = default_profiles();
    let mut out: Vec<Agent> = std::thread::scope(|s| {
        let jobs: Vec<_> = profiles
            .iter()
            .filter(|p| p.wire != bribey_providers::Wire::Gguf)
            .map(|p| s.spawn(move || route_agent(p)))
            .collect();
        jobs.into_iter().filter_map(|j| j.join().ok()).collect()
    });
    for path in local_models() {
        let name = file_name(&path);
        let models = file_profile(path.clone()).and_then(|p| p.ready()).map(|_| vec![(name.clone(), Target::File(path))]);
        out.push(Agent { access: Access::Local, name, models });
    }
    out
}

fn route_agent(p: &Profile) -> Agent {
    let models = p.ready().map(|_| {
        // A route without a model list offers the model it is configured with.
        let listed = if p.access == Access::Subscription { p.subscription_models().ok() } else { None };
        let ids = listed.filter(|ids| !ids.is_empty()).unwrap_or_else(|| vec![p.model.clone()]);
        ids.into_iter().map(|id| (id.clone(), Target::Route(Box::new(Profile { model: id, ..p.clone() })))).collect()
    });
    Agent { access: p.access, name: p.name.clone(), models }
}

/// Prints the agents grouped by access type. The numbers are the ones `/model` takes.
pub(crate) fn show(app: &mut App, agents: Vec<Agent>) {
    app.choices.clear();
    // One note, so the list is not double-spaced.
    let mut list = String::new();
    let mut line = |text: String| list += &(text + "\n");
    for (access, title) in [(Access::Subscription, "Subscription"), (Access::Api, "API key"), (Access::Local, "Local")] {
        line(title.into());
        // Ready ones first.
        let mut group: Vec<&Agent> = agents.iter().filter(|a| a.access == access).collect();
        group.sort_by_key(|a| a.models.is_err());
        if group.is_empty() {
            line("   -  none found".into());
        }
        for agent in group {
            match &agent.models {
                Err(why) => line(format!("   -  {}  not ready: {why}", agent.name)),
                Ok(models) => {
                    for (model, target) in models {
                        let what = if matches!(target, Target::File(_)) { model.clone() } else { format!("{} · {model}", agent.name) };
                        let mark = if is_current(app, target) { "  (current)" } else { "" };
                        let label = format!("{what}  ready{mark}");
                        app.choices.push(Choice { name: model.clone(), label: label.clone(), target: target.clone() });
                        line(format!("  {:>2}  {label}", app.choices.len()));
                    }
                }
            }
        }
    }
    let label = "sign in, add an API key or download a model...".to_string();
    app.choices.push(Choice { name: String::new(), label: label.clone(), target: Target::Add });
    line(format!("  {:>2}  {label}", app.choices.len()));
    line("pick: Up/Down + Enter, or /model NUMBER (add keep to keep this conversation); /connect NAME signs one in".into());
    app.note(&list);
    open_menu(app);
}

pub(crate) fn menu(terminal: &mut Term, app: &mut App) -> io::Result<()> {
    let items = ["Subscription", "API key", "Local"].map(String::from);
    match choose(terminal, "Connect a model", &items)? {
        Some(0) => subscription(terminal, app),
        Some(1) => api(terminal, app),
        Some(2) => local(terminal, app),
        _ => Ok(()),
    }
}

pub(crate) fn is_email(s: &str) -> bool {
    // Quotes and backslashes are refused because the address is written into a TOML string.
    s.len() <= 254
        && s.split_once('@').is_some_and(|(a, b)| !a.is_empty() && !b.is_empty())
        && s.chars().all(|c| c.is_ascii_graphic() && c != '"' && c != '\\')
}

fn subscription(terminal: &mut Term, app: &mut App) -> io::Result<()> {
    let routes: Vec<Profile> = default_profiles().into_iter().filter(|p| p.access == Access::Subscription).collect();
    let names: Vec<String> = routes
        .iter()
        .map(|p| if p.unverified || p.login_command().is_none() { format!("{} (no sign-in here yet)", p.name) } else { p.name.clone() })
        .collect();
    let Some(i) = choose(terminal, "Subscription: which vendor?", &names)? else { return Ok(()) };
    let p = routes[i].clone();
    if p.unverified || p.login_command().is_none() {
        app.note(&format!("{}: {}", p.name, p.sign_in_hint()));
        return Ok(());
    }
    let mut question = "Your account email (kept only as a label)".to_string();
    let email = loop {
        match pick(terminal, &question, &[])? {
            Some(Picked::Typed(e)) if is_email(&e) => break e,
            Some(_) => question = "That is not an email address. Your account email".into(),
            None => return Ok(()),
        }
    };
    wait_screen(terminal, "checking sign-in...")?;
    let mut sign_in = true;
    if p.ready().is_ok() {
        // Signing in again replaces the login the vendor's own app uses, so it is asked first.
        let items = ["Keep the current sign-in", "Sign in again"].map(String::from);
        match choose(terminal, &format!("{} is already signed in", p.name), &items)? {
            Some(n) => sign_in = n == 1,
            None => return Ok(()),
        }
    }
    if sign_in
        && let Err(e) = suspend(terminal, || crate::login(&p.name, Some(&email)))? {
            app.note(&e);
            return Ok(());
        }
    wait_screen(terminal, "listing models...")?;
    if let Err(why) = p.ready() {
        app.note(&format!("{} is not ready: {why}", p.name));
        return Ok(());
    }
    if let Err(e) = crate::save_account(&p.name, &email) {
        app.note(&e);
    }
    let note = if p.wire == bribey_providers::Wire::ClaudeCli { "aliases, not checked against your plan" } else { "as the vendor CLI lists them" };
    let (models, title) = match p.subscription_models() {
        Ok(m) => {
            let title = format!("{} models ({note}); or type a model id", p.name);
            (m, title)
        }
        Err(e) => {
            app.note(&e);
            (vec![], format!("{e}. Type a model id"))
        }
    };
    pick_model(terminal, app, p, &title, &models, &models)
}

/// Shows `rows` (one per id) and switches to the picked or typed model.
fn pick_model(terminal: &mut Term, app: &mut App, mut p: Profile, title: &str, ids: &[String], rows: &[String]) -> io::Result<()> {
    let model = match pick(terminal, title, rows)? {
        Some(Picked::Item(i)) => ids[i].clone(),
        Some(Picked::Typed(t)) => t,
        None => return Ok(()),
    };
    if model.starts_with('-') || model.chars().any(char::is_whitespace) && p.access == Access::Api {
        app.note("that is not a model id");
        return Ok(());
    }
    p.model = model;
    use_route(app, p);
    Ok(())
}

fn api(terminal: &mut Term, app: &mut App) -> io::Result<()> {
    let routes: Vec<Profile> = default_profiles().into_iter().filter(|p| p.access == Access::Api).collect();
    let names: Vec<String> = routes
        .iter()
        .map(|p| {
            let state = if p.unverified { "needs setup" } else if keys::available(&p.key_env) { "key stored" } else { "" };
            format!("{:<14} {state}", p.name)
        })
        .collect();
    let Some(i) = choose(terminal, "API key: which provider?", &names)? else { return Ok(()) };
    let p = routes[i].clone();
    if p.unverified || !p.token_cmd.is_empty() {
        app.note(&format!("{}: {}", p.name, p.sign_in_hint()));
        return Ok(());
    }
    let cache_path = keys::home().map(|h| h.join("probes.json"));
    let mut new_key = keys::lookup_secret(&p.key_env).is_none();
    if !new_key {
        let items = ["Use the stored key", "Paste a new key"].map(String::from);
        match choose(terminal, &format!("{}: a key is available", p.name), &items)? {
            Some(n) => new_key = n == 1,
            None => return Ok(()),
        }
    }
    if new_key {
        let args = vec!["set".to_string(), p.key_env.clone()];
        if let Err(e) = suspend(terminal, || crate::keys_cmd::cmd(&args))? {
            app.note(&e);
            return Ok(());
        }
        if std::env::var_os(&p.key_env).is_some() {
            app.note(&format!("{} is also set in your environment, and that value is the one used", p.key_env));
        }
        // Old results belonged to the old key.
        if let Some(path) = &cache_path {
            let mut cache = probe::load(path);
            cache.remove(&probe::key(&p));
            let _ = probe::save(path, &cache);
        }
    }
    wait_screen(terminal, "asking for the model list...")?;
    let (ids, list_error) = match p.list_models() {
        Ok(ids) => (ids, None),
        Err(e) => {
            let e = format!("could not list models: {e}");
            app.note(&format!("{}: {e}", p.name));
            (vec![], Some(e))
        }
    };
    let mut cache = cache_path.as_deref().map(probe::load).unwrap_or_default();
    let known = cache.entry(probe::key(&p)).or_default();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0);
    let todo: Vec<String> = ids.iter().filter(|id| !known.get(*id).is_some_and(|r| r.fresh(now))).cloned().collect();
    if !todo.is_empty() {
        let items = [format!("Check {} model(s): one small request each, which the provider may bill", todo.len()), "Skip the check".into()];
        match choose(terminal, &format!("{}: {} models listed", p.name, ids.len()), &items)? {
            Some(0) => {
                for (id, result) in check(terminal, &p, todo, now)? {
                    known.insert(id, result);
                }
                if let Some(path) = &cache_path
                    && let Err(e) = probe::save(path, &cache) {
                        app.note(&format!("results not cached: {e}"));
                    }
            }
            Some(_) => {}
            None => return Ok(()),
        }
    }
    let known = cache.remove(&probe::key(&p)).unwrap_or_default();
    // Working models first; every listed model stays in the list.
    let mut ids = ids;
    ids.sort_by_key(|id| match known.get(id) {
        Some(r) if r.outcome == probe::Outcome::Works => (0, r.ms),
        Some(_) => (2, 0),
        None => (1, 0),
    });
    let rows: Vec<String> = ids.iter().map(|id| format!("{id}  [{}]", known.get(id).map_or("not checked".into(), Probe::label))).collect();
    let count = |o: fn(&probe::Outcome) -> bool| ids.iter().filter(|id| known.get(*id).is_some_and(|r| o(&r.outcome))).count();
    let mut summary = format!(
        "{}: {} listed, {} work, {} timed out, {} rate limited, {} failed",
        p.name,
        ids.len(),
        count(|o| *o == probe::Outcome::Works),
        count(|o| *o == probe::Outcome::TimedOut),
        count(|o| *o == probe::Outcome::RateLimited),
        count(|o| matches!(o, probe::Outcome::Failed(_))),
    );
    if let Some(e) = list_error {
        summary = format!("{}: {e}", p.name);
    }
    app.note(&summary);
    pick_model(terminal, app, p, &format!("{summary}; or type a model id"), &ids, &rows)
}

/// Probes up to 8 models at a time. Esc stops: requests already sent finish unheard, no new ones start.
fn check(terminal: &mut Term, p: &Profile, ids: Vec<String>, now: u64) -> io::Result<Vec<(String, Probe)>> {
    let total = ids.len();
    let (ids, next, stop) = (Arc::new(ids), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicBool::new(false)));
    let p = Arc::new(Mutex::new(p.clone()));
    let (tx, rx) = mpsc::channel();
    for _ in 0..total.min(8) {
        let (ids, next, stop, tx) = (ids.clone(), next.clone(), stop.clone(), tx.clone());
        let p = p.lock().unwrap_or_else(|e| e.into_inner()).clone();
        std::thread::spawn(move || {
            while !stop.load(Ordering::Relaxed) {
                let Some(id) = ids.get(next.fetch_add(1, Ordering::Relaxed)) else { break };
                let result = probe::probe(&p, id, probe::PROBE_TIMEOUT, now);
                let _ = tx.send((id.clone(), result));
            }
        });
    }
    drop(tx);
    let mut done: Vec<(String, Probe)> = Vec::new();
    loop {
        let last = done.last().map(|(id, r)| format!("{id}: {}", r.label())).unwrap_or_default();
        wait_screen(terminal, &format!("checking models {}/{total} (Esc stops)\n{last}", done.len()))?;
        match rx.recv_timeout(Duration::from_millis(100)) {
            Ok(r) => done.push(r),
            Err(RecvTimeoutError::Disconnected) => break,
            Err(RecvTimeoutError::Timeout) => {}
        }
        if event::poll(Duration::ZERO)? && matches!(event::read()?, Event::Key(k) if k.code == KeyCode::Esc) {
            stop.store(true, Ordering::Relaxed);
            break;
        }
    }
    Ok(done)
}

/// ("model", 2, 3) from "model-00002-of-00003.gguf".
fn shard(name: &str) -> Option<(&str, u32, u32)> {
    let (rest, total) = name.strip_suffix(".gguf")?.rsplit_once("-of-")?;
    let (stem, n) = rest.rsplit_once('-')?;
    let digits = |s: &str| (s.len() == 5 && s.bytes().all(|b| b.is_ascii_digit())).then(|| s.parse().ok()).flatten();
    Some((stem, digits(n)?, digits(total)?))
}

/// Every file of a split model when one shard is named.
fn shard_set(file: &str) -> Vec<String> {
    match shard(file) {
        Some((stem, _, total)) => (1..=total.min(999)).map(|i| format!("{stem}-{i:05}-of-{total:05}.gguf")).collect(),
        None => vec![file.to_string()],
    }
}

/// `owner/name`, with nothing that could read as an option or a path.
fn valid_repo(repo: &str) -> bool {
    let part = |s: &str| !s.is_empty() && !s.starts_with(['-', '.']) && s.chars().all(|c| c.is_ascii_alphanumeric() || "-_.".contains(c));
    repo.split_once('/').is_some_and(|(a, b)| part(a) && part(b))
}

fn valid_file(file: &str) -> bool {
    file.ends_with(".gguf") && !file.starts_with(['-', '/']) && !file.contains("..") && file.chars().all(|c| c.is_ascii_graphic() && c != '*')
}

fn local(terminal: &mut Term, app: &mut App) -> io::Result<()> {
    wait_screen(terminal, "looking for GGUF files...")?;
    let files = local_models();
    let mut rows: Vec<String> = files.iter().map(|f| file_name(f)).collect();
    rows.push("Download from Hugging Face".into());
    let Some(i) = choose(terminal, "Local models on this PC", &rows)? else { return Ok(()) };
    match files.get(i) {
        Some(path) => load_file(app, path.clone()),
        None => match suspend(terminal, download)? {
            Ok(done) => app.note(&done),
            Err(e) => app.note(&e),
        },
    }
    Ok(())
}

fn line(question: &str) -> Result<String, String> {
    print!("{question} ");
    io::stdout().flush().map_err(|e| e.to_string())?;
    let mut s = String::new();
    io::stdin().read_line(&mut s).map_err(|e| e.to_string())?;
    Ok(s.trim().to_string())
}

/// Runs `hf download` with the terminal attached. Any token is the one `hf` already stores; none is passed.
fn hf(args: &[&str]) -> Result<(), String> {
    let mut command = Command::new("hf");
    scrub_env(&mut command);
    let status = command.arg("download").args(args).status().map_err(|e| format!("cannot run `hf` (pip install huggingface_hub): {e}"))?;
    if status.success() { Ok(()) } else { Err("`hf download` failed; see its message above".into()) }
}

fn download() -> Result<String, String> {
    let repo = line("Hugging Face repo (owner/name, empty cancels):")?;
    if !valid_repo(&repo) {
        return Err("download cancelled: not an owner/name repo".into());
    }
    hf(&[&repo, "--include", "*.gguf", "--dry-run", "--format", "human", "--no-truncate"])?;
    let file = line("File to download (exact name from the list, empty cancels):")?;
    if !valid_file(&file) {
        return Err("download cancelled: not a .gguf file name".into());
    }
    let files = shard_set(&file);
    let mut args = vec![repo.as_str()];
    args.extend(files.iter().map(String::as_str));
    let mut preview = args.clone();
    preview.extend(["--dry-run", "--format", "human", "--no-truncate"]);
    hf(&preview)?;
    if line("Type yes to download these files:")? != "yes" {
        return Err("download cancelled".into());
    }
    hf(&args)?;
    Ok(format!("downloaded {file} from {repo}; /connect > Local lists it"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_number_picks_and_text_filters() {
        let items: Vec<String> = ["gpt-4", "gpt-4o", "o3", "llama"].map(String::from).to_vec();
        assert!(matches!(resolve("4", &items), Some(Picked::Item(3))));
        assert!(matches!(resolve("4o", &items), Some(Picked::Item(1))));
        assert!(resolve("9", &items).is_none());
        assert!(matches!(resolve("new-model", &items), Some(Picked::Typed(t)) if t == "new-model"));
        assert_eq!(matching("gpt", &items), [0, 1]);
        assert_eq!(matching("2", &items).len(), 4);
    }

    #[test]
    fn emails_are_checked() {
        assert!(is_email("a@b.co"));
        for bad in ["sk-abc123", "@b", "a@", "a b@c", "a\"@b", "a\\@b"] {
            assert!(!is_email(bad), "{bad}");
        }
    }

    #[test]
    fn naming_one_shard_downloads_the_whole_set() {
        assert_eq!(shard("best-of-5.gguf"), None);
        assert_eq!(shard_set("d/m-00002-of-00002.gguf"), ["d/m-00001-of-00002.gguf", "d/m-00002-of-00002.gguf"]);
        assert_eq!(shard_set("m.gguf"), ["m.gguf"]);
    }

    #[test]
    fn repo_and_file_names_cannot_become_options_or_paths() {
        assert!(valid_repo("unsloth/Qwen-GGUF"));
        for bad in ["--token/x", "a", "a/b/c", "../x", "a/-b", "a b/c"] {
            assert!(!valid_repo(bad), "{bad}");
        }
        assert!(valid_file("sub/m.gguf"));
        for bad in ["-x.gguf", "/etc/m.gguf", "../m.gguf", "*.gguf", "m.bin", ""] {
            assert!(!valid_file(bad), "{bad}");
        }
    }
}
