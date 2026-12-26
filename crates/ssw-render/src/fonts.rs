//! Bundled fonts, lazily loaded font files and installed Windows fonts for the Typst world.
//!
//! The bundled fonts cover Latin, Greek, Cyrillic and mathematics. A document in another script
//! gets the installed fonts that Windows itself shows it with.

use std::collections::{BTreeSet, HashMap};
use std::ops::RangeInclusive;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, Mutex, OnceLock};

use thiserror::Error;
use typst::foundations::Bytes;
use typst::text::{Font, FontBook, FontInfo};
use typst::utils::LazyHash;
use usvg::fontdb::{Family, Query, Weight};

use crate::svg_to_scene::{DEFAULT_FONT_FAMILY, SYSTEM_FONTS};
use crate::world::lock;

/// Family name of the bundled math font.
pub const MATH_FAMILY: &str = "New Computer Modern Math";
/// Family name of the bundled text font (regular, italic and bold).
pub const TEXT_FAMILY: &str = "New Computer Modern";
/// Family name of the bundled monospace font used for code.
pub const MONO_FAMILY: &str = "Cascadia Mono";

static NEWCM_MATH: &[u8] = include_bytes!("../../../assets/fonts/NewCMMath-Regular.otf");
static NEWCM_REGULAR: &[u8] = include_bytes!("../../../assets/fonts/NewCM10-Regular.otf");
static NEWCM_ITALIC: &[u8] = include_bytes!("../../../assets/fonts/NewCM10-Italic.otf");
static NEWCM_BOLD: &[u8] = include_bytes!("../../../assets/fonts/NewCM10-Bold.otf");
static CASCADIA_MONO: &[u8] = include_bytes!("../../../assets/fonts/CascadiaMono.ttf");

/// The font files compiled into the executable.
pub const BUNDLED_FILES: [&[u8]; 5] = [
    NEWCM_MATH,
    NEWCM_REGULAR,
    NEWCM_ITALIC,
    NEWCM_BOLD,
    CASCADIA_MONO,
];

/// Windows fonts for characters the bundled fonts lack, in the order they are tried. A range ties
/// a font to texts with a character of that range: Han characters do not tell their language, but
/// next to kana they are Japanese and next to Hangul Korean.
const INSTALLED_FAMILIES: [(&str, Option<RangeInclusive<char>>); 13] = [
    (DEFAULT_FONT_FAMILY, None),
    ("Segoe UI Emoji", None),
    ("Segoe UI Symbol", None),
    ("Yu Gothic", Some('\u{3040}'..='\u{30ff}')),
    ("Malgun Gothic", Some('\u{ac00}'..='\u{d7a3}')),
    ("Microsoft YaHei", None),
    ("Microsoft JhengHei", None),
    ("Leelawadee UI", None),
    ("Nirmala UI", None),
    ("Ebrima", None),
    ("Gadugi", None),
    ("Segoe UI Historic", None),
    ("SimSun-ExtB", None),
];

/// Why a font file could not be added.
#[derive(Debug, Error)]
pub enum FontError {
    #[error("cannot read font file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("{path} contains no usable font face")]
    NoFaces { path: PathBuf },
}

/// Parsed bundled faces, shared by every [`FontSet`] (parsing the 3.7 MB of fonts happens once).
fn bundled_fonts() -> &'static [Font] {
    static FONTS: LazyLock<Vec<Font>> = LazyLock::new(|| {
        BUNDLED_FILES
            .iter()
            .flat_map(|data| Font::iter(Bytes::new(*data)))
            .collect()
    });
    &FONTS
}

/// The regular and the bold face of an installed font family; empty when it is not installed.
fn installed_faces(family: &str) -> Vec<Font> {
    let mut ids: Vec<_> = [Weight::NORMAL, Weight::BOLD]
        .into_iter()
        .filter_map(|weight| {
            SYSTEM_FONTS.query(&Query {
                families: &[Family::Name(family)],
                weight,
                ..Query::default()
            })
        })
        .collect();
    ids.dedup();
    ids.into_iter()
        .filter_map(|id| {
            SYSTEM_FONTS.with_face_data(id, |data, index| {
                Font::new(Bytes::new(data.to_vec()), index)
            })
        })
        .flatten()
        .collect()
}

/// Whether `c` is drawn with a glyph of its own. Private use characters are left out: no font
/// knows what they mean.
fn needs_glyph(c: char) -> bool {
    !(c.is_whitespace()
        || c.is_control()
        || matches!(
            c,
            '\u{200b}'..='\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2060}'..='\u{206f}'
                | '\u{e000}'..='\u{f8ff}'
                | '\u{fe00}'..='\u{fe0f}'
                | '\u{feff}'
                | '\u{e0000}'..='\u{10ffff}'
        ))
}

