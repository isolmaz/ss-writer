//! The Typst [`World`]: in-memory main source, bundled fonts, optional font files, virtual
//! files, file access restricted to one allow-listed directory and no network. A document with
//! characters the bundled fonts lack is compiled with installed Windows fonts added.
//!
//! One instance is meant to be reused: Typst's `comemo` cache keeps everything that did not
//! change between two compilations, so recompiling a similar document costs milliseconds.

use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use comemo::Track;
use image::ImageReader;
use thiserror::Error;
use typst::diag::{FileError, FileResult, Severity};
use typst::foundations::{Bytes, Datetime, Duration};
use typst::syntax::{FileId, RootedPath, Source, VirtualPath, VirtualRoot};
use typst::text::{Font, FontBook};
use typst::utils::LazyHash;
use typst::visualize::{ExchangeFormat, RasterImage, SvgImage};
use typst::{Library, LibraryExt, World};
use typst_layout::PagedDocument;

use crate::fonts::{FontError, FontSet};

/// Virtual directory that holds the vendored MiTeX command specification.
pub const MITEX_DIR: &str = "mitex";

const MITEX_FILES: [(&str, &str); 3] = [
    (
        "mitex/mod.typ",
        include_str!("../../../third_party/mitex-spec/mod.typ"),
    ),
    (
        "mitex/prelude.typ",
        include_str!("../../../third_party/mitex-spec/prelude.typ"),
    ),
    (
        "mitex/latex/standard.typ",
        include_str!("../../../third_party/mitex-spec/latex/standard.typ"),
    ),
];

/// Largest file that is read from the document's directory, in bytes.
const MAX_FILE_BYTES: u64 = 256 * 1024 * 1024;

/// Most pixels of a raster image: decoded, they take 400 MB.
const MAX_IMAGE_PIXELS: u64 = 100_000_000;

/// For how many further compilations Typst's caches keep a result nobody asked for again.
const CACHE_AGE: usize = 10;

/// A Typst compilation failed.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{message}")]
pub struct CompileError {
    /// The error messages, joined with ` | `.
    pub message: String,
    /// Hints attached to the errors.
    pub hints: Vec<String>,
}

/// A virtual file name that Typst cannot represent (for example one that escapes the root).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid virtual file path {0:?}")]
pub struct InvalidPath(pub String);

/// Today's date as `(year, month, day)`.
pub type Date = (i32, u8, u8);

/// Typst world implementation. All methods take `&self`; compilations are serialized internally
/// because they share the main source.
pub struct TypstWorld {
    library: LazyHash<Library>,
    fonts: FontSet,
    main: FileId,
    main_source: Mutex<Source>,
    /// Canonical allow-listed directory; `None` = no disk access at all.
    root: Option<PathBuf>,
    virtual_files: Mutex<HashMap<FileId, Bytes>>,
    sources: Mutex<HashMap<FileId, Source>>,
    files: Mutex<HashMap<FileId, Bytes>>,
    today: Mutex<Option<Date>>,
    compile_lock: Mutex<()>,
}

impl std::fmt::Debug for TypstWorld {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TypstWorld")
            .field("root", &self.root)
            .field("fonts", &self.fonts)
            .finish()
    }
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // A panic while holding one of these locks cannot leave the data inconsistent.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn project_id(path: &str) -> Result<FileId, InvalidPath> {
    let vpath = VirtualPath::new(path).map_err(|_| InvalidPath(path.to_owned()))?;
    Ok(RootedPath::new(VirtualRoot::Project, vpath).intern())
}

impl TypstWorld {
    /// A world with the bundled fonts. File reads (`image(...)`, `read(...)`, imports) are only
    /// allowed below `root` (the directory of the open document); with `None` nothing is read
    /// from disk.
    pub fn new(root: Option<&Path>) -> Self {
        let main_source = Source::detached(String::new());
        let main = main_source.id();
        let virtual_files = MITEX_FILES
            .iter()
            .filter_map(|(name, text)| {
                project_id(name)
                    .ok()
                    .map(|id| (id, Bytes::from_string(*text)))
            })
            .collect();
        Self {
            library: LazyHash::new(Library::default()),
            fonts: FontSet::bundled(),
            main,
            main_source: Mutex::new(main_source),
            root: root.and_then(|r| std::fs::canonicalize(r).ok()),
            virtual_files: Mutex::new(virtual_files),
            sources: Mutex::default(),
            files: Mutex::default(),
            today: Mutex::new(None),
            compile_lock: Mutex::new(()),
        }
    }

