//! Staged workspace: the model only ever sees and edits a copy. Paths are checked; secrets and build output are skipped.

use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Mutex;

/// relative path (forward slashes) -> sha256 hex
pub type Snapshot = BTreeMap<String, String>;

/// Snapshot value of a symlink. Its key is `symlink:<path>`, which is never in an editable scope, so a candidate
/// whose checks left a symlink behind is not accepted.
pub(crate) const SYMLINK: &str = "symlink";

const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules", "__pycache__", ".pytest_cache", ".mypy_cache"];

/// Applies to files and directories alike, at every depth: a secret directory is never walked, read or copied.
pub fn is_secret_name(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    n == ".env"
        || n.starts_with(".env.")
        || n.ends_with(".pem")
        || n.ends_with(".key")
        || n.starts_with("id_rsa")
        || n.starts_with("id_ed25519")
        || n.starts_with("id_ecdsa")
        || n.contains("secret")
        || n.contains("credential")
        || matches!(n.as_str(), "hook_trust.toml" | ".ssh" | ".aws" | ".gnupg" | ".kube" | ".docker" | ".netrc")
}

/// For rules that refuse: macOS and Windows file systems ignore case, so there `Tests` must match `tests`.
pub(crate) fn fold_case(s: &str) -> std::borrow::Cow<'_, str> {
    if cfg!(target_os = "linux") { s.into() } else { s.to_lowercase().into() }
}

/// Spellings Windows resolves to another name: trailing dot or space, an NTFS stream, an 8.3 short name.
fn windows_alias(name: &str) -> bool {
    name.ends_with(['.', ' ']) || name.contains(':') || name.split('~').skip(1).any(|t| t.starts_with(|c: char| c.is_ascii_digit()))
}

/// Folders the user opened with `--allow-read`. Process-wide, like `verify::allow_unsandboxed`.
static READ_ROOTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Only for the user's explicit `--allow-read DIR`: read, list, grep and glob may open it; nothing may change it.
pub fn allow_read(dir: &Path) -> Result<(), String> {
    let full = fs::canonicalize(dir).map_err(|e| format!("--allow-read {}: {e}", dir.display()))?;
    if !full.is_dir() || full.components().any(|c| is_secret_name(&c.as_os_str().to_string_lossy())) {
        return Err(format!("--allow-read {}: not a folder that may be opened", dir.display()));
    }
    READ_ROOTS.lock().unwrap_or_else(|p| p.into_inner()).push(full);
    Ok(())
}

pub fn read_roots() -> Vec<PathBuf> {
    READ_ROOTS.lock().unwrap_or_else(|p| p.into_inner()).clone()
}

fn outside(path: &str) -> String {
    format!(
        "PATH_OUTSIDE_PROJECT: tools only open paths inside the project, and this one is absolute or escapes it; refused {path:?}. Next: give a path relative to \
         the project root; for a file elsewhere, copy the files into the project, or ask the user to run with --allow-read DIR"
    )
}

/// Why this path component may never be opened. `first`: it is the top one.
fn refused_part(s: &str, first: bool, path: &str) -> Result<(), String> {
    // macOS and Windows file systems ignore case, so `.GIT` is `.git` there.
    let same = |name: &str| if cfg!(target_os = "linux") { s == name } else { s.eq_ignore_ascii_case(name) };
    if is_secret_name(s) {
        return Err(format!(
            "PATH_SECRET: secret files are never opened (not allowed); refused {path:?}. Next: continue without it, or ask \
             the user to put the non-secret values you need in an ordinary project file"
        ));
    }
    // Top-level `runs` is the ledger folder: never staged, so never editable either.
    if SKIP_DIRS.iter().any(|d| same(d)) || (first && same("runs")) || (cfg!(windows) && windows_alias(s)) {
        return Err(format!(
            "PATH_SKIPPED: version-control, build and run folders are never opened (not allowed); refused {path:?}. \
             Next: use the source file instead"
        ));
    }
    Ok(())
}

