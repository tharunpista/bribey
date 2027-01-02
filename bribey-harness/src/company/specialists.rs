//! Specialists: user-written TOML files in `specialists/`. A file grants nothing by itself; the run that uses it
//! still goes through the harness's contract, sandbox and permission rules.

use std::fs;
use std::io;
use std::path::Path;

use serde::Deserialize;

use super::work::Tier;
use super::{no_secrets, valid_name};

const MAX_ROLE_CHARS: usize = 300;

#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Specialist {
    pub name: String,
    pub role: String,
    #[serde(default)]
    pub skills: Vec<String>,
    pub tools: Vec<String>,
    /// Single words that route a request here.
    #[serde(default)]
    pub keywords: Vec<String>,
    pub default_tier: Tier,
    pub max_cost_usd_per_task: f64,
    /// Acceptance checks, each an argv list.
    pub checks: Vec<Vec<String>>,
}

/// `approved` is the names from `library::approved`.
pub fn parse(text: &str, approved: &[String]) -> Result<Specialist, String> {
    no_secrets("the file", text)?;
    let s: Specialist = toml::from_str(text).map_err(|e| e.to_string())?;
    // The tier names are request tags, so a specialist cannot take them.
    if !valid_name(&s.name) || ["local", "standard", "high"].contains(&s.name.as_str()) {
        return Err("name must use a-z, 0-9 and _, and not be a tier name".into());
    }
    if s.role.trim().is_empty() || s.role.chars().count() > MAX_ROLE_CHARS {
        return Err(format!("role must be 1 to {MAX_ROLE_CHARS} characters"));
    }
    if let Some(skill) = s.skills.iter().find(|k| !approved.contains(k)) {
        return Err(format!("skill {skill:?} is not an approved skill in the library"));
    }
    // Not `tools::known`, which also accepts retired names.
    let registry = crate::tools::registry();
    if let Some(tool) = s.tools.iter().find(|t| !registry.iter().any(|r| r.name == **t)) {
        let why = crate::tools::refusal(tool, crate::tools::Context::Task).map_or(String::new(), |w| format!(": {w}"));
        return Err(format!("unknown tool {tool:?}{why}"));
    }
    if s.keywords.iter().any(|k| k.is_empty() || !k.chars().all(char::is_alphanumeric)) {
        return Err("each keyword must be one word".into());
    }
    if !(s.max_cost_usd_per_task.is_finite() && s.max_cost_usd_per_task > 0.0) {
        return Err("max_cost_usd_per_task must be more than 0".into());
    }
    // No check would mean nothing has to pass for Done.
    if s.checks.is_empty() {
        return Err("at least one check is required".into());
    }
    for argv in &s.checks {
        check_argv(argv)?;
    }
    Ok(s)
}

/// A check is a program and its arguments, never a shell or a shell string.
pub(super) fn check_argv(argv: &[String]) -> Result<(), String> {
    let program = argv.first().map(String::as_str).unwrap_or_default();
    if program.is_empty() || program.contains(char::is_whitespace) {
        return Err(format!("check {argv:?} must be an argv list: program, then one item per argument"));
    }
    let base = program.rsplit(['/', '\\']).next().unwrap_or_default().to_ascii_lowercase();
    if ["sh", "bash", "zsh", "dash", "fish", "cmd", "cmd.exe", "powershell", "powershell.exe", "pwsh"].contains(&base.as_str()) {
        return Err(format!("check {argv:?} runs a shell; name the program itself"));
    }
    Ok(())
}

