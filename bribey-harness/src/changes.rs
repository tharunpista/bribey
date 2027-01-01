//! What changed between the original and the staged copy, and an apply back to the original and undo.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use crate::diff;
use crate::ledger::Ledger;
use crate::workspace::{self, Snapshot};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Add,
    Modify,
    Delete,
}

pub type Changes = BTreeMap<String, Kind>;

pub fn manifest(before: &Snapshot, after: &Snapshot) -> Changes {
    let mut out = Changes::new();
    for (path, hash) in after {
        match before.get(path) {
            None => {
                out.insert(path.clone(), Kind::Add);
            }
            Some(old) if old != hash => {
                out.insert(path.clone(), Kind::Modify);
            }
            _ => {}
        }
    }
    for path in before.keys() {
        if !after.contains_key(path) {
            out.insert(path.clone(), Kind::Delete);
        }
    }
    out
}

/// Size and SHA-256 of every file the checks passed on, plus the deletions. Nothing else may be applied.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Verified {
    files: BTreeMap<String, (u64, String)>,
    deleted: BTreeSet<String>,
}

impl Verified {
    pub fn seal(staged: &Path, changes: &Changes) -> Result<Verified, String> {
        let mut out = Verified::default();
        for (path, kind) in changes {
            if *kind == Kind::Delete {
                out.deleted.insert(path.clone());
                continue;
            }
            let file = read_current(staged, path)?.ok_or_else(|| format!("{path}: missing from the staged copy"))?;
            out.files.insert(path.clone(), fingerprint(&file.0));
        }
        Ok(out)
    }

    pub fn to_json(&self) -> String {
        let files: serde_json::Map<String, Value> =
            self.files.iter().map(|(p, (size, sha))| (p.clone(), json!({"size": size, "sha256": sha}))).collect();
        json!({"files": files, "deleted": self.deleted}).to_string()
    }

    fn matches(&self, path: &str, data: Option<&FileData>) -> bool {
        match data {
            Some((bytes, _)) => self.files.get(path) == Some(&fingerprint(bytes)),
            None => self.deleted.contains(path),
        }
    }

    /// Listed files that are now different or gone under `root`.
    fn altered(&self, root: &Path) -> BTreeSet<String> {
        let same = |p: &str| matches!(read_current(root, p), Ok(Some(f)) if self.matches(p, Some(&f)));
        self.files.keys().filter(|p| !same(p)).cloned().collect()
    }

    /// For a saved candidate folder, which holds the changed files and nothing else: altered, removed or added files.
    pub fn candidate_drift(&self, dir: &Path) -> Result<Vec<String>, String> {
        let mut out = self.altered(dir);
        let present = workspace::snapshot(dir).map_err(|e| format!("reading the candidate: {e}"))?;
        out.extend(present.into_keys().filter(|p| !self.files.contains_key(p)));
        Ok(out.into_iter().collect())
    }
}

fn fingerprint(bytes: &[u8]) -> (u64, String) {
    (bytes.len() as u64, Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect())
}

pub fn changed_since_verified(paths: &[String]) -> String {
    format!("the candidate changed since it was verified: {}; rerun the task", paths.join(", "))
}

/// Paths whose original changed after staging. Applying over them would overwrite someone else's work.
pub fn conflicts(source_now: &Snapshot, before: &Snapshot, changes: &Changes) -> Vec<String> {
    changes
        .keys()
        .filter(|p| source_now.get(*p) != before.get(*p))
        .cloned()
        .collect()
}

/// Unified diff of the whole change set, original against staged. Written for review, never applied by itself.
pub fn patch(source: &Path, staged: &Path, changes: &Changes) -> io::Result<String> {
    let mut out = String::new();
    for (path, kind) in changes {
        let old = if *kind == Kind::Add { None } else { Some(fs::read(source.join(path))?) };
        let new = if *kind == Kind::Delete { None } else { Some(fs::read(staged.join(path))?) };
        out.push_str(&diff::file_patch(path, old.as_deref(), new.as_deref()));
    }
    Ok(out)
}

