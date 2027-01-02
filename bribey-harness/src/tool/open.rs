//! `open`: an installed app, a settings panel, a web address, a file or a folder, opened the way the desktop opens it.
//! An app that is already open is brought to the front instead.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{arg, object, Call, Def};
use crate::permission::{Action, Risk};

pub(super) const DEF: Def = Def {
    name: "open",
    description: || "Open anything on the user's computer. target: an app by its name or what it is (calculator, web browser), a settings panel (wifi settings), an https:// address (in the user's own browser), or a file or folder by path or by words from its name (opens with its default app). An app that is already open is brought to the front. If several match you get the list: call again with one exact name from it. To operate what opened, use desktop.",
    schema: || object(json!({"target": {"type": "string", "description": "Name, path or address of one thing, not a sentence"}}), &["target"]),
    read_only: false,
    run,
};

fn run(call: &mut Call, args: &Value) -> Result<String, String> {
    let target = arg(args, "target")?.trim();
    if target.is_empty() {
        return Err("the target is empty: name an app, a file, a folder or an https:// address".into());
    }
    super::desktop::no_secret(target)?;
    if target.contains("://") && !target.starts_with("file://") {
        let url = super::browser::public_url(target)?;
        return launch(call, Action::Web, "open", url.as_str(), url.as_str(), false);
    }
    let root = call.chat.root();
    if let Some(path) = local_path(target, &root) {
        return file(call, &path);
    }
    call.permit(Action::Search, target, Risk::Routine, "Search installed application names?")?;
    let apps = installed();
    let found = matching(&apps, target, &|kind| default_app(kind));
    match found.as_slice() {
        [] => by_name(call, target),
        [app] => start(call, app),
        _ => {
            let names: Vec<_> = found.iter().take(50).map(|a| format!("{} ({})", a.name, a.id)).collect();
            Ok(format!("Nothing was opened: several apps match. Call open again with one exact name or ID, or ask the user.\n{}", names.join("\n")))
        }
    }
}

/// Opens one file or folder with its default program.
fn file(call: &mut Call, path: &Path) -> Result<String, String> {
    let path = fs::canonicalize(path).map_err(|e| format!("{}: {e}", path.display()))?;
    let file = path.to_str().ok_or("the path is not valid text")?;
    // Shown in a window, a protected file could be read back with `desktop`.
    let guarded = match path.strip_prefix(call.chat.root()) {
        Ok(rel) if !call.chat.policy.may_read(&rel.to_string_lossy()) => return Err("permission denied: this file may not be read, so it is not opened".into()),
        Ok(_) => false,
        Err(_) => crate::workspace::safe_rel(file.trim_start_matches('/')).is_err(),
    };
    launch(call, Action::App, "open", file, file, guarded || can_run(&path))
}

/// No app has this name: a folder of the user's home, or a file by words from its name.
fn by_name(call: &mut Call, target: &str) -> Result<String, String> {
    let none = format!("No installed app, file or folder matches {target:?}. Give a full path, an https:// address or other words from the name.");
    let Some(home) = call.chat.search_home.clone() else { return Err(none) };
    let shown = home.to_string_lossy().into_owned();
    call.permit(Action::Read, &shown, Risk::Beyond, &format!("no app is called {target:?}; search file names in {shown}, outside the project?"))?;
    let wanted = words(target).join(" ");
    let folder = fs::read_dir(&home).into_iter().flatten().flatten().find(|e| e.path().is_dir() && e.file_name().to_string_lossy().to_lowercase() == wanted);
    if let Some(folder) = folder {
        return file(call, &folder.path());
    }
    let found = crate::find::home(&home, target, &|p| call.chat.policy.openable(p).is_ok(), call.cancel);
    match found.as_slice() {
        [] => Err(none),
        [one] => file(call, Path::new(one)),
        _ => Ok(format!("Nothing was opened: no app has that name, and several files match. Call open again with one path, or ask the user.\n{}", found.join("\n"))),
    }
}

