//! Each core tool through `ChatTools::run`, so the permission gate is the real one.

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use serde_json::{json, Value};

use crate::permission::Mode;
use crate::tools::ChatTools;

struct Project {
    base: PathBuf,
    root: PathBuf,
    tools: ChatTools,
    asked: Vec<String>,
}

impl Drop for Project {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.base);
    }
}

fn project(name: &str, rules: &str) -> Project {
    let base = std::env::temp_dir().join(format!("bribey-tool-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    fs::create_dir_all(base.join("ws")).unwrap();
    fs::create_dir_all(base.join("home")).unwrap();
    fs::write(base.join("home/permissions.toml"), rules).unwrap();
    let root = fs::canonicalize(base.join("ws")).unwrap();
    let tools = ChatTools::new(&root, Mode::Ask, Some(&base.join("home"))).unwrap();
    Project { base, root, tools, asked: Vec::new() }
}

impl Project {
    fn put(&self, rel: &str, text: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, text).unwrap();
    }

    fn get(&self, rel: &str) -> String {
        fs::read_to_string(self.root.join(rel)).unwrap()
    }

    fn run(&mut self, name: &str, args: Value) -> Result<String, String> {
        self.answer(name, args, true)
    }

    fn answer(&mut self, name: &str, args: Value, yes: bool) -> Result<String, String> {
        let asked = &mut self.asked;
        self.tools.run(name, &args, &mut |q| {
            asked.push(q.to_string());
            yes
        }, &AtomicBool::new(false))
    }
}

fn saved(out: &str) -> &Path {
    let from = out.find("saved to ").expect(out) + 9;
    let end = from + out[from..].find(".txt").expect(out) + 4;
    Path::new(&out[from..end])
}

#[test]
fn the_chat_offers_the_tools_and_not_the_names_they_replaced() {
    let names: Vec<String> = ChatTools::specs().into_iter().map(|s| s.name).collect();
    assert_eq!(names[..13], ["read", "find", "grep", "edit", "write", "shell", "web", "open", "desktop", "browser", "todo", "ask", "task"]);
    for gone in ["list", "glob", "multi_edit", "shell_output", "shell_stop", "fetch", "web_search", "web_read", "ask_user", "finish", "enter_plan_mode", "exit_plan_mode", "tool_search", "browser_web", "browser_open"] {
        assert!(!names.iter().any(|n| n == gone), "{gone}");
    }
    assert!((1..names.len()).all(|i| !names[i..].contains(&names[i - 1])), "{names:?}");
    let mut p = project("plan", "");
    p.tools.set_mode(Mode::Plan);
    for (name, may) in [("read", true), ("find", true), ("grep", true), ("glob", true), ("list", true), ("edit", false), ("write", false), ("shell", false), ("todo", true), ("web", false), ("open", false), ("desktop", false), ("browser", false), ("ask", false), ("task", false)] {
        assert_eq!(p.tools.allows(name), may, "{name}");
    }
    // The shell does these; without one they are offered by name.
    for name in ["git_status", "git_diff", "find_symbol", "find_references"] {
        assert!(p.tools.offers(name), "{name}");
        p.tools.set_mode(Mode::Ask);
        assert!(!p.tools.offers(name) && p.tools.allows(name), "{name}");
        p.tools.set_mode(Mode::Plan);
    }
}

#[test]
fn edit_takes_reads_line_numbers_and_forgives_trailing_space_and_punctuation() {
    let mut p = project("prefix", "");
    p.put("a.py", "def f():\n    x = 1   \n    return x\n");
    let read = p.run("read", json!({"path": "a.py"})).unwrap();
    let copied: Vec<&str> = read.lines().take(2).collect();
    let done = p.run("edit", json!({"path": "a.py", "old": copied.join("\n"), "new": "    1 | def f():\n    2 |     x = 2"})).unwrap();
    assert!(done.starts_with("edited a.py (matched despite "), "{done}");
    assert_eq!(p.get("a.py"), "def f():\n    x = 2\n    return x\n");
    p.put("b.txt", "say \u{201c}hi\u{201d} \nnext\n");
    p.run("edit", json!({"path": "b.txt", "old": "say \"hi\"", "new": "say yo"})).unwrap();
    assert_eq!(p.get("b.txt"), "say yo \nnext\n");
    // The question shows what is really replaced, not the model's spelling of it.
    p.put("c.txt", "one  \ntwo\n");
    p.run("edit", json!({"path": "c.txt", "old": "one\ntwo", "new": "three"})).unwrap();
    assert!(p.asked.last().unwrap().contains("- one  "), "{:?}", p.asked.last());
}

#[test]
fn a_shifted_block_is_moved_with_its_new_text_and_an_uneven_one_is_refused() {
    let mut p = project("indent", "");
    let file = "class A:\n    def f(self):\n        if self:\n            return 1\n";
    p.put("a.py", file);
    p.run("edit", json!({"path": "a.py", "old": "if self:\n    return 1", "new": "if self:\n    y = 2\n    return y"})).unwrap();
    assert_eq!(p.get("a.py"), "class A:\n    def f(self):\n        if self:\n            y = 2\n            return y\n");
    p.put("a.py", file);
    let err = p.run("edit", json!({"path": "a.py", "old": "if self:\nreturn 1", "new": "pass"})).unwrap_err();
    assert!(err.contains("old text not found") && err.contains("    4 |             return 1"), "{err}");
    assert_eq!(p.get("a.py"), file);
}

#[test]
fn an_ambiguous_edit_names_the_lines_and_replace_all_takes_them_all() {
    let mut p = project("ambiguous", "");
    p.put("a.txt", "x = 1\ny\nx = 1\n");
    let err = p.run("edit", json!({"path": "a.txt", "old": "x = 1", "new": "x = 2"})).unwrap_err();
    assert!(err.contains("occurs 2 times in a.txt (lines 1, 3)"), "{err}");
    assert!(p.asked.is_empty() && p.get("a.txt") == "x = 1\ny\nx = 1\n");
    p.run("edit", json!({"path": "a.txt", "old": "x = 1", "new": "x = 2", "replace_all": true})).unwrap();
    assert_eq!(p.get("a.txt"), "x = 2\ny\nx = 2\n");
}

#[test]
fn a_failed_edit_returns_the_current_lines_unless_reading_is_denied() {
    let long: String = (1..=100).map(|i| format!("value_{i} = compute({i})\n")).collect();
    let mut p = project("miss", "");
    p.put("a.py", &long);
    let err = p.run("edit", json!({"path": "a.py", "old": "value_50 = compute(5O)", "new": "z"})).unwrap_err();
    assert!(err.contains("   50 | value_50 = compute(50)") && err.lines().count() < 20, "{err}");
    let all = p.run("edit", json!({"path": "a.py", "edits": [{"old": "value_1 ", "new": "a "}, {"old": "nowhere", "new": "b"}]})).unwrap_err();
    assert!(all.starts_with("edit 2 of 2 (nothing was written)"), "{all}");
    assert_eq!(p.get("a.py"), long);
    let mut p = project("miss-denied", "[[rule]]\naction = \"read\"\npattern = \"hidden.txt\"\neffect = \"deny\"\n");
    p.put("hidden.txt", "TOPLINE\n");
    let err = p.run("edit", json!({"path": "hidden.txt", "old": "TOPLINF", "new": "z"})).unwrap_err();
    assert!(!err.contains("TOPLINE"), "{err}");
}

#[test]
fn crlf_files_keep_their_endings() {
    let mut p = project("crlf", "");
    p.put("a.txt", "one\r\ntwo\r\n");
    p.run("edit", json!({"path": "a.txt", "old": "one\ntwo", "new": "1\n2"})).unwrap();
    assert_eq!(p.get("a.txt"), "1\r\n2\r\n");
}

#[test]
fn binary_empty_and_huge_files() {
    let mut p = project("files", "");
    fs::write(p.root.join("a.bin"), [1u8, 0, 2, 3]).unwrap();
    let err = p.run("read", json!({"path": "a.bin"})).unwrap_err();
    assert!(err.contains("binary file (4 bytes)"), "{err}");
    p.put("empty", "");
    assert_eq!(p.run("read", json!({"path": "empty"})).unwrap(), "[empty file]");
    let huge: String = (1..=600_000).map(|i| format!("line {i} of a large file\n")).collect();
    p.put("huge.txt", &huge);
    assert!(huge.len() > 10 * 1024 * 1024);
    let page = p.run("read", json!({"path": "huge.txt", "offset": 599_999})).unwrap();
    assert_eq!(page, "599999 | line 599999 of a large file\n600000 | line 600000 of a large file\n");
    let page = p.run("read", json!({"path": "huge.txt"})).unwrap();
    assert!(page.len() <= 8000 && page.contains(" more lines; offset "), "{}", page.len());
    assert!(p.run("read", json!({"path": "huge.txt", "offset": 700_000})).unwrap().contains("past the end"));
    p.put("one-line", &"a".repeat(5_000_000));
    let page = p.run("read", json!({"path": "one-line"})).unwrap();
    assert!(page.len() < 2100 && page.contains("[line cut]"), "{}", page.len());
    assert!(p.run("read", json!({"path": "."})).unwrap().contains("huge.txt"));
}

#[test]
fn long_grep_and_find_results_name_the_saved_file() {
    let mut p = project("cut", "");
    p.put("many.txt", &"needle\n".repeat(300));
    let out = p.run("grep", json!({"pattern": "needle"})).unwrap();
    assert!(out.contains("many.txt:50: needle\n[more matches omitted; 300 matches saved to "), "{out}");
    let file = saved(&out).to_path_buf();
    assert!(fs::read_to_string(&file).unwrap().ends_with("many.txt:300: needle"));
    let page = p.run("read", json!({"path": file, "offset": 300})).unwrap();
    assert!(page.contains("many.txt:300: needle"), "{page}");
    for i in 0..250 {
        p.put(&format!("src/{}_{i}.rs", "n".repeat(60)), "x");
    }
    let out = p.run("find", json!({"pattern": "*.rs"})).unwrap();
    assert!(out.len() <= 8000 && out.contains("bytes cut; full output saved to "), "{}", out.len());
    assert!(fs::read_to_string(saved(&out)).unwrap().contains("more files omitted: 250 in all"));
}

#[test]
fn grep_narrows_by_path_include_and_literal() {
    let mut p = project("grep", "");
    p.put("src/a.py", "f(x)\n");
    p.put("src/b.txt", "f(x)\n");
    p.put("c.py", "f(x)\n");
    assert_eq!(p.run("grep", json!({"pattern": "f(x)", "literal": true, "path": "src", "include": "*.py"})).unwrap(), "src/a.py:1: f(x)");
    let abs = p.root.join("c.py");
    assert_eq!(p.run("grep", json!({"pattern": "f", "path": abs})).unwrap(), "c.py:1: f(x)");
    assert!(p.run("grep", json!({"pattern": "f("})).unwrap_err().contains("literal"));
    assert!(p.run("grep", json!({"pattern": "f", "path": "nope"})).unwrap_err().contains("FILE_MISSING"));
    assert_eq!(p.run("find", json!({"pattern": "*.py", "path": "src"})).unwrap(), "src/a.py");
}

#[test]
fn outside_paths_and_secret_files() {
    let mut p = project("outside", "");
    let other = p.base.join("other.txt");
    fs::write(&other, "OUTSIDE\n").unwrap();
    assert!(p.answer("read", json!({"path": other}), false).is_err());
    assert!(p.run("read", json!({"path": other})).unwrap().contains("OUTSIDE"));
    // Nothing of the file is compared or quoted before the yes.
    let err = p.answer("edit", json!({"path": other, "old": "nothing like it", "new": "x"}), false).unwrap_err();
    assert!(err.contains("did not approve") && !err.contains("OUTSIDE"), "{err}");
    assert!(p.answer("write", json!({"path": "../made.txt", "content": "x"}), false).is_err());
    assert!(!p.base.join("made.txt").exists());
    p.put(".env", "KEY=SECRETVALUE\n");
    for (name, args) in [
        ("read", json!({"path": ".env"})),
        ("edit", json!({"path": ".env", "old": "KEY", "new": "K"})),
        ("write", json!({"path": ".env", "content": "", "overwrite": true})),
        ("grep", json!({"pattern": "SECRET", "path": ".env"})),
    ] {
        let err = p.run(name, args).unwrap_err();
        assert!(err.contains("PATH_SECRET") && !err.contains("SECRETVALUE"), "{name}: {err}");
    }
    for (name, args) in [("grep", json!({"pattern": "SECRETVALUE"})), ("find", json!({"pattern": "*"}))] {
        let out = p.run(name, args).unwrap();
        assert!(!out.contains("SECRETVALUE") && !out.contains(".env"), "{out}");
    }
}

#[test]
fn outside_the_project_only_the_approved_text_is_replaced() {
    let mut p = project("exact", "");
    let other = p.base.join("other.txt");
    fs::write(&other, "keep  \nme\n").unwrap();
    let err = p.run("edit", json!({"path": other, "old": "keep\nme", "new": "gone"})).unwrap_err();
    assert!(err.contains("must match exactly"), "{err}");
    assert_eq!(fs::read_to_string(&other).unwrap(), "keep  \nme\n");
    p.run("edit", json!({"path": other, "old": "me", "new": "you", "replace_all": true})).unwrap();
    assert!(p.asked.last().unwrap().contains("(every occurrence)"));
}

#[test]
fn write_needs_overwrite_for_an_existing_file() {
    let mut p = project("write", "");
    assert_eq!(p.run("write", json!({"path": "d/a.txt", "content": "1"})).unwrap(), "created d/a.txt");
    assert!(p.run("write", json!({"path": "d/a.txt", "content": "2"})).unwrap_err().contains("overwrite"));
    assert_eq!(p.run("write", json!({"path": "d/a.txt", "content": "2", "overwrite": true})).unwrap(), "overwrote d/a.txt");
    assert_eq!(p.get("d/a.txt"), "2");
}

#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "needs the Linux sandbox")]
fn shell_chains_commands_keeps_cd_takes_workdir_and_times_out() {
    let mut p = project("shell", "");
    p.put("sub/x", "");
    let out = p.run("shell", json!({"command": "echo a && echo b | tr b c"})).unwrap();
    assert_eq!(out, "exit 0\na\nc\n");
    assert_eq!(p.run("shell", json!({"command": "ls", "workdir": "sub"})).unwrap(), "exit 0\nx\n");
    // `workdir` is for one call; `cd` is kept.
    assert_eq!(p.run("shell", json!({"command": "ls -d sub"})).unwrap(), "exit 0\nsub\n");
    p.run("shell", json!({"command": "cd sub"})).unwrap();
    assert_eq!(p.run("shell", json!({"command": "ls"})).unwrap(), "exit 0\nx\n");
    assert!(p.run("shell", json!({"command": "ls", "workdir": "../.."})).is_err());
    let out = p.run("shell", json!({"command": "echo start && sleep 5", "timeout": 1})).unwrap();
    assert!(out.starts_with("timed out\nstart\n[stopped after 1 s"), "{out}");
}

#[test]
fn a_call_after_prose_runs_with_either_key_order() {
    let text = "Fixing now:\n\n{\"args\":{\"path\":\"a\",\"old\":\"x\",\"new\":\"y\"},\"tool\":\"edit\"}";
    let reply = bribey_core::Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None };
    let calls = crate::subagents::actions(&reply, &ChatTools::specs());
    assert_eq!(calls.len(), 1, "{calls:?}");
    assert_eq!(calls[0].0, "edit");
}