/// Keep the added and modified files of a change set under `dest`, so they outlive the staged copy.
/// Deletions have no file to keep; the patch records them.
pub fn keep(staged: &Path, changes: &Changes, dest: &Path) -> io::Result<()> {
    fs::create_dir_all(dest)?;
    for (path, _) in changes.iter().filter(|(_, k)| **k != Kind::Delete) {
        let to = dest.join(path);
        if let Some(parent) = to.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::copy(staged.join(path), to)?;
    }
    // `bribey run` applies from the staged copy, not from `dest`: remember which run folder that copy belongs to.
    if let (Some("candidate"), Some(run)) = (dest.file_name().and_then(|n| n.to_str()), dest.parent()) {
        if let Ok(mut runs) = RUNS.lock() {
            runs.insert(staged.to_path_buf(), run.to_path_buf());
        }
    }
    Ok(())
}

/// staged copy -> run folder, filled by `keep`.
static RUNS: Mutex<BTreeMap<PathBuf, PathBuf>> = Mutex::new(BTreeMap::new());

/// `runs/<id>` for the copy being applied. None for throwaway applies (the fresh-copy check, runs with no ledger).
fn run_dir(staged: &Path) -> Option<PathBuf> {
    match (staged.file_name().and_then(|n| n.to_str()), staged.parent()) {
        (Some("candidate"), Some(run)) if run.join("change.patch").is_file() => Some(run.to_path_buf()),
        _ => RUNS.lock().ok()?.remove(staged),
    }
}

/// Contents and permissions of one file. `None` where a `Option<FileData>` is used means "no file".
type FileData = (Vec<u8>, fs::Permissions);

fn read_current(root: &Path, rel: &str) -> Result<Option<FileData>, String> {
    let path = workspace::check_target(root, rel)?;
    match fs::metadata(&path) {
        Ok(m) => Ok(Some((fs::read(&path).map_err(|e| format!("{rel}: {e}"))?, m.permissions()))),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("{rel}: {e}")),
    }
}

fn hash(file: &Option<FileData>) -> Option<String> {
    file.as_ref().map(|(bytes, _)| Sha256::digest(bytes).iter().map(|b| format!("{b:02x}")).collect())
}

/// Replace (temp file, then rename) or remove one file, checking the boundary again right before.
// shortcut: a symlink swapped in between this check and the rename is still followed in a parent folder; use
// openat2(RESOLVE_NO_SYMLINKS) if a hostile process can run alongside apply.
fn put(root: &Path, rel: &str, data: Option<&FileData>) -> Result<(), String> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let target = workspace::check_target(root, rel)?;
    let err = |e: io::Error| format!("{rel}: {e}");
    let Some((bytes, permissions)) = data else {
        return match fs::remove_file(&target) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(err(e)),
            _ => Ok(()),
        };
    };
    let parent = target.parent().ok_or_else(|| format!("{rel}: no parent folder"))?;
    fs::create_dir_all(parent).map_err(err)?;
    let tmp = parent.join(format!(".bribey-tmp-{}-{}", std::process::id(), NEXT.fetch_add(1, Ordering::SeqCst)));
    // create_new: never writes through something already there.
    let mut file = fs::OpenOptions::new().write(true).create_new(true).open(&tmp).map_err(err)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.set_permissions(permissions.clone()))
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&tmp, &target));
    written.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        err(e)
    })
}

struct Op {
    path: String,
    old: Option<FileData>,
    new: Option<FileData>,
}

struct Failure {
    error: String,
    restored: Vec<String>,
    not_restored: Vec<String>,
}

