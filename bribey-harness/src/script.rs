//! Splits a shell script into the commands it would run, so the gate can judge each one. Anything this does not
//! understand is `None`, which the gate asks about.

pub(crate) struct Cmd {
    /// As written, for rules: a redirect or substitution in it keeps allow rules off.
    pub text: String,
    /// Unquoted words from the command's name on, for deny rules and the confirm list.
    pub words: Vec<String>,
}

pub(crate) fn commands(script: &str) -> Option<Vec<Cmd>> {
    let chars: Vec<char> = script.chars().collect();
    let mut out = Vec::new();
    parse(&chars, &mut 0, None, 0, &mut out)?;
    Some(out)
}

const KEYWORDS: [&str; 25] = [
    "if", "then", "else", "elif", "fi", "for", "while", "until", "do", "done", "case", "esac", "function", "select", "eval", "source", ".", "exec",
    "alias", "trap", "coproc", "time", "command", "builtin", "enable",
];

fn assignment(word: &str) -> bool {
    word.split_once('=').is_some_and(|(name, _)| {
        let name = name.trim_end_matches('+');
        name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_') && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    })
}

fn push(chars: &[char], from: usize, to: usize, words: &mut Vec<String>, out: &mut Vec<Cmd>) -> Option<()> {
    let words = std::mem::take(words);
    if words.is_empty() {
        return Some(());
    }
    let start = words.iter().position(|w| !assignment(w)).unwrap_or(0);
    let name = words[start].as_str();
    // A name made at run time could be anything.
    let made = name.contains(['$', '`', '*', '?', '[', '{', '}']) && name != "[" && name != "[[";
    if !assignment(name) && (made || name == "!" || KEYWORDS.contains(&name)) {
        return None;
    }
    out.push(Cmd { text: chars[from..to].iter().collect::<String>().trim().to_string(), words: words[start..].to_vec() });
    Some(())
}

/// Reads from `at` up to `close` (or the end), adding every command found, nested ones first.
fn parse(chars: &[char], at: &mut usize, close: Option<char>, depth: u8, out: &mut Vec<Cmd>) -> Option<()> {
    if depth > 8 {
        return None;
    }
    let (mut words, mut word, mut open, mut from, mut quoted) = (Vec::new(), String::new(), false, *at, false);
    // The next word is a redirect's file, not part of the command.
    let mut target = false;
    macro_rules! end_word {
        () => {
            if std::mem::take(&mut open) {
                let word = std::mem::take(&mut word);
                if !std::mem::take(&mut target) {
                    words.push(word);
                }
            }
        };
    }
    // A `$(…)` or backtick, with `at` just past its opening mark.
    macro_rules! nested {
        (')') => {{
            parse(chars, at, Some(')'), depth + 1, out)?;
            word.push_str("$()");
            open = true;
        }};
        // Bash ends a backtick at the next one and then reads the inside; a backslash in it is not followed.
        ('`') => {{
            let end = *at + chars.get(*at..)?.iter().position(|c| *c == '`')?;
            if chars[*at..end].contains(&'\\') {
                return None;
            }
            parse(&chars[*at..end], &mut 0, None, depth + 1, out)?;
            *at = end + 1;
            word.push_str("$()");
            open = true;
        }};
    }
    while *at < chars.len() {
        let c = chars[*at];
        let next = chars.get(*at + 1).copied();
        *at += 1;
        if quoted {
            match c {
                '"' => quoted = false,
                '\\' => {
                    if next != Some('\n') {
                        word.extend(next);
                    }
                    *at += 1;
                }
                '$' if next == Some('(') => {
                    if chars.get(*at + 1) == Some(&'(') {
                        return None;
                    }
                    *at += 1;
                    nested!(')');
                }
                '`' => nested!('`'),
                _ => word.push(c),
            }
            continue;
        }
        if close == Some(c) {
            end_word!();
            return push(chars, from, *at - 1, &mut words, out);
        }
        match c {
            '\'' => {
                let end = *at + chars.get(*at..)?.iter().position(|c| *c == '\'')?;
                word.extend(&chars[*at..end]);
                (*at, open) = (end + 1, true);
            }
            '"' => (quoted, open) = (true, true),
            '\\' => {
                if next != Some('\n') {
                    word.extend(next);
                    open = true;
                }
                *at += 1;
            }
            '$' => match next {
                Some('(') if chars.get(*at + 1) != Some(&'(') => {
                    *at += 1;
                    nested!(')');
                }
                Some('(' | '\'' | '[') => return None,
                Some('{') => {
                    let end = *at + chars[*at..].iter().position(|c| *c == '}')?;
                    // A substitution hidden in `${…}` is not read.
                    if chars[*at..end].iter().any(|c| matches!(c, '(' | '`')) {
                        return None;
                    }
                    word.push('$');
                    word.extend(&chars[*at..=end]);
                    (*at, open) = (end + 1, true);
                }
                _ => {
                    word.push('$');
                    open = true;
                }
            },
            '`' => nested!('`'),
            ' ' | '\t' => end_word!(),
            '<' | '>' => {
                // Here-documents and process substitution are not read.
                if next == Some('(') || (c == '<' && next == Some('<')) {
                    return None;
                }
                // `2>file`: the number belongs to the redirect.
                if open && word.bytes().all(|b| b.is_ascii_digit()) {
                    (word, open) = (String::new(), false);
                }
                end_word!();
                if matches!(next, Some('&' | '|' | '>')) {
                    *at += 1;
                }
                target = true;
            }
            '&' if next == Some('>') => {
                end_word!();
                *at += 1;
                if chars.get(*at) == Some(&'>') {
                    *at += 1;
                }
                target = true;
            }
            ';' | '\n' | '&' | '|' => {
                end_word!();
                push(chars, from, *at - 1, &mut words, out)?;
                from = *at;
            }
            '#' if !open => {
                while *at < chars.len() && chars[*at] != '\n' {
                    *at += 1;
                }
            }
            '(' if words.is_empty() && !open => {
                parse(chars, at, Some(')'), depth + 1, out)?;
                from = *at;
            }
            '(' | ')' => return None,
            _ => {
                word.push(c);
                open = true;
            }
        }
    }
    if quoted || close.is_some() {
        return None;
    }
    end_word!();
    push(chars, from, chars.len(), &mut words, out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(script: &str) -> Option<Vec<String>> {
        commands(script).map(|list| list.iter().map(|c| c.words.join(" ")).collect())
    }

    #[test]
    fn every_command_in_a_script_is_found_or_the_script_is_not_understood() {
        let all = |s: &str, want: &[&str]| assert_eq!(names(s).unwrap_or_default(), want, "{s}");
        all("git status && ls -l; ls | wc -l || true &", &["git status", "ls -l", "ls", "wc -l", "true"]);
        all("echo \"$(make a)\" `id -u`", &["make a", "id -u", "echo $() $()"]);
        all("(cd src; make) > log 2>&1\nm''a\\ke -x", &["cd src", "make", "make -x"]);
        all(">f make deploy; 2>/dev/null make deploy; &>>f ls", &["make deploy", "make deploy", "ls"]);
        all("echo `echo x` \"a\\\nb\"", &["echo x", "echo $() ab"]);
        for unknown in [">f $X", "echo `echo \\`ls\\``"] {
            assert!(names(unknown).is_none(), "{unknown}");
        }
        all("A=1 \\ls f # ; not run", &["ls f"]);
        all("echo 'a;b' \"c|d\" $HOME ${X} *.rs", &["echo a;b c|d $HOME ${X} *.rs"]);
        for unknown in ["$cmd x", "r* x", "eval \"ls x\"", "cat <<EOF\nls\nEOF", "diff <(ls) x", "echo 'open", "echo $(ls", "if true; then ls; fi", "f() { ls; }", "echo $((1+2))", "{ ls; }"] {
            assert!(names(unknown).is_none(), "{unknown}");
        }
    }
}
