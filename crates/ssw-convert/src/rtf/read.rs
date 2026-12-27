//! RTF → Markdown.
//!
//! A tokenizer feeds an interpreter that keeps a stack of group states (character formatting,
//! paragraph properties, destination). Text is decoded through the active code page
//! (`\ansicpg`, per-font `\fcharset`, `\'hh`) or `\uN` with `\uc` fallback skipping (lone
//! surrogates become U+FFFD). Unknown starred destinations are skipped. The reader never
//! panics on malformed input: unbalanced groups, truncated escapes and absurd nesting are
//! tolerated.

use std::collections::{HashMap, HashSet};
use std::mem::discriminant;
use std::rc::Rc;

use ssw_core::markdown::ast::HighlightColor;

use crate::assets::is_unsafe_link;
use crate::doc::fields::hyperlink;
use crate::doc::md::{self, Align, Block, Ctx, Fmt, Inline, MAX_NUMBER};
use crate::docx::styles::{MAX_CHAIN, is_mono_font, is_quote_style};
use crate::import::{Asset, ImportError, ImportResult, LossKind, fit_table};
use crate::odt::styles::highlight_from_hex;

use super::write::CODE_END;

/// Group nesting beyond this depth is ignored (the groups are still balanced).
const MAX_DEPTH: usize = 256;
/// Counter of the list items that name no list (`\ls`).
const NO_LIST: i32 = -1;
/// Twips of one CSS pixel.
const TWIPS_PER_PX: i64 = 15;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Dest {
    Body,
    Skip,
    FontTable,
    ColorTable,
    Stylesheet,
    Pict,
    /// Shape properties of a picture: pairs of a name and a value.
    PictProps,
    PropName,
    PropValue,
    Footnote,
    FldInst,
    ListTable,
    ListOverrides,
    PnText,
}

#[derive(Debug, Clone)]
struct State {
    dest: Dest,
    bold: bool,
    italic: bool,
    ul: bool,
    strike: bool,
    hidden: bool,
    /// Deleted by a tracked change.
    deleted: bool,
    /// Superscript or subscript.
    shifted: bool,
    highlight: Option<HighlightColor>,
    uc: usize,
    font: i32,
    group_start: bool,
    star: bool,
    outline: Option<u8>,
    style: Option<i32>,
    ls: Option<i32>,
    ilvl: usize,
    intbl: bool,
    align: Align,
    /// Left indent in twips.
    left: i32,
    /// The paragraph has a line above or below it.
    ruled: bool,
    /// The paragraph has a background color.
    shaded: bool,
    /// The space below the paragraph is [`CODE_END`].
    code_end: bool,
    /// Destination of the HYPERLINK field whose result this group is part of.
    link: Option<Rc<str>>,
}

impl State {
    fn root() -> Self {
        State {
            dest: Dest::Body,
            bold: false,
            italic: false,
            ul: false,
            strike: false,
            hidden: false,
            deleted: false,
            shifted: false,
            highlight: None,
            uc: 1,
            font: -1,
            group_start: false,
            star: false,
            outline: None,
            style: None,
            ls: None,
            ilvl: 0,
            intbl: false,
            align: Align::None,
            left: 0,
            ruled: false,
            shaded: false,
            code_end: false,
            link: None,
        }
    }
}

/// What a paragraph is part of.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Page,
    Quote,
    /// The list item above, at this level.
    Item(u8),
}

impl Place {
    /// The place that the name of a style stands for.
    fn of(style: &str, left: i32) -> Option<Self> {
        if is_quote_style(style) {
            Some(Place::Quote)
        } else if style.eq_ignore_ascii_case("list paragraph") {
            // every list level is indented by another half inch
            let level = u8::try_from((left / 720 - 1).max(0)).unwrap_or(u8::MAX);
            Some(Place::Item(level))
        } else {
            None
        }
    }
}

/// A paragraph style.
struct Style {
    name: String,
    /// `\sbasedon`
    based_on: Option<i32>,
}

/// A piece of a paragraph and the link it belongs to.
struct Run {
    inline: Inline,
    link: Option<Rc<str>>,
}

enum Token<'a> {
    Open,
    Close,
    Word(&'a str, Option<i32>),
    Byte(u8),
    Symbol(char),
    Star,
    Text(&'a [u8]),
    /// The data behind `\binN`.
    Binary(&'a [u8]),
}

struct Tokenizer<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Tokenizer<'a> {
    fn next_token(&mut self) -> Option<Token<'a>> {
        loop {
            let b = *self.data.get(self.pos)?;
            match b {
                b'\r' | b'\n' => self.pos += 1,
                b'{' => {
                    self.pos += 1;
                    return Some(Token::Open);
                }
                b'}' => {
                    self.pos += 1;
                    return Some(Token::Close);
                }
                b'\\' => return Some(self.control()),
                _ => {
                    let start = self.pos;
                    while let Some(&c) = self.data.get(self.pos) {
                        if matches!(c, b'{' | b'}' | b'\\' | b'\r' | b'\n') {
                            break;
                        }
                        self.pos += 1;
                    }
                    return Some(Token::Text(&self.data[start..self.pos]));
                }
            }
        }
    }

    fn control(&mut self) -> Token<'a> {
        self.pos += 1;
        let Some(&c) = self.data.get(self.pos) else {
            return Token::Text(&[]);
        };
        if c.is_ascii_alphabetic() {
            let start = self.pos;
            while self.data.get(self.pos).is_some_and(u8::is_ascii_alphabetic) {
                self.pos += 1;
            }
            let name = std::str::from_utf8(&self.data[start..self.pos]).unwrap_or("");
            let mut param = None;
            let neg = self.data.get(self.pos) == Some(&b'-');
            let digits_at = self.pos + usize::from(neg);
            let mut end = digits_at;
            while self.data.get(end).is_some_and(u8::is_ascii_digit) {
                end += 1;
            }
            if end > digits_at {
                let text = std::str::from_utf8(&self.data[digits_at..end]).unwrap_or("0");
                let value = text
                    .parse::<i64>()
                    .unwrap_or(0)
                    .clamp(0, i64::from(i32::MAX)) as i32;
                param = Some(if neg { -value } else { value });
                self.pos = end;
            }
            if self.data.get(self.pos) == Some(&b' ') {
                self.pos += 1;
            }
            if name == "bin" {
                let len = param.map_or(0, |n| n.max(0) as usize);
                let rest = &self.data[self.pos..];
                let bytes = &rest[..len.min(rest.len())];
                self.pos += bytes.len();
                return Token::Binary(bytes);
            }
            return Token::Word(name, param);
        }
        self.pos += 1;
        match c {
            b'\'' => {
                let hi = self.data.get(self.pos).copied().and_then(hex_value);
                let lo = self.data.get(self.pos + 1).copied().and_then(hex_value);
                match (hi, lo) {
                    (Some(h), Some(l)) => {
                        self.pos += 2;
                        Token::Byte(h * 16 + l)
                    }
                    _ => Token::Text(&[]),
                }
            }
            b'*' => Token::Star,
            b'~' => Token::Symbol('\u{a0}'),
            b'-' => Token::Symbol('\u{ad}'),
            b'_' => Token::Symbol('\u{2011}'),
            b'\\' | b'{' | b'}' => Token::Symbol(char::from(c)),
            b'\r' | b'\n' => Token::Word("par", None),
            _ => Token::Text(&[]),
        }
    }
}

fn hex_value(b: u8) -> Option<u8> {
    char::from(b).to_digit(16).map(|d| d as u8)
}

/// The character a control word stands for.
fn special_char(name: &str) -> Option<char> {
    Some(match name {
        "emdash" => '\u{2014}',
        "endash" => '\u{2013}',
        "bullet" => '\u{2022}',
        "lquote" => '\u{2018}',
        "rquote" => '\u{2019}',
        "ldblquote" => '\u{201c}',
        "rdblquote" => '\u{201d}',
        "emspace" => '\u{2003}',
        "enspace" => '\u{2002}',
        "qmspace" => '\u{2005}',
        "zwbo" => '\u{200b}',
        "zwnj" => '\u{200c}',
        "zwj" => '\u{200d}',
        "ltrmark" => '\u{200e}',
        "rtlmark" => '\u{200f}',
        "zwnbo" => '\u{2060}',
        _ => return None,
    })
}

/// Whether `b` is the first byte of a two-byte character in an East Asian code page.
fn is_lead_byte(codepage: u32, b: u8) -> bool {
    match codepage {
        932 => matches!(b, 0x81..=0x9F | 0xE0..=0xFC),
        936 | 949 | 950 => matches!(b, 0x81..=0xFE),
        _ => false,
    }
}

fn codepage_for_charset(charset: i32) -> Option<u32> {
    Some(match charset {
        77 => 10000,
        128 => 932,
        129 => 949,
        134 => 936,
        136 => 950,
        161 => 1253,
        162 => 1254,
        163 => 1258,
        177 => 1255,
        178 => 1256,
        186 => 1257,
        204 => 1251,
        222 => 874,
        238 => 1250,
        _ => return None,
    })
}

fn decode_bytes(codepage: u32, bytes: &[u8]) -> String {
    let label = match codepage {
        874 => "windows-874",
        932 => "shift_jis",
        936 => "gbk",
        949 => "euc-kr",
        950 => "big5",
        1250 => "windows-1250",
        1251 => "windows-1251",
        1253 => "windows-1253",
        1254 => "windows-1254",
        1255 => "windows-1255",
        1256 => "windows-1256",
        1257 => "windows-1257",
        1258 => "windows-1258",
        10000 => "macintosh",
        65001 => "utf-8",
        _ => "windows-1252",
    };
    let enc =
        encoding_rs::Encoding::for_label(label.as_bytes()).unwrap_or(encoding_rs::WINDOWS_1252);
    enc.decode_without_bom_handling(bytes).0.into_owned()
}

#[derive(Debug, Default, Clone)]
struct ListLevels {
    /// `\levelnfc` of each level (23 is a bullet).
    nfc: Vec<Option<i32>>,
}

struct Reader {
    stack: Vec<State>,
    overflow: usize,
    result: ImportResult,
    ansi_cp: u32,
    font_charset: HashMap<i32, i32>,
    /// The fonts that mark code.
    mono_fonts: HashSet<i32>,
    font_def: i32,
    font_name: String,
    /// `\deff`: the font of text that names none.
    default_font: i32,
    /// The highlight each entry of the color table stands for.
    colors: Vec<Option<HighlightColor>>,
    /// Red, green and blue of the entry that is being read.
    color: Option<[i32; 3]>,
    styles: HashMap<i32, Style>,
    style_def: Option<i32>,
    style_base: Option<i32>,
    style_name: String,
    lists: HashMap<i32, ListLevels>,
    cur_levels: ListLevels,
    list_of_ls: HashMap<i32, i32>,
    cur_override_list: Option<i32>,
    runs: Vec<Run>,
    /// Paragraphs of the footnote that is being read.
    note: Vec<String>,
    /// `runs` and `note` of the text around the open footnotes.
    around_notes: Vec<(Vec<Run>, Vec<String>)>,
    pending_bytes: Vec<u8>,
    pending_codepage: u32,
    pending_high: Option<u16>,
    skip: usize,
    pn_text: String,
    fldinst: String,
    /// Values (0-15) of the hex digits of the picture data seen so far.
    pict_nibbles: Vec<u8>,
    pict_kind: Option<&'static str>,
    pict_unsupported: bool,
    /// `\picwgoal`: display width in twips before scaling.
    pict_width: i32,
    /// `\picscalex`: percent.
    pict_scale: i32,
    pict_alt: String,
    prop_name: String,
    prop_value: String,
    image_count: usize,
    footnotes: Vec<String>,
    blocks: Vec<Block>,
    /// The code block that is being read: its place and its lines.
    code: Option<(Place, String)>,
    cells: Vec<String>,
    cell_aligns: Vec<Align>,
    rows: Vec<Vec<String>>,
    row_aligns: Vec<Vec<Align>>,
    cells_used: usize,
    cell_text: String,
    /// The current row is a header row (`\\trhdr`).
    row_header: bool,
    /// The last number of every level, by `\ls`.
    counters: HashMap<i32, [u32; 9]>,
}