/// Starts an app, or brings its window to the front when it has one.
fn start(call: &mut Call, app: &App) -> Result<String, String> {
    let shown = format!("{} ({})", app.name, app.path.display());
    #[cfg(target_os = "linux")]
    // With arguments of its own (a settings panel) the running program is told to go there.
    if let (false, Some((x, window, count))) = (app.has_args, running(app)) {
        let more = if count > 1 { format!(" It has {count} windows.") } else { String::new() };
        call.permit(Action::App, &format!("open {shown}"), Risk::Outside, &format!("{} is already open; bring its window to the front?", app.name))?;
        x.raise(window)?;
        return Ok(format!("{} was already open: its window was brought to the front, nothing new was started.{more} Use desktop to read it.", app.name));
    }
    let file = app.path.to_str().ok_or("Invalid application path")?;
    let Some(text) = app.chromium.then(|| with_accessibility(&app.path)).flatten() else {
        return launch(call, Action::App, "launch", file, &shown, false);
    };
    // gio takes no extra arguments for an app, so it gets a copy of the entry that has the argument.
    let dir = call.chat.outputs.as_deref().and_then(Path::parent).ok_or("no Bribey home folder")?.join("launch");
    let copy = dir.join(format!("{}.desktop", app.id));
    fs::create_dir_all(&dir).and_then(|()| fs::write(&copy, text)).map_err(|e| format!("{}: {e}", copy.display()))?;
    launch(call, Action::App, "launch", copy.to_str().ok_or("Invalid application path")?, &shown, false)
}

fn launch(call: &mut Call, action: Action, verb: &str, target: &str, shown: &str, risky: bool) -> Result<String, String> {
    if !cfg!(target_os = "linux") {
        return Err("open is not supported yet on this system (only Linux)".into());
    }
    let risk = if risky { Risk::Always } else { Risk::Outside };
    // `permit` cuts the query string of a URL from the log.
    let logged = if action == Action::Web { target.to_string() } else { format!("open {shown}") };
    call.permit(action, &logged, risk, &format!("Open outside the sandbox: {shown}?"))?;
    if call.cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return Err("No desktop display available in this session.".into());
    }
    let before = windows();
    let mut child = Command::new("/usr/bin/gio")
        .args([verb, target])
        // Chromium and Electron programs then publish their controls, whatever wraps them.
        .env("ACCESSIBILITY_ENABLED", "1")
        .current_dir("/")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| e.to_string())?;
    // gio hands over and ends at once; a failure to find a handler shows in its exit code.
    let until = Instant::now() + Duration::from_secs(3);
    while Instant::now() < until {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) => return Err(format!("the desktop could not open {shown}: no app is set for it, or it failed to start")),
            _ => std::thread::sleep(Duration::from_millis(50)),
        }
    }
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    // A file often opens in a window that is already there.
    let until = Instant::now() + if verb == "launch" { OPEN_TIME } else { OPEN_TIME / 2 };
    while !before.is_empty() && Instant::now() < until && !call.cancel.load(Ordering::SeqCst) {
        // The name only: the title can hold what the user is working on.
        if let Some(new) = windows().into_iter().find(|w| !before.iter().any(|b| b.0 == w.0)) {
            return Ok(format!("Opened {shown}: a window of {} appeared. Use desktop to read and operate it.", new.1));
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    Ok(format!("The desktop was asked to open {shown}. No new window was seen yet: it may still be starting, or it opened in a window that was already there. Use desktop to look."))
}

const OPEN_TIME: Duration = Duration::from_secs(8);

/// Every window's id and program.
#[cfg(target_os = "linux")]
fn windows() -> Vec<(u32, String)> {
    super::x11::X::connect().map(|x| x.windows().into_iter().map(|w| (w.id, w.class[1].clone())).collect()).unwrap_or_default()
}

/// The app's newest window, if it has one that may be brought to the front, and how many there are.
#[cfg(target_os = "linux")]
fn running(app: &App) -> Option<(super::x11::X, u32, usize)> {
    let x = super::x11::X::connect().ok()?;
    let mut ids: Vec<u32> = x.windows().into_iter()
        // Bribey's own browser is not the user's.
        .filter(|w| app.owns(&w.class) && super::desktop::parent_of(w.pid) != Some(std::process::id()))
        .map(|w| w.id)
        .collect();
    Some((x, *ids.last()?, ids.drain(..).count()))
}

#[cfg(not(target_os = "linux"))]
fn windows() -> Vec<(u32, String)> {
    Vec::new()
}

/// One desktop entry.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
#[derive(Debug, Clone, Default)]
struct App {
    name: String,
    /// The entry's file name without `.desktop`.
    id: String,
    path: PathBuf,
    /// Lower-case words to find it by: keywords, generic name, id.
    about: String,
    /// The program in its command, without the folder.
    program: String,
    /// StartupWMClass.
    class: String,
    /// The command has arguments besides the place for files.
    has_args: bool,
    chromium: bool,
}

impl App {
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    /// Whether a window with this WM_CLASS is this app's. Never judged by title, which a document or page can set.
    fn owns(&self, class: &[String; 2]) -> bool {
        [&self.class, &self.id, &self.program].iter().any(|n| !n.is_empty() && class.iter().any(|c| c.eq_ignore_ascii_case(n)))
    }
}

/// The path a target names: written as one, or a name that exists in the project. Anything else is an app's name.
fn local_path(target: &str, root: &Path) -> Option<PathBuf> {
    if target.starts_with("file://") {
        return url::Url::parse(target).ok()?.to_file_path().ok();
    }
    if let Some(rest) = target.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with('/')) {
        return Some(bribey_providers::keys::user_home()?.join(rest.trim_start_matches('/')));
    }
    let path = root.join(target);
    (target.contains('/') || path.exists()).then_some(path)
}

