//! Learn from verification events only. Never copy requests, tool output or model text into guidance.
use super::{
    library,
    specialists::Specialist,
    work::{State, Store},
};
use std::{
    fs::File,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

pub(super) struct Guard(File);
impl Drop for Guard {
    fn drop(&mut self) {
        let _ = self.0.unlock();
    }
}
pub(super) fn exclusive(dir: &Path) -> Result<Guard, String> {
    std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
    let f = super::private()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("ceo.lock"))
        .map_err(|e| e.to_string())?;
    f.try_lock()
        .map_err(|e| format!("CEO workspace busy or unavailable: {e}"))?;
    Ok(Guard(f))
}

#[derive(Default, Debug, PartialEq)]
struct Score {
    streak: usize,
    done: usize,
    failed: usize,
    retries: usize,
    // First-pass wins earn two points. A recovery earns one, a failure costs two.
    points: [i32; 3],
}
const METHODS: [(&str,&str);3] = [
    ("minimal","Follow existing project patterns and verify the smallest complete change."),
    ("focused","Run a focused check early. Inspect the first failing assertion before changing the implementation."),
    ("rebuild","Trace the relevant caller and reproduce the failure before editing. Preserve the original checks and approved skills."),
];

impl Score {
    fn method(&self) -> usize {
        let preferred = if self.failed >= 3 && self.failed > self.done {
            2
        } else if self.retries > 0 || self.failed > 0 {
            1
        } else {
            0
        };
        (0..METHODS.len())
            .max_by_key(|&i| (self.points[i], i == preferred, std::cmp::Reverse(i)))
            .unwrap()
    }
    fn coach(&self) -> &'static str {
        METHODS[self.method()].1
    }
}
pub(super) fn task_key(project: &Path, request: &str) -> String {
    use sha2::{Digest, Sha256};
    let path = project
        .canonicalize()
        .unwrap_or_else(|_| project.to_owned());
    let mut hash = Sha256::new();
    hash.update(path.as_os_str().as_encoded_bytes());
    hash.update([0]);
    hash.update(
        request
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase(),
    );
    format!("task_{:x}", hash.finalize())
}

// A task-specific failure can override even the best global tactic.
pub(super) fn select(store: &Store, name: &str, key: &str) -> &'static str {
    let mut stats = score(store, name);
    for item in store
        .items
        .iter()
        .rev()
        .filter(|i| i.specialist == name && i.request == key)
    {
        if item.state == State::Done {
            break;
        }
        if item.state == State::NeedsHuman && item.events.iter().any(|e| e.to == State::Failed) {
            if let Some(event) = item.events.iter().find(|e| e.to == State::Running) {
                if let Some(index) = METHODS.iter().position(|(id, _)| *id == event.note) {
                    stats.points[index] = i32::MIN;
                }
            }
        }
    }
    METHODS[stats.method()].0
}

fn score(store: &Store, name: &str) -> Score {
    let mut result = Score::default();
    let mut seen = std::collections::HashSet::new();
    for item in store.items.iter().filter(|i| i.specialist == name) {
        let method = item
            .events
            .iter()
            .find(|e| e.to == State::Running)
            .map(|e| e.note.as_str())
            .unwrap_or("");
        if method == "answer" {
            continue;
        }
        if !matches!(item.state, State::Done | State::NeedsHuman) {
            continue;
        }
        let mistake = item.events.iter().rev().find(|e| {
            e.to == State::Failed
                && matches!(
                    e.note.as_str(),
                    "checks_failed" | "review_said_revert" | "would_delete"
                )
        });
        if item.state == State::NeedsHuman && mistake.is_none() {
            continue;
        }
        let normalized = item
            .request
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        if !seen.insert((
            normalized,
            item.state == State::Done,
            mistake.map(|e| e.note.as_str()),
        )) {
            continue;
        }
        if item.state == State::Done {
            result.done += 1;
            result.streak = 0;
        } else {
            result.failed += 1;
            result.streak += 1;
        }
        if let Some(index) = METHODS.iter().position(|(id, _)| *id == method) {
            result.points[index] += if item.state != State::Done {
                -2
            } else if item.retries == 0 {
                2
            } else {
                1
            };
        }
        result.retries += item.retries as usize;
    }
    result
}

