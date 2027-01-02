use bribey_harness::{permission::{Mode, Policy, Rules}, search, web_read};
use serde_json::json;
use std::sync::atomic::AtomicBool;

#[test]
fn archive_search_read_and_follow_up() {
    let dir = std::env::temp_dir().join(format!("bribey-archive-{}", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    let file = dir.join("pages.json");
    let pages = ["one","two"].map(|host| json!({"url":format!("https://{host}.example/"),"title":"Socket","content":"The default socket timeout is thirty seconds. A zero socket timeout produces an error."}));
    std::fs::write(&file, json!(pages).to_string()).unwrap();
    // SAFETY: this integration binary has one test and no worker threads reading the environment.
    unsafe { std::env::set_var("BRIBEY_WEB_ARCHIVE", &file); }
    let policy = Policy { mode: Mode::Ask, rules: Rules::default(), log: Some(dir.join("audit")) };
    let cancel = AtomicBool::new(false);
    let query = json!({"query":"socket timeout"});
    assert!(search::run(&policy, &query, &mut |_| false, &cancel).is_err());
    let found = search::run(&policy, &query, &mut |_| true, &cancel).unwrap();
    assert!(found.contains("one.example") && found.contains("two.example"), "{found}");
    assert!(found.contains("thirty seconds") && found.contains("zero socket timeout"), "{found}");
    let args = json!({"question":"default socket timeout","follow_up":"zero timeout error"});
    let out = web_read::deep(&policy, &args, &mut |_| true, &cancel, &|_| panic!("network used")).unwrap();
    assert_eq!(out.matches("Source: ").count(), 4, "{out}");
    assert!(out.contains("Offline archive") && out.contains("Check 1") && out.contains("Check 2"), "{out}");
    assert!(out.contains("one.example") && out.contains("two.example"), "{out}");
    assert!(out.contains("thirty seconds") && out.contains("zero socket timeout"), "{out}");
    std::fs::remove_dir_all(dir).unwrap();
}