impl Reader {
    fn new() -> Self {
        Reader {
            stack: vec![State::root()],
            overflow: 0,
            result: ImportResult::default(),
            ansi_cp: 1252,
            font_charset: HashMap::new(),
            mono_fonts: HashSet::new(),
            font_def: -1,
            font_name: String::new(),
            default_font: -1,
            colors: Vec::new(),
            color: None,
            styles: HashMap::new(),
            style_def: None,
            style_base: None,
            style_name: String::new(),
            lists: HashMap::new(),
            cur_levels: ListLevels::default(),
            list_of_ls: HashMap::new(),
            cur_override_list: None,
            runs: Vec::new(),
            note: Vec::new(),
            around_notes: Vec::new(),
            pending_bytes: Vec::new(),
            pending_codepage: 1252,
            pending_high: None,
            skip: 0,
            pn_text: String::new(),
            fldinst: String::new(),
            pict_nibbles: Vec::new(),
            pict_kind: None,
            pict_unsupported: false,
            pict_width: 0,
            pict_scale: 100,
            pict_alt: String::new(),
            prop_name: String::new(),
            prop_value: String::new(),
            image_count: 0,
            footnotes: Vec::new(),
            blocks: Vec::new(),
            code: None,
            cells: Vec::new(),
            cell_aligns: Vec::new(),
            rows: Vec::new(),
            row_aligns: Vec::new(),
            cells_used: 0,
            cell_text: String::new(),
            row_header: false,
            counters: HashMap::new(),
        }
    }

    fn state(&mut self) -> &mut State {
        // The stack always holds the root state: `pop` is guarded by `len() > 1`.
        let last = self.stack.len() - 1;
        &mut self.stack[last]
    }

    fn cur(&self) -> &State {
        &self.stack[self.stack.len() - 1]
    }

    fn run(mut self, data: &[u8]) -> ImportResult {
        let mut tok = Tokenizer { data, pos: 0 };
        while let Some(t) = tok.next_token() {
            match t {
                Token::Open => self.open(),
                Token::Close => self.close(),
                Token::Word(name, param) => {
                    self.flush_bytes();
                    if self.skip > 0 && special_char(name).is_some() {
                        // the fallback for a reader that does not know `\u`
                        self.skip -= 1;
                        continue;
                    }
                    self.skip = 0;
                    self.word(name, param);
                }
                Token::Byte(b) => self.byte(b),
                Token::Symbol(c) => self.symbol(c),
                Token::Binary(bytes) => {
                    if self.cur().dest == Dest::Pict {
                        let nibbles = bytes.iter().flat_map(|b| [b >> 4, b & 15]);
                        self.pict_nibbles.extend(nibbles);
                    }
                }
                Token::Star => {
                    self.flush_bytes();
                    self.state().star = true;
                }
                Token::Text(bytes) => self.text(bytes),
            }
        }
        self.finish()
    }

    fn open(&mut self) {
        self.flush_bytes();
        self.skip = 0;
        if self.stack.len() >= MAX_DEPTH {
            self.overflow += 1;
            return;
        }
        let mut next = self.cur().clone();
        next.group_start = true;
        next.star = false;
        self.stack.push(next);
    }

    fn close(&mut self) {
        self.flush_bytes();
        self.skip = 0;
        if self.overflow > 0 {
            self.overflow -= 1;
            return;
        }
        if self.stack.len() <= 1 {
            return;
        }
        let font = self.cur().font;
        let popped = self.stack.pop().map(|s| s.dest);
        if self.stack.len() == 1 {
            // the last paragraph may have no `\par` that shows the font of its mark
            self.state().font = font;
        }
        let parent = self.cur().dest;
        if let Some(dest) = popped
            && dest != parent
        {
            self.leave(dest);
        }
    }

    fn leave(&mut self, dest: Dest) {
        match dest {
            Dest::Pict => self.finish_pict(),
            Dest::Footnote => {
                self.note_paragraph();
                let note = std::mem::take(&mut self.note);
                (self.runs, self.note) = self.around_notes.pop().unwrap_or_default();
                self.footnotes.push(note.join("\n\n"));
                self.push(Inline::Raw(format!("[^{}]", self.footnotes.len())));
            }
            Dest::PropValue => {
                if self.prop_name.trim() == "wzDescription" {
                    self.pict_alt = std::mem::take(&mut self.prop_value);
                }
            }
            Dest::FldInst => {
                let instr = std::mem::take(&mut self.fldinst);
                let link = hyperlink(&instr);
                if link.is_none() && !instr.trim().is_empty() {
                    self.result.record_loss(LossKind::Fields, 1, None);
                }
                // The enclosing `\field` group is current again; its result inherits the link.
                self.state().link = link
                    .and_then(|l| l.external().or_else(|| l.anchor.map(|a| format!("#{a}"))))
                    .filter(|url| !is_unsafe_link(url))
                    .map(|url| url.replace(' ', "%20").into());
            }
            _ => {}
        }
    }

