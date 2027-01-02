//! `web_search`: one GET to the search endpoint the user set in the providers file:
//!
//! ```toml
//! [search]
//! url = "https://search.example.com/search?format=json"
//! key_env = "SEARCH_API_KEY"   # optional; sent as a Bearer token
//! ```
//!
//! The request adds `q` and `count`. The answer must be JSON `{"results": [{"title", "url", "snippet"}]}`;
//! `content` or `description` are read in place of `snippet`, which covers SearXNG.

use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use bribey_core::ToolSpec;
use serde_json::{json, Value};

use crate::permission::{Action, Confirm, Policy, Risk};

const NOT_SET: &str = "no search endpoint configured";
const MAX_OUTPUT_BYTES: usize = 8000;
const MAX_RESPONSE_BYTES: u64 = 512 * 1024;
const TIMEOUT: Duration = Duration::from_secs(20);
const MAX_QUERY_CHARS: usize = 500;
const CUT: &str = "\n[more results omitted]";

#[derive(Debug)]
struct Endpoint {
    url: url::Url,
    key_env: Option<String>,
}

/// None when the file or its `[search]` table is absent. Errors never quote the file, which could hold a key.
fn load(path: Option<&Path>) -> Result<Option<Endpoint>, String> {
    let bad = |why: &str| format!("the [search] table of the providers file is not usable: {why}");
    let text = match path.map(std::fs::read_to_string) {
        None => return Ok(None),
        Some(Err(e)) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Some(Err(_)) => return Err(bad("the file cannot be read")),
        Some(Ok(text)) => text,
    };
    let file: toml::Table = toml::from_str(&text).map_err(|_| bad("the file is not valid TOML"))?;
    let Some(table) = file.get("search") else { return Ok(None) };
    let table = table.as_table().ok_or_else(|| bad("it is not a table"))?;
    if table.iter().any(|(k, v)| !matches!(k.as_str(), "url" | "key_env") || !v.is_str()) {
        return Err(bad("only the strings url and key_env are allowed"));
    }
    let text = |key: &str| table.get(key).and_then(|v| v.as_str()).filter(|s| !s.is_empty());
    let url = url::Url::parse(text("url").ok_or_else(|| bad("url is missing"))?).map_err(|_| bad("url does not parse"))?;
    // Plain http only to a fake server in this crate's own tests.
    let local_test = cfg!(test) && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    if url.scheme() != "https" && !local_test {
        return Err(bad("url must be https"));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(bad("url must not hold a user name or password"));
    }
    Ok(Some(Endpoint { url, key_env: text("key_env").map(String::from) }))
}

fn config_path() -> Option<std::path::PathBuf> {
    // The crate's own tests must not read the user's file.
    if cfg!(test) {
        return std::env::var_os("BRIBEY_PROVIDERS").map(Into::into);
    }
    bribey_providers::catalog::user_path()
}

// Explicit offline mode. A missing or invalid archive must never trigger a network request.
pub(crate) fn offline() -> bool {
    std::env::var_os("BRIBEY_WEB_ARCHIVE").is_some()
}

pub(crate) fn archive() -> Result<Vec<Value>, String> {
    let path = std::env::var_os("BRIBEY_WEB_ARCHIVE").ok_or("no archive selected")?;
    let mut data = Vec::new();
    if !std::path::Path::new(&path).is_file() { return Err("archive must be a regular file".into()); }
    let file = std::fs::File::open(path).map_err(|_| "cannot open BRIBEY_WEB_ARCHIVE")?;
    if !file.metadata().is_ok_and(|m| m.is_file()) { return Err("archive must be a regular file".into()); }
    file.take(8_388_609).read_to_end(&mut data).map_err(|_| "archive read failed")?;
    if data.len() > 8_388_608 { return Err("archive exceeds 8 MiB".into()); }
    let mut pages: Vec<Value> = serde_json::from_slice(&data).map_err(|_| "expected a JSON array of archived pages")?;
    if pages.is_empty() { return Err("empty archive".into()); }
    for page in &mut pages {
        let mut url = page["url"].as_str().and_then(|u| url::Url::parse(u).ok())
            .filter(|u| u.scheme() == "https" && u.username().is_empty() && u.password().is_none())
            .ok_or("archive needs HTTPS URLs without credentials")?;
        url.set_fragment(None);
        page["url"] = json!(url.as_str());
        if !page["content"].is_string() { return Err("archive page needs content".into()); }
    }
    Ok(pages)
}