impl Failure {
    fn message(&self, action: &str, backups: Option<&Path>) -> String {
        let error = &self.error;
        let restored = match self.restored.is_empty() {
            true => "none".to_string(),
            false => self.restored.join(", "),
        };
        if self.not_restored.is_empty() {
            return match self.restored.is_empty() {
                true => format!("{action} failed, nothing was written: {error}"),
                false => format!("{action} failed: {error}; restored: {restored}"),
            };
        }
        let from = backups.map(|d| format!("; backups are in {}", d.display())).unwrap_or_default();
        format!(
            "PROJECT LEFT PARTLY CHANGED: {action} failed: {error}; could NOT restore: {}; restored: {restored}{from}",
            self.not_restored.join(", ")
        )
    }
}

type Put<'a> = &'a mut dyn FnMut(&Path, &str, Option<&FileData>) -> Result<(), String>;

/// Write every op in order. On the first error, put back the ones already written, newest first.
fn commit(root: &Path, ops: &[Op], put: Put) -> Result<(), Failure> {
    let mut new_dirs: Vec<PathBuf> = Vec::new();
    for (done, op) in ops.iter().enumerate() {
        if op.new.is_some() {
            let missing = Path::new(&op.path).ancestors().skip(1).map(|a| root.join(a)).take_while(|d| !d.exists());
            new_dirs.extend(missing.collect::<Vec<_>>());
        }
        // A failed put changes nothing (rename and remove are atomic), so only earlier ops need restoring.
        let Err(error) = put(root, &op.path, op.new.as_ref()) else { continue };
        let mut failure = Failure { error, restored: vec![], not_restored: vec![] };
        for prior in ops[..done].iter().rev() {
            match put(root, &prior.path, prior.old.as_ref()) {
                Ok(()) => failure.restored.push(prior.path.clone()),
                Err(why) => failure.not_restored.push(format!("{} ({why})", prior.path)),
            }
        }
        // Deepest first; `remove_dir` leaves anything that is not empty.
        new_dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for dir in new_dirs {
            let _ = fs::remove_dir(dir);
        }
        return Err(failure);
    }
    Ok(())
}

/// Backups under `dir/files`, and the project and before/after hashes in `dir/manifest.json`.
fn save_undo(dir: &Path, project: &Path, ops: &[Op]) -> Result<(), String> {
    let err = |e: io::Error| format!("saving undo data in {}: {e}", dir.display());
    let files = dir.join("files");
    fs::create_dir_all(&files).map_err(err)?;
    let mut entries = serde_json::Map::new();
    for op in ops {
        if let Some(old) = &op.old {
            put(&files, &op.path, Some(old))?;
        }
        entries.insert(op.path.clone(), json!({"before": hash(&op.old), "after": hash(&op.new)}));
    }
    let project = fs::canonicalize(project).map_err(err)?;
    let project = project.to_str().ok_or("project path is not valid UTF-8")?;
    fs::write(dir.join("manifest.json"), json!({"project": project, "files": entries}).to_string()).map_err(err)
}

/// Append to the ledger next to the run folder. A failed write never changes the result of what already happened.
fn record(run: &Path, event: &str, mut fields: Value) {
    let (Some(runs), Some(id)) = (run.parent(), run.file_name()) else { return };
    fields["run"] = json!(id.to_string_lossy());
    let _ = Ledger::open(&runs.join("ledger.jsonl")).and_then(|l| l.record(event, fields));
}

fn record_result(run: &Path, event: &str, files: &[String], result: &Result<(), Failure>) {
    let fields = match result {
        Ok(()) => json!({"ok": true, "files": files}),
        Err(f) => json!({"ok": false, "error": f.error, "restored": f.restored, "not_restored": f.not_restored}),
    };
    record(run, event, fields);
}

/// Apply every change or none. Every path is checked and read before the first write. When the run has a folder,
/// the originals are saved in its `undo/` first. The error says what could and could not be restored.
pub fn apply(source: &Path, staged: &Path, changes: &Changes) -> Result<Vec<String>, String> {
    apply_with(source, staged, changes, None)
}

