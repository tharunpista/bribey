//! What the binary prints about the model asked for and the model that served, against fake vendor CLIs.
#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::process::Command;

fn bribey(route: &str, wire: &str, model: &str, script: &str, args: &[&str]) -> String {
    let dir = std::env::temp_dir().join(format!("bribey-routing-{}-{route}-{model}-{}", std::process::id(), args[0]));
    std::fs::create_dir_all(&dir).unwrap();
    let cli = dir.join("cli.sh");
    std::fs::write(&cli, script).unwrap();
    std::fs::set_permissions(&cli, std::fs::Permissions::from_mode(0o755)).unwrap();
    let toml = format!("[[provider]]\nname=\"{route}\"\naccess=\"subscription\"\nwire=\"{wire}\"\nbin=\"{}\"\nmodel=\"{model}\"\n", cli.display());
    std::fs::write(dir.join("providers.toml"), toml).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_bribey"))
        .args(args)
        .current_dir(&dir)
        .env("BRIBEY_HOME", &dir)
        .env("BRIBEY_PROVIDERS", dir.join("providers.toml"))
        .output()
        .unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr))
}

const CODEX: &str = r#"#!/bin/sh
if [ "$1" = login ]; then echo 'Logged in'; exit 0; fi
while [ "$1" != -o ]; do shift; done
cat >/dev/null
echo ok > "$2"
"#;

const CLAUDE: &str = r#"#!/bin/sh
if [ "$1" = auth ]; then echo '{"loggedIn": true}'; exit 0; fi
cat >/dev/null
echo '{"result":"ok","modelUsage":{"claude-haiku-5-5":{"outputTokens":5}}}'
"#;

#[test]
fn a_codex_reply_without_a_served_model_says_not_reported() {
    let out = bribey("codex-sub", "codex-cli", "gpt-x", CODEX, &["ask", "--provider", "codex-sub", "hi"]);
    assert!(out.contains("requested gpt-x, served by: not reported by codex-sub"), "{out}");
}

#[test]
fn an_unpinned_cli_route_is_shown_as_the_cli_default() {
    let out = bribey("claude-sub", "claude-cli", "claude-cli-default", CLAUDE, &["ask", "--provider", "claude-sub", "hi"]);
    assert!(out.contains("requested CLI default (not pinned), served by claude-haiku-5-5"), "{out}");
    assert!(!out.contains("claude-cli-default"), "{out}");
    let list = bribey("claude-sub", "claude-cli", "claude-cli-default", CLAUDE, &["models"]);
    let line = list.lines().find(|l| l.starts_with("claude-sub")).unwrap();
    assert!(line.contains("CLI default (not pinned; served model unknown until the reply)") && !line.contains("opus"), "{line}");
}

#[test]
fn a_pinned_model_that_another_model_served_is_a_mismatch() {
    let out = bribey("claude-sub", "claude-cli", "sonnet", CLAUDE, &["ask", "--provider", "claude-sub", "hi"]);
    assert!(out.contains("requested sonnet, served by claude-haiku-5-5 (mismatch)"), "{out}");
}
