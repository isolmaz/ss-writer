//! Markdown emission shared by the `.doc` and `.odt` importers: inline merging and escaping,
//! blocks, list items, quotes, code blocks, footnote definitions and pipe tables.

use ssw_core::markdown::ast::HighlightColor;

/// CommonMark reads no more than nine digits as the number of a list item.
pub(crate) const MAX_NUMBER: u32 = 999_999_999;

/// Character formatting that Markdown can express.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Fmt {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    /// `~x~`
    pub underline: bool,
    /// `==x==` (yellow) or `=={color}x==`.
    pub highlight: Option<HighlightColor>,
    /// Monospace text, written as a code span.
    pub code: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Inline {
    Text(String, Fmt),
    Break,
    /// Already-formatted Markdown (footnote references, images, placeholders).
    Raw(String),
    Link {
        url: String,
        kids: Vec<Inline>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Block {
    Heading(u8, String),
    Para(String),
    PageBreak,
    /// Horizontal rule.
    Rule,
    /// Rendered paragraphs of a block quote, separated by blank lines.
    Quote(String),
    /// Verbatim lines of a fenced code block.
    Code(String),
    Item {
        level: u8,
        marker: String,
        text: String,
    },
    /// Another block of the list item above that has this level, as finished Markdown.
    Continued {
        level: u8,
        text: String,
    },
    /// Pipe table; `align` has one entry per column (missing entries mean no alignment).
    Table {
        rows: Vec<Vec<String>>,
        align: Vec<Align>,
    },
}

/// Horizontal alignment of a table column: `---`, `:--`, `:-:` or `--:`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum Align {
    #[default]
    None,
    Left,
    Center,
    Right,
}

/// The alignment of each column of a table: the one most of the column's non-empty cells have,
/// over all rows (`aligns[row][column]` belongs to `cells[row][column]`). A tie, for instance a
/// centered header above left-aligned body cells, means no alignment.
pub(crate) fn majority_alignments(cells: &[Vec<String>], aligns: &[Vec<Align>]) -> Vec<Align> {
    const ALL: [Align; 4] = [Align::None, Align::Left, Align::Center, Align::Right];
    let columns = cells.iter().map(Vec::len).max().unwrap_or(0);
    (0..columns)
        .map(|column| {
            let mut votes = [0usize; 4];
            for (row, row_aligns) in cells.iter().zip(aligns) {
                if row.get(column).is_some_and(|text| !text.is_empty()) {
                    votes[row_aligns.get(column).copied().unwrap_or_default() as usize] += 1;
                }
            }
            let top = votes.iter().copied().max().unwrap_or(0);
            let mut best = ALL.iter().filter(|a| votes[**a as usize] == top);
            match (best.next(), best.next()) {
                (Some(&only), None) if top > 0 => only,
                _ => Align::None,
            }
        })
        .collect()
}

impl Align {
    fn delimiter(self) -> &'static str {
        match self {
            Align::None => "---",
            Align::Left => ":--",
            Align::Center => ":-:",
            Align::Right => "--:",
        }
    }
}

enum Atom {
    Text(String, Fmt),
    Break,
    Raw(String),
}

impl Atom {
    fn first_char(&self) -> Option<char> {
        match self {
            Atom::Text(s, _) | Atom::Raw(s) => s.chars().next(),
            Atom::Break => Some('\n'),
        }
    }

    fn last_char(&self) -> Option<char> {
        match self {
            Atom::Text(s, _) | Atom::Raw(s) => s.chars().next_back(),
            Atom::Break => Some('\n'),
        }
    }
}

/// CommonMark punctuation for the flanking rules: everything that is neither a letter, a digit
/// nor white space (Unicode P and S categories included).
fn is_punct(c: char) -> bool {
    !c.is_alphanumeric() && !c.is_whitespace() && !c.is_control()
}

/// Splits a marked run into `(before, marked, after, delimiters_allowed)` so that its
/// delimiters are valid CommonMark emphasis. A closing run that follows punctuation must be
/// followed by white space or punctuation, and an opening run that precedes punctuation must
/// follow white space or punctuation; the boundary punctuation therefore moves outside the
/// delimiters when a letter or digit sits on the other side (`**學生—**證` becomes
/// `**學生**—證`). A run that is punctuation only, or a code span, which cannot give up its
/// backticks, is written without delimiters in that case.
///
/// `core` has no leading or trailing white space; `before` and `after` are the characters next
/// to it in the output (`None` or white space when no letter or digit touches the delimiters).
/// The DOCX, RTF and HTML importers use this same function.
pub(crate) fn flank(
    core: &str,
    code: bool,
    before: Option<char>,
    after: Option<char>,
) -> (&str, &str, &str, bool) {
    let word = |c: Option<char>| c.is_some_and(|c| !c.is_whitespace() && !is_punct(c));
    if code {
        return (
            &core[..0],
            core,
            &core[core.len()..],
            !word(before) && !word(after),
        );
    }
    let head = if word(before) {
        core.len() - core.trim_start_matches(is_punct).len()
    } else {
        0
    };
    let rest = &core[head..];
    let tail = if word(after) {
        rest.len() - rest.trim_end_matches(is_punct).len()
    } else {
        0
    };
    let cut = rest.len() - tail;
    (&core[..head], &rest[..cut], &rest[cut..], cut > 0)
}

/// Reads emphasis back from Markdown with the editor's parser, for the importer round-trip tests.
#[cfg(test)]
pub(crate) mod probe {
    use ssw_core::markdown::ast::{Inline, InlineKind};