/// An absolute path the user opened, as (allowed folder, path below it; empty for the folder itself). Symlinks are
/// resolved first, so one that leaves the allowed folders is refused. None for a relative path.
pub(crate) fn external(path: &str) -> Option<Result<(PathBuf, String), String>> {
    let p = Path::new(path);
    if !p.is_absolute() {
        return None;
    }
    let roots = read_roots();
    let find = || {
        let full = match fs::canonicalize(p) {
            Ok(full) => full,
            Err(e) if e.kind() == io::ErrorKind::NotFound && roots.iter().any(|r| p.starts_with(r)) && !path.contains("..") => {
                return Err(format!("PATH_NOT_FOUND: no such file; refused {path:?}. Next: list its parent folder"));
            }
            Err(_) => return Err(outside(path)),
        };
        let root = roots.iter().find(|r| full.starts_with(r)).ok_or_else(|| outside(path))?;
        let mut parts = Vec::new();
        for c in full.strip_prefix(root).map_err(|_| outside(path))?.components() {
            let s = c.as_os_str().to_string_lossy().to_string();
            refused_part(&s, parts.is_empty(), path)?;
            parts.push(s);
        }
        Ok((root.clone(), parts.join("/")))
    };
    Some(find())
}

/// The path a name means: `~/` and relative names expanded and `..` folded, by text alone.
pub(crate) fn spelled(root: &Path, path: &str) -> PathBuf {
    let home = bribey_providers::keys::user_home();
    let path = match (path.strip_prefix('~').filter(|r| r.is_empty() || r.starts_with('/')), home) {
        (Some(rest), Some(home)) => home.join(rest.trim_start_matches('/')),
        _ => root.join(path),
    };
    let mut out = PathBuf::new();
    for part in path.components() {
        match part {
            Component::ParentDir => drop(out.pop()),
            Component::CurDir => {}
            other => out.push(other),
        }
    }
    out
}

/// `path` with the symlinks of its existing part followed.
pub(crate) fn real(path: &Path) -> PathBuf {
    let found = path.ancestors().find_map(|a| Some((a, fs::canonicalize(a).ok()?)));
    // Joining an empty rest would add a trailing slash, which rules would not match.
    let joined = found.and_then(|(a, real)| {
        let rest = path.strip_prefix(a).ok()?;
        Some(if rest.as_os_str().is_empty() { real } else { real.join(rest) })
    });
    joined.unwrap_or_else(|| path.to_path_buf())
}

/// Passwords, keys, browser profiles, Bribey's own settings and the kernel's view of processes.
pub(crate) fn credential(full: &Path) -> bool {
    const HOME: [&str; 22] = [
        ".ssh", ".gnupg", ".aws", ".kube", ".docker", ".netrc", ".password-store", ".local/share/keyrings", ".mozilla", ".config/google-chrome",
        ".config/chromium", ".config/BraveSoftware", ".config/microsoft-edge", ".config/gh", ".config/gcloud", ".config/bribey", ".codex", ".npmrc",
        ".pypirc", ".bash_history", "snap", ".var/app",
    ];
    let home = bribey_providers::keys::user_home().map(|h| real(&h));
    let settings = [crate::permission::home(), bribey_providers::keys::config_dir()];
    ["/proc", "/sys", "/dev"].iter().any(|p| full.starts_with(p))
        || settings.into_iter().flatten().any(|s| full.starts_with(real(&s)))
        || home.is_some_and(|h| HOME.iter().any(|p| full.starts_with(h.join(p))))
}

/// Why a real path may never be opened, wherever the project is.
pub(crate) fn openable(full: &Path) -> Result<(), String> {
    let shown = full.to_string_lossy();
    if credential(full) {
        return Err(format!("PATH_SECRET: passwords, keys and settings are never opened (not allowed); refused {shown:?}"));
    }
    full.components().try_for_each(|c| match c {
        Component::Normal(s) => refused_part(&s.to_string_lossy(), false, &shown),
        _ => Ok(()),
    })
}

/// Accept only plain relative paths inside the workspace.
pub fn safe_rel(rel: &str) -> Result<String, String> {
    let p = Path::new(rel);
    if p.is_absolute() {
        // Reached by the writing tools: the reading ones take `external` first.
        let opened = read_roots().iter().any(|r| p.starts_with(r)) || matches!(external(rel), Some(Ok(_)));
        return Err(match opened {
            true => format!(
                "PATH_READ_ONLY: --allow-read folders can be opened with read, list, grep and glob, never changed (not \
                 allowed); refused {rel:?}. Next: write a copy at a relative path in the project and edit that"
            ),
            false => outside(rel),
        });
    }
    let mut parts = Vec::new();
    for c in p.components() {
        match c {
            Component::Normal(s) => {
                let s = s.to_string_lossy().to_string();
                refused_part(&s, parts.is_empty(), rel)?;
                parts.push(s);
            }
            Component::CurDir => {}
            _ => return Err(outside(rel)),
        }
    }
    if parts.is_empty() {
        return Err(format!("path must name a file: {rel:?}"));
    }
    Ok(parts.join("/"))
}

