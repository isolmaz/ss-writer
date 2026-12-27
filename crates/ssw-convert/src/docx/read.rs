//! DOCX → Markdown (`ImportResult`).

use std::collections::HashMap;

use ssw_core::markdown::ast::HighlightColor;

use crate::assets::{is_unsafe_link, picture_extension};
use crate::doc::fields::{Hyperlink, hyperlink};
use crate::doc::md::{
    self, MAX_NUMBER, OpenItem, escape_heading, escape_pipes, flank, image_markdown,
    interrupts_paragraph, longest_backtick_run, md_dest, place_item,
};
use crate::import::{Asset, ImportError, ImportResult, LossKind, fit_table};
use crate::odt::slug::HeadingLinks;
use crate::omml;
use crate::ooxml::{
    Container, EMU_PER_PX, Element, Ns, Package, PackageError, Relationships, on_off,
    parse_xml_salvage, rels_path_for, resolve_target, sniff_container,
};

use super::numbering::{Counters, Kind, Numbering};
use super::styles::{NumRef, RunProps, Styles, outline_to_level, read_num_pr};

// ---------------------------------------------------------------------------------------------
// Inline model and Markdown rendering
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct Fmt {
    bold: bool,
    italic: bool,
    strike: bool,
    underline: bool,
    highlight: Option<HighlightColor>,
    code: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Inl {
    Text {
        text: String,
        fmt: Fmt,
    },
    Break,
    PageBreak,
    Rule,
    Link {
        url: String,
        children: Vec<Inl>,
    },
    Image {
        alt: String,
        dest: String,
        width: Option<u32>,
    },
    NoteRef(String),
    Math {
        tex: String,
        display: bool,
    },
    Raw(String),
}

/// Marks from the outermost to the innermost wrapper.
const MARK_LEVELS: usize = 5;

fn mark_open(fmt: &Fmt, level: usize) -> Option<String> {
    match level {
        0 => fmt.highlight.map(|c| {
            if c == HighlightColor::Yellow {
                "==".to_string()
            } else {
                format!("=={{{}}}", c.name())
            }
        }),
        1 => fmt.strike.then(|| "~~".to_string()),
        2 => fmt.underline.then(|| "~".to_string()),
        3 => fmt.bold.then(|| "**".to_string()),
        _ => fmt.italic.then(|| "*".to_string()),
    }
}

fn mark_close(level: usize) -> &'static str {
    match level {
        0 => "==",
        1 => "~~",
        2 => "~",
        3 => "**",
        _ => "*",
    }
}

/// White space of a run. Tabs become spaces only when text is written, so that code keeps them.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\u{a0}' | '\t')
}

fn wrap_mark(open: &str, close: &str, inner: &str) -> String {
    let core = inner.trim_matches(is_space);
    if core.is_empty() {
        return inner.to_string();
    }
    let start = inner.len() - inner.trim_start_matches(is_space).len();
    let end = inner.trim_end_matches(is_space).len();
    format!("{}{open}{core}{close}{}", &inner[..start], &inner[end..])
}

fn entity_like(rest: &[char]) -> bool {
    match rest.first() {
        Some('#') => rest
            .get(1)
            .is_some_and(|c| c.is_ascii_digit() || matches!(c, 'x' | 'X')),
        Some(c) if c.is_ascii_alphanumeric() => {
            let name_len = rest
                .iter()
                .take_while(|c| c.is_ascii_alphanumeric())
                .count();
            name_len <= 32 && rest.get(name_len) == Some(&';')
        }
        _ => false,
    }
}

/// Escapes characters that would be read as inline Markdown syntax.
fn escape_text(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len() + 8);
    for (i, &c) in chars.iter().enumerate() {
        let prev = i.checked_sub(1).map(|p| chars[p]);
        let next = chars.get(i + 1).copied();
        let escape = match c {
            '\\' | '`' | '*' | '[' | ']' | '~' | '$' => true,
            '_' => {
                !(prev.is_some_and(char::is_alphanumeric)
                    && next.is_some_and(char::is_alphanumeric))
            }
            '<' => next.is_some_and(|n| n.is_ascii_alphabetic() || matches!(n, '/' | '!' | '?')),
            '=' => prev == Some('=') || next == Some('='),
            '&' => entity_like(&chars[i + 1..]),
            _ => false,
        };
        if escape {
            out.push('\\');
        }
        out.push(if c == '\t' { ' ' } else { c });
    }
    out
}

fn code_span(text: &str) -> String {
    let text = text.replace(['\n', '\t'], " ");
    if text.is_empty() {
        return String::new();
    }
    let fence = "`".repeat(longest_backtick_run(&text) + 1);
    if text.starts_with(['`', ' ']) || text.ends_with(['`', ' ']) {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    }
}

/// `(format, text, is_text)` of one inline node: text keeps its format and is escaped when the
/// marks are laid out; every other node is already Markdown.
fn render_item(inl: &Inl) -> (Fmt, String, bool) {
    let markdown = |md: String| (Fmt::default(), md, false);
    match inl {
        Inl::Text { text, fmt } => (fmt.clone(), text.clone(), true),
        Inl::PageBreak | Inl::Rule => markdown(String::new()),
        Inl::Break => markdown("\\\n".to_string()),
        Inl::Link { url, children } => {
            markdown(format!("[{}]({})", render_inlines(children), md_dest(url)))
        }
        Inl::Image { alt, dest, width } => markdown(image_markdown(alt, dest, *width)),
        Inl::NoteRef(label) => markdown(format!("[^{label}]")),
        // `Converter::math` only creates equations with trimmed text that is not empty
        Inl::Math { tex, display } => markdown(if *display {
            format!("$${tex}$$")
        } else {
            format!("${tex}$")
        }),
        Inl::Raw(raw) => markdown(raw.clone()),
    }
}

fn render_group(items: &[(Fmt, String, bool)], level: usize) -> String {
    if level == MARK_LEVELS {
        return items
            .iter()
            .map(|(fmt, text, is_text)| match (*is_text, fmt.code) {
                (true, true) => code_span(text),
                (true, false) => escape_text(text),
                (false, _) => text.clone(),
            })
            .collect();
    }
    let mut out = String::new();
    let mut i = 0;
    while i < items.len() {
        let key = mark_open(&items[i].0, level);
        let mut j = i + 1;
        while j < items.len() && mark_open(&items[j].0, level) == key {
            j += 1;
        }
        let inner = render_group(&items[i..j], level + 1);
        match key {
            Some(open) => out.push_str(&wrap_mark(&open, mark_close(level), &inner)),
            None => out.push_str(&inner),
        }
        i = j;
    }
    out
}

/// Renders inline nodes to Markdown: merges equal formatting, nests marks, moves boundary
/// whitespace outside the markers and escapes syntax characters.
fn render_inlines(inlines: &[Inl]) -> String {
    let merged = merge_text(inlines);
    let flanked = merge_text(&flank_marks(&merged));
    let items: Vec<(Fmt, String, bool)> = flanked.iter().map(render_item).collect();
    render_group(&items, 0)
}

/// Joins neighbouring text nodes with equal formatting.
fn merge_text(inlines: &[Inl]) -> Vec<Inl> {
    let mut merged: Vec<Inl> = Vec::new();
    for inl in inlines {
        if let Inl::Text { text, fmt } = inl
            && let Some(Inl::Text {
                text: previous,
                fmt: previous_fmt,
            }) = merged.last_mut()
            && previous_fmt == fmt
        {
            previous.push_str(text);
            continue;
        }
        merged.push(inl.clone());
    }
    merged
}

/// Whether some mark of `fmt` opens or closes at the boundary to a text with format `other`:
/// every level from the first one where the two differ starts a new group.
fn delimits(fmt: &Fmt, other: &Fmt) -> bool {
    (0..MARK_LEVELS)
        .find(|&level| mark_open(fmt, level) != mark_open(other, level))
        .is_some_and(|first| (first..MARK_LEVELS).any(|level| mark_open(fmt, level).is_some()))
}

/// The character of `neighbor` that touches a text with format `fmt` (its last one when
/// `before`), when marks of `fmt` are written between the two.
fn touching(neighbor: Option<&Inl>, fmt: &Fmt, before: bool) -> Option<char> {
    match neighbor {
        Some(Inl::Text { text, fmt: other }) if delimits(fmt, other) => {
            if before {
                text.chars().next_back()
            } else {
                text.chars().next()
            }
        }
        _ => None,
    }
}

/// Moves boundary punctuation out of marked text where CommonMark would not read the markers as
/// delimiters (`**bold.**x` becomes `**bold**.x`); text that cannot be marked loses its marks.
/// The rules are those of the shared [`flank`]; boundary white space is handled by `wrap_mark`.
fn flank_marks(items: &[Inl]) -> Vec<Inl> {
    let mut out = Vec::with_capacity(items.len());
    for (i, item) in items.iter().enumerate() {
        let Inl::Text { text, fmt } = item else {
            out.push(item.clone());
            continue;
        };
        let core = text.trim_matches(is_space);
        if core.is_empty() || !(0..MARK_LEVELS).any(|level| mark_open(fmt, level).is_some()) {
            out.push(item.clone());
            continue;
        }
        let lead = text.len() - text.trim_start_matches(is_space).len();
        let trail = text.len() - text.trim_end_matches(is_space).len();
        let before = match i.checked_sub(1) {
            Some(previous) if lead == 0 => touching(items.get(previous), fmt, true),
            _ => None,
        };
        let after = if trail == 0 {
            touching(items.get(i + 1), fmt, false)
        } else {
            None
        };
        let (pre, inner, post, marked) = flank(core, fmt.code, before, after);
        if !marked {
            let fmt = Fmt {
                code: fmt.code,
                ..Fmt::default()
            };
            out.push(Inl::Text {
                text: text.clone(),
                fmt,
            });
            continue;
        }
        let plain = |text: &str| Inl::Text {
            text: text.to_string(),
            fmt: Fmt::default(),
        };
        if !pre.is_empty() {
            out.push(plain(pre));
        }
        out.push(Inl::Text {
            text: format!("{}{inner}{}", &text[..lead], &text[text.len() - trail..]),
            fmt: fmt.clone(),
        });
        if !post.is_empty() {
            out.push(plain(post));
        }
    }
    out
}

/// Escapes block-level syntax at the start of one paragraph line.
fn escape_line_start(line: &str) -> String {
    let chars: Vec<char> = line.chars().collect();
    let first = chars.first().copied();
    let after = |n: usize| chars.get(n).copied();
    let blank_or_end = |n: usize| after(n).is_none_or(|c| c == ' ');
    let hashes = chars.iter().take_while(|c| **c == '#').count();
    let digits = chars.iter().take_while(|c| c.is_ascii_digit()).count();
    // a rule, the underline of a heading or the delimiter row of a table
    let ruled = line.contains(['-', '='])
        && chars
            .iter()
            .all(|c| matches!(c, '-' | '=' | ':' | '|' | ' '));
    let escape_first = match first {
        Some('#') => hashes <= 6 && blank_or_end(hashes),
        Some('>') => true,
        Some('-' | '+') => ruled || blank_or_end(1),
        _ => ruled,
    };
    if escape_first {
        return format!("\\{line}");
    }
    if (1..=9).contains(&digits)
        && matches!(after(digits), Some('.' | ')'))
        && blank_or_end(digits + 1)
    {
        let head: String = chars[..digits].iter().collect();
        let tail: String = chars[digits..].iter().collect();
        return format!("{head}\\{tail}");
    }
    line.to_string()
}

/// Trims every line of a rendered paragraph and escapes block syntax at line starts.
fn escape_lines(rendered: &str) -> String {
    rendered
        .split('\n')
        .map(|line| escape_line_start(line.trim_matches(is_space)))
        .collect::<Vec<_>>()
        .join("\n")
}

/// Hard breaks become spaces (headings, table cells).
fn flatten_breaks(rendered: &str) -> String {
    rendered.replace("\\\n", " ").replace('\n', " ")
}

/// Splits a code paragraph into its text and the nodes a code block cannot hold.
fn split_code(inlines: Vec<Inl>) -> (String, Vec<Inl>) {
    let mut code = String::new();
    let mut rest = Vec::new();
    for inl in inlines {
        match inl {
            Inl::Text { text, .. } => code.push_str(&text),
            Inl::Break => code.push('\n'),
            Inl::Link { children, .. } => {
                let (text, inner) = split_code(children);
                code.push_str(&text);
                rest.extend(inner);
            }
            other => rest.push(other),
        }
    }
    (code, rest)
}

fn has_visible(inlines: &[Inl]) -> bool {
    inlines.iter().any(|i| match i {
        Inl::Text { text, .. } => !text.trim().is_empty(),
        Inl::PageBreak | Inl::Break => false,
        _ => true,
    })
}

/// `inlines` without the white space and line breaks at both ends. A hard break needs text behind
/// it: at the end of a paragraph its backslash would be read as text.
fn trim_blank(inlines: &[Inl]) -> &[Inl] {
    let visible = |inl: &Inl| has_visible(std::slice::from_ref(inl));
    let start = inlines.iter().position(visible).unwrap_or(0);
    let end = inlines.iter().rposition(visible).map_or(0, |last| last + 1);
    &inlines[start..end]
}

// ---------------------------------------------------------------------------------------------
// Blocks
// ---------------------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Block {
    Heading(u8, String),
    Para(String),
    /// A list item with its marker and indentation; a blank line precedes it when it is `apart`.
    Item {
        text: String,
        apart: bool,
    },
    Quote(String),
    Code(String),
    Math(String),
    Table(String),
    Rule,
    PageBreak,
}

/// Appends a block, merging adjacent code lines and quote paragraphs.
fn push_block(out: &mut Vec<Block>, block: Block) {
    match (out.last_mut(), block) {
        (Some(Block::Code(previous)), Block::Code(text)) => {
            previous.push('\n');
            previous.push_str(&text);
        }
        (Some(Block::Quote(previous)), Block::Quote(text)) => {
            previous.push_str("\n\n");
            previous.push_str(&text);
        }
        (_, block) => out.push(block),
    }
}

fn render_blocks(blocks: &[Block]) -> String {
    let mut out = String::new();
    let mut previous: Option<&Block> = None;
    for block in blocks {
        let text = match block {
            Block::Heading(level, text) => format!("{} {text}", "#".repeat(usize::from(*level))),
            Block::Para(text) | Block::Item { text, .. } | Block::Table(text) => text.clone(),
            Block::Quote(text) => text
                .split('\n')
                .map(|line| {
                    if line.is_empty() {
                        ">".to_string()
                    } else {
                        format!("> {line}")
                    }
                })
                .collect::<Vec<_>>()
                .join("\n"),
            Block::Code(text) => {
                let text = text.trim_end_matches('\n');
                let fence = "`".repeat(longest_backtick_run(text).max(2) + 1);
                format!("{fence}\n{text}\n{fence}")
            }
            Block::Math(tex) => format!("$$\n{tex}\n$$"),
            Block::Rule => {
                if out.is_empty() {
                    "***".to_string()
                } else {
                    "---".to_string()
                }
            }
            Block::PageBreak => "<!-- pagebreak -->".to_string(),
        };
        if let Some(prev) = previous {
            let tight = matches!(
                (prev, block),
                (Block::Item { .. }, Block::Item { apart: false, .. })
            );
            out.push_str(if tight { "\n" } else { "\n\n" });
        }
        out.push_str(&text);
        previous = Some(block);
    }
    out
}

enum Piece {
    Inlines(Vec<Inl>),
    PageBreak,
    Rule,
    DisplayMath(String),
}

/// Splits a paragraph at page breaks, rules and display equations.
fn split_inlines(inlines: Vec<Inl>) -> Vec<Piece> {
    let mut pieces = Vec::new();
    let mut current = Vec::new();
    for inl in inlines {
        let special = match &inl {
            Inl::PageBreak => Some(Piece::PageBreak),
            Inl::Rule => Some(Piece::Rule),
            Inl::Math { tex, display: true } => Some(Piece::DisplayMath(tex.clone())),
            _ => None,
        };
        match special {
            Some(piece) => {
                pieces.push(Piece::Inlines(std::mem::take(&mut current)));
                pieces.push(piece);
            }
            None => current.push(inl),
        }
    }
    pieces.push(Piece::Inlines(current));
    pieces
}

// ---------------------------------------------------------------------------------------------
// Converter
// ---------------------------------------------------------------------------------------------

/// Everything the converter needs besides the document body.
struct Setup {
    rels: Relationships,
    /// Name of the main document part; relationship targets are relative to it.
    main_part: String,
    styles: Styles,
    numbering: Numbering,
    footnotes: HashMap<String, Element>,
    endnotes: HashMap<String, Element>,
    /// Relationships of the footnotes / endnotes parts (hyperlinks and images inside notes).
    footnote_rels: Relationships,
    endnote_rels: Relationships,
    stem: String,
}

struct Field {
    instr: String,
    in_result: bool,
    para: usize,
    result_start: usize,
    /// Index of the field whose instruction the text at this point belongs to: this field until
    /// its result starts, then `outer`.
    instruction: Option<usize>,
    /// `instruction` of the enclosing field.
    outer: Option<usize>,
}

/// The content of the text boxes of a paragraph; it follows the paragraph.
#[derive(Default)]
struct Boxed {
    blocks: Vec<Block>,
    /// `Converter::open_items` for the text behind the boxes.
    open_items: Vec<OpenItem>,
}

type Media<'m> = &'m mut dyn FnMut(&str) -> Option<Vec<u8>>;