    /// The flag letter of an emphasis node: `b` strong, `i` emphasis, `s` strike, `u` underline,
    /// `h` highlight.
    fn flag(kind: &InlineKind) -> Option<char> {
        match kind {
            InlineKind::Strong => Some('b'),
            InlineKind::Emphasis => Some('i'),
            InlineKind::Strikethrough => Some('s'),
            InlineKind::Underline => Some('u'),
            InlineKind::Highlight { .. } => Some('h'),
            _ => None,
        }
    }

    fn walk(src: &str, nodes: &[Inline], flags: &str, out: &mut Vec<(char, String)>) {
        for node in nodes {
            let text = match &node.kind {
                InlineKind::Text => node.range.get(src).unwrap_or("").to_string(),
                InlineKind::Escape => node.content.get(src).unwrap_or("").to_string(),
                InlineKind::Entity { decoded } => decoded.clone(),
                InlineKind::Code { text } => text.clone(),
                InlineKind::HardBreak | InlineKind::SoftBreak => "\n".to_string(),
                _ => String::new(),
            };
            let own = flags.to_string();
            out.extend(text.chars().map(|c| (c, own.clone())));
            let mut inner: Vec<char> = flags.chars().collect();
            inner.extend(flag(&node.kind));
            inner.sort_unstable();
            let inner: String = inner.into_iter().collect();
            walk(src, &node.children, &inner, out);
        }
    }

    /// The text of the first paragraph-like block of `md` grouped into runs of equal emphasis:
    /// `(text, flags)` with flags sorted alphabetically (`""` for plain text).
    pub(crate) fn runs(md: &str) -> Vec<(String, String)> {
        let document = ssw_core::markdown::parse_document(md);
        let mut chars = Vec::new();
        for block in &document.blocks {
            walk(md, &block.inlines, "", &mut chars);
        }
        let mut runs: Vec<(String, String)> = Vec::new();
        for (c, flags) in chars {
            match runs.last_mut() {
                Some((text, last)) if *last == flags => text.push(c),
                _ => runs.push((c.to_string(), flags)),
            }
        }
        runs
    }

    /// `runs` as owned pairs, for comparing with [`runs`].
    pub(crate) fn expect(runs: &[(&str, &str)]) -> Vec<(String, String)> {
        runs.iter()
            .map(|(text, flags)| ((*text).to_string(), (*flags).to_string()))
            .collect()
    }
}

/// Where inline text is going; decides how breaks and `|` are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Ctx {
    Body,
    Heading,
    Cell,
}

/// Whether the `&` in front of `rest` starts a character reference (`&amp;`, `&#x41;`).
pub(crate) fn entity_like(rest: &str) -> bool {
    let name = rest.strip_prefix('#').unwrap_or(rest).as_bytes();
    // no reference has a longer name
    let len = name
        .iter()
        .take(32)
        .take_while(|c| c.is_ascii_alphanumeric())
        .count();
    len > 0 && name.get(len) == Some(&b';')
}

/// Makes finished Markdown the content of a table cell. A reader of the table removes one backslash
/// before every pipe of a cell, also in code, and only then reads the Markdown in it. So each pipe
/// gets exactly one, whatever is before it, and the text must not go through here twice.
pub(crate) fn escape_pipes(markdown: &str) -> String {
    markdown.replace('|', "\\|")
}

pub(crate) fn escape_text(s: &str, ctx: Ctx) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut prev = None;
    let mut chars = s.char_indices().peekable();
    while let Some((at, c)) = chars.next() {
        let next = chars.peek().map(|&(_, n)| n);
        match c {
            '\\' | '`' | '*' | '[' | ']' | '<' | '>' | '~' | '$' => {
                out.push('\\');
                out.push(c);
            }
            '=' if prev == Some('=') || next == Some('=') => out.push_str("\\="),
            '&' if entity_like(&s[at + 1..]) => out.push_str("\\&"),
            '|' if ctx == Ctx::Cell => out.push_str("\\|"),
            '_' => {
                let word = |c: Option<char>| c.is_some_and(char::is_alphanumeric);
                if word(prev) && word(next) {
                    out.push('_');
                } else {
                    out.push_str("\\_");
                }
            }
            '\n' | '\r' => out.push(' '),
            _ => out.push(c),
        }
        prev = Some(c);
    }
    out
}

fn is_blank(a: &Atom) -> bool {
    match a {
        Atom::Break => true,
        Atom::Text(s, _) => s.trim().is_empty(),
        Atom::Raw(_) => false,
    }
}

fn atoms_of(inl: &[Inline], ctx: Ctx, out: &mut Vec<Atom>) {
    for i in inl {
        match i {
            Inline::Text(s, f) => match out.last_mut() {
                Some(Atom::Text(prev, pf)) if pf == f => prev.push_str(s),
                _ => out.push(Atom::Text(s.clone(), *f)),
            },
            Inline::Break => out.push(Atom::Break),
            Inline::Raw(r) => out.push(Atom::Raw(r.clone())),
            Inline::Link { url, kids } => {
                let inner = render(kids, ctx);
                let label = if inner.trim().is_empty() {
                    escape_text(url, Ctx::Body)
                } else {
                    inner
                };
                out.push(Atom::Raw(format!("[{label}]({})", md_dest(url))));
            }
        }
    }
}

/// Renders inline nodes to Markdown; leading and trailing blanks and breaks are trimmed.
pub(crate) fn render_inlines(inl: &[Inline], ctx: Ctx) -> String {
    let markdown = render(inl, ctx);
    if ctx == Ctx::Cell {
        escape_pipes(&markdown)
    } else {
        markdown
    }
}

