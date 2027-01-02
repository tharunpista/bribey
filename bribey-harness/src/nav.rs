//! Definitions and references of one identifier in Rust, Python, JavaScript and TypeScript.
//!
//! A hand-written scanner, not a parser: comments and string contents are blanked, then the rest is split into
//! tokens. No Python or JS parser crate is vendored, and `syn` reads only whole, valid Rust files.
// shortcut: no scoping or types (same-named items all match); keyword-less definitions (class methods, fields,
// enum variants, parameters, destructuring) are not found. Use a real parser (tree-sitter) if that hurts.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lang {
    Rust,
    Python,
    Js,
}

impl Lang {
    pub fn of(extension: &str) -> Option<Lang> {
        match extension {
            "rs" => Some(Lang::Rust),
            "py" => Some(Lang::Python),
            "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" => Some(Lang::Js),
            _ => None,
        }
    }

    fn is_word(self, c: char) -> bool {
        c.is_alphanumeric() || c == '_' || (c == '$' && self == Lang::Js)
    }
}

struct Scanner {
    lang: Lang,
    src: Vec<char>,
    out: Vec<char>,
    at: usize,
}

impl Scanner {
    fn peek(&self, ahead: usize) -> char {
        self.src.get(self.at + ahead).copied().unwrap_or('\0')
    }

    /// Replaces everything from `from` up to the cursor with spaces, keeping line breaks.
    fn blank(&mut self, from: usize) {
        // Skipping an escape or a closing quote can pass the end of unfinished input.
        self.at = self.at.min(self.src.len());
        let from = from.min(self.at);
        for c in &mut self.out[from..self.at] {
            if *c != '\n' {
                *c = ' ';
            }
        }
    }

    /// Reads code to the end of the text, or to the `}` that closes an interpolation.
    fn code(&mut self, interpolation: bool) {
        let mut depth = 0usize;
        // The last token, to tell a JS regex literal from a division.
        let mut last = String::new();
        while self.at < self.src.len() {
            let (c, next, from) = (self.peek(0), self.peek(1), self.at);
            let line_comment = match self.lang {
                Lang::Python => c == '#' && !interpolation, // `{n:#x}` is a format spec
                _ => c == '/' && next == '/',
            };
            if line_comment {
                while self.at < self.src.len() && self.peek(0) != '\n' {
                    self.at += 1;
                }
                self.blank(from);
            } else if self.lang != Lang::Python && c == '/' && next == '*' {
                self.block_comment();
                self.blank(from);
            } else if self.lang.is_word(c) {
                while self.lang.is_word(self.peek(0)) {
                    self.at += 1;
                }
                last = self.src[from..self.at].iter().collect();
                self.prefixed_string(&last);
            } else if c == '"' || (c == '\'' && self.lang != Lang::Rust) || (c == '`' && self.lang == Lang::Js) {
                self.string(c, false, false);
                last = "\"".into();
            } else if c == '\'' {
                self.char_or_lifetime();
                last = "\"".into();
            } else if c == '/' && next != '>' && self.lang == Lang::Js && regex_may_follow(&last) && self.regex() {
                self.blank(from);
                last = "\"".into();
            } else {
                if c == '{' {
                    depth += 1;
                } else if c == '}' {
                    if interpolation && depth == 0 {
                        return;
                    }
                    depth = depth.saturating_sub(1);
                }
                self.at += 1;
                if !c.is_whitespace() {
                    last = c.to_string();
                }
            }
        }
    }

    /// Rust block comments nest; JavaScript ones do not.
    fn block_comment(&mut self) {
        let mut depth = 0;
        while self.at < self.src.len() {
            match (self.peek(0), self.peek(1)) {
                ('/', '*') if depth == 0 || self.lang == Lang::Rust => {
                    depth += 1;
                    self.at += 2;
                }
                ('*', '/') => {
                    depth -= 1;
                    self.at += 2;
                    if depth == 0 {
                        return;
                    }
                }
                _ => self.at += 1,
            }
        }
    }

    /// Called after a word: Rust `r"…"`, `r#"…"#` and Python `r'…'`, `f"…"` are strings, not code.
    fn prefixed_string(&mut self, word: &str) {
        let quote = self.peek(0);
        match self.lang {
            Lang::Rust if matches!(word, "r" | "br" | "cr") => {
                let mut hashes = 0;
                while self.peek(hashes) == '#' {
                    hashes += 1;
                }
                if self.peek(hashes) != '"' {
                    return; // a raw identifier such as r#type
                }
                self.at += hashes + 1;
                let from = self.at;
                while self.at < self.src.len() && !(self.peek(0) == '"' && (1..=hashes).all(|i| self.peek(i) == '#')) {
                    self.at += 1;
                }
                self.blank(from);
                self.at += hashes + 1;
            }
            Lang::Python if (quote == '"' || quote == '\'') && word.len() <= 2 => {
                let prefix = word.to_ascii_lowercase();
                if prefix.chars().all(|c| "rbuf".contains(c)) {
                    self.string(quote, prefix.contains('f'), prefix.contains('r'));
                }
            }
            _ => {}
        }
    }