/// Opening these runs, installs or scripts something, so it is confirmed in every mode.
fn can_run(path: &Path) -> bool {
    const KINDS: [&str; 18] = [
        "desktop", "sh", "run", "appimage", "jar", "exe", "msi", "bat", "deb", "rpm", "snap", "flatpak", "flatpakref", "flatpakrepo", "html", "htm", "xhtml", "svg",
    ];
    let kind = path.extension().unwrap_or_default().to_string_lossy().to_lowercase();
    #[cfg(unix)]
    let executable = path.metadata().is_ok_and(|m| m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0);
    #[cfg(not(unix))]
    let executable = false;
    executable || KINDS.contains(&kind.as_str())
}

/// Every installed app and settings panel that this desktop shows; the user's own entry wins over the system's.
fn installed() -> Vec<App> {
    let mut dirs: Vec<PathBuf> = bribey_providers::keys::user_home().map(|h| h.join(".local/share/applications")).into_iter().collect();
    dirs.extend(["/usr/local/share/applications", "/usr/share/applications", "/var/lib/flatpak/exports/share/applications", "/var/lib/snapd/desktop/applications"].map(PathBuf::from));
    apps_in(&dirs, &std::env::var("XDG_CURRENT_DESKTOP").unwrap_or_default())
}

fn apps_in(dirs: &[PathBuf], desktop: &str) -> Vec<App> {
    let mut found: Vec<App> = Vec::new();
    for dir in dirs {
        for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|e| e != "desktop") || !path.metadata().is_ok_and(|m| m.is_file() && m.len() < 262144) {
                continue;
            }
            let id = path.file_stem().unwrap_or_default().to_string_lossy().into_owned();
            if found.iter().any(|a| a.id == id) {
                continue;
            }
            let Some(app) = fs::read_to_string(&path).ok().and_then(|text| parsed(&text, desktop)) else { continue };
            found.push(App { about: format!("{} {id}", app.about).to_lowercase(), chromium: is_chromium(&app.path), id, path, ..app });
        }
    }
    found.sort_by(|a, b| (&a.name, &a.id).cmp(&(&b.name, &b.id)));
    found
}

/// The entry's facts, with the program as its path; None when this desktop does not show it.
fn parsed(text: &str, desktop: &str) -> Option<App> {
    let section = text.split_once("[Desktop Entry]")?.1.split("\n[").next()?;
    let field = |key: &str| section.lines().find_map(|l| l.strip_prefix(key)?.strip_prefix('=')).unwrap_or("").trim();
    let here = |key: &str| field(key).split(';').any(|d| !d.is_empty() && desktop.split(':').any(|have| have == d));
    if field("Type") != "Application" || field("Hidden") == "true" || here("NotShowIn") || (!field("OnlyShowIn").is_empty() && !here("OnlyShowIn")) {
        return None;
    }
    let command = shlex::split(field("Exec")).unwrap_or_default();
    // `env A=b program`
    let command: Vec<&String> = command.iter().skip_while(|w| *w == "env" || w.contains('=')).collect();
    let program = PathBuf::from(command.first()?);
    let name = program.file_name()?.to_string_lossy().into_owned();
    // Flatpak's own arguments name the app.
    let has_args = name != "flatpak" && command.iter().skip(1).any(|w| !w.starts_with(['%', '-', '@']));
    let panel = has_args && (name == "gnome-control-center" || (name == "systemsettings" && desktop.contains("KDE")));
    // A settings panel is hidden from menus and found only by a search like this one.
    if (field("NoDisplay") == "true" && !panel) || (name == "systemsettings" && has_args && !panel) || field("Name").is_empty() {
        return None;
    }
    Some(App {
        name: field("Name").into(),
        about: format!("{} {} {}", field("Keywords"), field("GenericName"), if panel { "settings panel" } else { "" }),
        class: field("StartupWMClass").into(),
        program: name,
        path: program,
        has_args,
        ..App::default()
    })
}