/// `render_inlines` before the pipes of a table cell are escaped.
fn render(inl: &[Inline], ctx: Ctx) -> String {
    let mut atoms = Vec::new();
    atoms_of(inl, ctx, &mut atoms);
    while atoms.last().is_some_and(is_blank) {
        atoms.pop();
    }
    let lead = atoms.iter().take_while(|a| is_blank(a)).count();
    atoms.drain(..lead);
    if let Some(Atom::Text(s, _)) = atoms.first_mut() {
        *s = s.trim_start().to_string();
    }
    if let Some(Atom::Text(s, _)) = atoms.last_mut() {
        *s = s.trim_end().to_string();
    }
    let mut out = String::new();
    for (i, a) in atoms.iter().enumerate() {
        match a {
            Atom::Break => out.push_str(match ctx {
                Ctx::Cell => "<br>",
                Ctx::Heading => " ",
                Ctx::Body => "\\\n",
            }),
            Atom::Raw(r) => out.push_str(r),
            Atom::Text(s, f) => {
                let core = s.trim();
                if core.is_empty() {
                    out.push_str(&escape_text(s, Ctx::Body));
                    continue;
                }
                let lead = &s[..s.len() - s.trim_start().len()];
                let trail = &s[s.trim_end().len()..];
                let formatted =
                    f.highlight.is_some() || f.strike || f.underline || f.bold || f.italic;
                let before = if lead.is_empty() {
                    i.checked_sub(1).and_then(|p| atoms[p].last_char())
                } else {
                    Some(' ')
                };
                let after = if trail.is_empty() {
                    atoms.get(i + 1).and_then(Atom::first_char)
                } else {
                    Some(' ')
                };
                let (pre, inner, post, marked) = if formatted {
                    flank(core, f.code, before, after)
                } else {
                    (&core[..0], core, &core[core.len()..], true)
                };
                let body = if f.code {
                    code_span(inner)
                } else {
                    escape_text(inner, Ctx::Body)
                };
                // outermost mark first
                let highlight = f.highlight.map(|c| {
                    if c == HighlightColor::Yellow {
                        "==".to_string()
                    } else {
                        format!("=={{{}}}", c.name())
                    }
                });
                let marks = [
                    (highlight, "=="),
                    (f.strike.then(|| "~~".to_string()), "~~"),
                    (f.underline.then(|| "~".to_string()), "~"),
                    (f.bold.then(|| "**".to_string()), "**"),
                    (f.italic.then(|| "*".to_string()), "*"),
                ];
                out.push_str(&escape_text(lead, Ctx::Body));
                out.push_str(&escape_text(pre, Ctx::Body));
                if marked {
                    for (open, _) in &marks {
                        out.push_str(open.as_deref().unwrap_or(""));
                    }
                }
                out.push_str(&body);
                if marked {
                    for (open, close) in marks.iter().rev() {
                        if open.is_some() {
                            out.push_str(close);
                        }
                    }
                }
                out.push_str(&escape_text(post, Ctx::Body));
                out.push_str(&escape_text(trail, Ctx::Body));
            }
        }
    }
    out
}

/// Escapes every line of a paragraph that would be read as the start of a block construct. The
/// indentation of a line has no meaning and is dropped.
pub(crate) fn escape_block_starts(s: &str) -> String {
    s.split('\n')
        .map(|line| escape_line_start(line.trim_start_matches([' ', '\t'])))
        .collect::<Vec<_>>()
        .join("\n")
}

fn escape_line_start(s: &str) -> String {
    let marker_ends = |rest: &str| rest.is_empty() || rest.starts_with([' ', '\t']);
    if s.starts_with('#') || s.strip_prefix(['-', '+']).is_some_and(marker_ends) {
        return format!("\\{s}");
    }
    if !s.is_empty() && s.chars().all(|c| matches!(c, '-' | '=')) {
        return format!("\\{s}");
    }
    let digits = s.chars().take_while(char::is_ascii_digit).count();
    if (1..=9).contains(&digits) {
        let (number, rest) = s.split_at(digits);
        if rest.strip_prefix(['.', ')']).is_some_and(marker_ends) {
            return format!("{number}\\{rest}");
        }
    }
    s.to_string()
}

/// A trailing `#` would be read as the closing sequence of the ATX heading.
pub(crate) fn escape_heading(text: &str) -> String {
    match text.strip_suffix('#') {
        Some(rest) => format!("{rest}\\#"),
        None => text.to_string(),
    }
}

pub(crate) fn join_cell(paras: Vec<String>) -> String {
    paras.join("<br>")
}

/// The last item of one level of the list that is being written.
#[derive(Debug)]
pub(crate) struct OpenItem {
    pub level: u8,
    /// Column of the marker.
    indent: usize,
    /// Column of the markers of nested items.
    pub nested: usize,
    number: Option<u32>,
    /// The list the item belongs to in the imported document.
    list: String,
    alternate: bool,
    /// Its list has ended: see [`close_list`].
    pub closed: bool,
}

/// Ends the list of `open`. The next item, whatever its level, starts a list of its own with the
/// other marker, without which Markdown would join the two.
pub(crate) fn close_list(open: &mut Vec<OpenItem>) {
    open.truncate(1);
    if let Some(item) = open.first_mut() {
        item.level = 0;
        item.closed = true;
    }
}

/// Puts the ended list `inner` into the last item of `open`: the lists around that item go on, and
/// a deeper item starts a list of its own beside `inner`.
pub(crate) fn nest_list(open: &mut Vec<OpenItem>, inner: Vec<OpenItem>) {
    if let Some(host) = open.last()
        && !host.closed
    {
        let (level, column) = (host.level.saturating_add(1), host.nested);
        open.extend(inner.into_iter().map(|item| OpenItem {
            level,
            indent: item.indent + column,
            nested: item.nested + column,
            ..item
        }));
    }
}