    /// A quoted string starting at the cursor. Interpolated expressions stay readable as code.
    fn string(&mut self, quote: char, f_string: bool, raw: bool) {
        let triple = self.lang == Lang::Python && self.peek(1) == quote && self.peek(2) == quote;
        let width = if triple { 3 } else { 1 };
        // An unclosed quote stops at the line end, so JSX text like `Don't` hides one line at most.
        let one_line = !triple && (self.lang == Lang::Python || (self.lang == Lang::Js && quote != '`'));
        self.at += width;
        let mut from = self.at;
        while self.at < self.src.len() {
            let c = self.peek(0);
            if c == '\\' {
                // In a raw string the backslash is text, but it still keeps a quote from closing.
                self.at += if !raw || self.peek(1) == quote || self.peek(1) == '\\' { 2 } else { 1 };
            } else if (c == quote && (!triple || (self.peek(1) == quote && self.peek(2) == quote))) || (c == '\n' && one_line) {
                break;
            } else if f_string && (c == '{' || c == '}') && self.peek(1) == c {
                self.at += 2;
            } else if (f_string && c == '{') || (quote == '`' && c == '$' && self.peek(1) == '{') {
                self.at += if c == '$' { 2 } else { 1 };
                self.blank(from);
                self.code(true);
                self.at += 1;
                from = self.at;
            } else {
                self.at += 1;
            }
        }
        self.blank(from);
        if self.peek(0) != '\n' {
            self.at += width;
        }
    }

    /// Rust `'x'` and `'\n'` are literals; `'a` is a lifetime. Both are blanked.
    fn char_or_lifetime(&mut self) {
        self.at += 1;
        let from = self.at;
        if self.peek(0) == '\\' {
            self.at += 2;
            while self.at < self.src.len() && !matches!(self.peek(0), '\'' | '\n') {
                self.at += 1;
            }
            self.blank(from);
            self.at += 1;
        } else if self.peek(1) == '\'' {
            self.at += 1;
            self.blank(from);
            self.at += 1;
        } else {
            while self.lang.is_word(self.peek(0)) {
                self.at += 1;
            }
            self.blank(from);
        }
    }

    /// Moves past a regex literal. False, without moving, when it does not close on this line.
    fn regex(&mut self) -> bool {
        let mut end = self.at + 1;
        let mut class = false;
        while let Some(&c) = self.src.get(end) {
            match c {
                '\n' => return false,
                '\\' => end += 1,
                '[' => class = true,
                ']' => class = false,
                '/' if !class => {
                    self.at = end + 1;
                    return true;
                }
                _ => {}
            }
            end += 1;
        }
        false
    }
}

/// `<` is left out so that a JSX closing tag is not read as a regex.
fn regex_may_follow(last: &str) -> bool {
    matches!(
        last,
        "" | "(" | "," | "=" | ":" | "[" | "!" | "&" | "|" | "?" | "{" | "}" | ";" | "+" | "-" | "*" | "%" | ">" | "~" | "^"
            | "return" | "typeof" | "case" | "in" | "of" | "delete" | "void" | "throw" | "new" | "else" | "do" | "yield" | "await"
    )
}

/// The text with comments and string contents turned into spaces; line numbers do not change.
fn blanked(text: &str, lang: Lang) -> String {
    let src: Vec<char> = text.chars().collect();
    let mut scanner = Scanner { lang, out: src.clone(), src, at: 0 };
    scanner.code(false);
    scanner.out.into_iter().collect()
}

struct Token<'a> {
    text: &'a str,
    line: usize,
    first_column: bool,
}

fn tokens(code: &str, lang: Lang) -> Vec<Token<'_>> {
    let mut out = Vec::new();
    for (number, line) in code.split('\n').enumerate() {
        let mut chars = line.char_indices().peekable();
        while let Some((start, c)) = chars.next() {
            if c.is_whitespace() {
                continue;
            }
            let mut end = start + c.len_utf8();
            if lang.is_word(c) {
                while let Some(&(i, c)) = chars.peek().filter(|(_, c)| lang.is_word(*c)) {
                    end = i + c.len_utf8();
                    chars.next();
                }
            }
            out.push(Token { text: &line[start..end], line: number + 1, first_column: start == 0 });
        }
    }
    out
}