    fn finish_pict(&mut self) {
        let nibbles = std::mem::take(&mut self.pict_nibbles);
        let kind = self.pict_kind.take();
        let unsupported = std::mem::take(&mut self.pict_unsupported);
        // A trailing odd digit is dropped.
        let bytes: Vec<u8> = nibbles
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| pair[0] * 16 + pair[1])
            .collect();
        match kind {
            Some(ext) if !bytes.is_empty() => {
                self.image_count += 1;
                let path = format!("assets/image-{}.{ext}", self.image_count);
                self.result.assets.push(Asset {
                    relative_path: path.clone(),
                    bytes,
                });
                let twips = i64::from(self.pict_width) * i64::from(self.pict_scale) / 100;
                let width = u32::try_from(twips / TWIPS_PER_PX).ok().filter(|w| *w > 0);
                let image = md::image_markdown(self.pict_alt.trim(), &path, width);
                self.push(Inline::Raw(image));
            }
            _ => {
                if unsupported || !nibbles.is_empty() {
                    self.result
                        .record_loss(LossKind::UnsupportedImages, 1, None);
                }
            }
        }
    }

    fn word(&mut self, name: &str, param: Option<i32>) {
        let first = std::mem::take(&mut self.state().group_start);
        if self.cur().dest == Dest::Skip {
            return;
        }
        if first {
            let (outer, star) = (self.cur().dest, self.cur().star);
            match self.dest_for(name) {
                Some(dest) if dest != outer => {
                    self.state().dest = dest;
                    self.enter(name);
                }
                // `\*\shppict` holds the picture for readers that know it, as this one does
                None if star && name != "shppict" => self.state().dest = Dest::Skip,
                _ => {}
            }
        }
        match self.cur().dest {
            Dest::Skip => return,
            Dest::ColorTable => {
                let channel = match name {
                    "red" => 0,
                    "green" => 1,
                    "blue" => 2,
                    _ => return,
                };
                self.color.get_or_insert([0; 3])[channel] = param.unwrap_or(0).clamp(0, 255);
            }
            Dest::FontTable => match name {
                "f" => self.font_def = param.unwrap_or(-1),
                "fcharset" => {
                    self.font_charset.insert(self.font_def, param.unwrap_or(0));
                }
                _ => {}
            },
            Dest::Stylesheet => match name {
                "s" => self.style_def = param,
                "sbasedon" => self.style_base = param,
                _ => {}
            },
            Dest::ListTable => match name {
                "list" => self.cur_levels = ListLevels::default(),
                "listlevel" => self.cur_levels.nfc.push(None),
                "levelnfc" => {
                    if let Some(last) = self.cur_levels.nfc.last_mut() {
                        *last = param;
                    }
                }
                "listid" => {
                    if let Some(id) = param {
                        self.lists.insert(id, std::mem::take(&mut self.cur_levels));
                    }
                }
                _ => {}
            },
            Dest::ListOverrides => match name {
                "listoverride" => self.cur_override_list = None,
                "listid" => self.cur_override_list = param,
                "ls" => {
                    if let (Some(ls), Some(list)) = (param, self.cur_override_list) {
                        self.list_of_ls.insert(ls, list);
                    }
                }
                _ => {}
            },
            Dest::Pict => match name {
                "pngblip" => self.pict_kind = Some("png"),
                "jpegblip" => self.pict_kind = Some("jpg"),
                "emfblip" | "wmetafile" | "macpict" | "dibitmap" | "wbitmap" => {
                    self.pict_unsupported = true
                }
                "picwgoal" => self.pict_width = param.unwrap_or(0),
                "picscalex" => self.pict_scale = param.unwrap_or(100),
                _ => {}
            },
            _ => {}
        }
        self.format_word(name, param);
    }

    fn dest_for(&self, name: &str) -> Option<Dest> {
        Some(match name {
            "fonttbl" => Dest::FontTable,
            "colortbl" => Dest::ColorTable,
            "stylesheet" => Dest::Stylesheet,
            "pict" => Dest::Pict,
            "picprop" => Dest::PictProps,
            "sn" => Dest::PropName,
            "sv" => Dest::PropValue,
            "footnote" => Dest::Footnote,
            "fldinst" => Dest::FldInst,
            "listtable" => Dest::ListTable,
            "listoverridetable" => Dest::ListOverrides,
            "pntext" | "listtext" => Dest::PnText,
            "info" | "header" | "footer" | "headerl" | "headerr" | "headerf" | "footerl"
            | "footerr" | "footerf" | "nonshppict" | "shp" | "mmath" | "annotation" | "objdata"
            | "nonesttables" | "xe" | "tc" | "txe" | "pnseclvl" | "private" | "themedata"
            | "datastore" | "latentstyles" | "rsidtbl" | "generator" | "xmlnstbl"
            | "colorschememapping" | "mmathpr" | "fldtype" | "bkmkstart" | "bkmkend" | "atnid"
            | "atnauthor" | "atnicn" | "atntime" | "atrfstart" | "atrfend" | "pn" | "falt"
            | "panose" | "fname" | "fontemb" | "ftnsep" | "ftnsepc" | "aftnsep" | "aftnsepc" => {
                Dest::Skip
            }
            _ => return None,
        })
    }

    fn enter(&mut self, name: &str) {
        match name {
            "header" | "footer" | "headerl" | "headerr" | "headerf" | "footerl" | "footerr"
            | "footerf" => {
                self.result.record_loss(LossKind::HeadersFooters, 1, None);
            }
            "annotation" => self.result.record_loss(LossKind::Comments, 1, None),
            "shp" => self.result.record_loss(LossKind::VectorShapes, 1, None),
            "mmath" => {
                self.result
                    .record_loss(LossKind::UnsupportedEquations, 1, None);
                self.push(Inline::Raw("[equation]".to_string()));
            }
            "footnote" => {
                let around = (
                    std::mem::take(&mut self.runs),
                    std::mem::take(&mut self.note),
                );
                self.around_notes.push(around);
            }
            "fldinst" => self.fldinst.clear(),
            "pict" => {
                self.pict_nibbles.clear();
                self.pict_kind = None;
                self.pict_unsupported = false;
                self.pict_width = 0;
                self.pict_scale = 100;
                self.pict_alt.clear();
            }
            "sn" => self.prop_name.clear(),
            "sv" => self.prop_value.clear(),
            "pntext" | "listtext" => self.pn_text.clear(),
            "listtable" => self.lists.clear(),
            "listoverridetable" => self.list_of_ls.clear(),
            _ => {}
        }
    }

    fn format_word(&mut self, name: &str, param: Option<i32>) {
        let on = param != Some(0);
        match name {
            "ansicpg" => self.ansi_cp = param.map_or(1252, |p| p.max(0) as u32),
            "uc" => self.state().uc = param.map_or(1, |p| p.max(0) as usize),
            "b" => self.state().bold = on,
            "i" => self.state().italic = on,
            "ul" | "uld" | "uldb" | "ulw" | "ulth" | "ulwave" => self.state().ul = on,
            "ulnone" => self.state().ul = false,
            "strike" | "striked" => self.state().strike = on,
            "v" => {
                if on {
                    self.result.record_loss(LossKind::HiddenText, 1, None);
                }
                self.state().hidden = on;
            }
            "deleted" | "revised" => {
                let tracked = usize::from(on);
                self.result
                    .record_loss(LossKind::TrackedChanges, tracked, None);
                if name == "deleted" {
                    self.state().deleted = on;
                }
            }
            "highlight" => {
                let color = param
                    .and_then(|index| usize::try_from(index).ok())
                    .and_then(|index| self.colors.get(index).copied().flatten());
                self.state().highlight = color;
            }
            "super" | "sub" => self.state().shifted = on,
            "nosupersub" => self.state().shifted = false,
            "deff" => {
                self.default_font = param.unwrap_or(-1);
                self.state().font = self.default_font;
            }
            "plain" => {
                let font = self.default_font;
                let s = self.state();
                s.bold = false;
                s.italic = false;
                s.ul = false;
                s.strike = false;
                s.hidden = false;
                s.deleted = false;
                s.shifted = false;
                s.highlight = None;
                s.font = font;
            }
            "f" => {
                if let Some(p) = param {
                    self.state().font = p;
                }
            }
            "pard" => {
                let s = self.state();
                s.outline = None;
                s.style = None;
                s.ls = None;
                s.ilvl = 0;
                s.intbl = false;
                s.align = Align::None;
                s.left = 0;
                s.ruled = false;
                s.shaded = false;
                s.code_end = false;
            }
            "qc" => self.state().align = Align::Center,
            "qr" => self.state().align = Align::Right,
            "ql" | "qj" => self.state().align = Align::None,
            "li" => self.state().left = param.unwrap_or(0),
            "brdrt" | "brdrb" => self.state().ruled = true,
            "cbpat" => self.state().shaded = param.is_some_and(|color| color > 0),
            "sa" => self.state().code_end = param == Some(CODE_END),
            "s" => self.state().style = param,
            "outlinelevel" => self.state().outline = param.and_then(|p| u8::try_from(p).ok()),
            "ls" => self.state().ls = param,
            "ilvl" => self.state().ilvl = param.map_or(0, |p| p.max(0) as usize),
            "intbl" => self.state().intbl = true,
            "itap" => {
                if param.is_some_and(|p| p > 1) {
                    self.result.record_loss(LossKind::NestedTables, 1, None);
                }
            }
            "clmgf" | "clmrg" | "clvmgf" | "clvmrg" => {
                self.result.record_loss(LossKind::MergedCells, 1, None)
            }
            "cols" => {
                if param.is_some_and(|p| p > 1) {
                    self.result.record_loss(LossKind::Columns, 1, None);
                }
            }
            "par" => self.end_paragraph(),
            "trowd" => self.row_header = false,
            "trhdr" => self.row_header = true,
            "cell" => self.end_cell(),
            // the cells of a nested table are paragraphs of the cell around it
            "nestcell" => self.cell_paragraph(),
            "row" => self.end_row(),
            "line" => {
                if self.visible() {
                    self.push(Inline::Break);
                }
            }
            "tab" => self.emit_char('\t'),
            "sect" => {
                self.end_paragraph();
                self.result.record_loss(LossKind::SectionBreaks, 1, None);
            }
            "page" => {
                self.end_paragraph();
                self.flush_table();
                self.end_code();
                self.blocks.push(Block::PageBreak);
            }
            "u" => {
                if let Some(p) = param {
                    self.unicode(p);
                }
            }
            _ => {
                if let Some(c) = special_char(name) {
                    self.emit_char(c);
                }
            }
        }
    }

    fn unicode(&mut self, p: i32) {
        let unit = (p as i64).rem_euclid(65536) as u16;
        self.skip = self.cur().uc;
        match (self.pending_high.take(), unit) {
            (Some(high), 0xDC00..=0xDFFF) => {
                let c = 0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
                self.emit_char(char::from_u32(c).unwrap_or('\u{fffd}'));
            }
            (high, 0xD800..=0xDBFF) => {
                if high.is_some() {
                    self.emit_char('\u{fffd}');
                }
                self.pending_high = Some(unit);
            }
            (high, _) => {
                if high.is_some() {
                    self.emit_char('\u{fffd}');
                }
                let c = if (0xDC00..=0xDFFF).contains(&unit) {
                    '\u{fffd}'
                } else {
                    char::from_u32(u32::from(unit)).unwrap_or('\u{fffd}')
                };
                self.emit_char(c);
            }
        }
    }

    fn byte(&mut self, b: u8) {
        self.state().group_start = false;
        if self.skip > 0 {
            self.skip -= 1;
            return;
        }
        self.byte_raw(b);
    }

    /// An escaped character (`\{`, `\~`).
    fn symbol(&mut self, c: char) {
        self.state().group_start = false;
        if self.skip > 0 {
            self.skip -= 1;
            return;
        }
        if c.is_ascii() && self.takes_trail(c as u8) {
            return;
        }
        self.flush_bytes();
        self.emit_char(c);
    }

    /// Takes `b` as the second byte of a character when its first byte (`\'83`) is still alone:
    /// writers leave a second byte that is an ASCII character as it is.
    fn takes_trail(&mut self, b: u8) -> bool {
        let codepage = self.pending_codepage;
        let alone = self
            .pending_bytes
            .iter()
            .fold(false, |lead, &byte| !lead && is_lead_byte(codepage, byte));
        if alone {
            self.pending_bytes.push(b);
        }
        alone
    }

    fn codepage(&self) -> u32 {
        self.font_charset
            .get(&self.cur().font)
            .and_then(|cs| codepage_for_charset(*cs))
            .unwrap_or(self.ansi_cp)
    }

    fn flush_bytes(&mut self) {
        if self.pending_bytes.is_empty() {
            return;
        }
        let bytes = std::mem::take(&mut self.pending_bytes);
        let text = decode_bytes(self.pending_codepage, &bytes);
        self.emit_str(&text);
    }

    fn text(&mut self, bytes: &[u8]) {
        self.state().group_start = false;
        let mut bytes = bytes;
        if self.skip > 0 {
            let n = self.skip.min(bytes.len());
            bytes = &bytes[n..];
            self.skip -= n;
        }
        if bytes.first().is_some_and(|&b| self.takes_trail(b)) {
            bytes = &bytes[1..];
        }
        if bytes.is_empty() {
            return;
        }
        if bytes.is_ascii() {
            self.flush_bytes();
            if self.pending_high.is_some() {
                self.emit_char('\u{fffd}');
                self.pending_high = None;
            }
            let s = String::from_utf8_lossy(bytes).into_owned();
            self.emit_str(&s);
        } else {
            for &b in bytes {
                self.byte_raw(b);
            }
        }
    }

    fn byte_raw(&mut self, b: u8) {
        let cp = self.codepage();
        if cp != self.pending_codepage {
            self.flush_bytes();
            self.pending_codepage = cp;
        }
        self.pending_bytes.push(b);
    }

    fn emit_char(&mut self, c: char) {
        let mut buf = [0u8; 4];
        self.emit_str(c.encode_utf8(&mut buf));
    }

    fn emit_str(&mut self, s: &str) {
        match self.cur().dest {
            Dest::Body | Dest::Footnote => {
                if self.visible() {
                    self.push_text(s);
                }
            }
            Dest::PropName => self.prop_name.push_str(s),
            Dest::PropValue => self.prop_value.push_str(s),
            Dest::ColorTable => {
                for _ in s.matches(';') {
                    let color = self.color.take().and_then(|[r, g, b]| {
                        highlight_from_hex(&format!("#{r:02x}{g:02x}{b:02x}"))
                    });
                    self.colors.push(color);
                }
            }
            Dest::FontTable => {
                for c in s.chars() {
                    if c != ';' {
                        self.font_name.push(c);
                        continue;
                    }
                    if is_mono_font(self.font_name.trim()) {
                        self.mono_fonts.insert(self.font_def);
                    }
                    self.font_name.clear();
                }
            }
            Dest::FldInst => self.fldinst.push_str(s),
            Dest::PnText => self.pn_text.push_str(s),
            Dest::Pict => self.pict_nibbles.extend(s.bytes().filter_map(hex_value)),
            Dest::Stylesheet => {
                for c in s.chars() {
                    if c == ';' {
                        let based_on = self.style_base.take();
                        if let Some(n) = self.style_def.take() {
                            let name = self.style_name.trim().to_string();
                            self.styles.insert(n, Style { name, based_on });
                        }
                        self.style_name.clear();
                    } else {
                        self.style_name.push(c);
                    }
                }
            }
            Dest::Skip | Dest::PictProps | Dest::ListTable | Dest::ListOverrides => {}
        }
    }

    /// Whether text at this point is part of the document.
    fn visible(&self) -> bool {
        let s = self.cur();
        matches!(s.dest, Dest::Body | Dest::Footnote) && !s.hidden && !s.deleted
    }

    fn push_text(&mut self, text: &str) {
        let s = self.cur();
        // the underline of a link is its styling, and `~~` cannot hold `~`
        let underline = s.ul && s.link.is_none();
        let clash = underline && s.strike;
        let fmt = Fmt {
            bold: s.bold,
            italic: s.italic,
            strike: s.strike,
            underline: underline && !s.strike,
            highlight: s.highlight,
            code: self.mono_fonts.contains(&s.font),
        };
        let shifted = s.shifted && !text.trim().is_empty();
        self.result
            .record_loss(LossKind::Underline, usize::from(clash), None);
        self.result
            .record_loss(LossKind::SubSuperscript, usize::from(shifted), None);
        self.push(Inline::Text(text.to_string(), fmt));
    }

    fn push(&mut self, inline: Inline) {
        // A field result is a link while its group is open and a HYPERLINK instruction was seen.
        let link = self.cur().link.clone();
        self.runs.push(Run { inline, link });
    }

    fn note_paragraph(&mut self) {
        self.pn_text.clear();
        let runs = std::mem::take(&mut self.runs);
        let text = md::render_inlines(&inlines(runs, true), Ctx::Heading);
        if !text.is_empty() {
            self.note.push(md::escape_block_starts(&text));
        }
    }

    fn end_paragraph(&mut self) {
        self.flush_bytes();
        let state = self.cur().clone();
        if state.dest == Dest::Footnote {
            self.note_paragraph();
            return;
        }
        if state.intbl {
            self.cell_paragraph();
            return;
        }
        self.flush_table();
        let runs = std::mem::take(&mut self.runs);
        let label = std::mem::take(&mut self.pn_text);
        let label = label.trim();
        if state.align != Align::None && !runs.is_empty() {
            self.result.record_loss(LossKind::Alignment, 1, None);
        }
        let heading = self
            .style(state.style)
            .and_then(|style| heading_level_from_name(&style.name))
            .or_else(|| state.outline.filter(|o| *o <= 8).map(|o| (o + 1).min(6)));
        if let Some(level) = heading {
            self.end_code();
            let text = md::render_inlines(&inlines(runs, false), Ctx::Heading);
            if !text.is_empty() {
                let text = md::escape_heading(&text);
                self.blocks.push(Block::Heading(level, text));
            }
            return;
        }
        if state.ls.is_some_and(|ls| ls > 0 && ls != 2047) || !label.is_empty() {
            self.end_code();
            let (level, marker) = self.marker(&state, label);
            let text = md::render_inlines(&inlines(runs, true), Ctx::Body);
            self.blocks.push(Block::Item {
                level,
                marker,
                text: md::escape_block_starts(&task_text(label, &text)),
            });
            return;
        }
        self.counters.remove(&NO_LIST);
        let place = self.place(&state);
        // the lines of a code block in an item can have indents of their own
        let elsewhere = |(open, _): &(Place, String)| discriminant(open) != discriminant(&place);
        if self.code.as_ref().is_some_and(elsewhere) {
            self.end_code();
        }
        // The mark (`\par`) of a code line has the code font too; around inline code that fills
        // the paragraph it has the font of the text.
        if self.mono_fonts.contains(&state.font)
            && let Some(line) = code_text(&runs)
            && (self.code.is_some() || state.shaded || !line.trim().is_empty())
        {
            self.code_line(place, line);
            if state.shaded && state.code_end {
                self.end_code();
            }
            return;
        }
        self.end_code();
        let text = md::render_inlines(&inlines(runs, true), Ctx::Body);
        if !text.is_empty() {
            self.push_block(place, Block::Para(text));
        } else if state.ruled {
            self.blocks.push(Block::Rule);
        }
    }

    fn style(&self, id: Option<i32>) -> Option<&Style> {
        id.and_then(|id| self.styles.get(&id))
    }

    /// What a paragraph is part of, by its style and the ones that style is based on.
    fn place(&self, state: &State) -> Place {
        std::iter::successors(self.style(state.style), |style| self.style(style.based_on))
            .take(MAX_CHAIN)
            .find_map(|style| Place::of(&style.name, state.left))
            .unwrap_or(Place::Page)
    }

    /// Adds a line to the open code block or starts one.
    fn code_line(&mut self, place: Place, line: String) {
        match &mut self.code {
            Some((_, lines)) => {
                lines.push('\n');
                lines.push_str(&line);
            }
            None => self.code = Some((place, line)),
        }
    }

    fn end_code(&mut self) {
        if let Some((place, lines)) = self.code.take() {
            self.push_block(place, Block::Code(lines));
        }
    }

    /// Adds a paragraph or a code block to the quote or the list item it is part of.
    fn push_block(&mut self, place: Place, block: Block) {
        let inner = |block: Block| md::blocks_to_string(&[block]);
        let block = match (place, self.blocks.last_mut()) {
            (Place::Quote, Some(Block::Quote(quote))) => {
                quote.push_str("\n\n");
                quote.push_str(&inner(block));
                return;
            }
            (Place::Quote, _) => Block::Quote(inner(block)),
            (
                Place::Item(level),
                Some(Block::Item {
                    level: above, text, ..
                }),
            ) if text.is_empty() && *above <= level => {
                // Markdown ends an item that starts with an empty line
                *text = inner(block);
                return;
            }
            (Place::Item(level), Some(Block::Item { .. } | Block::Continued { .. })) => {
                Block::Continued {
                    level,
                    text: inner(block),
                }
            }
            _ => block,
        };
        self.blocks.push(block);
    }

    /// `\levelnfc` of a list level.
    fn number_format(&self, ls: Option<i32>, level: usize) -> Option<i32> {
        ls.and_then(|ls| self.list_of_ls.get(&ls))
            .and_then(|id| self.lists.get(id))
            .and_then(|levels| levels.nfc.get(level).copied().flatten())
    }

    /// `(nesting level, marker)` of a list paragraph. `label` is the marker as the writer shows
    /// it: it has the number that Word gives the item.
    fn marker(&mut self, state: &State, label: &str) -> (u8, String) {
        let level = state.ilvl.min(8);
        let format = self.number_format(state.ls, level);
        let ordered = format.map_or(is_ordinal(label), |nfc| !matches!(nfc, 23 | 255));
        if !ordered {
            return (level as u8, "-".to_string());
        }
        let shown = label_number(label);
        let decimal = format.map_or(shown.is_some(), |nfc| matches!(nfc, 0 | 22));
        self.result
            .record_loss(LossKind::ListNumberingStyle, usize::from(!decimal), None);
        let counters = self.counters.entry(state.ls.unwrap_or(NO_LIST));
        let counters = counters.or_default();
        let number = shown.unwrap_or(counters[level] + 1).min(MAX_NUMBER);
        counters[level] = number;
        counters[level + 1..].fill(0);
        (level as u8, format!("{number}."))
    }

    /// Adds a paragraph to the current table cell. In a header row, bold that covers the whole
    /// cell is the header styling (a Markdown header is bold by itself), so it is not written as
    /// `**…**`.
    fn cell_paragraph(&mut self) {
        let runs = std::mem::take(&mut self.runs);
        let label = std::mem::take(&mut self.pn_text);
        let label = label.trim();
        let plain = |run: &Run| match &run.inline {
            Inline::Text(text, fmt) => !fmt.bold && !text.trim().is_empty(),
            _ => false,
        };
        let keep_bold = !self.row_header || runs.iter().any(plain);
        let text = md::render_inlines(&inlines(runs, keep_bold), Ctx::Cell);
        if text.is_empty() {
            return;
        }
        if !self.cell_text.is_empty() {
            self.cell_text.push(' ');
            self.result
                .record_loss(LossKind::MultiParagraphCells, 1, None);
        }
        if !label.is_empty() {
            // a cell cannot hold a list, so the marker becomes text
            let marker = if is_ordinal(label) { label } else { "\u{2022}" };
            self.cell_text.push_str(&md::escape_text(marker, Ctx::Cell));
            self.cell_text.push(' ');
        }
        self.cell_text.push_str(&text);
    }

    fn end_cell(&mut self) {
        self.flush_bytes();
        self.cell_paragraph();
        self.cells.push(std::mem::take(&mut self.cell_text));
        self.cell_aligns.push(self.cur().align);
    }

    fn end_row(&mut self) {
        self.flush_bytes();
        if !self.runs.is_empty() || !self.cell_text.is_empty() {
            self.end_cell();
        }
        self.row_header = false;
        let cells = std::mem::take(&mut self.cells);
        let aligns = std::mem::take(&mut self.cell_aligns);
        if !cells.is_empty() {
            self.rows.push(cells);
            self.row_aligns.push(aligns);
        }
    }

    fn flush_table(&mut self) {
        let mut rows = std::mem::take(&mut self.rows);
        let aligns = std::mem::take(&mut self.row_aligns);
        if fit_table(&mut rows, &mut self.cells_used) {
            self.result.record_loss(LossKind::CorruptParts, 1, None);
        }
        if !rows.is_empty() {
            self.end_code();
            let align = md::majority_alignments(&rows, &aligns);
            self.blocks.push(Block::Table { rows, align });
        }
    }

    fn finish(mut self) -> ImportResult {
        self.flush_bytes();
        if self.pending_high.take().is_some() {
            self.emit_char('\u{fffd}');
        }
        // the groups a truncated file leaves open end here
        self.overflow = 0;
        while self.stack.len() > 1 {
            self.close();
        }
        // Trailing text without a closing \par is a paragraph unless a table row is pending.
        if !self.cells.is_empty() || !self.cell_text.is_empty() {
            self.end_row();
        }
        self.end_paragraph();
        self.flush_table();
        self.end_code();
        let mut out = md::blocks_to_string(&self.blocks);
        for (i, note) in self.footnotes.iter().enumerate() {
            let definition = md::footnote_definition(&(i + 1).to_string(), note);
            out.push_str("\n\n");
            out.push_str(definition.trim_end());
        }
        if !out.is_empty() {
            out.push('\n');
        }
        self.result.markdown = out;
        self.result
    }
}