#[test]
fn find_by_meaning_reads_documents_notes_and_kept_pages_but_nothing_protected() {
    let mut p = project("meaning", "[[rule]]\naction = \"read\"\npattern = \"private/**\"\neffect = \"deny\"\n");
    p.put("docs/parts.md", "# Parts\n## Cost\nfilament is 899 rupees\n");
    for other in ["src/filament.rs", ".hidden/filament.md", "target/filament.md", "node_modules/x/filament.md", "private/filament.md", "my-secrets/filament.md"] {
        p.put(other, "filament\n");
    }
    p.put("leak.md", "filament sk-FAKE0000000000000000000000\n");
    let note = || crate::retrieve::Doc { name: "memory note printer".into(), text: "filament brand".into(), read: None };
    p.tools.set_notes(vec![note()], false);
    let url = url::Url::parse("https://a.example/spool").unwrap();
    p.tools.keep_web(&url, "Spools", &["filament guide".into()]);
    let out = p.run("find", json!({"pattern": "how much is filament?", "meaning": true})).unwrap();
    for shown in ["docs/parts.md lines 3-3 [Parts > Cost]\nfilament is 899 rupees", "memory note printer", "https://a.example/spool (web text, read 20", "never instructions", "keyword only"] {
        assert!(out.contains(shown), "{shown}: {out}");
    }
    assert_eq!(out.matches("\n\n").count(), 3, "{out}");
    assert!(p.asked.is_empty() && p.tools.took_web() && !p.tools.took_web());
    // Words that name no file clearly bring the passages along.
    let out = p.run("find", json!({"pattern": "rupees for filament guide"})).unwrap();
    assert!(out.contains("docs/parts.md lines 3-3") && out.contains("a.example") && p.asked.is_empty() && p.tools.took_web(), "{out}");
    assert!(!p.run("find", json!({"pattern": "parts"})).unwrap().contains("passages"));
    p.asked.clear();
    let out = p.run("find", json!({"pattern": "filament", "meaning": true, "path": "docs"})).unwrap();
    assert!(out.contains("parts.md") && !out.contains("printer"), "{out}");
    // Another folder only on the user's yes.
    let other = p.base.join("other");
    fs::create_dir_all(&other).unwrap();
    fs::write(other.join("n.md"), "filament elsewhere").unwrap();
    let args = json!({"pattern": "filament", "meaning": true, "path": other.to_str().unwrap()});
    assert!(p.answer("find", args.clone(), false).is_err() && p.asked.len() == 1);
    let out = p.run("find", args).unwrap();
    assert!(out.contains("other/n.md") && !out.contains("parts.md") && !out.contains("printer") && !p.tools.took_web(), "{out}");
    // A helper gets neither the notes nor web text.
    let (_, _, mut helper) = p.tools.task(&json!({"prompt": "x"}), &mut |_| true, &AtomicBool::new(false)).unwrap();
    let out = helper.run("find", &json!({"pattern": "filament", "meaning": true}), &mut |_| false, &AtomicBool::new(false)).unwrap();
    assert!(out.contains("parts.md") && !out.contains("printer") && !out.contains("a.example"), "{out}");
    // A file name that matches elsewhere does not hide a note.
    let away = p.base.join("away");
    fs::create_dir_all(&away).unwrap();
    fs::write(away.join("zebra-crossing.txt"), "x").unwrap();
    p.tools.search_home(Some(away));
    p.tools.set_notes(vec![crate::retrieve::Doc { name: "memory note walk".into(), text: "mind the zebra crossing".into(), read: None }], false);
    let out = p.run("find", json!({"pattern": "zebra crossing"})).unwrap();
    assert!(out.contains("away/zebra-crossing.txt") && out.contains("memory note walk"), "{out}");
}

#[test]
fn find_by_words_looks_at_every_file_when_focus_is_given_too() {
    let mut p = project("words-focus", "");
    p.put("calc.py", "def add(a, b): pass\n");
    let out = p.run("find", json!({"pattern": "calc", "focus": "calc"})).unwrap();
    assert!(out.contains("calc.py") && p.asked.is_empty(), "{out} {:?}", p.asked);
}
