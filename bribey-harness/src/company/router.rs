//! Picks a specialist and a model tier with no model call, and estimates the cost. When in doubt it asks a human.
//!
//! Request tags: `#<specialist name>` picks the specialist; `#local`, `#standard` or `#high` asks for a tier.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use bribey_providers::route::{self, Candidate, Choice, SpecialistChoice, Tier as ModelTier};

use super::specialists::Specialist;
use crate::approval::Approver;
use super::work::{check_request, Tier};

/// Used when `prices.toml` is absent. `model` entries take their input price from `crate::cost`.
const DEFAULT_PRICES: &str = r#"
prices_checked = "2027-01-01"
[tiers]
local = { usd_per_million_input = 0.0 }
standard = { model = "claude-sonnet-5-6" }
high = { model = "claude-opus-5-6" }
"#;

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
struct Price {
    model: Option<String>,
    usd_per_million_input: Option<f64>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Estimates {
    pub prices_checked: String,
    tiers: BTreeMap<Tier, Price>,
}

impl Estimates {
    pub fn parse(text: &str) -> Result<Self, String> {
        let e: Self = toml::from_str(text).map_err(|e| e.to_string())?;
        if e.prices_checked.trim().is_empty() {
            return Err("prices_checked needs the date the prices were checked".into());
        }
        Ok(e)
    }

    /// `prices.toml` in the company folder, else the built-in table. A bad file is an error, not a fallback.
    pub fn load(company: &Path) -> Result<Self, String> {
        let path = company.join("prices.toml");
        match fs::read_to_string(&path) {
            Ok(text) => Self::parse(&text).map_err(|e| format!("{}: {e}", path.display())),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Self::parse(DEFAULT_PRICES),
            Err(e) => Err(format!("{}: {e}", path.display())),
        }
    }

    fn per_million(&self, tier: Tier) -> Option<f64> {
        let price = self.tiers.get(&tier)?;
        let usd = match (&price.model, price.usd_per_million_input) {
            (None, Some(usd)) => usd,
            (Some(model), None) => {
                // Priced through one small request: a million tokens would cross Haiku's long-prompt tier.
                let usage = crate::cost::Usage { input: 1000, ..Default::default() };
                crate::cost::price(model, usage).usd? * 1000.0
            }
            _ => return None,
        };
        (usd.is_finite() && usd >= 0.0).then_some(usd)
    }