#[derive(Clone)]
enum Slot {
    Loaded(Font),
    /// A face of a font file on disk: only its metadata is known until a document uses it.
    Lazy {
        path: PathBuf,
        index: u32,
        font: OnceLock<Option<Font>>,
    },
}

/// The faces available to a Typst world: the bundled fonts first, then optional font files that
/// are parsed on first use.
pub struct FontSet {
    slots: Vec<Slot>,
    book: LazyHash<FontBook>,
    /// Faces of the installed families that were looked at, by family name.
    installed: Mutex<HashMap<&'static str, Vec<Font>>>,
}

impl std::fmt::Debug for FontSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FontSet")
            .field("faces", &self.slots.len())
            .finish()
    }
}

impl Default for FontSet {
    fn default() -> Self {
        Self::bundled()
    }
}

impl FontSet {
    /// Only the bundled fonts.
    pub fn bundled() -> Self {
        let fonts = bundled_fonts();
        Self {
            slots: fonts.iter().cloned().map(Slot::Loaded).collect(),
            book: LazyHash::new(FontBook::from_fonts(fonts.iter())),
            installed: Mutex::default(),
        }
    }

    /// This set together with installed Windows fonts for the characters of `text` it has no
    /// glyphs for, and with the font SVG text is set in when there are `svgs`. `None` when the
    /// set is complete already.
    pub(crate) fn completed_for(&self, text: &str, svgs: bool) -> Option<Self> {
        let mut missing: BTreeSet<char> = text.chars().collect();
        missing.retain(|&c| {
            let covered = |slot| {
                self.book
                    .info(slot)
                    .is_some_and(|info| info.coverage.contains(u32::from(c)))
            };
            needs_glyph(c) && !(0..self.len()).any(covered)
        });
        if missing.is_empty() && !svgs {
            return None;
        }
        let mut slots = self.slots.clone();
        let mut book = FontBook::from_infos(self.book_infos());
        let mut installed = lock(&self.installed);
        for (family, script) in &INSTALLED_FAMILIES {
            let required = svgs && *family == DEFAULT_FONT_FAMILY;
            let in_script = |c: &char| script.as_ref().is_none_or(|script| script.contains(c));
            if !required && !missing.iter().any(in_script) {
                continue;
            }
            let faces = &*installed
                .entry(*family)
                .or_insert_with(|| installed_faces(family));
            let before = missing.len();
            missing.retain(|&c| {
                !faces
                    .iter()
                    .any(|face| face.info().coverage.contains(u32::from(c)))
            });
            if required || missing.len() < before {
                for face in faces {
                    book.push(face.info().clone());
                    slots.push(Slot::Loaded(face.clone()));
                }
            }
        }
        Some(Self {
            slots,
            book: LazyHash::new(book),
            installed: Mutex::default(),
        })
    }

