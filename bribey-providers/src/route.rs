//! Picks the strongest model the user already has, with no model call. The ranking is data (`tiers.toml`).
//! Gathering (`candidates`) touches the machine; picking is pure.

use std::time::{SystemTime, UNIX_EPOCH};

use serde::Deserialize;

use crate::probe::{self, Cache, Outcome};
use crate::{Access, Profile, Wire, default_profiles, keys, subscription_vendors};

const TIERS: &str = include_str!("tiers.toml");

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Local,
    Fast,
    Strong,
    Top,
}

#[derive(Deserialize)]
struct Entry {
    name: String,
    tier: Tier,
    checked: String,
}

#[derive(Deserialize)]
struct Table {
    route: Vec<Entry>,
    model: Vec<Entry>,
}

fn table() -> Table {
    toml::from_str(TIERS).expect("the built-in tiers.toml is checked by a test")
}

/// A route and the model ids it offers now, or why it is not ready.
pub struct Candidate {
    pub profile: Profile,
    pub models: Result<Vec<String>, String>,
}

/// The chosen route. `profile.model` is the chosen model id.
#[derive(Debug, Clone)]
pub struct Choice {
    pub profile: Profile,
    pub tier: Tier,
    /// Names the rule that decided.
    pub reason: String,
    pub warning: Option<String>,
}

#[derive(Debug, Default)]
pub struct SpecialistChoice {
    /// Cheapest route at the required tier. Never a higher one.
    pub pick: Option<Choice>,
    /// The next tier up. Using it needs the user's approval; nothing here takes it.
    pub offer: Option<Choice>,
}

const SLOW: &str = "a local model on this machine will be slow";

/// The CEO's selection order. None: the route is never auto-selected.
fn rule(p: &Profile) -> Option<(u8, &'static str)> {
    match (p.access, p.wire) {
        (Access::Subscription, Wire::ClaudeCli) => Some((1, "signed-in Claude subscription")),
        (Access::Subscription, Wire::CodexCli) => Some((2, "signed-in Codex subscription")),
        (Access::Subscription, _) if p.is_agy() => Some((3, "signed-in Antigravity")),
        (Access::Api, _) => Some((4, "API key")),
        (Access::Local, Wire::Gguf) => Some((5, "local GGUF model")),
        _ => None,
    }
}

struct Ranked {
    rule: u8,
    position: usize,
    choice: Choice,
}

/// The model the user set on a subscription route. An API route's `model` is a default, not a pin.
fn pin(p: &Profile) -> Option<&str> {
    p.chosen_model().filter(|_| p.access == Access::Subscription)
}