/// Words that name no app: "open the calculator app please".
fn words(target: &str) -> Vec<String> {
    const FILLER: [&str; 13] = ["the", "a", "an", "my", "app", "application", "program", "please", "open", "launch", "start", "folder", "panel"];
    target.to_lowercase().split_whitespace().filter(|w| !FILLER.contains(w)).map(String::from).collect()
}

/// The apps `target` means: by exact name or id, else by what it is ("web browser"), else by all its words in the
/// name, else by all of them in the name, keywords and generic name.
fn matching(apps: &[App], target: &str, default: &dyn Fn(&str) -> Option<String>) -> Vec<App> {
    const KINDS: [(&str, &str); 14] = [
        ("browser", "x-scheme-handler/https"), ("web browser", "x-scheme-handler/https"), ("internet", "x-scheme-handler/https"), ("email", "x-scheme-handler/mailto"),
        ("mail", "x-scheme-handler/mailto"), ("text editor", "text/plain"), ("editor", "text/plain"), ("file manager", "inode/directory"), ("file browser", "inode/directory"),
        ("video player", "video/mp4"), ("music player", "audio/mpeg"), ("image viewer", "image/png"), ("photo viewer", "image/png"), ("pdf viewer", "application/pdf"),
    ];
    let words = words(target);
    if words.is_empty() {
        return Vec::new();
    }
    // "wifi" and "Wi-Fi" are one name.
    let squash = |s: &str| s.to_lowercase().chars().filter(|c| c.is_alphanumeric()).collect::<String>();
    let all = words.join(" ");
    let pick = |test: &dyn Fn(&App) -> bool| apps.iter().filter(|a| test(a)).cloned().collect::<Vec<_>>();
    let exact = pick(&|a| a.id.eq_ignore_ascii_case(target) || a.name.eq_ignore_ascii_case(target));
    if !exact.is_empty() {
        return exact;
    }
    if let Some(id) = KINDS.iter().find(|k| k.0 == all).and_then(|k| default(k.1)) {
        let found = pick(&|a| a.id == id);
        if !found.is_empty() {
            return found;
        }
    }
    let panel = words.len() > 1 && words.iter().any(|w| w == "settings");
    let bare: String = squash(&words.iter().filter(|w| !panel || *w != "settings").cloned().collect::<String>());
    let tests: [&dyn Fn(&App) -> bool; 3] = [
        &|a| !bare.is_empty() && squash(&a.name) == bare && (!panel || a.about.contains("settings panel")),
        &|a| words.iter().all(|w| a.name.to_lowercase().contains(w.as_str())),
        &|a| words.iter().all(|w| a.name.to_lowercase().contains(w.as_str()) || a.about.contains(w.as_str())),
    ];
    tests.iter().map(|t| pick(*t)).find(|found| !found.is_empty()).unwrap_or_default()
}

/// The id of the app the user has set for a type.
fn default_app(kind: &str) -> Option<String> {
    let out = Command::new("xdg-mime").args(["query", "default", kind]).stderr(Stdio::null()).output().ok()?;
    Some(String::from_utf8(out.stdout).ok()?.trim().strip_suffix(".desktop")?.to_string())
}

/// Whether a program is built on Chromium (browsers, Electron apps), by the files that lie next to it.
// shortcut: not seen inside an AppImage or Flatpak; those get only the environment variable set in `launch`.
fn is_chromium(program: &Path) -> bool {
    const MARK: &str = "chrome_100_percent.pak";
    fn below(dir: &Path, depth: usize) -> bool {
        dir.join(MARK).is_file() || (depth > 0 && fs::read_dir(dir).into_iter().flatten().flatten().any(|e| e.file_type().is_ok_and(|t| t.is_dir()) && below(&e.path(), depth - 1)))
    }
    let path = std::env::var_os("PATH").unwrap_or_default();
    let Some(file) = std::env::split_paths(&path).map(|d| d.join(program)).find(|p| p.is_file()) else { return false };
    if let Ok(snap) = file.strip_prefix("/snap/bin") {
        let name = snap.to_string_lossy();
        return below(&Path::new("/snap").join(name.split('.').next().unwrap_or_default()).join("current"), 4);
    }
    fs::canonicalize(file).is_ok_and(|f| f.parent().is_some_and(|d| d.join(MARK).is_file()))
}

/// The entry with the argument that makes Chromium publish its controls, before the place for files.
fn with_accessibility(entry: &Path) -> Option<String> {
    let text = fs::read_to_string(entry).ok()?;
    let lines = text.lines().map(|line| match line.strip_prefix("Exec=") {
        Some(command) => {
            let at = [" %", " @@"].iter().filter_map(|m| command.find(m)).min().unwrap_or(command.len());
            format!("Exec={} --force-renderer-accessibility{}", &command[..at], &command[at..])
        }
        // The program itself would be asked over D-Bus, without the argument.
        None if line.starts_with("DBusActivatable=") => String::new(),
        None => line.to_string(),
    });
    Some(lines.collect::<Vec<_>>().join("\n") + "\n")
}