pub fn status() -> Result<String, String> {
    if offline() { return archive().map(|pages| format!("offline archive, {} pages", pages.len())); }
    let endpoint = load(config_path().as_deref())?.ok_or(NOT_SET)?;
    if endpoint.key_env.as_ref().is_some_and(|key| !bribey_providers::keys::usable(key)) {
        return Err("search key unavailable in this process".into());
    }
    Ok("HTTPS endpoint configured, connectivity unchecked".into())
}

fn archived_results(query: &str, max: usize) -> Result<String, String> {
    let words: std::collections::BTreeSet<_> = query.to_lowercase().split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 1).map(str::to_owned).collect();
    let mut hits = Vec::new();
    for mut page in archive()? {
        let body = page["content"].take();
        let text = body.as_str().unwrap_or_default();
        let index = format!("{} {}", page["title"], text).to_lowercase();
        let score = words.iter().filter(|w| index.contains(w.as_str())).count();
        if score > 0 {
            page["snippet"] = json!(text.chars().take(300).collect::<String>());
            hits.push((std::cmp::Reverse(score), page));
        }
    }
    hits.sort_by_key(|v| v.0);
    let results: Vec<_> = hits.into_iter().map(|(_, p)| p).collect();
    let (out, _) = format_results(json!({"results":results}).to_string().as_bytes(), max, None)?;
    Ok(format!("Offline archive (untrusted, freshness unknown)\n{out}"))
}

/// The tool's entry for the registry; None, so not offered to the model, without a usable endpoint.
pub fn spec() -> Option<ToolSpec> {
    (offline() || load(config_path().as_deref()).ok().flatten().is_some()).then(|| ToolSpec {
        name: "web_search".into(),
        description: if offline() { "Search saved pages only, no live network.".into() } else { "Search the web: title, address and snippet per result. max_results: 1 to 10, default 5.".into() },
        schema: json!({"type": "object", "properties": {"query": {"type": "string"}, "max_results": {"type": "integer"}}, "required": ["query"]}),
    })
}

/// One `web_search` call. Every path leaves an audit line; none holds the query or the key.
/// `approve` is shown the query, so the caller passes it through the same text cleaning as other questions.
pub fn run(policy: &Policy, args: &Value, approve: &mut dyn FnMut(&str) -> bool, cancel: &AtomicBool) -> Result<String, String> {
    if offline() {
        let q = args["query"].as_str().map(str::trim).filter(|q| !q.is_empty() && q.chars().count() <= 500 && !q.chars().any(char::is_control)).ok_or("invalid search query")?;
        let max = args.get("max_results").unwrap_or(&Value::Null);
        let limit = if args.get("max_results").is_some() { max.as_u64().ok_or("invalid max_results")?.clamp(1,10) } else { 5 };
        policy.permit(Action::Web, "offline-archive", "archive search", Risk::Transfer,
            Some(Confirm { question: "send saved search snippets to the model?", approve, cancel }))?;
        if cancel.load(Ordering::SeqCst) { return Err("cancelled".into()); }
        return archived_results(q, limit as usize);
    }
    run_at(config_path().as_deref(), policy, args, approve, cancel)
}

