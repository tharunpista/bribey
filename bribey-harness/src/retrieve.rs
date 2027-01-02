//! Finding passages by meaning in documents, notes, lessons and read web pages. Code is not indexed: `grep`, `find`
//! and `read` on the live files do that better. After Anthropic's Contextual Retrieval: each passage carries its
//! title and headings, is ranked by keywords (BM25) and by embedding, and the two rankings are merged.
//! One file per project holds the embeddings only, each under the hash of its passage, so a changed paragraph costs
//! one embedding and deleted text cannot come back. Everything here runs on this machine.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const HITS: usize = 5;
const QUICK_HITS: usize = 3;
/// Candidates taken from each ranking.
const CANDIDATES: usize = 150;
/// A passage ends at the first blank line past the first size, and anywhere past the second.
const PASSAGE_BYTES: usize = 800;
const MAX_PASSAGE_BYTES: usize = 1600;
const MAX_PASSAGES: usize = 6000;
const MAX_INDEX_BYTES: u64 = 32 * 1024 * 1024;
/// What one search may spend on new embeddings; the next one goes on from there.
const EMBED_TIME: Duration = Duration::from_secs(20);
const QUICK_TIME: Duration = Duration::from_secs(5);
const MAX_PAGES: usize = 200;
const MAX_PAGE_BYTES: usize = 200 * 1024;

const STOP: [&str; 56] = ["a", "an", "and", "are", "as", "at", "be", "but", "by", "can", "do", "does", "for", "from", "had", "has", "have", "how", "i", "if", "in",
    "into", "is", "it", "its", "just", "me", "my", "not", "now", "of", "on", "or", "our", "should", "so", "that", "the", "then", "this", "to", "was", "we", "were",
    "what", "when", "where", "which", "who", "why", "will", "with", "would", "you", "your", "please"];

pub struct Doc {
    /// A path, an address or a note's name, as the model is told it.
    pub name: String,
    pub text: String,
}

#[derive(Clone, Copy, PartialEq)]
pub enum Scope {
    /// The documents are all the project has: vectors of anything else are dropped from the index.
    Whole,
    Part,
    /// Nobody asked for this search by name: fewer passages, and little time for the index.
    Quick,
}

pub struct Hit {
    pub name: String,
    pub lines: (usize, usize),
    /// Title and headings above the passage.
    pub context: String,
    pub text: String,
}

/// The embedding model. `run` may return fewer vectors than texts once its second argument says stop.
pub struct Embedder<'a> {
    pub id: String,
    #[allow(clippy::type_complexity)]
    pub run: &'a dyn Fn(&[String], &dyn Fn() -> bool) -> Result<Vec<Vec<f32>>, String>,
}

struct Passage {
    doc: usize,
    lines: (usize, usize),
    context: String,
    text: String,
}

/// The words a text is matched by: lower case, without the commonest ones and a plural `s`.
pub fn words(text: &str) -> Vec<String> {
    let plain = text.split(|c: char| !c.is_alphanumeric()).map(str::to_lowercase).filter(|w| w.chars().count() > 1 && !STOP.contains(&w.as_str()));
    plain.map(|w| if w.len() > 3 && w.ends_with('s') && !w.ends_with("ss") { w[..w.len() - 1].to_string() } else { w }).collect()
}

/// BM25: the texts that share words with `query`, best first, equals in the given order.
pub fn keywords(query: &str, texts: &[String]) -> Vec<usize> {
    let asked: HashSet<String> = words(query).into_iter().collect();
    let counts: Vec<(HashMap<String, f32>, f32)> = texts
        .iter()
        .map(|t| {
            let all = words(t);
            let length = all.len() as f32;
            let mut n = HashMap::new();
            all.into_iter().filter(|w| asked.contains(w)).for_each(|w| *n.entry(w).or_insert(0.0) += 1.0);
            (n, length)
        })
        .collect();
    let total = texts.len() as f32;
    let average = (counts.iter().map(|c| c.1).sum::<f32>() / total.max(1.0)).max(1.0);
    let weight: Vec<(&String, f32)> = asked
        .iter()
        .map(|w| {
            let with = counts.iter().filter(|c| c.0.contains_key(w)).count() as f32;
            (w, (1.0 + (total - with + 0.5) / (with + 0.5)).ln())
        })
        .collect();
    let score = |(n, length): &(HashMap<String, f32>, f32)| {
        weight.iter().filter_map(|(w, idf)| n.get(*w).map(|f| idf * f * 2.2 / (f + 1.2 * (0.25 + 0.75 * length / average)))).sum::<f32>()
    };
    best_first(counts.iter().map(score).enumerate().filter(|s| s.1 > 0.0).collect())
}