/// Inline nodes of a paragraph: the runs of one field become one link, tabs become spaces.
fn inlines(runs: Vec<Run>, keep_bold: bool) -> Vec<Inline> {
    let mut out: Vec<Inline> = Vec::new();
    let mut open: Option<Rc<str>> = None;
    for mut run in runs {
        if let Inline::Text(text, fmt) = &mut run.inline {
            fmt.bold &= keep_bold;
            *text = text.replace('\t', " ");
        }
        let same = matches!((&open, &run.link), (Some(a), Some(b)) if Rc::ptr_eq(a, b));
        match (&run.link, out.last_mut()) {
            (Some(_), Some(Inline::Link { kids, .. })) if same => kids.push(run.inline),
            (Some(url), _) => out.push(Inline::Link {
                url: url.to_string(),
                kids: vec![run.inline],
            }),
            (None, _) => out.push(run.inline),
        }
        open = run.link;
    }
    out
}

/// The text of a paragraph that has nothing but code in it.
fn code_text(runs: &[Run]) -> Option<String> {
    let mut code = String::new();
    for run in runs {
        match &run.inline {
            Inline::Text(text, fmt) if fmt.code && run.link.is_none() => code.push_str(text),
            Inline::Break => code.push('\n'),
            _ => return None,
        }
    }
    Some(code)
}

/// Whether a list label counts (`3.`, `(b)`): a letter alone is a bullet of a symbol font.
fn is_ordinal(label: &str) -> bool {
    label.chars().any(char::is_alphanumeric)
        && (label.chars().count() > 1 || label.starts_with(|c: char| c.is_ascii_digit()))
}

/// The last number of a list label: 2 for `1.2.`.
fn label_number(label: &str) -> Option<u32> {
    let head = label.trim_end_matches(|c: char| !c.is_ascii_digit());
    let start = head.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    head[start..].parse().ok()
}