fn run_at(
    config: Option<&Path>,
    policy: &Policy,
    args: &Value,
    approve: &mut dyn FnMut(&str) -> bool,
    cancel: &AtomicBool,
) -> Result<String, String> {
    let invalid = |why: String| {
        policy.record("web", "", "invalid", "web_search not run")?;
        Err::<String, String>(why)
    };
    let query = args.get("query").and_then(Value::as_str).map(str::trim).unwrap_or("");
    let chars = query.chars().count();
    if chars == 0 || chars > MAX_QUERY_CHARS || query.chars().any(char::is_control) {
        return invalid(format!("query must be 1 to {MAX_QUERY_CHARS} characters on one line"));
    }
    if args.get("max_results").is_some_and(|v| !v.is_u64()) {
        return invalid("max_results must be a nonnegative integer".into());
    }
    let max = args.get("max_results").and_then(Value::as_u64).unwrap_or(5).clamp(1, 10);
    let endpoint = match load(config) {
        Ok(Some(endpoint)) => endpoint,
        Ok(None) => return invalid(NOT_SET.into()),
        Err(why) => return invalid(why),
    };
    let mut target = endpoint.url.clone();
    target.set_query(None);
    let logged = format!("query {chars} chars");
    let question = format!("search the web at {} for: {query}?", target.host_str().unwrap_or("?"));
    policy.permit(Action::Web, target.as_str(), &logged, Risk::Routine, Some(Confirm { question: &question, approve, cancel }))?;
    if cancel.load(Ordering::SeqCst) {
        return Err("cancelled".into());
    }
    let found = search(&endpoint, query, max as usize);
    let (decision, count) = match &found {
        Ok((_, count)) => ("done", *count),
        Err(_) => ("failed", 0),
    };
    policy.record("web", &format!("{logged}, {count} results"), decision, "web_search")?;
    found.map(|(text, _)| text)
}

/// The text for the model and how many results it was made from. Errors are fixed text: a transport error
/// would repeat the address with the query, and a redirect or error page could repeat the key.
// shortcut: Esc does not close a request in progress; it ends within TIMEOUT.
fn search(endpoint: &Endpoint, query: &str, max: usize) -> Result<(String, usize), String> {
    let key = match &endpoint.key_env {
        // The name is not echoed: someone may have pasted the key itself there.
        Some(name) => Some(bribey_providers::keys::lookup_secret(name).ok_or(
            "the search key named by key_env is not available: set that variable or run `bribey key set` for it",
        )?),
        None => None,
    };
    let mut url = endpoint.url.clone();
    url.query_pairs_mut().append_pair("q", query).append_pair("count", &max.to_string());
    let agent = ureq::AgentBuilder::new().redirects(0).timeout(TIMEOUT).build();
    let mut request = agent.get(url.as_str()).set("Accept", "application/json");
    if let Some(key) = &key {
        request = request.set("Authorization", &format!("Bearer {}", key.expose()));
    }
    let response = request.call().map_err(|e| match e {
        ureq::Error::Status(code, _) => format!("the search endpoint answered HTTP {code}"),
        ureq::Error::Transport(t) => format!("the search request failed: {}", t.kind()),
    })?;
    if !(200..300).contains(&response.status()) {
        return Err(format!("the search endpoint answered HTTP {}; redirects are not followed", response.status()));
    }
    let mut body = Vec::new();
    response.into_reader().take(MAX_RESPONSE_BYTES + 1).read_to_end(&mut body).map_err(|_| "reading the search response failed")?;
    if body.len() as u64 > MAX_RESPONSE_BYTES {
        return Err("the search response is over 512 KB; refused".into());
    }
    format_results(&body, max, key.as_ref().map(|k| k.expose()))
}

