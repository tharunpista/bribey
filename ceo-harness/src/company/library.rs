//! The skill library: one file per skill in `library/`, TOML front matter between `+++` lines, then the body.
//! Only approved skills with a reviewer are ever handed out, so a draft cannot reach a prompt.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::{no_secrets, valid_name};

pub const MAX_BODY_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Draft,
    Approved,
    Rejected,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Meta {
    pub name: String,
    #[serde(default)]
    pub source_url: String,
    #[serde(default)]
    pub source_note: String,
    pub fetched_at: String,
    #[serde(default)]
    pub reviewed_by: String,
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Skill {
    pub meta: Meta,
    pub body: String,
}

fn file(company: &Path, name: &str) -> Result<PathBuf, String> {
    if !valid_name(name) {
        return Err("skill names use a-z, 0-9 and _".into());
    }
    Ok(company.join("library").join(format!("{name}.md")))
}

/// The rules every skill meets, on write and on every load.
fn check(skill: &Skill) -> Result<(), String> {
    let m = &skill.meta;
    if m.source_url.trim().is_empty() && m.source_note.trim().is_empty() {
        return Err("a skill needs its source: source_url or source_note".into());
    }
    if m.fetched_at.trim().is_empty() {
        return Err("a skill needs fetched_at".into());
    }
    if skill.body.len() > MAX_BODY_BYTES {
        return Err(format!("the skill body is over {MAX_BODY_BYTES} bytes"));
    }
    // A newline can be written as a multi-line string holding `+++`, which would end the front matter early.
    if [&m.source_url, &m.source_note, &m.fetched_at, &m.reviewed_by].iter().any(|t| t.chars().any(char::is_control)) {
        return Err("source, date and reviewer must each be one line".into());
    }
    for text in [&m.source_url, &m.source_note, &m.fetched_at, &m.reviewed_by, &skill.body] {
        no_secrets("the skill", text)?;
    }
    Ok(())
}

fn render(skill: &Skill) -> Result<String, String> {
    let front = toml::to_string(&skill.meta).map_err(|e| e.to_string())?;
    Ok(format!("+++\n{front}+++\n{}", skill.body))
}

fn read(path: &Path) -> Result<Skill, String> {
    let text = fs::read_to_string(path).map_err(|e| e.to_string())?.replace("\r\n", "\n");
    let (front, body) = text.strip_prefix("+++\n").and_then(|t| t.split_once("\n+++\n")).ok_or("no +++ front matter")?;
    let skill = Skill { meta: toml::from_str(front).map_err(|e| e.to_string())?, body: body.into() };
    if path.file_stem().and_then(|s| s.to_str()) != Some(skill.meta.name.as_str()) || !valid_name(&skill.meta.name) {
        return Err("name does not match the file name".into());
    }
    check(&skill)?;
    Ok(skill)
}

/// Saves a new draft. It never replaces a file, so a draft cannot overwrite an approved skill.
pub fn write_draft(company: &Path, name: &str, source_url: &str, source_note: &str, fetched_at: &str, body: &str) -> Result<(), String> {
    let path = file(company, name)?;
    let meta = Meta {
        name: name.into(),
        source_url: source_url.into(),
        source_note: source_note.into(),
        fetched_at: fetched_at.into(),
        reviewed_by: String::new(),
        status: Status::Draft,
    };
    let skill = Skill { meta, body: body.into() };
    check(&skill)?;
    super::create_new(&path, &render(&skill)?).map_err(|e| format!("{}: {e}", path.display()))
}

/// Draft to approved. Only a command a person runs may call this: never offer it to a model as a tool. The code
/// cannot tell who is calling, so that rule is the caller's to keep.
pub fn approve(company: &Path, name: &str, reviewed_by: &str) -> Result<(), String> {
    let path = file(company, name)?;
    if reviewed_by.trim().is_empty() {
        return Err("approval needs the reviewer's name".into());
    }
    let mut skill = read(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    if skill.meta.status != Status::Draft {
        return Err(format!("{name} is not a draft"));
    }
    skill.meta.status = Status::Approved;
    skill.meta.reviewed_by = reviewed_by.trim().into();
    check(&skill)?;
    // Write beside it and rename, so a crash cannot leave half a skill.
    let tmp = path.with_extension(format!("tmp{}", std::process::id()));
    super::create_new(&tmp, &render(&skill)?)
        .and_then(|()| fs::rename(&tmp, &path))
        .map_err(|e| format!("{}: {e}", path.display()))
}

/// The approved skills, and one message per unusable file. This is the only way to get a skill body.
pub fn approved(company: &Path) -> Result<(Vec<Skill>, Vec<String>), String> {
    let dir = company.join("library");
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let (mut out, mut errors) = (Vec::<Skill>::new(), Vec::new());
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if !path.extension().is_some_and(|e| e == "md") {
            continue;
        }
        match read(&path) {
            Ok(s) if s.meta.status != Status::Approved => {}
            Ok(s) if s.meta.reviewed_by.trim().is_empty() => errors.push(format!("{}: approved without reviewed_by", path.display())),
            Ok(s) => out.push(s),
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    out.sort_by(|a, b| a.meta.name.cmp(&b.meta.name));
    Ok((out, errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn draft(dir: &Path, name: &str) {
        write_draft(dir, name, "https://example.org/doc", "", "2027-01-01", "Use ? for errors.\n+++\nstill body\n").unwrap();
    }

    fn names(dir: &Path) -> Vec<String> {
        approved(dir).unwrap().0.into_iter().map(|s| s.meta.name).collect()
    }

    #[test]
    fn a_draft_is_hidden_until_a_named_reviewer_approves_it() {
        let dir = super::super::scratch("approve");
        draft(&dir, "rust");
        assert!(names(&dir).is_empty());
        for nobody in ["", "  \n"] {
            assert!(approve(&dir, "rust", nobody).is_err());
        }
        assert!(names(&dir).is_empty());
        approve(&dir, "rust", "sam").unwrap();
        let (skills, errors) = approved(&dir).unwrap();
        assert_eq!((skills[0].meta.reviewed_by.as_str(), errors.len()), ("sam", 0));
        assert_eq!(skills[0].body, "Use ? for errors.\n+++\nstill body\n");
        assert!(approve(&dir, "rust", "sam").is_err(), "not a draft any more");
        assert!(write_draft(&dir, "rust", "", "again", "d", "new").is_err(), "no overwrite");
        assert_eq!(names(&dir), ["rust"]);
    }

    #[test]
    fn hand_edits_cannot_skip_the_reviewer_and_rejected_stays_out() {
        let dir = super::super::scratch("edits");
        draft(&dir, "a");
        draft(&dir, "b");
        let path = |n: &str| dir.join("library").join(format!("{n}.md"));
        let edit = |n: &str, status: &str| {
            let text = fs::read_to_string(path(n)).unwrap().replace("\"draft\"", status);
            fs::write(path(n), text).unwrap();
        };
        edit("a", "\"approved\"");
        edit("b", "\"rejected\"");
        let (skills, errors) = approved(&dir).unwrap();
        assert_eq!((skills.len(), errors.len()), (0, 1), "{errors:?}");
        assert!(approve(&dir, "b", "sam").is_err());
        // A draft with a reviewer name typed in is still a draft.
        draft(&dir, "c");
        let text = fs::read_to_string(path("c")).unwrap().replace("reviewed_by = \"\"", "reviewed_by = \"me\"");
        fs::write(path("c"), text).unwrap();
        assert!(names(&dir).is_empty());
    }

    #[test]
    fn sources_sizes_names_and_secrets_are_checked() {
        let dir = super::super::scratch("refuse");
        let big = "x".repeat(MAX_BODY_BYTES + 1);
        assert!(write_draft(&dir, "a", " ", "", "d", "body").is_err(), "no source");
        assert!(write_draft(&dir, "a", "u", "", " ", "body").is_err(), "no fetched_at");
        assert!(write_draft(&dir, "a", "u", "", "d", &big).is_err(), "too big");
        assert!(write_draft(&dir, "../a", "u", "", "d", "body").is_err(), "path");
        assert!(write_draft(&dir, "a", "u", "", "d", &format!("ghp_{}", "a".repeat(36))).is_err(), "secret");
        assert!(!dir.join("library").exists());
        // A source note cannot forge front matter.
        assert!(write_draft(&dir, "a", "", "x\n+++\ny", "d", "body").is_err(), "multi-line note");
        write_draft(&dir, "a", "", "x\" status = \"approved", "d", &big[1..]).unwrap();
        assert!(names(&dir).is_empty());
        // A body that grows past the limit after approval is dropped on load.
        approve(&dir, "a", "sam").unwrap();
        assert_eq!(names(&dir), ["a"]);
        let path = dir.join("library/a.md");
        fs::write(&path, fs::read_to_string(&path).unwrap() + "y").unwrap();
        assert_eq!((names(&dir).len(), approved(&dir).unwrap().1.len()), (0, 1));
    }
}