/// `apply`, refusing anything that is not byte for byte what was verified.
pub fn apply_verified(source: &Path, staged: &Path, changes: &Changes, verified: &Verified) -> Result<Vec<String>, String> {
    apply_with(source, staged, changes, Some(verified))
}

fn apply_with(source: &Path, staged: &Path, changes: &Changes, verified: Option<&Verified>) -> Result<Vec<String>, String> {
    let refuse = |e: String| format!("apply refused, nothing was written: {e}");
    let mut ops = Vec::new();
    for (path, kind) in changes {
        let old = read_current(source, path).map_err(refuse)?;
        if old.is_none() && *kind != Kind::Add {
            return Err(refuse(format!("{path}: no longer in the project")));
        }
        let new = match kind {
            Kind::Delete => None,
            _ => Some(read_current(staged, path).map_err(refuse)?.ok_or_else(|| refuse(format!("{path}: missing from the staged copy")))?),
        };
        ops.push(Op { path: path.clone(), old, new });
    }
    if let Some(v) = verified {
        // `ops` holds the exact bytes that will be written, so they are what gets compared.
        let mut bad = v.altered(staged);
        bad.extend(ops.iter().filter(|o| !v.matches(&o.path, o.new.as_ref())).map(|o| o.path.clone()));
        if !bad.is_empty() {
            return Err(refuse(changed_since_verified(&bad.into_iter().collect::<Vec<_>>())));
        }
    }
    let run = run_dir(staged);
    let undo = run.as_ref().map(|r| r.join("undo"));
    if let Some(dir) = &undo {
        // `create_dir`: an earlier apply's backups are never overwritten.
        fs::create_dir(dir).map_err(|e| refuse(format!("undo folder {}: {e}", dir.display())))?;
        if let Err(e) = save_undo(dir, source, &ops) {
            let _ = fs::remove_dir_all(dir);
            return Err(refuse(e));
        }
    }
    let files: Vec<String> = changes.keys().cloned().collect();
    let result = commit(source, &ops, &mut put);
    if let Some(run) = &run {
        record_result(run, "apply", &files, &result);
    }
    match result {
        Ok(()) => Ok(files),
        Err(f) => {
            // The backups are only kept when something still needs them.
            if let (Some(dir), true) = (&undo, f.not_restored.is_empty()) {
                let _ = fs::remove_dir_all(dir);
            }
            Err(f.message("apply", undo.as_deref()))
        }
    }
}

