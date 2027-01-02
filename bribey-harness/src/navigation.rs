//! `open`: an installed app, a web address, a file or a folder, opened the way the desktop opens it.
use super::ChatTools;
use crate::permission::{Action, Risk};
use std::{
    fs,
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
    time::{Duration, Instant},
};

impl ChatTools {
    pub(super) fn open(
        &mut self,
        target: &str,
        approve: &mut dyn FnMut(&str) -> bool,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        crate::desktop::no_secret(target)?;
        if target.contains("://") && !target.starts_with("file://") {
            let url = crate::browser::public_url(target)?;
            return self.launch(
                Action::Web,
                "open",
                url.as_str(),
                url.as_str(),
                false,
                approve,
                cancel,
            );
        }
        let root = self.env.borrow().root.clone();
        if let Some(path) = local_path(target, &root) {
            let path = fs::canonicalize(&path).map_err(|e| format!("{}: {e}", path.display()))?;
            let file = path.to_str().ok_or("the path is not valid text")?;
            // Shown in a window, a protected file could be read back with `desktop`.
            let guarded = match path.strip_prefix(&root) {
                Ok(rel) if !self.policy.may_read(&rel.to_string_lossy()) => {
                    return Err(
                        "permission denied: this file may not be read, so it is not opened".into(),
                    )
                }
                Ok(_) => false,
                Err(_) => crate::workspace::safe_rel(file.trim_start_matches('/')).is_err(),
            };
            return self.launch(
                Action::App,
                "open",
                file,
                file,
                guarded || can_run(&path),
                approve,
                cancel,
            );
        }
        self.permit(
            Action::Search,
            target,
            Risk::Routine,
            "Search installed application names?",
            approve,
            cancel,
        )?;
        let found = apps(target);
        // An exact name wins; otherwise a single match for every word of the request launches.
        let exact: Vec<_> = found
            .iter()
            .filter(|(name, p)| {
                name.eq_ignore_ascii_case(target)
                    || p.file_stem()
                        .is_some_and(|s| s.eq_ignore_ascii_case(target))
            })
            .collect();
        let pick: Vec<_> = if exact.is_empty() {
            found.iter().collect()
        } else {
            exact
        };
        match pick.as_slice() {
            [] => Err(format!("No installed app, file or folder matches {target:?}. Give a full path, an https:// address or other words from the app's name.")),
            [(name, path)] => {
                let file = path.to_str().ok_or("Invalid application path")?;
                self.launch(Action::App, "launch", file, &format!("{name} ({file})"), false, approve, cancel)
            }
            _ => {
                let names: Vec<_> = pick.iter().take(50).map(|(n, p)| format!("{n} ({})", p.file_stem().unwrap_or_default().to_string_lossy())).collect();
                Ok(format!("Nothing was opened: several apps match. Call open again with one exact name or ID, or ask the user.\n{}", names.join("\n")))
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn launch(
        &mut self,
        action: Action,
        verb: &str,
        target: &str,
        shown: &str,
        risky: bool,
        approve: &mut dyn FnMut(&str) -> bool,
        cancel: &AtomicBool,
    ) -> Result<String, String> {
        use std::process::{Command, Stdio};
        if !cfg!(target_os = "linux") {
            return Err("open is not supported yet on this system (only Linux)".into());
        }
        let risk = if risky { Risk::Always } else { Risk::Outside };
        // `permit` cuts the query string of a URL from the log.
        let logged = if action == Action::Web {
            target.to_string()
        } else {
            format!("open {shown}")
        };
        self.permit(
            action,
            &logged,
            risk,
            &format!("Open outside the sandbox: {shown}?"),
            approve,
            cancel,
        )?;
        if cancel.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        if std::env::var_os("DISPLAY").is_none() && std::env::var_os("WAYLAND_DISPLAY").is_none() {
            return Err("No desktop display available in this session.".into());
        }
        let mut child = Command::new("/usr/bin/gio")
            .args([verb, target])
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
        Ok(format!(
            "The desktop was asked to open {shown}. Use desktop to see the window."
        ))
    }
}

/// The path a target names: written as one, or a name that exists in the project. Anything else is an app's name.
fn local_path(target: &str, root: &Path) -> Option<PathBuf> {
    if target.starts_with("file://") {
        return url::Url::parse(target).ok()?.to_file_path().ok();
    }
    if let Some(rest) = target
        .strip_prefix('~')
        .filter(|r| r.is_empty() || r.starts_with('/'))
    {
        return Some(bribey_providers::keys::user_home()?.join(rest.trim_start_matches('/')));
    }
    let path = root.join(target);
    (target.contains('/') || path.exists()).then_some(path)
}

/// Opening these runs, installs or scripts something, so it is confirmed in every mode.
fn can_run(path: &Path) -> bool {
    const KINDS: [&str; 18] = [
        "desktop",
        "sh",
        "run",
        "appimage",
        "jar",
        "exe",
        "msi",
        "bat",
        "deb",
        "rpm",
        "snap",
        "flatpak",
        "flatpakref",
        "flatpakrepo",
        "html",
        "htm",
        "xhtml",
        "svg",
    ];
    let kind = path
        .extension()
        .unwrap_or_default()
        .to_string_lossy()
        .to_lowercase();
    #[cfg(unix)]
    let executable = path.metadata().is_ok_and(|m| {
        m.is_file() && std::os::unix::fs::PermissionsExt::mode(&m.permissions()) & 0o111 != 0
    });
    #[cfg(not(unix))]
    let executable = false;
    executable || KINDS.contains(&kind.as_str())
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
    let words: Vec<String> = query
        .to_lowercase()
        .split_whitespace()
        .map(String::from)
        .collect();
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
            let field = |key: &str| {
                section
                    .lines()
                    .find_map(|l| l.strip_prefix(key))
                    .unwrap_or("")
            };
            let stem = path
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .to_string();
            let haystack = format!(
                "{name} {stem} {} {}",
                field("Keywords="),
                field("GenericName=")
            )
            .to_lowercase();
            if words.iter().all(|w| haystack.contains(w.as_str())) {
                found.push((name.to_owned(), path));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn app_match_uses_every_word_of_the_request() {
    let dir = std::env::temp_dir().join(format!("bribey-apps-{}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    let entry = |file: &str, name: &str, extra: &str| {
        fs::write(
            dir.join(file),
            format!("[Desktop Entry]\nType=Application\nName={name}\n{extra}\n"),
        )
        .unwrap()
    };
    entry(
        "brave-browser.desktop",
        "Brave Web Browser",
        "Keywords=internet;web;",
    );
    entry("firefox.desktop", "Firefox", "GenericName=Web Browser");
    entry("hidden.desktop", "Brave Hidden", "NoDisplay=true");
    let dirs = [dir.clone()];
    let names = |q: &str| {
        apps_in(&dirs, q)
            .into_iter()
            .map(|(n, _)| n)
            .collect::<Vec<_>>()
    };
    assert_eq!(names("brave browser"), ["Brave Web Browser"]);
    assert_eq!(names("web browser"), ["Brave Web Browser", "Firefox"]);
    assert_eq!(names("brave"), ["Brave Web Browser"]);
    assert!(names("brave editor").is_empty());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_target_is_a_path_only_when_written_as_one_or_present() {
    let root = std::env::temp_dir().join(format!("bribey-open-{}", std::process::id()));
    fs::create_dir_all(&root).unwrap();
    fs::write(root.join("notes.txt"), "x").unwrap();
    assert_eq!(local_path("notes.txt", &root), Some(root.join("notes.txt")));
    assert_eq!(local_path("/etc/hosts", &root), Some("/etc/hosts".into()));
    assert_eq!(
        local_path("file:///etc/hosts", &root),
        Some("/etc/hosts".into())
    );
    assert!(local_path("~/x", &root)
        .is_some_and(|p| p.is_absolute() && p.ends_with("x") && !p.starts_with(&root)));
    assert_eq!(local_path("text editor", &root), None);
    assert!(
        can_run(Path::new("/x/a.desktop"))
            && can_run(Path::new("/x/Setup.EXE"))
            && can_run(Path::new("/bin/sh"))
    );
    assert!(!can_run(&root.join("notes.txt")) && !can_run(&root));
    let _ = fs::remove_dir_all(&root);
}
