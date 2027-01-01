//! A check may use TCP on 127.0.0.1 to a server it starts itself, and nothing else.
#![cfg(target_os = "linux")]

use std::path::PathBuf;

use bribey_harness::verify::{run_checks, sandbox_mode, CheckResult, Contract};

fn python(name: &str, code: &str) -> CheckResult {
    assert_eq!(sandbox_mode(), "landlock+seccomp", "these tests need Landlock ABI 3 and seccomp");
    let dir: PathBuf = std::env::temp_dir().join(format!("ceo-net-{name}-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let argv = vec!["python3".into(), "-c".into(), code.into()];
    let c = Contract { checks: vec![argv], ..Default::default() };
    let r = run_checks(&c, &dir, std::time::Duration::from_secs(20), &Default::default()).remove(0);
    let _ = std::fs::remove_dir_all(dir);
    r
}

#[test]
fn a_check_reaches_its_own_loopback_server_from_a_child_process_and_thread() {
    let r = python(
        "own",
        "import socket, subprocess, sys, threading\n\
         s = socket.socket(); s.bind(('127.0.0.1', 0))\n\
         t = threading.Thread(target=s.listen); t.start(); t.join()\n\
         client = 'import socket, sys; socket.create_connection((\"127.0.0.1\", int(sys.argv[1])), 5).sendall(b\"hi\")'\n\
         subprocess.run([sys.executable, '-c', client, str(s.getsockname()[1])], check=True)\n\
         print(s.accept()[0].recv(2).decode())",
    );
    assert_eq!((r.code, r.output.trim()), (Some(0), "hi"), "{r:?}");
}

#[test]
fn outside_addresses_other_interfaces_and_udp_stay_refused() {
    let r = python(
        "out",
        "import socket\n\
         def refused(what, f):\n\
         \x20   try: f()\n\
         \x20   except PermissionError: print('refused', what)\n\
         \x20   else: print('ALLOWED', what)\n\
         refused('connect', lambda: socket.create_connection(('1.1.1.1', 443), 5))\n\
         refused('fastopen', lambda: socket.socket().sendto(b'x', 0x20000000, ('1.1.1.1', 443)))\n\
         refused('fastopen-msg', lambda: socket.socket().sendmsg([b'x'], [], 0x20000000, ('1.1.1.1', 443)))\n\
         refused('wildcard', lambda: (s := socket.socket(), s.bind(('0.0.0.0', 0)), s.listen()))\n\
         refused('unbound', lambda: socket.socket().listen())\n\
         refused('udp', lambda: socket.socket(type=socket.SOCK_DGRAM))\n\
         refused('ipv6', lambda: socket.socket(socket.AF_INET6))",
    );
    assert_eq!(r.code, Some(0), "{r:?}");
    assert_eq!(r.output.matches("refused ").count(), 7, "{}", r.output);
}

#[test]
fn the_temp_folder_is_short_private_and_removed() {
    let r = python("tmp", "import os, tempfile; tempfile.mkstemp(); t = os.environ['TMPDIR']; print(t, os.environ['HOME'] == t, oct(os.stat(t).st_mode & 0o777))");
    let words: Vec<&str> = r.output.split_whitespace().collect();
    assert!(words.len() == 3 && words[0].starts_with("/tmp/bribey-") && words[1..] == ["True", "0o700"], "{r:?}");
    assert!(!std::path::Path::new(words[0]).exists());
}

#[test]
fn a_failing_check_keeps_its_output() {
    let r = python("fail", "import sys; print('to stdout', flush=True); print('to stderr', file=sys.stderr); sys.exit(3)");
    assert_eq!(r.code, Some(3));
    assert!(r.output.contains("to stdout") && r.output.contains("to stderr"), "{r:?}");
}
