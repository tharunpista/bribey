use std::collections::BTreeMap;

pub const GUIDE: &str = "\nFor this deep research request, split the question into distinct checks. Use deep_research or web_read for an initial check and a different follow-up targeting gaps or contrary evidence. Prefer independent primary sources. Compare dates and disagreements, mark unknowns, and put each supporting URL in angle brackets <https://...> beside its claim. Respect refusals.";

#[derive(Default)]
pub struct Research {
    pub enabled: bool,
    checks: std::collections::BTreeSet<String>,
    sources: BTreeMap<String, String>,
    prompts: usize,
    blocked: bool,
    archived: bool,
}

impl Research {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            ..Self::default()
        }
    }

    pub fn observe(
        &mut self,
        name: &str,
        args: &serde_json::Value,
        result: &Result<String, String>,
    ) {
        if name == "deep_research" {
            self.enabled = true;
            if let Ok(body) = result {
                let mut parts = body.splitn(2, "\nCheck 2\n");
                self.observe("web_read", args, &Ok(parts.next().unwrap_or_default().to_owned()));
                if let Some(second) = parts.next() {
                    self.observe("web_read", &serde_json::json!({"question":args["follow_up"]}), &Ok(second.to_owned()));
                } else {
                    self.blocked = true;
                }
            } else {
                self.blocked = true;
            }
            return;
        }
        if !self.enabled || !matches!(name, "web_read" | "web_search") {
            return;
        }
        let Ok(body) = result else {
            self.blocked = true;
            return;
        };
        self.archived |= body.lines().any(|l| l.starts_with("Offline archive"));
        if body.contains("\nNot read: ") { self.blocked = true; }
        if name != "web_read" {
            return;
        }
        let mut lines = body.lines().peekable();
        while let Some(line) = lines.next() {
            let Some((url, date)) = line
                .strip_prefix("Source: ")
                .and_then(|s| s.split_once(" (date: "))
            else {
                continue;
            };
            if !url.starts_with("https://") || !lines.peek().is_some_and(|s| s.starts_with("> ")) {
                continue;
            }
            self.checks.insert(
                args["question"]
                    .as_str()
                    .unwrap_or("")
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase(),
            );
            self.sources
                .insert(url.to_owned(), date.trim_end_matches(')').to_owned());
        }
    }

    fn cited(&self, answer: &str) -> Vec<String> {
        self.sources
            .iter()
            .filter(|(u, _)| answer.contains(&format!("<{u}>")))
            .map(|(u, d)| format!("- {u} ({d})"))
            .collect()
    }

    pub fn review(&mut self, answer: &mut String, room: bool) -> Option<&'static str> {
        if !self.enabled {
            return None;
        }
        let cited = self.cited(answer);
        let missing = self.checks.len() < 2 || self.sources.len() < 2;
        let unknown = answer.split("<https://").skip(1).any(|s| {
            !s.split_once('>')
                .is_some_and(|(url, _)| self.sources.contains_key(&format!("https://{url}")))
        });
        if room && !self.blocked && self.prompts < 2 && (missing || cited.len() < 2 || unknown) {
            self.prompts += 1;
            return Some(if self.checks.is_empty() {
                r#"No supporting passages were recorded. Use the tool interface now. For text calls reply with only {"tool":"deep_research","args":{"question":"first topic","follow_up":"second topic"}} replacing both topics with the requested checks. Never describe a call in Markdown. If access was denied, report that instead."#
            } else if missing {
                "Use web_read for a distinct follow-up question and another source. If unavailable, report the evidence gap. Never retry refused actions."
            } else {
                "Revise the answer with at least two actual web_read URLs in <https://...> beside supported claims. Remove unsupported citations and explain conflicts."
            });
        }
        if missing || cited.len() < 2 || unknown {
            answer.push_str("\n\n[Incomplete research — insufficient distinct checks or citations, or an unrecognized URL.]");
        }
        if self.archived { answer.push_str("\n\nSources came from an offline archive. Freshness was not checked."); }
        if !cited.is_empty() {
            answer.push_str("\n\nCited pages with retrieved passages\n");
            answer.push_str(&cited.join("\n"));
        }
        None
    }
}

#[test]
fn evidence_needs_distinct_checks_and_real_citations() {
    let mut r = Research::new(true);
    let mut a = "Claim <https://a/> and <https://fake/>".to_string();
    for host in ["a", "b"] {
        r.observe(
            "web_read",
            &serde_json::json!({"question":host}),
            &Ok(format!(
                "Source: https://{host}/ (date: not stated)\n> sample"
            )),
        );
        assert!(r.review(&mut a, true).is_some());
    }
    a = a.replace("fake", "b");
    assert!(r.review(&mut a, true).is_none());
    assert!(a.contains("Cited pages") && !a.contains("Incomplete"));
}