    /// The canonical allow-listed directory.
    pub fn root(&self) -> Option<&Path> {
        self.root.as_deref()
    }

    /// Fixes the value returned by Typst's `datetime.today()` (default: the system date, UTC).
    pub fn set_today(&self, date: Option<Date>) {
        *lock(&self.today) = date;
    }

    /// Adds the faces of a font file; they are parsed when first used. Returns the face count.
    pub fn add_font_file(&mut self, path: &Path) -> Result<usize, FontError> {
        self.fonts.add_file(path)
    }

    /// Registers an in-memory file at `path` (relative to the project root, e.g. `diagram-1.svg`).
    /// It shadows a file on disk with the same path.
    pub fn set_virtual_file(&self, path: &str, bytes: Vec<u8>) -> Result<(), InvalidPath> {
        let id = project_id(path)?;
        lock(&self.virtual_files).insert(id, Bytes::new(bytes));
        lock(&self.sources).remove(&id);
        Ok(())
    }

    /// Forgets files read from disk (call after the files may have changed).
    pub fn clear_file_cache(&self) {
        lock(&self.files).clear();
        lock(&self.sources).clear();
    }

    /// Whether `path` (relative to the project root) names a readable file inside the
    /// allow-listed directory, or a virtual file.
    pub fn file_available(&self, path: &str) -> bool {
        match project_id(path) {
            Ok(id) => lock(&self.virtual_files).contains_key(&id) || self.disk_path(id).is_ok(),
            Err(_) => false,
        }
    }

    /// The Typst format name of the picture at `path` (relative to the project root), judged by
    /// its content. `None` when Typst cannot draw it, which would fail the whole compilation: it
    /// is not available, damaged or too large, or an SVG that refers to files it cannot have.
    pub fn image_format(&self, path: &str) -> Option<&'static str> {
        let id = project_id(path).ok()?;
        let bytes = self.read_bytes(id).ok()?;
        let Some(format) = ExchangeFormat::detect(&bytes) else {
            let world: &dyn World = self;
            return SvgImage::with_fonts_images(bytes, world.track(), &[], Some(id))
                .is_ok()
                .then_some("svg");
        };
        // The size comes from the header: decoding a huge image would take the memory already.
        let (width, height) =
            ImageReader::with_format(Cursor::new(bytes.as_slice()), format.into())
                .into_dimensions()
                .ok()?;
        if u64::from(width) * u64::from(height) > MAX_IMAGE_PIXELS {
            return None;
        }
        RasterImage::plain(bytes, format).ok()?;
        Some(match format {
            ExchangeFormat::Png => "png",
            ExchangeFormat::Jpg => "jpg",
            ExchangeFormat::Gif => "gif",
            ExchangeFormat::Webp => "webp",
        })
    }

    /// The text of every SVG file a compilation may draw.
    fn svg_text(&self) -> String {
        let mut text = String::new();
        for files in [&self.virtual_files, &self.files] {
            for (id, bytes) in lock(files).iter() {
                if id.get().vpath().extension() == Some("svg") {
                    text.push_str(&String::from_utf8_lossy(bytes));
                }
            }
        }
        text
    }

    /// Compiles `source` as the main file. Calls are serialized.
    pub fn compile(&self, source: &str) -> Result<PagedDocument, CompileError> {
        let _guard = lock(&self.compile_lock);
        lock(&self.main_source).replace(source);
        let mut text = self.svg_text();
        let svgs = !text.is_empty();
        text.push_str(source);
        let complete = self
            .fonts
            .completed_for(&text, svgs)
            .map(|fonts| CompleteWorld { world: self, fonts });
        let world: &dyn World = match &complete {
            Some(complete) => complete,
            None => self,
        };
        let warned = typst::compile::<PagedDocument>(world);
        // Typst never forgets a result by itself: every formula and image would stay in memory.
        comemo::evict(CACHE_AGE);
        warned.output.map_err(|diagnostics| {
            let errors = || diagnostics.iter().filter(|d| d.severity == Severity::Error);
            CompileError {
                message: errors()
                    .map(|d| d.message.to_string())
                    .collect::<Vec<_>>()
                    .join(" | "),
                hints: errors()
                    .flat_map(|d| d.hints.iter().map(|h| h.v.to_string()))
                    .collect(),
            }
        })
    }

    /// The real path of a project file, checked against the allow-list.
    fn disk_path(&self, id: FileId) -> FileResult<PathBuf> {
        let rooted = id.get();
        let (VirtualRoot::Project, Some(root)) = (rooted.root(), self.root.as_deref()) else {
            return Err(FileError::AccessDenied);
        };
        let path = rooted
            .vpath()
            .realize(root)
            .map_err(|_| FileError::AccessDenied)?;
        // Symbolic links and junctions may point out of the allow-listed directory.
        let real = std::fs::canonicalize(&path).map_err(|e| FileError::from_io(e, &path))?;
        if real.starts_with(root) {
            Ok(real)
        } else {
            Err(FileError::AccessDenied)
        }
    }

    fn read_bytes(&self, id: FileId) -> FileResult<Bytes> {
        if let Some(bytes) = lock(&self.virtual_files).get(&id) {
            return Ok(bytes.clone());
        }
        if let Some(bytes) = lock(&self.files).get(&id) {
            return Ok(bytes.clone());
        }
        let path = self.disk_path(id)?;
        if std::fs::metadata(&path).is_ok_and(|file| file.len() > MAX_FILE_BYTES) {
            return Err(FileError::Other(Some("file is too large".into())));
        }
        let data = std::fs::read(&path).map_err(|e| FileError::from_io(e, &path))?;
        let bytes = Bytes::new(data);
        lock(&self.files).insert(id, bytes.clone());
        Ok(bytes)
    }
}