/// False for a pattern such as `let Some(v)` or `let Foo { a }`, where the name is a type, not a new binding.
fn binds(next: &str, after: &str) -> bool {
    matches!(next, "=" | ";") || (next == ":" && after != ":")
}

fn defines(tokens: &[Token], i: usize, lang: Lang) -> bool {
    let back = |n: usize| i.checked_sub(n).map_or("", |j| tokens[j].text);
    let ahead = |n: usize| tokens.get(i + n).map_or("", |t| t.text);
    match lang {
        Lang::Rust => match back(1) {
            "fn" | "struct" | "enum" | "union" | "trait" | "type" | "static" | "mod" => true,
            "let" => binds(ahead(1), ahead(2)),
            "const" => back(2) != "*", // `*const T` is a pointer type
            "mut" => back(2) == "static" || (back(2) == "let" && binds(ahead(1), ahead(2))),
            "!" => back(2) == "macro_rules",
            _ => false,
        },
        Lang::Python => {
            matches!(back(1), "def" | "class")
                // A module-level constant or variable.
                || (tokens[i].first_column
                    && ((ahead(1) == "=" && ahead(2) != "=")
                        || (ahead(1) == ":" && !matches!(tokens[i].text, "else" | "try" | "finally" | "except" | "lambda"))))
        }
        Lang::Js => match back(1) {
            "function" | "class" | "const" | "let" | "var" | "interface" | "enum" | "namespace" => true,
            "type" => back(2) != "import" && matches!(ahead(1), "=" | "<"),
            "*" => back(2) == "function",
            _ => false,
        },
    }
}

/// The 1-based lines, each once and in order, where `name` is used as code; with `definition`, where it is defined.
pub fn lines(text: &str, lang: Lang, name: &str, definition: bool) -> Vec<usize> {
    let code = blanked(text, lang);
    let tokens = tokens(&code, lang);
    let mut out: Vec<usize> = (0..tokens.len())
        .filter(|&i| tokens[i].text == name && (!definition || defines(&tokens, i, lang)))
        .map(|i| tokens[i].line)
        .collect();
    out.dedup();
    out
}

const MAX_HITS: usize = 50;
/// Keeps the result, notices included, under the run kernel's observation cap of 4000.
const MAX_HIT_BYTES: usize = 3600;
const MAX_HIT_CHARS: usize = 200;

/// The result of one search: feed it each source file, then `finish`.
pub struct Report {
    max_hits: usize,
    hits: Vec<String>,
    bytes: usize,
    cut: bool,
    unknown: usize,
}

impl Report {
    /// At most `max_hits` results, and never more than 50.
    pub fn new(max_hits: usize) -> Report {
        Report { max_hits: max_hits.min(MAX_HITS), hits: Vec::new(), bytes: 0, cut: false, unknown: 0 }
    }

    /// The caller has already applied the path, secret and size rules to `text`.
    pub fn add(&mut self, path: &str, text: &str, name: &str, definition: bool) {
        let extension = std::path::Path::new(path).extension().and_then(|e| e.to_str()).unwrap_or("");
        let Some(lang) = Lang::of(extension) else {
            self.unknown += 1;
            return;
        };
        if self.cut {
            return;
        }
        let source: Vec<&str> = text.split('\n').collect();
        for number in lines(text, lang, name, definition) {
            let shown: String = source[number - 1].trim().chars().take(MAX_HIT_CHARS).collect();
            let hit = format!("{path}:{number}: {shown}");
            self.bytes += hit.len() + 1;
            if self.hits.len() == self.max_hits || self.bytes > MAX_HIT_BYTES {
                self.cut = true;
                return;
            }
            self.hits.push(hit);
        }
    }

    pub fn truncated(&self) -> bool {
        self.cut
    }