fn best_first(mut scored: Vec<(usize, f32)>) -> Vec<usize> {
    scored.sort_by(|a, b| b.1.total_cmp(&a.1).then(a.0.cmp(&b.0)));
    scored.into_iter().map(|s| s.0).collect()
}

/// Weighted rank fusion, with the weights of Anthropic's published example: meaning leads, and a passage that is first
/// by keyword still gets in. With equal weights one shared common word pushed the right passage out.
fn fuse(by_words: &[usize], by_meaning: &[usize]) -> Vec<usize> {
    let mut scores: BTreeMap<usize, f32> = BTreeMap::new();
    for (weight, ranking) in [(0.2, by_words), (0.8, by_meaning)] {
        for (rank, i) in ranking.iter().take(CANDIDATES).enumerate() {
            *scores.entry(*i).or_default() += weight / (rank + 1) as f32;
        }
    }
    best_first(scores.into_iter().collect())
}

/// Passages along headings and blank lines, each with its title and headings and its first and last line.
fn split(doc: usize, Doc { name, text }: &Doc, out: &mut Vec<Passage>) {
    let heading = |line: &str| {
        let level = line.bytes().take_while(|b| *b == b'#').count();
        ((1..=6).contains(&level) && line[level..].starts_with(' ')).then(|| (level, line[level..].trim().to_string()))
    };
    let stem = name.rsplit('/').find(|p| !p.is_empty()).unwrap_or(name);
    let title = text.lines().find_map(heading).filter(|h| h.0 == 1).map_or_else(|| stem.to_string(), |h| h.1);
    let mut above: Vec<(usize, String)> = Vec::new();
    let (mut part, mut from, mut fenced) = (String::new(), 1, false);
    let mut flush = |part: &mut String, above: &[(usize, String)], lines| {
        let text = std::mem::take(part).trim_end().to_string();
        if !text.trim().is_empty() {
            let context = std::iter::once(&title).chain(above.iter().map(|h| &h.1).filter(|h| **h != title)).cloned().collect::<Vec<_>>().join(" > ");
            out.push(Passage { doc, lines, context, text });
        }
    };
    let mut last = 0;
    for (n, line) in text.lines().enumerate().map(|(i, l)| (i + 1, l)) {
        last = n;
        fenced ^= line.trim_start().starts_with("```");
        if let Some((level, text)) = heading(line).filter(|_| !fenced) {
            flush(&mut part, &above, (from, n - 1));
            above.retain(|h| h.0 < level);
            above.push((level, text));
            continue;
        }
        if part.len() >= PASSAGE_BYTES && line.trim().is_empty() || !part.is_empty() && part.len() + line.len() > MAX_PASSAGE_BYTES {
            flush(&mut part, &above, (from, n - 1));
        }
        if part.is_empty() {
            if line.trim().is_empty() {
                continue;
            }
            from = n;
        }
        // One line can be a whole chapter.
        let mut rest = line;
        while rest.len() > MAX_PASSAGE_BYTES {
            let end = (1..=MAX_PASSAGE_BYTES).rev().find(|i| rest.is_char_boundary(*i)).unwrap_or(rest.len());
            let end = rest[..end].rfind(' ').filter(|i| *i > 0).unwrap_or(end);
            part.push_str(&rest[..end]);
            flush(&mut part, &above, (n, n));
            rest = &rest[end..];
        }
        part.push_str(rest);
        part.push('\n');
    }
    flush(&mut part, &above, (from, last));
}

#[derive(Default, Serialize, Deserialize)]
struct Index {
    /// Vectors of another model do not compare.
    model: String,
    /// Hash of context and text to the vector, each number as a fraction of the largest.
    vectors: BTreeMap<String, Vec<i8>>,
}

impl Index {
    /// A missing, damaged or foreign file is an empty index: it is only a cache.
    fn load(path: &Path, model: &str) -> Index {
        let text = fs::symlink_metadata(path).ok().filter(|m| m.is_file() && m.len() <= MAX_INDEX_BYTES).and_then(|_| fs::read(path).ok());
        let found: Option<Index> = text.and_then(|t| serde_json::from_slice(&t).ok());
        found.filter(|i| i.model == model).unwrap_or_else(|| Index { model: model.into(), ..Default::default() })
    }
}