/// Proleptic Gregorian date of a day count since 1970-01-01.
fn civil_from_days(days: i64) -> Date {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    // Month 1..=12 and day 1..=31 always fit; years are far inside i32.
    (year as i32, month as u8, day as u8)
}

fn system_today() -> Date {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    civil_from_days(i64::try_from(secs / 86_400).unwrap_or(0))
}

impl World for TypstWorld {
    fn library(&self) -> &LazyHash<Library> {
        &self.library
    }

    fn book(&self) -> &LazyHash<FontBook> {
        self.fonts.book()
    }

    fn main(&self) -> FileId {
        self.main
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        if id == self.main {
            return Ok(lock(&self.main_source).clone());
        }
        if let Some(source) = lock(&self.sources).get(&id) {
            return Ok(source.clone());
        }
        let bytes = self.read_bytes(id)?;
        let text = std::str::from_utf8(&bytes).map_err(|_| FileError::InvalidUtf8)?;
        let source = Source::new(id, text.to_owned());
        lock(&self.sources).insert(id, source.clone());
        Ok(source)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        if id == self.main {
            return Ok(Bytes::from_string(
                lock(&self.main_source).text().to_owned(),
            ));
        }
        self.read_bytes(id)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.font(index)
    }

    fn today(&self, _offset: Option<Duration>) -> Option<Datetime> {
        let (year, month, day) = lock(&self.today).unwrap_or_else(system_today);
        Datetime::from_ymd(year, month, day)
    }
}

/// A [`TypstWorld`] with the fonts one document needs.
struct CompleteWorld<'a> {
    world: &'a TypstWorld,
    fonts: FontSet,
}

