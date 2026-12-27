//! Fields (`0x13 instruction 0x14 result 0x15`): instruction parsing and classification, and the
//! small text helpers the field and symbol handling needs.

use crate::assets::is_unsafe_link;

/// What a field instruction turns into.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum FieldKind {
    /// `HYPERLINK "url"`: the result becomes the link text.
    Hyperlink(String),
    /// `HYPERLINK \l "bookmark"` (or with no target or one that runs script): the result is kept
    /// as plain text.
    InternalLink,
    /// TOC, PAGEREF, PAGE, XE, ...: the result is dropped.
    Suppressed,
    /// Any other field: the result text is kept.
    Plain,
}

/// Splits a field instruction into its words; `true` marks a word in double quotes, inside which
/// a backslash escapes a backslash or a quote (ECMA-376 part 1, 17.16.1).
fn tokenize(s: &str) -> Vec<(String, bool)> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut in_quotes = false;
    let mut have = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                in_quotes = !in_quotes;
                quoted |= !have;
                have = true;
            }
            c if c.is_whitespace() && !in_quotes => {
                if have {
                    out.push((std::mem::take(&mut cur), std::mem::take(&mut quoted)));
                    have = false;
                }
            }
            c => {
                let escaped = chars.next_if(|n| in_quotes && c == '\\' && matches!(n, '\\' | '"'));
                cur.push(escaped.unwrap_or(c));
                have = true;
            }
        }
    }
    if have {
        out.push((cur, quoted));
    }
    out
}

/// The target of a `HYPERLINK` field.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Hyperlink {
    /// Address of the document; empty for a place in the document itself.
    pub url: String,
    /// `\l`: bookmark inside the target.
    pub anchor: Option<String>,
}

impl Hyperlink {
    /// The address with the bookmark as its fragment; `None` for a place in the document itself.
    pub(crate) fn external(&self) -> Option<String> {
        if self.url.is_empty() {
            return None;
        }
        Some(match &self.anchor {
            Some(anchor) if !self.url.contains('#') => format!("{}#{anchor}", self.url),
            _ => self.url.clone(),
        })
    }
}

/// Parses `HYPERLINK "url" \l "bookmark" \o "tip"` (ECMA-376 part 1, 17.16.5.25); `None` for the
/// instruction of any other field.
pub(crate) fn hyperlink(instr: &str) -> Option<Hyperlink> {
    let mut tokens = tokenize(instr).into_iter();
    tokens
        .next()
        .filter(|(keyword, _)| keyword.eq_ignore_ascii_case("HYPERLINK"))?;
    let mut link = Hyperlink::default();
    while let Some((text, quoted)) = tokens.next() {
        let switch = text.strip_prefix('\\').filter(|_| !quoted);
        match switch.map(str::to_ascii_lowercase).as_deref() {
            Some("l") => link.anchor = tokens.next().map(|(anchor, _)| anchor),
            // the screen tip and the target frame; the other switches take no argument
            Some("o" | "t") => {
                tokens.next();
            }
            None if link.url.is_empty() => link.url = text,
            _ => {}
        }
    }
    Some(link)
}

pub(super) fn classify(instr: &str) -> FieldKind {
    if let Some(link) = hyperlink(instr) {
        return match link.external() {
            Some(url) if !is_unsafe_link(&url) => FieldKind::Hyperlink(clean_url(&url)),
            _ => FieldKind::InternalLink,
        };
    }
    let keyword = tokenize(instr)
        .first()
        .map(|(keyword, _)| keyword.to_ascii_uppercase())
        .unwrap_or_default();
    match keyword.as_str() {
        "TOC" | "TOA" | "XE" | "TC" | "TA" | "INDEX" | "PAGEREF" | "PAGE" | "NUMPAGES"
        | "SECTIONPAGES" => FieldKind::Suppressed,
        _ => FieldKind::Plain,
    }
}

/// Makes a URL safe inside a Markdown inline link destination.
pub(super) fn clean_url(u: &str) -> String {
    let mut o = String::with_capacity(u.len());
    for c in u.trim().chars() {
        match c {
            ' ' => o.push_str("%20"),
            '(' => o.push_str("%28"),
            ')' => o.push_str("%29"),
            '<' => o.push_str("%3C"),
            '>' => o.push_str("%3E"),
            c if (c as u32) < 0x20 => {}
            c => o.push(c),
        }
    }
    o
}