/// Every (verified ready route, ranked model) pair, and a note for each route that could have counted but did not.
fn options(candidates: &[Candidate], cache: &Cache, now: u64) -> (Vec<Ranked>, Vec<String>) {
    let table = table();
    let (mut out, mut notes) = (Vec::new(), Vec::new());
    for c in candidates {
        let p = &c.profile;
        let Some((n, label)) = rule(p) else { continue };
        if p.unverified {
            continue;
        }
        let mut models = match &c.models {
            Ok(m) => m.clone(),
            Err(why) => {
                notes.push(format!("{}: {why}", p.name));
                continue;
            }
        };
        let known = cache.get(&probe::key(p));
        if p.access == Access::Api {
            // A model that a probe saw working counts too, for example a reasoner next to the configured chat model.
            let works = known.into_iter().flatten().filter(|(_, r)| r.fresh(now)).map(|(id, _)| id.clone());
            let extra: Vec<String> = works.filter(|id| !models.contains(id)).collect();
            models.extend(extra);
        }
        if let Some(m) = pin(p) {
            models = vec![m.to_string()];
        }
        let before = out.len();
        for id in &models {
            let probed = known.and_then(|k| k.get(id));
            if p.access == Access::Api && probed.is_some_and(|r| matches!(r.outcome, Outcome::Failed(_) | Outcome::TimedOut)) {
                notes.push(format!("{}: {id} did not answer its last check; recheck it with /connect", p.name));
                continue;
            }
            let ranked = if p.wire == Wire::Gguf {
                table.route.iter().position(|e| e.name == "gguf").map(|i| (i, table.route[i].tier, &table.route[i].checked))
            } else {
                table.model.iter().position(|e| e.name == *id).map(|i| (i, table.model[i].tier, &table.model[i].checked))
            };
            let Some((position, tier, checked)) = ranked else { continue };
            let mut detail = match p.access {
                Access::Subscription if pin(p).is_some() => " (pinned in providers.toml)".to_string(),
                Access::Subscription => format!(" ({}, not pinned; requests model {id}; served model unknown until the reply)", p.name),
                Access::Api if probed.is_some_and(|r| r.fresh(now)) => " (answered its last check)".to_string(),
                Access::Api => " (key present, model not probed)".to_string(),
                Access::Local => String::new(),
            };
            if p.wire == Wire::ClaudeCli {
                detail.push_str(" (a CLI alias, not checked against your plan)");
            }
            let reason = format!("rule {n} ({label}): {} with {id}, tier {} (ranked {checked}){detail}", p.name, format!("{tier:?}").to_lowercase());
            let warning = (p.access == Access::Local).then(|| SLOW.to_string());
            let choice = Choice { profile: Profile { model: id.clone(), ..p.clone() }, tier, reason, warning };
            out.push(Ranked { rule: n, position, choice });
        }
        if out.len() == before {
            notes.push(format!("{}: ready, but none of its models is ranked in tiers.toml", p.name));
        }
    }
    (out, notes)
}

/// Models a route offers that `tiers.toml` does not rank, as "route: model". None of them can be the lead.
pub fn unranked(candidates: &[Candidate]) -> Vec<String> {
    let table = table();
    candidates
        .iter()
        .filter(|c| c.profile.wire != Wire::Gguf)
        .flat_map(|c| c.models.iter().flatten().map(move |m| (&c.profile.name, m)))
        .filter(|(_, m)| !table.model.iter().any(|e| e.name == **m))
        .map(|(route, m)| format!("{route}: {m}"))
        .collect()
}

/// The CEO's route: the first rule with a strong or top model (a local model for rule 5), then the best tier in it.
pub fn pick_lead(candidates: &[Candidate], cache: &Cache, now: u64) -> Result<Choice, String> {
    let (all, notes) = options(candidates, cache, now);
    // A pin that cannot lead is said out loud: another route answering for it would look like the pin was ignored.
    let skipped: Vec<String> = candidates
        .iter()
        .filter(|c| !c.profile.unverified && c.models.is_ok() && rule(&c.profile).is_some())
        .filter(|c| !all.iter().any(|o| o.choice.profile.name == c.profile.name && o.choice.tier >= Tier::Strong))
        .filter_map(|c| pin(&c.profile).map(|m| format!("{} is pinned to {m}, which tiers.toml does not rank strong or top: this route cannot be the CEO", c.profile.name)))
        .collect();
    let mut notes = notes;
    notes.extend(skipped.iter().cloned());
    all.into_iter()
        .filter(|o| o.choice.tier >= Tier::Strong || o.choice.tier == Tier::Local)
        .min_by_key(|o| (o.rule, std::cmp::Reverse(o.choice.tier), o.position))
        .map(|mut o| {
            let warnings: Vec<String> = o.choice.warning.take().into_iter().chain(skipped).collect();
            o.choice.warning = (!warnings.is_empty()).then(|| warnings.join("; "));
            o.choice
        })
        .ok_or_else(|| {
            let why = if notes.is_empty() { String::new() } else { format!("\n  {}", notes.join("\n  ")) };
            format!(
                "no model is ready for the CEO. Set up one of: `bribey login claude-sub`, `bribey login codex-sub`, \
                 `bribey login antigravity-sub`, `bribey key set DEEPSEEK_API_KEY` (or another provider's key), \
                 or a GGUF model_path in providers.toml.{why}"
            )
        })
}

