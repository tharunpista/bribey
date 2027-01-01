#[test]
fn crlf_patch_applies_with_git() {
    let d = std::env::temp_dir().join(format!("bribey-gp-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    let (old, new) = ("one\r\ntwo\r\nthree\r\n", "one\r\n2\r\nthree\r\n");
    std::fs::write(d.join("a.txt"), old).unwrap();
    std::fs::write(d.join("p.patch"), bribey_harness::diff::file_patch("a.txt", Some(old.as_bytes()), Some(new.as_bytes()))).unwrap();
    assert!(std::process::Command::new("git").current_dir(&d).args(["-c", "core.autocrlf=false", "apply", "p.patch"]).status().unwrap().success());
    assert_eq!(std::fs::read_to_string(d.join("a.txt")).unwrap(), new);
    std::fs::remove_dir_all(&d).unwrap();
}