// Replay produces the same active lineage after restart. No file removal or
// new permissions. Existing user profiles always reserve their own names.
pub(super) fn active(store: &Store, base: &Specialist, team: &[Specialist]) -> Specialist {
    use sha2::{Digest, Sha256};
    let mut current = base.clone();
    for generation in 2..=store.items.len() + 1 {
        let stats = score(store, &current.name);
        if stats.streak < 3 {
            break;
        }
        let hash = format!("{:x}", Sha256::digest(base.name.as_bytes()));
        let name = format!("{:.22}_v{}_{:.12}", base.name, generation, hash);
        if team.iter().any(|s| s.name == name) {
            break;
        }
        let mut next = base.clone();
        next.name = name;
        next.role=format!("{} Replacement generation {generation}. Validate assumptions against a failing example before editing. {}",base.role,stats.coach());
        current = next;
    }
    current
}

pub(super) fn guidance(store: &Store, s: &Specialist) -> String {
    let v = score(store, &s.name);
    format!(
        "{} recent verified completions, {} unresolved check failures, {} retries. {}",
        v.done,
        v.failed,
        v.retries,
        v.coach()
    )
}

pub fn brief(project: &Path, request: &str) -> String {
    let mut out=format!("Objective: {request}\nTrace the affected entry point and dependencies. Compare viable approaches by correctness, risk and effort. Choose the simplest one meeting the request. Preserve public contracts and unrelated work. Verify acceptance criteria and an edge case. Report evidence and remaining uncertainty.");
    for (file,tip) in [
        ("Cargo.toml","Rust: check workspace boundaries, error propagation and ownership. Run focused crate checks before the workspace suite."),
        ("package.json","JavaScript/TypeScript: inspect package scripts and lockfile. Check types, async failure paths and UI accessibility where applicable."),
        ("pyproject.toml","Python: use the declared environment and test configuration. Check input validation and exception paths."),
        ("go.mod","Go: respect module boundaries, check errors and cancellation, and test affected packages."),
        ("pom.xml","Java: check module dependencies, API compatibility and focused Maven tests."),
        ("Dockerfile","Containers: check build context, runtime permissions and reproducibility.")
    ]{
        if project.join(file).is_file(){out.push('\n');out.push_str(tip);}
    }
    out
}

// A worker lives only for its task. Its parent contract cannot be widened by the planner.
pub(super) fn freelancer(parent: &Specialist, method: &str, goal: &str) -> Specialist {
    let mut child = parent.clone();
    child.role = format!(
        "{}\nAssignment: {}\n{}",
        parent.role,
        goal,
        METHODS
            .iter()
            .find(|(id, _)| *id == method)
            .unwrap_or(&METHODS[0])
            .1
    );
    child
}

pub fn review(dir: &Path, draft: bool) -> Result<Vec<String>, String> {
    let _guard = exclusive(dir)?;
    let store = Store::open(dir)?;
    if store.corrupt != 0 {
        return Err("work log contains invalid events; refusing to learn".into());
    }
    let approved = library::approved(dir)?
        .0
        .into_iter()
        .map(|s| s.meta.name)
        .collect::<Vec<_>>();
    let (team, mut lines) = super::specialists::load(dir, &approved)?;
    for base in &team {
        let s = active(&store, base, &team);
        if base.name != s.name {
            lines.push(format!(
                "{} retired. Active successor is {}",
                base.name, s.name
            ));
        }
        lines.extend(summarize(dir, &store, &s, draft)?);
    }
    Ok(lines)
}

pub(super) fn summarize(
    dir: &Path,
    store: &Store,
    s: &Specialist,
    draft: bool,
) -> Result<Vec<String>, String> {
    let mut lines = vec![];
    let v = score(store, &s.name);
    lines.push(format!("{}: {}", s.name, guidance(store, s)));
    if draft && (v.failed + v.retries + v.done > 0) {
        use sha2::{Digest, Sha256};
        let label = if s.name.len() > 45 {
            format!(
                "{:.28}_{:.16}",
                s.name,
                format!("{:x}", Sha256::digest(s.name.as_bytes()))
            )
        } else {
            s.name.clone()
        };
        let key = format!("coach_{}_{}", label, METHODS[v.method()].0);
        let path = dir.join("library").join(format!("{key}.md"));
        if !path.try_exists().map_err(|e| e.to_string())? {
            let at = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs();
            library::write_draft(
                dir,
                &key,
                "",
                &format!("Verification history for {}", s.name),
                &at.to_string(),
                v.coach(),
            )?;
            lines.push(format!("Draft for review: {}", path.display()));
        }
    }
    Ok(lines)
}