/// Put back what `apply` replaced in run `run_id` under `runs`. Refuses, writing nothing, if any file is neither as
/// apply left it nor already original. Returns the files restored.
pub fn undo(runs: &Path, run_id: &str) -> Result<Vec<String>, String> {
    if run_id.is_empty() || !run_id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
        return Err(format!("not a run id: {run_id:?}"));
    }
    let run = runs.join(run_id);
    let dir = run.join("undo");
    let refuse = |e: String| format!("undo refused, nothing was written: {e}");
    let text = fs::read_to_string(dir.join("manifest.json"))
        .map_err(|e| refuse(format!("no undo data for run {run_id} in {}: {e}", dir.display())))?;
    let bad = || refuse(format!("{}/manifest.json is damaged", dir.display()));
    let manifest: Value = serde_json::from_str(&text).map_err(|_| bad())?;
    let project = PathBuf::from(manifest["project"].as_str().ok_or_else(bad)?);
    let mut ops = Vec::new();
    let mut changed = Vec::new();
    for (path, entry) in manifest["files"].as_object().ok_or_else(bad)? {
        let (before, after) = (entry["before"].as_str(), entry["after"].as_str());
        let current = read_current(&project, path).map_err(refuse)?;
        let now = hash(&current);
        if now.as_deref() == before {
            continue;
        }
        if now.as_deref() != after {
            changed.push(path.clone());
            continue;
        }
        let original = match before {
            Some(_) => read_current(&dir.join("files"), path).map_err(refuse)?,
            None => None,
        };
        if hash(&original).as_deref() != before {
            return Err(refuse(format!("{path}: its backup is missing or altered")));
        }
        ops.push(Op { path: path.clone(), old: current, new: original });
    }
    if !changed.is_empty() {
        return Err(refuse(format!("changed since apply: {}", changed.join(", "))));
    }
    let files: Vec<String> = ops.iter().map(|o| o.path.clone()).collect();
    let result = commit(&project, &ops, &mut put);
    record_result(&run, "undo", &files, &result);
    result.map(|()| files).map_err(|f| f.message("undo", Some(&dir)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn snap(pairs: &[(&str, &str)]) -> Snapshot {
        pairs.iter().map(|(p, h)| (p.to_string(), h.to_string())).collect()
    }

    #[test]
    fn manifest_classifies_add_modify_delete() {
        let before = snap(&[("a", "1"), ("b", "1")]);
        let after = snap(&[("a", "2"), ("c", "1")]);
        let m = manifest(&before, &after);
        assert_eq!(m.get("a"), Some(&Kind::Modify));
        assert_eq!(m.get("b"), Some(&Kind::Delete));
        assert_eq!(m.get("c"), Some(&Kind::Add));
    }

    #[test]
    fn conflict_when_original_moved_after_staging() {
        let before = snap(&[("a", "1")]);
        let now = snap(&[("a", "9")]);
        let changes = manifest(&before, &snap(&[("a", "2")]));
        assert_eq!(conflicts(&now, &before, &changes), vec!["a".to_string()]);
    }

    #[test]
    fn failed_apply_restores_every_original() {
        let base = std::env::temp_dir().join(format!("ceo-apply-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let staged = base.join("staged");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(src.join("a.txt"), "orig-a").unwrap();
        fs::write(src.join("b.txt"), "orig-b").unwrap();
        fs::write(staged.join("a.txt"), "new-a").unwrap();
        // b.txt is listed as a change but missing in staged: the copy fails after a.txt was already written.
        let mut changes = Changes::new();
        changes.insert("a.txt".into(), Kind::Modify);
        changes.insert("b.txt".into(), Kind::Modify);
        let err = apply(&src, &staged, &changes);
        assert!(err.is_err());
        assert_eq!(fs::read_to_string(src.join("a.txt")).unwrap(), "orig-a");
        assert_eq!(fs::read_to_string(src.join("b.txt")).unwrap(), "orig-b");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn failed_apply_removes_added_files_and_restores_deleted_ones() {
        let base = std::env::temp_dir().join(format!("ceo-apply-add-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let staged = base.join("staged");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(src.join("gone.txt"), "keep-me").unwrap();
        fs::write(staged.join("new.txt"), "new").unwrap();
        // Order is sorted: "gone.txt" is deleted first, "new.txt" is added, then "zz.txt" fails.
        let mut changes = Changes::new();
        changes.insert("gone.txt".into(), Kind::Delete);
        changes.insert("new.txt".into(), Kind::Add);
        changes.insert("zz.txt".into(), Kind::Add);
        assert!(apply(&src, &staged, &changes).is_err());
        assert_eq!(fs::read_to_string(src.join("gone.txt")).unwrap(), "keep-me");
        assert!(!src.join("new.txt").exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn apply_verified_writes_only_what_the_manifest_lists_unaltered() {
        let (base, project, staged, changes) = saved_run("verified");
        let verified = Verified::seal(&staged, &changes).unwrap();
        let candidate = base.join("runs/r1/candidate");
        assert!(verified.candidate_drift(&candidate).unwrap().is_empty());
        let untouched = || fs::read_to_string(project.join("a.txt")).unwrap() == "orig-a" && project.join("gone.txt").exists();

        fs::write(candidate.join("extra.txt"), "x").unwrap();
        fs::remove_file(candidate.join("new/n.txt")).unwrap();
        fs::write(candidate.join("a.txt"), "new-A").unwrap(); // same size
        assert_eq!(verified.candidate_drift(&candidate).unwrap(), ["a.txt", "extra.txt", "new/n.txt"]);

        fs::write(staged.join("a.txt"), "new-A").unwrap();
        let err = apply_verified(&project, &staged, &changes, &verified).unwrap_err();
        assert!(err.contains("since it was verified: a.txt; rerun the task") && untouched(), "{err}");

        fs::write(staged.join("a.txt"), "new-a").unwrap();
        fs::write(staged.join("unlisted.txt"), "x").unwrap();
        let mut more = changes.clone();
        more.insert("unlisted.txt".into(), Kind::Add);
        let err = apply_verified(&project, &staged, &more, &verified).unwrap_err();
        assert!(err.contains("unlisted.txt") && untouched() && !project.join("unlisted.txt").exists(), "{err}");
        assert_eq!(apply_verified(&project, &staged, &changes, &verified).unwrap().len(), 3);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn patch_shows_every_changed_file() {
        let base = std::env::temp_dir().join(format!("ceo-patch-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let src = base.join("src");
        let staged = base.join("staged");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&staged).unwrap();
        fs::write(src.join("a.txt"), "one\n").unwrap();
        fs::write(staged.join("a.txt"), "uno\n").unwrap();
        fs::write(staged.join("n.txt"), "fresh\n").unwrap();
        let mut changes = Changes::new();
        changes.insert("a.txt".into(), Kind::Modify);
        changes.insert("n.txt".into(), Kind::Add);
        let text = patch(&src, &staged, &changes).unwrap();
        assert!(text.contains("--- a/a.txt\n+++ b/a.txt\n@@ -1,1 +1,1 @@\n-one\n+uno\n"), "{text}");
        assert!(text.contains("--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,1 @@\n+fresh\n"), "{text}");
        let _ = fs::remove_dir_all(&base);
    }

    /// `base/project` with two files, a saved run `base/runs/r1` whose candidate modifies `a.txt`, adds
    /// `new/n.txt` and deletes `gone.txt`.
    fn saved_run(name: &str) -> (PathBuf, PathBuf, PathBuf, Changes) {
        let base = std::env::temp_dir().join(format!("ceo-undo-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let (project, staged, run) = (base.join("project"), base.join("staged"), base.join("runs/r1"));
        for d in [&project, &staged.join("new"), &run] {
            fs::create_dir_all(d).unwrap();
        }
        fs::write(project.join("a.txt"), "orig-a").unwrap();
        fs::write(project.join("gone.txt"), "orig-gone").unwrap();
        fs::write(staged.join("a.txt"), "new-a").unwrap();
        fs::write(staged.join("new/n.txt"), "new-n").unwrap();
        let mut changes = Changes::new();
        changes.insert("a.txt".into(), Kind::Modify);
        changes.insert("gone.txt".into(), Kind::Delete);
        changes.insert("new/n.txt".into(), Kind::Add);
        keep(&staged, &changes, &run.join("candidate")).unwrap();
        (base, project, staged, changes)
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_target_or_parent_refuses_the_whole_apply() {
        use std::os::unix::fs::symlink;
        for (name, bad) in [("file", "z.txt"), ("parent", "zdir/z.txt")] {
            let (base, project, staged, mut changes) = saved_run(name);
            let outside = base.join("outside");
            fs::create_dir_all(&outside).unwrap();
            fs::write(outside.join("z.txt"), "untouched").unwrap();
            match name {
                "file" => symlink(outside.join("z.txt"), project.join("z.txt")).unwrap(),
                _ => symlink(&outside, project.join("zdir")).unwrap(),
            }
            fs::create_dir_all(staged.join("zdir")).unwrap();
            fs::write(staged.join(bad), "evil").unwrap();
            changes.insert(bad.into(), Kind::Modify);
            let err = apply(&project, &staged, &changes).unwrap_err();
            assert!(err.contains("nothing was written") && err.contains("symlink"), "{err}");
            assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "orig-a");
            assert_eq!(fs::read_to_string(outside.join("z.txt")).unwrap(), "untouched");
            assert!(project.join("gone.txt").exists() && !project.join("new").exists());
            assert!(!base.join("runs/r1/undo").exists());
            let _ = fs::remove_dir_all(&base);
        }
    }

    #[test]
    fn secret_names_and_escapes_are_refused() {
        let (base, project, staged, _) = saved_run("secret");
        for bad in [".env", "../x", "runs/x"] {
            let changes: Changes = [("a.txt".to_string(), Kind::Modify), (bad.to_string(), Kind::Add)].into();
            assert!(apply(&project, &staged, &changes).unwrap_err().contains("nothing was written"), "{bad}");
            assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "orig-a");
        }
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn partway_write_failure_restores_earlier_files() {
        let (base, project, _, _) = saved_run("partway");
        // "flat" is added as a file, so "flat/n" under it then fails, after two real writes.
        let perms = fs::metadata(project.join("a.txt")).unwrap().permissions();
        let ops: Vec<Op> = [("a.txt", Some("orig-a")), ("flat", None), ("flat/n", None)]
            .map(|(p, old)| Op {
                path: p.into(),
                old: old.map(|o: &str| (o.into(), perms.clone())),
                new: Some((b"new".to_vec(), perms.clone())),
            })
            .into();
        let f = commit(&project, &ops, &mut put).unwrap_err();
        assert_eq!((f.restored.clone(), f.not_restored.len()), (vec!["flat".to_string(), "a.txt".to_string()], 0));
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "orig-a");
        assert!(!project.join("flat").exists());
        assert!(!f.message("apply", None).contains("PARTLY"));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn a_failed_restore_is_never_reported_as_restored() {
        let (base, project, _, _) = saved_run("norestore");
        let perms = fs::metadata(project.join("a.txt")).unwrap().permissions();
        let ops: Vec<Op> = ["a.txt", "b.txt"]
            .map(|p| Op { path: p.into(), old: Some((b"old".to_vec(), perms.clone())), new: Some((b"new".to_vec(), perms.clone())) })
            .into();
        let mut calls = 0;
        // First write succeeds; the second write and the restore of the first both fail.
        let f = commit(&project, &ops, &mut |root, rel, data| {
            calls += 1;
            if calls == 1 { put(root, rel, data) } else { Err("disk full".into()) }
        })
        .unwrap_err();
        let text = f.message("apply", Some(Path::new("/backups")));
        assert!(text.starts_with("PROJECT LEFT PARTLY CHANGED"), "{text}");
        assert!(text.contains("could NOT restore: a.txt (disk full); restored: none; backups are in /backups"), "{text}");
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_restores_modified_added_and_deleted_files() {
        let (base, project, staged, changes) = saved_run("ok");
        apply(&project, &staged, &changes).unwrap();
        assert_eq!(fs::read_to_string(base.join("runs/r1/undo/files/a.txt")).unwrap(), "orig-a");
        assert_eq!(undo(&base.join("runs"), "r1").unwrap().len(), 3);
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "orig-a");
        assert_eq!(fs::read_to_string(project.join("gone.txt")).unwrap(), "orig-gone");
        assert!(!project.join("new/n.txt").exists());
        assert!(undo(&base.join("runs"), "r1").unwrap().is_empty());
        let ledger = fs::read_to_string(base.join("runs/ledger.jsonl")).unwrap();
        assert!(ledger.contains(r#""event":"apply""#) && ledger.contains(r#""event":"undo""#), "{ledger}");
        assert!(ledger.contains(r#""run":"r1""#));
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn undo_refuses_a_file_changed_since_apply() {
        let (base, project, staged, changes) = saved_run("changed");
        apply(&project, &staged, &changes).unwrap();
        fs::write(project.join("new/n.txt"), "my later work").unwrap();
        let err = undo(&base.join("runs"), "r1").unwrap_err();
        assert!(err.contains("changed since apply: new/n.txt"), "{err}");
        assert_eq!(fs::read_to_string(project.join("a.txt")).unwrap(), "new-a");
        assert!(!project.join("gone.txt").exists());
        assert!(undo(&base.join("runs"), "../r1").unwrap_err().contains("not a run id"));
        let _ = fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn undo_refuses_a_symlink_swapped_in_after_apply() {
        let (base, project, staged, changes) = saved_run("swapped");
        apply(&project, &staged, &changes).unwrap();
        fs::write(base.join("outside"), "new-a").unwrap();
        fs::remove_file(project.join("a.txt")).unwrap();
        std::os::unix::fs::symlink(base.join("outside"), project.join("a.txt")).unwrap();
        assert!(undo(&base.join("runs"), "r1").unwrap_err().contains("symlink"));
        assert_eq!(fs::read_to_string(base.join("outside")).unwrap(), "new-a");
        let _ = fs::remove_dir_all(&base);
    }

    /// The `bribey run --apply` route: `run_task` applies from its scratch copy, not from `runs/<id>/candidate`.
    #[test]
    #[cfg_attr(windows, ignore = "uses Git for Windows sh/true, which fail DLL init inside the AppContainer (exit 0xC0000142); rewrite the fixture to cmd/powershell to run it")]
    fn an_applied_run_task_can_be_undone() {
        struct Scripted(Vec<&'static str>);
        impl bribey_core::Model for Scripted {
            fn complete(&mut self, _: &[bribey_core::Message], _: &[bribey_core::ToolSpec], _: u32) -> Result<bribey_core::Reply, bribey_core::ModelError> {
                let text = if self.0.len() > 1 { self.0.remove(0) } else { self.0[0] };
                Ok(bribey_core::Reply { text: text.into(), tool_call: None, cached_prompt_tokens: None, prompt_tokens: None, completion_tokens: None, cost_usd: None })
            }
        }
        let base = std::env::temp_dir().join(format!("ceo-undo-run-{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let source = base.join("source");
        fs::create_dir_all(&source).unwrap();
        fs::write(source.join("a.txt"), "old\n").unwrap();
        let spec = crate::TaskSpec {
            goal: "change old to new".into(),
            source: source.clone(),
            contract: crate::Contract {
                checks: vec![vec!["true".into()]],
                allowed: vec!["a.txt".into()],
                protected: vec![],
                require_change: true,
                allow_new_files: false,
            },
            apply: true,
            limits: bribey_core::Limits { max_steps: 4, ..Default::default() },
            check_timeout: std::time::Duration::from_secs(10),
            scratch: base.join("scratch"),
            ledger: Some(base.join("runs/ledger.jsonl")),
            run_id: "r2".into(),
            allow_delete: false,
            patch: None,
            provider: "scripted".into(),
            identity: Value::Null,
        };
        let mut model = Scripted(vec![
            r#"{"tool":"edit","args":{"path":"a.txt","old":"old","new":"new"}}"#,
            r#"{"tool":"finish","args":{}}"#,
        ]);
        let report = crate::run_task(&spec, &mut model, &[], &mut crate::DenyAll).unwrap();
        assert_eq!(report.applied, vec!["a.txt".to_string()], "{:?}", report.outcome);
        assert_eq!(undo(&base.join("runs"), "r2").unwrap(), vec!["a.txt".to_string()]);
        assert_eq!(fs::read_to_string(source.join("a.txt")).unwrap(), "old\n");
        let _ = fs::remove_dir_all(&base);
    }
}