/// A specialist's route: local before subscription before API key, among models of exactly the required tier.
/// Within one access kind the lower `price(model)` wins; an unknown price sorts last, never as free.
pub fn pick_specialist(need: Tier, candidates: &[Candidate], cache: &Cache, now: u64, price: impl Fn(&str) -> Option<f64>) -> SpecialistChoice {
    let (all, _) = options(candidates, cache, now);
    let cost = |c: &Choice| match c.profile.access {
        Access::Local => 0,
        Access::Subscription => 1,
        Access::Api => 2,
    };
    let usd = |c: &Choice| price(&c.profile.model).unwrap_or(f64::INFINITY);
    let cheapest = |above: bool| {
        all.iter()
            .filter(|o| if above { o.choice.tier > need } else { o.choice.tier == need })
            .min_by(|a, b| {
                (a.choice.tier, cost(&a.choice))
                    .cmp(&(b.choice.tier, cost(&b.choice)))
                    .then_with(|| usd(&a.choice).total_cmp(&usd(&b.choice)))
                    .then_with(|| (a.rule, a.position).cmp(&(b.rule, b.position)))
            })
            .map(|o| o.choice.clone())
    };
    SpecialistChoice { pick: cheapest(false), offer: cheapest(true) }
}

/// Asks the machine: sign-in status and model lists from the vendor CLIs, key presence, GGUF files. No model call,
/// no API request, no key is read.
pub fn candidates() -> Vec<Candidate> {
    let profiles = default_profiles();
    let mut out: Vec<Candidate> = subscription_vendors(&profiles).into_iter().map(|v| Candidate { profile: v.profile, models: v.models }).collect();
    let rest = profiles.into_iter().filter(|p| matches!(rule(p), Some((4 | 5, _))));
    out.extend(rest.map(|p| {
        let models = p.ready().map(|_| vec![p.model.clone()]);
        Candidate { profile: p, models }
    }));
    out
}

pub fn probe_cache() -> Cache {
    keys::home().map(|h| probe::load(&h.join("probes.json"))).unwrap_or_default()
}

