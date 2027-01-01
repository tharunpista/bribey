//! What model calls cost, from the token counts the provider reported.
//!
//! Prices are USD per million tokens, checked 2027-01-01 against
//! <https://platform.claude.com/docs/en/about-claude/pricing.md> (anthropic.com/pricing redirects to the
//! claude.com plans page). Batch, fast mode and US-only inference (1.1x) are not modelled.
//!
//! Limit: `Reply` adds cache writes into `prompt_tokens`, so from a `Reply` they are priced as plain input.
//! The claude CLI, the one route that reports writes, also reports its own cost, and that figure is used.

use bribey_core::kernel::Report;
use bribey_core::Reply;

const PRICED_ON: &str = "list price 2027-01-01";
const LOCAL: &str = "local, no charge";
const REPORTED: &str = "reported by provider";
const UNKNOWN: &str = "unknown";
/// Haiku 5.5 charges more for a request whose prompt (cached parts included) is longer than this.
const HAIKU_TIER: u64 = 100_000;

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Usage {
    /// Input that was neither written to nor read from the cache.
    pub input: u64,
    pub cache_write_5m: u64,
    pub cache_write_1h: u64,
    pub cache_read: u64,
    pub output: u64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Cost {
    /// None when there is no price for the model. Never a guess.
    pub usd: Option<f64>,
    pub basis: &'static str,
    pub model: String,
    pub input: u64,
    pub cache_write: u64,
    pub cache_read: u64,
    pub output: u64,
}

/// Lower case, without a "[1m]" suffix or a trailing -YYYYMMDD date.
fn normal(model: &str) -> String {
    let m = model.trim().to_ascii_lowercase();
    let m = m.split('[').next().unwrap_or_default();
    match m.rsplit_once('-') {
        Some((head, date)) if date.len() == 8 && date.bytes().all(|b| b.is_ascii_digit()) => head.into(),
        _ => m.into(),
    }
}

/// [input, 5-minute write, 1-hour write, cache read, output]
fn rates(model: &str, prompt: u64) -> Option<[f64; 5]> {
    Some(match model {
        "claude-sonnet-5-6" => [2.0, 2.50, 4.0, 0.10, 10.0],
        "claude-opus-5-6" => [4.0, 5.0, 8.0, 0.20, 20.0],
        "claude-haiku-5-5" if prompt <= HAIKU_TIER => [0.10, 0.125, 0.20, 0.01, 0.50],
        "claude-haiku-5-5" => [0.50, 0.625, 1.0, 0.05, 2.50],
        _ => return None,
    })
}

fn is_local(model: &str) -> bool {
    matches!(model, "qwen4-local" | "gguf" | "local" | "ollama" | "lmstudio") || model.ends_with(".gguf")
}

/// The price of one request. For a local route pass "local": local servers report any model name.
pub fn price(model: &str, u: Usage) -> Cost {
    let model = normal(model);
    let prompt = u.input + u.cache_write_5m + u.cache_write_1h + u.cache_read;
    let (usd, basis) = if is_local(&model) {
        (Some(0.0), LOCAL)
    } else if let Some(r) = rates(&model, prompt) {
        let counts = [u.input, u.cache_write_5m, u.cache_write_1h, u.cache_read, u.output];
        (Some(counts.iter().zip(r).map(|(&n, r)| n as f64 * r).sum::<f64>() / 1e6), PRICED_ON)
    } else {
        (None, UNKNOWN)
    };
    Cost { usd, basis, model, input: u.input, cache_write: u.cache_write_5m + u.cache_write_1h, cache_read: u.cache_read, output: u.output }
}

fn reported(model: &str, u: Usage, usd: f64) -> Cost {
    Cost { usd: Some(usd), basis: REPORTED, ..price(model, u) }
}

fn commas(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

impl Cost {
    /// One terminal line, e.g. "cost $0.0368 (sonnet-5-6: 12,340 in, 1,200 out, 800 cached)".
    pub fn line(&self) -> String {
        let dollars = self.usd.map_or(UNKNOWN.into(), |d| format!("${d:.4}"));
        let name = self.model.strip_prefix("claude-").unwrap_or(&self.model);
        let who = match self.basis {
            LOCAL => LOCAL.into(),
            REPORTED => format!("{name}, {REPORTED}"),
            _ => name.to_string(),
        };
        let write = if self.cache_write > 0 { format!(", {} cache write", commas(self.cache_write)) } else { String::new() };
        format!("cost {dollars} ({who}: {} in, {} out, {} cached{write})", commas(self.input), commas(self.output), commas(self.cache_read))
    }
}

/// Several calls. `usd` covers only the priced ones; the other two counts say what is missing from it.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Total {
    pub usd: f64,
    pub priced: u32,
    pub unknown: u32,
    pub unreported: u32,
}

impl Total {
    pub fn add(&mut self, cost: &Cost) {
        match cost.usd {
            Some(d) => {
                self.usd += d;
                self.priced += 1;
            }
            None => self.unknown += 1,
        }
    }

    /// `model` is who answered (served_by, else the requested name), or "local".
    pub fn add_reply(&mut self, model: &str, reply: &Reply) {
        let usage = Usage {
            input: reply.prompt_tokens.unwrap_or(0),
            cache_read: reply.cached_prompt_tokens.unwrap_or(0),
            output: reply.completion_tokens.unwrap_or(0),
            ..Usage::default()
        };
        if let Some(d) = reply.cost_usd {
            self.add(&reported(model, usage, d));
        } else if is_local(&normal(model)) || (reply.prompt_tokens.is_some() && reply.completion_tokens.is_some()) {
            self.add(&price(model, usage));
        } else {
            self.unreported += 1;
        }
    }

    /// None when nothing could be priced but something is missing: that is not $0.
    pub fn dollars(&self) -> Option<f64> {
        (self.priced > 0 || self.unknown + self.unreported == 0).then_some(self.usd)
    }

    pub fn line(&self) -> String {
        let dollars = self.dollars().map_or(UNKNOWN.into(), |d| format!("${d:.4}"));
        let mut parts = vec![format!("{} priced", self.priced)];
        if self.unknown > 0 {
            parts.push(format!("{} with unknown price", self.unknown));
        }
        if self.unreported > 0 {
            parts.push(format!("{} unreported", self.unreported));
        }
        format!("cost {dollars} ({})", parts.join(", "))
    }
}

/// A whole run, from the kernel's summed counts. Call after `served_by` is filled in.
pub fn for_run(model: &str, r: &Report) -> (Cost, u32) {
    let usage = Usage { input: r.prompt_tokens, cache_read: r.cached_prompt_tokens, output: r.completion_tokens, ..Usage::default() };
    let unreported = r.tokens_unreported_calls;
    let mut cost = match r.cost_usd {
        Some(d) => reported(model, usage, d),
        None => price(model, usage),
    };
    let none_reported = r.model_calls > 0 && unreported >= r.model_calls;
    // Summed counts cannot say which Haiku tier each of several requests fell in once the sum passes it.
    let tier_unclear = cost.model == "claude-haiku-5-5" && r.model_calls > 1 && usage.input + usage.cache_read > HAIKU_TIER;
    if r.cost_usd.is_none() && cost.basis != LOCAL && (none_reported || tier_unclear) {
        (cost.usd, cost.basis) = (None, UNKNOWN);
    }
    (cost, unreported)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn usage(input: u64, output: u64, cache_read: u64) -> Usage {
        Usage { input, output, cache_read, ..Usage::default() }
    }

    fn reply(prompt: Option<u64>, out: Option<u64>, cost_usd: Option<f64>) -> Reply {
        Reply { text: String::new(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: prompt, completion_tokens: out, cost_usd }
    }

    fn near(a: Option<f64>, b: f64) {
        assert!((a.unwrap() - b).abs() < 1e-12, "{a:?} != {b}");
    }

    #[test]
    fn known_usage_gives_exact_dollars() {
        let s = "claude-sonnet-5-6";
        assert_eq!(price(s, usage(1_000_000, 0, 0)).usd, Some(2.0));
        assert_eq!(price(s, usage(0, 100_000, 0)).usd, Some(1.0));
        assert_eq!(price(s, usage(0, 0, 1_000_000)).usd, Some(0.10));
        let writes = Usage { cache_write_5m: 1_000_000, cache_write_1h: 1_000_000, ..Usage::default() };
        near(price(s, writes).usd, 6.5);
        near(price("claude-opus-5-6", writes).usd, 13.0);
        near(price("claude-opus-5-6", usage(1_000_000, 1_000_000, 1_000_000)).usd, 24.2);
        near(price("claude-sonnet-5-6-20261001", usage(1_000_000, 0, 0)).usd, 2.0);
    }

    #[test]
    fn haiku_tier_counts_cached_tokens_in_the_prompt() {
        near(price("claude-haiku-5-5", usage(100_000, 0, 0)).usd, 0.01);
        near(price("claude-haiku-5-5", usage(100_000, 0, 1)).usd, 0.05000005);
    }

    #[test]
    fn local_is_free_and_unknown_is_not_guessed() {
        for m in ["qwen4-local", "gguf", "local", "ollama", "lmstudio", "a.GGUF"] {
            let c = price(m, usage(5, 5, 0));
            assert_eq!((c.usd, c.basis), (Some(0.0), LOCAL), "{m}");
        }
        for m in ["claude-sonnet-5", "sonnet", "gpt-x", "not-local-model"] {
            assert_eq!(price(m, usage(5, 5, 0)).usd, None, "{m}");
        }
    }

    #[test]
    fn totals_add_up_and_missing_usage_is_counted_not_priced() {
        let mut t = Total::default();
        assert_eq!(t.dollars(), Some(0.0));
        t.add_reply("claude-sonnet-5-6", &reply(None, Some(9), None));
        assert_eq!(t.line(), "cost unknown (0 priced, 1 unreported)");
        t.add_reply("claude-sonnet-5-6", &reply(Some(1_000_000), Some(100_000), None));
        t.add_reply("opus", &reply(Some(1), Some(1), Some(0.25)));
        t.add_reply("gpt-x", &reply(Some(1), Some(1), None));
        assert_eq!(t, Total { usd: 3.25, priced: 2, unknown: 1, unreported: 1 });
        assert_eq!(t.line(), "cost $3.2500 (2 priced, 1 with unknown price, 1 unreported)");
    }

    #[test]
    fn a_run_is_priced_from_the_report() {
        let mut r = Report { model_calls: 2, prompt_tokens: 1_000_000, ..Report::default() };
        assert_eq!(for_run("claude-sonnet-5-6", &r).0.usd, Some(2.0));
        assert_eq!(for_run("claude-haiku-5-5", &r).0.usd, None);
        r.tokens_unreported_calls = 2;
        assert_eq!((for_run("claude-sonnet-5-6", &r).0.usd, for_run("claude-sonnet-5-6", &r).1), (None, 2));
        r.cost_usd = Some(0.5);
        assert_eq!(for_run("claude-sonnet-5-6", &r).0.basis, REPORTED);
    }

    #[test]
    fn formatting_is_stable() {
        assert_eq!(
            price("claude-sonnet-5-6", usage(12_340, 1_200, 800)).line(),
            "cost $0.0368 (sonnet-5-6: 12,340 in, 1,200 out, 800 cached)"
        );
        assert_eq!(price("local", usage(1_000, 2, 0)).line(), "cost $0.0000 (local, no charge: 1,000 in, 2 out, 0 cached)");
        assert_eq!(price("gpt-x", usage(1, 1, 0)).line(), "cost unknown (gpt-x: 1 in, 1 out, 0 cached)");
    }
}
