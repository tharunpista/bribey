//! API keys for routes. Lookup order: the environment variable, then the vault unlocked at startup.
//! The names of stored keys are kept in a plain index (names only, never values) so readiness can be shown
//! without asking for the passphrase.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Mutex, MutexGuard, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use bribey_vault::SecretString;

/// Unlocked keys are dropped (and so wiped) after this long without a vault hit.
const IDLE: Duration = Duration::from_secs(30 * 60);

struct Cache {
    keys: BTreeMap<String, SecretString>,
    last_used: Instant,
    /// Set once keys have been locked or expired, until the next unlock.
    locked: bool,
}

impl Cache {
    fn new() -> Self {
        Self {
            keys: BTreeMap::new(),
            last_used: Instant::now(),
            locked: false,
        }
    }

    fn unlock(&mut self, map: BTreeMap<String, SecretString>, now: Instant) {
        *self = Self {
            keys: map,
            last_used: now,
            locked: false,
        };
    }

    fn lock(&mut self) {
        self.locked |= !self.keys.is_empty();
        self.keys.clear();
    }

    // shortcut: expiry is lazy (checked on lookup), add a timer thread if keys must leave memory while idle.
    fn expire(&mut self, now: Instant) {
        if now.saturating_duration_since(self.last_used) >= IDLE {
            self.lock();
        }
    }

    fn get(&mut self, name: &str, now: Instant) -> Option<SecretString> {
        self.expire(now);
        let key = clean(self.keys.get(name)?.expose())?;
        self.last_used = now;
        Some(key)
    }
}

/// A poisoned mutex is still used, so that locking can never silently skip the wipe.
fn cache() -> MutexGuard<'static, Cache> {
    static CACHE: OnceLock<Mutex<Cache>> = OnceLock::new();
    CACHE
        .get_or_init(|| Mutex::new(Cache::new()))
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
}

/// A pasted key often ends in \r or spaces; a key with other control characters is refused.
fn clean(v: &str) -> Option<SecretString> {
    let t = v.trim();
    (!t.is_empty() && t.chars().all(|c| c.is_ascii_graphic()))
        .then(|| SecretString::new(t.to_string()))
}

/// Puts the decrypted vault contents in memory for this process only.
pub fn unlock(map: BTreeMap<String, SecretString>) {
    cache().unlock(map, Instant::now());
}

/// Wipes every unlocked key. Environment variables are not affected.
pub fn lock() {
    cache().lock();
}

/// The key for `name`: environment first, then the unlocked vault. The returned copy is wiped on drop.
/// Every call checks the idle expiry; environment keys never expire.
pub fn lookup_secret(name: &str) -> Option<SecretString> {
    let now = Instant::now();
    cache().expire(now);
    let env = std::env::var(name).ok().map(SecretString::new);
    env.and_then(|v| clean(v.expose()))
        .or_else(|| cache().get(name, now))
}

/// `lookup_secret` as a plain `String`, which is NOT wiped on drop. Only for callers that must hand the
/// key to an API taking `String` (HTTP headers).
pub fn lookup(name: &str) -> Option<String> {
    lookup_secret(name).map(|k| k.expose().to_string())
}

/// What to tell the user when `lookup` finds nothing for `name`.
pub fn missing_hint(name: &str) -> String {
    if stored_names().iter().any(|n| n == name) && !vault_key_unlocked(name) {
        "the key is stored in the encrypted vault, but this process has not unlocked it; run from a terminal or set BRIBEY_VAULT_PASSPHRASE".into()
    } else {
        format!("run `bribey key set {name}`")
    }
}

/// Whether this process can retrieve the stored key now. Does not return or log the key.
pub fn usable(name: &str) -> bool {
    lookup_secret(name).is_some()
}

fn vault_key_unlocked(name: &str) -> bool {
    let now = Instant::now();
    let mut state = cache();
    state.expire(now);
    state.keys.contains_key(name)
}

/// The user's home folder: `HOME`, and on Windows `USERPROFILE` when `HOME` is unset.
pub fn user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| {
            if cfg!(windows) {
                std::env::var_os("USERPROFILE")
            } else {
                None
            }
        })
        .map(PathBuf::from)
}

/// The per-user settings folder: `%APPDATA%\bribey` on Windows, `~/.config/bribey` on Linux and macOS. macOS keeps
/// the Linux path (not `~/Library/Application Support`) so one documented path works and nothing has to move.
pub fn config_dir() -> Option<PathBuf> {
    if cfg!(windows) {
        std::env::var_os("APPDATA").map(|d| PathBuf::from(d).join("bribey"))
    } else {
        user_home().map(|h| h.join(".config").join("bribey"))
    }
}

/// `$BRIBEY_HOME`, else `config_dir()`.
pub fn home() -> Option<PathBuf> {
    std::env::var_os("BRIBEY_HOME")
        .map(PathBuf::from)
        .or_else(config_dir)
}

fn index_path() -> Option<PathBuf> {
    home().map(|h| h.join("keys.txt"))
}

/// Names of keys stored in the vault, from the names-only index.
pub fn stored_names() -> Vec<String> {
    index_path()
        .and_then(|p| std::fs::read_to_string(p).ok())
        .map(|s| {
            s.lines()
                .map(str::trim)
                .filter(|l| !l.is_empty())
                .map(String::from)
                .collect()
        })
        .unwrap_or_default()
}

/// Rewrites the names-only index. Holds names, never values.
pub fn write_index(names: &[String]) -> std::io::Result<()> {
    let Some(path) = index_path() else {
        return Ok(());
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, names.join("\n") + "\n")
}

/// True when a key name exists in the environment or vault index. Use usable before a request.
pub fn available(name: &str) -> bool {
    std::env::var(name).map(|v| !v.is_empty()).unwrap_or(false)
        || stored_names().iter().any(|n| n == name)
}

#[cfg(test)]
mod tests {
    use super::*;

    const NAME: &str = "BRIBEY_TEST_ONLY_KEY";

    fn map() -> BTreeMap<String, SecretString> {
        BTreeMap::from([(NAME.to_string(), SecretString::new(" sk-test\r".into()))])
    }

    // The only test that touches the process-wide cache.
    #[test]
    fn after_lock_lookup_is_none() {
        unlock(map());
        assert_eq!(lookup(NAME).as_deref(), Some("sk-test"));
        lock();
        assert!(lookup(NAME).is_none());
        assert!(cache().keys.is_empty());
    }

    #[test]
    fn after_idle_expiry_lookup_is_none_and_use_extends_it() {
        let start = Instant::now();
        let mut c = Cache::new();
        c.unlock(map(), start);
        let used = start + IDLE - Duration::from_secs(1);
        assert!(c.get(NAME, used).is_some());
        assert!(c.get(NAME, used + IDLE - Duration::from_secs(1)).is_some());
        assert!(c.get(NAME, used + IDLE * 2).is_none());
        assert!(c.keys.is_empty() && c.locked);
    }
}
