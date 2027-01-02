//! Finding a file from a vague description or a misspelled name: names and folders first, then contents.
//! Also the name-only search of the user's home, for when the project has nothing.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant, SystemTime};

const HITS: usize = 10;
const CONTENT_TIME: Duration = Duration::from_secs(1);
const HOME_TIME: Duration = Duration::from_secs(2);
const FILLER: [&str; 22] = ["a", "an", "the", "file", "files", "open", "find", "show", "me", "my", "of", "for", "to", "in", "on", "about", "with", "that", "is", "it", "please", "where"];
/// Folders of the home search that hold no documents of the user's own.
pub(crate) const SKIP: [&str; 8] = ["node_modules", "target", "cache", "Cache", "caches", "__pycache__", "venv", "snap"];

pub(crate) struct Hit {
    pub path: String,
    score: usize,
    /// How many of the words the path or content holds.
    matched: usize,
    modified: SystemTime,
}

fn words(text: &str) -> Vec<String> {
    text.to_lowercase().split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).map(String::from).collect()
}

pub(crate) fn terms(query: &str) -> Vec<String> {
    let mut terms = words(query);
    terms.retain(|w| w.len() > 1 && !FILLER.contains(&w.as_str()));
    terms.dedup();
    terms.truncate(12);
    terms
}

/// Edits (a swap of neighbours counts as one) from `a` to `b`.
fn distance(a: &str, b: &str) -> usize {
    let (a, b): (Vec<char>, Vec<char>) = (a.chars().collect(), b.chars().collect());
    let mut rows = vec![vec![0usize; b.len() + 1]; a.len() + 1];
    for (j, cell) in rows[0].iter_mut().enumerate() {
        *cell = j;
    }
    for i in 1..=a.len() {
        rows[i][0] = i;
        for j in 1..=b.len() {
            let mut best = (rows[i - 1][j - 1] + usize::from(a[i - 1] != b[j - 1])).min(rows[i - 1][j] + 1).min(rows[i][j - 1] + 1);
            if i > 1 && j > 1 && a[i - 1] == b[j - 2] && a[i - 2] == b[j - 1] {
                best = best.min(rows[i - 2][j - 2] + 1);
            }
            rows[i][j] = best;
        }
    }
    rows[a.len()][b.len()]
}

/// The name that `wanted` most likely means: one holds the other, or they differ by a few letters.
pub(crate) fn closest<'a>(wanted: &str, names: &[&'a str]) -> Option<&'a str> {
    let wanted = wanted.to_lowercase();
    let far = |n: &str| if wanted.len() > 2 && (n.contains(&wanted) || wanted.contains(n)) { 0 } else { distance(&wanted, n) };
    names.iter().copied().min_by_key(|n| far(n)).filter(|n| far(n) <= (wanted.len() / 3).max(1))
}

/// How well one word of a path answers one word of the question.
fn word_score(term: &str, word: &str) -> usize {
    let (short, long) = (term.len().min(word.len()), term.len().max(word.len()));
    if term == word {
        10
    } else if (term.len() >= 3 && word.contains(term)) || (word.len() >= 4 && term.starts_with(word)) {
        6
    } else if short >= 4 && long - short <= 2 && distance(term, word) <= if short >= 8 { 2 } else { 1 } {
        5
    } else {
        0
    }
}

fn path_score(terms: &[String], path: &str) -> (usize, Vec<bool>) {
    let (folders, file) = path.rsplit_once('/').unwrap_or(("", path));
    let stem = words(file.rsplit_once('.').map_or(file, |f| f.0));
    let (folders, file) = (words(folders), words(file));
    let mut score = 0;
    let found = terms
        .iter()
        .map(|t| {
            let name = stem.iter().map(|w| word_score(t, w)).max().unwrap_or(0);
            let ext = usize::from(file.last() == Some(t));
            let folder = folders.iter().map(|w| word_score(t, w)).max().unwrap_or(0) / 3;
            score += name.max(ext).max(folder);
            name + ext + folder > 0
        })
        .collect();
    (score, found)
}

/// The best files for `query`, best first. `text` gives a file's content, or None to leave it unread.
pub(crate) fn rank(files: Vec<String>, query: &str, modified: &dyn Fn(&str) -> SystemTime, text: &dyn Fn(&str) -> Option<String>, cancel: &AtomicBool) -> Vec<Hit> {
    let terms = terms(query);
    if terms.is_empty() {
        return Vec::new();
    }
    let mut all: Vec<(Hit, Vec<bool>)> = files
        .into_iter()
        .map(|path| {
            let (score, found) = path_score(&terms, &path);
            (Hit { path, score, matched: found.iter().filter(|f| **f).count(), modified: SystemTime::UNIX_EPOCH }, found)
        })
        .collect();
    // Contents only when no name holds every word.
    if !all.iter().any(|(h, _)| h.matched == terms.len()) {
        let deadline = Instant::now() + CONTENT_TIME;
        // Names that already match are read first, so the deadline cuts the least likely.
        all.sort_by_key(|(h, _)| std::cmp::Reverse(h.score));
        for (hit, found) in &mut all {
            if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
                break;
            }
            let Some(content) = text(&hit.path) else { continue };
            let content = content.to_lowercase();
            for (term, _) in terms.iter().zip(found.iter()).filter(|(_, f)| !**f) {
                if content.contains(term.as_str()) {
                    hit.score += 4;
                    hit.matched += 1;
                }
            }
        }
    }
    let mut hits: Vec<Hit> = all.into_iter().map(|(h, _)| h).filter(|h| h.score > 0).collect();
    for hit in &mut hits {
        hit.modified = modified(&hit.path);
    }
    hits.sort_by(|a, b| (b.score, b.modified, &a.path).cmp(&(a.score, a.modified, &b.path)));
    // Far weaker matches are noise.
    let floor = hits.first().map_or(0, |h| h.score / 3);
    hits.retain(|h| h.score >= floor);
    hits.truncate(HITS);
    hits
}

