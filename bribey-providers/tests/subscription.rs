//! Fake vendor CLIs stand in for claude, codex and agy; no network and no real account.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::time::Duration;

use bribey_core::{Message, Model, Role};
use bribey_providers::{catalog, subscription_vendors, Profile, ProviderModel};

const CLAUDE: &str = r#"#!/bin/sh
[ "$1 $2" = "auth status" ] && { echo '{"loggedIn": true}'; exit 0; }
cat >/dev/null
printf '{"result":"%s"}' "$*""#;

const CODEX: &str = r#"#!/bin/sh
[ "$1 $2" = "login status" ] && { echo "Logged in using ChatGPT" >&2; exit 0; }
[ "$1 $2" = "debug models" ] && { echo '{"models":[{"slug":"c-one","visibility":"list"},{"slug":"c-hidden","visibility":"hide"}]}'; exit 0; }
cat >/dev/null
all="$*"
while [ $# -gt 0 ]; do [ "$1" = "-o" ] && out="$2"; shift; done
echo "$all" > "$out""#;

const AGY: &str = r#"#!/bin/sh
[ "$1 $2" = "login --status" ] && { echo "Signed in as secret@example.com"; exit 0; }
[ "$1" = "models" ] && { echo "Fetching available models..."; printf 'g-high\tG (High)\ng-low\tG (Low)\n'; exit 0; }
echo "$*""#;

// One test: writing a script while another thread forks can fail with "text file busy".
#[test]
fn signed_in_clis_are_listed_and_receive_the_chosen_model() {
    let dir = std::env::temp_dir().join(format!("bribey-fake-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = |name: &str, body: &str| {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    };
    let route = |name: &str, bin: String| {
        let mut p: Profile = catalog::builtin().into_iter().find(|p| p.name == name).unwrap();
        if !p.status.is_empty() {
            p.status[0] = bin.clone();
        }
        p.bin = bin;
        p
    };
    let agy = route("antigravity-sub", script("agy", AGY));
    let routes = [route("claude-sub", script("claude", CLAUDE)), route("codex-sub", script("codex", CODEX)), agy];
    let signed_out = route("claude-sub", script("claude-out", "#!/bin/sh\necho '{\"loggedIn\": false}'"));

    let vendors = subscription_vendors(&routes);
    let models: Vec<Vec<String>> = vendors.iter().map(|v| v.models.clone().unwrap()).collect();
    assert_eq!(models, [vec!["fable", "opus", "sonnet"], vec!["c-one"], vec!["g-high", "g-low"]]);
    assert!(vendors.iter().all(|v| v.signed_in));
    assert!(!format!("{vendors:?}").contains("secret@"));

    let out = &subscription_vendors(&[signed_out])[0];
    assert!(!out.signed_in && out.models.is_err());

    for (v, flag) in vendors.iter().zip(["--model opus", "-m c-one", "--model g-low"]) {
        let mut p = v.profile.clone();
        p.model = flag.split(' ').nth(1).unwrap().into();
        let ask = [Message { role: Role::User, content: "hi".into() }];
        let reply = ProviderModel::new(p, Duration::from_secs(10)).complete(&ask, &[], 100).unwrap();
        assert!(reply.text.contains(flag), "{}: {}", v.profile.name, reply.text);
        if v.profile.name == "antigravity-sub" {
            assert!(reply.text.starts_with(flag), "{}", reply.text);
            assert!(reply.text.contains("--sandbox") && reply.text.contains("You have no tools of your own") && !reply.text.contains("--dangerously"), "{}", reply.text);
        }
    }
    let _ = std::fs::remove_dir_all(&dir);
}

// An exit 0 with no answer, or a Claude error reply, must be an error, not an empty successful reply.
#[test]
fn silent_or_error_replies_are_errors() {
    let dir = std::env::temp_dir().join(format!("bribey-silent-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let script = |name: &str, body: &str| {
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path.display().to_string()
    };
    let ask = [Message { role: Role::User, content: "hi".into() }];
    let route = |name: &str, bin: String| {
        let mut p: Profile = catalog::builtin().into_iter().find(|p| p.name == name).unwrap();
        p.bin = bin;
        p
    };
    // Codex exits 0 but never writes its answer file.
    let codex = route("codex-sub", script("codex", "#!/bin/sh\n[ \"$1 $2\" = \"login status\" ] && { echo \"Logged in using ChatGPT\" >&2; exit 0; }\ncat >/dev/null\nexit 0\n"));
    let err = ProviderModel::new(codex, Duration::from_secs(10)).complete(&ask, &[], 100).unwrap_err();
    assert!(err.to_string().contains("wrote no answer file"), "{err}");
    // Claude exits 0 with an error flag in its JSON.
    let claude = route("claude-sub", script("claude", "#!/bin/sh\n[ \"$1 $2\" = \"auth status\" ] && { echo '{\"loggedIn\": true}'; exit 0; }\ncat >/dev/null\necho '{\"is_error\":true,\"result\":\"quota exceeded\"}'\n"));
    let err = ProviderModel::new(claude, Duration::from_secs(10)).complete(&ask, &[], 100).unwrap_err();
    assert!(err.to_string().contains("quota exceeded"), "{err}");
    // agy exits 0 with nothing on stdout: the reason it gave on stderr is shown.
    let agy = route("antigravity-sub", script("agy", "#!/bin/sh\n[ \"$1 $2\" = \"login --status\" ] && { echo \"Signed in\"; exit 0; }\necho 'command was auto-denied' >&2\nexit 0\n"));
    let mut agy = agy;
    if !agy.status.is_empty() {
        agy.status[0] = agy.bin.clone();
    }
    let err = ProviderModel::new(agy, Duration::from_secs(10)).complete(&ask, &[], 100).unwrap_err();
    assert!(err.to_string().contains("auto-denied"), "{err}");
    let _ = std::fs::remove_dir_all(&dir);
}

// A busy or unreachable service behind a CLI is asked again, a bounded number of times; a used-up plan is not.
#[test]
fn a_cli_is_retried_only_when_its_service_was_busy_or_unreachable() {
    let dir = std::env::temp_dir().join(format!("bribey-busy-cli-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let ask = [Message { role: Role::User, content: "hi".into() }];
    for (says, tries) in [("API Error: 529 Overloaded", 3), ("API Error: 429 rate_limit_error", 3), ("getaddrinfo EAI_AGAIN api.anthropic.com", 3), ("Claude usage limit reached, resets 5pm", 1), ("Invalid API key", 1)] {
        let (bin, count) = (dir.join("claude"), dir.join("count"));
        std::fs::write(&count, "").unwrap();
        let body = format!("#!/bin/sh\n[ \"$1 $2\" = \"auth status\" ] && {{ echo '{{\"loggedIn\": true}}'; exit 0; }}\ncat >/dev/null\necho x >> {}\necho '{{\"is_error\":true,\"result\":\"{says}\"}}'\n", count.display());
        std::fs::write(&bin, body).unwrap();
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let mut p: Profile = catalog::builtin().into_iter().find(|p| p.name == "claude-sub").unwrap();
        p.bin = bin.display().to_string();
        let mut m = ProviderModel::new(p, Duration::from_secs(10));
        m.retry.sleep = |_| {};
        let err = m.complete(&ask, &[], 100).unwrap_err().to_string();
        assert!(err.contains(says) && err.contains("(tried 3 times)") == (tries == 3), "{err}");
        assert_eq!(std::fs::read_to_string(&count).unwrap().lines().count(), tries, "{says}");
    }
    let _ = std::fs::remove_dir_all(&dir);
}
