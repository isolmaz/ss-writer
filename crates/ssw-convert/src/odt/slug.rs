//! Links to headings: the anchors of the headings, for the ODT and DOCX readers and writers.

use std::collections::HashMap;

use ssw_core::markdown::ast::Document;
use ssw_core::markdown::parse_document;
use ssw_core::text::TextRange;
use ssw_core::toc::{Toc, plain_text, slugify};

use crate::doc::md::md_dest;

/// Encloses what stands for an anchor until the document is finished. Valid XML cannot contain
/// it; in a file that does, what is no mark stays as it is.
const MARK: char = '\u{FFFF}';

/// A slug made unique the way GitHub does: a repeated slug gets `-1`, `-2`, …
pub(crate) fn unique_slug(title: &str, used: &mut HashMap<String, usize>) -> String {
    let base = slugify(title);
    let mut slug = base.clone();
    while used.contains_key(&slug) {
        let count = used.entry(base.clone()).or_insert(0);
        *count += 1;
        slug = format!("{base}-{count}");
    }
    used.insert(slug.clone(), 0);
    slug
}

/// Every heading of `document` with its anchor, in source order. The headings of the outline have
/// the anchors the editor finds them by. It leaves out headings inside of other blocks; these get
/// anchors that differ from all of the outline.
pub(crate) fn heading_anchors(document: &Document, markdown: &str) -> Vec<(TextRange, String)> {
    let toc = Toc::build(document, markdown);
    let outline = toc.entries();
    let mut used = outline.iter().map(|e| (e.slug.clone(), 0)).collect();
    document
        .iter_blocks()
        .filter(|block| block.heading_level().is_some())
        .map(|block| {
            let entry = outline.binary_search_by_key(&block.range.start, |e| e.range.start);
            let slug = match entry {
                Ok(index) => outline[index].slug.clone(),
                Err(_) => unique_slug(&plain_text(&block.inlines, markdown), &mut used),
            };
            (block.range, slug)
        })
        .collect()
}

/// The links of an imported document to its headings. An anchor depends on the finished text of the
/// heading and on the headings before it, so headings and links are marked first, and `resolve`
/// replaces the marks in the finished Markdown.
#[derive(Default)]
pub(crate) struct HeadingLinks {
    /// The names of every marked heading.
    headings: Vec<Vec<String>>,
    /// The number of every name that a link goes to.
    targets: HashMap<String, usize>,
}

impl HeadingLinks {
    /// The Markdown `text` of a heading, marked as the target of links to `names`.
    pub(crate) fn heading(&mut self, names: Vec<String>, text: &str) -> String {
        self.headings.push(names);
        format!("{MARK}h{}{MARK}{text}", self.headings.len() - 1)
    }

    /// The mark for the destination of a link to the heading `name`.
    pub(crate) fn link(&mut self, name: &str) -> String {
        let next = self.targets.len();
        let target = self.targets.entry(name.to_string()).or_insert(next);
        format!("{MARK}l{target}{MARK}")
    }

    /// Removes the marks of the headings from `marked` and gives every link the anchor of the first
    /// heading with its name. A link to a name that no heading has keeps the name.
    pub(crate) fn resolve(&self, marked: &str) -> String {
        let mut places = Vec::new();
        let markdown = replace_marks(marked, 'h', |number, out| places.push((out.len(), number)));
        if self.targets.is_empty() {
            return markdown;
        }
        let mut anchors: HashMap<&str, String> = HashMap::new();
        for (range, slug) in heading_anchors(&parse_document(&markdown), &markdown) {
            let first = places.partition_point(|&(at, _)| at < range.start);
            let inside = places[first..]
                .iter()
                .take_while(|&&(at, _)| at <= range.end);
            let names = inside.filter_map(|&(_, number)| self.headings.get(number));
            for name in names.flatten() {
                anchors.entry(name).or_insert_with(|| slug.clone());
            }
        }
        let mut names = vec![""; self.targets.len()];
        for (name, &number) in &self.targets {
            names[number] = name;
        }
        replace_marks(&markdown, 'l', |number, out| {
            let name = names.get(number).copied().unwrap_or_default();
            match anchors.get(name) {
                Some(slug) => out.extend(["#", slug]),
                // the link can be in a table cell
                None => out.push_str(&md_dest(&format!("#{}", name.replace('|', "%7C")))),
            }
        })
    }
}

/// `text` with every mark of `kind` replaced by what `write` appends for its number.
fn replace_marks(text: &str, kind: char, mut write: impl FnMut(usize, &mut String)) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some((before, after)) = rest.split_once(MARK) {
        out.push_str(before);
        let mark = after.split_once(MARK).and_then(|(mark, tail)| {
            let number = mark.strip_prefix(kind)?.parse().ok()?;
            Some((number, tail))
        });
        if let Some((number, tail)) = mark {
            write(number, &mut out);
            rest = tail;
        } else {
            out.push(MARK);
            rest = after;
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_slugs_get_numeric_suffixes() {
        let mut used = HashMap::new();
        let slugs: Vec<String> = ["A", "A", "a", "A 1", "A-1", "A"]
            .iter()
            .map(|t| unique_slug(t, &mut used))
            .collect();
        assert_eq!(slugs, ["a", "a-1", "a-2", "a-1-1", "a-1-2", "a-3"]);
        let empty: Vec<String> = ["😀", "😀"]
            .iter()
            .map(|t| unique_slug(t, &mut HashMap::new()))
            .collect();
        assert_eq!(empty, ["", ""], "separate maps do not collide");
        let mut shared = HashMap::new();
        assert_eq!(unique_slug("😀", &mut shared), "");
        assert_eq!(unique_slug("😀", &mut shared), "-1");
    }

    #[test]
    fn nested_headings_never_take_an_anchor_of_the_outline() {
        // The outline of the editor holds `a` and `b` only; `#a` is the last heading.
        let markdown = "- ## a\n\n> # c\n\n# b\n\n# a\n";
        let anchors = heading_anchors(&parse_document(markdown), markdown);
        let anchors: Vec<(&str, &str)> = anchors
            .iter()
            .map(|(range, slug)| (range.get(markdown).unwrap(), slug.as_str()))
            .collect();
        assert_eq!(
            anchors,
            [("## a", "a-1"), ("# c", "c"), ("# b", "b"), ("# a", "a")]
        );
    }

    #[test]
    fn links_get_the_anchor_of_the_first_heading_with_their_name() {
        let name = |name: &str| vec![name.to_string()];
        let mut links = HeadingLinks::default();
        let markdown = [
            format!("[x]({}) [y]({})", links.link("n"), links.link("m")),
            format!("# {}", links.heading(name("n"), "![A b](p.png)")),
            format!("# {}", links.heading(name("n"), "c")),
            format!("- # {}", links.heading(name("m"), "A b")),
            format!("| [z]({}) |\n| - |", links.link("no | such")),
            "a \u{FFFF} b \u{FFFF}h9\u{FFFF}c \u{FFFF}hi\u{FFFF}".to_string(),
        ]
        .join("\n\n");
        assert_eq!(
            links.resolve(&markdown),
            "[x](#a-b) [y](#a-b-1)\n\n# ![A b](p.png)\n\n# c\n\n- # A b\n\n\
             | [z](<#no %7C such>) |\n| - |\n\na \u{FFFF} b c \u{FFFF}hi\u{FFFF}"
        );
        let mut unused = HeadingLinks::default();
        let heading = unused.heading(name("n"), "t");
        assert_eq!(unused.resolve(&format!("# {heading}")), "# t");
    }
}
