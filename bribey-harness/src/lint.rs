//! Lint and syntax feedback on the one file a tool just wrote, as `DIAGNOSTICS:` lines. It never fails the edit.

use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use std::sync::atomic::Ordering;
use std::sync::OnceLock;
use std::time::Duration;

use regex::Regex;

use crate::tools::Env;
use crate::verify::{redact, run_lint};

/// Extension to argv, from `[lint]` in the user's `settings.toml` only (never the project's).
pub type Config = Result<BTreeMap<String, Vec<String>>, String>;

const TIMEOUT: Duration = Duration::from_secs(10);
const MAX_LINES: usize = 10;
const MAX_LINE_CHARS: usize = 200;
/// `compile` writes nothing, unlike `py_compile`.
const PYTHON: [&str; 4] = ["python3", "-I", "-c", "import sys;compile(open(sys.argv[1],'rb').read(),sys.argv[1],'exec')"];

pub fn load(home: Option<&Path>) -> Config {
    let Some(path) = home.map(|h| h.join("settings.toml")) else { return Ok(BTreeMap::new()) };
    let text = match fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(BTreeMap::new()),
        Err(e) => return Err(e.to_string()),
    };
    #[derive(serde::Deserialize)]
    struct File {
        #[serde(default)]
        lint: BTreeMap<String, Vec<String>>,
    }
    let file: File = toml::from_str(&text).map_err(|e| e.message().to_string())?;
    if file.lint.values().any(Vec::is_empty) {
        return Err("an argv in [lint] is empty".into());
    }
    Ok(file.lint)
}

/// What to append to the result of writing `rel`; empty when there is nothing to report.
pub(crate) fn after_write(env: &Env, rel: &str) -> String {
    let ext = Path::new(rel).extension().and_then(|e| e.to_str()).unwrap_or("");
    let configured = match &env.lint {
        Ok(table) => table.get(ext),
        Err(why) => return report(vec![format!("{rel}:0:0 LINT_CONFIG fix [lint] in settings.toml or ignore: {why}")]),
    };
    let found = match configured {
        Some(argv) => run(env, rel, argv),
        None if ext == "py" => run(env, rel, &PYTHON.map(String::from)),
        None if ext == "json" => json(env, rel),
        None => return String::new(),
    };
    if found.is_empty() {
        return String::new();
    }
    report(redact(&env.root, &env.contract, &found.join("\n")).lines().map(String::from).collect())
}

fn report(found: Vec<String>) -> String {
    let mut out = String::from("\nDIAGNOSTICS: the file is saved; fix these with edit, or continue if intended");
    for line in found.iter().take(MAX_LINES) {
        out.push('\n');
        out.extend(line.chars().take(MAX_LINE_CHARS));
    }
    if found.len() > MAX_LINES {
        out.push_str(&format!("\nand {} more", found.len() - MAX_LINES));
    }
    out
}

fn json(env: &Env, rel: &str) -> Vec<String> {
    let Ok(bytes) = fs::read(env.root.join(rel)) else { return vec![] };
    match serde_json::from_slice::<serde::de::IgnoredAny>(&bytes) {
        Ok(_) => vec![],
        Err(e) => vec![format!("{rel}:{}:{} JSON_SYNTAX {e}", e.line(), e.column())],
    }
}

fn run(env: &Env, rel: &str, argv: &[String]) -> Vec<String> {
    let mut argv = argv.to_vec();
    // `./` so a file named like an option is read as a file.
    argv.push(format!("./{rel}"));
    let r = run_lint(&argv, &env.root, TIMEOUT, &env.cancel);
    if env.cancel.load(Ordering::SeqCst) {
        return vec![];
    }
    let one = |code: &str, why: &str| vec![format!("{rel}:0:0 {code} {why}")];
    if r.timed_out {
        return one("LINT_TIMEOUT", "the linter passed 10 s and was stopped; continue and verify with run_check");
    }
    let first = r.output.lines().map(str::trim).find(|l| !l.is_empty()).unwrap_or("no output");
    if r.code.is_none() {
        return one("LINT_NOT_RUN", &format!("continue and verify with run_check: {first}"));
    }
    let (found, any) = parse(&r.output, &env.root, rel);
    if !any && r.code != Some(0) {
        return one("LINT_FAILED", first);
    }
    found
}

