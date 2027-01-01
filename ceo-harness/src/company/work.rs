//! Work items and their states, kept as an append-only event log in `work.jsonl`.
//!
//! Done means the specialist's declared acceptance checks passed on a fresh copy. The caller passes that result in
//! from the harness's own check run; a model saying it is done is not done.

use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use super::{no_secrets, valid_name};

pub const MAX_REQUEST_BYTES: usize = 8000;
pub const MAX_RETRIES: u32 = 3;
const MAX_NOTE_BYTES: usize = 500;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Local,
    Standard,
    High,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum State {
    Queued,
    Running,
    Verifying,
    Done,
    Failed,
    NeedsHuman,
}

/// One state change, as logged.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Event {
    pub to: State,
    pub at: u64,
    #[serde(default)]
    pub note: String,
    /// The fresh-copy check result. Only Verifying to Done needs it.
    #[serde(default)]
    pub checks_passed: Option<bool>,
    #[serde(default)]
    pub cost_actual_usd: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkItem {
    pub id: String,
    pub request: String,
    pub specialist: String,
    pub tier: Tier,
    pub state: State,
    pub created_at: u64,
    pub updated_at: u64,
    pub cost_estimate_usd: f64,
    pub cost_actual_usd: Option<f64>,
    pub retries: u32,
    pub events: Vec<Event>,
}

impl WorkItem {
    fn new(id: String, request: &str, specialist: &str, tier: Tier, estimate: f64, at: u64) -> Result<Self, String> {
        check_request(request)?;
        if !valid_name(specialist) {
            return Err("specialist names use a-z, 0-9 and _".into());
        }
        check_usd(estimate)?;
        Ok(Self {
            id,
            request: request.into(),
            specialist: specialist.into(),
            tier,
            state: State::Queued,
            created_at: at,
            updated_at: at,
            cost_estimate_usd: estimate,
            cost_actual_usd: None,
            retries: 0,
            events: Vec::new(),
        })
    }

    /// The only place a state changes, for live calls and for replay. A refused event changes nothing.
    fn apply(&mut self, event: Event) -> Result<(), String> {
        use State::*;
        let (from, to) = (self.state, event.to);
        let legal = match (from, to) {
            (Queued, Running) | (Running, Verifying) | (Verifying, Failed) => true,
            (Verifying, Done) => event.checks_passed == Some(true),
            (Failed, Queued) => self.retries < MAX_RETRIES,
            (Done | NeedsHuman, NeedsHuman) => false,
            (_, NeedsHuman) => true,
            _ => false,
        };
        if !legal {
            return Err(match (from, to) {
                (Verifying, Done) => "not done: the acceptance checks did not pass on a fresh copy".into(),
                (Failed, Queued) => format!("retry limit of {MAX_RETRIES} reached"),
                _ => format!("cannot move from {from:?} to {to:?}"),
            });
        }
        if event.note.len() > MAX_NOTE_BYTES {
            return Err(format!("note is over {MAX_NOTE_BYTES} bytes"));
        }
        no_secrets("note", &event.note)?;
        if let Some(usd) = event.cost_actual_usd {
            check_usd(usd)?;
            // Each attempt reports its own cost.
            self.cost_actual_usd = Some(self.cost_actual_usd.unwrap_or(0.0) + usd);
        }
        if (from, to) == (Failed, Queued) {
            self.retries += 1;
        }
        self.state = to;
        self.updated_at = event.at;
        self.events.push(event);
        Ok(())
    }
}

pub fn check_request(request: &str) -> Result<(), String> {
    if request.trim().is_empty() {
        return Err("the request is empty".into());
    }
    if request.len() > MAX_REQUEST_BYTES {
        return Err(format!("the request is over {MAX_REQUEST_BYTES} bytes"));
    }
    no_secrets("request", request)
}

fn check_usd(usd: f64) -> Result<(), String> {
    (usd.is_finite() && usd >= 0.0).then_some(()).ok_or_else(|| "a cost must be zero or more".into())
}

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Line {
    Create { item: WorkItem },
    Move { id: String, event: Event },
}