/// The text of a list item; a ballot box in front of it or as its label becomes a task marker.
fn task_text(label: &str, text: &str) -> String {
    let mark = |s: &str| match s.chars().next() {
        Some('\u{2610}') => Some("[ ] "),
        Some('\u{2611}' | '\u{2612}') => Some("[x] "),
        _ => None,
    };
    let (mark, text) = match mark(text) {
        Some(mark) => (mark, text['\u{2610}'.len_utf8()..].trim_start()),
        None => (mark(label).unwrap_or(""), text),
    };
    format!("{mark}{text}").trim_end().to_string()
}

/// Levels 7 to 9 become the deepest Markdown heading.
fn heading_level_from_name(name: &str) -> Option<u8> {
    let lower = name.trim().to_ascii_lowercase();
    if lower == "title" {
        return Some(1);
    }
    let digits = lower.strip_prefix("heading ")?;
    digits
        .trim()
        .parse::<u8>()
        .ok()
        .filter(|n| (1..=9).contains(n))
        .map(|n| n.min(6))
}

/// Imports RTF bytes into Markdown, assets and a loss report.
pub fn import_rtf(data: &[u8]) -> Result<ImportResult, ImportError> {
    let head = &data[..data.len().min(64)];
    let start = head
        .iter()
        .position(|b| !b.is_ascii_whitespace())
        .unwrap_or(0);
    if !data[start..].starts_with(b"{\\rtf") {
        return Err(ImportError::WrongFormat {
            expected: "RTF",
            detected: "unknown",
        });
    }
    Ok(Reader::new().run(&data[start..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn md(rtf: &str) -> String {
        import_rtf(rtf.as_bytes()).unwrap().markdown
    }

    #[test]
    fn rejects_non_rtf() {
        for bad in [&b""[..], b"plain text", b"{\\par}", b"PK\x03\x04"] {
            assert_eq!(
                import_rtf(bad),
                Err(ImportError::WrongFormat {
                    expected: "RTF",
                    detected: "unknown"
                })
            );
        }
    }

    #[test]
    fn plain_text_and_escapes() {
        let table = [
            ("{\\rtf1\\ansi Hello\\par World\\par}", "Hello\n\nWorld\n"),
            ("{\\rtf1 a \\{b\\} \\\\ c\\par}", "a {b} \\\\ c\n"),
            ("{\\rtf1 \\'e4\\'f6\\par}", "\u{e4}\u{f6}\n"),
            ("{\\rtf1\\ansicpg1250 \\'bf\\'f3\\par}", "\u{17c}\u{f3}\n"),
            ("{\\rtf1\\ansicpg932 \\'82\\'a0\\par}", "\u{3042}\n"),
            (
                "{\\rtf1 \\u8364?x\\u-10179?\\u-8704?\\par}",
                "\u{20ac}x\u{1f600}\n",
            ),
            ("{\\rtf1\\uc0 \\u-10240 here\\par}", "\u{fffd}here\n"),
            (
                "{\\rtf1\\uc0 \\u-9216\\u-10240 x\\par}",
                "\u{fffd}\u{fffd}x\n",
            ),
            (
                "{\\rtf1 a\\emdash b\\endash c\\bullet d\\lquote\\rquote\\ldblquote\\rdblquote\\~z\\par}",
                "a\u{2014}b\u{2013}c\u{2022}d\u{2018}\u{2019}\u{201c}\u{201d}\u{a0}z\n",
            ),
            (
                "{\\rtf1 1. not a list\\par# not heading\\par- dash\\par}",
                "1\\. not a list\n\n\\# not heading\n\n\\- dash\n",
            ),
            // only digits followed by `.` or `)` start a list in Markdown
            (
                "{\\rtf1 2) paren\\par 2024 was a year\\par}",
                "2\\) paren\n\n2024 was a year\n",
            ),
            // a high surrogate that ends the input is replaced
            ("{\\rtf1\\uc0 \\u-10240}", "\u{fffd}\n"),
            (
                "{\\rtf1 a*b_c`d[e]f<g>h~i$j|k\\par}",
                "a\\*b_c\\`d\\[e\\]f\\<g\\>h\\~i\\$j|k\n",
            ),
            ("{\\rtf1 line\\line two\\par}", "line\\\ntwo\n"),
            // optional and non-breaking hyphens, a backslash before a line end, an unknown symbol
            (
                "{\\rtf1 a\\-b\\_c\\\nd\\!e\\par}",
                "a\u{ad}b\u{2011}c\n\nde\n",
            ),
            // a high surrogate followed by another high surrogate, or by a BMP character
            (
                "{\\rtf1\\uc0 \\u-10240\\u-10179\\u-8704 x\\par}",
                "\u{fffd}\u{1f600}x\n",
            ),
            ("{\\rtf1\\uc0 \\u-10240\\u65 x\\par}", "\u{fffd}Ax\n"),
        ];
        for (rtf, expected) in table {
            assert_eq!(md(rtf), expected, "{rtf}");
        }
    }

    #[test]
    fn character_formatting() {
        let table = [
            (
                "{\\rtf1 {\\b bold} {\\i it} {\\ul un} {\\strike st}\\par}",
                "**bold** *it* ~un~ ~~st~~\n",
            ),
            ("{\\rtf1 \\b bold \\b0 plain\\par}", "**bold** plain\n"),
            (
                "{\\rtf1 \\b\\i both\\plain  none\\par}",
                "***both*** none\n",
            ),
            (
                "{\\rtf1 {\\b  spaced }x\\par}",
                " **spaced** x\n".trim_start(),
            ),
            ("{\\rtf1 \\ulnone a\\ul b\\ulnone c\\par}", "a~b~c\n"),
            ("{\\rtf1 hide{\\v secret}show\\par}", "hideshow\n"),
        ];
        for (rtf, expected) in table {
            assert_eq!(md(rtf), expected, "{rtf}");
        }
        let r = import_rtf(b"{\\rtf1 hide{\\v secret}x\\par}").unwrap();
        assert!(r.losses.iter().any(|l| l.kind == LossKind::HiddenText));
    }

    #[test]
    fn emphasis_next_to_punctuation_parses_back() {
        use crate::doc::md::probe::{expect, runs};
        // (rtf, markdown, runs of equal emphasis the editor's parser finds in the markdown)
        type Case<'a> = (&'a str, &'a str, &'a [(&'a str, &'a str)]);
        let table: [Case; 10] = [
            (
                "{\\rtf1 x{\\b  bold }y\\par}",
                "x **bold** y\n",
                &[("x ", ""), ("bold", "b"), (" y", "")],
            ),
            (
                "{\\rtf1 a{\\b bold.}b\\par}",
                "a**bold**.b\n",
                &[("a", ""), ("bold", "b"), (".b", "")],
            ),
            (
                "{\\rtf1 a{\\b (bold)}b\\par}",
                "a(**bold**)b\n",
                &[("a(", ""), ("bold", "b"), (")b", "")],
            ),
            (
                "{\\rtf1 a{\\b b}c\\par}",
                "a**b**c\n",
                &[("a", ""), ("b", "b"), ("c", "")],
            ),
            (
                "{\\rtf1 a{\\i b}c\\par}",
                "a*b*c\n",
                &[("a", ""), ("b", "i"), ("c", "")],
            ),
            ("{\\rtf1 a{\\b --}b\\par}", "a--b\n", &[("a--b", "")]),
            (
                "{\\rtf1 {\\b Note:}text\\par}",
                "**Note**:text\n",
                &[("Note", "b"), (":text", "")],
            ),
            (
                "{\\rtf1 a{\\b\\i b.}c\\par}",
                "a***b***.c\n",
                &[("a", ""), ("b", "bi"), (".c", "")],
            ),
            // the delimiters of a marked run next to another marked run still see the letter
            (
                "{\\rtf1 {\\b x}{\\i (y)}\\par}",
                "**x**(*y)*\n",
                &[("x", "b"), ("(", ""), ("y)", "i")],
            ),
            // a run inside a link sees only its neighbours in the same link
            (
                "{\\rtf1 {\\field{\\*\\fldinst HYPERLINK \"http://u\"}{\\fldrslt {\\b a.}b}}\\par}",
                "[**a**.b](http://u)\n",
                &[("a", "b"), (".b", "")],
            ),
        ];
        for (rtf, want, spans) in table {
            let markdown = md(rtf);
            assert_eq!(markdown, want, "{rtf}");
            assert_eq!(runs(&markdown), expect(spans), "{rtf}");
        }
    }

    #[test]
    fn font_charsets_map_to_windows_code_pages() {
        let cases = [
            (77, Some(10000)),
            (128, Some(932)),
            (129, Some(949)),
            (134, Some(936)),
            (136, Some(950)),
            (161, Some(1253)),
            (162, Some(1254)),
            (163, Some(1258)),
            (177, Some(1255)),
            (178, Some(1256)),
            (186, Some(1257)),
            (204, Some(1251)),
            (222, Some(874)),
            (238, Some(1250)),
            (0, None),
            (1, None),
        ];
        for (charset, codepage) in cases {
            assert_eq!(codepage_for_charset(charset), codepage, "charset {charset}");
        }
    }

    #[test]
    fn bytes_are_decoded_with_their_code_page() {
        let cases: [(u32, &[u8], &str); 15] = [
            (874, &[0xA1], "\u{e01}"),
            (932, &[0x82, 0xA0], "\u{3042}"),
            (936, &[0xB0, 0xA1], "\u{554a}"),
            (949, &[0xB0, 0xA1], "\u{ac00}"),
            (950, &[0xA4, 0x40], "\u{4e00}"),
            (1250, &[0xBF], "\u{17c}"),
            (1251, &[0xE9], "\u{439}"),
            (1253, &[0xE1], "\u{3b1}"),
            (1254, &[0xFE], "\u{15f}"),
            (1255, &[0xE0], "\u{5d0}"),
            (1256, &[0xC7], "\u{627}"),
            (1257, &[0xE0], "\u{105}"),
            (1258, &[0xD0], "\u{110}"),
            (10000, &[0x80], "\u{c4}"),
            (65001, &[0xC3, 0xA9], "\u{e9}"),
        ];
        for (codepage, bytes, expected) in cases {
            assert_eq!(
                decode_bytes(codepage, bytes),
                expected,
                "code page {codepage}"
            );
        }
        // an unknown code page is read as windows-1252
        assert_eq!(decode_bytes(12345, &[0xE9]), "\u{e9}");
    }

    #[test]
    fn headings_by_outline_level_and_style_names() {
        let rtf = "{\\rtf1{\\stylesheet{\\s1 heading 1;}{\\s2 Title;}{\\s3 Normal;}}\\pard\\s1 One\\par\\pard\\s2 T\\par\\pard\\s3 body\\par\\pard\\outlinelevel2 Third\\par\\pard\\outlinelevel9 x\\par}";
        assert_eq!(md(rtf), "# One\n\n# T\n\nbody\n\n### Third\n\nx\n");
        // an empty paragraph in a heading style is no heading
        assert_eq!(
            md("{\\rtf1\\pard\\outlinelevel0\\par One\\par\\pard x\\par}"),
            "# One\n\nx\n"
        );
    }

    #[test]
    fn heading_drops_bold_markers() {
        assert_eq!(
            md("{\\rtf1\\pard\\outlinelevel0 {\\b Head}\\par}"),
            "# Head\n"
        );
    }

    #[test]
    fn lists_by_list_table_pntext_and_levels() {
        let rtf = "{\\rtf1{\\*\\listtable{\\list{\\listlevel\\levelnfc23}\\listid1}{\\list{\\listlevel\\levelnfc0}\\listid2}}{\\*\\listoverridetable{\\listoverride\\listid1\\ls1}{\\listoverride\\listid2\\ls2}}\\pard\\ls1\\ilvl0 a\\par\\pard\\ls1\\ilvl1 b\\par\\pard\\ls2\\ilvl0 c\\par\\pard\\ls2\\ilvl0 d\\par\\pard after\\par\\pard{\\pntext\\f0 1.\\tab}x\\par\\pard{\\pntext\\f0\\'b7\\tab}y\\par}";
        assert_eq!(md(rtf), "- a\n    - b\n1. c\n2. d\n\nafter\n\n1. x\n- y\n");
    }

    #[test]
    fn task_glyphs_become_checkboxes() {
        let rtf = "{\\rtf1\\pard{\\pntext\\u9744?\\tab}\\u9744? open\\par\\pard{\\pntext\\u9745?\\tab}\\u9745? done\\par}";
        assert_eq!(md(rtf), "- [ ] open\n- [x] done\n");
    }

    #[test]
    fn header_row_bold_covering_a_whole_cell_is_styling_not_emphasis() {
        let rtf = "{\\rtf1\\trowd\\trhdr\\cellx1000\\cellx2000\\pard\\intbl\\b a\\cell\\b0 plain \\b b\\b0  part\\cell\\row\\trowd\\cellx1000\\cellx2000\\pard\\intbl\\b c\\b0\\cell d\\cell\\row\\pard x\\par}";
        // Header: a fully bold cell loses the markers, a partly bold one keeps them; body rows are untouched.
        assert_eq!(
            md(rtf),
            "| a | plain **b** part |\n| --- | --- |\n| **c** | d |\n\nx\n"
        );
        // A line break in the cell is not plain text.
        assert_eq!(
            md("{\\rtf1\\trowd\\trhdr\\cellx1000\\pard\\intbl\\b a\\line b\\cell\\row}"),
            "| a<br>b |\n| --- |\n"
        );
    }

    #[test]
    fn line_breaks_follow_the_context() {
        let table = [
            // Paragraph: hard break; the next line is protected like a paragraph start.
            (
                "{\\rtf1 a\\line - b\\line 1. c\\par}",
                "a\\\n\\- b\\\n1\\. c\n",
            ),
            // List item.
            (
                "{\\rtf1\\pard{\\pntext 1.\\tab}a\\line b\\par}",
                "1. a\\\n   b\n",
            ),
            // The number of an item is not its text, and neither is a break in it.
            ("{\\rtf1\\pard{\\pntext 1.\\line\\tab}a\\par}", "1. a\n"),
            // Heading: a space.
            ("{\\rtf1\\pard\\outlinelevel0 a\\line b\\par}", "# a b\n"),
            // Table cell: <br>.
            (
                "{\\rtf1\\trowd\\cellx1000\\pard\\intbl a\\line b\\cell\\row}",
                "| a<br>b |\n| --- |\n",
            ),
            // Footnote: stays on the note's line.
            (
                "{\\rtf1 x{\\footnote a\\line b}\\par}",
                "x[^1]\n\n[^1]: a b\n",
            ),
            // A break at the very end disappears with the trailing white space.
            ("{\\rtf1 a\\line\\par}", "a\n"),
        ];
        for (rtf, expected) in table {
            assert_eq!(md(rtf), expected, "{rtf}");
        }
    }

    #[test]
    fn text_without_a_closing_par_is_a_paragraph_and_an_unfinished_row_is_a_table() {
        assert_eq!(md("{\\rtf1 tail without par}"), "tail without par\n");
        assert_eq!(
            md("{\\rtf1\\trowd\\cellx1000\\pard\\intbl a\\cell b}"),
            "| a | b |\n| --- | --- |\n"
        );
    }

    #[test]
    fn listtext_labels_are_not_duplicated_into_the_item_text() {
        let rtf = "{\\rtf1\\pard{\\listtext\\pard\\plain  1.\\tab}\\ilvl0\\ls1 one\\par\\pard{\\listtext\\pard\\plain  2.\\tab}\\ilvl0\\ls1 two\\par\\pard{\\listtext\\pard\\plain \\u8211?\\tab}\\ilvl0\\ls2 dash\\par}";
        assert_eq!(md(rtf), "1. one\n2. two\n- dash\n");
    }

    #[test]
    fn tables_and_losses() {
        let rtf = "{\\rtf1\\trowd\\cellx1000\\cellx2000\\pard\\intbl a\\cell b|c\\cell\\row\\trowd\\clmgf\\cellx1000\\cellx2000\\pard\\intbl d\\par e\\cell \\cell\\row\\pard after\\par}";
        let r = import_rtf(rtf.as_bytes()).unwrap();
        assert_eq!(
            r.markdown,
            "| a | b\\|c |\n| --- | --- |\n| d e |  |\n\nafter\n"
        );
        let kinds: Vec<LossKind> = r.losses.iter().map(|l| l.kind).collect();
        assert!(kinds.contains(&LossKind::MergedCells));
        assert!(kinds.contains(&LossKind::MultiParagraphCells));
    }

    #[test]
    fn table_grids_beyond_the_column_and_cell_limits_are_cut() {
        use crate::import::{MAX_CELLS, MAX_COLUMNS};
        let wide = format!(
            "\\trowd{}\\row",
            "\\pard\\intbl x\\cell".repeat(MAX_COLUMNS + 1)
        );
        let narrow = "\\trowd\\pard\\intbl x\\cell\\row".repeat(MAX_CELLS / MAX_COLUMNS + 6);
        let r = import_rtf(format!("{{\\rtf1{wide}{narrow}}}").as_bytes()).unwrap();
        let lines: Vec<&str> = r.markdown.lines().collect();
        assert_eq!(lines[0].matches('|').count(), MAX_COLUMNS + 1);
        assert_eq!(lines.len(), MAX_CELLS / MAX_COLUMNS + 1);
        let kinds: Vec<(LossKind, usize)> = r.losses.iter().map(|l| (l.kind, l.count)).collect();
        assert_eq!(kinds, [(LossKind::CorruptParts, 1)]);
    }

    #[test]
    fn hyperlinks_and_other_fields() {
        let rtf = "{\\rtf1 see {\\field{\\*\\fldinst{HYPERLINK \"http://x.org/a b\"}}{\\fldrslt{\\ul text}}} and {\\field{\\*\\fldinst HYPERLINK \\\\l \"bm\"}{\\fldrslt local}} {\\field{\\*\\fldinst PAGE}{\\fldrslt 3}}\\par}";
        let r = import_rtf(rtf.as_bytes()).unwrap();
        assert_eq!(
            r.markdown,
            "see [text](http://x.org/a%20b) and [local](#bm) 3\n"
        );
        assert!(r.losses.iter().any(|l| l.kind == LossKind::Fields));
    }

    #[test]
    fn footnotes_and_annotations() {
        let rtf = "{\\rtf1 text{\\super\\chftn}{\\footnote\\pard {\\super\\chftn} the note\\par} more{\\*\\annotation{\\*\\atnid x}comment body}\\par}";
        let r = import_rtf(rtf.as_bytes()).unwrap();
        assert_eq!(r.markdown, "text[^1] more\n\n[^1]: the note\n");
        assert!(r.losses.iter().any(|l| l.kind == LossKind::Comments));
    }

    #[test]
    fn pictures_become_assets_and_unsupported_ones_are_reported() {
        let rtf = "{\\rtf1 a{\\pict\\pngblip\\picw1 89504E47}b{\\*\\shppict{\\pict\\jpegblip ffd8}}{\\nonshppict{\\pict\\wmetafile8 0102}}c{\\pict\\emfblip 0102}\\par}";
        let r = import_rtf(rtf.as_bytes()).unwrap();
        assert_eq!(
            r.markdown,
            "a![](assets/image-1.png)b![](assets/image-2.jpg)c\n"
        );
        assert_eq!(r.assets[0].bytes, vec![0x89, 0x50, 0x4E, 0x47]);
        assert_eq!(r.assets[1].bytes, vec![0xFF, 0xD8]);
        assert!(
            r.losses
                .iter()
                .any(|l| l.kind == LossKind::UnsupportedImages)
        );
    }

    #[test]
    fn headers_shapes_columns_nested_tables_and_subsuper_are_reported() {
        let rtf = "{\\rtf1\\cols2{\\header head}{\\footer foot}{\\shp{\\*\\shpinst x}}\\pard\\itap2 x{\\super 2}{\\sub 1}\\par}";
        let r = import_rtf(rtf.as_bytes()).unwrap();
        let kinds: Vec<LossKind> = r.sorted_losses().iter().map(|l| l.kind).collect();
        for k in [
            LossKind::HeadersFooters,
            LossKind::VectorShapes,
            LossKind::Columns,
            LossKind::NestedTables,
            LossKind::SubSuperscript,
        ] {
            assert!(kinds.contains(&k), "{k:?}");
        }
        assert_eq!(r.markdown, "x21\n");
    }

    #[test]
    fn page_breaks_and_unknown_destinations() {
        assert_eq!(
            md("{\\rtf1 a\\par\\page b\\par{\\*\\unknown skipped}{\\colortbl;\\red0;}}"),
            "a\n\n<!-- pagebreak -->\n\nb\n"
        );
    }

    #[test]
    fn corrupt_input_is_tolerated() {
        let table: &[&[u8]] = &[
            b"{\\rtf1",
            b"{\\rtf1 }}}} text",
            b"{\\rtf1 \\'zz \\'4 \\",
            b"{\\rtf1 \\u99999999999 \\uc-5 \\u-1 x\\par",
            b"{\\rtf1 {\\pict\\pngblip 8}",
            b"{\\rtf1 \x80\x81\x82 \xff\\par}",
            b"{\\rtf1 \\f0\\fcharset999 \\'e4\\par}",
        ];
        for data in table {
            assert!(import_rtf(data).is_ok(), "{data:?}");
        }
        let deep = format!(
            "{{\\rtf1 {} x {}\\par}}",
            "{".repeat(1000),
            "}".repeat(1000)
        );
        assert!(import_rtf(deep.as_bytes()).unwrap().markdown.contains('x'));
    }

    #[test]
    fn font_charset_selects_code_page() {
        let rtf = "{\\rtf1\\ansicpg1252{\\fonttbl{\\f0\\fcharset0 A;}{\\f1\\fcharset238 B;}}\\f0 \\'bf \\f1 \\'bf\\par}";
        assert_eq!(md(rtf), "\u{bf} \u{17c}\n");
    }

    #[test]
    fn picture_data_keeps_only_its_hex_digits_and_empty_pictures_vanish() {
        // Characters that are not hex digits are skipped; an odd trailing digit is not a byte.
        let r = import_rtf(b"{\\rtf1 a{\\pict\\pngblip 89 50 zz4E 4Q7 f}b\\par}").unwrap();
        assert_eq!(r.markdown, "a![](assets/image-1.png)b\n");
        assert_eq!(r.assets[0].bytes, vec![0x89, 0x50, 0x4E, 0x47]);
        assert!(r.losses.is_empty());
        for rtf in [
            "{\\rtf1 a{\\pict}b\\par}",
            "{\\rtf1 a{\\pict\\pngblip}b\\par}",
        ] {
            let r = import_rtf(rtf.as_bytes()).unwrap();
            assert_eq!(r.markdown, "ab\n", "{rtf}");
            assert!(r.assets.is_empty() && r.losses.is_empty(), "{rtf}");
        }
        // A single digit is no picture, but it was data: reported.
        let r = import_rtf(b"{\\rtf1 a{\\pict\\pngblip 8}b\\par}").unwrap();
        assert_eq!(r.markdown, "ab\n");
        assert!(r.assets.is_empty());
        assert_eq!(
            r.losses.iter().map(|l| l.kind).collect::<Vec<_>>(),
            [LossKind::UnsupportedImages]
        );
    }

    #[test]
    fn list_table_entries_without_their_parameters_are_ignored() {
        // `\levelnfc` before any level, `\listid` and `\ls` without a number, `\ls` before a list id.
        let rtf = "{\\rtf1{\\*\\listtable{\\list\\levelnfc0\\listid}{\\list{\\listlevel\\levelnfc0}\\listid2}}{\\*\\listoverridetable{\\listoverride\\ls1}{\\listoverride\\listid2\\ls}{\\listoverride\\listid2\\ls2}}\\pard\\ls1 a\\par\\pard\\ls2 b\\par}";
        assert_eq!(md(rtf), "- a\n1. b\n");
    }

    #[test]
    fn switched_off_or_parameterless_words_change_nothing() {
        // (rtf, markdown, losses)
        type Case<'a> = (&'a str, &'a str, Vec<(LossKind, usize)>);
        let table: [Case; 6] = [
            (
                "{\\rtf1 a{\\v hid\\v0 shown}b\\par}",
                "ashownb\n",
                vec![(LossKind::HiddenText, 1)],
            ),
            ("{\\rtf1 a{\\super0 x}{\\sub0 y}b\\par}", "axyb\n", vec![]),
            ("{\\rtf1 a\\super\\nosupersub b\\par}", "ab\n", vec![]),
            ("{\\rtf1 a\\f b\\par}", "ab\n", vec![]),
            ("{\\rtf1 a\\itap1\\cols1 b\\par}", "ab\n", vec![]),
            ("{\\rtf1 a\\u b\\par}", "ab\n", vec![]),
        ];
        for (rtf, expected, losses) in table {
            let r = import_rtf(rtf.as_bytes()).unwrap();
            assert_eq!(r.markdown, expected, "{rtf}");
            let got: Vec<(LossKind, usize)> = r.losses.iter().map(|l| (l.kind, l.count)).collect();
            assert_eq!(got, losses, "{rtf}");
        }
    }

    #[test]
    fn empty_paragraphs_and_rows_add_nothing() {
        let table = [
            // an empty paragraph of a footnote
            (
                "{\\rtf1 x{\\footnote\\par note}\\par}",
                "x[^1]\n\n[^1]: note\n",
            ),
            // a row without cells
            ("{\\rtf1\\trowd\\row a\\par}", "a\n"),
        ];
        for (rtf, expected) in table {
            assert_eq!(md(rtf), expected, "{rtf}");
        }
    }

    #[test]
    fn paragraphs_of_one_table_cell_join_into_a_line() {
        let rtf = "{\\rtf1\\trowd\\cellx1000\\pard\\intbl a\\par\\par b\\par c\\cell\\row\\pard after\\par}";
        let r = import_rtf(rtf.as_bytes()).unwrap();
        assert_eq!(r.markdown, "| a b c |\n| --- |\n\nafter\n");
        let got: Vec<(LossKind, usize)> = r.losses.iter().map(|l| (l.kind, l.count)).collect();
        assert_eq!(got, [(LossKind::MultiParagraphCells, 2)]);
    }

    fn losses(rtf: &str) -> Vec<(LossKind, usize)> {
        let result = import_rtf(rtf.as_bytes()).unwrap();
        let losses = result.sorted_losses();
        losses.iter().map(|l| (l.kind, l.count)).collect()
    }

    #[test]
    fn text_that_looks_like_markdown_is_escaped() {
        let table = [
            (
                "{\\rtf1 a == b &amp; c & d\\par}",
                "a \\=\\= b \\&amp; c & d\n",
            ),
            ("{\\rtf1 > q\\par}", "\\> q\n"),
            ("{\\rtf1 ---\\par}", "\\---\n"),
            ("{\\rtf1 a\\line   - b\\par}", "a\\\n\\- b\n"),
            ("{\\rtf1\\pard\\outlinelevel0 C #\\par}", "# C \\#\n"),
            (
                "{\\rtf1\\pard{\\pntext 1.\\tab}# x\\line - y\\par}",
                "1. \\# x\\\n   \\- y\n",
            ),
        ];
        for (rtf, expected) in table {
            assert_eq!(md(rtf), expected, "{rtf}");
        }
    }

    #[test]
    fn special_characters_have_control_words() {
        assert_eq!(
            md(
                "{\\rtf1 a\\emspace b\\enspace c\\qmspace d\\zwbo e\\zwnj f\\zwj g\\ltrmark h\\rtlmark i\\zwnbo j\\par}"
            ),
            "a\u{2003}b\u{2002}c\u{2005}d\u{200b}e\u{200c}f\u{200d}g\u{200e}h\u{200f}i\u{2060}j\n"
        );
        // as the fallback of `\u` they count as one character
        assert_eq!(
            md("{\\rtf1 a\\u8212\\emdash b\\u160\\~c\\par}"),
            "a\u{2014}b\u{a0}c\n"
        );
        // a missing fallback does not swallow the end of the paragraph
        assert_eq!(md("{\\rtf1 a\\u8364\\par b\\par}"), "a\u{20ac}\n\nb\n");
    }

    #[test]
    fn second_bytes_of_east_asian_characters_may_be_plain_ascii() {
        let table = [
            // 0x8365 0x8358 0x8367
            (
                "{\\rtf1\\ansicpg932 \\'83e\\'83X\\'83\\'67!\\par}",
                "\u{30c6}\u{30b9}\u{30c8}!\n",
            ),
            // 0x835C ends in a backslash
            ("{\\rtf1\\ansicpg932 \\'83\\\\\\par}", "\u{30bd}\n"),
            // first bytes lie on both sides of the one-byte katakana
            ("{\\rtf1\\ansicpg932 \\'e0A\\par}", "\u{6f13}\n"),
            ("{\\rtf1\\ansicpg932 \\'b1A\\par}", "\u{ff71}A\n"),
            // a complete character does not take the letter behind it
            ("{\\rtf1\\ansicpg932 \\'82\\'a0e\\par}", "\u{3042}e\n"),
            ("{\\rtf1\\ansicpg936 \\'81A\\par}", "\u{4e04}\n"),
            ("{\\rtf1 \\'83\\{\\par}", "\u{192}{\n"),
        ];
        for (rtf, expected) in table {
            assert_eq!(md(rtf), expected, "{rtf}");
        }
    }

    #[test]
    fn text_without_a_font_uses_the_default_font() {
        // font 1 is Cyrillic: 0xC6 is U+0416 there and U+00C6 in code page 1252
        let rtf = "{\\rtf1\\ansicpg1252\\deff1{\\fonttbl{\\f0\\fcharset0 A;}{\\f1\\fcharset204 B;}}\\'c6\\f0\\'c6\\plain\\'c6\\par}";
        assert_eq!(md(rtf), "\u{416}\u{c6}\u{416}\n");
    }

    #[test]
    fn objects_show_their_result_and_skipped_groups_show_nothing() {
        let r = import_rtf(
            b"{\\rtf1 a{\\object\\objemb{\\*\\objdata 0102}{\\result{\\pict\\pngblip 8950}}}b\\par}",
        )
        .unwrap();
        assert_eq!(r.markdown, "a![](assets/image-1.png)b\n");
        let r = import_rtf(
            b"{\\rtf1{\\*\\listpicture{\\pict\\pngblip 8950}}{\\header h{\\pict\\pngblip 8950}{\\footnote n}}body\\par}",
        )
        .unwrap();
        assert_eq!(r.markdown, "body\n");
        assert!(r.assets.is_empty());
    }

    #[test]
    fn equations_leave_a_placeholder() {
        let rtf = "{\\rtf1 a {\\mmath{\\*\\moMath{\\mr x}}} b\\par}";
        assert_eq!(md(rtf), "a [equation] b\n");
        assert_eq!(losses(rtf), [(LossKind::UnsupportedEquations, 1)]);
    }

    #[test]
    fn binary_data_is_not_read_as_text() {
        let r = import_rtf(b"{\\rtf1 a{\\pict\\pngblip\\bin4 \x89}{\\}b{\\*\\x\\bin2 }}}c\\par}")
            .unwrap();
        assert_eq!(r.markdown, "a![](assets/image-1.png)bc\n");
        assert_eq!(r.assets[0].bytes, b"\x89}{\\");
        // a length beyond the end of the file, a negative one and none at all
        for rtf in ["{\\rtf1 a\\bin99 b}", "{\\rtf1 a\\bin-1 \\bin }"] {
            assert_eq!(md(rtf), "a\n", "{rtf}");
        }
    }

    #[test]
    fn deleted_text_is_dropped_and_inserted_text_stays() {
        let rtf = "{\\rtf1 a{\\deleted gone\\line gone}{\\revised new}\\deleted x\\plain b\\par}";
        assert_eq!(md(rtf), "anewb\n");
        assert_eq!(losses(rtf), [(LossKind::TrackedChanges, 3)]);
    }

    #[test]
    fn strikethrough_wins_over_underline() {
        // `~~~` at the start of a line would open a code block
        let rtf = "{\\rtf1 {\\strike\\ul x}\\par}";
        assert_eq!(md(rtf), "~~x~~\n");
        assert_eq!(losses(rtf), [(LossKind::Underline, 1)]);
    }

    #[test]
    fn an_empty_paragraph_with_a_line_is_a_rule() {
        let rtf = "{\\rtf1 a\\par\\pard\\brdrb\\brdrs\\par\\pard\\brdrt\\brdrs b\\par\\pard\\par}";
        assert_eq!(md(rtf), "a\n\n---\n\nb\n");
    }

    #[test]
    fn a_section_ends_its_last_paragraph() {
        let rtf = "{\\rtf1 a\\sect\\sectd b\\par}";
        assert_eq!(md(rtf), "a\n\nb\n");
        assert_eq!(losses(rtf), [(LossKind::SectionBreaks, 1)]);
    }

    #[test]
    fn items_keep_the_numbers_of_their_labels() {
        let items = |labels: &[&str]| -> String {
            let item = |label: &&str| format!("\\pard{{\\pntext {label}\\tab}}x\\par");
            format!("{{\\rtf1{}}}", labels.iter().map(item).collect::<String>())
        };
        let table: [(&[&str], &str); 5] = [
            (&["5.", "6."], "5. x\n6. x\n"),
            (&["(3)", "(4)"], "3. x\n4. x\n"),
            (&["1.2.", "1.3."], "2. x\n3. x\n"),
            // letters of symbol fonts are bullets
            (&["o", "\\'d8", "v"], "- x\n- x\n- x\n"),
            (&["a)", "b)"], "1. x\n2. x\n"),
        ];
        for (labels, expected) in table {
            assert_eq!(md(&items(labels)), expected, "{labels:?}");
        }
        assert_eq!(
            losses(&items(&["a)", "b)"])),
            [(LossKind::ListNumberingStyle, 2)]
        );
        // an item without text keeps its place
        assert_eq!(
            md("{\\rtf1\\pard{\\pntext 1.\\tab}\\par\\pard x\\par}"),
            "1.\n\nx\n"
        );
    }

    #[test]
    fn lists_without_labels_count_by_themselves() {
        let lists = "{\\*\\listtable{\\list{\\listlevel\\levelnfc0}{\\listlevel\\levelnfc2}\\listid1}}{\\*\\listoverridetable{\\listoverride\\listid1\\ls1}{\\listoverride\\listid1\\ls2}}";
        // the nested list 2 and the text do not restart list 1
        let rtf = format!(
            "{{\\rtf1{lists}\\pard\\ls1 a\\par\\pard\\ls2\\ilvl1 b\\par\\pard\\ls1 c\\par\\pard text\\par\\pard\\ls1 d\\par}}"
        );
        assert_eq!(md(&rtf), "1. a\n    1. b\n2. c\n\ntext\n\n3. d\n");
        // level 2 counts in Roman numerals
        assert_eq!(losses(&rtf), [(LossKind::ListNumberingStyle, 1)]);
    }

    #[test]
    fn a_ballot_box_as_the_label_makes_a_task() {
        let rtf = "{\\rtf1\\pard{\\pntext\\u9744?\\tab}a\\par\\pard{\\pntext\\u9746?\\tab}b\\par}";
        assert_eq!(md(rtf), "- [ ] a\n- [x] b\n");
    }

    #[test]
    fn list_paragraphs_continue_an_item_and_quotes_join() {
        let styles = "{\\stylesheet{\\s15 Quote;}{\\s16 List Paragraph;}{\\s7 heading 7;}{\\s17\\sbasedon16 My Body;}{\\s18\\sbasedon15 My Quote;}{\\s19\\sbasedon20 A;}{\\s20\\sbasedon19 B;}{\\cs21\\sbasedon16 C;}{\\s22 D;}}";
        let table = [
            // styles based on them count too, one after the other and not in a circle
            (
                "\\pard{\\pntext 1.\\tab}a\\par\\pard\\s17\\li720 b\\par\\pard\\s18 c\\par\\pard\\s19 d\\par",
                "1. a\n\n    b\n\n> c\n\nd\n",
            ),
            // the base of a character style is not that of the style behind it
            (
                "\\pard{\\pntext 1.\\tab}a\\par\\pard\\s22\\li720 b\\par",
                "1. a\n\nb\n",
            ),
            (
                "\\pard{\\pntext 1.\\tab}a\\par\\pard\\s16\\li720 b\\par\\pard{\\pntext 2.\\tab}c\\par",
                "1. a\n\n    b\n2. c\n",
            ),
            (
                "\\pard{\\pntext\\'b7\\tab}a\\par\\pard\\s16\\li720 # b\\par\\pard\\s16\\li720 - c\\par",
                "- a\n\n    \\# b\n\n    \\- c\n",
            ),
            // the first text of an item without text of its own
            (
                "\\pard{\\pntext 1.\\tab}\\par\\pard\\s16\\li720 b\\par",
                "1. b\n",
            ),
            (
                "\\pard{\\pntext 1.\\tab}a\\par\\pard\\ilvl1{\\pntext 1.\\tab}\\par\\pard\\s16\\li720 b\\par",
                "1. a\n\n    1.\n\n    b\n",
            ),
            ("\\pard\\s16\\li720 alone\\par", "alone\n"),
            (
                "\\pard\\s15 a\\par\\pard\\s15 # b\\par\\pard c\\par",
                "> a\n>\n> \\# b\n\nc\n",
            ),
            ("\\pard\\s7 deep\\par", "###### deep\n"),
        ];
        for (body, expected) in table {
            let rtf = format!("{{\\rtf1{styles}{body}}}");
            assert_eq!(md(&rtf), expected, "{body}");
        }
    }

    #[test]
    fn nested_cells_and_labels_stay_in_their_cell() {
        // the text of a nested table belongs to the cell around it
        assert_eq!(
            md(
                "{\\rtf1\\trowd\\cellx1\\cellx2\\pard\\intbl a\\par\\pard\\intbl\\itap2 b\\nestcell c\\nestcell{\\*\\nesttableprops\\trowd\\nestrow}{\\nonesttables\\par}\\pard\\intbl d\\cell e\\cell\\row}"
            ),
            "| a b c d | e |\n| --- | --- |\n"
        );
        // the label does not turn the next paragraph into an item
        assert_eq!(
            md(
                "{\\rtf1\\trowd\\cellx1\\cellx2\\pard\\intbl{\\pntext 1.\\tab}x\\cell{\\pntext\\'b7\\tab}y\\cell\\row\\pard z\\par}"
            ),
            "| 1. x | \u{2022} y |\n| --- | --- |\n\nz\n"
        );
    }

    #[test]
    fn cells_keep_their_alignment_and_paragraphs_report_it() {
        let rtf = "{\\rtf1\\trowd\\pard\\intbl\\qc a\\cell\\pard\\intbl\\qr b\\cell\\pard\\intbl\\ql c\\cell\\row\\pard\\qc d\\par}";
        assert_eq!(md(rtf), "| a | b | c |\n| :-: | --: | --- |\n\nd\n");
        assert_eq!(losses(rtf), [(LossKind::Alignment, 1)]);
    }

    #[test]
    fn highlights_come_from_the_color_table() {
        let rtf = "{\\rtf1{\\colortbl;\\red255\\green255\\blue0\\ctint255;\\red0\\green255\\blue255;}{\\highlight1 y} {\\highlight2 c} {\\highlight0 n}{\\highlight9 x}\\par}";
        assert_eq!(md(rtf), "==y== =={blue}c== nx\n");
    }

    #[test]
    fn monospace_text_is_code() {
        let head = "{\\fonttbl{\\f0 Arial;}{\\f1 Courier New;}}{\\stylesheet{\\s15 Quote;}{\\s16 List Paragraph;}}";
        let table = [
            (
                "\\pard a {\\f1 b*c} d\\par\\pard\\f1 x\\tab y\\par\\par z\\line w\\par\\pard\\plain end\\par",
                "a `b*c` d\n\n```\nx\ty\n\nz\nw\n```\n\nend\n",
            ),
            // the paragraph mark has the font of the text: inline code that fills its paragraph
            (
                "\\pard {\\f1 a}\\par{\\f1 b}\\line{\\f1 c}\\par",
                "`a`\n\n`b`\\\n`c`\n",
            ),
            ("\\pard\\f1 a{\\f0  b}\\par", "`a` b\n"),
            // the last paragraph has no mark
            ("\\pard\\f1 a\\par b", "```\na\nb\n```\n"),
            // Word puts space below every paragraph, shaded or not; ours ends the block
            ("\\pard\\sa160\\f1 a\\par b\\par", "```\na\nb\n```\n"),
            (
                "\\pard\\sa160\\cbpat2\\f1 a\\par b\\par",
                "```\na\nb\n```\n",
            ),
            (
                "\\pard\\sa161\\cbpat8\\f1 a\\par b\\par",
                "```\na\n```\n\n```\nb\n```\n",
            ),
            // an empty line starts no block unless it is shaded
            ("\\pard\\f1\\par a\\par", "```\na\n```\n"),
            ("\\pard\\cbpat2\\f1\\par a\\par", "```\n\na\n```\n"),
            (
                "\\pard\\s15\\f1 a\\par\\pard\\par\\pard\\plain b\\par",
                "> ```\n> a\n> ```\n\nb\n",
            ),
            // a deeper indent in an item is no other block
            (
                "\\pard{\\pntext 1.\\tab}x\\par\\pard\\s16\\li720\\f1 a\\par\\li1440 b\\par",
                "1. x\n\n    ```\n    a\n    b\n    ```\n",
            ),
            // whatever is not code ends the block
            (
                "\\pard\\s15\\f1 a\\par\\pard b\\par",
                "> ```\n> a\n> ```\n\n```\nb\n```\n",
            ),
            (
                "\\pard\\f1 a\\par\\pard\\plain\\outlinelevel0 b\\par",
                "```\na\n```\n\n# b\n",
            ),
            (
                "\\pard\\f1 a\\par\\pard\\plain{\\pntext 1.\\tab}b\\par",
                "```\na\n```\n\n1. b\n",
            ),
            (
                "\\pard\\f1 a\\par\\trowd\\pard\\plain\\intbl b\\cell\\row\\pard c\\par",
                "```\na\n```\n\n| b |\n| --- |\n\nc\n",
            ),
            (
                "\\pard\\f1 a\\page\\f0 b\\par",
                "```\na\n```\n\n<!-- pagebreak -->\n\nb\n",
            ),
        ];
        for (body, expected) in table {
            assert_eq!(md(&format!("{{\\rtf1{head}{body}}}")), expected, "{body}");
        }
    }

    #[test]
    fn pictures_keep_their_description_and_display_width() {
        // 3000 twips at half size are 100 pixels
        let rtf = "{\\rtf1{\\pict{\\*\\picprop{\\sp{\\sn wzDescription}{\\sv A cat}}{\\sp{\\sn wzName}{\\sv n}}}\\pngblip\\picwgoal3000\\picscalex50 89}\\par}";
        assert_eq!(md(rtf), "![A cat|100](assets/image-1.png)\n");
    }

    #[test]
    fn link_targets_are_unescaped_encoded_and_checked() {
        let link = |target: &str| {
            format!(
                "{{\\rtf1 {{\\field{{\\*\\fldinst HYPERLINK \"{target}\"}}{{\\fldrslt t}}}}\\par}}"
            )
        };
        let table = [
            ("http://x.org/a(b", "[t](<http://x.org/a(b>)\n"),
            // a field doubles the backslash, and so does RTF
            ("C:\\\\\\\\a", "[t](C:\\\\a)\n"),
            ("javascript:alert(1)", "t\n"),
        ];
        for (target, expected) in table {
            assert_eq!(md(&link(target)), expected, "{target}");
        }
    }

    #[test]
    fn footnotes_keep_their_paragraphs_and_the_text_around_them() {
        let table = [
            (
                "{\\rtf1 x{\\footnote a\\par 1. b\\par}y\\par}",
                "x[^1]y\n\n[^1]: a\n\n    1\\. b\n",
            ),
            // a note inside a note is part of its text
            (
                "{\\rtf1 a{\\footnote b{\\footnote c}d}e\\par}",
                "a[^1]e\n\n[^1]: bcd\n",
            ),
            // the end of a truncated file ends the note
            ("{\\rtf1 x{\\footnote note", "x[^1]\n\n[^1]: note\n"),
        ];
        for (rtf, expected) in table {
            assert_eq!(md(rtf), expected, "{rtf}");
        }
        // the raised reference mark is no lost formatting
        assert!(losses("{\\rtf1 x{\\super\\chftn}{\\footnote{\\super\\chftn} n}\\par}").is_empty());
    }
}