/// The diagnostics about `rel`, and whether any file was named at all.
fn parse(output: &str, root: &Path, rel: &str) -> (Vec<String>, bool) {
    static LINE: OnceLock<[Regex; 4]> = OnceLock::new();
    let [python, diff, arrow, plain] = LINE.get_or_init(|| {
        [
            r#"^\s*File "([^"]+)", line (\d+)"#,
            r"^Diff in (.+?)(?::| at line )(\d+):$",
            r"^\s*--> (.+?):(\d+):(\d+)$",
            r"^([^\s:][^:]*|[A-Za-z]:[^:]+):(\d+)(?::(\d+))?:\s*(.+)$",
        ]
        .map(|p| Regex::new(p).expect("fixed pattern"))
    });
    let slashes = |p: &str| p.replace('\\', "/").trim_start_matches("//?/").to_string();
    let mut roots = vec![slashes(&root.to_string_lossy())];
    roots.extend(fs::canonicalize(root).ok().map(|r| slashes(&r.to_string_lossy())));
    let is_rel = |path: &str| {
        let path = slashes(path);
        let path = roots.iter().find_map(|r| path.strip_prefix(r.as_str())).map_or(path.as_str(), |p| p.trim_start_matches('/'));
        path.trim_start_matches("./") == rel
    };
    let (mut found, mut any) = (Vec::new(), false);
    let mut add = |path: &str, line: &str, col: &str, code: &str, message: &str| {
        any = true;
        let entry = format!("{rel}:{line}:{col} {code} {message}");
        if is_rel(path) && !found.contains(&entry) {
            found.push(entry);
        }
    };
    // A Python frame waits for its exception line; a rustc-style header for its `-->`.
    let mut frame: Option<(String, String)> = None;
    let mut header: Option<(String, String)> = None;
    for line in output.lines() {
        if let Some(c) = python.captures(line) {
            frame = (!c[1].starts_with('<')).then(|| (c[1].to_string(), c[2].to_string()));
        } else if let Some(c) = diff.captures(line) {
            add(&c[1], &c[2], "0", "FORMAT", "differs from the formatter's style from this line");
        } else if let Some(c) = arrow.captures(line) {
            if let Some((code, message)) = header.take() {
                add(&c[1], &c[2], &c[3], &code, &message);
            }
        } else if let Some((kind, message)) = line.split_once(": ").filter(|(k, _)| k.starts_with("error") || k.starts_with("warning")) {
            let code = kind.split_once('[').map_or(kind, |(_, c)| c.trim_end_matches(']'));
            header = Some((code.to_string(), message.to_string()));
        } else if let Some((kind, message)) = line.split_once(": ").filter(|(k, _)| k.ends_with("Error") && !k.contains(' ')) {
            if let Some((path, at)) = frame.take() {
                add(&path, &at, "0", kind, message);
            }
        } else if let Some(c) = plain.captures(line) {
            let (first, rest) = c[4].split_once(' ').unwrap_or((&c[4], ""));
            let first = first.trim_end_matches(':');
            let coded = matches!(first, "error" | "warning")
                || first.starts_with(|c: char| c.is_ascii_uppercase()) && first.ends_with(|c: char| c.is_ascii_digit());
            let (code, message) = if coded { (first, rest) } else { ("LINT", &c[4]) };
            add(&c[1], &c[2], c.get(3).map_or("0", |m| m.as_str()), code, message);
        }
    }
    (found, any)
}

#[cfg(all(test, unix))]
mod tests {
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;
    use std::rc::Rc;
    use std::time::Duration;

    use serde_json::{json, Value};

    use super::*;
    use crate::tools::default_tools;
    use crate::verify::Contract;