/// The usable specialists, and one message per rejected file. A missing folder holds none.
pub fn load(company: &Path, approved: &[String]) -> Result<(Vec<Specialist>, Vec<String>), String> {
    let dir = company.join("specialists");
    let entries = match fs::read_dir(&dir) {
        Ok(e) => e,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(e) => return Err(format!("{}: {e}", dir.display())),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().is_some_and(|e| e == "toml") {
            paths.push(path);
        }
    }
    paths.sort();
    let (mut out, mut errors) = (Vec::<Specialist>::new(), Vec::new());
    for path in paths {
        let parsed = fs::read_to_string(&path).map_err(|e| e.to_string()).and_then(|t| parse(&t, approved));
        match parsed {
            Ok(s) if out.iter().any(|o| o.name == s.name) => errors.push(format!("{}: duplicate name {}", path.display(), s.name)),
            Ok(s) => out.push(s),
            Err(e) => errors.push(format!("{}: {e}", path.display())),
        }
    }
    Ok((out, errors))
}

#[cfg(test)]
mod tests {
    use super::*;

    const GOOD: &str = "name = \"backend\"\nrole = \"Server code.\"\nskills = [\"rust\"]\ntools = [\"read\", \"edit\", \"web\"]\nkeywords = [\"api\"]\ndefault_tier = \"local\"\nmax_cost_usd_per_task = 0.5\nchecks = [[\"cargo\", \"test\"]]\n";

    fn rust() -> Vec<String> {
        vec!["rust".into()]
    }

    #[test]
    fn a_good_file_loads_and_each_bad_one_is_rejected() {
        assert_eq!(parse(GOOD, &rust()).unwrap().name, "backend");
        assert!(parse(GOOD, &[]).is_err(), "unapproved skill");
        let long = format!("\"{}\"", "r".repeat(301));
        for (from, to) in [
            ("max_cost_usd_per_task = 0.5\n", ""),
            ("= 0.5", "= 0.0"),
            ("= 0.5", "= -1.0"),
            ("= 0.5", "= inf"),
            ("= 0.5", "= nan"),
            ("\"backend\"", "\"Back End\""),
            ("\"backend\"", "\"high\""),
            ("\"Server code.\"", long.as_str()),
            ("\"edit\"", "\"rm_rf\""),
            ("\"edit\"", "\"create_file\""),
            ("[\"api\"]", "[\"two words\"]"),
            ("[[\"cargo\", \"test\"]]", "[]"),
            ("[[\"cargo\", \"test\"]]", "[[]]"),
            ("[[\"cargo\", \"test\"]]", "[\"cargo test\"]"),
            ("[[\"cargo\", \"test\"]]", "[[\"cargo test\"]]"),
            ("[[\"cargo\", \"test\"]]", "[[\"/bin/sh\", \"-c\", \"cargo test\"]]"),
            ("role =", "api_key = \"x\"\nrole ="),
        ] {
            let bad = GOOD.replacen(from, to, 1);
            assert_ne!(bad, GOOD);
            assert!(parse(&bad, &rust()).is_err(), "{to:?} replacing {from:?}");
        }
    }

    #[test]
    fn one_bad_file_is_reported_and_the_rest_load() {
        let dir = super::super::scratch("specialists");
        assert_eq!(load(&dir, &[]).unwrap(), Default::default());
        let folder = dir.join("specialists");
        fs::create_dir_all(&folder).unwrap();
        fs::write(folder.join("a.toml"), GOOD).unwrap();
        fs::write(folder.join("b.toml"), GOOD).unwrap();
        fs::write(folder.join("c.toml"), "name = ").unwrap();
        let (good, errors) = load(&dir, &rust()).unwrap();
        assert_eq!((good.len(), errors.len()), (1, 2), "{errors:?}");
    }

    #[test]
    fn shipped_examples_load_with_an_empty_library() {
        for text in [
            include_str!("../../../docs/company-examples/frontend.toml"),
            include_str!("../../../docs/company-examples/backend.toml"),
            include_str!("../../../docs/company-examples/generic_reviewer.toml"),
        ] {
            let s = parse(text, &[]).unwrap();
            assert!(s.tools.iter().all(|t| crate::tools::refusal(t, crate::tools::Context::Task).is_none()), "{}", s.name);
        }
    }
}