/// The on-disk target for `rel`, for writing into a real project. Refused: anything `safe_rel` refuses, a symlink in
/// any component below `root`, a parent that is not a folder, and an existing target that is not a regular file.
pub fn check_target(root: &Path, rel: &str) -> Result<PathBuf, String> {
    if safe_rel(rel)? != rel {
        return Err(format!("path not in plain form: {rel:?}"));
    }
    let mut path = root.to_path_buf();
    let mut parts = rel.split('/').peekable();
    let mut missing = false;
    while let Some(part) = parts.next() {
        path.push(part);
        if missing {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(m) if m.file_type().is_symlink() => return Err(format!("{rel}: {} is a symlink", path.display())),
            Ok(m) if parts.peek().is_some() && !m.is_dir() => return Err(format!("{rel}: {} is not a folder", path.display())),
            Ok(m) if parts.peek().is_none() && !m.is_file() => return Err(format!("{rel}: not a regular file")),
            Ok(_) => {}
            Err(e) if e.kind() == io::ErrorKind::NotFound => missing = true,
            Err(e) => return Err(format!("{rel}: {e}")),
        }
    }
    Ok(path)
}

pub fn snapshot(root: &Path) -> io::Result<Snapshot> {
    let mut out = Snapshot::new();
    walk(root, root, &mut out)?;
    Ok(out)
}

fn walk(root: &Path, dir: &Path, out: &mut Snapshot) -> io::Result<()> {
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        let name = entry.file_name().to_string_lossy().to_string();
        if ft.is_symlink() {
            // Never followed or copied, only reported.
            out.insert(format!("{SYMLINK}:{}", relative(root, &entry.path())), SYMLINK.to_string());
        } else if ft.is_dir() {
            if !SKIP_DIRS.contains(&&*fold_case(&name)) && !is_secret_name(&name) {
                walk(root, &entry.path(), out)?;
            }
        } else if ft.is_file() && !is_secret_name(&name) {
            let path = entry.path();
            let rel = relative(root, &path);
            let digest = Sha256::digest(fs::read(&path)?);
            out.insert(rel, digest.iter().map(|b| format!("{b:02x}")).collect());
        }
    }
    Ok(())
}

fn relative(root: &Path, path: &Path) -> String {
    path.strip_prefix(root).unwrap_or(path).to_string_lossy().replace('\\', "/")
}

/// Copy every snapshotted file from `source` into `dest`, plus a real `.git` folder so git works there. Returns the snapshot taken at copy time.
pub fn stage(source: &Path, dest: &Path) -> io::Result<Snapshot> {
    let mut snap = snapshot(source)?;
    // Symlinks in the source are not staged, nor is the top-level `runs/` ledger folder.
    snap.retain(|rel, hash| hash != SYMLINK && !rel.starts_with("runs/"));
    for rel in snap.keys() {
        let from = source.join(rel);
        let to = dest.join(rel);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(&from, &to)?;
    }
    // Not part of the snapshot: git metadata is never listed as a change or applied back.
    let git = source.join(".git");
    if fs::symlink_metadata(&git).is_ok_and(|m| m.is_dir()) {
        copy_git(&git, &dest.join(".git"))?;
    }
    Ok(snap)
}