fn hash(text: &str) -> String {
    Sha256::digest(text.as_bytes()).iter().take(12).map(|b| format!("{b:02x}")).collect()
}

/// Replaces `path` through a private temporary file in the same private folder.
fn write_private(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let dir = path.parent().ok_or_else(|| std::io::Error::other("no folder"))?;
    let mut folder = fs::DirBuilder::new();
    folder.recursive(true);
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    // On Windows both are private only through the settings folder.
    #[cfg(unix)]
    {
        std::os::unix::fs::DirBuilderExt::mode(&mut folder, 0o700);
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    }
    folder.create(dir)?;
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let temp = path.with_extension(format!("tmp-{}-{stamp}", std::process::id()));
    let done = options.open(&temp).and_then(|mut f| f.write_all(body)).and_then(|()| fs::rename(&temp, path));
    if done.is_err() {
        let _ = fs::remove_file(&temp);
    }
    done
}

/// This project's name in the folders of the settings folder.
fn project(home: &Path, root: &Path) -> String {
    bribey_core::events::project_dir(home, root).file_name().map_or_else(String::new, |n| n.to_string_lossy().into_owned())
}

pub fn index_file(home: &Path, root: &Path) -> PathBuf {
    home.join("index").join(format!("{}.json", project(home, root)))
}

/// Both rankings of the passages, and what the user should know about the second. Without vectors it is empty.
fn rankings(passages: &[Passage], docs: &[Doc], query: &str, embedder: Result<&Embedder, String>, index: Option<&Path>, scope: Scope, cancel: &AtomicBool) -> (Vec<usize>, Vec<usize>, String) {
    let texts: Vec<String> = passages.iter().map(|p| format!("{} {}\n{}", docs[p.doc].name, p.context, p.text)).collect();
    let by_words = keywords(query, &texts);
    if passages.is_empty() {
        return (by_words, vec![], String::new());
    }
    let started = Instant::now();
    let meaning = || -> Result<(Vec<usize>, String), String> {
        let embedder = embedder?;
        let asked = (embedder.run)(&[bribey_providers::embed::query(query)], &|| false)?.pop().ok_or("no vector for the question")?;
        let mut stored = index.map_or_else(Index::default, |p| Index::load(p, &embedder.id));
        let keys: Vec<String> = passages.iter().map(|p| hash(&format!("{}\n{}", p.context, p.text))).collect();
        // Likely answers first, in case the time runs out.
        let mut seen = HashSet::new();
        let missing: Vec<usize> = by_words.iter().copied().chain(0..passages.len()).filter(|i| !stored.vectors.contains_key(&keys[*i]) && seen.insert(&keys[*i])).collect();
        let inputs: Vec<String> = missing.iter().map(|i| bribey_providers::embed::document(&passages[*i].context, &passages[*i].text)).collect();
        let new = (embedder.run)(&inputs, &|| cancel.load(Ordering::SeqCst) || started.elapsed() > if scope == Scope::Quick { QUICK_TIME } else { EMBED_TIME })?;
        let left = missing.len() - new.len();
        for (i, v) in missing.iter().zip(&new) {
            let top = v.iter().fold(f32::MIN_POSITIVE, |m, x| m.max(x.abs()));
            stored.vectors.insert(keys[*i].clone(), v.iter().map(|x| (x / top * 127.0).round() as i8).collect());
        }
        let mut note = if left > 0 { format!("[{left} of {} passages are matched by keyword only so far; the next search goes on indexing]", passages.len()) } else { String::new() };
        // A search of one folder must not drop the vectors of the others.
        let before = stored.vectors.len();
        if scope == Scope::Whole || before > 2 * MAX_PASSAGES {
            let used: HashSet<&String> = keys.iter().collect();
            stored.vectors.retain(|k, _| used.contains(k));
        }
        if let Some(path) = index.filter(|_| !new.is_empty() || stored.vectors.len() != before) {
            let saved = serde_json::to_vec(&stored).map_err(std::io::Error::other).and_then(|body| write_private(path, &body));
            if let Err(e) = saved {
                note.push_str(&format!("[the index could not be saved: {e}]"));
            }
        }
        let near = |v: &Vec<i8>| {
            let (dot, square) = v.iter().zip(&asked).fold((0.0, 0.0), |(d, s), (a, b)| (d + f32::from(*a) * b, s + f32::from(*a) * f32::from(*a)));
            dot / square.sqrt().max(1.0)
        };
        Ok((best_first(keys.iter().enumerate().filter_map(|(i, k)| Some((i, near(stored.vectors.get(k)?)))).collect()), note))
    };
    match meaning() {
        Ok((by_meaning, note)) => (by_words, by_meaning, note),
        Err(e) => (by_words, vec![], format!("[matched by keyword only: {e}]")),
    }
}

