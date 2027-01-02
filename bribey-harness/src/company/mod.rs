//! The CEO agent's records (docs/design/HARNESS-MASTER.md 10.13): work items, specialists, routing and the skill
//! library. Only `ceo` calls a model or runs a task; the rest is data and rules.
//!
//! Every function takes the `company` folder; callers pass `dir()`.

pub mod ceo;
pub mod library;
pub mod learning;
pub mod router;
pub mod specialists;
pub mod work;

use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// `<BRIBEY_HOME>/company`.
pub fn dir() -> Option<PathBuf> {
    crate::permission::home().map(|h| h.join("company"))
}

fn valid_name(name: &str) -> bool {
    !name.is_empty() && name.len() <= 64 && name.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_')
}

/// Refuses text that looks like it holds a key. The error never repeats the text.
// shortcut: a short pattern list; replace with the 10.12 row 1 scanner once it exists.
fn no_secrets(field: &str, text: &str) -> Result<(), String> {
    static KEYS: std::sync::OnceLock<regex::Regex> = std::sync::OnceLock::new();
    let keys = KEYS.get_or_init(|| {
        regex::Regex::new(concat!(
            r"\bsk-[A-Za-z0-9_-]{16,}|\bAKIA[0-9A-Z]{16}\b|\bgh[pousr]_[A-Za-z0-9]{20,}|\bgithub_pat_[A-Za-z0-9_]{20,}",
            r"|\bAIza[0-9A-Za-z_-]{35}|\bxox[baprs]-[A-Za-z0-9-]{10,}|\bnvapi-[A-Za-z0-9_-]{20,}|-----BEGIN [A-Z ]*PRIVATE KEY-----",
        ))
        .expect("fixed pattern")
    });
    if keys.is_match(text) {
        return Err(format!("{field} looks like it holds a key or token; remove it"));
    }
    Ok(())
}

/// Options for a file only its owner can read. On Windows it is private only through its folder.
fn private() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn create_new(path: &Path, text: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut file = private().write(true).create_new(true).open(path)?;
    file.write_all(text.as_bytes())?;
    file.sync_all()
}

#[cfg(test)]
fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("ceo-company-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("scratch dir");
    dir
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keys_are_refused_without_being_echoed_and_plain_words_pass() {
        let key = format!("sk-{}", "a1".repeat(12));
        let err = no_secrets("request", &format!("use {key} please")).unwrap_err();
        assert!(!err.contains(&key), "{err}");
        assert!(no_secrets("request", "-----BEGIN RSA PRIVATE KEY-----").is_err());
        assert!(no_secrets("request", "fix the task-scheduler-retry-logic and the AKIA docs").is_ok());
    }
}
