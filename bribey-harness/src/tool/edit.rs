//! `edit`: replace text in one file. Matching forgives what models get wrong, never which place is meant.

use std::fs;

use serde_json::{json, Value};

use super::{arg, flag, object, Call, Def};
use crate::permission::{Action, Risk};
use crate::tools::{checked_file, hard_linked, preview};

const MAX_EDITS: usize = 20;
const MAX_BYTES: u64 = 10 * 1024 * 1024;

pub(super) const DEF: Def = Def {
    name: "edit",
    description: || "Replace text in an existing file. Give path, old and new; old is copied from the file with its exact indentation and without read's line numbers, and must occur once (add surrounding lines if it does not, or set replace_all true). Several changes to one file: edits [{\"old\":..,\"new\":..}], applied in order, all or none. To create a file or replace all of it use write.",
    schema: || {
        object(
            json!({
                "path": {"type": "string"},
                "old": {"type": "string"},
                "new": {"type": "string"},
                "replace_all": {"type": "boolean"},
                "edits": {"type": "array", "items": object(json!({"old": {"type": "string"}, "new": {"type": "string"}, "replace_all": {"type": "boolean"}}), &["old", "new"])},
            }),
            &["path"],
        )
    },
    read_only: false,
    run,
};

struct Edit<'a> {
    old: &'a str,
    new: &'a str,
    all: bool,
}

fn edits(args: &Value) -> Result<Vec<Edit<'_>>, String> {
    let one = |e| Ok::<_, String>(Edit { old: arg(e, "old")?, new: arg(e, "new")?, all: flag(e, "replace_all") });
    let Some(list) = args.get("edits").filter(|v| !v.is_null()) else { return Ok(vec![one(args)?]) };
    let list = list.as_array().ok_or("edits must be an array of {old, new}")?;
    if list.is_empty() || list.len() > MAX_EDITS {
        return Err(format!("edits must hold 1 to {MAX_EDITS} replacements, not {}", list.len()));
    }
    list.iter().map(one).collect()
}

/// The file's new text, what it replaced and with what (for the question), and how a loose match was found.
struct Plan {
    text: String,
    shown: String,
    loose: Option<&'static str>,
}

/// One place to change: the byte range and the text for it.
type Change = (usize, usize, String);

fn exact(text: &str, old: &str, new: &str) -> Vec<Change> {
    text.match_indices(old).map(|(at, m)| (at, at + m.len(), new.to_string())).collect()
}

/// Typographic quotes, dashes and spaces as their ASCII forms. One character stays one character.
fn plain(c: char) -> char {
    match c {
        '\u{2018}' | '\u{2019}' | '\u{201a}' | '\u{201b}' => '\'',
        '\u{201c}' | '\u{201d}' | '\u{201e}' | '\u{201f}' => '"',
        '\u{2010}'..='\u{2015}' | '\u{2212}' => '-',
        '\u{a0}' | '\u{2002}'..='\u{200a}' | '\u{202f}' | '\u{205f}' | '\u{3000}' => ' ',
        other => other,
    }
}

fn punctuation(text: &str, old: &str, new: &str) -> Vec<Change> {
    // Byte offsets of each character of the file.
    let (chars, at): (Vec<char>, Vec<usize>) = text.char_indices().map(|(i, c)| (plain(c), i)).unzip();
    let wanted: Vec<char> = old.chars().map(plain).collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i + wanted.len() <= chars.len() {
        if chars[i..i + wanted.len()] == wanted[..] {
            let end = at.get(i + wanted.len()).copied().unwrap_or(text.len());
            found.push((at[i], end, new.to_string()));
            i += wanted.len();
        } else {
            i += 1;
        }
    }
    found
}

fn indent(line: &str) -> &str {
    &line[..line.len() - line.trim_start().len()]
}

/// Whole lines that are equal once trailing space (and, with `shifted`, indentation) is ignored. A shifted
/// block counts only if every line is moved the same way, and `new` is moved with it.
fn by_lines(text: &str, old: &str, new: &str, shifted: bool) -> Vec<Change> {
    let newline = old.ends_with('\n');
    let wanted: Vec<&str> = old.strip_suffix('\n').unwrap_or(old).split('\n').collect();
    let Some(first) = wanted.iter().position(|l| !l.trim().is_empty()) else { return Vec::new() };
    let mut start = 0;
    let lines: Vec<(usize, &str)> = text
        .split_inclusive('\n')
        .map(|l| {
            start += l.len();
            (start - l.len(), l.strip_suffix('\n').unwrap_or(l))
        })
        .collect();
    let key = |l: &str| {
        let l = if shifted { l.trim() } else { l.trim_end() };
        l.chars().map(plain).collect::<String>()
    };
    let keys: Vec<String> = wanted.iter().map(|l| key(l)).collect();
    let mut found = Vec::new();
    let mut i = 0;
    while i + wanted.len() <= lines.len() {
        let window = &lines[i..i + wanted.len()];
        if window.iter().zip(&keys).any(|(l, k)| key(l.1) != *k) {
            i += 1;
            continue;
        }
        let mut replacement = new.to_string();
        if shifted {
            let (from, to) = (indent(wanted[first]), indent(window[first].1));
            let moved = |line: &str| match line.strip_prefix(from) {
                Some(rest) => Some(format!("{to}{rest}")),
                None if line.trim().is_empty() => Some(line.to_string()),
                None => None,
            };
            let consistent = window.iter().zip(&wanted).all(|(l, w)| w.trim().is_empty() || moved(w).is_some_and(|m| indent(&m) == indent(l.1)));
            let all: Option<Vec<String>> = new.split('\n').map(|l| if l.trim().is_empty() { Some(l.to_string()) } else { moved(l) }).collect();
            match all {
                Some(all) if consistent => replacement = all.join("\n"),
                _ => {
                    i += 1;
                    continue;
                }
            }
        }
        let last = window[window.len() - 1];
        let mut end = last.0 + last.1.len();
        if newline && text[end..].starts_with('\n') {
            end += 1;
        }
        // The new text ends the way the old one did.
        found.push((window[0].0, end, replacement));
        i += wanted.len();
    }
    found
}

