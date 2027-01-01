use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use bribey_providers::probe::{Outcome, probe};
use bribey_providers::{Wire, default_profiles};

/// One-request server: sends `reply` (or nothing for a while) and returns what it was sent.
fn serve(reply: Option<&'static str>) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let mut buf = [0u8; 4096];
        let n = s.read(&mut buf).unwrap();
        match reply {
            Some(body) => write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap(),
            None => std::thread::sleep(Duration::from_secs(1)),
        }
        String::from_utf8_lossy(&buf[..n]).to_lowercase()
    });
    (url, server)
}

#[test]
fn anthropic_model_list_sends_x_api_key_and_no_bearer() {
    // SAFETY: a variable name no other test touches.
    unsafe { std::env::set_var("BRIBEY_TEST_ANTHROPIC_KEY", "fake-key-123456") };
    let (url, server) = serve(Some(r#"{"data":[{"id":"m1"}]}"#));
    let mut p = default_profiles().into_iter().find(|p| p.name == "anthropic").unwrap();
    assert_eq!(p.wire, Wire::Anthropic);
    (p.url, p.key_env) = (url, "BRIBEY_TEST_ANTHROPIC_KEY".into());
    assert_eq!(p.list_models().unwrap(), ["m1"]);
    let sent = server.join().unwrap();
    assert!(sent.contains("x-api-key: fake-key-123456"), "{sent}");
    assert!(!sent.contains("authorization"), "{sent}");
    assert!(sent.contains("limit=1000"));
}

#[test]
fn a_slow_model_is_reported_as_timed_out_and_a_200_as_working() {
    let mut p = default_profiles().into_iter().find(|p| p.name == "local").unwrap();
    let (url, server) = serve(None);
    p.url = url;
    assert_eq!(probe(&p, "m", Duration::from_millis(200), 7).outcome, Outcome::TimedOut);
    server.join().unwrap();
    let (url, server) = serve(Some("{}"));
    p.url = url;
    assert_eq!(probe(&p, "m", Duration::from_secs(5), 7).outcome, Outcome::Works);
    server.join().unwrap();
}
