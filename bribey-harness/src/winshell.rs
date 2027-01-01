//! The opt-in that lets the shell tools run on Windows, where nothing confines them: a line in the user's
//! `settings.toml`, never an environment variable or a project file. Other platforms ignore it.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

/// What `doctor` and the chat banner show while it is on.
pub const NOTICE: &str = "shell: ON, no file or network confinement (Windows)";

#[derive(Debug, PartialEq)]
pub enum Shell {
    Confined,
    /// Process control only.
    JobObject,
}

/// `windows_shell = "job-object"` in `<home>/settings.toml`. No file or no key is off; anything else is an error.
pub fn load(home: Option<&Path>) -> Result<bool, String> {
    let Some(path) = home.map(|h| h.join("settings.toml")) else { return Ok(false) };
    let fail = |e: String| format!("settings {}: {e}", path.display());
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(fail(e.to_string())),
    };
    let table: toml::Table = toml::from_str(&text).map_err(|e| fail(e.to_string()))?;
    match table.get("windows_shell") {
        None => Ok(false),
        Some(v) if v.as_str() == Some("job-object") => Ok(true),
        Some(v) => Err(fail(format!("windows_shell = {v} is not known; the only value is \"job-object\""))),
    }
}

/// Read once, so the banner, the tool description, the question and the run agree for the whole session.
fn setting() -> &'static Result<bool, String> {
    static SETTING: OnceLock<Result<bool, String>> = OnceLock::new();
    // The Windows unit tests of this crate run real commands.
    SETTING.get_or_init(|| if cfg!(all(test, windows)) { Ok(true) } else { load(crate::permission::home().as_deref()) })
}

/// How the shell runs here; `None` is the usual refusal.
/// The opt-in matters only when nothing confines the shell: a working sandbox wins over it.
pub fn decide(windows: bool, confined: bool, setting: &Result<bool, String>) -> Result<Option<Shell>, String> {
    if windows {
        match setting {
            Err(e) => return Err(e.clone()),
            Ok(true) if !confined => return Ok(Some(Shell::JobObject)),
            Ok(_) => {}
        }
    }
    Ok(confined.then_some(Shell::Confined))
}

/// Windows: whether a sandbox confines the shell now. Elsewhere the answer is never used.
fn confined_now() -> bool {
    cfg!(windows) && crate::verify::sandbox_mode() != "none"
}

pub(crate) fn here(confined: bool) -> Result<Option<Shell>, String> {
    decide(cfg!(windows), confined, setting())
}

/// True when shell commands run with no file or network confinement.
pub fn unconfined() -> bool {
    matches!(decide(cfg!(windows), confined_now(), setting()), Ok(Some(Shell::JobObject)))
}

fn status_of(windows: bool, confined: bool, setting: &Result<bool, String>) -> Option<Result<&'static str, String>> {
    match decide(windows, confined, setting) {
        Ok(Some(Shell::JobObject)) => Some(Ok(NOTICE)),
        Ok(_) => None,
        Err(e) => Some(Err(e)),
    }
}

/// For `doctor` and the banner: nothing while off, the notice while on, or what is wrong with the settings.
pub fn status() -> Option<Result<&'static str, String>> {
    status_of(cfg!(windows), confined_now(), setting())
}

pub(crate) fn description(unconfined: bool) -> &'static str {
    if unconfined {
        "Run one command on this Windows host, NOT sandboxed: it can read and write any file the user can and use the network; only its process tree is controlled. No shell syntax: no pipes, && or redirects. Give Windows paths in argv, as command loses backslashes. background: return a job number at once."
    } else {
        "Run one command in a sandbox with no network. No shell syntax: no pipes, && or redirects. background: return a job number at once."
    }
}

/// The words of the permission question.
pub(crate) fn how(unconfined: bool, background: bool) -> &'static str {
    match (unconfined, background) {
        (false, false) => "in the sandbox",
        (false, true) => "in the background in the sandbox",
        (true, false) => "with NO file or network confinement",
        (true, true) => "in the background with NO file or network confinement",
    }
}

