//! Finds the file a program name runs as. On Windows a bare name is tried with each PATHEXT extension (`claude` is
//! `claude.exe` or `claude.cmd`), and the resolved full path is what gets spawned. Elsewhere nothing changes: the OS
//! already searches PATH for the name as given.

use std::path::{Path, PathBuf};

/// Used when PATHEXT is unset, in the order Windows tries them.
const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// The PATHEXT extensions to try, in order. Empty off Windows, where the name is used as given.
fn extensions(pathext: &str) -> Vec<String> {
    if !cfg!(windows) {
        return Vec::new();
    }
    pathext.split(';').map(str::trim).filter(|e| e.starts_with('.') && e.len() > 1).map(str::to_ascii_lowercase).collect()
}

/// The first file `name` resolves to in `dirs`. On Windows each directory is tried with each extension; a name that
/// already ends in one of them is tried as given. Off Windows the name must be a file as given.
pub fn find_in(name: &str, dirs: &[PathBuf], pathext: &str) -> Option<PathBuf> {
    let exts = extensions(pathext);
    let has_ext = Path::new(name).extension().is_some_and(|e| exts.iter().any(|x| x[1..].eq_ignore_ascii_case(&e.to_string_lossy())));
    let suffixes: Vec<String> = if !cfg!(windows) || has_ext { vec![String::new()] } else { exts };
    dirs.iter().flat_map(|dir| suffixes.iter().map(move |s| dir.join(format!("{name}{s}")))).find(|p| p.is_file())
}

/// The file a program name runs as, from PATH (or the name itself when it contains a path separator).
pub fn resolve(name: &str) -> Option<PathBuf> {
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_string());
    let dirs: Vec<PathBuf> = if name.contains(['/', '\\']) {
        vec![PathBuf::new()]
    } else {
        std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect()).unwrap_or_default()
    };
    find_in(name, &dirs, &pathext)
}

/// The program to hand to `Command::new`. On Windows it is the resolved full path when one exists, else the name.
pub fn spawn_name(name: &str) -> String {
    let found = if cfg!(windows) { resolve(name) } else { None };
    found.map_or_else(|| name.to_string(), |p| p.display().to_string())
}

/// Rewrites a check's argv for this platform. Windows: argv[0] becomes its resolved path, `python3` falls back to
/// `python`, and `sh` must exist (Git for Windows provides sh.exe). Elsewhere the argv is returned unchanged.
pub fn check_argv(argv: &[String]) -> Result<Vec<String>, String> {
    let pathext = std::env::var("PATHEXT").unwrap_or_else(|_| DEFAULT_PATHEXT.to_string());
    let path = std::env::var_os("PATH").map(|p| std::env::split_paths(&p).collect::<Vec<_>>()).unwrap_or_default();
    check_argv_in(argv, &path, &pathext)
}

/// `check_argv` with the search path passed in, so tests need not touch the process environment.
pub fn check_argv_in(argv: &[String], path: &[PathBuf], pathext: &str) -> Result<Vec<String>, String> {
    if !cfg!(windows) {
        return Ok(argv.to_vec());
    }
    let mut out = argv.to_vec();
    let Some(name) = argv.first() else { return Ok(out) };
    let found = |n: &str| find_in(n, path, pathext);
    let program = match name.as_str() {
        "python3" if found("python3").is_none() => "python".to_string(),
        "sh" if found("sh").is_none() => {
            return Err("sh is not on PATH: install Git for Windows, which provides sh.exe, or name another program with /check".into());
        }
        other => other.to_string(),
    };
    if let Some(p) = find_in(&program, path, pathext) {
        out[0] = p.display().to_string();
    } else {
        out[0] = program;
    }
    Ok(out)
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;

    fn scratch(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("bribey-program-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn pathext_finds_cmd_and_exe_shims_but_not_the_bare_script() {
        let dir = scratch("pathext");
        std::fs::write(dir.join("npm"), "#!/bin/sh\n").unwrap();
        std::fs::write(dir.join("npm.cmd"), "@echo off\n").unwrap();
        std::fs::write(dir.join("claude.exe"), "MZ").unwrap();
        let dirs = vec![dir.clone()];
        assert_eq!(find_in("npm", &dirs, DEFAULT_PATHEXT), Some(dir.join("npm.cmd")));
        assert_eq!(find_in("claude", &dirs, DEFAULT_PATHEXT), Some(dir.join("claude.exe")));
        assert_eq!(find_in("codex", &dirs, DEFAULT_PATHEXT), None);
        assert_eq!(find_in("claude.exe", &dirs, DEFAULT_PATHEXT), Some(dir.join("claude.exe")));
    }

    #[test]
    fn pathext_order_decides_between_shims_in_one_directory() {
        let dir = scratch("order");
        std::fs::write(dir.join("tool.cmd"), "").unwrap();
        std::fs::write(dir.join("tool.exe"), "").unwrap();
        // PATHEXT lists .EXE first, so it wins over .CMD.
        assert_eq!(find_in("tool", std::slice::from_ref(&dir), ".EXE;.CMD"), Some(dir.join("tool.exe")));
    }

    #[test]
    fn check_argv_resolves_npm_and_keeps_args() {
        let dir = scratch("check");
        std::fs::write(dir.join("npm.cmd"), "").unwrap();
        let argv: Vec<String> = ["npm", "test", "--", "-q"].iter().map(|s| s.to_string()).collect();
        let out = check_argv_in(&argv, std::slice::from_ref(&dir), DEFAULT_PATHEXT).unwrap();
        assert_eq!(out[0], dir.join("npm.cmd").display().to_string());
        assert_eq!(&out[1..], &argv[1..]);
    }

    #[test]
    fn check_argv_falls_back_from_python3_to_python() {
        let dir = scratch("python");
        std::fs::write(dir.join("python.exe"), "MZ").unwrap();
        let argv: Vec<String> = ["python3", "-m", "pytest"].iter().map(|s| s.to_string()).collect();
        let out = check_argv_in(&argv, std::slice::from_ref(&dir), DEFAULT_PATHEXT).unwrap();
        assert_eq!(out[0], dir.join("python.exe").display().to_string());
        assert_eq!(&out[1..], &argv[1..]);
    }

    #[test]
    fn check_argv_explains_a_missing_sh() {
        let dir = scratch("sh");
        let argv: Vec<String> = ["sh", "-c", "true"].iter().map(|s| s.to_string()).collect();
        let err = check_argv_in(&argv, &[dir], DEFAULT_PATHEXT).unwrap_err();
        assert!(err.contains("Git for Windows"), "{err}");
    }

    #[test]
    fn check_argv_leaves_an_unknown_program_named_as_given() {
        let dir = scratch("unknown");
        let argv: Vec<String> = vec!["cargo".into(), "test".into()];
        let out = check_argv_in(&argv, &[dir], DEFAULT_PATHEXT).unwrap();
        assert_eq!(out, argv);
    }
}
