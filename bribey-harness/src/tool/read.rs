//! `read`: a page of a file, or the tree of a folder.

use std::fs;
use std::io::{BufRead, BufReader, Read};

use serde_json::{json, Value};

use super::{arg, object, Call, Def};
use crate::permission::{Action, Risk};
use crate::tools::{checked, checked_file};

const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;
const MAX_IMAGE_BYTES: u64 = 10 * 1024 * 1024;
const MAX_LINES: u64 = 2000;
const MAX_LINE_BYTES: usize = 2000;

pub(super) const DEF: Def = Def {
    name: "read",
    description: || "Show a file with line numbers, or the tree of a folder (any path; ~/ works; \".\" is the project). Read a file before editing it. Each line starts with its number and \" | \", which are not part of the file: leave them out of edit's old and new. A long file ends with the offset of the next page: pass it as offset. A .png, .jpg or .webp gives the image.",
    schema: || {
        object(
            json!({
                "path": {"type": "string", "description": "File or folder"},
                "offset": {"type": "integer", "description": "First line to show, from 1"},
                "limit": {"type": "integer", "description": "Most lines to show (default and cap 2000)"},
                "depth": {"type": "integer", "description": "For a folder: levels to show, 1 to 6"},
            }),
            &["path"],
        )
    },
    read_only: true,
    run,
};

fn run(call: &mut Call, args: &Value) -> Result<String, String> {
    let path = match args.get("path") {
        None | Some(Value::Null) => ".",
        Some(_) => arg(args, "path")?,
    };
    if let Some((folder, name)) = call.chat.saved_output(path) {
        call.chat.logged = true;
        call.chat.policy.record("read", path, "allow", "saved output")?;
        return file(call, &folder.root, &name, args);
    }
    let place = call.place("read", path, Action::Read, |p| format!("read {p}, outside the project?"))?;
    if place.inside {
        let name = if place.name.is_empty() { "." } else { &place.name };
        call.permit(Action::Read, name, Risk::Routine, &format!("read {name}?"))?;
    }
    let full = checked(&place.base, &place.rel)?;
    let done = if full.is_dir() { list(call, &place, args) } else { file(call, &place.base, &place.rel, args) };
    match done {
        Ok(text) if !place.inside => Ok(format!("{}: {text}", place.name)),
        other => other,
    }
}

/// The tree comes from the lister the coding run uses, so rules and hidden names are the same in both.
fn list(call: &mut Call, place: &super::Place, args: &Value) -> Result<String, String> {
    if place.inside {
        call.chat.hide_unreadable(call.cancel)?;
    }
    let text = call.chat.list(&place.base, &place.rel, args.get("depth"))?;
    Ok(call.bounded(text))
}

fn file(call: &mut Call, base: &std::path::Path, rel: &str, args: &Value) -> Result<String, String> {
    let (path, meta) = checked_file(base, rel)?;
    if meta.len() > MAX_FILE_BYTES {
        return Err(format!("{rel} is too large to read ({} bytes). Next: use shell (head, tail, grep) on it", meta.len()));
    }
    let fail = |e: std::io::Error| format!("{rel}: {e}");
    if bribey_providers::image::is_image_path(rel) {
        if meta.len() > MAX_IMAGE_BYTES {
            return Err(format!("{rel} is too large to read ({} bytes)", meta.len()));
        }
        return bribey_providers::image::read(rel, &fs::read(path).map_err(fail)?, call.chat.vision());
    }
    let mut start = Vec::new();
    fs::File::open(&path).and_then(|f| f.take(8192).read_to_end(&mut start)).map_err(fail)?;
    if start.contains(&0) {
        return Err(format!("{rel} is a binary file ({} bytes); read shows text only. Next: inspect it with shell (file, xxd | head)", meta.len()));
    }
    page(BufReader::new(fs::File::open(&path).map_err(fail)?), args, call.limit()).map_err(fail)
}

/// The next line without its end, holding at most `MAX_LINE_BYTES + 4` of it; None at the end.
fn next_line(from: &mut impl BufRead) -> std::io::Result<Option<Vec<u8>>> {
    let (mut line, mut any) = (Vec::new(), false);
    loop {
        let chunk = from.fill_buf()?;
        if chunk.is_empty() {
            return Ok(any.then_some(line));
        }
        any = true;
        let end = chunk.iter().position(|&b| b == b'\n');
        let part = &chunk[..end.unwrap_or(chunk.len())];
        let room = (MAX_LINE_BYTES + 4).saturating_sub(line.len());
        line.extend_from_slice(&part[..part.len().min(room)]);
        let used = part.len() + usize::from(end.is_some());
        from.consume(used);
        if end.is_some() {
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(Some(line));
        }
    }
}

/// The lines `offset` and `limit` ask for, numbered, in at most `max_bytes`, ending with where the next page
/// starts.
pub(super) fn page(mut from: impl BufRead, args: &Value, max_bytes: usize) -> std::io::Result<String> {
    // Room for the marker line.
    let room = max_bytes.saturating_sub(80).max(80);
    let number = |key: &str| args.get(key).and_then(Value::as_u64);
    // `start` and `end` are older names.
    let first = number("offset").or_else(|| number("start")).unwrap_or(1).max(1);
    let limit = number("limit").or_else(|| number("end").map(|end| end.saturating_sub(first - 1))).unwrap_or(MAX_LINES).min(MAX_LINES);
    let (mut out, mut total, mut next, mut full) = (String::new(), 0u64, first, false);
    while let Some(bytes) = next_line(&mut from)? {
        total += 1;
        if total < first || total >= first.saturating_add(limit) || full {
            continue;
        }
        let mut shown = String::from_utf8_lossy(&bytes).into_owned();
        let mut fits = shown.len().min(MAX_LINE_BYTES).min(room.saturating_sub(30));
        while !shown.is_char_boundary(fits) {
            fits -= 1;
        }
        if fits < shown.len() {
            shown.truncate(fits);
            shown.push_str(" [line cut]");
        }
        let row = format!("{total:>5} | {shown}\n");
        if !out.is_empty() && out.len() + row.len() > room {
            full = true;
            continue;
        }
        out.push_str(&row);
        next = total + 1;
    }
    if total == 0 {
        return Ok("[empty file]".into());
    }
    if first > total {
        return Ok(format!("[offset {first} is past the end: the file has {total} lines]"));
    }
    if next <= total {
        out.push_str(&format!("[{} more lines; offset {next}]\n", total - next + 1));
    }
    Ok(out)
}
