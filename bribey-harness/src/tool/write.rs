//! `write`: a new file, or the whole of an existing one.

use std::fs;
use std::io::Write;

use serde_json::{json, Value};

use super::{arg, flag, object, Call, Def};
use crate::permission::{Action, Mode, Risk};
use crate::tools::{checked, checked_file, hard_linked, preview};

pub(super) const DEF: Def = Def {
    name: "write",
    description: || "Create a file with the complete content (any path; ~/ works; folders are made). To replace an existing file set overwrite true; to change part of one use edit. Write the whole file: no placeholders.",
    schema: || {
        object(
            json!({
                "path": {"type": "string", "description": "File to write"},
                "content": {"type": "string", "description": "The complete file"},
                "overwrite": {"type": "boolean", "description": "Needed to replace an existing file"},
            }),
            &["path", "content"],
        )
    },
    read_only: false,
    run,
};

fn exists_error(rel: &str) -> String {
    format!("{rel} exists; use edit, or set overwrite to true")
}

fn run(call: &mut Call, args: &Value) -> Result<String, String> {
    let path = arg(args, "path")?;
    let content = arg(args, "content")?;
    let overwrite = flag(args, "overwrite");
    let place = call.place("write", path, Action::Write, |p| format!("write {p} ({} bytes), outside the project? /undo does not cover it.{}", content.len(), preview('+', content)))?;
    let rel = &place.rel;
    let exists = fs::symlink_metadata(place.base.join(rel)).is_ok();
    if exists && !overwrite {
        return Err(exists_error(rel));
    }
    if place.inside {
        let automatic = matches!(call.chat.mode(), Mode::AcceptEdits | Mode::DontAsk);
        // Replacing a file is also an edit, so a rule that denies editing it applies.
        if exists && (automatic || call.chat.policy.denies(Action::Edit, &place.name)) {
            call.permit(Action::Edit, &place.name, Risk::Routine, &format!("edit {rel}?"))?;
        }
        let verb = if exists { "overwrite" } else { "create" };
        let question = format!("{verb} {rel} ({} bytes)?{}", content.len(), preview('+', content));
        let risk = if exists { Risk::Overwrite } else { Risk::Routine };
        call.chat.permit_change(Action::Write, &place.name, risk, &question, &mut *call.approve, call.cancel)?;
        call.chat.keep_before()?;
    }
    let fail = |e: std::io::Error| format!("{rel}: {e}");
    // `exists` as seen before the question: a file that appeared meanwhile is never replaced.
    if exists {
        let (target, meta) = checked_file(&place.base, rel)?;
        if hard_linked(&target, &meta) {
            return Err(format!("{rel} is hard-linked; refusing to write it"));
        }
        fs::write(target, content).map_err(fail)?;
    } else {
        let target = checked(&place.base, rel)?;
        if let Some(parent) = target.parent() {
            fs::create_dir_all(parent).map_err(fail)?;
        }
        checked(&place.base, rel)?; // again, now that the parents exist
        // create_new is atomic: it never overwrites and never follows a link at the final name.
        let mut file = match fs::OpenOptions::new().write(true).create_new(true).open(&target) {
            Ok(file) => file,
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => return Err(exists_error(rel)),
            Err(e) => return Err(fail(e)),
        };
        if let Err(e) = file.write_all(content.as_bytes()) {
            let _ = fs::remove_file(&target);
            return Err(fail(e));
        }
    }
    let done = format!("{} {rel}", if exists { "overwrote" } else { "created" });
    if !place.inside {
        return Ok(format!("{}: {done}", place.name));
    }
    let name = place.name.clone();
    let lint = call.chat.lint(rel);
    Ok(done + &lint + &call.chat.after_edit(&name, call.cancel))
}
