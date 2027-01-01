//! Unified diff of one file, line by line. No external `diff` binary. Hunks carry 3 lines of context.

const CONTEXT: usize = 3;
/// Above this many table cells the LCS is skipped and the differing middle is shown as one replacement.
/// shortcut: correct but not minimal for huge rewritten files, upgrade to Myers diff if reviews need smaller hunks.
const MAX_CELLS: usize = 4_000_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Op<'a> {
    Keep(&'a str),
    Del(&'a str),
    Ins(&'a str),
}

// Lines keep their `\r`, so a patch for a CRLF file still applies.
/// Patch text for one file. `None` old means the file is new, `None` new means it is deleted.
pub fn file_patch(path: &str, old: Option<&[u8]>, new: Option<&[u8]>) -> String {
    let a = if old.is_some() { format!("a/{path}") } else { "/dev/null".into() };
    let b = if new.is_some() { format!("b/{path}") } else { "/dev/null".into() };
    let (Ok(o), Ok(n)) = (decode(old), decode(new)) else {
        return format!("Binary files {a} and {b} differ\n");
    };
    let o_lines: Vec<&str> = o.map(|t| t.split_terminator('\n').collect()).unwrap_or_default();
    let n_lines: Vec<&str> = n.map(|t| t.split_terminator('\n').collect()).unwrap_or_default();
    let ops = line_ops(&o_lines, &n_lines);
    let mut out = format!("--- {a}\n+++ {b}\n");
    out.push_str(&hunks(&ops));
    out
}

fn decode(bytes: Option<&[u8]>) -> Result<Option<&str>, ()> {
    match bytes {
        None => Ok(None),
        Some(b) => std::str::from_utf8(b).map(Some).map_err(|_| ()),
    }
}

fn line_ops<'a>(a: &[&'a str], b: &[&'a str]) -> Vec<Op<'a>> {
    let mut pre = 0;
    while pre < a.len() && pre < b.len() && a[pre] == b[pre] {
        pre += 1;
    }
    let mut suf = 0;
    while suf < a.len() - pre && suf < b.len() - pre && a[a.len() - 1 - suf] == b[b.len() - 1 - suf] {
        suf += 1;
    }
    let (am, bm) = (&a[pre..a.len() - suf], &b[pre..b.len() - suf]);
    let mut out: Vec<Op> = a[..pre].iter().map(|l| Op::Keep(l)).collect();
    if (am.len() + 1) * (bm.len() + 1) > MAX_CELLS {
        out.extend(am.iter().map(|l| Op::Del(l)));
        out.extend(bm.iter().map(|l| Op::Ins(l)));
    } else {
        // t[i][j] = length of the longest common subsequence of am[i..] and bm[j..].
        let w = bm.len() + 1;
        let mut t = vec![0u32; (am.len() + 1) * w];
        for i in (0..am.len()).rev() {
            for j in (0..bm.len()).rev() {
                t[i * w + j] = if am[i] == bm[j] {
                    t[(i + 1) * w + j + 1] + 1
                } else {
                    t[(i + 1) * w + j].max(t[i * w + j + 1])
                };
            }
        }
        let (mut i, mut j) = (0, 0);
        while i < am.len() && j < bm.len() {
            if am[i] == bm[j] {
                out.push(Op::Keep(am[i]));
                i += 1;
                j += 1;
            } else if t[(i + 1) * w + j] >= t[i * w + j + 1] {
                out.push(Op::Del(am[i]));
                i += 1;
            } else {
                out.push(Op::Ins(bm[j]));
                j += 1;
            }
        }
        out.extend(am[i..].iter().map(|l| Op::Del(l)));
        out.extend(bm[j..].iter().map(|l| Op::Ins(l)));
    }
    out.extend(a[a.len() - suf..].iter().map(|l| Op::Keep(l)));
    out
}

fn hunks(ops: &[Op]) -> String {
    // Each changed op pulls in CONTEXT lines either side; neighbouring windows are merged.
    let mut ranges: Vec<(usize, usize)> = Vec::new();
    for (k, op) in ops.iter().enumerate() {
        if matches!(op, Op::Keep(_)) {
            continue;
        }
        let s = k.saturating_sub(CONTEXT);
        let e = (k + CONTEXT + 1).min(ops.len());
        match ranges.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => ranges.push((s, e)),
        }
    }
    let mut out = String::new();
    for (s, e) in ranges {
        let old_before = ops[..s].iter().filter(|o| !matches!(o, Op::Ins(_))).count();
        let new_before = ops[..s].iter().filter(|o| !matches!(o, Op::Del(_))).count();
        let old_n = ops[s..e].iter().filter(|o| !matches!(o, Op::Ins(_))).count();
        let new_n = ops[s..e].iter().filter(|o| !matches!(o, Op::Del(_))).count();
        // An empty side is written as start 0, as unified diff requires (`-0,0` for a new file).
        let os = if old_n == 0 { old_before } else { old_before + 1 };
        let ns = if new_n == 0 { new_before } else { new_before + 1 };
        out.push_str(&format!("@@ -{os},{old_n} +{ns},{new_n} @@\n"));
        for op in &ops[s..e] {
            let (sign, line) = match op {
                Op::Keep(l) => (' ', l),
                Op::Del(l) => ('-', l),
                Op::Ins(l) => ('+', l),
            };
            out.push(sign);
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modified_line_has_context_and_hunk_header() {
        let p = file_patch("f.txt", Some(b"a\nb\nc\n"), Some(b"a\nB\nc\n"));
        assert_eq!(p, "--- a/f.txt\n+++ b/f.txt\n@@ -1,3 +1,3 @@\n a\n-b\n+B\n c\n");
    }

    #[test]
    fn new_file_is_all_additions_from_dev_null() {
        let p = file_patch("n.txt", None, Some(b"x\ny\n"));
        assert_eq!(p, "--- /dev/null\n+++ b/n.txt\n@@ -0,0 +1,2 @@\n+x\n+y\n");
    }

    #[test]
    fn deleted_file_is_all_removals_to_dev_null() {
        let p = file_patch("d.txt", Some(b"x\ny\n"), None);
        assert_eq!(p, "--- a/d.txt\n+++ /dev/null\n@@ -1,2 +0,0 @@\n-x\n-y\n");
    }

    #[test]
    fn distant_changes_make_two_hunks_and_close_ones_merge() {
        let old: String = (1..=20).map(|i| format!("l{i}\n")).collect();
        let new = old.replace("l2\n", "X2\n").replace("l19\n", "X19\n");
        let p = file_patch("g", Some(old.as_bytes()), Some(new.as_bytes()));
        assert_eq!(p.matches("@@ ").count(), 2, "{p}");
        let close = old.replace("l5\n", "X5\n").replace("l7\n", "X7\n");
        let q = file_patch("g", Some(old.as_bytes()), Some(close.as_bytes()));
        assert_eq!(q.matches("@@ ").count(), 1, "{q}");
    }

    #[test]
    fn binary_content_is_named_not_dumped() {
        let p = file_patch("b.bin", Some(&[0xff, 0xfe]), Some(b"ok"));
        assert_eq!(p, "Binary files a/b.bin and b/b.bin differ\n");
    }

    #[test]
    fn identical_files_have_no_hunks() {
        let p = file_patch("s", Some(b"same\n"), Some(b"same\n"));
        assert_eq!(p, "--- a/s\n+++ b/s\n");
    }
}
