//! Secret scan on outgoing model requests.
//!
//! Before an HTTP request leaves the machine, its body is checked for two things: text shaped like a
//! provider key (OpenAI, Anthropic, AWS, GitHub, Google, Slack, Stripe, private key blocks), and the exact
//! value of a secret this process loaded from its environment (`*_API_KEY`, `*_TOKEN`, `*_SECRET`,
//! `*_PASSWORD`). A match refuses the request. Errors name the secret TYPE only, never its value.
//!
//! shortcut: matchers are hand-written prefix and length checks, not a full grammar. They miss
//! secrets in unusual formats and can flag a long random string that happens to start with `sk-`.
//! Upgrade to a maintained scanner if false positives or misses show up in use.

/// A token shape: a fixed prefix, then at least `min` characters from `tail`.
struct Shape {
    prefix: &'static str,
    tail: fn(char) -> bool,
    min: usize,
    kind: &'static str,
}

fn alnum(c: char) -> bool {
    c.is_ascii_alphanumeric()
}

fn alnum_dash(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-' || c == '_'
}

fn upper_digit(c: char) -> bool {
    c.is_ascii_uppercase() || c.is_ascii_digit()
}

fn slack_tail(c: char) -> bool {
    c.is_ascii_alphanumeric() || c == '-'
}

/// Order matters: `sk-ant-` must be tried before the generic `sk-`.
const SHAPES: &[Shape] = &[
    Shape { prefix: "sk-ant-", tail: alnum_dash, min: 20, kind: "an Anthropic API key" },
    Shape { prefix: "sk-", tail: alnum_dash, min: 20, kind: "an OpenAI-style API key" },
    Shape { prefix: "AKIA", tail: upper_digit, min: 16, kind: "an AWS access key id" },
    Shape { prefix: "ASIA", tail: upper_digit, min: 16, kind: "an AWS session key id" },
    Shape { prefix: "ghp_", tail: alnum, min: 36, kind: "a GitHub token" },
    Shape { prefix: "gho_", tail: alnum, min: 36, kind: "a GitHub token" },
    Shape { prefix: "ghu_", tail: alnum, min: 36, kind: "a GitHub token" },
    Shape { prefix: "ghs_", tail: alnum, min: 36, kind: "a GitHub token" },
    Shape { prefix: "ghr_", tail: alnum, min: 36, kind: "a GitHub token" },
    Shape { prefix: "github_pat_", tail: alnum_dash, min: 22, kind: "a GitHub token" },
    Shape { prefix: "AIza", tail: alnum_dash, min: 35, kind: "a Google API key" },
    Shape { prefix: "xoxb-", tail: slack_tail, min: 10, kind: "a Slack token" },
    Shape { prefix: "xoxp-", tail: slack_tail, min: 10, kind: "a Slack token" },
    Shape { prefix: "xoxa-", tail: slack_tail, min: 10, kind: "a Slack token" },
    Shape { prefix: "xoxr-", tail: slack_tail, min: 10, kind: "a Slack token" },
    Shape { prefix: "xoxs-", tail: slack_tail, min: 10, kind: "a Slack token" },
    Shape { prefix: "sk_live_", tail: alnum, min: 16, kind: "a Stripe live key" },
    Shape { prefix: "rk_live_", tail: alnum, min: 16, kind: "a Stripe live key" },
];

/// Shortest value treated as a secret when it is found in the request. Shorter values would match ordinary words.
const MIN_LOADED_LEN: usize = 16;

const LOADED_SUFFIXES: &[&str] = &["_API_KEY", "_TOKEN", "_SECRET", "_PASSWORD"];

/// The secret values this process holds in its environment, as (variable name, value).
pub fn loaded_secrets() -> Vec<(String, String)> {
    std::env::vars().filter(|(name, value)| is_loaded_secret(name, value)).collect()
}

fn is_loaded_secret(name: &str, value: &str) -> bool {
    let upper = name.to_ascii_uppercase();
    value.len() >= MIN_LOADED_LEN && LOADED_SUFFIXES.iter().any(|s| upper.ends_with(s))
}

/// Returns a description of the first secret found in `text`, or `None` when the text is clean.
/// The description never contains a secret value.
pub fn scan(text: &str, loaded: &[(String, String)]) -> Option<String> {
    if let Some(kind) = shaped_secret(text) {
        return Some(kind.to_string());
    }
    if text.contains("-----BEGIN ") && text.contains("PRIVATE KEY-----") {
        return Some("a private key block".to_string());
    }
    loaded
        .iter()
        .find(|(_, value)| text.contains(value.as_str()))
        .map(|(name, _)| format!("the value of {name}"))
}

fn shaped_secret(text: &str) -> Option<&'static str> {
    for shape in SHAPES {
        for (start, _) in text.match_indices(shape.prefix) {
            let preceded_by_word = text[..start].chars().next_back().is_some_and(|c| c.is_ascii_alphanumeric());
            if preceded_by_word {
                continue;
            }
            let tail = text[start + shape.prefix.len()..].chars().take_while(|c| (shape.tail)(*c)).count();
            if tail >= shape.min {
                return Some(shape.kind);
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every value below is invented for tests. None is a real credential.
    const NO_LOADED: &[(String, String)] = &[];

    #[test]
    fn clean_prompt_passes() {
        assert_eq!(scan("fix the add() function in calc.js", NO_LOADED), None);
    }

    #[test]
    fn each_provider_shape_is_caught() {
        let cases = [
            ("sk-ant-FAKE0000000000000000000", "an Anthropic API key"),
            ("sk-FAKE0000000000000000000000", "an OpenAI-style API key"),
            ("AKIAFAKE0000000000000", "an AWS access key id"),
            ("ghp_FAKE000000000000000000000000000000000", "a GitHub token"),
            ("github_pat_FAKE0000000000000000000", "a GitHub token"),
            ("AIza0123456789abcdefghijklmnopqrstuvwxyz", "a Google API key"),
            ("xoxb-FAKE000000-0000", "a Slack token"),
            ("sk_live_FAKE00000000000000", "a Stripe live key"),
        ];
        for (text, kind) in cases {
            assert_eq!(scan(&format!("prompt {text} end"), NO_LOADED).as_deref(), Some(kind), "{text}");
        }
    }

    #[test]
    fn short_or_embedded_lookalikes_pass() {
        assert_eq!(scan("sk-short", NO_LOADED), None);
        assert_eq!(scan("the risk-FAKE00000000000000000000 is fine", NO_LOADED), None);
    }

    #[test]
    fn private_key_block_is_caught() {
        let text = "-----BEGIN RSA PRIVATE KEY-----\nMIIFAKE\n-----END RSA PRIVATE KEY-----";
        assert_eq!(scan(text, NO_LOADED).as_deref(), Some("a private key block"));
    }

    #[test]
    fn loaded_value_is_caught_and_only_its_name_is_reported() {
        let loaded = vec![("MY_SERVICE_TOKEN".to_string(), "invented-value-0123456789".to_string())];
        let found = scan("here is invented-value-0123456789 in a prompt", &loaded).expect("caught");
        assert_eq!(found, "the value of MY_SERVICE_TOKEN");
        assert!(!found.contains("invented-value"));
    }

    #[test]
    fn only_long_values_under_secret_names_are_loaded() {
        assert!(is_loaded_secret("OPENAI_API_KEY", "invented-value-0123456789"));
        assert!(is_loaded_secret("github_token", "invented-value-0123456789"));
        assert!(!is_loaded_secret("OPENAI_API_KEY", "short"));
        assert!(!is_loaded_secret("HOME_DIR", "invented-value-0123456789"));
    }
}