/// Column of the next item and whether it needs the alternate marker (`)` for `.`, `*` for `-`).
/// `open` holds the items it can continue or nest in; nested items stand at least `min_nesting`
/// columns behind their parent.
///
/// An item nests under the last one of a lower level, whatever the distance: deeper indentation
/// would make it a paragraph or an indented code block. Another marker starts a list of its own.
/// Markdown numbers the items of a list on from its first one, so a number that does not follow
/// the one before needs that; so does a bullet of another `list` (an empty name fits any list).
pub(crate) fn place_item(
    open: &mut Vec<OpenItem>,
    level: u8,
    number: Option<u32>,
    list: &str,
    min_nesting: usize,
) -> (usize, bool) {
    while open.last().is_some_and(|o| o.level > level) {
        open.pop();
    }
    let (indent, alternate) = match open.pop_if(|o| o.closed || o.level == level) {
        Some(last) => {
            let alternate = match (last.number, number) {
                (Some(_), Some(_)) | (None, None) if last.closed => !last.alternate,
                (Some(before), Some(n)) => last.alternate != (before.checked_add(1) != Some(n)),
                (None, None) => {
                    let named = !last.list.is_empty() && !list.is_empty();
                    last.alternate != (named && last.list != list)
                }
                _ => false,
            };
            (last.indent, alternate)
        }
        None => (open.last().map_or(0, |parent| parent.nested), false),
    };
    // the marker and the space behind it
    let width = number.map_or(2, |n| n.to_string().len() + 2);
    open.push(OpenItem {
        level,
        indent,
        nested: indent + width.max(min_nesting),
        number,
        list: list.to_string(),
        alternate,
        closed: false,
    });
    (indent, alternate)
}

/// Column of a further paragraph of the item of this level; `open` keeps the items around it.
pub(crate) fn continue_item(open: &mut Vec<OpenItem>, level: u8) -> usize {
    let outer = open.iter().filter(|item| item.level <= level).count();
    open.truncate(outer.max(1));
    open.last().map_or(0, |item| item.nested)
}

/// Whether the rendered `list` can follow a line of text without a blank line between them:
/// inside a paragraph CommonMark starts no empty item and no number but 1.
pub(crate) fn interrupts_paragraph(list: &str) -> bool {
    let list = list.trim_start();
    ["- ", "* ", "1. ", "1) "]
        .iter()
        .any(|marker| list.starts_with(marker))
}

pub(crate) fn blocks_to_string(blocks: &[Block]) -> String {
    let mut out = String::new();
    let mut prev_item = false;
    let mut open: Vec<OpenItem> = Vec::new();
    for (i, b) in blocks.iter().enumerate() {
        let is_item = matches!(b, Block::Item { .. } | Block::Continued { .. });
        let below_text = !matches!(
            i.checked_sub(1).map(|above| &blocks[above]),
            Some(Block::Item { text, .. }) if text.is_empty()
        );
        let apart = match b {
            Block::Item {
                level,
                marker,
                text,
            } => {
                below_text
                    && open.last().is_some_and(|parent| parent.level < *level)
                    && !interrupts_paragraph(format!("{marker} {text}").trim_end())
            }
            _ => true,
        };
        if i > 0 {
            out.push_str(if prev_item && !apart { "\n" } else { "\n\n" });
        }
        prev_item = is_item;
        if !is_item {
            open.clear();
        }
        match b {
            Block::Heading(n, t) => {
                out.push_str(&"#".repeat(usize::from(*n)));
                out.push(' ');
                out.push_str(t);
            }
            Block::Para(t) => out.push_str(&escape_block_starts(t)),
            Block::PageBreak => out.push_str("<!-- pagebreak -->"),
            // a first line `---` would open front matter that lasts until the next rule
            Block::Rule if i == 0 && blocks.len() > 1 => out.push_str("***"),
            Block::Rule => out.push_str("---"),
            Block::Quote(text) => {
                let lines: Vec<String> = text
                    .split('\n')
                    .map(|l| {
                        if l.is_empty() {
                            ">".to_string()
                        } else {
                            format!("> {l}")
                        }
                    })
                    .collect();
                out.push_str(&lines.join("\n"));
            }
            Block::Code(text) => {
                let fence = "`".repeat(longest_backtick_run(text).max(2) + 1);
                out.push_str(&fence);
                out.push('\n');
                out.push_str(text.trim_end_matches('\n'));
                out.push('\n');
                out.push_str(&fence);
            }
            Block::Item {
                level,
                marker,
                text,
            } => {
                let number = marker.strip_suffix('.').and_then(|n| n.parse().ok());
                let (indent, alternate) = place_item(&mut open, *level, number, "", 4);
                let marker = if alternate {
                    marker.replace('.', ")")
                } else {
                    marker.clone()
                };
                let cont = " ".repeat(indent + marker.len() + 1);
                out.push_str(&cont[..indent]);
                out.push_str(&marker);
                if !text.is_empty() {
                    out.push(' ');
                }
                for (n, line) in text.split('\n').enumerate() {
                    if n > 0 {
                        out.push('\n');
                        if !line.is_empty() {
                            out.push_str(&cont);
                        }
                    }
                    out.push_str(line);
                }
            }
            Block::Continued { level, text } => {
                let pad = " ".repeat(continue_item(&mut open, *level));
                for (n, line) in text.split('\n').enumerate() {
                    if n > 0 {
                        out.push('\n');
                    }
                    if !line.is_empty() {
                        out.push_str(&pad);
                        out.push_str(line);
                    }
                }
            }
            Block::Table { rows, align } => out.push_str(&render_table(rows, align)),
        }
    }
    out
}

pub(crate) fn longest_backtick_run(text: &str) -> usize {
    let (mut longest, mut run) = (0, 0);
    for c in text.chars() {
        if c == '`' {
            run += 1;
            longest = longest.max(run);
        } else {
            run = 0;
        }
    }
    longest
}