    /// Number of faces (bundled and added).
    pub fn len(&self) -> usize {
        self.slots.len()
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    pub fn book(&self) -> &LazyHash<FontBook> {
        &self.book
    }

    /// Adds every face of the font file at `path` (a `.ttf`/`.otf`/`.ttc`). Only the metadata is
    /// read now; a face is parsed when a document first selects it. Returns the number of faces.
    pub fn add_file(&mut self, path: &Path) -> Result<usize, FontError> {
        let data = std::fs::read(path).map_err(|source| FontError::Read {
            path: path.to_owned(),
            source,
        })?;
        let infos: Vec<FontInfo> = FontInfo::iter(&data).collect();
        if infos.is_empty() {
            return Err(FontError::NoFaces {
                path: path.to_owned(),
            });
        }
        let count = infos.len();
        let mut book = FontBook::from_infos(self.book_infos());
        for (index, info) in infos.into_iter().enumerate() {
            book.push(info);
            self.slots.push(Slot::Lazy {
                path: path.to_owned(),
                // A collection holds far fewer than 2^32 faces.
                index: index as u32,
                font: OnceLock::new(),
            });
        }
        self.book = LazyHash::new(book);
        Ok(count)
    }

    fn book_infos(&self) -> Vec<FontInfo> {
        (0..self.slots.len())
            .filter_map(|i| self.book.info(i).cloned())
            .collect()
    }

    /// The face with the given book index, loading it if necessary.
    pub fn font(&self, index: usize) -> Option<Font> {
        match self.slots.get(index)? {
            Slot::Loaded(font) => Some(font.clone()),
            Slot::Lazy { path, index, font } => font
                .get_or_init(|| {
                    let data = std::fs::read(path).ok()?;
                    Font::new(Bytes::new(data), *index)
                })
                .clone(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use typst::text::{FontStretch, FontStyle, FontVariant, FontWeight};

    fn regular() -> FontVariant {
        FontVariant::new(FontStyle::Normal, FontWeight::REGULAR, FontStretch::NORMAL)
    }

    #[test]
    fn bundled_faces_resolve_by_family() {
        let set = FontSet::bundled();
        assert_eq!(set.len(), 5);
        assert!(!set.is_empty());
        for family in [TEXT_FAMILY, MATH_FAMILY, MONO_FAMILY] {
            let font = set
                .book()
                .select(&family.to_lowercase(), regular())
                .and_then(|index| set.font(index));
            assert_eq!(
                font.map(|font| font.info().family.to_lowercase()),
                Some(family.to_lowercase()),
                "{family}"
            );
        }
        assert!(set.font(99).is_none());
        assert!(format!("{set:?}").contains("5"));
        assert_eq!(FontSet::default().len(), 5);
    }

    fn families(set: &FontSet) -> Vec<&str> {
        set.book().families().map(|(name, _)| name).collect()
    }

    #[test]
    fn texts_the_bundled_fonts_cover_need_no_installed_font() {
        let set = FontSet::bundled();
        for text in [
            "",
            "Grüße, Ελλάδα, Москва ∑ →\n\t",
            "שלום",
            "مرحبا",
            "\u{200d}\u{fe0f}\u{f8ff}\u{202e}\u{e0067}\u{e007f}",
        ] {
            assert!(set.completed_for(text, false).is_none(), "{text:?}");
        }
    }

    #[test]
    fn the_script_of_a_text_decides_which_installed_fonts_join() {
        let set = FontSet::bundled();
        let table = [
            ("สวัสดี", "Leelawadee UI", "Microsoft YaHei"),
            ("漢字とかな", "Yu Gothic", "Microsoft YaHei"),
            ("한국어", "Malgun Gothic", "Yu Gothic"),
            ("简体中文", "Microsoft YaHei", "Yu Gothic"),
        ];
        for (text, joins, stays_out) in table {
            let complete = set.completed_for(text, false).expect(text);
            let families = families(&complete);
            assert!(families.contains(&joins), "{text}: {families:?}");
            assert!(!families.contains(&stays_out), "{text}: {families:?}");
            for c in text.chars() {
                let covered = (0..complete.len())
                    .filter_map(|index| complete.font(index))
                    .any(|font| font.info().coverage.contains(u32::from(c)));
                assert!(covered, "{c}");
            }
        }
    }

    #[test]
    fn svg_text_gets_its_font_even_when_every_character_is_covered() {
        let complete = FontSet::bundled()
            .completed_for("plain", true)
            .expect("the SVG font");
        assert!(families(&complete).contains(&DEFAULT_FONT_FAMILY));
        assert!(installed_faces("No Such Font Family").is_empty());
    }

    #[test]
    fn add_file_registers_faces_lazily() {
        let dir = std::env::temp_dir().join(format!("ssw-render-fonts-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let file = dir.join("copy.ttf");
        std::fs::write(&file, CASCADIA_MONO).expect("write font");

        let mut set = FontSet::bundled();
        assert_eq!(set.add_file(&file).expect("added"), 1);
        assert_eq!(set.len(), 6);
        let font = set.font(5).expect("lazy face loads");
        assert_eq!(font.info().family.to_lowercase(), "cascadia mono");
        // Second access hits the cached face.
        assert!(set.font(5).is_some());

        // The file disappears after registration: the face is simply unavailable.
        let mut set2 = FontSet::bundled();
        set2.add_file(&file).expect("added");
        std::fs::remove_file(file).expect("remove");
        assert!(set2.font(5).is_none());
        std::fs::remove_dir_all(dir).expect("cleanup");
    }

    #[test]
    fn add_file_reports_errors() {
        let dir = std::env::temp_dir().join(format!("ssw-render-fonts-err-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let mut set = FontSet::bundled();
        let nope = dir.join("nope.ttf");
        let missing = set.add_file(&nope).expect_err("missing file");
        assert!(
            missing
                .to_string()
                .starts_with(&format!("cannot read font file {}: ", nope.display())),
            "{missing}"
        );
        let cause = std::error::Error::source(&missing).expect("the I/O error is the source");
        assert_eq!(
            cause
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind),
            Some(std::io::ErrorKind::NotFound)
        );
        let junk = dir.join("junk.ttf");
        std::fs::write(&junk, b"not a font").expect("write");
        let err = set.add_file(&junk).expect_err("not a font");
        assert_eq!(
            err.to_string(),
            format!("{} contains no usable font face", junk.display())
        );
        assert!(std::error::Error::source(&err).is_none());
        assert_eq!(set.len(), 5);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