struct Converter<'m> {
    setup: Setup,
    media: Media<'m>,
    result: ImportResult,
    counters: Counters,
    links: HeadingLinks,
    /// Asset path of every picture part met so far; `None` for a part that cannot be read.
    images: HashMap<String, Option<String>>,
    image_count: usize,
    /// `(is an endnote, id)` of the referenced notes; their numbers are the positions plus one.
    notes: Vec<(bool, String)>,
    note_numbers: HashMap<(bool, String), usize>,
    fields: Vec<Field>,
    para_seq: usize,
    pending: Boxed,
    /// The items the next list item can continue or nest in.
    open_items: Vec<OpenItem>,
    in_cell: bool,
    cells_used: usize,
}

fn val(el: &Element) -> Option<&str> {
    el.attr("val")
}

fn choice(alternate: &Element) -> Option<&Element> {
    alternate
        .child(Ns::Mc, "Choice")
        .or_else(|| alternate.child(Ns::Mc, "Fallback"))
}

/// The outermost elements `name` below `el`. Text boxes are not searched: their content is
/// converted on its own.
fn find_outside_boxes<'a>(el: &'a Element, ns: Ns, name: &str, out: &mut Vec<&'a Element>) {
    for child in el.elements() {
        if child.is(ns, name) {
            out.push(child);
        } else if !child.is(Ns::W, "txbxContent") {
            find_outside_boxes(child, ns, name, out);
        }
    }
}

/// The rows of a table or the cells of a row, also the ones inside content controls, custom XML
/// and tracked insertions.
fn members<'a>(parent: &'a Element, name: &str, out: &mut Vec<&'a Element>) {
    for child in parent.elements().filter(|e| e.ns == Ns::W) {
        match child.name.as_str() {
            found if found == name => out.push(child),
            "sdt" | "sdtContent" | "customXml" | "ins" | "moveTo" => members(child, name, out),
            _ => {}
        }
    }
}

/// Whether the paragraph has a line above or below it.
fn has_border(ppr: &Element) -> bool {
    let borders = ppr.child(Ns::W, "pBdr");
    ["top", "bottom"].iter().any(|side| {
        borders
            .and_then(|b| b.child(Ns::W, side))
            .and_then(val)
            .is_some_and(|style| !matches!(style, "none" | "nil"))
    })
}

/// Whether a tracked change deletes the paragraph mark.
fn mark_deleted(ppr: Option<&Element>) -> bool {
    ppr.and_then(|x| x.child(Ns::W, "rPr"))
        .is_some_and(|mark| mark.child(Ns::W, "del").is_some())
}

fn push_link(url: Option<String>, children: Vec<Inl>, out: &mut Vec<Inl>) {
    match url {
        Some(url) if !children.is_empty() => out.push(Inl::Link { url, children }),
        _ => out.extend(children),
    }
}

const UNSUPPORTED_IMAGE_EXTENSIONS: [&str; 6] = ["emf", "wmf", "emz", "wmz", "pict", "wdp"];
const VML_SHAPES: [&str; 9] = [
    "shape",
    "rect",
    "roundrect",
    "oval",
    "line",
    "curve",
    "polyline",
    "group",
    "arc",
];

impl<'m> Converter<'m> {
    fn new(setup: Setup, media: Media<'m>) -> Self {
        Converter {
            setup,
            media,
            result: ImportResult::default(),
            counters: Counters::default(),
            links: HeadingLinks::default(),
            images: HashMap::new(),
            image_count: 0,
            notes: Vec::new(),
            note_numbers: HashMap::new(),
            fields: Vec::new(),
            para_seq: 0,
            pending: Boxed::default(),
            open_items: Vec::new(),
            in_cell: false,
            cells_used: 0,
        }
    }

    fn loss(&mut self, kind: LossKind, count: usize) {
        self.result.record_loss(kind, count, None);
    }

    /// Converts the `w:document` element.
    fn run(mut self, document: &Element) -> ImportResult {
        let mut blocks = Vec::new();
        if let Some(body) = document.child(Ns::W, "body") {
            self.blocks(body, &mut blocks);
            if let Some(sect) = body.child(Ns::W, "sectPr") {
                self.columns(sect);
            }
        }
        let mut parts = vec![render_blocks(&blocks)];
        // a note can refer to further notes, which join the end of the list
        while let Some((endnote, id)) = self.notes.get(parts.len() - 1).cloned() {
            let body = self.note_text(&id, endnote);
            let definition = format!("[^{}]: {body}", parts.len());
            parts.push(definition.trim_end().to_string());
        }
        parts.retain(|part| !part.is_empty());
        let mut markdown = parts.join("\n\n");
        if !markdown.is_empty() {
            markdown.push('\n');
        }
        self.result.markdown = self.links.resolve(&markdown);
        self.result
    }

    fn columns(&mut self, sect: &Element) {
        let columns = sect
            .child(Ns::W, "cols")
            .and_then(|c| c.attr_ns(Ns::W, "num"))
            .and_then(|n| n.parse::<u32>().ok())
            .unwrap_or(1);
        if columns > 1 {
            self.loss(LossKind::Columns, 1);
        }
    }

    /// Heading level from the paragraph's outline level or else from its style.
    fn heading_level(&self, ppr: Option<&Element>) -> Option<u8> {
        let property = |name: &str| ppr.and_then(|x| x.child(Ns::W, name)).and_then(val);
        match property("outlineLvl").and_then(|v| v.parse::<u8>().ok()) {
            Some(outline) => outline_to_level(outline),
            None => self
                .setup
                .styles
                .heading_level(property("pStyle").unwrap_or("")),
        }
    }

    /// Destination of a link; one to a bookmark goes to the heading with the bookmark. `None` for a
    /// link without a target and for one that would run script.
    fn link_url(&mut self, link: &Hyperlink) -> Option<String> {
        let url = link.external().unwrap_or_else(|| {
            let anchor = link.anchor.as_deref().unwrap_or("");
            format!("#{anchor}")
        });
        match url.strip_prefix('#') {
            Some("") => None,
            Some(anchor) => Some(self.links.link(anchor)),
            None => Some(url).filter(|url| !is_unsafe_link(url)),
        }
    }

    // ---- blocks ------------------------------------------------------------------------------

    fn blocks(&mut self, parent: &Element, out: &mut Vec<Block>) {
        for child in parent.elements() {
            match (child.ns, child.name.as_str()) {
                (Ns::W, "p") => self.paragraph(child, out),
                (Ns::W, "tbl") => self.table(child, out),
                (Ns::W, "sdt") => {
                    if let Some(content) = child.child(Ns::W, "sdtContent") {
                        self.blocks(content, out);
                    }
                }
                (Ns::W, "sdtContent" | "customXml" | "smartTag") => self.blocks(child, out),
                (Ns::W, "ins" | "moveTo") => {
                    self.loss(LossKind::TrackedChanges, 1);
                    self.blocks(child, out);
                }
                (Ns::W, "del" | "moveFrom") => self.loss(LossKind::TrackedChanges, 1),
                (Ns::Mc, "AlternateContent") => {
                    if let Some(chosen) = choice(child) {
                        self.blocks(chosen, out);
                    }
                }
                _ => {}
            }
        }
    }

    fn section_break(&mut self, sect: &Element) {
        self.loss(LossKind::SectionBreaks, 1);
        self.columns(sect);
    }

    fn paragraph(&mut self, p: &Element, out: &mut Vec<Block>) {
        let ppr = p.child(Ns::W, "pPr");
        let style = ppr
            .and_then(|x| x.child(Ns::W, "pStyle"))
            .and_then(val)
            .unwrap_or("")
            .to_string();
        let justification = ppr.and_then(|x| x.child(Ns::W, "jc")).and_then(val);
        let page_break_before = ppr
            .and_then(|x| x.child(Ns::W, "pageBreakBefore"))
            .is_some_and(|e| on_off(val(e)));
        if page_break_before {
            push_block(out, Block::PageBreak);
        }
        if let Some(x) = ppr {
            if x.child(Ns::W, "pPrChange").is_some() {
                self.loss(LossKind::TrackedChanges, 1);
            }
            if let Some(sect) = x.child(Ns::W, "sectPr") {
                self.section_break(sect);
            }
        }
        self.para_seq += 1;
        let mut inlines = Vec::new();
        self.inline_children(p, &mut inlines, false);
        let pending = std::mem::take(&mut self.pending);

        let level = self.heading_level(ppr);
        let is_quote = self.setup.styles.is_quote_paragraph(&style);
        let num = self.paragraph_num(ppr, &style);
        let plain = level.is_none() && num.is_none() && !is_quote;
        let all_code = plain
            && !inlines.is_empty()
            && inlines
                .iter()
                .all(|i| matches!(i, Inl::Text { fmt, .. } if fmt.code));
        let is_code = self.setup.styles.is_code_paragraph(&style) || all_code;
        if !self.in_cell
            && matches!(justification, Some("center" | "right" | "end"))
            && has_visible(&inlines)
        {
            self.loss(LossKind::Alignment, 1);
        }
        let blank = !has_visible(&inlines) && !inlines.contains(&Inl::PageBreak);
        if blank && ppr.is_some_and(has_border) {
            push_block(out, Block::Rule);
        } else if blank && !is_code && level.is_none() && !mark_deleted(ppr) {
            // Word numbers an item without text as well
            self.push_item(num.as_ref(), &style, "", out);
        }

        let mut bookmarks = Vec::new();
        find_outside_boxes(p, Ns::W, "bookmarkStart", &mut bookmarks);
        let mut names: Vec<String> = bookmarks
            .iter()
            .filter_map(|mark| mark.attr_ns(Ns::W, "name"))
            .map(str::to_string)
            .collect();
        let mut first_text = true;
        for piece in split_inlines(Self::place_math(inlines, plain)) {
            match piece {
                Piece::PageBreak => push_block(out, Block::PageBreak),
                Piece::Rule => push_block(out, Block::Rule),
                Piece::DisplayMath(tex) => push_block(out, Block::Math(tex)),
                Piece::Inlines(list) => {
                    if !has_visible(&list) {
                        // an empty line of code
                        if is_code && let Some(Block::Code(code)) = out.last_mut() {
                            code.push('\n');
                        }
                        continue;
                    }
                    if is_code {
                        let (code, rest) = split_code(list);
                        if !code.trim().is_empty() {
                            push_block(out, Block::Code(code));
                        }
                        if has_visible(&rest) {
                            push_block(out, Block::Para(render_inlines(&rest)));
                        }
                        continue;
                    }
                    let rendered = render_inlines(trim_blank(&list));
                    if let Some(level) = level {
                        let text = flatten_breaks(&rendered);
                        let text = escape_heading(text.trim_matches(is_space));
                        let text = self.links.heading(std::mem::take(&mut names), &text);
                        push_block(out, Block::Heading(level, text));
                        continue;
                    }
                    // `has_visible` guarantees a character that no trimming removes
                    let text = escape_lines(&rendered);
                    if is_quote {
                        push_block(out, Block::Quote(text));
                        continue;
                    }
                    let is_item = first_text && self.push_item(num.as_ref(), &style, &text, out);
                    if !is_item && !self.continue_item(ppr, &style, &text, out) {
                        push_block(out, Block::Para(text));
                    }
                    first_text = false;
                }
            }
        }
        if !pending.blocks.is_empty() {
            self.push_boxed(pending, out);
        }
    }

    /// Puts the content of the text boxes behind their paragraph. A list right below an item would
    /// join the list of that item, so it nests in the item.
    fn push_boxed(&mut self, boxed: Boxed, out: &mut Vec<Block>) {
        // the item above, unless it is empty: see `push_item`
        let (mut nesting, above) = match out.last() {
            Some(Block::Item { text, .. }) => (true, text.trim_start().contains(' ')),
            _ => (false, false),
        };
        let pad = " ".repeat(self.open_items.last().map_or(0, |o| o.nested));
        for (index, mut block) in boxed.blocks.into_iter().enumerate() {
            match &mut block {
                Block::Item { text, apart } if nesting => {
                    if index == 0 {
                        *apart = above && !interrupts_paragraph(text);
                    }
                    let lines = text.split('\n').map(|line| match line {
                        "" => String::new(),
                        line => format!("{pad}{line}"),
                    });
                    *text = lines.collect::<Vec<_>>().join("\n");
                }
                _ => nesting = false,
            }
            push_block(out, block);
        }
        if nesting {
            md::nest_list(&mut self.open_items, boxed.open_items);
        } else {
            self.open_items = boxed.open_items;
        }
    }

    /// The list a paragraph belongs to. Its own properties can name the list, remove the one of
    /// the style, or only change the level of that one.
    fn paragraph_num(&self, ppr: Option<&Element>, style: &str) -> Option<NumRef> {
        if let Some(direct) = ppr.and_then(read_num_pr) {
            return direct;
        }
        let mut num = self.setup.styles.num_ref(style).flatten()?;
        let level = ppr
            .and_then(|x| x.child(Ns::W, "numPr"))
            .and_then(|x| x.child(Ns::W, "ilvl"))
            .and_then(val)
            .and_then(|v| v.parse::<u8>().ok());
        if let Some(level) = level {
            num.level = level.min(8);
        }
        Some(num)
    }

    /// A `plain` paragraph that consists only of one inline equation is a display equation. List
    /// items, headings and quotes keep every equation in their text.
    fn place_math(inlines: Vec<Inl>, plain: bool) -> Vec<Inl> {
        let visible = inlines
            .iter()
            .filter(|i| has_visible(std::slice::from_ref(i)))
            .count();
        inlines
            .into_iter()
            .map(|inl| match inl {
                Inl::Math { tex, display } => Inl::Math {
                    tex,
                    display: plain && (display || visible == 1),
                },
                other => other,
            })
            .collect()
    }

    /// Adds an unnumbered paragraph of the style `List Paragraph` to the list item in front of it,
    /// under whose text Word shows it. Returns false for any other paragraph.
    fn continue_item(
        &mut self,
        ppr: Option<&Element>,
        style: &str,
        text: &str,
        out: &mut [Block],
    ) -> bool {
        let Some(Block::Item { text: item, .. }) = out.last_mut() else {
            return false;
        };
        if !self.setup.styles.is_list_paragraph(style) {
            return false;
        }
        // the item above can be one of a text box, whose list has ended
        self.open_items.pop_if(|o| o.closed);
        if self.open_items.is_empty() {
            return false;
        }
        // every list level is indented by another half inch
        let indent = ppr.and_then(|x| x.child(Ns::W, "ind"));
        let left = indent
            .and_then(|i| i.attr_ns(Ns::W, "left").or(i.attr_ns(Ns::W, "start")))
            .and_then(|v| v.parse::<u32>().ok())
            .unwrap_or(720);
        let level = u8::try_from((left / 720).saturating_sub(1)).unwrap_or(u8::MAX);
        let pad = " ".repeat(md::continue_item(&mut self.open_items, level));
        item.push('\n');
        for line in text.split('\n') {
            item.push('\n');
            item.push_str(&pad);
            item.push_str(line);
        }
        true
    }

    /// Appends the list item `text`; returns false when the paragraph is not a list item.
    fn push_item(
        &mut self,
        num: Option<&NumRef>,
        style: &str,
        text: &str,
        out: &mut Vec<Block>,
    ) -> bool {
        let Some(num) = num else { return false };
        let numbering = &self.setup.numbering;
        let Some(level) = numbering
            .level(&num.num_id, num.level)
            .filter(|level| level.kind != Kind::None)
        else {
            return false;
        };
        let number = (level.kind == Kind::Ordered).then(|| {
            let restart = numbering.overrides_start(&num.num_id, num.level)
                && self.counters.is_first(&num.num_id, num.level);
            let definition = numbering.definition(&num.num_id).unwrap_or_default();
            self.counters
                .next(definition, num.level, level.start, restart)
                .min(MAX_NUMBER)
        });
        let depth = num.level.max(self.setup.styles.list_depth(style));
        if level.kind == Kind::Ordered && !level.decimal {
            self.loss(LossKind::ListNumberingStyle, 1);
        }
        // the item above, unless it is empty: a nested list directly below it follows its text
        let above = match out.last() {
            Some(Block::Item { text, .. }) => text.trim_start().contains(' '),
            _ => {
                self.open_items.clear();
                false
            }
        };
        let nested = self.open_items.last().is_some_and(|o| o.level < depth);
        // a box belongs to the list around it, whichever of the two lists for boxes it uses
        let list = level.task().map_or(num.num_id.as_str(), |_| "");
        let (indent, alternate) = place_item(&mut self.open_items, depth, number, list, 0);
        let marker = match number {
            Some(n) => format!("{n}{}", if alternate { ')' } else { '.' }),
            None => if alternate { "*" } else { "-" }.to_string(),
        };
        let continuation = " ".repeat(indent + marker.len() + 1);
        let mut item = format!("{}{marker} ", &continuation[..indent]);
        item.push_str(match level.task() {
            Some(true) => "[x] ",
            Some(false) => "[ ] ",
            None => "",
        });
        for (index, line) in text.split('\n').enumerate() {
            if index > 0 {
                item.push('\n');
                item.push_str(&continuation);
            }
            item.push_str(line);
        }
        let text = item.trim_end().to_string();
        let apart = nested && above && !interrupts_paragraph(&text);
        push_block(out, Block::Item { text, apart });
        true
    }

    // ---- inline content ------------------------------------------------------------------------