/// An inline code span; the fence is longer than any backtick run inside.
fn code_span(text: &str) -> String {
    let text: String = text
        .chars()
        .map(|c| if matches!(c, '\n' | '\r') { ' ' } else { c })
        .collect();
    let fence = "`".repeat(longest_backtick_run(&text) + 1);
    if text.starts_with(['`', ' ']) || text.ends_with(['`', ' ']) {
        format!("{fence} {text} {fence}")
    } else {
        format!("{fence}{text}{fence}")
    }
}

/// A link destination, in angle brackets when it contains characters that end a bare one.
pub(crate) fn md_dest(dest: &str) -> String {
    let mut encoded = String::with_capacity(dest.len() + 2);
    for (at, c) in dest.char_indices() {
        match c {
            '<' => encoded.push_str("%3C"),
            '>' => encoded.push_str("%3E"),
            '\n' | '\t' => encoded.push_str("%20"),
            '\\' => encoded.push_str("\\\\"),
            '&' if entity_like(&dest[at + 1..]) => encoded.push_str("\\&"),
            c => encoded.push(c),
        }
    }
    if !dest.is_empty() && !dest.contains([' ', '(', ')', '<', '>', '\n', '\t']) {
        encoded
    } else {
        format!("<{encoded}>")
    }
}

/// `![alt](dest)` or, with a display width in pixels, `![alt|width](dest)`.
pub(crate) fn image_markdown(alt: &str, dest: &str, width: Option<u32>) -> String {
    // an unescaped `|300` at the end of the alt text would be read as the width
    let alt = escape_text(alt, Ctx::Cell);
    match width {
        Some(w) => format!("![{alt}|{w}]({})", md_dest(dest)),
        None => format!("![{alt}]({})", md_dest(dest)),
    }
}

/// `[^label]: body` with continuation lines indented by four spaces, ending in a newline.
pub(crate) fn footnote_definition(label: &str, body: &str) -> String {
    let mut lines = body.trim().lines();
    let first = lines.next().unwrap_or("");
    let mut out = format!("[^{label}]: {first}").trim_end().to_string();
    out.push('\n');
    for line in lines {
        if !line.is_empty() {
            out.push_str("    ");
            out.push_str(line);
        }
        out.push('\n');
    }
    out
}