/// `text` without read's line numbers, if every non-blank line has one.
fn unnumbered(text: &str) -> Option<String> {
    let mut any = false;
    let lines: Option<Vec<&str>> = text
        .split('\n')
        .map(|line| {
            if line.trim().is_empty() {
                return Some(line);
            }
            let rest = line.trim_start();
            let after = rest.trim_start_matches(|c: char| c.is_ascii_digit());
            if after.len() == rest.len() {
                return None;
            }
            any = true;
            after.strip_prefix(" | ").or_else(|| after.strip_prefix(" |").filter(|r| r.is_empty()))
        })
        .collect();
    lines.filter(|_| any).map(|l| l.join("\n"))
}

/// The places `old` means, from the strictest way of matching that finds any.
fn places(text: &str, old: &str, new: &str) -> (Vec<Change>, Option<&'static str>) {
    let found = exact(text, old, new);
    if !found.is_empty() {
        return (found, None);
    }
    let found = punctuation(text, old, new);
    if !found.is_empty() {
        return (found, Some("typographic punctuation"));
    }
    let found = by_lines(text, old, new, false);
    if !found.is_empty() {
        return (found, Some("trailing whitespace"));
    }
    if let Some(bare) = unnumbered(old) {
        let new = unnumbered(new).unwrap_or_else(|| new.to_string());
        let (found, _) = places(text, &bare, &new);
        if !found.is_empty() {
            return (found, Some("line numbers in old"));
        }
    }
    (by_lines(text, old, new, true), Some("indentation"))
}

const HINT_LINES: usize = 12;
const WHOLE_FILE_LINES: usize = 40;

fn numbered(lines: &[&str], from: usize, to: usize) -> String {
    lines[from..to].iter().enumerate().map(|(i, l)| format!("{:>5} | {}", from + i + 1, l.chars().take(200).collect::<String>())).collect::<Vec<_>>().join("\n")
}

/// The current lines closest to `old`, so the next try needs no read.
fn closest(text: &str, old: &str, new: &str) -> String {
    let lines: Vec<&str> = text.lines().collect();
    let mut hint = String::new();
    if new.trim().len() >= 20 && text.contains(new) {
        hint.push_str("\nThe new text is already in the file, so this edit may be done.");
    }
    if lines.is_empty() {
        return hint + "\nThe file is empty; use write.";
    }
    if lines.len() <= WHOLE_FILE_LINES {
        return format!("{hint}\nThe file now:\n{}", numbered(&lines, 0, lines.len()));
    }
    let pairs = |s: &str| s.trim().as_bytes().windows(2).map(|w| (w[0], w[1])).collect::<std::collections::HashSet<_>>();
    let bare = unnumbered(old).unwrap_or_else(|| old.to_string());
    let wanted: Vec<&str> = bare.lines().collect();
    // The longest line of `old` says the most; the window starts where that line would put it.
    let Some((at, longest)) = wanted.iter().enumerate().max_by_key(|(_, l)| l.trim().len()) else { return hint };
    let mine = pairs(longest);
    let score = |l: &str| {
        let theirs = pairs(l);
        let shared = mine.intersection(&theirs).count();
        shared * 200 / (mine.len() + theirs.len()).max(1)
    };
    match lines.iter().enumerate().map(|(i, l)| (score(l), i)).max_by_key(|&(s, i)| (s, std::cmp::Reverse(i))) {
        Some((s, i)) if s >= 50 => {
            let from = i.saturating_sub(at + 2);
            let to = (from + HINT_LINES).min(lines.len());
            format!("{hint}\nThe closest lines in the file now:\n{}", numbered(&lines, from, to))
        }
        _ => format!("{hint}\nNothing in the file is like it. Next: read the file"),
    }
}