fn format_results(body: &[u8], max: usize, key: Option<&str>) -> Result<(String, usize), String> {
    let parsed: Value = serde_json::from_slice(body).map_err(|_| "the search response is not JSON")?;
    let results = parsed.get("results").and_then(Value::as_array).ok_or("the search response has no results array")?;
    let mut out = String::new();
    let mut count = 0;
    let mut seen = std::collections::HashSet::new();
    for result in results {
        if count >= max { break; }
        if let Some(mut url) = result["url"].as_str().and_then(|u| url::Url::parse(u).ok()) {
            url.set_fragment(None);
            if !seen.insert(url) { continue; }
        }
        let field = |names: &[&str]| {
            let text = names.iter().find_map(|n| result.get(*n).and_then(Value::as_str)).unwrap_or("");
            // One line each, so one result cannot pose as another.
            let text: String = text.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
            match key {
                Some(key) => text.replace(key, "[key]"),
                None => text,
            }
        };
        count += 1;
        let (title, link, snippet) = (field(&["title"]), field(&["url"]), field(&["snippet", "content", "description"]));
        out.push_str(&format!("{count}. {title}\n   {link}\n   {snippet}\n"));
    }
    if count == 0 {
        out.push_str("no results");
    }
    if out.len() > MAX_OUTPUT_BYTES {
        let mut end = MAX_OUTPUT_BYTES - CUT.len();
        while !out.is_char_boundary(end) {
            end -= 1;
        }
        out.truncate(end);
        out.push_str(CUT);
    }
    Ok((out, count))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::permission::{Mode, Rules};
    use std::io::Write;
    use std::net::TcpListener;
    use std::path::PathBuf;
    use std::sync::mpsc::{channel, Receiver};
    use std::time::Instant;

    const KEY_ENV: &str = "BRIBEY_TEST_ONLY_SEARCH_KEY";
    const KEY: &str = "sk-search-SECRET";

    /// Answers every connection with `reply`; each request head arrives on the channel.
    fn server(reply: String) -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/search", listener.local_addr().unwrap());
        let (send, seen) = channel();
        std::thread::spawn(move || {
            for mut stream in listener.incoming().flatten() {
                let mut head = Vec::new();
                let mut byte = [0];
                while !head.ends_with(b"\r\n\r\n") && stream.read(&mut byte).unwrap_or(0) == 1 {
                    head.push(byte[0]);
                }
                let _ = send.send(String::from_utf8_lossy(&head).into_owned());
                let _ = stream.write_all(reply.as_bytes());
            }
        });
        (base, seen)
    }

    fn ok(body: &str) -> String {
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
    }

    struct Fixture {
        dir: PathBuf,
        policy: Policy,
        config: PathBuf,
    }

    fn fixture(name: &str, url: &str, mode: Mode) -> Fixture {
        std::env::set_var(KEY_ENV, KEY);
        let dir = std::env::temp_dir().join(format!("bribey-search-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let config = dir.join("providers.toml");
        std::fs::write(&config, format!("[search]\nurl = \"{url}\"\nkey_env = \"{KEY_ENV}\"\n")).unwrap();
        let policy = Policy { mode, rules: Rules::default(), log: Some(dir.join("audit.log")) };
        Fixture { dir, policy, config }
    }

    impl Fixture {
        fn call(&self, args: Value, answer: bool) -> (Result<String, String>, Vec<String>) {
            let mut asked = Vec::new();
            let mut approve = |q: &str| {
                asked.push(q.to_string());
                answer
            };
            let out = run_at(Some(&self.config), &self.policy, &args, &mut approve, &AtomicBool::new(false));
            (out, asked)
        }

        fn log(&self) -> String {
            std::fs::read_to_string(self.dir.join("audit.log")).unwrap()
        }

        /// Neither the key nor the query may be in the log, and the key in no output.
        fn assert_clean(&self, out: &Result<String, String>) {
            let (log, out) = (self.log(), format!("{out:?}"));
            assert!(!log.contains(KEY) && !log.contains("zebra") && !out.contains(KEY), "{log}\n{out}");
        }
    }

    #[test]
    fn duplicate_fragments_do_not_consume_search_slots() {
        let body = json!({"results":[{"url":"https://example.org/a","title":KEY},
            {"url":"https://example.org/a#part","title":"duplicate"},{"url":"https://example.org/b"}]});
        let (text, count) = format_results(body.to_string().as_bytes(), 2, Some(KEY)).unwrap();
        assert_eq!(count, 2);
        assert!(text.contains("example.org/b") && !text.contains("duplicate") && !text.contains(KEY));
    }

    #[test]
    fn results_are_parsed_counted_and_the_key_stays_out() {
        let results: Vec<Value> = (1..=12)
            .map(|i| json!({"title": format!("T{i}"), "url": format!("https://x.example/{i}"), "content": format!("line\nkey {KEY}")}))
            .collect();
        let (url, seen) = server(ok(&json!({"results": results}).to_string()));
        let f = fixture("parse", &format!("{url}?format=json"), Mode::Ask);
        let started = Instant::now();
        let (out, asked) = f.call(json!({"query": "zebra facts"}), true);
        println!("fake round trip: {:?}", started.elapsed());
        f.assert_clean(&out);
        let out = out.unwrap();
        assert!(out.starts_with("1. T1\n   https://x.example/1\n   line key [key]\n2. T2\n"), "{out}");
        assert!(out.contains("5. T5") && !out.contains("6. T6"));
        assert!(asked.len() == 1 && asked[0].contains("zebra facts"));
        let head = seen.try_recv().unwrap();
        assert!(head.starts_with("GET /search?format=json&q=zebra+facts&count=5 "), "{head}");
        assert!(head.contains(&format!("Authorization: Bearer {KEY}\r\n")));
        assert!(f.log().contains("query 11 chars, 5 results"), "{}", f.log());
        let out = f.call(json!({"query": "zebra", "max_results": 99}), true).0.unwrap();
        assert!(out.contains("10. T10") && !out.contains("11. T11"));
    }

    #[test]
    fn long_multibyte_results_are_cut_to_the_cap() {
        let results = vec![json!({"title": "é".repeat(3000), "url": "u", "snippet": "€".repeat(3000)}); 3];
        let (url, _seen) = server(ok(&json!({"results": results}).to_string()));
        let out = fixture("cap", &url, Mode::Ask).call(json!({"query": "zebra"}), true).0.unwrap();
        assert!(out.len() <= MAX_OUTPUT_BYTES && out.len() > MAX_OUTPUT_BYTES - 8 && out.ends_with(CUT), "{}", out.len());
    }

    #[test]
    fn no_endpoint_and_denied_calls_open_no_connection() {
        let (url, seen) = server(ok(r#"{"results":[]}"#));
        for (mode, answer) in [(Mode::Ask, false), (Mode::Plan, true)] {
            let f = fixture("denied", &url, mode);
            let (out, _) = f.call(json!({"query": "zebra"}), answer);
            f.assert_clean(&out);
            assert!(out.is_err(), "{out:?}");
        }
        let f = fixture("unset", &url, Mode::Ask);
        std::fs::write(&f.config, "[[provider]]\nname = \"x\"\n").unwrap();
        let (out, asked) = f.call(json!({"query": "zebra"}), true);
        f.assert_clean(&out);
        assert_eq!(out.unwrap_err(), NOT_SET);
        assert!(asked.is_empty() && load(Some(&f.dir.join("none.toml"))).unwrap().is_none() && load(None).unwrap().is_none());
        // A configured key that is missing: nothing is sent, and the name is not echoed.
        std::fs::write(&f.config, format!("[search]\nurl = \"{url}\"\nkey_env = \"sk-pasted-here\"\n")).unwrap();
        let err = f.call(json!({"query": "zebra"}), true).0.unwrap_err();
        assert!(err.contains("not available") && !err.contains("sk-pasted"), "{err}");
        assert!(seen.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn redirect_oversize_and_failures_are_refused_without_leaks() {
        let (other, seen_other) = server(ok(r#"{"results":[]}"#));
        let redirect = format!("HTTP/1.1 302 Found\r\nLocation: {other}?k={KEY}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
        let big = ok(&format!("{{\"results\":[],\"x\":\"{}\"}}", "a".repeat(MAX_RESPONSE_BYTES as usize)));
        let replies = [
            (redirect, "redirects are not followed"),
            (big, "over 512 KB"),
            ("HTTP/1.1 500 No\r\nContent-Length: 0\r\nConnection: close\r\n\r\n".into(), "HTTP 500"),
            (String::new(), "request failed"),
            (ok("<html>"), "not JSON"),
        ];
        for (i, (reply, want)) in replies.into_iter().enumerate() {
            let (url, _seen) = server(reply);
            let f = fixture(&format!("bad{i}"), &url, Mode::Ask);
            let (out, _) = f.call(json!({"query": "zebra"}), true);
            f.assert_clean(&out);
            let err = out.unwrap_err();
            assert!(err.contains(want) && !err.contains("zebra"), "{err}");
            assert!(f.log().contains("query 5 chars, 0 results") && f.log().contains("failed"));
        }
        assert!(seen_other.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn only_https_urls_without_credentials_are_accepted() {
        for url in ["http://search.example/s", "ftp://127.0.0.1/", "https://u:p@search.example/", "nonsense"] {
            let f = fixture("urls", url, Mode::Ask);
            let err = load(Some(&f.config)).unwrap_err();
            assert!(!err.contains(url), "{err}");
        }
        let f = fixture("urls-ok", "https://search.example/s", Mode::Ask);
        assert!(load(Some(&f.config)).unwrap().is_some());
        std::fs::write(&f.config, "[search]\nurl = \"https://a.example/\"\nkey = \"sk-oops\"\n").unwrap();
        assert!(!load(Some(&f.config)).unwrap_err().contains("sk-oops"));
    }
}