#[cfg(test)]
fn entries(name: &str, files: &[(&str, &str)]) -> (PathBuf, Vec<App>) {
    let dir = std::env::temp_dir().join(format!("bribey-apps-{name}-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    for (file, text) in files {
        fs::write(dir.join(format!("{file}.desktop")), format!("[Desktop Entry]\nType=Application\n{text}\n[Desktop Action new]\nName=New\nExec=x --new")).unwrap();
    }
    let apps = apps_in(std::slice::from_ref(&dir), "ubuntu:GNOME");
    (dir, apps)
}

#[test]
fn a_request_finds_the_app_by_name_kind_or_keywords() {
    let (dir, apps) = entries("match", &[
        ("brave-browser", "Name=Brave Web Browser\nExec=brave %U\nKeywords=internet;web;"),
        ("firefox", "Name=Firefox\nExec=firefox %u\nGenericName=Web Browser"),
        ("hidden", "Name=Brave Hidden\nExec=x\nNoDisplay=true"),
        ("kde", "Name=KDE Calculator\nExec=x\nOnlyShowIn=KDE;"),
        ("calc", "Name=Calculator\nExec=gnome-calculator"),
        ("gnome-wifi-panel", "Name=Wi-Fi\nExec=gnome-control-center wifi\nNoDisplay=true\nOnlyShowIn=GNOME;Unity;\nKeywords=Network;Wifi;"),
        ("gnome-network-panel", "Name=Network\nExec=gnome-control-center network\nNoDisplay=true\nKeywords=Wifi;LAN;"),
        ("settings", "Name=Settings\nExec=gnome-control-center\nKeywords=Preferences;"),
    ]);
    let names = |q: &str| matching(&apps, q, &|kind| (kind == "x-scheme-handler/https").then(|| "firefox".into())).into_iter().map(|a| a.name).collect::<Vec<_>>();
    for (request, want) in [
        ("brave browser", "Brave Web Browser"), ("brave", "Brave Web Browser"), ("the web browser", "Firefox"), ("open the calculator app", "Calculator"), ("wifi settings", "Wi-Fi"),
        ("wifi", "Wi-Fi"), ("settings", "Settings"), ("lan settings", "Network"), ("firefox", "Firefox"),
    ] {
        assert_eq!(names(request), [want], "{request}");
    }
    assert!(names("brave editor").is_empty() && names("the app").is_empty());
    let app = |id: &str| apps.iter().find(|a| a.id == id).unwrap();
    assert!(app("gnome-wifi-panel").has_args && !app("brave-browser").has_args && !app("settings").has_args);
    assert!(app("calc").owns(&["gnome-calculator".into(), "Gnome-calculator".into()]) && !app("calc").owns(&["x".into(), "Calculator notes".into()]));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_chromium_entry_is_started_with_its_controls_published() {
    let (dir, _) = entries("flag", &[("a", "Name=A\nDBusActivatable=true\nExec=/opt/a/a --x %U"), ("b", "Name=B\nExec=b")]);
    let a = with_accessibility(&dir.join("a.desktop")).unwrap();
    assert!(a.contains("Exec=/opt/a/a --x --force-renderer-accessibility %U\n") && !a.contains("DBusActivatable"), "{a}");
    assert!(with_accessibility(&dir.join("b.desktop")).unwrap().contains("Exec=b --force-renderer-accessibility\n"));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_target_is_a_path_only_when_written_as_one_or_present() {
    let root = std::env::temp_dir().join(format!("bribey-open-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("notes.txt"), "x").unwrap();
    assert_eq!(local_path("notes.txt", &root), Some(root.join("notes.txt")));
    assert_eq!(local_path("/etc/hosts", &root), Some("/etc/hosts".into()));
    assert_eq!(local_path("file:///etc/hosts", &root), Some("/etc/hosts".into()));
    assert!(local_path("~/x", &root).is_some_and(|p| p.is_absolute() && p.ends_with("x") && !p.starts_with(&root)));
    assert_eq!(local_path("text editor", &root), None);
    assert!(can_run(Path::new("/x/a.desktop")) && can_run(Path::new("/x/Setup.EXE")) && can_run(Path::new("/bin/sh")));
    assert!(!can_run(&root.join("notes.txt")) && !can_run(&root));
    let _ = fs::remove_dir_all(&root);
}