pub(super) fn rank(store: &Store, request: &str, s: &Specialist) -> (usize, i32) {
    let v = score(store, &s.name);
    let matches = s
        .keywords
        .iter()
        .filter(|k| {
            request
                .split(|c: char| !c.is_alphanumeric())
                .any(|w| w.eq_ignore_ascii_case(k))
        })
        .count();
    (matches, v.done as i32 - 2 * v.failed as i32)
}

pub fn create(dir: &Path, template: &str, name: &str) -> Result<(), String> {
    if !super::valid_name(name) {
        return Err("use a-z, digits and underscores for the specialist name".into());
    }
    let base = match template {
        "rust" => include_str!("../../../docs/company-examples/backend.toml"),
        "web" => include_str!("../../../docs/company-examples/frontend.toml"),
        "review" => include_str!("../../../docs/company-examples/generic_reviewer.toml"),
        _ => return Err("choose rust, web or review".into()),
    };
    let mut profile: toml::Table = toml::from_str(base).map_err(|e| e.to_string())?;
    profile.insert("name".into(), toml::Value::String(name.into()));
    let text = toml::to_string(&profile).map_err(|e| e.to_string())?;
    super::specialists::parse(&text, &[])?;
    let _lock = exclusive(dir)?;
    super::create_new(&dir.join("specialists").join(format!("{name}.toml")), &text)
        .map_err(|e| e.to_string())
}

