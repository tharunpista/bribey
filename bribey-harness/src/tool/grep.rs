//! `grep`: lines of files that match.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering;

use regex::RegexBuilder;
use serde_json::{json, Value};

use super::{arg, flag, object, Call, Def};
use crate::permission::{Action, Risk};
use crate::tools::{checked, checked_file, glob_regex, shown_prefix, walk_files};
use crate::workspace::{external, safe_rel};

const MAX_FILE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_CONTEXT: u64 = 5;
const MAX_LINE_CHARS: usize = 200;
/// Matches kept for the saved file when more are found than are shown.
const MAX_SAVED: usize = 2000;

pub(super) const DEF: Def = Def {
    name: "grep",
    description: || "Search inside files with a regular expression; returns path:line: text. Narrow with path (a folder or file) and include (a glob such as *.py). Set literal true for text with brackets or dots. To find files by name use find.",
    schema: || {
        object(
            json!({
                "pattern": {"type": "string"},
                "path": {"type": "string", "description": "Folder or file (default: the project)"},
                "include": {"type": "string", "description": "Only files whose name or path matches this glob"},
                "literal": {"type": "boolean"},
                "ignore_case": {"type": "boolean"},
                "context": {"type": "integer", "description": "Lines around each match, 0 to 5"},
            }),
            &["pattern"],
        )
    },
    read_only: true,
    run,
};

/// The folder to walk, where in it to start, the prefix its files are shown with, and the pattern: for `find`
/// the glob, which an absolute one or a `path` changes.
pub(super) fn scope(root: &Path, path: Option<&str>, pattern: &str) -> Result<(PathBuf, String, String, String), String> {
    let mut pattern = pattern.to_string();
    let folder = match path {
        Some("" | "." | "./") => None,
        Some(p) => Some(p.to_string()),
        // An absolute glob names its folder before the first wildcard.
        None if Path::new(&pattern).is_absolute() => {
            // Past a Windows verbatim prefix (`\\?\`), whose `?` is not a wildcard.
            let skip = if pattern.starts_with(r"\\?\") { 4 } else { 0 };
            let wild = pattern[skip..].find(['*', '?']).map_or(pattern.len(), |i| i + skip);
            let cut = pattern[..wild].rfind(['/', std::path::MAIN_SEPARATOR]).unwrap_or(0);
            let folder = pattern[..cut.max(1)].to_string();
            pattern = pattern[cut + 1..].to_string();
            Some(folder)
        }
        None => None,
    };
    let Some(folder) = folder else { return Ok((root.into(), String::new(), String::new(), pattern)) };
    // The project's own absolute path is the project.
    let (base, start) = match (Path::new(&folder).strip_prefix(root), external(&folder)) {
        (Ok(rel), _) if rel.as_os_str().is_empty() => (root.to_path_buf(), String::new()),
        (Ok(rel), _) => (root.to_path_buf(), safe_rel(&rel.to_string_lossy())?),
        (Err(_), Some(found)) => found?,
        (Err(_), None) => (root.to_path_buf(), safe_rel(&folder)?),
    };
    let prefix = if base == root { String::new() } else { shown_prefix(&base) };
    let below = if start.is_empty() { prefix.clone() } else { format!("{prefix}{start}/") };
    // A glob that names folders is meant from the searched folder.
    if pattern.contains('/') {
        pattern = format!("{below}{pattern}");
    }
    checked(&base, &start)?;
    if !base.join(&start).exists() {
        return Err(format!("FILE_MISSING: {folder}"));
    }
    Ok((base, start, prefix, pattern))
}

fn run(call: &mut Call, args: &Value) -> Result<String, String> {
    let pattern = arg(args, "pattern")?;
    call.permit(Action::Search, pattern, Risk::Routine, &format!("search for {pattern}?"))?;
    let escaped = if flag(args, "literal") { regex::escape(pattern) } else { pattern.to_string() };
    let matcher = RegexBuilder::new(&escaped)
        .case_insensitive(flag(args, "ignore_case"))
        .build()
        .map_err(|e| format!("bad regular expression: {e}\nNext: set literal true to search for the text as it is"))?;
    let include = args.get("include").and_then(Value::as_str).filter(|g| !g.is_empty()).map(glob_regex).transpose()?;
    let around = args.get("context").and_then(Value::as_u64).unwrap_or(0).min(MAX_CONTEXT) as usize;
    let (root, start, prefix, _) = scope(&call.chat.root(), args.get("path").and_then(Value::as_str), "")?;
    // A single file is searched as itself.
    let (files, cut) = match checked_file(&root, &start) {
        Ok(_) => (vec![start], false),
        Err(_) => walk_files(&root, &start, call.cancel)?,
    };
    let show = call.chat.max_search_hits();
    let (mut out, mut hits, mut large, mut shown_lines) = (Vec::new(), 0, 0, 0);
    // shortcut: rules are relative, so in an allowed folder only secret and build names are hidden.
    'files: for rel in files.iter().filter(|f| !prefix.is_empty() || call.chat.policy.may_read(f)) {
        if call.cancel.load(Ordering::SeqCst) {
            return Err("cancelled".into());
        }
        if include.as_ref().is_some_and(|g| !g.is_match(rel)) {
            continue;
        }
        let Ok((path, meta)) = checked_file(&root, rel) else { continue };
        if meta.len() > MAX_FILE_BYTES {
            large += 1;
            continue;
        }
        let Ok(bytes) = fs::read(path) else { continue };
        if bytes.iter().take(8192).any(|&b| b == 0) {
            continue;
        }
        let text = String::from_utf8_lossy(&bytes);
        let lines: Vec<&str> = text.lines().collect();
        // First line of this file not yet printed.
        let mut printed = 0;
        for i in (0..lines.len()).filter(|&i| matcher.is_match(lines[i])) {
            if hits == MAX_SAVED {
                break 'files;
            }
            if hits == show {
                shown_lines = out.len();
            }
            hits += 1;
            let from = i.saturating_sub(around).max(printed);
            let to = (i + around + 1).min(lines.len());
            if around > 0 && !out.is_empty() && (printed == 0 || from > printed) {
                out.push("--".to_string());
            }
            for (j, line) in lines.iter().enumerate().take(to).skip(from) {
                let found = matcher.find(line);
                let mark = if found.is_some() { ':' } else { '-' };
                // A long line is shown from shortly before its match.
                let at = match found {
                    Some(m) if line.chars().count() > MAX_LINE_CHARS => line[..m.start()].chars().count().saturating_sub(MAX_LINE_CHARS / 2),
                    _ => 0,
                };
                let line: String = line.chars().skip(at).take(MAX_LINE_CHARS).collect();
                out.push(format!("{prefix}{rel}{mark}{}{mark} {line}", j + 1));
            }
            printed = to;
        }
    }
    if hits > show {
        let saved = match call.chat.save_output(&out.join("\n")) {
            Ok(file) => format!("; {hits} matches saved to {}", file.display()),
            Err(_) => String::new(),
        };
        out.truncate(shown_lines);
        out.push(format!("[more matches omitted{saved}; narrow with path or include]"));
    }
    if out.is_empty() {
        out.push("no matches".into());
    }
    if large > 0 {
        out.push(format!("[{large} oversized files not searched]"));
    }
    if cut {
        out.push("[too many files: not all were searched]".into());
    }
    Ok(call.bounded(out.join("\n")))
}