/// Applies every edit in memory. `show`: whether the file's text may be quoted in an error.
fn plan(source: &str, edits: &[Edit], rel: &str, show: bool) -> Result<Plan, String> {
    // Read shows LF, so a file that is CRLF throughout is matched as LF and written back as CRLF. In a mixed one
    // the text stays as written.
    let crlf = source.contains("\r\n") && source.matches("\r\n").count() == source.matches('\n').count();
    let lf = |s: &str| if crlf { s.replace("\r\n", "\n") } else { s.to_string() };
    let mut text = lf(source);
    let (mut shown, mut loose) = (String::new(), None);
    for (i, edit) in edits.iter().enumerate() {
        let which = if edits.len() > 1 { format!("edit {} of {} (nothing was written): ", i + 1, edits.len()) } else { String::new() };
        let (old, new) = (lf(edit.old), lf(edit.new));
        if old.is_empty() {
            return Err(format!("{which}old text is empty; to create a file or replace all of it use write"));
        }
        if old == new {
            return Err(format!("{which}old and new are the same, so there is nothing to change"));
        }
        let (found, how) = places(&text, &old, &new);
        if found.is_empty() {
            let hint = if show { closest(&text, &old, &new) } else { String::new() };
            return Err(format!("{which}old text not found in {rel}; it must match the file, indentation included{hint}"));
        }
        if found.len() > 1 && !edit.all {
            let mut at: Vec<String> = found.iter().take(5).map(|c| (text[..c.0].matches('\n').count() + 1).to_string()).collect();
            if found.len() > 5 {
                at.push("...".into());
            }
            return Err(format!("{which}old text occurs {} times in {rel} (lines {}); include more surrounding lines, or set replace_all", found.len(), at.join(", ")));
        }
        shown.push_str(&preview('-', &text[found[0].0..found[0].1]));
        shown.push_str(&preview('+', &found[0].2));
        if found.len() > 1 {
            shown.push_str(&format!("\n({} places)", found.len()));
        }
        loose = how.or(loose);
        // From the end, so earlier offsets stay true.
        for (from, to, with) in found.into_iter().rev() {
            text.replace_range(from..to, &with);
        }
    }
    let text = if crlf { text.replace('\n', "\r\n") } else { text };
    Ok(Plan { text, shown, loose })
}

fn run(call: &mut Call, args: &Value) -> Result<String, String> {
    let path = arg(args, "path")?;
    let edits = edits(args)?;
    let asked: String = edits.iter().map(|e| format!("{}{}", preview('-', e.old), preview('+', e.new))).collect();
    let all = if edits.iter().any(|e| e.all) { " (every occurrence)" } else { "" };
    // Outside the project the yes comes first, with the model's text: nothing of the file may be probed before it.
    let place = call.place("edit", path, Action::Edit, |p| format!("edit {p}, outside the project? /undo does not cover it.{all}{asked}"))?;
    let rel = &place.rel;
    if place.inside && call.chat.policy.denies(Action::Edit, &place.name) {
        call.permit(Action::Edit, &place.name, Risk::Routine, "")?;
    }
    let read = || {
        let (target, meta) = checked_file(&place.base, rel)?;
        if hard_linked(&target, &meta) {
            return Err(format!("{rel} is hard-linked; refusing to write it"));
        }
        if meta.len() > MAX_BYTES {
            return Err(format!("{rel} is too large to edit ({} bytes)", meta.len()));
        }
        let source = fs::read_to_string(&target).map_err(|e| format!("{rel}: {e}"))?;
        Ok((target, source))
    };
    let (_, source) = read()?;
    let planned = plan(&source, &edits, rel, call.may_show(&place))?;
    // Outside, the yes was given to the model's text, so only exactly that may be applied.
    if let (false, Some(how)) = (place.inside, planned.loose) {
        return Err(format!("outside the project old must match exactly, and it differs ({how}); nothing was written. Next: read the file and copy the text"));
    }
    if place.inside {
        let many = if edits.len() > 1 { format!(" ({} replacements)", edits.len()) } else { String::new() };
        let question = format!("edit {}{many}?{}", place.name, planned.shown);
        call.chat.permit_change(Action::Edit, &place.name, Risk::Routine, &question, &mut *call.approve, call.cancel)?;
        call.chat.keep_before()?;
    }
    // Again: the file may have changed while the user was asked.
    let (target, now) = read()?;
    if now != source {
        return Err(format!("{rel} changed while the edit was being approved; nothing was written. Next: read it again"));
    }
    fs::write(target, planned.text).map_err(|e| format!("{rel}: {e}"))?;
    let mut done = if edits.len() > 1 { format!("edited {rel}: {} replacements", edits.len()) } else { format!("edited {rel}") };
    if let Some(how) = planned.loose {
        done.push_str(&format!(" (matched despite {how})"));
    }
    if !place.inside {
        return Ok(format!("{}: {done}", place.name));
    }
    let name = place.name.clone();
    done.push_str(&call.chat.lint(rel));
    Ok(done + &call.chat.after_edit(&name, call.cancel))
}