/// A working folder `cmd.exe` accepts. It rejects `\\?\C:\x` and network folders, and then runs in the Windows
/// folder instead, where a relative path means something else.
pub(crate) fn windows_dir(path: &Path) -> Result<PathBuf, String> {
    let text = path.to_str().ok_or("the project path is not valid Unicode")?;
    let text = text.strip_prefix(r"\\?\").unwrap_or(text);
    if text.as_bytes().get(1) != Some(&b':') {
        return Err(format!("the shell runs only in a folder on a drive letter, not {text}"));
    }
    Ok(text.into())
}

/// A project that holds the settings folder could let its own edits turn the shell on.
pub(crate) fn settings_outside(root: &Path, home: Option<&Path>) -> Result<(), String> {
    let real = |p: &Path| std::fs::canonicalize(p).ok();
    match (home.and_then(real), real(root)) {
        (Some(home), Some(root)) if home.starts_with(&root) => Err("the shell stays off: the settings folder is inside this project".into()),
        _ => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home(name: &str, settings: Option<&str>) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bribey-winshell-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let _ = std::fs::remove_file(dir.join("settings.toml"));
        if let Some(text) = settings {
            std::fs::write(dir.join("settings.toml"), text).unwrap();
        }
        dir
    }

    #[test]
    fn only_the_exact_value_turns_it_on() {
        let read = |text| load(Some(&home("parse", text)));
        assert_eq!(load(None), Ok(false));
        assert_eq!(read(None), Ok(false));
        assert_eq!(read(Some("other = 1\n")), Ok(false));
        assert_eq!(read(Some("[x]\nwindows_shell = \"job-object\"\n")), Ok(false));
        assert_eq!(read(Some("windows_shell = \"job-object\"\n")), Ok(true));
        for bad in ["windows_shell = \"on\"", "windows_shell = \"Job-Object\"", "windows_shell = true", "windows_shell ="] {
            assert!(read(Some(bad)).unwrap_err().contains("settings"), "{bad}");
        }
    }

    #[test]
    fn the_decision_and_what_it_says() {
        let (off, on, bad) = (Ok(false), Ok(true), Err("bad value".to_string()));
        assert_eq!(decide(true, false, &off), Ok(None));
        assert_eq!(decide(true, false, &on), Ok(Some(Shell::JobObject)));
        assert_eq!(decide(true, false, &bad), Err("bad value".into()));
        // A working sandbox confines the shell even with the opt-in on, so nothing says "no confinement".
        assert_eq!(decide(true, true, &on), Ok(Some(Shell::Confined)));
        assert_eq!(status_of(true, true, &on), None);
        // Elsewhere the setting changes nothing: confined stays confined, and no sandbox stays refused.
        for setting in [&off, &on, &bad] {
            assert_eq!(decide(false, true, setting), Ok(Some(Shell::Confined)));
            assert_eq!(decide(false, false, setting), Ok(None));
            assert_eq!(status_of(false, false, setting), None);
        }
        assert_eq!(status_of(true, false, &off), None);
        assert_eq!(status_of(true, false, &on), Some(Ok("shell: ON, no file or network confinement (Windows)")));
        assert_eq!(status_of(true, false, &bad), Some(Err("bad value".into())));
        assert!(description(true).contains("NOT sandboxed") && !description(true).contains("in a sandbox"));
        assert!(!how(true, false).contains("sandbox") && !how(true, true).contains("sandbox"));
        assert_eq!((how(false, false), how(false, true)), ("in the sandbox", "in the background in the sandbox"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_stays_on_landlock_with_the_setting_on() {
        let mode = crate::verify::sandbox_mode();
        assert_eq!(mode, "landlock+seccomp");
        assert_eq!(decide(cfg!(windows), mode == crate::sandbox::MODE, &Ok(true)), Ok(Some(Shell::Confined)));
    }

    /// Windows only: the words a user without the opt-in sees.
    #[cfg(windows)]
    #[test]
    fn without_the_setting_the_shell_is_refused_as_before() {
        let setting = load(Some(&home("off", None)));
        // A failed self-test adds its reason after the "needs" text, so the test checks the start and end only.
        let refusal = crate::sandbox::ready(decide(true, false, &setting)).unwrap_err();
        let start = format!("no OS sandbox is available on this windows host (needs {}", crate::sandbox::NEEDS);
        assert!(refusal.starts_with(&start), "{refusal}");
        assert!(refusal.ends_with("shell commands do not run"), "{refusal}");
    }

    #[test]
    fn the_working_folder_and_the_settings_folder_are_checked() {
        assert_eq!(windows_dir(Path::new(r"\\?\C:\work")).unwrap(), PathBuf::from(r"C:\work"));
        assert_eq!(windows_dir(Path::new(r"D:\work")).unwrap(), PathBuf::from(r"D:\work"));
        assert!(windows_dir(Path::new(r"\\?\UNC\host\share")).is_err());
        assert!(windows_dir(Path::new(r"\\host\share")).is_err());
        let project = home("inside", None);
        let inner = project.join("settings");
        std::fs::create_dir_all(&inner).unwrap();
        assert!(settings_outside(&project, Some(&inner)).is_err());
        assert!(settings_outside(&inner, Some(&project)).is_ok());
    }
}
