//! `/copy`: the transcript as plain text, sent to the terminal's clipboard with OSC 52.

pub(crate) const CAP: usize = 1 << 20;

pub(crate) struct Copied {
    pub(crate) text: String,
    /// Messages with at least some text left after the cap.
    pub(crate) messages: usize,
    pub(crate) cut: bool,
}

/// `(speaker, text)` pairs as `Speaker: text`, a blank line apart. Over `CAP` bytes the oldest text is dropped.
pub(crate) fn transcript<'a>(messages: impl Iterator<Item = (&'a str, &'a str)>) -> Copied {
    let (mut text, mut ends) = (String::new(), Vec::new());
    for (speaker, body) in messages {
        if !text.is_empty() {
            text.push_str("\n\n");
        }
        text += &format!("{speaker}: {}", plain(body));
        ends.push(text.len());
    }
    let mut from = text.len().saturating_sub(CAP);
    while !text.is_char_boundary(from) {
        from += 1;
    }
    text.drain(..from);
    Copied { text, messages: ends.iter().filter(|end| **end > from).count(), cut: from > 0 }
}

/// Drops terminal escape sequences and every control character except newline and tab.
fn plain(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        match c {
            '\u{1b}' => match chars.next() {
                // CSI ends at its final byte; OSC at BEL or ESC \.
                Some('[') => _ = chars.find(|c| ('@'..='~').contains(c)),
                Some(']') if chars.find(|c| matches!(c, '\u{7}' | '\u{1b}' | '\n')) == Some('\u{1b}') => {
                    chars.next();
                }
                _ => {}
            },
            '\n' | '\t' => out.push(c),
            c if !c.is_control() => out.push(c),
            _ => {}
        }
    }
    out
}

/// The sequence that asks the terminal to put `text` on the system clipboard.
pub(crate) fn osc52(text: &str) -> String {
    format!("\u{1b}]52;c;{}\u{7}", base64(text.as_bytes()))
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let mut b = [0; 4];
        b[1..=chunk.len()].copy_from_slice(chunk);
        let n = u32::from_be_bytes(b);
        for i in 0..4 {
            out.push(if i <= chunk.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_matches_known_vectors() {
        // RFC 4648 section 10.
        for (plain, coded) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("foob", "Zm9vYg=="), ("fooba", "Zm9vYmE="), ("foobar", "Zm9vYmFy")] {
            assert_eq!(base64(plain.as_bytes()), coded);
        }
        assert_eq!(base64(&[0xfb, 0xff, 0xfe]), "+//+");
        assert_eq!(osc52("foo"), "\u{1b}]52;c;Zm9v\u{7}");
    }

    #[test]
    fn messages_have_speakers_and_no_escapes() {
        let c = transcript([("You", "hi\r\nthere"), ("claude", "\u{1b}[1;31mred\u{1b}[0m \u{1b}]8;;u\u{1b}\\x\u{7}")].into_iter());
        assert_eq!(c.text, "You: hi\nthere\n\nclaude: red x");
        assert_eq!((c.messages, c.cut), (2, false));
    }

    #[test]
    fn cap_keeps_the_newest_text_on_a_char_boundary() {
        let big = "é".repeat(CAP);
        let c = transcript([("You", "old"), ("You", big.as_str()), ("Bribey", "new")].into_iter());
        assert!(c.cut && c.text.len() <= CAP && c.text.len() >= CAP - 1);
        assert!(c.text.ends_with("é\n\nBribey: new"));
        assert_eq!(c.messages, 2);
    }
}