/// Maps the private-use code points of the Symbol/Wingdings bullets to Unicode.
pub(super) fn symbol_to_unicode(c: u16) -> u16 {
    match c {
        0xF0B7 | 0x00B7 => 0x2022,
        0xF0A7 => 0x25AA,
        0xF0D8 => 0x27A2,
        0xF076 => 0x2756,
        0xF0FC => 0x2713,
        _ => c,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_with_quotes() {
        let want = |words: &[(&str, bool)]| -> Vec<(String, bool)> {
            words.iter().map(|&(w, q)| (w.to_string(), q)).collect()
        };
        assert_eq!(
            tokenize(r#" HYPERLINK  "http://a b/" \t "x y" "" "#),
            want(&[
                ("HYPERLINK", false),
                ("http://a b/", true),
                ("\\t", false),
                ("x y", true),
                ("", true)
            ])
        );
        assert!(tokenize("   ").is_empty());
        assert_eq!(tokenize("a\tb"), want(&[("a", false), ("b", false)]));
        // backslashes and quotes are escaped inside quotes, and only there
        assert_eq!(
            tokenize(r#""\\srv\a b" "say \"x\"" "C:\d" \\e"#),
            want(&[
                (r"\srv\a b", true),
                (r#"say "x""#, true),
                (r"C:\d", true),
                (r"\\e", false)
            ])
        );
    }

    #[test]
    fn classifies_instructions() {
        let cases: [(&str, FieldKind); 19] = [
            ("HYPERLINK \"JavaScript:alert(1)\"", FieldKind::InternalLink),
            // a switch without an argument, and a second target that is ignored
            (
                "HYPERLINK \\h \"http://x.org\" \"http://y.org\"",
                FieldKind::Hyperlink("http://x.org".into()),
            ),
            (
                " HYPERLINK \"http://example.com/a b\" ",
                FieldKind::Hyperlink("http://example.com/a%20b".into()),
            ),
            (
                "hyperlink http://x.org/(1)",
                FieldKind::Hyperlink("http://x.org/%281%29".into()),
            ),
            ("HYPERLINK \\l \"bm\"", FieldKind::InternalLink),
            (
                "HYPERLINK \"http://x.org\" \\l \"bm\" \\t \"_blank\"",
                FieldKind::Hyperlink("http://x.org#bm".into()),
            ),
            (
                "HYPERLINK \"http://x.org#a\" \\l \"bm\"",
                FieldKind::Hyperlink("http://x.org#a".into()),
            ),
            (
                "HYPERLINK \"\\\\\\\\srv\\\\a.doc\"",
                FieldKind::Hyperlink("\\\\srv\\a.doc".into()),
            ),
            ("HYPERLINK \\l", FieldKind::InternalLink),
            ("HYPERLINK \"\"", FieldKind::InternalLink),
            ("HYPERLINK", FieldKind::InternalLink),
            (
                "HYPERLINK \\o \"tip\" \"http://y\"",
                FieldKind::Hyperlink("http://y".into()),
            ),
            ("TOC \\o \"1-3\"", FieldKind::Suppressed),
            (" PAGEREF _Toc1 \\h", FieldKind::Suppressed),
            ("PAGE", FieldKind::Suppressed),
            ("xe \"entry\"", FieldKind::Suppressed),
            ("DATE \\@ \"d MMMM\"", FieldKind::Plain),
            ("", FieldKind::Plain),
            // `\n` (new window) and `\m` (image map) take no argument
            (
                "HYPERLINK \\n http://z",
                FieldKind::Hyperlink("http://z".into()),
            ),
        ];
        for (instr, want) in cases {
            assert_eq!(classify(instr), want, "{instr:?}");
        }
    }

    #[test]
    fn urls_and_symbols() {
        assert_eq!(
            clean_url("  http://a/<b>\u{1}(c) d "),
            "http://a/%3Cb%3E%28c%29%20d"
        );
        let cases = [
            (0xF0B7u16, 0x2022u16),
            (0x00B7, 0x2022),
            (0xF0A7, 0x25AA),
            (0xF0D8, 0x27A2),
            (0xF076, 0x2756),
            (0xF0FC, 0x2713),
            (0x41, 0x41),
        ];
        for (from, to) in cases {
            assert_eq!(symbol_to_unicode(from), to);
        }
    }
}