    fn inline_children(&mut self, parent: &Element, out: &mut Vec<Inl>, in_link: bool) {
        for child in parent.elements() {
            match (child.ns, child.name.as_str()) {
                (Ns::W, "r") => self.run_element(child, out, in_link),
                (Ns::W, "hyperlink") => self.hyperlink(child, out),
                (Ns::W, "fldSimple") => self.simple_field(child, out, in_link),
                (Ns::W, "ins" | "moveTo") => {
                    self.loss(LossKind::TrackedChanges, 1);
                    self.inline_children(child, out, in_link);
                }
                (Ns::W, "del" | "moveFrom") => self.loss(LossKind::TrackedChanges, 1),
                (Ns::W, "smartTag" | "customXml" | "bdo" | "dir" | "sdtContent") => {
                    self.inline_children(child, out, in_link);
                }
                (Ns::W, "sdt") => {
                    if let Some(content) = child.child(Ns::W, "sdtContent") {
                        self.inline_children(content, out, in_link);
                    }
                }
                (Ns::M, "oMathPara") => self.math(child, true, out),
                (Ns::M, "oMath") => self.math(child, false, out),
                (Ns::Mc, "AlternateContent") => {
                    if let Some(chosen) = choice(child) {
                        self.inline_children(chosen, out, in_link);
                    }
                }
                _ => {}
            }
        }
    }

    fn run_element(&mut self, r: &Element, out: &mut Vec<Inl>, in_link: bool) {
        let mut props = RunProps::default();
        if let Some(rpr) = r.child(Ns::W, "rPr") {
            let direct = RunProps::from_rpr(rpr);
            if let Some(style) = &direct.style {
                props.overlay(&self.setup.styles.char_props(style));
            }
            props.overlay(&direct);
            if rpr.child(Ns::W, "rPrChange").is_some() {
                self.loss(LossKind::TrackedChanges, 1);
            }
        }
        self.run_content(r, &props, out, in_link);
    }

    fn emit_text(&mut self, text: &mut String, fmt: &Fmt, props: &RunProps, out: &mut Vec<Inl>) {
        if text.is_empty() {
            return;
        }
        let raw = std::mem::take(text);
        let cleaned = raw.replace(['\n', '\r'], " ");
        let mut fmt = fmt.clone();
        if fmt.strike && fmt.underline {
            // `~~` and `~` cannot nest
            fmt.underline = false;
            self.loss(LossKind::Underline, 1);
        }
        if props.sup_sub == Some(true) {
            self.loss(LossKind::SubSuperscript, 1);
        }
        if props.colored || props.shaded {
            self.loss(LossKind::FontsAndColors, 1);
        }
        out.push(Inl::Text { text: cleaned, fmt });
    }

    fn run_content(&mut self, el: &Element, props: &RunProps, out: &mut Vec<Inl>, in_link: bool) {
        if props.hidden == Some(true) {
            if !el.descendants(Ns::W, "t").is_empty() {
                self.loss(LossKind::HiddenText, 1);
            }
            return;
        }
        let fmt = Fmt {
            bold: props.bold == Some(true),
            italic: props.italic == Some(true),
            strike: props.strike == Some(true),
            underline: props.underline == Some(true) && !in_link,
            highlight: props.highlight,
            code: props.mono,
        };
        let mut text = String::new();
        for child in el.elements() {
            match (child.ns, child.name.as_str()) {
                (Ns::W, "t") => match self.fields.last().and_then(|f| f.instruction) {
                    Some(index) => self.fields[index].instr.push_str(&child.text()),
                    None => text.push_str(&child.text()),
                },
                (Ns::W, "tab" | "ptab") => text.push('\t'),
                (Ns::W, "noBreakHyphen") => text.push('-'),
                (Ns::W, "br" | "cr") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    match child.attr_ns(Ns::W, "type") {
                        Some("page") => out.push(Inl::PageBreak),
                        Some("column") => {}
                        _ => out.push(Inl::Break),
                    }
                }
                (Ns::W, "instrText") => {
                    if let Some(field) = self.fields.last_mut()
                        && !field.in_result
                    {
                        field.instr.push_str(&child.text());
                    }
                }
                (Ns::W, "fldChar") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    self.field_char(child, out);
                }
                (Ns::W, "sym") => self.loss(LossKind::SymbolFontCharacters, 1),
                (Ns::W, "footnoteReference") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    self.note_ref(child, false, out);
                }
                (Ns::W, "endnoteReference") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    self.note_ref(child, true, out);
                }
                (Ns::W, "drawing") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    self.drawing(child, out, in_link);
                }
                (Ns::W, "pict" | "object") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    self.pict(child, out);
                }
                (Ns::W, "ruby") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    if let Some(base) = child.child(Ns::W, "rubyBase") {
                        for run in base.elements().filter(|e| e.is(Ns::W, "r")) {
                            self.run_element(run, out, in_link);
                        }
                    }
                }
                (Ns::Mc, "AlternateContent") => {
                    self.emit_text(&mut text, &fmt, props, out);
                    if let Some(chosen) = choice(child) {
                        self.run_content(chosen, props, out, in_link);
                    }
                }
                _ => {}
            }
        }
        self.emit_text(&mut text, &fmt, props, out);
    }

    fn field_char(&mut self, el: &Element, out: &mut Vec<Inl>) {
        match el.attr_ns(Ns::W, "fldCharType") {
            Some("begin") => {
                let outer = self.fields.last().and_then(|f| f.instruction);
                self.fields.push(Field {
                    instr: String::new(),
                    in_result: false,
                    para: self.para_seq,
                    result_start: out.len(),
                    instruction: Some(self.fields.len()),
                    outer,
                });
            }
            Some("separate") => {
                if let Some(field) = self.fields.last_mut() {
                    field.in_result = true;
                    field.instruction = field.outer;
                    field.result_start = out.len();
                }
            }
            Some("end") => {
                if let Some(field) = self.fields.pop() {
                    self.finish_field(&field, out);
                }
            }
            _ => {}
        }
    }

    fn finish_field(&mut self, field: &Field, out: &mut Vec<Inl>) {
        let Some(link) = hyperlink(&field.instr) else {
            self.field_loss(&field.instr);
            return;
        };
        if field.in_result && field.para == self.para_seq && field.result_start <= out.len() {
            let children = out.split_off(field.result_start);
            push_link(self.link_url(&link), children, out);
        }
    }

    /// Reports a field whose result stays in the text without the field.
    fn field_loss(&mut self, instr: &str) {
        if let Some(kind) = instr.split_whitespace().next() {
            let kind = kind.to_ascii_uppercase();
            self.result.record_loss(LossKind::Fields, 1, Some(kind));
        }
    }

    fn simple_field(&mut self, el: &Element, out: &mut Vec<Inl>, in_link: bool) {
        let instr = el.attr_ns(Ns::W, "instr").unwrap_or("");
        let link = hyperlink(instr);
        let mut children = Vec::new();
        self.inline_children(el, &mut children, in_link || link.is_some());
        if link.is_none() {
            self.field_loss(instr);
        }
        push_link(link.and_then(|l| self.link_url(&l)), children, out);
    }

    fn hyperlink(&mut self, el: &Element, out: &mut Vec<Inl>) {
        let mut children = Vec::new();
        self.inline_children(el, &mut children, true);
        let link = Hyperlink {
            url: self.related_url(el),
            anchor: el.attr_ns(Ns::W, "anchor").map(str::to_string),
        };
        push_link(self.link_url(&link), children, out);
    }

    /// Target of the relationship `r:id` of `el`; empty without one.
    fn related_url(&self, el: &Element) -> String {
        el.attr_ns(Ns::R, "id")
            .and_then(|id| self.setup.rels.get(id))
            .map(|rel| rel.target.clone())
            .unwrap_or_default()
    }

    fn math(&mut self, el: &Element, display: bool, out: &mut Vec<Inl>) {
        match omml::to_latex(el) {
            Ok(tex) if tex.is_empty() => {}
            Ok(tex) => match out.last_mut() {
                // `$a$$b$` does not read as two equations.
                Some(Inl::Math {
                    tex: before,
                    display: false,
                }) if !display => {
                    before.push(' ');
                    before.push_str(&tex);
                }
                _ => out.push(Inl::Math { tex, display }),
            },
            Err(_) => {
                self.loss(LossKind::UnsupportedEquations, 1);
                out.push(Inl::Raw("[equation]".to_string()));
            }
        }
    }

    // ---- notes ---------------------------------------------------------------------------------

    fn note_ref(&mut self, el: &Element, endnote: bool, out: &mut Vec<Inl>) {
        let Some(id) = el.attr_ns(Ns::W, "id") else {
            return;
        };
        let note = (endnote, id.to_string());
        let next = self.notes.len() + 1;
        let number = *self.note_numbers.entry(note.clone()).or_insert(next);
        if number == next {
            self.notes.push(note);
        }
        out.push(Inl::NoteRef(number.to_string()));
    }

    /// Exchanges the relationships of the current part with the ones of a notes part.
    fn swap_rels(&mut self, endnote: bool) {
        let notes_rels = if endnote {
            &mut self.setup.endnote_rels
        } else {
            &mut self.setup.footnote_rels
        };
        std::mem::swap(&mut self.setup.rels, notes_rels);
    }

    fn note_text(&mut self, id: &str, endnote: bool) -> String {
        let notes = if endnote {
            &mut self.setup.endnotes
        } else {
            &mut self.setup.footnotes
        };
        let Some(note) = notes.remove(id) else {
            return String::new();
        };
        self.swap_rels(endnote);
        self.fields.clear();
        let mut paragraphs = Vec::new();
        for p in note.descendants(Ns::W, "p") {
            self.para_seq += 1;
            let mut inlines = Vec::new();
            self.inline_children(p, &mut inlines, false);
            let text = flatten_breaks(&render_inlines(&inlines));
            let text = text.trim_matches(is_space);
            if !text.is_empty() {
                paragraphs.push(escape_line_start(text));
            }
        }
        self.pending = Boxed::default();
        self.swap_rels(endnote);
        paragraphs.join("\n\n    ")
    }

    // ---- drawings ------------------------------------------------------------------------------

    fn extract_image(&mut self, part: &str) -> Option<String> {
        if let Some(path) = self.images.get(part) {
            return path.clone();
        }
        let Some(bytes) = (self.media)(part) else {
            self.loss(LossKind::CorruptParts, 1);
            self.images.insert(part.to_string(), None);
            return None;
        };
        let ext = part
            .rsplit_once('.')
            .map_or("bin", |(_, e)| e)
            .to_ascii_lowercase();
        let ext = match picture_extension(&ext) {
            "jpeg" => "jpg",
            known => known,
        }
        .to_string();
        if UNSUPPORTED_IMAGE_EXTENSIONS.contains(&ext.as_str()) {
            self.loss(LossKind::UnsupportedImages, 1);
        }
        self.image_count += 1;
        let path = format!(
            "{}_assets/image-{}.{ext}",
            self.setup.stem, self.image_count
        );
        self.result.assets.push(Asset {
            relative_path: path.clone(),
            bytes,
        });
        self.images.insert(part.to_string(), Some(path.clone()));
        Some(path)
    }

    fn image_inline(
        &mut self,
        embed: Option<&str>,
        link: Option<&str>,
        alt: &str,
        width: Option<u32>,
    ) -> Option<Inl> {
        let id = embed.or(link)?;
        let Some(rel) = self.setup.rels.get(id).cloned() else {
            self.loss(LossKind::CorruptParts, 1);
            return None;
        };
        let dest = if rel.external {
            rel.target
        } else {
            let part = resolve_target(&self.setup.main_part, &rel.target);
            self.extract_image(&part)?
        };
        Some(Inl::Image {
            alt: alt.to_string(),
            dest,
            width,
        })
    }

    fn text_box_blocks(&mut self, boxes: &[&Element]) {
        self.loss(LossKind::TextBoxes, boxes.len());
        let mut boxed = std::mem::take(&mut self.pending);
        std::mem::swap(&mut self.open_items, &mut boxed.open_items);
        for text_box in boxes {
            self.blocks(text_box, &mut boxed.blocks);
            // neither the next box nor the text around the boxes goes on with a list of this one
            md::close_list(&mut self.open_items);
        }
        std::mem::swap(&mut self.open_items, &mut boxed.open_items);
        self.pending = boxed;
    }

    fn drawing(&mut self, drawing: &Element, out: &mut Vec<Inl>, in_link: bool) {
        let mut blips = Vec::new();
        find_outside_boxes(drawing, Ns::A, "blip", &mut blips);
        let mut boxes = Vec::new();
        find_outside_boxes(drawing, Ns::W, "txbxContent", &mut boxes);
        let frame = drawing
            .child(Ns::Wp, "inline")
            .or_else(|| drawing.child(Ns::Wp, "anchor"));
        let properties = frame.and_then(|f| f.child(Ns::Wp, "docPr"));
        let alt = properties
            .and_then(|p| {
                p.attr_ns(Ns::None, "descr")
                    .or_else(|| p.attr_ns(Ns::None, "title"))
            })
            .unwrap_or("");
        let width = if blips.len() == 1 {
            frame
                .and_then(|f| f.child(Ns::Wp, "extent"))
                .and_then(|e| e.attr_ns(Ns::None, "cx"))
                .and_then(|cx| cx.parse::<u64>().ok())
                .map(|cx| cx / EMU_PER_PX)
                .filter(|w| *w > 0)
                .and_then(|w| u32::try_from(w).ok())
        } else {
            None
        };
        let url = properties
            .and_then(|p| p.child(Ns::A, "hlinkClick"))
            .filter(|_| !in_link)
            .map(|click| Hyperlink {
                url: self.related_url(click),
                anchor: None,
            })
            .and_then(|link| self.link_url(&link));
        for blip in &blips {
            let embed = blip.attr_ns(Ns::R, "embed");
            let link = blip.attr_ns(Ns::R, "link");
            if let Some(image) = self.image_inline(embed, link, alt, width) {
                push_link(url.clone(), vec![image], out);
            }
        }
        if !boxes.is_empty() {
            self.text_box_blocks(&boxes);
        }
        let referenced = blips.iter().any(|blip| {
            blip.attr_ns(Ns::R, "embed").is_some() || blip.attr_ns(Ns::R, "link").is_some()
        });
        if !referenced && boxes.is_empty() {
            self.loss(LossKind::VectorShapes, 1);
        }
    }

    fn pict(&mut self, pict: &Element, out: &mut Vec<Inl>) {
        let mut images = Vec::new();
        find_outside_boxes(pict, Ns::V, "imagedata", &mut images);
        let mut boxes = Vec::new();
        find_outside_boxes(pict, Ns::W, "txbxContent", &mut boxes);
        for image in &images {
            let embed = image
                .attr_ns(Ns::R, "id")
                .or_else(|| image.attr_ns(Ns::O, "relid"));
            let alt = image.attr_ns(Ns::O, "title").unwrap_or("");
            if let Some(inline) = self.image_inline(embed, None, alt, None) {
                out.push(inline);
            }
        }
        if !boxes.is_empty() {
            self.text_box_blocks(&boxes);
        }
        if images.is_empty() && boxes.is_empty() {
            let rule = pict
                .descendants(Ns::V, "rect")
                .iter()
                .any(|r| r.attr_ns(Ns::O, "hr") == Some("t"));
            if rule {
                out.push(Inl::Rule);
            } else if VML_SHAPES
                .iter()
                .any(|shape| !pict.descendants(Ns::V, shape).is_empty())
            {
                self.loss(LossKind::VectorShapes, 1);
            }
        }
    }

    // ---- tables --------------------------------------------------------------------------------

    /// The rows of a table without the ones that a tracked change deletes.
    fn rows<'e>(&mut self, table: &'e Element) -> Vec<&'e Element> {
        let changed = |row: &Element, change: &str| {
            row.child(Ns::W, "trPr")
                .is_some_and(|p| p.child(Ns::W, change).is_some())
        };
        let mut rows = Vec::new();
        members(table, "tr", &mut rows);
        let tracked = rows
            .iter()
            .filter(|row| changed(row, "ins") || changed(row, "del"))
            .count();
        self.loss(LossKind::TrackedChanges, tracked);
        rows.retain(|row| !changed(row, "del"));
        rows
    }

    fn collect_cell(&mut self, parent: &Element, parts: &mut Vec<String>) {
        for child in parent.elements() {
            match (child.ns, child.name.as_str()) {
                (Ns::W, "p") => {
                    self.para_seq += 1;
                    let mut inlines = Vec::new();
                    self.inline_children(child, &mut inlines, false);
                    self.pending = Boxed::default();
                    let text = flatten_breaks(&render_inlines(&inlines));
                    let text = text.trim_matches(is_space);
                    if !text.is_empty() {
                        parts.push(text.to_string());
                    }
                }
                (Ns::W, "tbl") => {
                    self.loss(LossKind::NestedTables, 1);
                    for row in self.rows(child) {
                        let mut cells = Vec::new();
                        members(row, "tc", &mut cells);
                        for cell in cells {
                            self.collect_cell(cell, parts);
                        }
                    }
                }
                (Ns::W, "sdt") => {
                    if let Some(content) = child.child(Ns::W, "sdtContent") {
                        self.collect_cell(content, parts);
                    }
                }
                (Ns::W, "sdtContent" | "customXml" | "ins" | "moveTo") => {
                    self.collect_cell(child, parts);
                }
                _ => {}
            }
        }
    }

    fn cell_text(&mut self, cell: &Element) -> String {
        let saved = std::mem::replace(&mut self.in_cell, true);
        let mut parts = Vec::new();
        self.collect_cell(cell, &mut parts);
        self.in_cell = saved;
        if parts.len() > 1 {
            self.loss(LossKind::MultiParagraphCells, 1);
        }
        parts.join(" ")
    }

    fn table(&mut self, table: &Element, out: &mut Vec<Block>) {
        let mut rows: Vec<Vec<String>> = Vec::new();
        let mut aligns: Vec<Vec<&'static str>> = Vec::new();
        let mut merged = 0;
        // number of grid columns that a row or cell property names
        let grid = |properties: Option<&Element>, name: &str| {
            properties
                .and_then(|p| p.child(Ns::W, name))
                .and_then(val)
                .and_then(|v| v.parse::<usize>().ok())
                .map_or(0, |count| count.min(64))
        };
        for row in self.rows(table) {
            let skipped = grid(row.child(Ns::W, "trPr"), "gridBefore");
            let mut cells = vec![String::new(); skipped];
            let mut row_aligns = vec!["---"; skipped];
            let mut row_cells = Vec::new();
            members(row, "tc", &mut row_cells);
            for cell in row_cells {
                let properties = cell.child(Ns::W, "tcPr");
                let span = grid(properties, "gridSpan").max(1);
                let merge = |name: &str| properties.and_then(|p| p.child(Ns::W, name));
                let merges = [merge("vMerge"), merge("hMerge")];
                let mut merges = merges.iter().flatten().peekable();
                if span > 1 || merges.peek().is_some() {
                    merged += 1;
                }
                let continued = merges.any(|m| val(m) != Some("restart"));
                let text = if continued {
                    String::new()
                } else {
                    self.cell_text(cell)
                };
                let align = match cell
                    .child(Ns::W, "p")
                    .and_then(|p| p.child(Ns::W, "pPr"))
                    .and_then(|p| p.child(Ns::W, "jc"))
                    .and_then(val)
                {
                    Some("center") => ":---:",
                    Some("right" | "end") => "---:",
                    _ => "---",
                };
                cells.push(text);
                row_aligns.push(align);
                for _ in 1..span {
                    cells.push(String::new());
                    row_aligns.push(align);
                }
            }
            rows.push(cells);
            aligns.push(row_aligns);
        }
        self.loss(LossKind::MergedCells, merged);
        if fit_table(&mut rows, &mut self.cells_used) {
            self.loss(LossKind::CorruptParts, 1);
        }
        let columns = rows.iter().map(Vec::len).max().unwrap_or(0);
        if columns == 0 {
            return;
        }
        let align_row = aligns.get(1).or_else(|| aligns.first());
        let mut lines = Vec::new();
        for (index, row) in rows.iter().enumerate() {
            let cells: Vec<String> = (0..columns)
                .map(|c| {
                    let text = escape_pipes(row.get(c).map_or("", String::as_str));
                    format!(" {text} ")
                })
                .collect();
            lines.push(format!("|{}|", cells.join("|")));
            if index == 0 {
                let marks: Vec<String> = (0..columns)
                    .map(|c| {
                        let mark = align_row.and_then(|a| a.get(c)).copied().unwrap_or("---");
                        format!(" {mark} ")
                    })
                    .collect();
                lines.push(format!("|{}|", marks.join("|")));
            }
        }
        push_block(out, Block::Table(lines.join("\n")));
    }
}