/// The one file clearly meant: it holds at least half the words and beats the next.
pub(crate) fn winner<'a>(hits: &'a [Hit], query: &str) -> Option<&'a str> {
    let first = hits.first()?;
    let ahead = hits.get(1).is_none_or(|next| first.score > next.score + 2);
    (ahead && first.matched * 2 >= terms(query).len()).then_some(first.path.as_str())
}

/// Names only, nothing is opened: hidden, secret-named, dependency, build and cache folders are skipped, and so is
/// everything `may` refuses (the places the permission gate never opens). The caller asks the gate first.
/// Breadth first, so one deep folder cannot use up the time.
pub(crate) fn home(home: &Path, query: &str, may: &dyn Fn(&Path) -> bool, cancel: &AtomicBool) -> Vec<String> {
    let terms = terms(query);
    if terms.is_empty() {
        return Vec::new();
    }
    let deadline = Instant::now() + HOME_TIME;
    let mut folders = VecDeque::from([String::new()]);
    let mut found: Vec<(usize, SystemTime, String)> = Vec::new();
    while let Some(folder) = folders.pop_front() {
        if cancel.load(Ordering::SeqCst) || Instant::now() >= deadline {
            break;
        }
        for (path, is_dir) in crate::tools::entries(home, &folder).unwrap_or_default() {
            let name = path.rsplit('/').next().unwrap_or("");
            if name.starts_with('.') || SKIP.contains(&name) {
                continue;
            }
            if is_dir {
                if may(&home.join(&path)) {
                    folders.push_back(path);
                }
                continue;
            }
            let (score, matched) = path_score(&terms, &path);
            // Across a whole account one shared word means little.
            if matched.iter().filter(|m| **m).count() * 2 >= terms.len() && score >= 5 && may(&home.join(&path)) {
                let modified = home.join(&path).metadata().and_then(|m| m.modified()).unwrap_or(SystemTime::UNIX_EPOCH);
                found.push((score, modified, path));
            }
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse((f.0, f.1)));
    let shown = home.to_string_lossy().replace('\\', "/");
    found.into_iter().take(HITS).map(|(_, _, path)| format!("{}/{path}", shown.trim_end_matches('/'))).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn paths(files: &[&str], query: &str, content: &[(&str, &str)]) -> Vec<String> {
        let files = files.iter().map(|f| f.to_string()).collect();
        let text = |p: &str| content.iter().find(|c| c.0 == p).map(|c| c.1.to_string());
        rank(files, query, &|_| SystemTime::UNIX_EPOCH, &text, &AtomicBool::new(false)).into_iter().map(|h| h.path).collect()
    }

    #[test]
    fn misspelled_partial_and_content_only_queries_find_the_file() {
        let files = ["docs/servo-calibration.md", "misc/q3_budgt_review.txt", "archive/ndl-7781.md", "src/sensor_cache.rs"];
        assert_eq!(paths(&files, "open the file about servo callibration", &[])[0], files[0]);
        assert_eq!(paths(&files, "quartely budget", &[])[0], files[1]);
        assert_eq!(paths(&files, "calib", &[])[0], files[0]);
        let content = [("archive/ndl-7781.md", "Minutes: the vendor warranty dispute")];
        // "vendor" is not a misspelling of "sensor".
        assert_eq!(paths(&files, "vendor warranty dispute", &content), ["archive/ndl-7781.md"]);
        assert!(paths(&files, "the file", &[]).is_empty());
    }

    #[test]
    fn home_search_returns_names_and_skips_hidden_secret_and_dependency_folders() {
        let dir = std::env::temp_dir().join(format!("bribey-find-home-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for file in ["Documents/tax-return.pdf", ".ssh/tax-return", "node_modules/x/tax-return.js", "p/.env", "p/tax_return_secrets.txt", "private/tax-return.txt"] {
            let file = dir.join(file);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, "x").unwrap();
        }
        let found = home(&dir, "tax return", &|p| !p.ends_with("private"), &AtomicBool::new(false));
        assert!(found.len() == 1 && found[0].ends_with("/Documents/tax-return.pdf"), "{found:?}");
        std::fs::remove_dir_all(dir).unwrap();
    }
}