    pub fn relationships(&mut self, path: &str, text: &str, name: &str, calls_only: bool) {
        let Some(lang) = std::path::Path::new(path).extension().and_then(|e| e.to_str()).and_then(Lang::of) else {
            self.unknown += 1;
            return;
        };
        if self.cut || !text.contains(name) { return; }
        let code = blanked(text, lang);
        let items = tokens(&code, lang);
        let test = path.split(['/', '.', '_', '-']).any(|part| matches!(part, "test" | "tests" | "spec"));
        let mut hits = items.iter().enumerate().filter(|(_, t)| t.text == name).peekable();
        let mut source = text.lines().enumerate();
        // Group by line before applying the result cap. A reference can precede a call on the same line.
        while let Some(&(_, first)) = hits.peek() {
            let number = first.line;
            let mut kinds = Vec::new();
            while let Some((i, _)) = hits.next_if(|(_, t)| t.line == number) {
                let next = |n: usize| items.get(i + n).map(|t| t.text);
                let kind = if defines(&items, i, lang) {
                    "definition"
                } else if next(1) == Some("(")
                    || (lang == Lang::Js && next(1) == Some("?") && next(2) == Some(".") && next(3) == Some("(")) {
                    "possible call"
                } else {
                    "reference"
                };
                if (!calls_only || kind == "possible call") && !kinds.contains(&kind) {
                    kinds.push(kind);
                }
            }
            if kinds.is_empty() { continue; }
            let Some((_, line)) = source.find(|(n, _)| *n + 1 == number) else { break };
            let label = if test { "test " } else { "" };
            let shown: String = line.trim().chars().take(MAX_HIT_CHARS).collect();
            let hit = format!("{path}:{number}: [{label}{}] {shown}", kinds.join(", "));
            self.bytes += hit.len() + 1;
            if self.hits.len() == self.max_hits || self.bytes > MAX_HIT_BYTES {
                self.cut = true;
                break;
            }
            self.hits.push(hit);
        }
    }