/// Folders and regular files only: symlinks are never followed or copied. No name filter, since a ref may be called
/// anything, and empty folders are kept because git needs `refs/`.
fn copy_git(from: &Path, to: &Path) -> io::Result<()> {
    fs::create_dir_all(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        let ft = entry.file_type()?;
        if ft.is_dir() {
            copy_git(&entry.path(), &to.join(entry.file_name()))?;
        } else if ft.is_file() {
            fs::copy(entry.path(), to.join(entry.file_name()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_spellings_of_other_names_are_recognised() {
        for name in [".env.", ".env ", "a.txt::$DATA", "GIT~1"] {
            assert!(super::windows_alias(name), "{name}");
        }
        for name in [".env", "a.txt", "backup~", "~notes"] {
            assert!(!super::windows_alias(name), "{name}");
        }
    }

    use super::*;

    struct Scripted(Vec<&'static str>);
    impl bribey_core::Model for Scripted {
        fn complete(&mut self, _: &[bribey_core::Message], _: &[bribey_core::ToolSpec], _: u32) -> Result<bribey_core::Reply, bribey_core::ModelError> {
            let text = if self.0.len() > 1 { self.0.remove(0) } else { self.0[0] };
            Ok(bribey_core::Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
        }
    }

    /// Creates a symlink at `link` pointing at `target` (relative to `link`'s folder), where the OS allows it.
    fn make_symlink(target: &str, link: &std::path::Path) -> std::io::Result<()> {
        #[cfg(unix)]
        return std::os::unix::fs::symlink(target, link);
        #[cfg(windows)]
        return std::os::windows::fs::symlink_file(target, link);
    }

    /// Why this machine cannot create symlinks, or None when it can (Windows needs Developer Mode or admin).
    fn symlink_refusal(dir: &std::path::Path) -> Option<String> {
        let _ = fs::create_dir_all(dir);
        fs::write(dir.join("probe-target"), "").ok()?;
        let made = make_symlink("probe-target", &dir.join("probe-link"));
        let _ = fs::remove_file(dir.join("probe-link"));
        let _ = fs::remove_file(dir.join("probe-target"));
        made.err().map(|e| e.to_string())
    }

    /// A whole applying run whose checks are `check`, over a source that already holds a symlink.
    fn run_with_check(name: &str, check: Vec<String>) -> (crate::TaskReport, std::path::PathBuf) {
        let base = std::env::temp_dir().join(format!("ceo-ws-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let source = base.join("source");
        fs::create_dir_all(source.join("src")).unwrap();
        fs::write(source.join("src/a.txt"), "old\n").unwrap();
        make_symlink("a.txt", &source.join("src/existing")).unwrap();
        let spec = crate::TaskSpec {
            goal: "change old to new".into(),
            source: source.clone(),
            contract: crate::Contract {
                checks: vec![check],
                allowed: vec!["src".into()],
                protected: vec![],
                require_change: true,
                allow_new_files: true,
            },
            apply: true,
            limits: bribey_core::Limits { max_steps: 4, ..Default::default() },
            check_timeout: std::time::Duration::from_secs(10),
            scratch: base.join("scratch"),
            ledger: None,
            run_id: name.into(),
            allow_delete: false,
            patch: None,
            provider: "scripted".into(),
            identity: serde_json::json!({}),
        };
        let mut model = Scripted(vec![
            r#"{"tool":"edit","args":{"path":"src/a.txt","old":"old","new":"new"}}"#,
            r#"{"tool":"finish","args":{}}"#,
        ]);
        (crate::run_task(&spec, &mut model, &[], &mut crate::DenyAll).unwrap(), source)
    }

    #[test]
    fn candidate_with_a_symlink_is_not_applied() {
        let probe = std::env::temp_dir().join(format!("ceo-ws-symlink-probe-{}", std::process::id()));
        if let Some(why) = symlink_refusal(&probe) {
            let _ = fs::remove_dir_all(&probe);
            eprintln!("SKIPPED candidate_with_a_symlink_is_not_applied: this machine cannot create symlinks ({why})");
            return;
        }
        let _ = fs::remove_dir_all(&probe);
        // The check makes the symlink in the staged copy: `ln` on Unix, `mklink` (a cmd builtin) on Windows.
        let check: Vec<String> = if cfg!(windows) {
            ["cmd", "/C", "mklink", "src\\link.txt", "a.txt"].map(String::from).to_vec()
        } else {
            ["sh", "-c", "ln -sfn /etc/hostname src/link.txt"].map(String::from).to_vec()
        };
        let (report, source) = run_with_check("linked", check);
        assert!(matches!(report.outcome, bribey_core::Outcome::NotDone(_)), "{:?}", report.outcome);
        assert!(report.manifest.contains_key("symlink:src/link.txt"), "{:?}", report.manifest);
        assert!(report.applied.is_empty());
        assert_eq!(fs::read_to_string(source.join("src/a.txt")).unwrap(), "old\n");
        assert!(fs::symlink_metadata(source.join("src/link.txt")).is_err());
        let _ = fs::remove_dir_all(source.parent().unwrap());
    }

    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn symlink_already_in_the_source_does_not_block_apply() {
        let (report, source) = run_with_check("kept", ["sh", "-c", "true"].map(String::from).to_vec());
        assert_eq!(report.outcome, bribey_core::Outcome::Done);
        assert_eq!(report.applied, vec!["src/a.txt".to_string()]);
        let _ = fs::remove_dir_all(source.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn staged_copy_of_a_git_repo_answers_git_status() {
        use bribey_core::Tool;
        let git = |dir: &Path, args: &[&str]| std::process::Command::new("git").arg("-C").arg(dir).args(args).status();
        if std::process::Command::new("git").arg("--version").output().is_err() {
            eprintln!("git is not installed; skipping staged_copy_of_a_git_repo_answers_git_status");
            return;
        }
        let base = std::env::temp_dir().join(format!("ceo-ws-git-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (source, dest) = (base.join("source"), base.join("staged"));
        for d in ["src", "runs", "target"] {
            fs::create_dir_all(source.join(d)).unwrap();
        }
        fs::write(source.join("src/a.txt"), "old\n").unwrap();
        assert!(git(&source, &["init", "-q"]).unwrap().success());
        assert!(git(&source, &["add", "src"]).unwrap().success());
        for f in ["src/a.txt", ".env", "runs/x", "target/x"] {
            fs::write(source.join(f), "new\n").unwrap();
        }
        fs::write(source.join(".git/secret-note"), "kept").unwrap();
        std::os::unix::fs::symlink("/etc/hostname", source.join(".git/link")).unwrap();

        let snap = stage(&source, &dest).unwrap();

        assert_eq!(snap.keys().cloned().collect::<Vec<_>>(), vec!["src/a.txt".to_string()]);
        assert!(dest.join(".git/secret-note").is_file());
        assert!(fs::symlink_metadata(dest.join(".git/link")).is_err());
        for hidden in [".env", "runs", "target"] {
            assert!(!dest.join(hidden).exists(), "{hidden}");
        }
        assert!(safe_rel("runs/x").is_err() && safe_rel("src/runs/x").is_ok());
        let env = std::rc::Rc::new(std::cell::RefCell::new(crate::tools::Env {
            vision: false,
            cancel: Default::default(),
            root: dest,
            contract: crate::Contract {
                checks: vec![],
                allowed: vec![],
                protected: vec![],
                require_change: false,
                allow_new_files: false,
            },
            read_only: true,
            check_timeout: std::time::Duration::from_secs(10),
            max_search_hits: 30,
            lint: Ok(Default::default()),
            first_check: None,
        }));
        let status = crate::tools::GitStatusTool(env).run(&serde_json::json!({})).unwrap();
        assert_eq!(status, "AM src/a.txt");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_escapes_secrets_and_build_dirs() {
        assert!(safe_rel("../x").is_err());
        assert!(safe_rel("/etc/passwd").is_err());
        assert!(safe_rel(".env").is_err());
        assert!(safe_rel("keys/server.pem").is_err());
        assert!(safe_rel("target/debug/x").is_err());
        assert_eq!(safe_rel("./src/lib.rs").unwrap(), "src/lib.rs");
    }

    #[test]
    fn snapshot_skips_secrets_and_build_output() {
        let dir = std::env::temp_dir().join(format!("ceo-ws-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(dir.join("target")).unwrap();
        fs::write(dir.join("a.py"), "x").unwrap();
        fs::write(dir.join(".env"), "KEY=1").unwrap();
        fs::write(dir.join("target/out"), "y").unwrap();
        let snap = snapshot(&dir).unwrap();
        assert_eq!(snap.keys().cloned().collect::<Vec<_>>(), vec!["a.py".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn secret_directories_are_skipped_at_every_depth() {
        let dir = std::env::temp_dir().join(format!("ceo-ws-dirs-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        for d in [".ssh", "a/.aws", "x/y/.gnupg", "secrets", ".env.d", "b/credentials_store"] {
            fs::create_dir_all(dir.join(d)).unwrap();
            fs::write(dir.join(d).join("inside.txt"), "shh").unwrap();
        }
        fs::create_dir_all(dir.join("src/deep")).unwrap();
        fs::write(dir.join("src/deep/ok.py"), "x").unwrap();
        let snap = snapshot(&dir).unwrap();
        assert_eq!(snap.keys().cloned().collect::<Vec<_>>(), vec!["src/deep/ok.py".to_string()]);
        for rel in [".ssh/inside.txt", "a/.aws/inside.txt", "secrets/inside.txt"] {
            assert!(safe_rel(rel).is_err(), "{rel} must be refused");
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
