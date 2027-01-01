//! "Does this model answer?": one tiny completion per model, timed, with the results cached on disk.
//! The cache holds route, URL, model ids, outcomes and times. Never a key.

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::{ErrorKind, Profile, ProviderModel, Wire, endpoint};

pub const PROBE_TIMEOUT: Duration = Duration::from_secs(20);
/// A cached answer is trusted for a day.
const TTL_SECS: u64 = 24 * 3600;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Outcome {
    Works,
    TimedOut,
    RateLimited,
    Failed(String),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Probe {
    pub outcome: Outcome,
    pub ms: u64,
    pub at: u64,
}

impl Probe {
    /// Only success is reused. A failure may be a dropped network or a 5xx, so it is offered for checking again.
    pub fn fresh(&self, now: u64) -> bool {
        self.outcome == Outcome::Works && now.saturating_sub(self.at) < TTL_SECS
    }

    pub fn label(&self) -> String {
        let secs = self.ms as f64 / 1000.0;
        match &self.outcome {
            Outcome::Works => format!("works {secs:.1}s"),
            Outcome::TimedOut => format!("timed out after {secs:.0}s"),
            Outcome::RateLimited => "rate limited, not checked".into(),
            Outcome::Failed(why) => format!("failed: {why}"),
        }
    }
}

/// Sends one minimal completion. HTTP success counts as working: reasoning models can return empty text
/// at a low token limit, so the reply body is not judged.
pub fn probe(p: &Profile, model: &str, timeout: Duration, now: u64) -> Probe {
    let started = std::time::Instant::now();
    let outcome = (|| {
        let mut headers = p.auth_headers().map_err(|e| Outcome::Failed(e.message))?;
        let url = if p.wire == Wire::Anthropic {
            headers.push(("anthropic-version", "2023-06-01".into()));
            endpoint(&p.url, "/messages")
        } else {
            endpoint(&p.url, "/chat/completions")
        };
        let body = json!({"model": model, "max_tokens": 16, "messages": [{"role": "user", "content": "hi"}]});
        ProviderModel::new(p.clone(), timeout).http_post_once(&url, &body, &headers).map_err(|f| match f.kind {
            ErrorKind::Timeout => Outcome::TimedOut,
            _ if f.msg.contains("returned HTTP 429") => Outcome::RateLimited,
            // The URL and response body are left out: only the status is kept and cached.
            _ => Outcome::Failed(f.msg.split("returned ").nth(1).and_then(|s| s.split(':').next()).unwrap_or("no connection").into()),
        })
    })()
    .err()
    .unwrap_or(Outcome::Works);
    Probe { outcome, ms: started.elapsed().as_millis() as u64, at: now }
}

/// Keyed by "route url", then model id. A missing or damaged file is an empty cache.
pub type Cache = BTreeMap<String, BTreeMap<String, Probe>>;

pub fn key(p: &Profile) -> String {
    format!("{} {}", p.name, p.url)
}

pub fn load(path: &Path) -> Cache {
    std::fs::read_to_string(path).ok().and_then(|s| serde_json::from_str(&s).ok()).unwrap_or_default()
}

pub fn save(path: &Path, cache: &Cache) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(path, serde_json::to_string(cache).map_err(std::io::Error::other)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cache_round_trips_expires_and_survives_damage() {
        let path = std::env::temp_dir().join(format!("bribey-probe-test-{}.json", std::process::id()));
        let mut cache = Cache::new();
        let entry = |outcome| Probe { outcome, ms: 5, at: 1000 };
        cache.entry("r u".into()).or_default().insert("ok".into(), entry(Outcome::Works));
        cache.entry("r u".into()).or_default().insert("slow".into(), entry(Outcome::TimedOut));
        cache.entry("r u".into()).or_default().insert("bad".into(), entry(Outcome::Failed("no connection".into())));
        save(&path, &cache).unwrap();
        let back = load(&path);
        assert!(back["r u"]["ok"].fresh(1000 + TTL_SECS - 1));
        assert!(!back["r u"]["ok"].fresh(1000 + TTL_SECS));
        assert_eq!(back["r u"]["slow"].outcome, Outcome::TimedOut);
        assert!(!back["r u"]["slow"].fresh(1000), "timeouts are probed again");
        assert!(!back["r u"]["bad"].fresh(1000), "failures are probed again");
        std::fs::write(&path, "{not json").unwrap();
        assert!(load(&path).is_empty());
        std::fs::remove_file(path).unwrap();
    }
}
