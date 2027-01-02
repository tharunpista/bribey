//! Calls each harness-owned tool directly, without asking a model to route or format a call.
use bribey_harness::{permission::Mode, tools::ChatTools};
use serde_json::{json, Value};
use std::{fs, sync::atomic::AtomicBool};

fn call(tools: &mut ChatTools, name: &str, args: Value) -> String {
    tools
        .run(name, &args, &mut |_| true, &AtomicBool::new(false))
        .unwrap_or_else(|e| panic!("{name} failed for {args}: {e}"))
}

#[test]
fn harness_tools_return_fixture_evidence_through_real_dispatch() {
    let base = std::env::temp_dir().join(format!("bribey-tool-owners-{}", std::process::id()));
    let _ = fs::remove_dir_all(&base);
    let project = base.join("project");
    let home = base.join("settings");
    fs::create_dir_all(project.join("src")).unwrap();
    fs::create_dir_all(&home).unwrap();
    fs::write(
        project.join("src/a.rs"),
        "fn alpha() {}\nfn caller() { alpha(); }\n",
    )
    .unwrap();
    fs::write(
        project.join("src/b.rs"),
        "fn beta() {}\npub fn alpha() {}\n",
    )
    .unwrap();

    let urls = ["https://one.example/", "https://two.example/"];
    let archive = base.join("archive.json");
    fs::write(
        &archive,
        json!([
            {"url": urls[0], "title": "Socket", "content": "The default socket timeout is thirty seconds."},
            {"url": urls[1], "title": "Subprocess", "content": "A zero socket timeout raises an error."}
        ])
        .to_string(),
    )
    .unwrap();
    let mut permissions = String::new();
    for target in ["offline-archive", urls[0], urls[1]] {
        permissions.push_str(&format!(
            "[[rule]]\naction = \"web\"\npattern = \"{target}\"\neffect = \"allow\"\n"
        ));
    }
    fs::write(home.join("permissions.toml"), permissions).unwrap();
    // This integration binary has one test, so no other test can observe this process-local archive path.
    unsafe {
        std::env::set_var("BRIBEY_WEB_ARCHIVE", &archive);
    }
    let mut tools = ChatTools::new(&project, Mode::Ask, Some(&home)).unwrap();

    let definition = call(&mut tools, "find_symbol", json!({"name":"alpha"}));
    assert!(
        definition.contains("src/a.rs:1") && definition.contains("src/b.rs:2"),
        "{definition}"
    );
    let scoped_definition = call(
        &mut tools,
        "find_symbol",
        json!({"name":"alpha","path":"src/a.rs"}),
    );
    assert!(
        scoped_definition.contains("src/a.rs:1"),
        "{scoped_definition}"
    );
    assert!(
        !scoped_definition.contains("src/b.rs:"),
        "{scoped_definition}"
    );

    let callers = call(
        &mut tools,
        "find_references",
        json!({"name":"alpha","calls_only":true}),
    );
    assert!(
        callers.contains("src/a.rs:2") && callers.contains("possible call"),
        "{callers}"
    );
    assert!(!callers.contains("src/a.rs:1:"), "{callers}");

    let matches = call(
        &mut tools,
        "grep",
        json!({"pattern":"alpha();","literal":true}),
    );
    assert!(
        matches.contains("src/a.rs:2:") && !matches.contains("src/b.rs:"),
        "{matches}"
    );
    let folded = call(
        &mut tools,
        "grep",
        json!({"pattern":"ALPHA();","literal":true,"ignore_case":true}),
    );
    assert!(folded.contains("src/a.rs:2:"), "{folded}");
    let scoped = call(
        &mut tools,
        "grep",
        json!({"pattern":"alpha();","literal":true,"path":"src/a.rs","context":5}),
    );
    assert!(
        scoped.contains("src/a.rs:2:") && !scoped.contains("src/b.rs:"),
        "{scoped}"
    );
    let bad_flag = tools
        .run(
            "grep",
            &json!({"pattern":"alpha","ignore_case":"true"}),
            &mut |_| true,
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        bad_flag.contains("ignore_case must be a boolean"),
        "{bad_flag}"
    );
    let bad_context = tools
        .run(
            "grep",
            &json!({"pattern":"alpha","context":-1}),
            &mut |_| true,
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        bad_context.contains("context must be a nonnegative integer"),
        "{bad_context}"
    );
    let bad_context_range = tools
        .run(
            "grep",
            &json!({"pattern":"alpha","context":6}),
            &mut |_| true,
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(
        bad_context_range.contains("context must be between 0 and 5"),
        "{bad_context_range}"
    );
    let bad_path = tools
        .run(
            "grep",
            &json!({"pattern":"alpha","path":true}),
            &mut |_| true,
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(bad_path.contains("path must be a string"), "{bad_path}");

    let paths = call(
        &mut tools,
        "glob",
        json!({"pattern":"**/*.rs","here":true,"preview":false}),
    );
    assert!(
        paths.contains("src/a.rs") && paths.contains("src/b.rs"),
        "{paths}"
    );
    assert!(!paths.contains("outside/"), "{paths}");
    let bad_focus = tools
        .run(
            "glob",
            &json!({"pattern":"**/*.rs","focus":true}),
            &mut |_| true,
            &AtomicBool::new(false),
        )
        .unwrap_err();
    assert!(bad_focus.contains("focus must be a string"), "{bad_focus}");

    let search = call(&mut tools, "web_search", json!({"query":"socket timeout"}));
    assert!(
        search.contains(urls[0]) && search.contains(urls[1]),
        "{search}"
    );
    assert!(
        search.contains("thirty seconds") && search.contains("raises an error"),
        "{search}"
    );

    let read = call(
        &mut tools,
        "web_read",
        json!({"question":"default socket timeout","urls":[urls[0]]}),
    );
    assert!(
        read.contains("Source: https://one.example/") && read.contains("thirty seconds"),
        "{read}"
    );

    let research = call(
        &mut tools,
        "deep_research",
        json!({"question":"default socket timeout","follow_up":"zero timeout error","urls":urls}),
    );
    assert!(
        research.contains("Check 1") && research.contains("Check 2"),
        "{research}"
    );
    assert!(
        research.contains("thirty seconds") && research.contains("raises an error"),
        "{research}"
    );

    let _ = fs::remove_dir_all(base);
}