pub fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// The CEO's model on this machine.
pub fn auto_lead() -> Result<Choice, String> {
    pick_lead(&candidates(), &probe_cache(), now())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::probe::Probe;

    const NOW: u64 = 10_000;

    fn route(name: &str, models: &[&str]) -> Candidate {
        let profile = crate::catalog::builtin().into_iter().find(|p| p.name == name).unwrap_or_else(|| panic!("no route {name}"));
        Candidate { profile, models: Ok(models.iter().map(|m| m.to_string()).collect()) }
    }
    fn down(name: &str) -> Candidate {
        Candidate { models: Err("not ready".into()), ..route(name, &[]) }
    }
    fn claude() -> Candidate {
        route("claude-sub", &["fable", "sonnet", "opus"])
    }
    fn codex() -> Candidate {
        route("codex-sub", &["gpt-6.2-sol", "gpt-6.3-astra", "gpt-6-luna"])
    }
    fn agy() -> Candidate {
        route("antigravity-sub", &["gemini-helium-high", "gemini-4-hydrogen-low", "gemini-4-hydrogen-xhigh"])
    }
    fn deepseek() -> Candidate {
        route("deepseek", &["deepseek-chat"])
    }
    fn gguf() -> Candidate {
        route("qwen4-local", &["Qwen4-35B-A3B-UD-IQ2_XS"])
    }
    fn lead(c: &[Candidate]) -> Choice {
        pick_lead(c, &Cache::new(), NOW).unwrap()
    }
    fn is(c: &Choice, route: &str, model: &str, rule: &str) {
        assert_eq!((c.profile.name.as_str(), c.profile.model.as_str()), (route, model), "{}", c.reason);
        assert!(c.reason.starts_with(rule), "{}", c.reason);
    }

    #[test]
    fn only_a_deepseek_key_gives_the_deepseek_route() {
        let c = lead(&[down("claude-sub"), down("codex-sub"), down("openai"), deepseek()]);
        is(&c, "deepseek", "deepseek-chat", "rule 4 (API key)");
        assert!(c.reason.contains("not probed") && c.warning.is_none());
    }

    #[test]
    fn claude_signed_in_wins_with_opus_wherever_it_is_listed() {
        is(&lead(&[gguf(), deepseek(), agy(), codex(), claude()]), "claude-sub", "opus", "rule 1 (signed-in Claude subscription)");
        let no_opus = route("claude-sub", &["sonnet", "fable"]);
        is(&lead(&[no_opus]), "claude-sub", "fable", "rule 1");
    }

    #[test]
    fn codex_beats_antigravity_without_claude_and_uses_its_strongest_model() {
        is(&lead(&[agy(), deepseek(), down("claude-sub"), codex()]), "codex-sub", "gpt-6.3-astra", "rule 2 (signed-in Codex subscription)");
    }

    #[test]
    fn antigravity_beats_a_top_api_model() {
        let api = route("anthropic", &["claude-opus-5-6"]);
        is(&lead(&[api, agy()]), "antigravity-sub", "gemini-4-hydrogen-xhigh", "rule 3 (signed-in Antigravity)");
    }

    #[test]
    fn local_is_last_and_carries_a_slow_warning() {
        is(&lead(&[gguf(), deepseek()]), "deepseek", "deepseek-chat", "rule 4");
        let c = lead(&[down("claude-sub"), gguf()]);
        is(&c, "qwen4-local", "Qwen4-35B-A3B-UD-IQ2_XS", "rule 5 (local GGUF model)");
        assert!(c.warning.unwrap().contains("slow"));
    }

    #[test]
    fn nothing_ready_is_an_error_that_says_what_to_set_up() {
        let e = pick_lead(&[down("claude-sub"), down("codex-sub"), down("deepseek"), down("gguf")], &Cache::new(), NOW).unwrap_err();
        assert!(e.contains("bribey login claude-sub") && e.contains("bribey key set") && e.contains("GGUF"), "{e}");
    }

    #[test]
    fn an_unverified_route_is_never_picked_even_when_it_looks_ready() {
        let mut c = claude();
        c.profile.unverified = true;
        is(&lead(&[c, deepseek()]), "deepseek", "deepseek-chat", "rule 4");
        let mut c = claude();
        c.profile.unverified = true;
        assert!(pick_lead(&[c], &Cache::new(), NOW).is_err());
    }

    #[test]
    fn an_unknown_or_merely_fast_model_is_never_the_ceo() {
        let unknown = || route("codex-sub", &["gpt-99-mystery"]);
        is(&lead(&[unknown(), deepseek()]), "deepseek", "deepseek-chat", "rule 4");
        let e = pick_lead(&[unknown(), route("openai", &["gpt-4.1-mini"])], &Cache::new(), NOW).unwrap_err();
        assert!(e.contains("codex-sub: ready, but none of its models is ranked"), "{e}");
    }

    #[test]
    fn a_new_unranked_model_is_reported_and_never_leads() {
        let c = [route("codex-sub", &["gpt-9-new", "gpt-6.2-sol"]), gguf()];
        assert_eq!(unranked(&c), ["codex-sub: gpt-9-new"]);
        is(&lead(&c), "codex-sub", "gpt-6.2-sol", "rule 2");
        assert!(pick_lead(&[route("codex-sub", &["gpt-9-new"])], &Cache::new(), NOW).is_err());
    }

    #[test]
    fn the_probe_cache_adds_working_models_and_vetoes_failed_ones() {
        let key = probe::key(&deepseek().profile);
        let cache = |model: &str, outcome: Outcome, at: u64| {
            Cache::from([(key.clone(), [(model.to_string(), Probe { outcome, ms: 1, at })].into())])
        };
        let c = pick_lead(&[deepseek()], &cache("deepseek-reasoner", Outcome::Works, NOW), NOW).unwrap();
        is(&c, "deepseek", "deepseek-reasoner", "rule 4");
        let stale = pick_lead(&[deepseek()], &cache("deepseek-reasoner", Outcome::Works, 0), NOW + 100_000).unwrap();
        is(&stale, "deepseek", "deepseek-chat", "rule 4");
        for bad in [Outcome::Failed("HTTP 401".into()), Outcome::TimedOut] {
            let e = pick_lead(&[deepseek()], &cache("deepseek-chat", bad, NOW), NOW).unwrap_err();
            assert!(e.contains("did not answer its last check"), "{e}");
        }
    }

    #[test]
    fn a_specialist_gets_the_cheapest_route_at_its_tier_and_higher_is_only_offered() {
        let all = [route("anthropic", &["claude-sonnet-5-6"]), claude()];
        let s = pick_specialist(Tier::Strong, &all, &Cache::new(), NOW, |_| None);
        assert_eq!(s.pick.unwrap().profile.model, "sonnet");
        assert_eq!(s.offer.unwrap().profile.model, "opus");
        let s = pick_specialist(Tier::Local, &[claude(), gguf()], &Cache::new(), NOW, |_| None);
        assert_eq!(s.pick.unwrap().profile.name, "qwen4-local");
        let s = pick_specialist(Tier::Fast, &[claude()], &Cache::new(), NOW, |_| None);
        assert!(s.pick.is_none(), "a higher tier is never taken");
        assert_eq!(s.offer.unwrap().profile.model, "sonnet");
    }

    #[test]
    fn between_two_keys_the_specialist_takes_the_cheaper_and_an_unknown_price_loses() {
        let both = [route("anthropic", &["claude-sonnet-5-6"]), deepseek()];
        let pick = |price: fn(&str) -> Option<f64>| pick_specialist(Tier::Strong, &both, &Cache::new(), NOW, price).pick.unwrap().profile.name;
        assert_eq!(pick(|m| Some(if m == "deepseek-chat" { 0.3 } else { 2.0 })), "deepseek");
        assert_eq!(pick(|m| (m == "deepseek-chat").then_some(9.0)), "deepseek");
    }

    fn pinned(mut c: Candidate, model: &str) -> Candidate {
        c.profile.model = model.into();
        c
    }

    #[test]
    fn a_pinned_model_wins_over_the_listed_ones() {
        let c = lead(&[pinned(claude(), "sonnet")]);
        is(&c, "claude-sub", "sonnet", "rule 1");
        assert!(c.reason.contains("pinned in providers.toml"), "{}", c.reason);
        let c = lead(&[pinned(codex(), "gpt-9-new"), deepseek()]);
        is(&c, "deepseek", "deepseek-chat", "rule 4");
        let warning = c.warning.unwrap_or_default();
        assert!(warning.contains("codex-sub is pinned to gpt-9-new"), "{warning}");
    }

    #[test]
    fn an_unpinned_cli_default_is_never_reported_as_a_chosen_model() {
        let c = lead(&[claude()]);
        assert!(c.reason.contains("claude-sub, not pinned; requests model opus; served model unknown until the reply"), "{}", c.reason);
    }

    #[test]
    fn the_table_parses_dated_and_without_duplicates() {
        let t = table();
        let mut seen = std::collections::BTreeSet::new();
        for e in t.route.iter().chain(&t.model) {
            assert!(seen.insert(&e.name), "{} listed twice", e.name);
            let d: Vec<&str> = e.checked.split('-').collect();
            assert!(d.len() == 3 && d.iter().all(|x| x.parse::<u32>().is_ok()), "{}: {}", e.name, e.checked);
        }
    }
}