// shortcut: one writer at a time and the whole log is read on open; add a file lock and snapshots when a daemon exists.
pub struct Store {
    path: PathBuf,
    /// In creation order.
    pub items: Vec<WorkItem>,
    /// Lines the replay could not use: unreadable, unknown id, duplicate create or illegal move.
    pub corrupt: usize,
}

impl Store {
    pub fn open(company: &Path) -> Result<Self, String> {
        let path = company.join("work.jsonl");
        let bytes = match fs::read(&path) {
            Ok(b) => b,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Vec::new(),
            Err(e) => return Err(format!("{}: {e}", path.display())),
        };
        let mut store = Self { path, items: Vec::new(), corrupt: 0 };
        for line in bytes.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            if serde_json::from_slice(line).ok().and_then(|l| store.replay(l)).is_none() {
                store.corrupt += 1;
            }
        }
        Ok(store)
    }

    fn replay(&mut self, line: Line) -> Option<()> {
        match line {
            Line::Create { item } => {
                // A create line is always a fresh Queued item; anything else was edited.
                let fresh = WorkItem::new(item.id.clone(), &item.request, &item.specialist, item.tier, item.cost_estimate_usd, item.created_at).ok()?;
                (item == fresh && self.get(&item.id).is_none()).then(|| self.items.push(item))
            }
            Line::Move { id, event } => self.items.iter_mut().find(|i| i.id == id)?.apply(event).ok(),
        }
    }

    pub fn get(&self, id: &str) -> Option<&WorkItem> {
        self.items.iter().find(|i| i.id == id)
    }

    /// A new Queued item; returns its id.
    pub fn create(&mut self, request: &str, specialist: &str, tier: Tier, cost_estimate_usd: f64) -> Result<String, String> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        let id = format!("w{}-{}-{}", now.as_nanos(), std::process::id(), self.items.len());
        let item = WorkItem::new(id.clone(), request, specialist, tier, cost_estimate_usd, now.as_secs())?;
        self.append(&Line::Create { item: item.clone() })?;
        self.items.push(item);
        Ok(id)
    }

    /// `checks_passed` is the fresh-copy check result; this module runs nothing.
    pub fn move_to(&mut self, id: &str, to: State, note: &str, checks_passed: Option<bool>, cost_actual_usd: Option<f64>) -> Result<(), String> {
        let index = self.items.iter().position(|i| i.id == id).ok_or_else(|| format!("no work item {id}"))?;
        let at = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default().as_secs();
        let event = Event { to, at, note: note.into(), checks_passed, cost_actual_usd };
        let mut next = self.items[index].clone();
        next.apply(event.clone())?;
        self.append(&Line::Move { id: id.into(), event })?;
        self.items[index] = next;
        Ok(())
    }

    fn append(&self, line: &Line) -> Result<(), String> {
        let write = || -> io::Result<()> {
            if let Some(dir) = self.path.parent() {
                fs::create_dir_all(dir)?;
            }
            let mut file = super::private().append(true).create(true).open(&self.path)?;
            let mut out = Vec::new();
            // A torn last line must not swallow this one.
            if file.seek(SeekFrom::End(0))? > 0 {
                let mut last = [0u8];
                file.seek(SeekFrom::End(-1))?;
                file.read_exact(&mut last)?;
                if last != *b"\n" {
                    out.push(b'\n');
                }
            }
            serde_json::to_writer(&mut out, line)?;
            out.push(b'\n');
            file.write_all(&out)?;
            file.sync_data()
        };
        write().map_err(|e| format!("{}: {e}", self.path.display()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use State::*;

    fn store(name: &str) -> (PathBuf, Store, String) {
        let dir = super::super::scratch(name);
        let mut s = Store::open(&dir).unwrap();
        let id = s.create("add a login page", "frontend", Tier::Local, 0.0).unwrap();
        (dir, s, id)
    }

    fn go(s: &mut Store, id: &str, to: State) -> Result<(), String> {
        s.move_to(id, to, "", (to == Done).then_some(true), None)
    }

    #[test]
    fn only_the_listed_moves_are_legal() {
        let all = [Queued, Running, Verifying, Done, Failed, NeedsHuman];
        let legal = [
            (Queued, Running), (Running, Verifying), (Verifying, Done), (Verifying, Failed), (Failed, Queued),
            (Queued, NeedsHuman), (Running, NeedsHuman), (Verifying, NeedsHuman), (Failed, NeedsHuman),
        ];
        for from in all {
            for to in all {
                let mut item = WorkItem::new("a".into(), "x", "backend", Tier::Local, 0.0, 1).unwrap();
                item.state = from;
                let event = Event { to, at: 2, note: String::new(), checks_passed: Some(true), cost_actual_usd: None };
                assert_eq!(item.apply(event).is_ok(), legal.contains(&(from, to)), "{from:?} -> {to:?}");
                assert_eq!(item.state, if legal.contains(&(from, to)) { to } else { from });
            }
        }
    }

    #[test]
    fn done_needs_a_passing_check_result() {
        let (dir, mut s, id) = store("done");
        go(&mut s, &id, Running).unwrap();
        go(&mut s, &id, Verifying).unwrap();
        for passed in [None, Some(false)] {
            assert!(s.move_to(&id, Done, "the model says it is done", passed, None).is_err());
        }
        assert_eq!(Store::open(&dir).unwrap().get(&id).unwrap().state, Verifying);
        s.move_to(&id, Done, "", Some(true), None).unwrap();
        assert_eq!(Store::open(&dir).unwrap().get(&id).unwrap().state, Done);
    }

    #[test]
    fn three_retries_then_no_more_and_replay_rebuilds_everything() {
        let (dir, mut s, id) = store("retry");
        for attempt in 0..=MAX_RETRIES {
            go(&mut s, &id, Running).unwrap();
            go(&mut s, &id, Verifying).unwrap();
            s.move_to(&id, Failed, "check failed", Some(false), Some(0.25)).unwrap();
            assert_eq!(go(&mut s, &id, Queued).is_ok(), attempt < 3, "attempt {attempt}");
        }
        go(&mut s, &id, NeedsHuman).unwrap();
        let again = Store::open(&dir).unwrap();
        assert_eq!((&again.items, again.corrupt), (&s.items, 0));
        let item = again.get(&id).unwrap();
        assert_eq!((item.retries, item.cost_actual_usd, item.state), (3, Some(1.0), NeedsHuman));
    }

    #[test]
    fn bad_lines_are_counted_and_a_torn_tail_does_not_eat_the_next_record() {
        let (dir, s, id) = store("corrupt");
        let path = dir.join("work.jsonl");
        let mut log = fs::read(&path).unwrap();
        let create = log.clone();
        log.extend(b"not json\n\xff\xfe\n");
        log.extend(&create); // duplicate create
        // Forged: Queued straight to Done, and a move for an id that does not exist.
        log.extend(format!("{{\"move\":{{\"id\":\"{id}\",\"event\":{{\"to\":\"Done\",\"at\":1,\"checks_passed\":true}}}}}}\n").bytes());
        log.extend(b"{\"move\":{\"id\":\"nope\",\"event\":{\"to\":\"Running\",\"at\":1}}}\n");
        log.extend(b"{\"move\":{\"id\":"); // torn
        fs::write(&path, log).unwrap();
        let mut again = Store::open(&dir).unwrap();
        assert_eq!((&again.items, again.corrupt), (&s.items, 6));
        go(&mut again, &id, Running).unwrap();
        let third = Store::open(&dir).unwrap();
        assert_eq!((third.get(&id).unwrap().state, third.corrupt), (Running, 6));
    }

    #[test]
    fn oversize_and_secret_text_is_never_written() {
        let dir = super::super::scratch("limits");
        let mut s = Store::open(&dir).unwrap();
        assert!(s.create(&"a".repeat(8001), "backend", Tier::Local, 0.0).is_err());
        assert!(s.create(&format!("key sk-{}", "x".repeat(30)), "backend", Tier::Local, 0.0).is_err());
        assert!(s.create("x", "backend", Tier::Local, f64::NAN).is_err());
        assert!(!dir.join("work.jsonl").exists());
        s.create(&"a".repeat(8000), "backend", Tier::Local, 0.0).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(dir.join("work.jsonl")).unwrap().permissions().mode() & 0o777, 0o600);
        }
    }
}