    /// Input only (request bytes / 4), so a lower bound: output, file reads and repeat calls are not in it, and the
    /// per-task cap checked against it is not a spending limit.
    pub fn estimate(&self, request: &str, tier: Tier) -> Result<f64, String> {
        let per_million = self.per_million(tier).ok_or_else(|| format!("the price of the {tier:?} tier is unknown"))?;
        Ok(request.len().div_ceil(4) as f64 * per_million / 1e6)
    }
}

/// The capability a work tier needs, as ranked in bribey-providers' `tiers.toml`.
pub fn model_tier(tier: Tier) -> ModelTier {
    match tier {
        Tier::Local => ModelTier::Local,
        Tier::Standard => ModelTier::Strong,
        Tier::High => ModelTier::Top,
    }
}

/// The cheapest ready route for a work tier, priced from `crate::cost`.
pub fn find_specialist(tier: Tier, candidates: &[Candidate], cache: &bribey_providers::probe::Cache, now: u64) -> SpecialistChoice {
    // A 1,000-token request, as in `per_million`.
    let price = |model: &str| crate::cost::price(model, crate::cost::Usage { input: 1000, ..Default::default() }).usd;
    route::pick_specialist(model_tier(tier), candidates, cache, now, price)
}

/// The route a specialist runs on. A higher tier than asked for is used only when the approver says yes.
pub fn specialist_route(found: SpecialistChoice, approver: &mut dyn Approver) -> Result<Choice, String> {
    if let Some(pick) = found.pick {
        return Ok(pick);
    }
    let offer = found.offer.ok_or("no ready model meets this tier")?;
    let question = format!("No ready model at this tier. Use the higher one instead? {}", offer.reason);
    if approver.approve(&question) { Ok(offer) } else { Err("the higher tier was not approved".into()) }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub enum Route {
    Assigned { specialist: String, tier: Tier, cost_estimate_usd: f64, escalation_needs_approval: bool },
    NeedsHuman { reason: String },
}

/// Offers a route; it starts nothing. With `escalation_needs_approval` the caller must ask before using the tier.
pub fn route(request: &str, specialists: &[Specialist], estimates: &Estimates) -> Route {
    choose(request, specialists, estimates).unwrap_or_else(|reason| Route::NeedsHuman { reason })
}

fn choose(request: &str, specialists: &[Specialist], estimates: &Estimates) -> Result<Route, String> {
    check_request(request)?;
    let (mut tagged, mut tiers, mut words) = (Vec::<&Specialist>::new(), Vec::new(), Vec::new());
    for token in request.split(|c: char| c.is_whitespace() || ",;()[]\"'".contains(c)) {
        let token = token.trim_end_matches(|c: char| !c.is_alphanumeric()).to_lowercase();
        match token.strip_prefix('#').filter(|t| t.starts_with(char::is_alphabetic)) {
            Some("local") => tiers.push(Tier::Local),
            Some("standard") => tiers.push(Tier::Standard),
            Some("high") => tiers.push(Tier::High),
            Some(tag) => {
                let s = specialists.iter().find(|s| s.name == tag).ok_or_else(|| format!("no specialist is tagged #{tag}"))?;
                if !tagged.contains(&s) {
                    tagged.push(s);
                }
            }
            None => words.extend(token.split(|c: char| !c.is_alphanumeric()).map(str::to_string)),
        }
    }
    tiers.sort();
    tiers.dedup();
    if tiers.len() > 1 {
        return Err("the request asks for more than one tier".into());
    }
    if tagged.is_empty() {
        let hits = |s: &Specialist| s.keywords.iter().filter(|k| words.contains(&k.to_lowercase())).count();
        let best = specialists.iter().map(hits).max().unwrap_or(0);
        if best == 0 {
            return Err("no tag or keyword matches any specialist".into());
        }
        tagged = specialists.iter().filter(|s| hits(s) == best).collect();
    }
    let [s] = tagged[..] else {
        let names: Vec<&str> = tagged.iter().map(|s| s.name.as_str()).collect();
        return Err(format!("more than one specialist matches: {}", names.join(", ")));
    };
    let tier = tiers.first().copied().unwrap_or(s.default_tier);
    let cost = estimates.estimate(request, tier)?;
    if cost > s.max_cost_usd_per_task {
        return Err(format!("estimate ${cost:.6} is over {}'s limit of ${} per task", s.name, s.max_cost_usd_per_task));
    }
    Ok(Route::Assigned { specialist: s.name.clone(), tier, cost_estimate_usd: cost, escalation_needs_approval: tier > s.default_tier })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn specialist(name: &str, keywords: &[&str], tier: Tier, max: f64) -> Specialist {
        Specialist {
            name: name.into(),
            role: "r".into(),
            skills: vec![],
            tools: vec![],
            keywords: keywords.iter().map(|k| k.to_string()).collect(),
            default_tier: tier,
            max_cost_usd_per_task: max,
            checks: vec![vec!["true".into()]],
        }
    }

    fn team() -> Vec<Specialist> {
        vec![specialist("frontend", &["css", "page"], Tier::Local, 1.0), specialist("backend", &["api", "database"], Tier::Standard, 1.0)]
    }

    fn picked(request: &str) -> Option<(String, Tier, bool)> {
        match route(request, &team(), &Estimates::parse(DEFAULT_PRICES).unwrap()) {
            Route::Assigned { specialist, tier, escalation_needs_approval, .. } => Some((specialist, tier, escalation_needs_approval)),
            Route::NeedsHuman { reason } => {
                assert!(!reason.is_empty());
                None
            }
        }
    }

    fn some(name: &str, tier: Tier, asks: bool) -> Option<(String, Tier, bool)> {
        Some((name.into(), tier, asks))
    }

    #[test]
    fn tags_beat_keywords_and_doubt_goes_to_a_human() {
        assert_eq!(picked("Fix the CSS."), some("frontend", Tier::Local, false));
        assert_eq!(picked("#backend: restyle the css page"), some("backend", Tier::Standard, false));
        for wrapped in ["(#backend) css page", "css,#backend"] {
            assert_eq!(picked(wrapped), some("backend", Tier::Standard, false), "{wrapped}");
        }
        assert_eq!(picked("issue #12: database api for the page"), some("backend", Tier::Standard, false));
        for unsure in [
            "make it nicer",
            "rapid pages",
            "css for the api",
            "#frontnd fix the css",
            "#frontend #backend",
            "#local #high css",
        ] {
            assert_eq!(picked(unsure), None, "{unsure}");
        }
    }

    #[test]
    fn a_higher_tier_is_flagged_and_a_lower_one_is_not() {
        assert_eq!(picked("css #high"), some("frontend", Tier::High, true));
        assert_eq!(picked("css #standard"), some("frontend", Tier::Standard, true));
        assert_eq!(picked("api #local"), some("backend", Tier::Local, false));
        let json = serde_json::to_string(&route("css #high", &team(), &Estimates::parse(DEFAULT_PRICES).unwrap())).unwrap();
        assert!(json.contains("\"escalation_needs_approval\":true"), "{json}");
    }

    #[test]
    fn estimates_use_the_table_and_refuse_over_limit_or_unknown() {
        let e = Estimates::parse(DEFAULT_PRICES).unwrap();
        let request = "a".repeat(4001); // 1001 tokens
        assert_eq!(e.estimate(&request, Tier::Local), Ok(0.0));
        assert!((e.estimate(&request, Tier::Standard).unwrap() - 0.002002).abs() < 1e-12);
        assert!((e.estimate(&request, Tier::High).unwrap() - 0.004004).abs() < 1e-12);

        let tight = [specialist("docs", &["docs"], Tier::Standard, 0.001)];
        let long = format!("docs {}", "a".repeat(4000));
        assert!(matches!(route(&long, &tight, &e), Route::NeedsHuman { reason } if reason.contains("limit")));
        assert!(matches!(route("docs", &tight, &e), Route::Assigned { .. }));

        for bad in ["model = \"no-such-model\"", "usd_per_million_input = -1.0", "usd_per_million_input = nan", ""] {
            let table = Estimates::parse(&format!("prices_checked = \"d\"\n[tiers]\nstandard = {{ {bad} }}\n")).unwrap();
            assert!(table.estimate("docs", Tier::Standard).is_err(), "{bad}");
            assert!(table.estimate("docs", Tier::High).is_err(), "missing tier");
        }
        assert!(Estimates::parse("[tiers]\n").is_err(), "no prices_checked");
    }

    #[test]
    fn a_price_file_replaces_the_default_and_a_bad_one_is_an_error() {
        let dir = super::super::scratch("prices");
        assert_eq!(Estimates::load(&dir).unwrap().prices_checked, "2027-01-01");
        fs::write(dir.join("prices.toml"), "prices_checked = \"2030-01-01\"\n[tiers]\n").unwrap();
        assert_eq!(Estimates::load(&dir).unwrap().prices_checked, "2030-01-01");
        fs::write(dir.join("prices.toml"), "garbage").unwrap();
        assert!(Estimates::load(&dir).is_err());
    }
}

#[cfg(test)]
mod escalation_tests {
    use super::*;
    use crate::approval::DenyAll;

    struct Yes;
    impl Approver for Yes {
        fn approve(&mut self, _question: &str) -> bool {
            true
        }
    }

    fn offer_only() -> SpecialistChoice {
        let profile = bribey_providers::catalog::builtin().remove(0);
        let offer = Choice { profile, tier: ModelTier::Top, reason: "r".into(), warning: None };
        SpecialistChoice { pick: None, offer: Some(offer) }
    }

    #[test]
    fn a_higher_tier_is_used_only_with_approval() {
        assert!(specialist_route(offer_only(), &mut DenyAll).is_err());
        assert_eq!(specialist_route(offer_only(), &mut Yes).unwrap().tier, ModelTier::Top);
        assert_eq!(model_tier(Tier::High), ModelTier::Top);
        assert_eq!(model_tier(Tier::Standard), ModelTier::Strong);
    }
}
