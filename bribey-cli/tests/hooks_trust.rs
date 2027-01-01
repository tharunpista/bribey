//! `bribey hooks trust` without a terminal grants nothing.
use std::fs;
use std::process::{Command, Stdio};

#[test]
fn without_a_terminal_it_prints_the_pending_hooks_and_exits_2() {
    let root = std::env::temp_dir().join(format!("bribey-cli-trust-{}", std::process::id()));
    let _ = fs::remove_dir_all(&root);
    fs::create_dir_all(root.join("project/.bribey")).unwrap();
    let settings = "[[hook]]\nevent = \"stop\"\nargv = [\"echo\", \"a\\u001bb\"]\n";
    fs::write(root.join("project/.bribey/settings.toml"), settings).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_bribey"))
        .args(["hooks", "trust"])
        .current_dir(root.join("project"))
        .env("BRIBEY_HOME", root.join("home"))
        .stdin(Stdio::null())
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert_eq!(out.status.code(), Some(2), "{out:?}");
    assert!(text.contains(r#"argv = ["echo", "a\u{1b}b"]"#) && !text.contains('\u{1b}'), "{text}");
    assert!(!root.join("home/hook_trust.toml").exists());
}
