use std::io::{Read, Write};
use std::net::TcpListener;
use std::time::Duration;

use bribey_providers::probe::{Outcome, probe};
use bribey_providers::{Wire, default_profiles};

/// Reads headers and the `Content-Length` body. Closing a socket with unread bytes makes Windows reset the
/// connection, so the client would see a transport error instead of the reply.
fn read_whole_request(s: &mut std::net::TcpStream) -> String {
    let mut data = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = s.read(&mut buf).unwrap_or(0);
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&data).to_lowercase();
        if let Some(head_end) = text.find("\r\n\r\n") {
            let length = text[..head_end]
                .lines()
                .find_map(|l| l.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok()))
                .unwrap_or(0);
            if data.len() >= head_end + 4 + length {
                break;
            }
        }
    }
    String::from_utf8_lossy(&data).into_owned()
}

/// One-request server: sends `reply` (or nothing for a while) and returns what it was sent.
fn serve(reply: Option<&'static str>) -> (String, std::thread::JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        let request = read_whole_request(&mut s);
        match reply {
            Some(body) => write!(s, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len()).unwrap(),
            None => std::thread::sleep(Duration::from_secs(1)),
        }
        request.to_lowercase()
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

#[test]
fn another_web_server_on_the_port_is_not_a_ready_model_server() {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming().flatten() {
            use std::io::{Read, Write};
            let mut stream = stream;
            let _ = stream.read(&mut [0; 2048]);
            let _ = stream.write_all(b"HTTP/1.1 404 Not Found\r\nContent-Length: 6\r\nConnection: close\r\n\r\n<html>");
        }
    });
    let mut p = bribey_providers::default_profiles().into_iter().find(|p| p.name == "local").unwrap();
    p.url = format!("http://127.0.0.1:{port}/v1");
    assert!(p.ready().unwrap_err().contains("lists no models"));
}