/// The best passages of `docs` for `query`, and a note when not everything was compared.
pub fn search(docs: &[Doc], query: &str, embedder: Result<&Embedder, String>, index: Option<&Path>, scope: Scope, cancel: &AtomicBool) -> (Vec<Hit>, String) {
    let mut passages = Vec::new();
    docs.iter().enumerate().for_each(|(i, d)| split(i, d, &mut passages));
    let cut = passages.len().saturating_sub(MAX_PASSAGES);
    passages.truncate(MAX_PASSAGES);
    let (by_words, by_meaning, mut note) = rankings(&passages, docs, query, embedder, index, scope, cancel);
    if cut > 0 {
        note.push_str(&format!("[{cut} passages not searched: too many; give path]"));
    }
    let mut passages: Vec<Option<Passage>> = passages.into_iter().map(Some).collect();
    let hits = fuse(&by_words, &by_meaning).into_iter().take(if scope == Scope::Quick { QUICK_HITS } else { HITS }).filter_map(|i| passages[i].take());
    (hits.map(|p| Hit { name: docs[p.doc].name.clone(), lines: p.lines, context: p.context, text: p.text }).collect(), note)
}

/// Keeps the text of a page the user let the chat read, for later searches in this project. `local`: read on a
/// route that runs on this machine, so never shown to another.
// shortcut: a failed save is silent, since the page itself was read; report it if pages go missing.
pub(crate) fn keep_page(home: &Path, root: &Path, url: &url::Url, page: &str, local: bool) {
    // A query can hold a session or a token.
    let (mut url, lower) = (url.clone(), page.to_ascii_lowercase());
    url.set_query(None);
    url.set_fragment(None);
    let html = lower.contains("<body") || lower.contains("<p");
    let title = lower.find("<title>").and_then(|at| page[at + 7..].split('<').next()).unwrap_or("").split_whitespace().collect::<Vec<_>>().join(" ");
    let mut text = if html { crate::web_read::text(page) } else { page.to_string() };
    let end = (0..=MAX_PAGE_BYTES.min(text.len())).rev().find(|i| text.is_char_boundary(*i)).unwrap_or(0);
    text.truncate(end);
    let text = text.lines().map(str::trim_end).filter(|l| !html || !l.trim().is_empty()).collect::<Vec<_>>().join("\n");
    let body = format!("{url}\n{}{text}\n", if title.is_empty() { String::new() } else { format!("# {title}\n") });
    if bribey_providers::secret_scan::scan(&body, &bribey_providers::secret_scan::loaded_secrets()).is_some() {
        return;
    }
    let dir = home.join("web").join(project(home, root));
    let _ = write_private(&dir.join(format!("{}{}", hash(url.as_str()), if local { ".local.md" } else { ".md" })), body.as_bytes());
    let mut files = page_files(&dir);
    files.sort_by_key(|f| std::cmp::Reverse(f.metadata().and_then(|m| m.modified()).ok()));
    for old in files.iter().skip(MAX_PAGES) {
        let _ = fs::remove_file(old);
    }
}

fn page_files(dir: &Path) -> Vec<PathBuf> {
    let files = fs::read_dir(dir).into_iter().flatten().flatten().filter(|e| e.file_type().is_ok_and(|t| t.is_file())).map(|e| e.path());
    files.filter(|p| p.extension().is_some_and(|x| x == "md")).collect()
}