pub(crate) fn render_table(rows: &[Vec<String>], align: &[Align]) -> String {
    let ncols = rows.iter().map(Vec::len).max().unwrap_or(0).max(1);
    let mut out = String::new();
    for (i, r) in rows.iter().enumerate() {
        out.push('|');
        for c in 0..ncols {
            out.push(' ');
            out.push_str(r.get(c).map_or("", String::as_str));
            out.push_str(" |");
        }
        out.push('\n');
        if i == 0 {
            out.push('|');
            for c in 0..ncols {
                out.push(' ');
                out.push_str(align.get(c).copied().unwrap_or_default().delimiter());
                out.push_str(" |");
            }
            out.push('\n');
        }
    }
    out.truncate(out.trim_end().len());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn t(s: &str) -> Inline {
        Inline::Text(s.into(), Fmt::default())
    }

    fn bold(s: &str) -> Inline {
        Inline::Text(
            s.into(),
            Fmt {
                bold: true,
                ..Fmt::default()
            },
        )
    }

    #[test]
    fn escapes_markdown_syntax() {
        let cases: [(&str, Ctx, &str); 12] = [
            ("a*b_c_d [x]", Ctx::Body, "a\\*b_c_d \\[x\\]"),
            ("a|b", Ctx::Cell, "a\\|b"),
            ("a|b", Ctx::Body, "a|b"),
            (
                "snake_ _lead trail_",
                Ctx::Body,
                "snake\\_ \\_lead trail\\_",
            ),
            ("1 == 2 = 3", Ctx::Body, "1 \\=\\= 2 = 3"),
            (
                "cost $5 `x` <y> ~z~",
                Ctx::Body,
                "cost \\$5 \\`x\\` \\<y\\> \\~z\\~",
            ),
            ("two\nlines\r!", Ctx::Body, "two lines !"),
            ("back\\slash", Ctx::Body, "back\\\\slash"),
            ("", Ctx::Body, ""),
            ("plain", Ctx::Heading, "plain"),
            (
                "&amp; &#x41; &#; AT&T; R&D &",
                Ctx::Body,
                "\\&amp; \\&#x41; &#; AT\\&T; R&D &",
            ),
            (
                "&aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa;",
                Ctx::Body,
                "&aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa;",
            ),
        ];
        for (input, ctx, want) in cases {
            assert_eq!(escape_text(input, ctx), want, "{input:?}");
        }
    }

    #[test]
    fn block_start_escapes() {
        let cases: [(&str, &str); 17] = [
            ("# t", "\\# t"),
            ("-\tx", "\\-\tx"),
            ("-x", "-x"),
            ("1.", "1\\."),
            ("2)\tx", "2\\)\tx"),
            ("a\\\n# b\\\n1. c", "a\\\n\\# b\\\n1\\. c"),
            ("a\\\n   - b", "a\\\n\\- b"),
            ("- x", "\\- x"),
            ("+ x", "\\+ x"),
            ("-", "\\-"),
            ("+", "\\+"),
            ("---", "\\---"),
            ("===", "\\==="),
            ("1. foo", "1\\. foo"),
            ("12) foo", "12\\) foo"),
            ("1.5 apples", "1.5 apples"),
            ("", ""),
        ];
        for (input, want) in cases {
            assert_eq!(escape_block_starts(input), want, "{input:?}");
        }
        assert_eq!(
            escape_block_starts("1234567890. x"),
            "1234567890. x",
            "ten digits is not a list marker"
        );
    }

    #[test]
    fn inline_formatting_merges_and_trims() {
        let f = |b, i, s| Fmt {
            bold: b,
            italic: i,
            strike: s,
            ..Fmt::default()
        };
        let inl = vec![
            Inline::Break,
            Inline::Text("  ".into(), Fmt::default()),
            Inline::Text("Hello ".into(), f(true, false, false)),
            Inline::Text("world".into(), f(true, false, false)),
            t(" and "),
            Inline::Text("both".into(), f(true, true, false)),
            Inline::Text(" gone ".into(), f(false, false, true)),
            Inline::Break,
            Inline::Raw("![i](x.png)".into()),
            Inline::Break,
            t("  "),
        ];
        assert_eq!(
            render_inlines(&inl, Ctx::Body),
            "**Hello world** and ***both*** ~~gone~~ \\\n![i](x.png)"
        );
        assert_eq!(
            render_inlines(&inl, Ctx::Cell),
            "**Hello world** and ***both*** ~~gone~~ <br>![i](x.png)"
        );
        assert_eq!(
            render_inlines(&[t("a"), Inline::Break, t("b")], Ctx::Heading),
            "a b"
        );
        assert_eq!(render_inlines(&[], Ctx::Body), "");
        // whitespace-only formatted runs keep their spacing without markers
        assert_eq!(
            render_inlines(
                &[
                    t("a"),
                    Inline::Text(" ".into(), f(true, false, false)),
                    t("b")
                ],
                Ctx::Body
            ),
            "a b"
        );
    }

    #[test]
    fn links_use_text_or_url_as_label() {
        let link = Inline::Link {
            url: "http://x.org/a_b".into(),
            kids: vec![bold("see"), t(" this")],
        };
        assert_eq!(
            render_inlines(&[t("go "), link], Ctx::Body),
            "go [**see** this](http://x.org/a_b)"
        );
        let empty = Inline::Link {
            url: "http://x.org/a_b".into(),
            kids: vec![t("  ")],
        };
        assert_eq!(
            render_inlines(&[empty], Ctx::Body),
            "[http://x.org/a_b](http://x.org/a_b)"
        );
    }

    #[test]
    fn renders_blocks() {
        let blocks = vec![
            Block::Heading(2, "Title".into()),
            Block::Para("1. not a list".into()),
            Block::Item {
                level: 0,
                marker: "-".into(),
                text: "one\ncont".into(),
            },
            Block::Item {
                level: 1,
                marker: "1.".into(),
                text: "nested".into(),
            },
            Block::PageBreak,
            Block::Table {
                rows: vec![vec!["a".into(), "b".into()], vec!["c".into()]],
                align: Vec::new(),
            },
        ];
        assert_eq!(
            blocks_to_string(&blocks),
            "## Title\n\n1\\. not a list\n\n- one\n  cont\n    1. nested\n\n<!-- pagebreak -->\n\n| a | b |\n| --- | --- |\n| c |  |"
        );
        assert_eq!(blocks_to_string(&[]), "");
        assert_eq!(render_table(&[], &[]), "");
        let rows = [vec![
            "a".to_string(),
            "b".to_string(),
            "c".to_string(),
            "d".to_string(),
        ]];
        assert_eq!(
            render_table(&rows, &[Align::Left, Align::Center, Align::Right]),
            "| a | b | c | d |\n| :-- | :-: | --: | --- |"
        );
        assert_eq!(join_cell(vec!["a".into(), "b".into()]), "a<br>b");
    }

    #[test]
    fn underline_highlight_and_code_marks() {
        let fmt = |f: Fmt, s: &str| render_inlines(&[Inline::Text(s.into(), f)], Ctx::Body);
        let base = Fmt::default();
        assert_eq!(
            fmt(
                Fmt {
                    underline: true,
                    ..base
                },
                "hi"
            ),
            "~hi~"
        );
        assert_eq!(
            fmt(
                Fmt {
                    highlight: Some(HighlightColor::Yellow),
                    ..base
                },
                "x"
            ),
            "==x=="
        );
        assert_eq!(
            fmt(
                Fmt {
                    highlight: Some(HighlightColor::Blue),
                    ..base
                },
                " x "
            ),
            "=={blue}x=="
        );
        let all = Fmt {
            bold: true,
            italic: true,
            strike: true,
            underline: false,
            highlight: Some(HighlightColor::Red),
            code: false,
        };
        assert_eq!(fmt(all, "x"), "=={red}~~***x***~~==");
        assert_eq!(fmt(Fmt { code: true, ..base }, "a`b"), "``a`b``");
        assert_eq!(fmt(Fmt { code: true, ..base }, "`x"), "`` `x ``");
        assert_eq!(
            fmt(
                Fmt {
                    code: true,
                    bold: true,
                    ..base
                },
                "a*b"
            ),
            "**`a*b`**"
        );
        assert_eq!(fmt(Fmt { code: true, ..base }, " x "), "`x`");
        let inner = [
            t("a"),
            Inline::Text(" x ".into(), Fmt { code: true, ..base }),
            t("b"),
        ];
        assert_eq!(render_inlines(&inner, Ctx::Body), "a `x` b");
        assert_eq!(fmt(Fmt { code: true, ..base }, "a\nb"), "`a b`");
        let cell = render_inlines(
            &[Inline::Text("a|b".into(), Fmt { code: true, ..base })],
            Ctx::Cell,
        );
        assert_eq!(cell, "`a\\|b`");
    }

    /// The text of every strong node CommonMark finds in `md`.
    fn strong_texts(md: &str) -> Vec<String> {
        use ssw_core::markdown::ast::{Inline as Node, InlineKind};
        fn walk(src: &str, nodes: &[Node], out: &mut Vec<String>) {
            for node in nodes {
                if matches!(node.kind, InlineKind::Strong) {
                    out.push(node.content.get(src).unwrap_or("").to_string());
                }
                walk(src, &node.children, out);
            }
        }
        let document = ssw_core::markdown::parse_document(md);
        let mut out = Vec::new();
        for block in &document.blocks {
            walk(md, &block.inlines, &mut out);
        }
        out
    }

    #[test]
    fn delimiters_are_always_valid_commonmark() {
        let strong = |s: &str| {
            Inline::Text(
                s.into(),
                Fmt {
                    bold: true,
                    ..Fmt::default()
                },
            )
        };
        let code_strong = |s: &str| {
            Inline::Text(
                s.into(),
                Fmt {
                    bold: true,
                    code: true,
                    ..Fmt::default()
                },
            )
        };
        let cases: [(Vec<Inline>, &str, Vec<&str>); 10] = [
            // a closing run after punctuation must not touch a letter: the dash moves out
            (
                vec![strong("\u{570b}\u{7acb}\u{2014}"), t("\u{5b78}\u{751f}")],
                "**\u{570b}\u{7acb}**\u{2014}\u{5b78}\u{751f}",
                vec!["\u{570b}\u{7acb}"],
            ),
            // and an opening run before punctuation must not follow a letter
            (
                vec![t("\u{5b78}\u{751f}"), strong("\u{2014}\u{570b}\u{7acb}")],
                "\u{5b78}\u{751f}\u{2014}**\u{570b}\u{7acb}**",
                vec!["\u{570b}\u{7acb}"],
            ),
            (vec![t("a"), strong("(x)"), t("b")], "a(**x**)b", vec!["x"]),
            // only punctuation: no delimiters
            (
                vec![t("a"), strong("\u{2014}"), t("b")],
                "a\u{2014}b",
                vec![],
            ),
            (vec![strong("\u{2014}"), t("b")], "\u{2014}b", vec![]),
            // a code span cannot give up its backticks
            (vec![t("a"), code_strong("x"), t("b")], "a`x`b", vec![]),
            (
                vec![t("a "), code_strong("x"), t(" b")],
                "a **`x`** b",
                vec!["`x`"],
            ),
            // punctuation next to white space, punctuation or the edges is fine as written
            (vec![t("("), strong("x"), t(")")], "(**x**)", vec!["x"]),
            (
                vec![t("a "), strong("!x?"), t(" b")],
                "a **!x?** b",
                vec!["!x?"],
            ),
            (
                vec![strong("\u{2014}x\u{2014}")],
                "**\u{2014}x\u{2014}**",
                vec!["\u{2014}x\u{2014}"],
            ),
        ];
        for (inlines, want, strongs) in cases {
            let md = render_inlines(&inlines, Ctx::Body);
            assert_eq!(md, want);
            assert_eq!(strong_texts(&md), strongs, "{md}");
        }
    }

    #[test]
    fn items_nest_by_level_and_keep_their_numbers() {
        let item = |level: u8, marker: &str| Block::Item {
            level,
            marker: marker.into(),
            text: "x".into(),
        };
        let cases: [(&[(u8, &str)], &str); 7] = [
            // levels without a parent do not indent
            (&[(2, "-"), (3, "-"), (1, "-")], "- x\n    - x\n- x"),
            (&[(0, "-"), (2, "-"), (2, "-")], "- x\n    - x\n    - x"),
            // a nested item starts behind its parent's marker
            (&[(0, "100."), (1, "-")], "100. x\n     - x"),
            // a list that starts over needs the other delimiter
            (
                &[(0, "1."), (0, "2."), (0, "1."), (0, "2."), (0, "1.")],
                "1. x\n2. x\n1) x\n2) x\n1. x",
            ),
            // a nested list does not interrupt the numbers around it
            (
                &[(0, "1."), (1, "1."), (1, "7."), (0, "2."), (1, "1.")],
                "1. x\n    1. x\n    7) x\n2. x\n    1. x",
            ),
            (&[(0, "1."), (0, "-"), (0, "1.")], "1. x\n- x\n1. x"),
            // only the number 1 starts a list right below a line of text
            (
                &[(0, "-"), (1, "4."), (1, "5.")],
                "- x\n\n    4. x\n    5. x",
            ),
        ];
        for (items, want) in cases {
            let blocks: Vec<Block> = items.iter().map(|&(l, m)| item(l, m)).collect();
            assert_eq!(blocks_to_string(&blocks), want, "{items:?}");
        }
        // an item without text; its nested list follows on the next line
        let empty = |level: u8, marker: &str| Block::Item {
            level,
            marker: marker.into(),
            text: String::new(),
        };
        let blocks = [item(0, "1."), empty(0, "2."), item(1, "4."), empty(1, "5.")];
        assert_eq!(blocks_to_string(&blocks), "1. x\n2.\n    4. x\n    5.");
        // `-` right below the text would make it a heading
        assert_eq!(
            blocks_to_string(&[item(0, "-"), empty(1, "-")]),
            "- x\n\n    -"
        );
        // further blocks of the nested and of the outer item keep their own indentation
        let more = |level: u8| Block::Continued {
            level,
            text: "```\n  y\n\n# z\n```".into(),
        };
        let blocks = [item(0, "1."), item(1, "-"), more(1), more(0), item(0, "2.")];
        assert_eq!(
            blocks_to_string(&blocks),
            "1. x\n    - x\n\n        ```\n          y\n\n        # z\n        ```\n\n    ```\n      y\n\n    # z\n    ```\n2. x"
        );
        // a paragraph between two items ends the list
        let blocks = [item(0, "-"), Block::Para("p".into()), item(1, "-")];
        assert_eq!(blocks_to_string(&blocks), "- x\n\np\n\n- x");
    }

    #[test]
    fn a_leading_rule_does_not_open_front_matter() {
        let blocks = [Block::Rule, Block::Para("a".into()), Block::Rule];
        assert_eq!(blocks_to_string(&blocks), "***\n\na\n\n---");
        assert_eq!(blocks_to_string(&[Block::Rule]), "---");
    }

    #[test]
    fn pipes_of_images_and_links_do_not_end_a_cell() {
        let image = Inline::Raw(image_markdown("a|b", "i.png", Some(30)));
        let link = Inline::Link {
            url: "http://x.org/?a|b".into(),
            kids: vec![t("c|d")],
        };
        let cell = render_inlines(&[image, t(" "), link], Ctx::Cell);
        // without the backslash of the cell the alternative text has an escaped pipe, no width
        assert_eq!(cell, r"![a\\|b\|30](i.png) [c\|d](http://x.org/?a\|b)");
    }

    #[test]
    fn a_backslash_before_a_pipe_survives_in_a_cell() {
        // GitHub shows each of these cells as the text of the source.
        let code = Fmt {
            code: true,
            ..Fmt::default()
        };
        for (text, fmt, want) in [
            (r"a\|b", code, r"`a\\|b`"),
            (r"a\\|b", code, r"`a\\\|b`"),
            (r"a|b", code, r"`a\|b`"),
            (r"a\|b", Fmt::default(), r"a\\\|b"),
            (r"a|b", Fmt::default(), r"a\|b"),
        ] {
            let span = Inline::Text(text.into(), fmt);
            assert_eq!(render_inlines(std::slice::from_ref(&span), Ctx::Cell), want);
            let link = Inline::Link {
                url: "u".into(),
                kids: vec![span],
            };
            assert_eq!(
                render_inlines(&[link], Ctx::Cell),
                format!("[{want}](u)"),
                "escaped once inside a link too"
            );
        }
    }

    #[test]
    fn columns_take_the_majority_alignment() {
        use Align::{Center, Left, None as Plain, Right};
        let cells: Vec<Vec<String>> = [
            ["h", "h", "h", "h", ""],
            ["a", "b", "c", "d", ""],
            ["a", "", "c", "d", ""],
        ]
        .iter()
        .map(|row| row.iter().map(|s| (*s).to_string()).collect())
        .collect();
        let aligns = [
            vec![Center, Center, Right, Left, Right],
            vec![Center, Plain, Right, Left, Right],
            vec![Center, Left, Plain, Plain, Right],
        ];
        // column 1: center x3; 2: center, none (an empty cell does not vote); 3: right, right, none;
        // 4: left, left, none; 5: only empty cells
        assert_eq!(
            majority_alignments(&cells, &aligns),
            [Center, Plain, Right, Left, Plain]
        );
        assert_eq!(majority_alignments(&cells, &[]), [Plain; 5]);
        assert!(majority_alignments(&[], &[]).is_empty());
    }

    #[test]
    fn quote_code_and_rule_blocks() {
        let blocks = vec![
            Block::Quote("a\n\nb".into()),
            Block::Code("let x = 1;\n``` fence\n".into()),
            Block::Rule,
            Block::Code("x".into()),
            Block::Item {
                level: 0,
                marker: "-".into(),
                text: "one\n\ntwo".into(),
            },
        ];
        assert_eq!(
            blocks_to_string(&blocks),
            "> a\n>\n> b\n\n````\nlet x = 1;\n``` fence\n````\n\n---\n\n```\nx\n```\n\n- one\n\n  two"
        );
    }

    #[test]
    fn destinations_images_and_footnotes() {
        let dests = [
            ("http://x/a", "http://x/a"),
            ("\\\\srv\\_a", "\\\\\\\\srv\\\\_a"),
            ("?a=1&b=2&lt;3", "?a=1&b=2\\&lt;3"),
            ("a b", "<a b>"),
            ("a(b)", "<a(b)>"),
            ("", "<>"),
            ("x<y>\tz", "<x%3Cy%3E%20z>"),
            ("a\nb", "<a%20b>"),
        ];
        for (dest, want) in dests {
            assert_eq!(md_dest(dest), want, "{dest:?}");
        }
        assert_eq!(
            image_markdown("a [b]\\|\nc", "p q.png", Some(30)),
            "![a \\[b\\]\\\\\\| c|30](<p q.png>)"
        );
        assert_eq!(image_markdown("x", "i.png", None), "![x](i.png)");
        assert_eq!(
            footnote_definition("1", " first  \nsecond\n\nthird \n"),
            "[^1]: first\n    second\n\n    third\n"
        );
        assert_eq!(footnote_definition("2", ""), "[^2]:\n");
        let link = Inline::Link {
            url: "a b".into(),
            kids: vec![t("x")],
        };
        assert_eq!(render_inlines(&[link], Ctx::Body), "[x](<a b>)");
    }

    #[test]
    fn probe_names_every_emphasis_kind_and_reads_leaf_text() {
        use probe::{expect, runs};
        let cases: [(&str, &[(&str, &str)]); 10] = [
            ("**b**", &[("b", "b")]),
            ("*i*", &[("i", "i")]),
            ("~~s~~", &[("s", "s")]),
            ("~u~", &[("u", "u")]),
            ("==h==", &[("h", "h")]),
            ("**~~x~~**", &[("x", "bs")]),
            ("~~**x**~~", &[("x", "bs")]),
            // escapes, entities and code spans contribute their text, not their markup
            ("a\\*b", &[("a*b", "")]),
            ("a&amp;b", &[("a&b", "")]),
            ("`c`", &[("c", "")]),
        ];
        for (markdown, want) in cases {
            assert_eq!(runs(markdown), expect(want), "{markdown:?}");
        }
    }
}
