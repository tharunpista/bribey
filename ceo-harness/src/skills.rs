//! Skills are data, not code: a TOML file with a name, a version, the words that trigger it, the
//! checks it expects, and guidance text. They are read from disk on every run, so editing a file updates
//! the next run. A skill cannot grant itself tools or paths: those come from the task contract.

use std::fs;
use std::path::Path;

use serde::Deserialize;

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub version: u32,
    pub description: String,
    #[serde(default)]
    pub triggers: Vec<String>,
    #[serde(default)]
    pub guidance: String,
}

pub fn load_dir(dir: &Path) -> Result<Vec<Skill>, String> {
    let mut out = Vec::new();
    let entries = fs::read_dir(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for entry in entries {
        let path = entry.map_err(|e| e.to_string())?.path();
        if path.extension().and_then(|e| e.to_str()) != Some("toml") {
            continue;
        }
        let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
        let skill: Skill = toml::from_str(&text).map_err(|e| format!("{}: {e}", path.display()))?;
        out.push(skill);
    }
    out.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(out)
}

/// Skills whose trigger words appear in the goal. Matching is case-insensitive whole-word.
pub fn select<'a>(skills: &'a [Skill], goal: &str) -> Vec<&'a Skill> {
    let words: Vec<String> = goal
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(|w| w.to_lowercase())
        .collect();
    skills
        .iter()
        .filter(|s| s.triggers.iter().any(|t| words.contains(&t.to_lowercase())))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn skill(name: &str, triggers: &[&str]) -> Skill {
        Skill {
            name: name.into(),
            version: 1,
            description: String::new(),
            triggers: triggers.iter().map(|s| s.to_string()).collect(),
            guidance: String::new(),
        }
    }

    #[test]
    fn selects_on_whole_words_case_insensitively() {
        let skills = vec![skill("fix", &["fix", "bug"]), skill("add", &["implement"])];
        let picked = select(&skills, "Fix the BUG in calc.py");
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].name, "fix");
        assert!(select(&skills, "prefix-only words like prefixing").is_empty());
    }

    #[test]
    fn loads_toml_skills_from_a_directory() {
        let dir = std::env::temp_dir().join(format!("ceo-skills-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("fix.toml"), "name = \"fix\"\nversion = 2\ndescription = \"d\"\ntriggers = [\"fix\"]\nguidance = \"g\"\n").unwrap();
        let loaded = load_dir(&dir).unwrap();
        assert_eq!(loaded[0].version, 2);
        fs::write(dir.join("bad.toml"), "name = 5").unwrap();
        assert!(load_dir(&dir).is_err());
        let _ = fs::remove_dir_all(&dir);
    }
}