    pub fn finish(mut self) -> String {
        if self.hits.is_empty() {
            self.hits.push("no matches".into());
        }
        if self.cut {
            self.hits.push("[more matches omitted]".into());
        }
        if self.unknown > 0 {
            self.hits.push(format!("[{} files in languages without a scanner not searched; use grep]", self.unknown));
        }
        self.hits.join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // Every line that truly defines or uses `area` is marked DEF or USE by hand in a trailing comment;
    // every other mention of it is a trap.
    const RUST: &str = r##"// area in a comment: fn area
/* outer /* nested area */ still area */
pub fn area(w: u32) -> u32 { w } // DEF
const S: &str = "area \" fn area";
const R: &str = r#"quote " area"#;
const B: &[u8] = br"area\";
const M: &str = "first
fn area second";
struct Wrap<'area>(&'area str);
fn main() {
    let q = '"'; let n = '\''; let a = area(1); // USE
    assert_eq!(area(2), 2); // USE
    let areas = area_of + my_area;
    let f = area; // USE
}
"##;
    const PYTHON: &str = r##"# area in a comment: def area
def area(w):  # DEF
    """Docstring: area
    def area
    """
    return w
s = 'area \' area'
t = r"area\"area"
u = f"area {{area}} {area(1)}"  # USE
v = f'''
total: {area(2)}
'''  # USE-ABOVE
areas = area_of = 1
print(area(3))  # USE
"##;
    const JS: &str = r##"// area in a comment: function area
/* function area */
export function area(w) { return w; } // DEF
const s = "area" + 'function area';
const re = /["']area/g; const x = area(1); // USE
const half = 4 / 2; const y = area(2) / 2; // USE
const t = `area ${ {k: area(3)}.k } area`; // USE
const u = `line
area ${`inner area ${area(4)}`}`; // USE
const jsx = <p>Don't</p>;
const $area = area$ + areas;
export default area; // USE
"##;

    fn marked(text: &str, mark: &str) -> Vec<usize> {
        let mut out = Vec::new();
        for (i, line) in text.lines().enumerate() {
            if line.ends_with(&format!("{mark}-ABOVE")) {
                out.push(i); // the use is on the line before the marker
            } else if line.ends_with(mark) {
                out.push(i + 1);
            }
        }
        out
    }

    const FIXTURE: [(Lang, &str); 3] = [(Lang::Rust, RUST), (Lang::Python, PYTHON), (Lang::Js, JS)];

    #[test]
    fn caller_filter_runs_before_limits_and_keeps_mixed_lines() {
        let mut report = Report::new(1);
        report.relationships("a.py", "def run(): pass\ncallback = run", "run", true);
        report.relationships("b.ts", "const saved = run; run?.();\nrun()", "run", true);
        let out = report.finish();
        assert!(out.starts_with("b.ts:1: [possible call]"), "{out}");
        assert!(out.contains("more matches omitted"));
        let mut report = Report::new(2);
        report.relationships("a.rs", "fn run() { run(); }", "run", false);
        assert!(report.finish().contains("[definition, possible call]"));
    }

    #[test]
    fn relationships_label_real_calls_and_skip_non_code() {
        let mut report = Report::new(10);
        report.relationships("src/a.rs", "fn alpha() {}", "alpha", false);
        report.relationships("tests/b.rs", "// alpha()\nfn exercise() { alpha(); }", "alpha", false);
        let result = report.finish();
        assert!(result.contains("src/a.rs:1: [definition]"));
        assert!(result.contains("tests/b.rs:2: [test possible call]"));
        assert!(!result.contains("tests/b.rs:1:"));
    }

    #[test]
    fn definitions_and_uses_in_three_languages_skip_comments_and_strings() {
        let (mut tp, mut fp, mut missed) = (0, 0, 0);
        for (lang, text) in FIXTURE {
            let def = marked(text, "DEF");
            let mut used = [marked(text, "USE"), def.clone()].concat();
            used.sort();
            assert_eq!(def.len(), 1);
            for (definition, want) in [(true, &def), (false, &used)] {
                let got = lines(text, lang, "area", definition);
                tp += got.iter().filter(|l| want.contains(l)).count();
                fp += got.iter().filter(|l| !want.contains(l)).count();
                missed += want.iter().filter(|l| !got.contains(l)).count();
                assert_eq!(&got, want, "{lang:?} definition={definition}");
            }
        }
        println!("fixture: {tp} true positives, {fp} false positives, {missed} missed");
    }

    #[test]
    fn definition_keywords_are_per_language() {
        let found = |text, lang| !lines(text, lang, "X", true).is_empty();
        for text in ["struct X;", "enum X {}", "trait X {}", "const X: u8 = 1;", "const fn X() {}", "static mut X: u8 = 0;", "macro_rules! X {}"] {
            assert!(found(text, Lang::Rust), "{text}");
        }
        for text in ["let p: *const X;", "impl X {}", "let y = X;", "fn f<'X>() {}"] {
            assert!(!found(text, Lang::Rust), "{text}");
        }
        for text in ["class X:", "async def X():", "X = 1", "X: int = 1"] {
            assert!(found(text, Lang::Python), "{text}");
        }
        for text in ["X == 1", "    X = 1", "f(X=1)", "import X"] {
            assert!(!found(text, Lang::Python), "{text}");
        }
        for text in ["class X {}", "function* X() {}", "const X = 1", "interface X {}", "type X = y", "enum X {}"] {
            assert!(found(text, Lang::Js), "{text}");
        }
        for text in ["import type X from 'y'", "a * X", "new X()"] {
            assert!(!found(text, Lang::Js), "{text}");
        }
    }

    #[test]
    fn report_caps_results_and_counts_files_the_scanner_does_not_know() {
        let skipped = "[1 files in languages without a scanner not searched; use grep]";
        let many = "n = 0\n".to_string() + &"print(n)\n".repeat(60);
        let mut report = Report::new(usize::MAX);
        report.add("a.py", &many, "n", false);
        report.add("b.go", "func n() {}", "n", false);
        let out = report.finish();
        let shown: Vec<&str> = out.lines().collect();
        assert_eq!(shown.len(), 52, "{out}");
        assert_eq!(shown[49..], ["a.py:50: print(n)", "[more matches omitted]", skipped]);

        let mut report = Report::new(usize::MAX);
        report.add("a.py", &"n()\n".repeat(50), "n", false);
        assert!(!report.finish().contains("omitted"), "exactly 50 is not cut");

        let mut report = Report::new(usize::MAX);
        report.add("a.py", &format!("n = '{}'\n", "x".repeat(300)).repeat(40), "n", false);
        let out = report.finish();
        assert!(out.len() < 4000 && out.ends_with("[more matches omitted]"), "{}", out.len());

        let mut report = Report::new(usize::MAX);
        report.add("b.go", "n", "n", true);
        assert_eq!(report.finish(), format!("no matches\n{skipped}"));
    }

    #[test]
    fn patterns_jsx_and_format_specs_do_not_mislead() {
        for text in ["if let X(v) = o {}", "let X { a } = x;", "let X::Y = z;", "let mut X(v) = o;"] {
            assert!(lines(text, Lang::Rust, "X", true).is_empty(), "{text}");
        }
        for text in ["let X = 1;", "let mut X: u8;", "let X;"] {
            assert_eq!(lines(text, Lang::Rust, "X", true), [1], "{text}");
        }
        assert_eq!(lines("<A b={x} /><B c={area(1)} />", Lang::Js, "area", false), [1]);
        assert_eq!(lines(r#"f"{n:#x} {area(1)}""#, Lang::Python, "area", false), [1]);
    }

    #[test]
    fn unfinished_input_does_not_panic() {
        for (lang, _) in FIXTURE {
            for text in ["\"a\\", "'", "'\\", "/* a", "r#\"a", "f'{a", "`${a", "\"\"\"a", "/[", "é 'é' \"é"] {
                lines(text, lang, "a", false);
            }
        }
    }
}