// ---------------------------------------------------------------------------------------------
// Entry point
// ---------------------------------------------------------------------------------------------

fn package_error(error: PackageError) -> ImportError {
    match error {
        PackageError::TooLarge(detail) => ImportError::TooLarge(detail),
        other => ImportError::Corrupt(other.to_string()),
    }
}

fn wrong_zip(package: &mut Package<'_>) -> ImportError {
    let mimetype = package
        .read_part("mimetype")
        .ok()
        .flatten()
        .map(|bytes| String::from_utf8_lossy(&bytes).into_owned())
        .unwrap_or_default();
    let detected = if mimetype.starts_with("application/vnd.oasis.opendocument") {
        "an OpenDocument document"
    } else if package.contains("xl/workbook.xml") {
        "a spreadsheet"
    } else if package.contains("ppt/presentation.xml") {
        "a presentation"
    } else {
        return ImportError::Corrupt("the package has no main document part".to_string());
    };
    ImportError::WrongFormat {
        expected: "DOCX",
        detected,
    }
}

/// Reads and parses an XML part; damaged parts are salvaged and reported.
fn load_xml(package: &mut Package<'_>, name: &str, result: &mut ImportResult) -> Option<Element> {
    let bytes = match package.read_part(name) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return None,
        Err(_) => {
            result.record_loss(LossKind::CorruptParts, 1, Some(name.to_string()));
            return None;
        }
    };
    match parse_xml_salvage(&bytes) {
        Some((root, damaged)) => {
            if damaged {
                result.record_loss(LossKind::CorruptParts, 1, Some(name.to_string()));
            }
            Some(root)
        }
        None => {
            result.record_loss(LossKind::CorruptParts, 1, Some(name.to_string()));
            None
        }
    }
}

/// Reads a `.rels` part; a missing part is empty, an unreadable one is reported.
fn load_relationships(
    package: &mut Package<'_>,
    name: &str,
    result: &mut ImportResult,
) -> Relationships {
    let parsed = match package.read_part(name) {
        Ok(None) => return Relationships::default(),
        Ok(Some(bytes)) => Relationships::parse(&bytes).ok(),
        Err(_) => None,
    };
    parsed.unwrap_or_else(|| {
        result.record_loss(LossKind::CorruptParts, 1, Some(name.to_string()));
        Relationships::default()
    })
}

/// Loads a footnotes/endnotes part and the relationships of that part.
fn load_notes(
    package: &mut Package<'_>,
    part: Option<String>,
    tag: &str,
    result: &mut ImportResult,
) -> (HashMap<String, Element>, Relationships) {
    let Some(part) = part else {
        return (HashMap::new(), Relationships::default());
    };
    let notes = load_xml(package, &part, result)
        .map(|root| notes_by_id(&root, tag))
        .unwrap_or_default();
    let rels = load_relationships(package, &rels_path_for(&part), result);
    (notes, rels)
}

fn notes_by_id(root: &Element, tag: &str) -> HashMap<String, Element> {
    root.elements()
        .filter(|e| e.is(Ns::W, tag))
        .filter(|e| matches!(e.attr_ns(Ns::W, "type"), None | Some("normal")))
        .filter_map(|e| Some((e.attr_ns(Ns::W, "id")?.to_string(), e.clone())))
        .collect()
}

fn has_content(root: &Element) -> bool {
    !root.text().trim().is_empty()
        || !root.descendants(Ns::A, "blip").is_empty()
        || !root.descendants(Ns::V, "imagedata").is_empty()
}