// Only fixed categories reach future prompts. Check output and repository contents
// are untrusted and never become instructions.
const LESSONS: &[(&str,&str)] = &[
 ("timeout","A check timed out. Reproduce on the smallest input and inspect blocking calls before retrying."),
 ("empty","A runner found zero tests. Confirm test discovery and filters before trusting a green exit."),
 ("test_edit","A change depended on modifying tests. Reproduce against the original assertions and fix the implementation."),
 ("scope","A reviewer rejected excess scope. Compare each changed file with the request before finishing."),
 ("check","A verification check failed. Isolate the first failing assertion and confirm the fix on a fresh copy."),
 ("ownership","A Rust ownership error occurred. Trace lifetimes and moves before adding clones."),
 ("imports","Module resolution failed. Check declared dependencies and the active environment before adding packages."),
 ("types","A type mismatch occurred. Verify the caller and return contract before changing conversions."),
 ("delete","A proposed change removed files. Keep the original files and seek explicit approval if removal is essential."),
 ("rust","This project has verified Rust edits. Inspect crate boundaries and run focused tests before workspace checks."),
 ("python","This project has verified Python edits. Check interpreter and fixture configuration before testing."),
 ("web","This project has verified JS or TS edits. Check package scripts and affected consumers."),
 ("go","This project has verified Go edits. Check package dependencies and error paths."),
];
fn memory(dir: &Path, project: &Path) -> std::path::PathBuf {
    use sha2::{Digest, Sha256};
    let path = project
        .canonicalize()
        .unwrap_or_else(|_| project.to_owned());
    dir.join("observations").join(format!(
        "{:x}",
        Sha256::digest(path.as_os_str().as_encoded_bytes())
    ))
}
fn remember(dir: &Path, project: &Path, key: &str) -> Result<bool, String> {
    if !LESSONS.iter().any(|(k, _)| *k == key) {
        return Err("unknown observation".into());
    }
    let path = memory(dir, project).join(key);
    match super::create_new(&path, "1\n") {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(format!("cannot record lesson: {e}")),
    }
}
pub fn recall(dir: &Path, project: &Path) -> String {
    let base = memory(dir, project);
    let mut result = String::new();
    for (key, hint) in LESSONS {
        if base.join(key).is_file() {
            result.push_str("\nProject history: ");
            result.push_str(hint);
        }
    }
    result
}
pub fn observe(
    dir: &Path,
    project: &Path,
    r: &crate::run::TaskReport,
    reviewed: bool,
) -> Result<(), String> {
    if r.tests_required {
        remember(dir, project, "test_edit")?;
    }
    for check in &r.checks {
        let key = if check.timed_out {
            "timeout"
        } else if check.zero_tests {
            "empty"
        } else if check.code == Some(0) {
            continue;
        } else if ["E0382", "E0502", "E0499"]
            .iter()
            .any(|s| check.output.contains(s))
        {
            "ownership"
        } else if [
            "ModuleNotFoundError",
            "Cannot find module",
            "unresolved import",
        ]
        .iter()
        .any(|s| check.output.contains(s))
        {
            "imports"
        } else if ["E0308", "TS2322", "incompatible types"]
            .iter()
            .any(|s| check.output.contains(s))
        {
            "types"
        } else {
            "check"
        };
        remember(dir, project, key)?;
    }
    if reviewed && r.outcome.is_success() && r.fresh_pass == Some(true) {
        let mut seen = std::collections::BTreeSet::new();
        for file in r.manifest.keys() {
            let key = match file.rsplit_once('.').map(|(_, ext)| ext) {
                Some("rs") => "rust",
                Some("py") => "python",
                Some("ts" | "tsx" | "js" | "jsx") => "web",
                Some("go") => "go",
                _ => continue,
            };
            if seen.insert(key) {
                remember(dir, project, key)?;
            }
        }
    }
    Ok(())
}
pub(super) fn mistake(dir: &Path, project: &Path, reason: &str) -> Result<(), String> {
    match reason {
        "review_said_revert" => remember(dir, project, "scope")?,
        "would_delete" => remember(dir, project, "delete")?,
        _ => false,
    };
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::company::{scratch, work::Tier};
    #[test]
    fn keep_a_successful_strategy_and_rotate_a_losing_one() {
        let mut score = Score {
            points: [-4, 4, 0],
            failed: 3,
            ..Score::default()
        };
        assert_eq!(score.method(), 1);
        score.points[1] = -2;
        assert_eq!(score.method(), 2);
    }

    #[test]
    fn only_new_project_evidence_is_saved() {
        let dir = scratch("observations");
        assert!(remember(&dir, &dir, "types").unwrap());
        assert!(!remember(&dir, &dir, "types").unwrap());
        assert!(recall(&dir, &dir).contains("type mismatch"));
        assert!(recall(&dir, &dir.join("other")).is_empty());
        assert!(remember(&dir, &dir, "untrusted output").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn lock_serializes_paid_runs_and_creation_never_overwrites() {
        let dir = scratch("learning-lock");
        let guard = exclusive(&dir).unwrap();
        assert!(exclusive(&dir).is_err());
        drop(guard);
        create(&dir, "rust", "backend").unwrap();
        assert!(create(&dir, "review", "backend").is_err());
        assert!(create(&dir, "rust", "../escape").is_err());
        std::fs::remove_dir_all(dir).unwrap();
    }
    #[test]
    fn failed_checks_change_guidance_without_expanding_access_or_sharing_requests() {
        let dir = scratch("learning-failures");
        create(&dir, "rust", "backend").unwrap();
        let mut store = Store::open(&dir).unwrap();
        let parent = super::super::specialists::load(&dir, &[])
            .unwrap()
            .0
            .remove(0);
        let before = rank(&store, "fix API", &parent);
        for n in [0, 0, 1, 2] {
            let id = store
                .create(
                    &format!("private_user_text {n}"),
                    "backend",
                    Tier::Local,
                    0.0,
                )
                .unwrap();
            for state in [
                State::Running,
                State::Verifying,
                State::Failed,
                State::NeedsHuman,
            ] {
                store
                    .move_to(&id, state, "checks_failed", None, None)
                    .unwrap();
            }
        }
        assert_eq!(score(&store, &parent.name).failed, 3);
        assert!(rank(&store, "fix API", &parent) < before);
        let successor = active(&store, &parent, std::slice::from_ref(&parent));
        assert_ne!(successor.name, parent.name);
        assert_eq!(successor.tools, parent.tools);
        assert_eq!(successor.checks, parent.checks);
        assert_eq!(
            successor,
            active(
                &Store::open(&dir).unwrap(),
                &parent,
                std::slice::from_ref(&parent)
            )
        );
        summarize(&dir, &store, &parent, true).unwrap();
        let child = freelancer(&parent, "rebuild", "fix API");
        assert_eq!(child.tools, parent.tools);
        assert_eq!(child.checks, parent.checks);
        assert!(child.role.contains("Trace the relevant caller"));
        assert!(!child.role.contains("private_user_text"));
        review(&dir, true).unwrap();
        review(&dir, true).unwrap();
        let draft = std::fs::read_to_string(dir.join("library/coach_backend_rebuild.md")).unwrap();
        assert!(!draft.contains("private_user_text"));
        assert!(library::approved(&dir).unwrap().0.is_empty());
        std::fs::remove_dir_all(dir).unwrap();
    }
}
