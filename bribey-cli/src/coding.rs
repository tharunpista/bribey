//! The project folder: `/project`, and the test commands its files name.

use std::path::{Path, PathBuf};

use bribey_harness::workspace;
use serde_json::Value;

use super::App;

fn home() -> Option<PathBuf> {
    bribey_providers::keys::user_home()
}

/// Where chat starts: the launch folder, or the home folder when launched above it.
pub(crate) fn launch_project() -> PathBuf {
    let launch = std::env::current_dir().unwrap_or_else(|_| ".".into());
    usable_project(home(), &launch)
}

pub(super) fn project_label(project: &Path) -> String {
    match home().and_then(|h| project.strip_prefix(h).ok()) {
        Some(rest) => Path::new("~").join(rest).display().to_string(),
        None => project.display().to_string(),
    }
}

/// Tools are off above the home folder and in a drive root, so a launch from there works in the home folder.
fn usable_project(home: Option<PathBuf>, launch: &Path) -> PathBuf {
    match home {
        Some(h) if h.starts_with(launch) => h,
        _ => launch.to_path_buf(),
    }
}

#[cfg(test)]
mod usable_project_tests {
    use super::*;

    #[test]
    fn a_launch_above_home_works_in_home_and_anything_else_is_kept() {
        let home = PathBuf::from("/x/home");
        for launch in ["/x/home", "/x", "/"] {
            assert_eq!(usable_project(Some(home.clone()), Path::new(launch)), home);
        }
        assert_eq!(usable_project(Some(home.clone()), &home.join("code")), home.join("code"));
        assert_eq!(usable_project(None, &home), home);
    }
}

pub(super) fn set_project(app: &mut App, arg: &str) {
    if arg.is_empty() {
        app.note(&format!("project: {}", app.project.display()));
        return;
    }
    let path = match (arg.strip_prefix('~'), home()) {
        (Some(rest), Some(h)) if rest.is_empty() || rest.starts_with('/') => h.join(rest.trim_start_matches('/')),
        _ => PathBuf::from(arg),
    };
    match std::fs::canonicalize(&path) {
        Ok(p) if p.is_dir() => {
            let p = usable_project(home(), &p);
            app.project = p;
            app.note(&format!("project: {}", app.project.display()));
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

/// The test commands the project's own files name.
pub(crate) fn detected_checks(project: &Path) -> Result<Vec<Vec<String>>, String> {
    let read = |name: &str| std::fs::read_to_string(project.join(name)).ok();
    let argv = |words: &[&str]| words.iter().map(|w| w.to_string()).collect::<Vec<_>>();
    let mut list = Vec::new();
    if read("Cargo.toml").is_some() {
        let mut cargo = rustup_env();
        cargo.extend(argv(&["cargo", "test"]));
        list.push(cargo);
    }
    if let Some(text) = read("package.json") {
        let json: Value = serde_json::from_str(&text).map_err(|e| format!("package.json: {e}"))?;
        if json["scripts"]["test"].as_str().is_some_and(|s| !s.contains("no test specified")) {
            list.push(argv(&["npm", "test"]));
        }
    }
    if let Some(text) = read("pyproject.toml") {
        let runner = if text.contains("pytest") { "pytest" } else { "unittest" };
        list.push(argv(&["python3", "-m", runner]));
    }
    if list.is_empty() {
        return Err("no test command found (Cargo.toml, package.json scripts.test, pyproject.toml)".into());
    }
    Ok(list)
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

#[cfg(test)]
mod check_tests {
    use super::*;

    #[test]
    fn checks_come_from_the_project_files_and_the_cargo_one_runs() {
        bribey_harness::verify::allow_unsandboxed();
        let project = std::env::temp_dir().join(format!("bribey-checks-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&project);
        std::fs::create_dir_all(project.join("src")).unwrap();
        std::fs::write(project.join("package.json"), r#"{"scripts":{"test":"echo \"Error: no test specified\""}}"#).unwrap();
        assert!(detected_checks(&project).is_err());
        std::fs::write(project.join("package.json"), r#"{"scripts":{"test":"node t.js"}}"#).unwrap();
        std::fs::write(project.join("pyproject.toml"), "[tool.pytest.ini_options]\n").unwrap();
        let list = detected_checks(&project).unwrap();
        assert_eq!(list, [vec!["npm", "test"], vec!["python3", "-m", "pytest"]]);
        std::fs::remove_file(project.join("package.json")).unwrap();
        std::fs::remove_file(project.join("pyproject.toml")).unwrap();
        std::fs::write(project.join("Cargo.toml"), "[package]\nname = \"p\"\nversion = \"0.1.0\"\nedition = \"2021\"\n").unwrap();
        std::fs::write(project.join("src/lib.rs"), "#[test]\nfn t() {}\n").unwrap();
        // The detected command works under the real check runner (HOME moved to the staged copy).
        let contract = bribey_harness::Contract { checks: detected_checks(&project).unwrap(), ..Default::default() };
        let results = bribey_harness::verify::run_checks(&contract, &project, std::time::Duration::from_secs(60), &Default::default());
        assert!(bribey_harness::verify::checks_pass(&contract, &results), "{}", results[0].output);
        std::fs::remove_dir_all(&project).unwrap();
    }
}