/// Imports a DOCX file. `stem` names the extracted-asset folder (`<stem>_assets/image-N.ext`).
pub fn import_docx(bytes: &[u8], stem: &str) -> Result<ImportResult, ImportError> {
    match sniff_container(bytes) {
        Container::Zip => {}
        Container::OleEncrypted => return Err(ImportError::Encrypted),
        other => {
            return Err(ImportError::WrongFormat {
                expected: "DOCX",
                detected: other.describe(),
            });
        }
    }
    let mut package = Package::open(bytes).map_err(package_error)?;
    let main = match package.main_part() {
        Ok(Some(main)) if package.contains(&main) => main,
        _ if package.contains("word/document.xml") => "word/document.xml".to_string(),
        _ => return Err(wrong_zip(&mut package)),
    };
    let mut result = ImportResult::default();
    let Some(document) = load_xml(&mut package, &main, &mut result) else {
        return Err(ImportError::Corrupt(
            "the main document part is empty or not XML".to_string(),
        ));
    };
    let rels = load_relationships(&mut package, &rels_path_for(&main), &mut result);
    let part_of = |kind: &str| {
        rels.of_kind(kind)
            .find(|r| !r.external)
            .map(|r| resolve_target(&main, &r.target))
    };
    let styles = part_of("styles")
        .and_then(|name| load_xml(&mut package, &name, &mut result))
        .map(|root| Styles::parse(&root))
        .unwrap_or_default();
    let numbering = part_of("numbering")
        .and_then(|name| load_xml(&mut package, &name, &mut result))
        .map(|root| Numbering::parse(&root, &styles))
        .unwrap_or_default();
    let (footnotes, footnote_rels) =
        load_notes(&mut package, part_of("footnotes"), "footnote", &mut result);
    let (endnotes, endnote_rels) =
        load_notes(&mut package, part_of("endnotes"), "endnote", &mut result);
    if let Some(root) = part_of("comments").and_then(|n| load_xml(&mut package, &n, &mut result)) {
        let count = root.elements().filter(|e| e.is(Ns::W, "comment")).count();
        result.record_loss(LossKind::Comments, count, None);
    }
    let furniture: Vec<String> = rels
        .of_kind("header")
        .chain(rels.of_kind("footer"))
        .filter(|r| !r.external)
        .map(|r| resolve_target(&main, &r.target))
        .collect();
    for name in furniture {
        if let Some(root) = load_xml(&mut package, &name, &mut result)
            && has_content(&root)
        {
            result.record_loss(LossKind::HeadersFooters, 1, None);
        }
    }
    let setup = Setup {
        rels,
        main_part: main,
        styles,
        numbering,
        footnotes,
        endnotes,
        footnote_rels,
        endnote_rels,
        stem: stem.to_string(),
    };
    let mut media = |name: &str| package.read_part(name).ok().flatten();
    let mut converter = Converter::new(setup, &mut media);
    converter.result = result;
    Ok(converter.run(&document))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ooxml::parse_xml;

    const NS: &str = concat!(
        r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main" "#,
        r#"xmlns:r="http://schemas.openxmlformats.org/officeDocument/2006/relationships" "#,
        r#"xmlns:m="http://schemas.openxmlformats.org/officeDocument/2006/math" "#,
        r#"xmlns:wp="http://schemas.openxmlformats.org/drawingml/2006/wordprocessingDrawing" "#,
        r#"xmlns:a="http://schemas.openxmlformats.org/drawingml/2006/main" "#,
        r#"xmlns:v="urn:schemas-microsoft-com:vml" "#,
        r#"xmlns:o="urn:schemas-microsoft-com:office:office" "#,
        r#"xmlns:mc="http://schemas.openxmlformats.org/markup-compatibility/2006""#
    );

    #[derive(Default)]
    struct Fixture {
        styles: &'static str,
        numbering: &'static str,
        rels: &'static str,
        footnotes: &'static str,
        media: Vec<(&'static str, Vec<u8>)>,
    }

    fn convert_with(f: &Fixture, body: &str) -> ImportResult {
        let doc =
            parse_xml(format!("<w:document {NS}><w:body>{body}</w:body></w:document>").as_bytes())
                .unwrap();
        convert_document(f, &doc)
    }

    fn convert_document(f: &Fixture, doc: &Element) -> ImportResult {
        let styles = Styles::parse(
            &parse_xml(format!("<w:styles {NS}>{}</w:styles>", f.styles).as_bytes()).unwrap(),
        );
        let numbering = Numbering::parse(
            &parse_xml(format!("<w:numbering {NS}>{}</w:numbering>", f.numbering).as_bytes())
                .unwrap(),
            &styles,
        );
        let rels = Relationships::parse(
            format!(
                r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships">{}</Relationships>"#,
                f.rels
            )
            .as_bytes(),
        )
        .unwrap();
        let notes =
            parse_xml(format!("<w:footnotes {NS}>{}</w:footnotes>", f.footnotes).as_bytes())
                .unwrap();
        let setup = Setup {
            rels,
            main_part: "word/document.xml".to_string(),
            styles,
            numbering,
            footnotes: notes_by_id(&notes, "footnote"),
            endnotes: notes_by_id(&notes, "endnote"),
            footnote_rels: Relationships::default(),
            endnote_rels: Relationships::default(),
            stem: "doc".to_string(),
        };
        let media = f.media.clone();
        let mut lookup = move |name: &str| {
            media
                .iter()
                .find(|(n, _)| *n == name)
                .map(|(_, bytes)| bytes.clone())
        };
        Converter::new(setup, &mut lookup).run(doc)
    }

    fn md(body: &str) -> String {
        convert_with(&Fixture::default(), body).markdown
    }

    fn p(runs: &str) -> String {
        format!("<w:p>{runs}</w:p>")
    }

    fn r(text: &str) -> String {
        format!("<w:r><w:t xml:space=\"preserve\">{text}</w:t></w:r>")
    }

    fn rp(props: &str, text: &str) -> String {
        format!("<w:r><w:rPr>{props}</w:rPr><w:t xml:space=\"preserve\">{text}</w:t></w:r>")
    }

    fn kinds(result: &ImportResult) -> Vec<(LossKind, usize)> {
        result
            .sorted_losses()
            .iter()
            .map(|l| (l.kind, l.count))
            .collect()
    }

    #[test]
    fn inline_formatting_nests_and_moves_whitespace_outside_markers() {
        let cases = [
            (rp("<w:b/>", "bold "), "**bold**\n"),
            (
                format!("{}{}", rp("<w:b/>", "a"), rp("<w:b/><w:i/>", "b")),
                "**a*b***\n",
            ),
            (rp("<w:i/>", "x"), "*x*\n"),
            (rp("<w:strike/>", "x"), "~~x~~\n"),
            (rp("<w:u w:val=\"single\"/>", "x"), "~x~\n"),
            (rp("<w:highlight w:val=\"yellow\"/>", "x"), "==x==\n"),
            (rp("<w:highlight w:val=\"red\"/>", "x"), "=={red}x==\n"),
            (
                format!(
                    "{}{}",
                    r("x "),
                    rp("<w:rFonts w:ascii=\"Consolas\"/>", "a`b")
                ),
                "x ``a`b``\n",
            ),
            (
                format!(
                    "{}{}",
                    r("x"),
                    rp("<w:rFonts w:ascii=\"Consolas\"/>", " pad ")
                ),
                "x`  pad  `\n",
            ),
            (
                rp("<w:rFonts w:ascii=\"Consolas\"/>", "a`b"),
                "```\na`b\n```\n",
            ),
            (rp("<w:b/>", "   "), ""),
            // Boundary whitespace moves outside the markers, and both runs' spaces are kept
            // (Word shows two spaces; Markdown rendering collapses them, the text stays faithful).
            (format!("{}{}", r("a "), rp("<w:b/>", " b")), "a  **b**\n"),
            (r("1. not a list"), "1\\. not a list\n"),
            (r("# not a heading"), "\\# not a heading\n"),
            (r("- dash"), "\\- dash\n"),
            (r("---"), "\\---\n"),
            (r("> quote"), "\\> quote\n"),
            // The run text is XML-escaped here; the document text is `... <g> ==`.
            (
                r("*a* _b_ [c] `d` ~e~ $f$ &lt;g&gt; =="),
                "\\*a\\* \\_b\\_ \\[c\\] \\`d\\` \\~e\\~ \\$f\\$ \\<g> \\=\\=\n",
            ),
            // Literal text `a & b &amp; &#35; &x; < 3`: only entity-like ampersands are escaped.
            (
                r("snake_case a &amp; b &amp;amp; &amp;#35; &amp;x; &lt; 3"),
                "snake_case a & b \\&amp; \\&#35; \\&x; < 3\n",
            ),
            // `&#x…;` and `&#X…;` are character references, `&#a` is not.
            (
                r("&amp;#x41; &amp;#X1f; &amp;#a"),
                "\\&#x41; \\&#X1f; &#a\n",
            ),
        ];
        for (body, want) in cases {
            assert_eq!(md(&p(&body)), want, "{body}");
        }
    }

    #[test]
    fn character_styles_and_hidden_text() {
        let fixture = Fixture {
            styles: r#"<w:style w:type="character" w:styleId="Strong"><w:name w:val="Strong"/><w:rPr><w:b/></w:rPr></w:style>
<w:style w:type="character" w:styleId="Hyperlink"><w:name w:val="Hyperlink"/><w:rPr><w:u w:val="single"/></w:rPr></w:style>"#,
            ..Fixture::default()
        };
        let body = p(&format!(
            "{}{}{}",
            "<w:r><w:rPr><w:rStyle w:val=\"Strong\"/></w:rPr><w:t>S</w:t></w:r>",
            "<w:r><w:rPr><w:vanish/></w:rPr><w:t>hidden</w:t></w:r>",
            "<w:r><w:rPr><w:vanish/></w:rPr></w:r>"
        ));
        let result = convert_with(&fixture, &body);
        assert_eq!(result.markdown, "**S**\n");
        assert_eq!(kinds(&result), [(LossKind::HiddenText, 1)]);
    }

    #[test]
    fn emphasis_next_to_punctuation_parses_back() {
        use crate::doc::md::probe::{expect, runs};
        let bold = |text: &str| rp("<w:b/>", text);
        let italic = |text: &str| rp("<w:i/>", text);
        // (runs, markdown, runs of equal emphasis the editor's parser finds in the markdown)
        type Case<'a> = (String, &'a str, &'a [(&'a str, &'a str)]);
        let table: [Case; 9] = [
            (
                format!("{}{}{}", r("x"), bold(" bold "), r("y")),
                "x **bold** y\n",
                &[("x ", ""), ("bold", "b"), (" y", "")],
            ),
            (
                format!("{}{}{}", r("a"), bold("bold."), r("b")),
                "a**bold**.b\n",
                &[("a", ""), ("bold", "b"), (".b", "")],
            ),
            (
                format!("{}{}{}", r("a"), bold("(bold)"), r("b")),
                "a(**bold**)b\n",
                &[("a(", ""), ("bold", "b"), (")b", "")],
            ),
            (
                format!("{}{}{}", r("a"), bold("b"), r("c")),
                "a**b**c\n",
                &[("a", ""), ("b", "b"), ("c", "")],
            ),
            (
                format!("{}{}{}", r("a"), italic("b"), r("c")),
                "a*b*c\n",
                &[("a", ""), ("b", "i"), ("c", "")],
            ),
            (
                format!("{}{}{}", r("a"), bold("--"), r("b")),
                "a--b\n",
                &[("a--b", "")],
            ),
            (
                format!("{}{}", bold("Note:"), r("text")),
                "**Note**:text\n",
                &[("Note", "b"), (":text", "")],
            ),
            (
                format!("{}{}", rp("<w:b/><w:i/>", "b."), r("c")),
                "***b***.c\n",
                &[("b", "bi"), (".c", "")],
            ),
            // the opening punctuation leaves both marks, which open again after it
            (
                format!("{}{}{}", r("a"), bold("x"), rp("<w:b/><w:i/>", "(y)")),
                "a**x**(***y)***\n",
                &[("a", ""), ("x", "b"), ("(", ""), ("y)", "bi")],
            ),
        ];
        for (runs_xml, want, spans) in table {
            let markdown = md(&p(&runs_xml));
            assert_eq!(markdown, want, "{runs_xml}");
            assert_eq!(runs(&markdown), expect(spans), "{runs_xml}");
        }
    }

    #[test]
    fn loss_accounting_for_run_and_paragraph_properties() {
        let aligned = |jc: &str, text: &str| {
            format!("<w:p><w:pPr><w:jc w:val=\"{jc}\"/></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>")
        };
        let body = format!(
            "{}{}{}{}{}{}{}{}",
            p(&rp("<w:vertAlign w:val=\"superscript\"/>", "x")),
            p(&rp("<w:color w:val=\"FF0000\"/>", "y")),
            aligned("center", "c"),
            "<w:p><w:pPr><w:jc w:val=\"center\"/></w:pPr></w:p>",
            aligned("right", "r"),
            aligned("end", "e"),
            aligned("left", "l"),
            aligned("both", "b")
        );
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(result.markdown, "x\n\ny\n\nc\n\nr\n\ne\n\nl\n\nb\n");
        // only centered, right-aligned and end-aligned text with content counts
        assert_eq!(
            kinds(&result),
            [
                (LossKind::Alignment, 3),
                (LossKind::FontsAndColors, 1),
                (LossKind::SubSuperscript, 1)
            ]
        );
    }

    #[test]
    fn headings_quotes_code_and_rules() {
        let fixture = Fixture {
            styles: r#"<w:style w:type="paragraph" w:styleId="Heading2"><w:name w:val="heading 2"/></w:style>
<w:style w:type="paragraph" w:styleId="Quote"><w:name w:val="Quote"/></w:style>
<w:style w:type="paragraph" w:styleId="Code"><w:name w:val="Source Code"/></w:style>"#,
            ..Fixture::default()
        };
        let body = format!(
            "{}{}{}{}{}{}{}{}",
            "<w:p><w:pPr><w:pStyle w:val=\"Heading2\"/></w:pPr><w:r><w:t>Title #</w:t></w:r><w:r><w:br/></w:r><w:r><w:t>more</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:outlineLvl w:val=\"0\"/></w:pPr><w:r><w:t>Direct</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:outlineLvl w:val=\"9\"/></w:pPr><w:r><w:t>Body</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:pStyle w:val=\"Quote\"/></w:pPr><w:r><w:t>q1</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:pStyle w:val=\"Quote\"/></w:pPr><w:r><w:t>q2</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:pStyle w:val=\"Code\"/></w:pPr><w:r><w:t>a()</w:t></w:r><w:r><w:br/></w:r><w:r><w:t>```</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:pStyle w:val=\"Code\"/></w:pPr><w:r><w:t>b()</w:t></w:r></w:p>",
            "<w:p><w:r><w:pict><v:rect o:hr=\"t\"/></w:pict></w:r></w:p>"
        );
        assert_eq!(
            convert_with(&fixture, &body).markdown,
            "## Title # more\n\n# Direct\n\nBody\n\n> q1\n>\n> q2\n\n````\na()\n```\nb()\n````\n\n---\n"
        );
        assert_eq!(
            md(&format!(
                "{}{}",
                p(&r("x")),
                "<w:p><w:r><w:pict><v:rect o:hr=\"t\"/></w:pict></w:r></w:p>"
            )),
            "x\n\n---\n"
        );
    }

    #[test]
    fn lists_numbering_nesting_tasks_and_styles() {
        let fixture = Fixture {
            styles: r#"<w:style w:type="paragraph" w:styleId="LB"><w:name w:val="List Bullet"/><w:pPr><w:numPr><w:numId w:val="1"/></w:numPr></w:pPr></w:style>"#,
            numbering: r#"<w:abstractNum w:abstractNumId="0">
<w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="o"/></w:lvl>
<w:lvl w:ilvl="1"><w:numFmt w:val="bullet"/><w:lvlText w:val="&#x2610;"/></w:lvl>
<w:lvl w:ilvl="2"><w:numFmt w:val="bullet"/><w:lvlText w:val="&#x2611;"/></w:lvl></w:abstractNum>
<w:abstractNum w:abstractNumId="1">
<w:lvl w:ilvl="0"><w:start w:val="4"/><w:numFmt w:val="decimal"/></w:lvl>
<w:lvl w:ilvl="1"><w:numFmt w:val="lowerLetter"/></w:lvl>
<w:lvl w:ilvl="2"><w:numFmt w:val="none"/></w:lvl></w:abstractNum>
<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>
<w:num w:numId="2"><w:abstractNumId w:val="1"/></w:num>"#,
            ..Fixture::default()
        };
        let item = |num: &str, lvl: u8, text: &str| {
            format!(
                "<w:p><w:pPr><w:numPr><w:ilvl w:val=\"{lvl}\"/><w:numId w:val=\"{num}\"/></w:numPr></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"
            )
        };
        let body = format!(
            "{}{}{}{}{}{}{}{}{}{}{}",
            item("1", 0, "bullet"),
            item("1", 1, "open task"),
            item("1", 2, "done task"),
            "<w:p><w:pPr><w:pStyle w:val=\"LB\"/></w:pPr><w:r><w:t>styled</w:t></w:r></w:p>",
            p(&r("break")),
            item("2", 0, "one"),
            item("2", 1, "sub"),
            item("2", 2, "plain"),
            item("2", 0, "two"),
            "<w:p><w:pPr><w:numPr><w:numId w:val=\"0\"/></w:numPr></w:pPr><w:r><w:t>no list</w:t></w:r></w:p>",
            item("9", 0, "unknown list")
        );
        let result = convert_with(&fixture, &body);
        assert_eq!(
            result.markdown,
            "- bullet\n  - [ ] open task\n    - [x] done task\n- styled\n\nbreak\n\n4. one\n   1. sub\n\nplain\n\n5. two\n\nno list\n\nunknown list\n"
        );
        assert_eq!(kinds(&result), [(LossKind::ListNumberingStyle, 1)]);
    }

    #[test]
    fn adjacent_lists_use_different_markers() {
        let fixture = Fixture {
            numbering: r#"<w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl></w:abstractNum>
<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="0"/></w:num>"#,
            ..Fixture::default()
        };
        let item = |num: &str, text: &str| {
            format!(
                "<w:p><w:pPr><w:numPr><w:numId w:val=\"{num}\"/></w:numPr></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>"
            )
        };
        let body = format!("{}{}{}", item("1", "a"), item("1", "b"), item("2", "c"));
        assert_eq!(convert_with(&fixture, &body).markdown, "- a\n- b\n* c\n");
    }

    #[test]
    fn list_items_continue_after_hard_breaks_and_may_skip_a_level() {
        let fixture = Fixture {
            numbering: r#"<w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl><w:lvl w:ilvl="1"><w:numFmt w:val="bullet"/></w:lvl><w:lvl w:ilvl="2"><w:numFmt w:val="bullet"/></w:lvl></w:abstractNum>
<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num>"#,
            ..Fixture::default()
        };
        let item = |lvl: u8, runs: &str| {
            format!(
                "<w:p><w:pPr><w:numPr><w:ilvl w:val=\"{lvl}\"/><w:numId w:val=\"1\"/></w:numPr></w:pPr>{runs}</w:p>"
            )
        };
        let broken = format!("{}<w:r><w:br/></w:r>{}", r("a"), r("b"));
        let body = format!("{}{}", item(0, &broken), item(2, &r("c")));
        // a second line is indented under the item text; a skipped level takes no columns, which
        // would turn an item four columns further in into code
        assert_eq!(
            convert_with(&fixture, &body).markdown,
            "- a\\\n  b\n  - c\n"
        );
        assert_eq!(
            convert_with(&fixture, &item(2, &r("first"))).markdown,
            "- first\n"
        );
    }

    #[test]
    fn hyperlinks_anchors_and_fields() {
        let fixture = Fixture {
            styles: r#"<w:style w:type="paragraph" w:styleId="Heading1"><w:name w:val="heading 1"/></w:style>"#,
            rels: r#"<Relationship Id="rId5" Type="http://x/hyperlink" Target="https://e.com/a b" TargetMode="External"/>"#,
            ..Fixture::default()
        };
        let body = format!(
            "{}{}{}{}{}{}{}{}{}",
            "<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr><w:bookmarkStart w:id=\"1\" w:name=\"_Toc1\"/><w:bookmarkStart w:id=\"9\"/><w:r><w:t>My Title</w:t></w:r></w:p>",
            "<w:p><w:pPr><w:pStyle w:val=\"Heading1\"/></w:pPr><w:bookmarkStart w:id=\"2\" w:name=\"_Toc2\"/><w:r><w:t>My Title</w:t></w:r></w:p>",
            "<w:p><w:hyperlink r:id=\"rId5\"><w:r><w:rPr><w:u w:val=\"single\"/></w:rPr><w:t>site</w:t></w:r></w:hyperlink><w:hyperlink r:id=\"rId5\" w:anchor=\"frag\"><w:r><w:t>both</w:t></w:r></w:hyperlink></w:p>",
            "<w:p><w:hyperlink w:anchor=\"_Toc2\"><w:r><w:t>jump</w:t></w:r></w:hyperlink><w:hyperlink w:anchor=\"nope\"><w:r><w:t>dangling</w:t></w:r></w:hyperlink></w:p>",
            "<w:p><w:hyperlink><w:r><w:t>plain</w:t></w:r></w:hyperlink><w:hyperlink w:anchor=\"x\"></w:hyperlink></w:p>",
            "<w:p><w:r><w:fldChar w:fldCharType=\"begin\"/></w:r><w:r><w:instrText> HYPERLINK \"https://f.org\" </w:instrText></w:r><w:r><w:fldChar w:fldCharType=\"separate\"/></w:r><w:r><w:t>field link</w:t></w:r><w:r><w:fldChar w:fldCharType=\"end\"/></w:r></w:p>",
            "<w:p><w:fldSimple w:instr=\" HYPERLINK \\l &quot;_Toc1&quot; \"><w:r><w:t>simple</w:t></w:r></w:fldSimple><w:fldSimple w:instr=\" PAGE \"><w:r><w:t>7</w:t></w:r></w:fldSimple><w:fldSimple w:instr=\"HYPERLINK\"><w:r><w:t>bare</w:t></w:r></w:fldSimple><w:fldSimple><w:r><w:t>nofield</w:t></w:r></w:fldSimple></w:p>",
            "<w:p><w:r><w:fldChar w:fldCharType=\"begin\"/></w:r><w:r><w:instrText>TOC \\o</w:instrText></w:r><w:r><w:fldChar w:fldCharType=\"separate\"/></w:r><w:r><w:t>toc text</w:t></w:r><w:r><w:fldChar w:fldCharType=\"end\"/></w:r><w:r><w:fldChar w:fldCharType=\"weird\"/></w:r></w:p>",
            "<w:p><w:r><w:fldChar w:fldCharType=\"begin\"/></w:r><w:r><w:instrText>HYPERLINK \"https://g.org\"</w:instrText></w:r><w:r><w:t>instr only</w:t></w:r><w:r><w:fldChar w:fldCharType=\"end\"/></w:r><w:r><w:fldChar w:fldCharType=\"separate\"/></w:r><w:r><w:fldChar w:fldCharType=\"end\"/></w:r></w:p>"
        );
        let result = convert_with(&fixture, &body);
        assert_eq!(
            result.markdown,
            "# My Title\n\n# My Title\n\n[site](<https://e.com/a b>)[both](<https://e.com/a b#frag>)\n\n[jump](#my-title-1)[dangling](#nope)\n\nplain\n\n[field link](https://f.org)\n\n[simple](#my-title)7barenofield\n\ntoc text\n"
        );
        // Only PAGE and TOC are lost; every HYPERLINK form keeps its text and an
        // instruction-less `fldSimple` is not a field.
        assert_eq!(kinds(&result), [(LossKind::Fields, 2)]);
    }

    #[test]
    fn breaks_tabs_symbols_and_tracked_changes() {
        let body = format!(
            "{}{}{}{}{}",
            p(
                "<w:r><w:t>a</w:t><w:tab/><w:t>b</w:t><w:br/><w:t>c</w:t><w:noBreakHyphen/><w:softHyphen/><w:sym w:font=\"Symbol\" w:char=\"F0B7\"/><w:br w:type=\"column\"/><w:t>d</w:t></w:r>"
            ),
            p("<w:r><w:t>before</w:t><w:br w:type=\"page\"/><w:t>after</w:t></w:r>"),
            "<w:p><w:pPr><w:pageBreakBefore/></w:pPr><w:r><w:t>new page</w:t></w:r></w:p>",
            p(&format!(
                "{}{}{}{}",
                "<w:ins><w:r><w:t>inserted</w:t></w:r></w:ins>",
                "<w:del><w:r><w:delText>gone</w:delText></w:r></w:del>",
                "<w:moveFrom><w:r><w:t>moved</w:t></w:r></w:moveFrom><w:moveTo><w:r><w:rPr><w:rPrChange/></w:rPr><w:t>here</w:t></w:r></w:moveTo>",
                "<w:smartTag><w:r><w:t>S</w:t></w:r></w:smartTag><w:sdt><w:sdtContent><w:r><w:t>T</w:t></w:r></w:sdtContent></w:sdt><w:sdt/><w:proofErr/>"
            )),
            "<w:ins><w:p><w:r><w:t>block ins</w:t></w:r></w:p></w:ins><w:del><w:p><w:r><w:t>block del</w:t></w:r></w:p></w:del>"
        );
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(
            result.markdown,
            "a b\\\nc-d\n\nbefore\n\n<!-- pagebreak -->\n\nafter\n\n<!-- pagebreak -->\n\nnew page\n\ninsertedhereST\n\nblock ins\n"
        );
        assert_eq!(
            kinds(&result),
            [
                (LossKind::TrackedChanges, 7),
                (LossKind::SymbolFontCharacters, 1),
            ]
        );
    }

    #[test]
    fn tables_merges_nesting_and_alignment() {
        let cell =
            |props: &str, paras: &str| format!("<w:tc><w:tcPr>{props}</w:tcPr>{paras}</w:tc>");
        let para = |jc: &str, text: &str| {
            format!("<w:p><w:pPr><w:jc w:val=\"{jc}\"/></w:pPr><w:r><w:t>{text}</w:t></w:r></w:p>")
        };
        let nested =
            "<w:tbl><w:tr><w:tc><w:p><w:r><w:t>inner</w:t></w:r></w:p></w:tc></w:tr></w:tbl>";
        let table = format!(
            "<w:tbl><w:tr>{}{}{}</w:tr><w:tr>{}{}{}</w:tr><w:tr>{}{}</w:tr><w:tr>{}</w:tr></w:tbl>",
            cell("", &para("left", "H1")),
            cell("<w:gridSpan w:val=\"2\"/>", &para("left", "H2")),
            cell("", &para("left", "H4")),
            cell("<w:vMerge w:val=\"restart\"/>", &para("center", "a|b")),
            cell("", &para("right", "c")),
            cell("", &format!("{}{}", para("left", "p1"), para("left", "p2"))),
            cell("<w:vMerge/>", &para("left", "ignored")),
            cell("<w:hMerge/>", &para("left", "ignored")),
            cell("", &format!("{}{}", para("left", "n"), nested))
        );
        let result = convert_with(&Fixture::default(), &table);
        assert_eq!(
            result.markdown,
            "| H1 | H2 |  | H4 |\n| :---: | ---: | --- | --- |\n| a\\|b | c | p1 p2 |  |\n|  |  |  |  |\n| n inner |  |  |  |\n"
        );
        assert_eq!(
            kinds(&result),
            [
                (LossKind::MergedCells, 4),
                (LossKind::NestedTables, 1),
                (LossKind::MultiParagraphCells, 2)
            ]
        );
        assert_eq!(md("<w:tbl/>"), "");
        assert_eq!(md("<w:tbl><w:tr/></w:tbl>"), "");
    }

    #[test]
    fn table_grids_beyond_the_column_and_cell_limits_are_cut() {
        use crate::import::{MAX_CELLS, MAX_COLUMNS};
        let cell = "<w:tc><w:p><w:r><w:t>x</w:t></w:r></w:p></w:tc>";
        let wide = format!("<w:tr>{}</w:tr>", cell.repeat(MAX_COLUMNS + 1));
        let narrow = format!("<w:tr>{cell}</w:tr>").repeat(MAX_CELLS / MAX_COLUMNS + 6);
        let table = format!("<w:tbl>{wide}{narrow}</w:tbl>");
        let result = convert_with(&Fixture::default(), &table);
        let lines: Vec<&str> = result.markdown.lines().collect();
        assert_eq!(lines[0].matches('|').count(), MAX_COLUMNS + 1);
        assert_eq!(lines.len(), MAX_CELLS / MAX_COLUMNS + 1);
        assert_eq!(kinds(&result), [(LossKind::CorruptParts, 1)]);
    }

    #[test]
    fn footnotes_endnotes_and_comments_in_order() {
        let fixture = Fixture {
            footnotes: r#"<w:footnote w:type="separator" w:id="-1"><w:p><w:r><w:separator/></w:r></w:p></w:footnote>
<w:footnote w:id="1"><w:p><w:r><w:footnoteRef/></w:r><w:r><w:t xml:space="preserve"> First </w:t></w:r></w:p><w:p/><w:p><w:r><w:t>Second para</w:t></w:r></w:p></w:footnote>
<w:endnote w:id="2"><w:p><w:r><w:t>An end note</w:t></w:r></w:p></w:endnote>
<w:footnote w:id="3"/>
<w:footnote><w:p><w:r><w:t>without an id</w:t></w:r></w:p></w:footnote>"#,
            ..Fixture::default()
        };
        let body = format!(
            "{}{}{}",
            p(&format!(
                "{}{}{}",
                r("Text"),
                "<w:r><w:footnoteReference w:id=\"1\"/></w:r>",
                "<w:r><w:endnoteReference w:id=\"2\"/></w:r>"
            )),
            p(
                "<w:r><w:footnoteReference w:id=\"3\"/></w:r><w:r><w:footnoteReference w:id=\"99\"/></w:r><w:r><w:footnoteReference/></w:r>"
            ),
            "<w:p/>"
        );
        let result = convert_with(&fixture, &body);
        assert_eq!(
            result.markdown,
            "Text[^1][^2]\n\n[^3][^4]\n\n[^1]: First\n\n    Second para\n\n[^2]: An end note\n\n[^3]:\n\n[^4]:\n"
        );
    }

    #[test]
    fn equations_become_latex_or_placeholders() {
        let frac = "<m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>b</m:t></m:r></m:den></m:f>";
        let body = format!(
            "{}{}{}{}{}",
            p(&format!(
                "{}<m:oMath>{frac}</m:oMath>{}",
                r("see "),
                r(" here")
            )),
            p(&format!("<m:oMath>{frac}</m:oMath>")),
            p(&format!(
                "{}<m:oMathPara><m:oMath>{frac}</m:oMath></m:oMathPara>{}",
                r("x"),
                r("y")
            )),
            p("<m:oMath><m:zigzag/></m:oMath>"),
            p("<m:oMath><m:ctrlPr/></m:oMath>")
        );
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(
            result.markdown,
            "see $\\frac{a}{b}$ here\n\n$$\n\\frac{a}{b}\n$$\n\nx\n\n$$\n\\frac{a}{b}\n$$\n\ny\n\n[equation]\n"
        );
        assert_eq!(kinds(&result), [(LossKind::UnsupportedEquations, 1)]);
    }

    #[test]
    fn equations_stay_readable_next_to_each_other_and_in_table_cells() {
        let math = |tex: &str| format!("<m:oMath><m:r><m:t>{tex}</m:t></m:r></m:oMath>");
        let body = format!(
            "{}<w:tbl><w:tr><w:tc>{}</w:tc></w:tr></w:tbl>",
            p(&format!(
                "{}{}{}{}",
                r("see "),
                math("a"),
                math("b"),
                r(" x")
            )),
            p(&format!("{}{}", r("size "), math("|v|")))
        );
        let markdown = convert_with(&Fixture::default(), &body).markdown;
        assert_eq!(
            markdown,
            "see $a b$ x\n\n| size $\\vert v\\vert$ |\n| --- |\n"
        );
        let doc = ssw_core::markdown::parse_document(&markdown);
        let equations: Vec<&str> = doc
            .iter_blocks()
            .flat_map(|block| block.inline_groups())
            .flat_map(ssw_core::markdown::ast::iter_inlines)
            .filter_map(|inline| match &inline.kind {
                ssw_core::markdown::ast::InlineKind::InlineMath { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(equations, ["a b", "\\vert v\\vert"]);
    }

    fn drawing(extent: &str, blip: &str, descr: &str) -> String {
        format!(
            "<w:r><w:drawing><wp:inline><wp:extent {extent}/><wp:docPr id=\"1\" name=\"Picture 1\" {descr}/><a:graphic><a:graphicData><a:blip {blip}/></a:graphicData></a:graphic></wp:inline></w:drawing></w:r>"
        )
    }

    #[test]
    fn picture_extensions_come_from_a_list_of_image_formats() {
        let fixture = Fixture {
            rels: r#"<Relationship Id="rId1" Type="http://x/image" Target="media/x.exe"/>
<Relationship Id="rId2" Type="http://x/image" Target="media/dir.d/blob"/>
<Relationship Id="rId3" Type="http://x/image" Target="media/photo.PNG"/>"#,
            media: vec![
                ("word/media/x.exe", vec![1]),
                ("word/media/dir.d/blob", vec![2]),
                ("word/media/photo.PNG", vec![3]),
            ],
            ..Fixture::default()
        };
        let body = p(&format!(
            "{}{}{}",
            drawing("", "r:embed=\"rId1\"", ""),
            drawing("", "r:embed=\"rId2\"", ""),
            drawing("", "r:embed=\"rId3\"", "")
        ));
        let result = convert_with(&fixture, &body);
        let paths: Vec<&str> = result
            .assets
            .iter()
            .map(|asset| asset.relative_path.as_str())
            .collect();
        assert_eq!(
            paths,
            [
                "doc_assets/image-1.bin",
                "doc_assets/image-2.bin",
                "doc_assets/image-3.png"
            ]
        );
    }

    #[test]
    fn images_are_extracted_once_and_losses_reported() {
        let fixture = Fixture {
            rels: r#"<Relationship Id="rId1" Type="http://x/image" Target="media/image1.jpeg"/>
<Relationship Id="rId2" Type="http://x/image" Target="media/pic.emf"/>
<Relationship Id="rId3" Type="http://x/image" Target="media/missing.png"/>
<Relationship Id="rId4" Type="http://x/image" Target="https://cdn.example.com/x.png" TargetMode="External"/>"#,
            media: vec![
                ("word/media/image1.jpeg", vec![1, 2]),
                ("word/media/pic.emf", vec![3]),
            ],
            ..Fixture::default()
        };
        let body = p(&format!(
            "{}{}{}{}{}{}{}",
            drawing(
                "cx=\"1905000\" cy=\"10\"",
                "r:embed=\"rId1\"",
                "descr=\"A | [cat]\""
            ),
            drawing("cx=\"0\"", "r:embed=\"rId1\"", "title=\"T\""),
            drawing("cx=\"x\"", "r:embed=\"rId2\"", ""),
            drawing("", "r:embed=\"rId3\"", ""),
            drawing("", "r:embed=\"rId9\"", ""),
            drawing("", "r:link=\"rId4\"", ""),
            drawing("", "", "")
        ));
        let result = convert_with(&fixture, &body);
        assert_eq!(
            result.markdown,
            "![A \\| \\[cat\\]|200](doc_assets/image-1.jpg)![T](doc_assets/image-1.jpg)![](doc_assets/image-2.emf)![](https://cdn.example.com/x.png)\n"
        );
        assert_eq!(result.assets.len(), 2);
        assert_eq!(result.assets[0].relative_path, "doc_assets/image-1.jpg");
        assert_eq!(result.assets[0].bytes, [1, 2]);
        assert_eq!(
            kinds(&result),
            [
                (LossKind::VectorShapes, 1),
                (LossKind::UnsupportedImages, 1),
                (LossKind::CorruptParts, 2)
            ]
        );
    }

    #[test]
    fn text_boxes_vml_and_alternate_content() {
        let fixture = Fixture {
            rels: r#"<Relationship Id="rId1" Type="http://x/image" Target="media/i.png"/>"#,
            media: vec![("word/media/i.png", vec![9])],
            ..Fixture::default()
        };
        let txbx = "<w:txbxContent><w:p><w:r><w:t>boxed</w:t></w:r></w:p></w:txbxContent>";
        let body = format!(
            "{}{}{}{}{}{}{}",
            p(&format!(
                "{}<w:r><mc:AlternateContent><mc:Choice><w:drawing><wp:anchor><a:graphic>{txbx}</a:graphic></wp:anchor></w:drawing></mc:Choice><mc:Fallback><w:pict><v:shape><v:textbox>{txbx}</v:textbox></v:shape></w:pict></mc:Fallback></mc:AlternateContent></w:r>",
                r("host")
            )),
            p(
                "<w:r><w:pict><v:shape><v:imagedata r:id=\"rId1\" o:title=\"vml\"/></v:shape></w:pict></w:r>"
            ),
            // a picture whose relationship does not exist is dropped and reported
            p("<w:r><w:pict><v:shape><v:imagedata r:id=\"rId9\"/></v:shape></w:pict></w:r>"),
            p(
                "<w:r><w:pict><v:shape><v:textbox><w:txbxContent><w:p><w:r><w:drawing><wp:inline><a:graphic><a:graphicData/></a:graphic></wp:inline></w:drawing></w:r></w:p></w:txbxContent></v:textbox></v:shape></w:pict></w:r>"
            ),
            p("<w:r><w:pict><v:oval/></w:pict></w:r>"),
            p("<w:r><w:pict><v:shapetype/></w:pict></w:r>"),
            p(
                "<w:r><w:object><v:shape><v:imagedata o:relid=\"rId1\"/></v:shape></w:object></w:r><mc:AlternateContent/>"
            )
        );
        let result = convert_with(&fixture, &body);
        assert_eq!(
            result.markdown,
            "host\n\nboxed\n\n![vml](doc_assets/image-1.png)\n\n![](doc_assets/image-1.png)\n"
        );
        assert_eq!(
            kinds(&result),
            [
                (LossKind::TextBoxes, 2),
                (LossKind::VectorShapes, 2),
                (LossKind::CorruptParts, 1)
            ]
        );
    }

    #[test]
    fn ruby_keeps_the_base_text_and_sections_report_columns() {
        let body = format!(
            "{}{}",
            p(
                "<w:r><w:ruby><w:rt><w:r><w:t>guide</w:t></w:r></w:rt><w:rubyBase><w:r><w:t>base</w:t></w:r></w:rubyBase></w:ruby></w:r>"
            ),
            "<w:p><w:pPr><w:sectPr><w:cols w:num=\"2\"/></w:sectPr></w:pPr></w:p><w:sectPr><w:cols w:num=\"3\"/></w:sectPr>"
        );
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(result.markdown, "base\n");
        assert_eq!(
            kinds(&result),
            [(LossKind::Columns, 2), (LossKind::SectionBreaks, 1)]
        );
    }

    #[test]
    fn content_controls_and_alternate_content_at_block_level() {
        let body = format!(
            "<w:sdt><w:sdtContent>{}</w:sdtContent></w:sdt><w:sdt/><mc:AlternateContent><mc:Choice>{}</mc:Choice></mc:AlternateContent><mc:AlternateContent/><w:customXml>{}</w:customXml>",
            p(&r("sdt")),
            p(&r("choice")),
            p(&r("custom"))
        );
        assert_eq!(md(&body), "sdt\n\nchoice\n\ncustom\n");
    }

    #[test]
    fn page_breaks_rules_and_display_equations_nested_in_links_and_cells() {
        let frac = "<m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>b</m:t></m:r></m:den></m:f>";
        // the page break and the rule inside a link vanish, the link text stays
        let link = p(
            "<w:hyperlink w:anchor=\"a\"><w:r><w:t>go</w:t></w:r><w:r><w:br w:type=\"page\"/></w:r><w:r><w:pict><v:rect o:hr=\"t\"/></w:pict></w:r></w:hyperlink>",
        );
        // a display equation in a table cell cannot be a block: it stays inline in `$$`
        let table = format!(
            "<w:tbl><w:tr><w:tc><w:p><m:oMathPara><m:oMath>{frac}</m:oMath></m:oMathPara></w:p></w:tc></w:tr></w:tbl>"
        );
        assert_eq!(
            md(&format!("{link}{table}")),
            "[go](#a)\n\n| $$\\frac{a}{b}$$ |\n| --- |\n"
        );
    }

    #[test]
    fn paragraph_property_changes_are_tracked_changes() {
        let result = convert_with(
            &Fixture::default(),
            "<w:p><w:pPr><w:pPrChange w:id=\"1\"><w:pPr/></w:pPrChange></w:pPr><w:r><w:t>text</w:t></w:r></w:p>",
        );
        assert_eq!(result.markdown, "text\n");
        assert_eq!(kinds(&result), [(LossKind::TrackedChanges, 1)]);
    }

    #[test]
    fn code_paragraphs_keep_their_link_text() {
        let fixture = Fixture {
            styles: r#"<w:style w:type="paragraph" w:styleId="Code"><w:name w:val="Source Code"/></w:style>"#,
            ..Fixture::default()
        };
        let body = "<w:p><w:pPr><w:pStyle w:val=\"Code\"/></w:pPr><w:r><w:t>run()</w:t></w:r><w:hyperlink w:anchor=\"x\"><w:r><w:t>link</w:t></w:r></w:hyperlink></w:p>";
        assert_eq!(
            convert_with(&fixture, body).markdown,
            "```\nrun()link\n```\n"
        );
    }

    #[test]
    fn a_rule_that_opens_the_document_is_written_with_stars() {
        assert_eq!(
            md("<w:p><w:r><w:pict><v:rect o:hr=\"t\"/></w:pict></w:r></w:p>"),
            "***\n"
        );
    }

    #[test]
    fn alternate_content_inside_paragraphs_and_ruby_without_a_base() {
        let body = format!(
            "{}{}{}{}",
            p(
                "<mc:AlternateContent><mc:Choice Requires=\"w14\"><w:r><w:t>chosen</w:t></w:r></mc:Choice><mc:Fallback><w:r><w:t>fallback</w:t></w:r></mc:Fallback></mc:AlternateContent>"
            ),
            p(
                "<mc:AlternateContent><mc:Fallback><w:r><w:t>only fallback</w:t></w:r></mc:Fallback></mc:AlternateContent>"
            ),
            p(
                "<w:r><w:ruby><w:rt><w:r><w:t>guide</w:t></w:r></w:rt></w:ruby><w:t>tail</w:t></w:r>"
            ),
            p(
                "<w:r><w:t xml:space=\"preserve\">before </w:t><mc:AlternateContent/><w:t>after</w:t></w:r>"
            )
        );
        assert_eq!(
            md(&body),
            "chosen\n\nonly fallback\n\ntail\n\nbefore after\n"
        );
    }

    #[test]
    fn fields_without_an_instruction_or_a_result_leave_only_their_text() {
        let fld = |kind: &str| format!("<w:r><w:fldChar w:fldCharType=\"{kind}\"/></w:r>");
        let instr = |text: &str| format!("<w:r><w:instrText>{text}</w:instrText></w:r>");
        let body = format!(
            "{}{}",
            // an empty instruction names no field: the result text stays and nothing is lost
            p(&format!(
                "{}{}{}{}",
                fld("begin"),
                fld("separate"),
                r("result"),
                fld("end")
            )),
            // a link field without result text leaves nothing behind
            p(&format!(
                "{}{}{}{}",
                fld("begin"),
                instr(" HYPERLINK \"https://x.org\" "),
                fld("separate"),
                fld("end")
            ))
        );
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(result.markdown, "result\n");
        assert!(result.losses.is_empty());
    }

    #[test]
    fn instruction_text_only_counts_while_a_field_is_in_its_instruction() {
        let field = |first: &str, second: &str| {
            format!(
                "<w:p><w:r><w:fldChar w:fldCharType=\"begin\"/></w:r><w:r><w:instrText>{first}</w:instrText></w:r><w:r><w:fldChar w:fldCharType=\"separate\"/></w:r><w:r><w:instrText>{second}</w:instrText><w:t>label</w:t></w:r><w:r><w:fldChar w:fldCharType=\"end\"/></w:r></w:p>"
            )
        };
        let body = format!(
            "{}{}",
            // no field is open: the instruction is dropped, the text stays
            p(
                "<w:r><w:instrText> HYPERLINK \"https://x.org\" </w:instrText><w:t>plain</w:t></w:r>"
            ),
            // the result part of a field ignores a later instruction
            field(
                " HYPERLINK \"https://y.org\" ",
                " HYPERLINK \"https://z.org\" "
            )
        );
        assert_eq!(md(&body), "plain\n\n[label](https://y.org)\n");
    }

    #[test]
    fn content_controls_inside_table_cells() {
        let body = "<w:tbl><w:tr><w:tc><w:sdt><w:sdtContent><w:p><w:r><w:t>in sdt</w:t></w:r></w:p></w:sdtContent></w:sdt><w:sdt/></w:tc></w:tr></w:tbl>";
        assert_eq!(md(body), "| in sdt |\n| --- |\n");
    }

    #[test]
    fn cell_text_is_collected_through_insertions_moves_and_empty_paragraphs() {
        let para = |text: &str| format!("<w:p><w:r><w:t>{text}</w:t></w:r></w:p>");
        let body = format!(
            "<w:tbl><w:tr><w:tc><w:p/><w:ins>{}</w:ins><w:moveTo>{}</w:moveTo><w:sdtContent>{}</w:sdtContent></w:tc></w:tr></w:tbl>",
            para("inserted"),
            para("moved"),
            para("bare")
        );
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(result.markdown, "| inserted moved bare |\n| --- |\n");
        assert_eq!(kinds(&result), [(LossKind::MultiParagraphCells, 1)]);
    }

    #[test]
    fn a_document_without_a_body_is_empty() {
        let document = parse_xml(format!("<w:document {NS}/>").as_bytes()).unwrap();
        let result = convert_document(&Fixture::default(), &document);
        assert_eq!(result.markdown, "");
        assert!(result.losses.is_empty());
    }

    #[test]
    fn rendering_helpers() {
        assert_eq!(code_span(""), "");
        assert_eq!(code_span("a\nb"), "`a b`");
        assert_eq!(md_dest("a/b.png"), "a/b.png");
        assert_eq!(md_dest("a b(1).png"), "<a b(1).png>");
        assert_eq!(md_dest(""), "<>");
        assert_eq!(md_dest("x<y>\tz"), "<x%3Cy%3E%20z>");
        assert_eq!(escape_heading("a #"), "a \\#");
        assert_eq!(flatten_breaks("a\\\nb\nc"), "a b c");
        assert_eq!(wrap_mark("**", "**", "  "), "  ");
        assert_eq!(escape_line_start("7)"), "7\\)");
        assert_eq!(escape_line_start("1234567890. x"), "1234567890. x");
        assert_eq!(escape_line_start("####### x"), "####### x");
        assert_eq!(escape_line_start("+x"), "+x");
        assert_eq!(escape_line_start("1.x"), "1.x");
        assert_eq!(escape_line_start("2024 report"), "2024 report");
        assert_eq!(
            render_blocks(&[Block::Math("x".into()), Block::Para("a".into())]),
            "$$\nx\n$$\n\na"
        );
        assert!(has_visible(&[Inl::Raw("x".into())]));
        assert!(!has_visible(&[Inl::Break]));
    }

    /// Bullets are list 1, tasks 3 and 4; the ordered lists 5, 6 and 7 share one definition.
    const LISTS: &str = r#"<w:abstractNum w:abstractNumId="0"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/></w:lvl><w:lvl w:ilvl="1"><w:numFmt w:val="bullet"/></w:lvl></w:abstractNum>
<w:abstractNum w:abstractNumId="1"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="&#x2610;"/></w:lvl></w:abstractNum>
<w:abstractNum w:abstractNumId="2"><w:lvl w:ilvl="0"><w:numFmt w:val="bullet"/><w:lvlText w:val="&#x2611;"/></w:lvl></w:abstractNum>
<w:abstractNum w:abstractNumId="3"><w:lvl w:ilvl="0"><w:start w:val="1"/><w:numFmt w:val="decimal"/></w:lvl><w:lvl w:ilvl="1"><w:start w:val="4"/><w:numFmt w:val="decimal"/></w:lvl></w:abstractNum>
<w:num w:numId="1"><w:abstractNumId w:val="0"/></w:num><w:num w:numId="2"><w:abstractNumId w:val="0"/></w:num>
<w:num w:numId="3"><w:abstractNumId w:val="1"/></w:num><w:num w:numId="4"><w:abstractNumId w:val="2"/></w:num>
<w:num w:numId="5"><w:abstractNumId w:val="3"/></w:num><w:num w:numId="6"><w:abstractNumId w:val="3"/></w:num>
<w:num w:numId="7"><w:abstractNumId w:val="3"/><w:lvlOverride w:ilvl="0"><w:startOverride w:val="1"/></w:lvlOverride></w:num>"#;

    fn lists() -> Fixture {
        Fixture {
            styles: r#"<w:style w:type="paragraph" w:styleId="H1"><w:name w:val="heading 1"/></w:style>
<w:style w:type="paragraph" w:styleId="Q"><w:name w:val="Quote"/></w:style>
<w:style w:type="paragraph" w:styleId="Code"><w:name w:val="Source Code"/></w:style>
<w:style w:type="paragraph" w:styleId="LP"><w:name w:val="List Paragraph"/></w:style>
<w:style w:type="paragraph" w:styleId="MyBody"><w:name w:val="My Body"/><w:basedOn w:val="LP"/></w:style>
<w:style w:type="paragraph" w:styleId="LB"><w:name w:val="List Bullet"/><w:pPr><w:numPr><w:numId w:val="1"/></w:numPr></w:pPr></w:style>
<w:style w:type="paragraph" w:styleId="LB2"><w:name w:val="List Bullet 2"/><w:pPr><w:numPr><w:numId w:val="2"/></w:numPr></w:pPr></w:style>"#,
            numbering: LISTS,
            rels: r#"<Relationship Id="img" Type="http://x/image" Target="media/i.png"/>
<Relationship Id="web" Type="http://x/hyperlink" Target="https://e.org/" TargetMode="External"/>
<Relationship Id="js" Type="http://x/hyperlink" Target="JavaScript:alert(1)" TargetMode="External"/>"#,
            media: vec![("word/media/i.png", vec![9])],
            ..Fixture::default()
        }
    }

    /// A paragraph with these paragraph properties and runs.
    fn pp(props: &str, runs: &str) -> String {
        format!("<w:p><w:pPr>{props}</w:pPr>{runs}</w:p>")
    }

    fn style(id: &str, runs: &str) -> String {
        pp(&format!("<w:pStyle w:val=\"{id}\"/>"), runs)
    }

    fn item(num: u8, level: u8, runs: &str) -> String {
        let props =
            format!("<w:numPr><w:ilvl w:val=\"{level}\"/><w:numId w:val=\"{num}\"/></w:numPr>");
        pp(&props, runs)
    }

    fn list_md(paragraphs: &[String]) -> String {
        convert_with(&lists(), &paragraphs.concat()).markdown
    }

    const IMAGE: &str = "<w:r><w:drawing><wp:inline><wp:docPr id=\"1\"/><a:graphic><a:blip r:embed=\"img\"/></a:graphic></wp:inline></w:drawing></w:r>";
    const FRACTION: &str = "<m:oMath><m:f><m:num><m:r><m:t>a</m:t></m:r></m:num><m:den><m:r><m:t>b</m:t></m:r></m:den></m:f></m:oMath>";

    #[test]
    fn lists_of_one_definition_count_on_unless_the_start_is_overridden() {
        // ECMA-376 part 1, 17.9.15 and 17.9.27: list 6 continues list 5, list 7 starts over once
        let body = [
            item(5, 0, &r("a")),
            item(5, 0, &r("b")),
            item(6, 0, &r("c")),
            item(7, 0, &r("d")),
            item(7, 0, &r("e")),
        ];
        assert_eq!(list_md(&body), "1. a\n2. b\n3. c\n1) d\n2) e\n");
    }

    #[test]
    fn items_without_text_keep_their_number() {
        let deleted = "<w:numPr><w:numId w:val=\"5\"/></w:numPr><w:rPr><w:del w:id=\"1\"/></w:rPr>";
        let body = [
            item(5, 0, &r("one")),
            // a number other than 1 cannot start a list right below a line of text
            item(5, 1, &r("four")),
            item(5, 0, ""),
            item(5, 1, &r("four")),
            // the deleted paragraph mark joins this paragraph with the next one
            pp(deleted, ""),
            item(5, 0, &r("three")),
        ];
        assert_eq!(
            list_md(&body),
            "1. one\n\n   4. four\n2.\n   4. four\n3. three\n"
        );
        assert_eq!(list_md(&[item(1, 0, &r("a")), item(1, 0, "")]), "- a\n-\n");
    }

    #[test]
    fn task_boxes_in_either_state_stay_in_the_list_around_them() {
        let body = [
            item(3, 0, &r("open")),
            item(4, 0, &r("done")),
            item(1, 0, &r("plain")),
            item(3, 0, &r("open")),
        ];
        assert_eq!(
            list_md(&body),
            "- [ ] open\n- [x] done\n- plain\n- [ ] open\n"
        );
    }

    #[test]
    fn a_nested_list_does_not_change_the_marker_of_the_outer_one() {
        let body = [
            item(5, 0, &r("a")),
            item(1, 1, &r("b")),
            item(5, 0, &r("c")),
        ];
        assert_eq!(list_md(&body), "1. a\n   - b\n2. c\n");
    }

    #[test]
    fn list_styles_nest_and_list_paragraphs_continue_an_item() {
        let indented = |left: &str, runs: &str| {
            let props = format!("<w:pStyle w:val=\"LP\"/><w:ind w:{left}/>");
            pp(&props, runs)
        };
        let lines = format!("{}<w:r><w:br/></w:r>{}", r("x"), r("y"));
        let body = [
            style("LB", &r("a")),
            style("LB2", &r("b")),
            indented("left=\"1440\"", &r("in b")),
            style("LP", &lines),
            style("LB", &r("c")),
            // the paragraph changes only the level of the list its style names
            pp(
                "<w:pStyle w:val=\"LB\"/><w:numPr><w:ilvl w:val=\"1\"/></w:numPr>",
                &r("d"),
            ),
            indented("start=\"720\"", &r("in c")),
            p(&r("end")),
            style("LP", &r("alone")),
        ];
        assert_eq!(
            list_md(&body),
            "- a\n  - b\n\n    in b\n\n  x\\\n  y\n- c\n  - d\n\n  in c\n\nend\n\nalone\n"
        );
    }

    #[test]
    fn styles_based_on_list_paragraph_continue_an_item() {
        let body = [
            item(1, 0, &r("a")),
            style("MyBody", &r("b")),
            item(1, 0, &r("c")),
        ];
        assert_eq!(list_md(&body), "- a\n\n  b\n- c\n");
    }

    #[test]
    fn a_list_in_a_text_box_is_a_list_of_its_own() {
        let text_box = |content: &str| {
            format!(
                "<w:r><w:pict><v:shape><v:textbox><w:txbxContent>{content}</w:txbxContent></v:textbox></v:shape></w:pict></w:r>"
            )
        };
        let boxed = text_box(&item(1, 0, &r("boxed")));
        let host = p(&format!("{}{boxed}", r("host")));
        let after = style("LP", &r("after"));
        let cases = [
            (
                vec![host.clone(), after.clone()],
                "host\n\n- boxed\n\nafter\n",
            ),
            (
                vec![item(1, 0, &r("a")), host.clone(), after.clone()],
                "- a\n\nhost\n\n- boxed\n\nafter\n",
            ),
            // the outer list goes on with a marker of its own, and so does its text
            (
                vec![
                    item(1, 0, &r("a")),
                    host.clone(),
                    item(1, 0, &r("b")),
                    after.clone(),
                ],
                "- a\n\nhost\n\n- boxed\n* b\n\n  after\n",
            ),
            (
                vec![item(1, 0, &r("a")), host, item(1, 1, &r("b"))],
                "- a\n\nhost\n\n- boxed\n* b\n",
            ),
            // the number after the boxed one
            (
                vec![
                    item(5, 0, &r("a")),
                    p(&format!(
                        "{}{}",
                        r("host"),
                        text_box(&item(7, 0, &r("boxed")))
                    )),
                    item(5, 0, &r("b")),
                ],
                "1. a\n\nhost\n\n1. boxed\n2) b\n",
            ),
            // the lists of two boxes, and a box without text
            (
                vec![p(&format!(
                    "{}{boxed}{}",
                    r("host"),
                    text_box(&format!("{}{after}", item(1, 0, &r("c"))))
                ))],
                "host\n\n- boxed\n* c\n\n  after\n",
            ),
            (
                vec![item(1, 0, &format!("{}{}", r("a"), text_box(""))), after],
                "- a\n\n  after\n",
            ),
        ];
        for (body, want) in cases {
            assert_eq!(list_md(&body), want);
        }
    }

    #[test]
    fn a_list_in_a_text_box_of_an_item_nests_in_the_item() {
        let host = |text: &str, content: &str| {
            format!(
                "{text}<w:r><w:pict><v:shape><v:textbox><w:txbxContent>{content}</w:txbxContent></v:textbox></v:shape></w:pict></w:r>"
            )
        };
        let boxed = item(1, 0, &r("boxed"));
        let bullet = item(1, 0, &host(&r("a"), &boxed));
        let last = item(1, 0, &r("b"));
        let cases = [
            // the outer list and its text go on
            (
                vec![bullet.clone(), style("LP", &r("after")), last.clone()],
                "- a\n  - boxed\n\n  after\n- b\n",
            ),
            (
                vec![
                    item(5, 0, &r("a")),
                    item(5, 0, &host(&r("b"), &item(7, 0, &r("boxed")))),
                    item(5, 0, &r("c")),
                ],
                "1. a\n2. b\n   1. boxed\n3. c\n",
            ),
            // a nested outer item does not join the boxed list
            (
                vec![bullet, item(1, 1, &r("deep")), last.clone()],
                "- a\n  - boxed\n  * deep\n- b\n",
            ),
            // only the number 1 can follow a line of text
            (
                vec![item(1, 0, &host(&r("a"), &item(5, 1, &r("x"))))],
                "- a\n\n  4. x\n",
            ),
            (vec![item(1, 0, &host("", &boxed))], "-\n  - boxed\n"),
            // lines of a boxed item, and text that ends the boxed list
            (
                vec![
                    item(
                        1,
                        0,
                        &host(
                            &r("a"),
                            &format!("{boxed}{}{}", style("LP", &r("more")), p(&r("text"))),
                        ),
                    ),
                    last.clone(),
                ],
                "- a\n  - boxed\n\n    more\n\ntext\n\n- b\n",
            ),
            // every item of the boxed list nests
            (
                vec![
                    item(1, 0, &host(&r("a"), &format!("{boxed}{boxed}"))),
                    last.clone(),
                ],
                "- a\n  - boxed\n  - boxed\n- b\n",
            ),
            // an empty paragraph often holds the box
            (
                vec![item(1, 0, &r("a")), p(&host("", &boxed)), last],
                "- a\n  - boxed\n- b\n",
            ),
            (
                vec![
                    p(&host(&r("a"), &boxed)),
                    p(&host("", &boxed)),
                    item(1, 1, &r("b")),
                ],
                "a\n\n- boxed\n  - boxed\n* b\n",
            ),
        ];
        for (body, want) in cases {
            assert_eq!(list_md(&body), want);
        }
    }

    #[test]
    fn monospace_items_headings_and_quotes_keep_their_structure() {
        let mono = rp("<w:rFonts w:ascii=\"Consolas\"/>", "x");
        let body = [
            item(1, 0, &mono),
            style("H1", &mono),
            style("Q", &mono),
            p(&mono),
        ];
        assert_eq!(list_md(&body), "- `x`\n\n# `x`\n\n> `x`\n\n```\nx\n```\n");
    }

    #[test]
    fn equations_stay_inside_list_items() {
        let body = [item(5, 0, FRACTION), item(5, 0, &r("b")), p(FRACTION)];
        assert_eq!(
            list_md(&body),
            "1. $\\frac{a}{b}$\n2. b\n\n$$\n\\frac{a}{b}\n$$\n"
        );
    }

    #[test]
    fn code_paragraphs_keep_tabs_blank_lines_and_pictures() {
        let body = [
            style("Code", ""),
            style("Code", &format!("<w:r><w:tab/></w:r>{}", r("a\tb"))),
            style("Code", ""),
            style("Code", &r("  ")),
            style("Code", &format!("{}{IMAGE}", r("c"))),
            style("Code", IMAGE),
            style("Code", &r("d")),
            style("Code", ""),
            p(&format!(
                "{}<w:r><w:tab/></w:r>{}",
                r("e"),
                rp("<w:b/>", "f\t")
            )),
        ];
        assert_eq!(
            list_md(&body),
            "```\n\ta\tb\n\n\nc\n```\n\n![](doc_assets/image-1.png)\n\n![](doc_assets/image-1.png)\n\n```\nd\n```\n\ne **f**\n"
        );
    }

    #[test]
    fn empty_paragraphs_with_a_line_are_rules() {
        let border =
            |side: &str, style: &str| format!("<w:pBdr><w:{side} w:val=\"{style}\"/></w:pBdr>");
        let body = [
            pp(&border("bottom", "single"), &r("text")),
            pp(&border("bottom", "single"), ""),
            pp(&border("top", "single"), ""),
            pp(&border("bottom", "nil"), ""),
            pp(&border("left", "single"), ""),
            p(&r("end")),
        ];
        assert_eq!(list_md(&body), "text\n\n---\n\n---\n\nend\n");
    }

    #[test]
    fn line_breaks_at_the_ends_of_a_paragraph_are_dropped() {
        let br = "<w:r><w:br/></w:r>";
        let body = [
            p(&format!("{br}{}{br}{br}", r("a"))),
            p(&format!("{}{br}{}", r("b"), r("c"))),
        ];
        assert_eq!(list_md(&body), "a\n\nb\\\nc\n");
    }

    #[test]
    fn later_lines_of_a_paragraph_do_not_turn_it_into_a_heading_or_table() {
        let lines = |a: &str, b: &str| p(&format!("{}<w:r><w:br/></w:r>{}", r(a), r(b)));
        let cases = [
            ("a", "--", "a\\\n\\--\n"),
            ("a", "=", "a\\\n\\=\n"),
            ("a", "- - -", "a\\\n\\- - -\n"),
            ("a | b", ":-- | --:", "a | b\\\n\\:-- | --:\n"),
            ("a | b", "|--|--|", "a | b\\\n\\|--|--|\n"),
            ("a", "--b", "a\\\n--b\n"),
        ];
        for (first, second, want) in cases {
            assert_eq!(md(&lines(first, second)), want);
        }
    }

    #[test]
    fn strikethrough_wins_over_underline() {
        let body = p(&rp("<w:strike/><w:u w:val=\"single\"/>", "x"));
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(result.markdown, "~~x~~\n");
        assert_eq!(kinds(&result), [(LossKind::Underline, 1)]);
    }

    #[test]
    fn fields_nested_in_an_instruction_belong_to_it() {
        let fld = |kind: &str| format!("<w:r><w:fldChar w:fldCharType=\"{kind}\"/></w:r>");
        let instr = |text: &str| format!("<w:r><w:instrText>{text}</w:instrText></w:r>");
        let body = p(&[
            fld("begin"),
            instr(" HYPERLINK \""),
            fld("begin"),
            instr(" DOCPROPERTY Site "),
            fld("separate"),
            r("https://n.org/"),
            fld("end"),
            instr("\" \\l \"part\" \\o \"Screen tip\" "),
            fld("separate"),
            r("label"),
            fld("end"),
            r(" end"),
        ]
        .concat());
        let result = convert_with(&Fixture::default(), &body);
        assert_eq!(result.markdown, "[label](https://n.org/#part) end\n");
        assert_eq!(kinds(&result), [(LossKind::Fields, 1)]);
    }

    #[test]
    fn linked_pictures_keep_the_link_and_script_links_are_dropped() {
        let picture = |click: &str| {
            IMAGE.replace(
                "<wp:docPr id=\"1\"/>",
                &format!("<wp:docPr id=\"1\"><a:hlinkClick r:id=\"{click}\"/></wp:docPr>"),
            )
        };
        let link =
            |id: &str, runs: &str| format!("<w:hyperlink r:id=\"{id}\">{runs}</w:hyperlink>");
        let image = "![](doc_assets/image-1.png)";
        let cases = [
            (picture("web"), format!("[{image}](https://e.org/)\n")),
            (picture("js"), format!("{image}\n")),
            (picture("gone"), format!("{image}\n")),
            (
                link("web", &picture("web")),
                format!("[{image}](https://e.org/)\n"),
            ),
            (link("js", &r("text")), "text\n".to_string()),
        ];
        for (runs, want) in cases {
            assert_eq!(list_md(&[p(&runs)]), want, "{runs}");
        }
    }

    #[test]
    fn pictures_in_text_boxes_appear_once() {
        let vml = "<w:r><w:pict><v:shape><v:imagedata r:id=\"img\"/></v:shape></w:pict></w:r>";
        let boxes = [
            format!(
                "<w:r><w:drawing><wp:anchor><a:graphic><w:txbxContent>{}</w:txbxContent></a:graphic></wp:anchor></w:drawing></w:r>",
                p(IMAGE)
            ),
            format!(
                "<w:r><w:pict><v:shape><v:textbox><w:txbxContent>{}</w:txbxContent></v:textbox></v:shape></w:pict></w:r>",
                p(vml)
            ),
        ];
        for text_box in boxes {
            assert_eq!(
                list_md(&[p(&text_box)]),
                "![](doc_assets/image-1.png)\n",
                "{text_box}"
            );
        }
    }

    #[test]
    fn links_find_headings_in_text_boxes_and_headings_without_letters() {
        let mark = |name: &str| format!("<w:bookmarkStart w:id=\"1\" w:name=\"{name}\"/>");
        let link = |name: &str| {
            p(&format!(
                "<w:hyperlink w:anchor=\"{name}\">{}</w:hyperlink>",
                r("go")
            ))
        };
        let text_box = format!(
            "<w:r><w:pict><v:shape><v:textbox><w:txbxContent>{}</w:txbxContent></v:textbox></v:shape></w:pict></w:r>",
            style("H1", &format!("{}{}", mark("inner"), r("T")))
        );
        let body = [
            style("H1", &format!("{}{}{text_box}", mark("host"), r("T"))),
            style("H1", &format!("{}{}", mark("after"), r("T"))),
            style("H1", &format!("{}{}", mark("emoji"), r("😀"))),
            link("host"),
            link("inner"),
            link("after"),
            link("emoji"),
        ];
        // GitHub drops the emoji from the anchor, and the editor finds that heading by `#`
        assert_eq!(
            list_md(&body),
            "# T\n\n# T\n\n# T\n\n# 😀\n\n[go](#t)\n\n[go](#t-1)\n\n[go](#t-2)\n\n[go](#)\n"
        );
    }

    #[test]
    fn links_count_every_heading_of_the_same_title() {
        let target = "<w:bookmarkStart w:id=\"1\" w:name=\"here\"/>";
        let body = [
            format!(
                "<w:tbl><w:tr><w:tc>{}</w:tc></w:tr></w:tbl>",
                style("H1", &r("T"))
            ),
            style("H1", ""),
            format!(
                "<w:sdt><w:sdtContent>{}</w:sdtContent></w:sdt>",
                style("H1", &r("T"))
            ),
            style("H1", &format!("{target}{}", r("T"))),
            p(&format!(
                "<w:hyperlink w:anchor=\"here\">{}</w:hyperlink>",
                r("go")
            )),
        ];
        assert_eq!(
            list_md(&body),
            "| T |\n| --- |\n\n# T\n\n# T\n\n[go](#t-1)\n"
        );
    }

    #[test]
    fn table_rows_and_cells_survive_wrappers_merges_and_tracked_changes() {
        let cell = |props: &str, text: &str| {
            format!("<w:tc><w:tcPr>{props}</w:tcPr>{}</w:tc>", p(&r(text)))
        };
        let row = |props: &str, cells: &[String]| {
            format!("<w:tr><w:trPr>{props}</w:trPr>{}</w:tr>", cells.concat())
        };
        let sdt = |content: &str| {
            format!("<w:sdt><w:sdtPr/><w:sdtContent>{content}</w:sdtContent></w:sdt>")
        };
        let picture = IMAGE.replace(
            "<wp:docPr id=\"1\"/>",
            "<wp:extent cx=\"190500\"/><wp:docPr id=\"1\" descr=\"x|y*\"/>",
        );
        let table = format!(
            "<w:tbl>{}{}{}{}{}</w:tbl>",
            row(
                "",
                &[
                    cell("<w:hMerge w:val=\"restart\"/>", "A"),
                    cell("<w:hMerge/>", "")
                ]
            ),
            sdt(&row("", &[sdt(&cell("", "B")), cell("", "C")])),
            row("<w:del w:id=\"1\"/>", &[cell("", "gone")]),
            row(
                "<w:ins w:id=\"2\"/>",
                &[
                    format!("<w:tc><w:customXml>{}</w:customXml></w:tc>", p(&r("D"))),
                    format!("<w:tc>{}</w:tc>", p(&picture))
                ]
            ),
            row("<w:gridBefore w:val=\"1\"/>", &[cell("", "E")])
        );
        let result = convert_with(&lists(), &table);
        assert_eq!(
            result.markdown,
            "| A |  |\n| --- | --- |\n| B | C |\n| D | ![x\\\\|y\\*\\|20](doc_assets/image-1.png) |\n|  | E |\n"
        );
        assert_eq!(
            kinds(&result),
            [(LossKind::MergedCells, 2), (LossKind::TrackedChanges, 2)]
        );
    }

    #[test]
    fn notes_escape_block_syntax_and_may_refer_to_each_other() {
        let fixture = Fixture {
            footnotes: r#"<w:footnote w:id="1"><w:p><w:r><w:t>2019. See</w:t></w:r><w:r><w:footnoteReference w:id="2"/></w:r></w:p></w:footnote>
<w:footnote w:id="2"><w:p><w:r><w:t># b</w:t></w:r><w:r><w:footnoteReference w:id="1"/></w:r></w:p></w:footnote>"#,
            ..Fixture::default()
        };
        let reference = "<w:r><w:footnoteReference w:id=\"1\"/></w:r>";
        let body = p(&format!("{}{reference}{reference}", r("x")));
        assert_eq!(
            convert_with(&fixture, &body).markdown,
            "x[^1][^1]\n\n[^1]: 2019\\. See[^2]\n\n[^2]: \\# b[^1]\n"
        );
    }

    fn zip(parts: &[(&str, &str)]) -> Vec<u8> {
        let mut writer = crate::ooxml::PackageWriter::new();
        for (name, content) in parts {
            writer.add(name, content.as_bytes());
        }
        writer.finish().unwrap()
    }

    #[test]
    fn rejects_files_that_are_not_docx() {
        use std::io::Write;

        assert_eq!(
            import_docx(b"{\\rtf1 hi}", "x").unwrap_err(),
            ImportError::WrongFormat {
                expected: "DOCX",
                detected: "an RTF document"
            }
        );
        assert_eq!(
            import_docx(b"", "x").unwrap_err(),
            ImportError::WrongFormat {
                expected: "DOCX",
                detected: "an unknown file type"
            }
        );
        let truncated = import_docx(b"PK\x03\x04junk", "x").unwrap_err().to_string();
        assert!(
            truncated.starts_with("the document is corrupt: not a valid ZIP package: "),
            "{truncated}"
        );
        // a password-protected package is an OLE file wrapping an `EncryptedPackage` stream
        let mut compound = cfb::CompoundFile::create(std::io::Cursor::new(Vec::new())).unwrap();
        let mut stream = compound.create_stream("/EncryptedPackage").unwrap();
        stream.write_all(b"data").unwrap();
        drop(stream);
        compound.flush().unwrap();
        assert_eq!(
            import_docx(&compound.into_inner().into_inner(), "x").unwrap_err(),
            ImportError::Encrypted
        );
        let odt = zip(&[("mimetype", "application/vnd.oasis.opendocument.text")]);
        assert_eq!(
            import_docx(&odt, "x").unwrap_err(),
            ImportError::WrongFormat {
                expected: "DOCX",
                detected: "an OpenDocument document"
            }
        );
        let xlsx = zip(&[("xl/workbook.xml", "<x/>")]);
        assert_eq!(
            import_docx(&xlsx, "x").unwrap_err(),
            ImportError::WrongFormat {
                expected: "DOCX",
                detected: "a spreadsheet"
            }
        );
        let pptx = zip(&[("ppt/presentation.xml", "<x/>")]);
        assert_eq!(
            import_docx(&pptx, "x").unwrap_err(),
            ImportError::WrongFormat {
                expected: "DOCX",
                detected: "a presentation"
            }
        );
        let empty = zip(&[("readme.txt", "hi")]);
        assert_eq!(
            import_docx(&empty, "x").unwrap_err(),
            ImportError::Corrupt("the package has no main document part".to_string())
        );
        let not_xml = zip(&[("word/document.xml", "   ")]);
        assert_eq!(
            import_docx(&not_xml, "x").unwrap_err(),
            ImportError::Corrupt("the main document part is empty or not XML".to_string())
        );
    }

    #[test]
    fn imports_a_package_with_all_parts() {
        let w = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://x/styles" Target="styles.xml"/><Relationship Id="rId2" Type="http://x/comments" Target="comments.xml"/><Relationship Id="rId3" Type="http://x/header" Target="header1.xml"/><Relationship Id="rId4" Type="http://x/footer" Target="footer1.xml"/><Relationship Id="rId5" Type="http://x/header" Target="missing.xml"/><Relationship Id="rId6" Type="http://x/numbering" Target="numbering.xml"/><Relationship Id="rId7" Type="http://x/footnotes" Target="footnotes.xml"/><Relationship Id="rId8" Type="http://x/endnotes" Target="endnotes.xml"/></Relationships>"#;
        let root = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://x/officeDocument" Target="/word/document.xml"/></Relationships>"#;
        let document = format!(
            "<w:document {w}><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p></w:body></w:document>"
        );
        let comments =
            format!("<w:comments {w}><w:comment w:id=\"0\"/><w:comment w:id=\"1\"/></w:comments>");
        let header = format!("<w:hdr {w}><w:p><w:r><w:t>Head</w:t></w:r></w:p></w:hdr>");
        let footer = format!("<w:ftr {w}><w:p/></w:ftr>");
        let styles = format!("<w:styles {w}/>");
        let numbering = "<w:numbering";
        let notes = format!("<w:footnotes {w}/>");
        let bytes = zip(&[
            ("_rels/.rels", root),
            ("word/document.xml", &document),
            ("word/_rels/document.xml.rels", rels),
            ("word/comments.xml", &comments),
            ("word/header1.xml", &header),
            ("word/footer1.xml", &footer),
            ("word/styles.xml", &styles),
            ("word/numbering.xml", numbering),
            ("word/footnotes.xml", &notes),
            ("word/endnotes.xml", &notes),
        ]);
        let result = import_docx(&bytes, "report").unwrap();
        assert_eq!(result.markdown, "Hello\n");
        assert_eq!(
            kinds(&result),
            [
                (LossKind::HeadersFooters, 1),
                (LossKind::Comments, 2),
                (LossKind::CorruptParts, 1)
            ]
        );
        // Without relationships the main part falls back to word/document.xml.
        let bare = zip(&[("word/document.xml", &document)]);
        assert_eq!(import_docx(&bare, "x").unwrap().markdown, "Hello\n");
    }

    #[test]
    fn truncated_main_part_is_salvaged_and_reported() {
        let w = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
        let document = format!("<w:document {w}><w:body><w:p><w:r><w:t>Kept");
        let bytes = zip(&[("word/document.xml", &document)]);
        let result = import_docx(&bytes, "x").unwrap();
        assert_eq!(result.markdown, "Kept\n");
        assert_eq!(kinds(&result), [(LossKind::CorruptParts, 1)]);
    }

    #[test]
    fn packages_with_too_many_entries_are_too_large() {
        let names: Vec<String> = (0..=crate::ooxml::MAX_ENTRIES)
            .map(|i| format!("f{i}.txt"))
            .collect();
        let parts: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "")).collect();
        let limit = crate::ooxml::MAX_ENTRIES;
        assert_eq!(
            import_docx(&zip(&parts), "x").unwrap_err(),
            ImportError::TooLarge(format!("{} entries (limit {limit})", limit + 1))
        );
    }

    /// A ZIP of stored parts in which the first byte of `damaged` (the full content of one part)
    /// is flipped: reading that part fails its checksum.
    fn zip_with_damaged_part(parts: &[(&str, &str)], damaged: &str) -> Vec<u8> {
        use std::io::Write;

        let mut writer = zip::ZipWriter::new(std::io::Cursor::new(Vec::new()));
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        for (name, content) in parts {
            writer.start_file(*name, options).unwrap();
            writer.write_all(content.as_bytes()).unwrap();
        }
        let mut bytes = writer.finish().unwrap().into_inner();
        let at = bytes
            .windows(damaged.len())
            .position(|window| window == damaged.as_bytes())
            .unwrap();
        bytes[at] ^= 0xFF;
        bytes
    }

    #[test]
    fn unreadable_and_unparsable_parts_are_reported_by_name() {
        let w = r#"xmlns:w="http://schemas.openxmlformats.org/wordprocessingml/2006/main""#;
        let document = format!(
            "<w:document {w}><w:body><w:p><w:r><w:t>Hello</w:t></w:r></w:p></w:body></w:document>"
        );
        let rels = r#"<Relationships xmlns="http://schemas.openxmlformats.org/package/2006/relationships"><Relationship Id="rId1" Type="http://x/styles" Target="styles.xml"/></Relationships>"#;
        let styles = format!("<w:styles {w}/>");
        let loss_detail = |result: &ImportResult| {
            assert_eq!(kinds(result), [(LossKind::CorruptParts, 1)]);
            result.losses[0].detail.clone()
        };

        // a styles part whose data fails its checksum
        let bytes = zip_with_damaged_part(
            &[
                ("word/document.xml", &document),
                ("word/_rels/document.xml.rels", rels),
                ("word/styles.xml", &styles),
            ],
            &styles,
        );
        let result = import_docx(&bytes, "x").unwrap();
        assert_eq!(result.markdown, "Hello\n");
        assert_eq!(loss_detail(&result).as_deref(), Some("word/styles.xml"));

        // a relationships part that cannot be read, and one that is not XML
        let bytes = zip_with_damaged_part(
            &[
                ("word/document.xml", &document),
                ("word/_rels/document.xml.rels", rels),
            ],
            rels,
        );
        let result = import_docx(&bytes, "x").unwrap();
        assert_eq!(result.markdown, "Hello\n");
        assert_eq!(
            loss_detail(&result).as_deref(),
            Some("word/_rels/document.xml.rels")
        );
        let bytes = zip(&[
            ("word/document.xml", &document),
            ("word/_rels/document.xml.rels", "<Relationships>"),
        ]);
        let result = import_docx(&bytes, "x").unwrap();
        assert_eq!(result.markdown, "Hello\n");
        assert_eq!(
            loss_detail(&result).as_deref(),
            Some("word/_rels/document.xml.rels")
        );
    }
}