/// The kept pages of this project, each named by its address.
pub(crate) fn pages(home: &Path, root: &Path, local: bool) -> Vec<Doc> {
    let files = page_files(&home.join("web").join(project(home, root)));
    let shown = files.into_iter().filter(|p| local || !p.to_string_lossy().ends_with(".local.md"));
    shown.filter_map(|p| fs::read_to_string(p).ok()?.split_once('\n').map(|(url, text)| Doc { name: url.into(), text: text.into() })).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("bribey-retrieve-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn doc(name: &str, text: &str) -> Doc {
        Doc { name: name.into(), text: text.into() }
    }

    /// Stands in for the model: one number for money, one for animals.
    fn fake(texts: &[String], stop: &dyn Fn() -> bool) -> Result<Vec<Vec<f32>>, String> {
        let has = |t: &str, words: &[&str]| if words.iter().any(|w| t.contains(w)) { 1.0 } else { 0.1 };
        Ok(texts.iter().take_while(|_| !stop()).map(|t| vec![has(t, &["cheap", "rupees"]), has(t, &["puppy", "dog"])]).collect())
    }

    #[test]
    fn passages_keep_their_headings_and_lines() {
        let long = "word ".repeat(1000);
        let text = format!("# Guide\nintro\n\n## Setup\n```\n# not a heading\n```\n### Deep\n{long}\n## End\nlast");
        let mut out = Vec::new();
        split(0, &doc("docs/guide.md", &text), &mut out);
        assert_eq!((out[0].context.as_str(), out[0].lines), ("Guide", (2, 3)));
        assert_eq!((out[1].context.as_str(), out[1].lines), ("Guide > Setup", (5, 7)));
        assert!(out[1].text.contains("# not a heading") && out[2].context == "Guide > Setup > Deep" && out[2].lines == (9, 9));
        assert_eq!((out.last().unwrap().context.as_str(), out.last().unwrap().lines), ("Guide > End", (11, 11)));
        assert!(out.iter().all(|p| p.text.len() <= MAX_PASSAGE_BYTES));
        assert_eq!(out.iter().map(|p| p.text.matches("word").count()).sum::<usize>(), 1000, "nothing is lost");
        let mut out = Vec::new();
        split(0, &doc("a/plain.txt", "é".repeat(3000).as_str()), &mut out);
        assert!(out.len() == 4 && out[0].context == "plain.txt", "{}", out.len());
    }

    #[test]
    fn meaning_finds_what_words_miss_and_only_changes_are_embedded_again() {
        let dir = temp("index");
        let index = dir.join("index/p.json");
        let docs = [doc("a.md", "PLA is 899 rupees"), doc("b.md", "the dog barks"), doc("c.md", "E18 is the drain")];
        let count = std::cell::Cell::new(0);
        let run = |t: &[String], s: &dyn Fn() -> bool| {
            count.set(count.get() + t.len());
            fake(t, s)
        };
        let model = Embedder { id: "fake".into(), run: &run };
        let ask = |docs: &[Doc], q: &str, scope| search(docs, q, Ok(&model), Some(&index), scope, &AtomicBool::new(false));
        assert_eq!(ask(&docs, "cheap plastic", Scope::Whole).0[0].name, "a.md");
        assert_eq!(count.replace(0), 4, "the question and three passages");
        assert_eq!(ask(&docs, "E18", Scope::Whole).0[0].name, "c.md");
        assert_eq!(count.replace(0), 1, "only the question");
        ask(&docs[..1], "puppy", Scope::Part);
        ask(&docs, "puppy", Scope::Whole);
        assert_eq!(count.replace(0), 2, "a narrow search keeps the rest");
        let changed = [doc("a.md", "PLA is 950 rupees"), doc("c.md", "E18 is the drain")];
        assert!(ask(&changed, "the dog", Scope::Whole).0.iter().all(|h| !h.text.contains("barks")));
        assert_eq!(count.replace(0), 2);
        let stored = fs::read_to_string(&index).unwrap();
        assert!(!stored.contains("rupees") && Index::load(&index, "fake").vectors.len() == 2 && Index::load(&index, "other").vectors.is_empty());
        #[cfg(unix)]
        assert_eq!(std::os::unix::fs::PermissionsExt::mode(&fs::metadata(&index).unwrap().permissions()) & 0o777, 0o600);
        fs::write(&index, "{broken").unwrap();
        assert_eq!(ask(&changed, "cheap", Scope::Whole).0[0].name, "a.md");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn without_a_model_or_time_it_falls_back_to_words_and_says_so() {
        let docs = [doc("a.md", "PLA is 899 rupees"), doc("b.md", "the dog barks")];
        let none = AtomicBool::new(false);
        let (hits, note) = search(&docs, "dogs", Err("no model".into()), None, Scope::Whole, &none);
        assert!(hits.len() == 1 && hits[0].name == "b.md" && note.contains("keyword only: no model"), "{note}");
        let model = Embedder { id: "fake".into(), run: &fake };
        let (hits, note) = search(&docs, "dog", Ok(&model), None, Scope::Whole, &AtomicBool::new(true));
        assert!(hits.len() == 1 && note.contains("2 of 2 passages"), "{note}");
        assert!(search(&docs, "zebra", Err("no model".into()), None, Scope::Whole, &none).0.is_empty());
    }

    #[test]
    fn a_read_page_is_kept_as_text_without_its_query_and_local_ones_stay_home() {
        let home = temp("web");
        let url = |u: &str| url::Url::parse(u).unwrap();
        let page = "<html><head><title>Socket\n guide</title></head><body><script>x()</script><p>Times out after 30 s.</p></body></html>";
        keep_page(&home, &home, &url("https://a.example/x?session=1#y"), page, false);
        keep_page(&home, &home, &url("https://b.example/"), "plain < text", true);
        keep_page(&home, &home, &url("https://c.example/"), "key sk-FAKE0000000000000000000000", false);
        let cloud = pages(&home, &home, false);
        assert_eq!(cloud.len(), 1);
        assert!(cloud[0].name == "https://a.example/x" && cloud[0].text.starts_with("# Socket guide\n") && cloud[0].text.contains("Times out") && !cloud[0].text.contains("x()"), "{:?}", cloud[0].text);
        assert!(pages(&home, &home, true).iter().any(|d| d.text == "plain < text\n"));
        fs::remove_dir_all(home).unwrap();
    }

    /// Recall on documents and questions written before the ranking was first run. Needs the real model:
    /// cargo test -p bribey-harness --lib retrieve::tests::recall -- --ignored --nocapture
    #[test]
    #[ignore = "loads the embedding model"]
    fn recall() {
        let set = include_str!("../tests/retrieval/documents.txt");
        let docs: Vec<Doc> = set.split("=== ").skip(1).filter_map(|d| d.split_once('\n')).map(|(name, text)| doc(name, text)).collect();
        let mut passages = Vec::new();
        docs.iter().enumerate().for_each(|(i, d)| split(i, d, &mut passages));
        let dir = temp("recall");
        let index = dir.join("i.json");
        let model = Embedder { id: "real".into(), run: &bribey_providers::embed::embed };
        let none = AtomicBool::new(false);
        let rank = |q: &str| rankings(&passages, &docs, q, Ok(&model), Some(&index), Scope::Whole, &none);
        let started = Instant::now();
        assert_eq!(rank("warm up").2, "");
        println!("{} documents, {} passages; first search with indexing {:?}", docs.len(), passages.len(), started.elapsed());
        let (reworded, rest) = include_str!("../tests/retrieval/questions.txt").split_once("# exact").unwrap();
        let (exact, held_out) = rest.split_once("# held out").unwrap();
        let mut combined = Vec::new();
        for (set, lines) in [("reworded", reworded), ("exact", exact), ("held out", held_out)] {
            let (mut at5, mut at1, mut asked, mut slowest) = ([0; 3], [0; 3], 0, Duration::ZERO);
            let started = Instant::now();
            for (question, gold) in lines.lines().filter(|l| !l.starts_with('#')).filter_map(|l| l.split_once(" => ")) {
                let (file, words) = gold.split_once(" | ").unwrap();
                let right = |i: &usize| docs[passages[*i].doc].name == file && passages[*i].text.contains(words);
                assert!((0..passages.len()).any(|i| right(&i)), "no such passage: {gold}");
                let one = Instant::now();
                let (by_words, by_meaning, _) = rank(question);
                slowest = slowest.max(one.elapsed());
                let places = [&by_words, &by_meaning, &fuse(&by_words, &by_meaning)].map(|r| r.iter().position(|i| right(i)).map(|p| p + 1));
                for (n, place) in places.iter().enumerate() {
                    at5[n] += usize::from(place.is_some_and(|p| p <= HITS));
                    at1[n] += usize::from(place == &Some(1));
                }
                println!("  {question}: words {:?}, meaning {:?}, combined {:?}", places[0], places[1], places[2]);
                asked += 1;
            }
            println!("{set}: of {asked}, recall@5 words/meaning/combined {at5:?}, first {at1:?}; {:?} a question, slowest {slowest:?}", started.elapsed() / asked);
            combined.push(at5);
        }
        fs::remove_dir_all(dir).unwrap();
        assert!(combined[0][2] > combined[0][0], "the embeddings must earn their place");
    }
}