impl World for CompleteWorld<'_> {
    fn library(&self) -> &LazyHash<Library> {
        self.world.library()
    }

    fn book(&self) -> &LazyHash<FontBook> {
        self.fonts.book()
    }

    fn main(&self) -> FileId {
        World::main(self.world)
    }

    fn source(&self, id: FileId) -> FileResult<Source> {
        self.world.source(id)
    }

    fn file(&self, id: FileId) -> FileResult<Bytes> {
        self.world.file(id)
    }

    fn font(&self, index: usize) -> Option<Font> {
        self.fonts.font(index)
    }

    fn today(&self, offset: Option<Duration>) -> Option<Datetime> {
        World::today(self.world, offset)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use typst::layout::{Frame, FrameItem};
    use typst::visualize::ImageKind;

    use super::*;

    fn visit(frame: &Frame, on_item: &mut dyn FnMut(&FrameItem)) {
        for (_, item) in frame.items() {
            on_item(item);
            if let FrameItem::Group(group) = item {
                visit(&group.frame, on_item);
            }
        }
    }

    #[test]
    fn scripts_the_bundled_fonts_lack_are_set_with_installed_fonts() {
        let world = TypstWorld::new(None);
        for text in [
            "שלום",
            "مرحبا",
            "漢字とかな",
            "한국어",
            "简体中文",
            "ไทย",
            "😀",
        ] {
            let source = format!("#set text(font: \"New Computer Modern\")\n{text} *{text}*");
            let document = world.compile(&source).expect(text);
            let mut glyphs = 0;
            visit(&document.pages()[0].frame, &mut |item| {
                if let FrameItem::Text(run) = item {
                    glyphs += run.glyphs.len();
                    // Glyph 0 is the box a font draws for a character it does not have.
                    assert!(run.glyphs.iter().all(|glyph| glyph.id != 0), "{text}");
                }
            });
            assert!(glyphs > 1, "{text}");
        }
        // The world serves the compilation the same date and files as without them.
        world.set_today(Some((2026, 10, 10)));
        world
            .set_virtual_file("note.txt", "漢".as_bytes().to_vec())
            .expect("valid path");
        let source = "漢 #datetime.today().year() #read(\"note.txt\")";
        assert!(world.compile(source).is_ok());
    }

    #[test]
    fn svg_text_is_set_in_the_font_diagrams_are_laid_out_with() {
        let world = TypstWorld::new(None);
        let svg = "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"90\" height=\"30\">\
                   <text y=\"20\" font-family=\"Segoe UI, sans-serif\">Start</text></svg>";
        world
            .set_virtual_file("d.svg", svg.as_bytes().to_vec())
            .expect("valid path");
        let document = world.compile("#image(\"d.svg\")").expect("compiles");
        let mut fonts = Vec::new();
        visit(&document.pages()[0].frame, &mut |item| {
            if let FrameItem::Image(image, ..) = item
                && let ImageKind::Svg(svg) = image.kind()
            {
                let faces = svg.tree().fontdb().faces();
                fonts.extend(faces.map(|face| face.families[0].0.clone()));
            }
        });
        assert_eq!(fonts, ["Segoe UI"]);
    }

    #[test]
    fn only_pictures_typst_can_draw_have_a_format() {
        let root = temp_dir("pictures");
        let encoded = |format: image::ImageFormat| {
            let mut bytes = Cursor::new(Vec::new());
            image::DynamicImage::new_rgb8(3, 2)
                .write_to(&mut bytes, format)
                .expect("encodes");
            bytes.into_inner()
        };
        let png = encoded(image::ImageFormat::Png);
        // The header of a PNG says how large it is (bytes 16 to 24, big endian).
        let mut huge = png.clone();
        huge[16..24].copy_from_slice(&[0, 1, 0, 0, 0, 1, 0, 0]);
        let crc = {
            let mut crc = u32::MAX;
            for byte in &huge[12..29] {
                crc ^= u32::from(*byte);
                for _ in 0..8 {
                    crc = (crc >> 1) ^ (0xedb8_8320 & (crc & 1).wrapping_neg());
                }
            }
            !crc
        };
        huge[29..33].copy_from_slice(&crc.to_be_bytes());
        let svg = |body: &str| {
            format!(
                "<svg xmlns=\"http://www.w3.org/2000/svg\" \
                 xmlns:xlink=\"http://www.w3.org/1999/xlink\" width=\"9\" height=\"9\">{body}</svg>"
            )
            .into_bytes()
        };
        let gif =
            b"GIF89a\x01\0\x01\0\x80\0\0\0\0\0\xff\xff\xff,\0\0\0\0\x01\0\x01\0\0\x02\x02D\x01\0;";
        let webp = b"RIFF\x1a\x00\x00\x00WEBPVP8L\x0d\x00\x00\x00/\x00\x00\x00\x10\x07\x10\x11\x11\x88\x88\xfe\x07\x00";
        let table: [(&str, Vec<u8>, Option<&str>); 10] = [
            ("a.png", png.clone(), Some("png")),
            ("photo.png", encoded(image::ImageFormat::Jpeg), Some("jpg")),
            ("dot.gif", gif.to_vec(), Some("gif")),
            ("dot.webp", webp.to_vec(), Some("webp")),
            (
                "d.svg",
                svg("<rect width=\"9\" height=\"9\"/>"),
                Some("svg"),
            ),
            (
                "remote.svg",
                svg("<image width=\"9\" height=\"9\" xlink:href=\"https://e.com/a.png\"/>"),
                None,
            ),
            ("text.png", b"not an image at all".to_vec(), None),
            ("header.png", png[..20].to_vec(), None),
            ("cut.png", png[..45].to_vec(), None),
            ("huge.png", huge, None),
        ];
        let world = TypstWorld::new(Some(&root));
        for (name, bytes, format) in table {
            std::fs::write(root.join(name), bytes).expect("write");
            assert_eq!(world.image_format(name), format, "{name}");
            if let Some(format) = format {
                let source = format!("#image(\"{name}\", format: \"{format}\")");
                assert!(world.compile(&source).is_ok(), "{name}");
            }
        }
        assert_eq!(world.image_format("missing.png"), None);
        assert_eq!(world.image_format("../a.png"), None);
        let file = std::fs::File::create(root.join("disk.png")).expect("file");
        file.set_len(MAX_FILE_BYTES + 1).expect("length");
        drop(file);
        assert_eq!(world.image_format("disk.png"), None);
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn results_nobody_uses_leave_the_cache_after_some_compilations() {
        static CALLS: AtomicUsize = AtomicUsize::new(0);

        #[comemo::memoize]
        fn double(value: usize) -> usize {
            CALLS.fetch_add(1, Ordering::Relaxed);
            2 * value
        }

        assert_eq!(double(21), 42);
        let world = TypstWorld::new(None);
        for n in 0..=CACHE_AGE {
            world.compile(&format!("page {n}")).expect("compiles");
        }
        assert_eq!(double(21), 42);
        assert_eq!(CALLS.load(Ordering::Relaxed), 2, "computed again");
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("ssw-render-world-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        dir
    }

    #[test]
    fn the_main_file_is_served_from_the_current_source_text() {
        let world = TypstWorld::new(None);
        world.compile("hello world").expect("compiles");
        let bytes = World::file(&world, World::main(&world)).expect("main file");
        assert!(String::from_utf8_lossy(bytes.as_slice()).contains("hello world"));
    }

    fn first_text(doc: &PagedDocument) -> String {
        let mut out = String::new();
        for (_, item) in doc.pages()[0].frame.items() {
            if let typst::layout::FrameItem::Text(t) = item {
                out.push_str(&t.text);
            }
        }
        out
    }

    #[test]
    fn civil_dates() {
        let table = [
            (0, (1970, 1, 1)),
            (59, (1970, 3, 1)),
            (365, (1971, 1, 1)),
            (11_016, (2000, 2, 29)),
            (20_371, (2025, 10, 10)),
            (-1, (1969, 12, 31)),
        ];
        for (days, expected) in table {
            assert_eq!(civil_from_days(days), expected, "day {days}");
        }
        let (y, m, d) = system_today();
        assert!(y >= 2024 && (1..=12).contains(&m) && (1..=31).contains(&d));
    }

    #[test]
    fn compiles_main_source_and_reports_errors() {
        let world = TypstWorld::new(None);
        let doc = world.compile("Hello *world*").expect("compiles");
        assert_eq!(doc.pages().len(), 1);
        assert!(first_text(&doc).contains("Hello"));

        let err = world.compile("#nosuchfunction()").expect_err("fails");
        assert!(err.message.contains("unknown variable"), "{err}");
        let hinted = world.compile("#let x = 1\n#x.foo").expect_err("fails");
        assert!(!hinted.message.is_empty());
        // The same world keeps working after an error.
        assert!(world.compile("ok").is_ok());
        assert!(format!("{world:?}").contains("TypstWorld"));
    }

    #[test]
    fn today_is_injectable() {
        let world = TypstWorld::new(None);
        world.set_today(Some((2026, 10, 10)));
        let doc = world
            .compile("#datetime.today().display(\"[year]-[month]-[day]\")")
            .expect("compiles");
        assert!(first_text(&doc).contains("2026-10-10"));
        world.set_today(None);
        let doc = world.compile("#datetime.today().year()").expect("compiles");
        assert!(first_text(&doc).starts_with("20"));
    }

    #[test]
    fn virtual_files_shadow_and_validate() {
        let world = TypstWorld::new(None);
        world
            .set_virtual_file("data/note.txt", b"from memory".to_vec())
            .expect("valid path");
        assert!(world.file_available("data/note.txt"));
        assert!(!world.file_available("data/other.txt"));
        let doc = world.compile("#read(\"data/note.txt\")").expect("compiles");
        assert!(first_text(&doc).contains("from memory"));
        assert!(world.set_virtual_file("../escape.txt", Vec::new()).is_err());
        assert!(!world.file_available("../escape.txt"));
        let err = InvalidPath("x".into());
        assert!(err.to_string().contains("\"x\""));
    }

    #[test]
    fn disk_access_is_limited_to_the_root() {
        let outer = temp_dir("outer");
        let root = outer.join("doc");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(root.join("inside.txt"), "inside").expect("write");
        std::fs::write(outer.join("secret.txt"), "secret").expect("write");

        let world = TypstWorld::new(Some(&root));
        assert!(world.root().is_some());
        assert!(world.file_available("inside.txt"));
        assert!(!world.file_available("missing.txt"));
        assert!(!world.file_available("../secret.txt"));
        let doc = world
            .compile("#read(\"inside.txt\")")
            .expect("reads inside");
        assert!(first_text(&doc).contains("inside"));
        // Cached bytes survive a second read; clearing the cache re-reads the disk.
        std::fs::write(root.join("inside.txt"), "changed").expect("write");
        let again = world.compile("#read(\"inside.txt\") ").expect("compiles");
        assert!(first_text(&again).contains("inside"));
        world.clear_file_cache();
        let fresh = world.compile("#read(\"inside.txt\")  ").expect("compiles");
        assert!(first_text(&fresh).contains("changed"));

        let escape = world
            .compile("#read(\"../secret.txt\")")
            .expect_err("denied");
        // The error names the problem; the file's content never appears.
        assert!(!escape.message.is_empty());
        let missing = world.compile("#read(\"nope.txt\")").expect_err("missing");
        assert!(!missing.message.is_empty());
        let invalid = world
            .compile("#read(\"inside.txt\")\n#let _ = read(\"data.bin\")")
            .expect_err("missing");
        assert!(!invalid.message.is_empty());

        // Without a root nothing is readable.
        let sealed = TypstWorld::new(None);
        assert!(sealed.root().is_none());
        assert!(!sealed.file_available("inside.txt"));
        assert!(sealed.compile("#read(\"inside.txt\")").is_err());
        // A root that does not exist behaves like no root.
        let ghost = TypstWorld::new(Some(&outer.join("ghost")));
        assert!(ghost.root().is_none());
        std::fs::remove_dir_all(outer).expect("cleanup");
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_out_of_the_root_are_denied() {
        let outer = temp_dir("link");
        let root = outer.join("doc");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::write(outer.join("secret.txt"), "secret").expect("write");
        std::os::unix::fs::symlink(outer.join("secret.txt"), root.join("link.txt")).expect("link");
        let world = TypstWorld::new(Some(&root));
        assert!(!world.file_available("link.txt"));
        std::fs::remove_dir_all(&outer).expect("cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn junctions_out_of_the_root_are_denied() {
        use std::os::windows::process::CommandExt;

        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let outer = temp_dir("junction");
        let root = outer.join("doc");
        let elsewhere = outer.join("elsewhere");
        std::fs::create_dir_all(&root).expect("root");
        std::fs::create_dir_all(&elsewhere).expect("elsewhere");
        std::fs::write(elsewhere.join("secret.txt"), "secret").expect("write");
        std::fs::write(root.join("inside.txt"), "inside").expect("write");
        let link = root.join("link");
        // A junction needs no privilege, unlike a symbolic link.
        let made = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&elsewhere)
            .creation_flags(CREATE_NO_WINDOW)
            .output()
            .expect("cmd runs");
        assert!(made.status.success(), "mklink /J failed: {made:?}");
        // The junction really leads to the file, so the denial below is down to the allow-list.
        assert_eq!(
            std::fs::read(link.join("secret.txt")).expect("via link"),
            b"secret"
        );

        let world = TypstWorld::new(Some(&root));
        assert!(world.file_available("inside.txt"));
        assert!(!world.file_available("link/secret.txt"));
        let denied = world
            .compile("#read(\"link/secret.txt\")")
            .expect_err("denied");
        assert!(!denied.message.is_empty());
        // Remove the junction itself first so the cleanup can never walk through it.
        std::fs::remove_dir(&link).expect("unlink");
        std::fs::remove_dir_all(&outer).expect("cleanup");
    }

    #[cfg(windows)]
    #[test]
    fn reserved_device_names_and_drive_prefixes_are_denied() {
        let root = temp_dir("reserved");
        let world = TypstWorld::new(Some(&root));
        for name in ["NUL", "con.txt", "C:data.txt"] {
            assert!(!world.file_available(name), "{name}");
            let id = project_id(name).expect("a valid virtual path");
            assert_eq!(
                World::file(&world, id).expect_err("denied"),
                FileError::AccessDenied,
                "{name}"
            );
        }
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn unreadable_project_entries_report_why() {
        let root = temp_dir("unreadable");
        std::fs::create_dir_all(root.join("folder")).expect("folder");
        let world = TypstWorld::new(Some(&root));
        // A directory is inside the root but cannot be read as a file.
        let folder = project_id("folder").expect("path");
        let err = World::file(&world, folder).expect_err("a directory has no bytes");
        assert!(err.to_string().starts_with("failed to load file"), "{err}");
        // A source that does not exist.
        let missing = project_id("missing.typ").expect("path");
        assert_eq!(
            World::source(&world, missing).expect_err("no such file"),
            FileError::NotFound(world.root().expect("root").join("missing.typ"))
        );
        std::fs::remove_dir_all(root).expect("cleanup");
    }

    #[test]
    fn invalid_utf8_sources_are_rejected() {
        let world = TypstWorld::new(None);
        world
            .set_virtual_file("bad.typ", vec![0xff, 0xfe, 0x00])
            .expect("valid path");
        let err = world
            .compile("#import \"bad.typ\": *")
            .expect_err("not utf-8");
        assert!(!err.message.is_empty());
    }

    #[test]
    fn packages_are_not_available() {
        let world = TypstWorld::new(None);
        let err = world
            .compile("#import \"@preview/example:0.1.0\": *")
            .expect_err("no network, no packages");
        assert!(!err.message.is_empty());
    }

    #[test]
    fn extra_fonts_are_available_to_documents() {
        let dir = temp_dir("font");
        let file = dir.join("mono.ttf");
        std::fs::write(&file, crate::fonts::BUNDLED_FILES[4]).expect("font");
        let mut world = TypstWorld::new(None);
        assert_eq!(world.add_font_file(&file).expect("added"), 1);
        assert!(world.add_font_file(&dir.join("none.ttf")).is_err());
        assert!(world.font(5).is_some());
        assert!(world.font(6).is_none());
        // New Computer Modern, its Math face and Cascadia Mono (the added copy shares its family).
        assert_eq!(world.book().families().count(), 3);
        std::fs::remove_dir_all(dir).expect("cleanup");
    }
}