    fn dir(name: &str, settings: &str) -> (PathBuf, PathBuf) {
        let base = std::env::temp_dir().join(format!("bribey-lint-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (home, work) = (base.join("home"), base.join("work"));
        fs::create_dir_all(&home).unwrap();
        fs::create_dir_all(&work).unwrap();
        if !settings.is_empty() {
            fs::write(home.join("settings.toml"), settings).unwrap();
        }
        (home, work)
    }

    /// One tool call in a coding run's tools.
    fn call(home: &Path, work: &Path, name: &str, args: Value) -> String {
        let contract = Contract { allowed: vec![args["path"].as_str().unwrap().into()], allow_new_files: true, ..Default::default() };
        let env = Env { root: work.to_path_buf(), contract, read_only: false, check_timeout: Duration::from_secs(5), max_search_hits: 5, cancel: Default::default(), lint: load(Some(home)), first_check: None, vision: false };
        let mut tools = default_tools(Rc::new(RefCell::new(env)));
        tools.iter_mut().find(|t| t.name() == name).unwrap().run(&args).unwrap()
    }

    fn write(home: &Path, work: &Path, path: &str, content: &str) -> String {
        call(home, work, "write", json!({"path": path, "content": content, "overwrite": true}))
    }

    #[test]
    fn python_and_json_are_checked_without_any_config_and_nothing_is_left_behind() {
        let (home, work) = dir("default", "");
        let out = write(&home, &work, "a.py", "x = 1\ndef f(:\n");
        assert!(out.contains("\nDIAGNOSTICS:") && out.contains("\na.py:2:0 SyntaxError "), "{out}");
        assert_eq!(write(&home, &work, "a.py", "x = 1\n"), "overwrote a.py");
        let out = call(&home, &work, "edit", json!({"path": "a.py", "old": "x = 1", "new": "x = ("}));
        assert!(out.starts_with("edited a.py\nDIAGNOSTICS:") && out.contains("\na.py:1:0 SyntaxError "), "{out}");
        let out = write(&home, &work, "b.json", "{\n  \"a\": 1,\n}\n");
        assert!(out.contains("\nb.json:3:1 JSON_SYNTAX "), "{out}");
        assert_eq!(write(&home, &work, "c.txt", "def f(:"), "created c.txt");
        // No `__pycache__`, no temp folder.
        let mut left: Vec<_> = fs::read_dir(&work).unwrap().map(|e| e.unwrap().file_name()).collect();
        left.sort();
        assert_eq!(left, ["a.py", "b.json", "c.txt"]);
        fs::remove_dir_all(home.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_configured_linter_gets_only_the_edited_file_and_ten_lines_are_shown() {
        let script = "for i in $(seq 1 13); do echo \"$1:$i:2: E50$i bad\"; done; echo other.xx:1:1: E1 no; exit 1";
        let (home, work) = dir("config", &format!("[lint]\nxx = [\"sh\", \"-c\", '{script}', \"sh\"]\n"));
        let out = write(&home, &work, "n.xx", "x");
        assert!(out.contains("\nn.xx:1:2 E501 bad\n") && out.ends_with("\nn.xx:10:2 E5010 bad\nand 3 more"), "{out}");
        assert!(!out.contains("other.xx"), "{out}");
        fs::remove_dir_all(home.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_silent_failure_a_timeout_a_missing_program_and_a_bad_table_are_one_coded_line() {
        let (home, work) = dir("broken", "[lint]\na = [\"sh\", \"-c\", \"echo boom; exit 3\"]\nb = [\"sh\", \"-c\", \"sleep 30\"]\nc = [\"no-such-linter\"]\n");
        assert!(write(&home, &work, "f.a", "x").ends_with("\nf.a:0:0 LINT_FAILED boom"));
        let started = std::time::Instant::now();
        let out = write(&home, &work, "f.b", "x");
        assert!(out.contains("\nf.b:0:0 LINT_TIMEOUT ") && started.elapsed() < Duration::from_secs(20), "{out}");
        assert!(write(&home, &work, "f.c", "x").contains("\nf.c:0:0 LINT_"));
        fs::write(home.join("settings.toml"), "[lint]\npy = \"python3\"\n").unwrap();
        assert!(write(&home, &work, "a.py", "x=1").contains("\na.py:0:0 LINT_CONFIG "));
        fs::remove_dir_all(home.parent().unwrap()).unwrap();
    }

    #[test]
    fn real_rustfmt_reports_a_format_difference_and_a_parse_error() {
        let (home, work) = dir("rustfmt", "[lint]\nrs = [\"rustfmt\", \"--check\"]\n");
        let out = write(&home, &work, "m.rs", "fn  main() {}\n");
        assert!(out.contains("\nm.rs:1:0 FORMAT "), "{out}");
        let out = write(&home, &work, "m.rs", "fn main( {}\n");
        assert!(out.contains("\nm.rs:1:") && out.contains(" error "), "{out}");
        assert_eq!(write(&home, &work, "m.rs", "fn main() {}\n"), "overwrote m.rs");
        fs::remove_dir_all(home.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_chat_write_gets_the_same_diagnostics() {
        let (home, work) = dir("chat", "");
        let mut tools = crate::tools::ChatTools::new(&work, crate::permission::Mode::Ask, Some(&home)).unwrap();
        let out = tools.run("write", &json!({"path": "a.py", "content": "def f(:\n"}), &mut |_| true, &Default::default()).unwrap();
        assert!(out.contains("\na.py:1:0 SyntaxError "), "{out}");
        fs::remove_dir_all(home.parent().unwrap()).unwrap();
    }

    #[test]
    fn a_configured_py_compile_leaves_no_bytecode_in_the_project() {
        let (home, work) = dir("pycompile", "[lint]\npy = [\"python3\", \"-m\", \"py_compile\"]\n");
        assert!(write(&home, &work, "a.py", "def f(:\n").contains("\na.py:1:0 SyntaxError "));
        assert_eq!(write(&home, &work, "a.py", "x = 1\n"), "overwrote a.py");
        let left: Vec<_> = fs::read_dir(&work).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(left, ["a.py"]);
        fs::remove_dir_all(home.parent().unwrap()).unwrap();
    }
}
