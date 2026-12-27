//! The attachment chips of the editors of one window (spec §3): which file a link names, and
//! what is known about that file.
//!
//! A layout only looks up what is known; a thread reads the file system. It looks at every
//! linked file again each [`INTERVAL`], so a chip follows a file that appears, changes or goes.
//! Watching the folders instead would hold a handle on each, and Windows refuses to rename a
//! folder while one below it is open. The thread is not a job of the worker pool: every
//! delivered job refreshes the whole application, and a drive that does not answer would keep a
//! worker from everything else.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::OsString;
use std::fmt::{self, Display};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::time::{Duration, Instant};

use ssw_core::i18n::{Arg, Localizer};
use ssw_core::links::readable_file;
use ssw_io::fs::{FileSystem, FileTime};
use ssw_io::logging::{Level, Logger};
use ssw_ui::canvas::ImageId;
use ssw_ui::editor::blocks_media::{AttachmentInfo, AttachmentProvider};
use ssw_win::assoc::link_extension;
use ssw_win::com::{ComGuard, WinError};
use ssw_win::file_icons::type_icon;
use ssw_win::locale::{Locale, local_date};
use ssw_win::wic::DecodedImage;
use ssw_win::window::WakeHandle;

use super::controller::{has_uri_scheme, is_picture, link_path};
use super::platform::locked;

/// Time between two looks at the linked files.
const INTERVAL: Duration = Duration::from_secs(2);

/// A drive or share that takes this long to answer for one file is left alone for [`REST`].
const SLOW: Duration = Duration::from_secs(1);
/// The pause before the next look at a slow drive, and before the shell is asked again for an
/// icon it could not give.
const REST: Duration = Duration::from_secs(60);

/// How many paths without a file are remembered: writing a link names a new one with every key.
const MISSING_LIMIT: usize = 256;

/// The longest extension the TYPE pill shows. What follows the last dot of `Notes v1.final
/// draft` is no type.
const TYPE_LIMIT: usize = 10;

/// What a chip shows about a file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct File {
    size: u64,
    modified: FileTime,
}

/// A path that a link names.
#[derive(Debug, Default)]
struct Slot {
    /// `None` without a file there, and until the path was read.
    file: Option<File>,
    read: bool,
    /// When a layout last asked for it, on [`State::clock`].
    asked: u64,
}

/// The extension of a file ([`extension`]) and the side of its icon in pixels.
type IconKey = (String, u32);

/// The icon of a file type: its pixels until the window takes them, its id from then on.
/// Neither when the window could not take them.
#[derive(Debug, Default)]
struct Icon {
    pixels: Option<DecodedImage>,
    id: Option<ImageId>,
}

/// What the window and its thread share.
#[derive(Debug, Default)]
struct State {
    files: HashMap<PathBuf, Slot>,
    icons: HashMap<IconKey, Icon>,
    /// The side of the icons on the monitor of the window, in pixels.
    icon_side: u32,
    clock: u64,
    /// A path waits for its first look.
    unread: bool,
    /// The chips would look different now.
    changed: bool,
    closed: bool,
}

impl State {
    /// Takes in what was read at `path`. Returns whether the window has to be told: not when it
    /// did not look at the last change yet.
    fn store(&mut self, path: PathBuf, file: Option<File>, icon: Option<(IconKey, Icon)>) -> bool {
        let mut changed = icon.is_some();
        self.icons.extend(icon);
        let slot = self.files.entry(path).or_default();
        slot.read = true;
        changed |= slot.file != file;
        slot.file = file;
        changed && !std::mem::replace(&mut self.changed, true)
    }

    /// Forgets the paths without a file that no layout asked for in the longest time.
    fn forget_missing(&mut self) {
        let missing = self.files.values().filter(|slot| slot.file.is_none());
        let mut asked: Vec<u64> = missing.map(|slot| slot.asked).collect();
        if asked.len() <= MISSING_LIMIT {
            return;
        }
        asked.sort_unstable();
        let oldest = asked[asked.len() - MISSING_LIMIT];
        self.files
            .retain(|_, slot| slot.file.is_some() || slot.asked >= oldest);
    }
}

#[derive(Debug)]
struct Shared {
    state: Mutex<State>,
    /// Told when a path waits for its first look and when the window closes.
    wake: Condvar,
}

/// The data of the chips of one window.
#[derive(Debug)]
pub(super) struct Attachments {
    i18n: Rc<Localizer>,
    logger: Arc<Logger>,
    locale: Locale,
    /// The folder of the document on screen.
    folder: RefCell<Option<PathBuf>>,
    shared: Arc<Shared>,
    started: Cell<bool>,
}

impl Attachments {
    /// No file is known yet; the icons are `icon_side` pixels wide.
    pub fn new(i18n: Rc<Localizer>, logger: Arc<Logger>, icon_side: u32) -> Self {
        let state = State {
            icon_side,
            ..State::default()
        };
        Self {
            i18n,
            logger,
            locale: Locale::user_default(),
            folder: RefCell::new(None),
            shared: Arc::new(Shared {
                state: Mutex::new(state),
                wake: Condvar::new(),
            }),
            started: Cell::new(false),
        }
    }

    /// Sets the folder that relative links start from. The caller has the document laid out
    /// again when it changes.
    pub fn set_folder(&self, folder: Option<&Path>) {
        if self.folder.borrow().as_deref() != folder {
            *self.folder.borrow_mut() = folder.map(Path::to_path_buf);
        }
    }

    /// Starts the thread once a layout has asked for a file: most documents link none.
    pub fn start(&self, fs: &Arc<dyn FileSystem>, window: WakeHandle) {
        if self.started.get() || locked(&self.shared.state).files.is_empty() {
            return;
        }
        self.started.set(true);
        let shared = Arc::clone(&self.shared);
        let logger = Arc::clone(&self.logger);
        let mut reader = Reader {
            fs: Arc::clone(fs),
            icon: Box::new(move |extension, side| {
                let icon = shell_icon(extension, side);
                logged(
                    &logger,
                    format_args!("no icon for \"{extension}\" files"),
                    icon,
                )
            }),
            slow: SLOW,
            resting: HashMap::new(),
            failed: HashMap::new(),
        };
        let thread = std::thread::Builder::new()
            .name("ssw-attachments".to_owned())
            .spawn(move || {
                run(&shared, &mut reader, &|| {
                    window.wake();
                });
            });
        logged(
            &self.logger,
            format_args!("attachment chips unavailable"),
            thread,
        );
    }

    /// Takes over what the thread has read since the last call: `register` gives the pixels of
    /// an icon to the window. Returns whether the chips have to be laid out again.
    pub fn take_changes(
        &self,
        icon_side: u32,
        mut register: impl FnMut(DecodedImage) -> Option<ImageId>,
    ) -> bool {
        let mut state = locked(&self.shared.state);
        if state.icon_side != icon_side {
            // The window is on a monitor with another scale: every type needs another icon.
            state.icon_side = icon_side;
            for slot in state.files.values_mut() {
                slot.read = false;
            }
            state.unread = true;
            state.changed = !state.files.is_empty();
            self.shared.wake.notify_one();
        }
        if !std::mem::take(&mut state.changed) {
            return false;
        }
        for icon in state.icons.values_mut() {
            if let Some(pixels) = icon.pixels.take() {
                icon.id = register(pixels);
            }
        }
        true
    }

    /// Ends the thread, after the answer it may be waiting for.
    pub fn close(&self) {
        locked(&self.shared.state).closed = true;
        self.shared.wake.notify_one();
    }
}

impl AttachmentProvider for Attachments {
    fn attachment(&self, dest: &str) -> Option<AttachmentInfo> {
        let path = linked_file(self.folder.borrow().as_deref(), dest)?;
        let mut state = locked(&self.shared.state);
        state.clock += 1;
        let asked = state.clock;
        let Some(slot) = state.files.get_mut(&path) else {
            let slot = Slot {
                asked,
                ..Slot::default()
            };
            state.files.insert(path, slot);
            state.unread = true;
            self.shared.wake.notify_one();
            return None;
        };
        slot.asked = asked;
        let file = slot.file?;
        let key = (extension(&path), state.icon_side);
        let icon = state.icons.get(&key).and_then(|icon| icon.id);
        drop(state);

        let kind = key.0.trim_start_matches('.').to_uppercase();
        let type_label = if kind.is_empty() || kind.chars().count() > TYPE_LIMIT {
            self.i18n.text("media-attachment-file")
        } else {
            kind
        };
        let size = self.locale.format_file_size(file.size);
        let date = local_date(file.modified.0)
            .and_then(|(year, month, day)| self.locale.format_date_short(year, month, day));
        let detail = match date {
            Some(date) => self.i18n.format(
                "media-attachment-detail",
                &[("size", Arg::Str(&size)), ("date", Arg::Str(&date))],
            ),
            None => size,
        };
        Some(AttachmentInfo {
            name: path
                .file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned(),
            type_label,
            detail,
            icon,
        })
    }
}

/// The file that a link to `dest` in a document of `folder` names, if it can have a chip: no
/// web address, no picture, and no path that the app may not read by itself.
fn linked_file(folder: Option<&Path>, dest: &str) -> Option<PathBuf> {
    let name = link_path(dest);
    if name.is_empty() || has_uri_scheme(dest) {
        return None;
    }
    readable_file(folder.unwrap_or(Path::new("")), &name).filter(|path| !is_picture(path))
}

/// The extension by which Windows opens the file (`.exe` for `setup.exe.`), with the dot and in
/// lower case; empty for a file without one.
fn extension(path: &Path) -> String {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    // This is a name and no link: `#` and `?` end nothing.
    link_extension(&name.replace(['#', '?'], "_"))
        .unwrap_or_default()
        .to_lowercase()
}

/// The icon of a file type from the shell, on a thread without COM.
fn shell_icon(extension: &str, side: u32) -> Result<DecodedImage, WinError> {
    // Without COM the icon cannot be made either, and that failure is the one to report.
    let _com = ComGuard::apartment_threaded();
    type_icon(extension, side)
}

/// The value of `result`; a failure goes to the log as what it means for the user (`what`).
fn logged<T>(
    logger: &Logger,
    what: fmt::Arguments<'_>,
    result: Result<T, impl Display>,
) -> Option<T> {
    result
        .inspect_err(|error| {
            logger.log(Level::Warn, "attachments", &format!("{what}: {error}"));
        })
        .ok()
}

/// Looks at the linked files until the window closes.
fn run(shared: &Shared, reader: &mut Reader, wake: &dyn Fn()) {
    let mut due = Instant::now();
    loop {
        let mut state = locked(&shared.state);
        loop {
            if state.closed {
                return;
            }
            let rest = due.saturating_duration_since(Instant::now());
            if state.unread || rest.is_zero() {
                break;
            }
            state = shared
                .wake
                .wait_timeout(state, rest)
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        drop(state);
        let all = Instant::now() >= due;
        reader.look(shared, all, wake);
        if all {
            due = Instant::now() + INTERVAL;
        }
    }
}

/// Loads the icon of a type (an extension) in a size.
type LoadIcon = Box<dyn Fn(&str, u32) -> Option<DecodedImage> + Send>;

/// The side of the thread.
struct Reader {
    fs: Arc<dyn FileSystem>,
    icon: LoadIcon,
    /// [`SLOW`], another time in tests.
    slow: Duration,
    /// The drives and shares that are left alone, and until when.
    resting: HashMap<OsString, Instant>,
    /// The icons that could not be loaded, and until when the shell is not asked again.
    failed: HashMap<IconKey, Instant>,
}

impl Reader {
    /// Reads `all` files, or those that nobody looked at yet, and calls `wake` when the chips
    /// change.
    fn look(&mut self, shared: &Shared, all: bool, wake: &dyn Fn()) {
        let (paths, side) = {
            let mut state = locked(&shared.state);
            state.unread = false;
            if all {
                state.forget_missing();
            }
            let wanted = state.files.iter().filter(|(_, slot)| all || !slot.read);
            let paths: Vec<PathBuf> = wanted.map(|(path, _)| path.clone()).collect();
            (paths, state.icon_side)
        };
        for path in paths {
            let volume = path.components().next().map(|part| part.as_os_str());
            let volume = volume.unwrap_or_default();
            let begun = Instant::now();
            if self.resting.get(volume).is_some_and(|until| begun < *until) {
                continue;
            }
            let meta = self.fs.metadata(&path).ok().filter(|meta| !meta.is_dir());
            if begun.elapsed() >= self.slow {
                self.resting
                    .insert(volume.to_owned(), Instant::now() + REST);
            }
            let file = meta.map(|meta| File {
                size: meta.size,
                modified: meta.modified,
            });
            let icon = file.and_then(|_| {
                let key = (extension(&path), side);
                if locked(&shared.state).icons.contains_key(&key)
                    || self.failed.get(&key).is_some_and(|until| begun < *until)
                {
                    return None;
                }
                let pixels = (self.icon)(&key.0, side);
                if pixels.is_none() {
                    self.failed.insert(key, Instant::now() + REST);
                    return None;
                }
                Some((key, Icon { pixels, id: None }))
            });
            let mut state = locked(&shared.state);
            if state.closed {
                return;
            }
            // Still locked: once `close` has returned, nothing wakes the window.
            if state.store(path, file, icon) {
                wake();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ssw_io::fs::RealFs;
    use ssw_io::logging::LogOptions;
    use std::sync::atomic::{AtomicBool, Ordering};

    /// A 1 × 1 picture whose only pixel tells the type and the size apart.
    fn icon(extension: &str, side: u32) -> Option<DecodedImage> {
        (extension != ".odd").then(|| DecodedImage {
            width: 1,
            height: 1,
            bgra: vec![extension.len() as u8, side as u8, 0, 255],
        })
    }

    struct Rig {
        dir: tempfile::TempDir,
        chips: Attachments,
        reader: Reader,
        /// The pixels handed to the window; their position is the id.
        icons: Vec<Vec<u8>>,
    }

    impl Rig {
        fn new() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let logger = Logger::new(&dir.path().join("logs"), LogOptions::default()).unwrap();
            let i18n = Rc::new(crate::i18n::localizer_for("en"));
            let chips = Attachments::new(i18n, Arc::new(logger), 32);
            chips.set_folder(Some(dir.path()));
            let reader = Reader {
                fs: Arc::new(RealFs),
                icon: Box::new(icon),
                slow: Duration::from_secs(3600),
                resting: HashMap::new(),
                failed: HashMap::new(),
            };
            Self {
                dir,
                chips,
                reader,
                icons: Vec::new(),
            }
        }

        fn write(&self, name: &str, bytes: usize) {
            std::fs::write(self.dir.path().join(name), vec![b'x'; bytes]).unwrap();
        }

        /// One round of the thread and the next turn of the window: how often the thread woke
        /// the window, and whether the chips are laid out again.
        fn round(&mut self, all: bool) -> (u32, bool) {
            let woken = Cell::new(0);
            self.reader
                .look(&self.chips.shared, all, &|| woken.set(woken.get() + 1));
            (woken.get(), self.turn(32))
        }

        fn turn(&mut self, icon_side: u32) -> bool {
            let icons = &mut self.icons;
            self.chips.take_changes(icon_side, |pixels| {
                icons.push(pixels.bgra);
                Some(ImageId(icons.len() as u64 - 1))
            })
        }

        fn size_of(&self, dest: &str) -> Option<String> {
            let detail = self.chips.attachment(dest)?.detail;
            let (size, date) = detail.split_once(" · ").expect("size · date");
            assert!(date.contains(|c: char| c.is_ascii_digit()), "{date}");
            Some(size.to_owned())
        }
    }

    #[test]
    fn a_chip_follows_a_file_that_appears_changes_and_goes() {
        let mut rig = Rig::new();
        rig.write("My report.PDF", 2048);
        let kilobytes = |count: u64| Some(Locale::user_default().format_file_size(count * 1024));
        assert_eq!(rig.size_of("My%20report.PDF#page=2"), None, "not read yet");
        assert_eq!(rig.size_of("later.zip"), None);
        assert_eq!(rig.round(false), (1, true));

        let info = rig.chips.attachment("My%20report.PDF#page=2").unwrap();
        assert_eq!((&*info.name, &*info.type_label), ("My report.PDF", "PDF"));
        assert_eq!(rig.size_of("My report.PDF"), kilobytes(2));
        assert_eq!(rig.size_of("later.zip"), None);
        assert_eq!(rig.round(true), (0, false), "nothing changed");

        rig.write("My report.PDF", 4096);
        rig.write("later.zip", 1024);
        assert_eq!(rig.round(true), (1, true), "one wake for two changes");
        assert_eq!(rig.size_of("My report.PDF"), kilobytes(4));
        assert_eq!(rig.size_of("later.zip"), kilobytes(1));

        std::fs::remove_file(rig.dir.path().join("My report.PDF")).unwrap();
        assert_eq!(rig.round(true), (1, true));
        assert_eq!(rig.size_of("My report.PDF"), None);
        assert_eq!(rig.size_of("later.zip"), kilobytes(1));
    }

    #[test]
    fn a_new_link_does_not_wait_for_the_next_look_at_all_files() {
        let mut rig = Rig::new();
        rig.write("a.pdf", 1);
        rig.write("b.pdf", 1);
        rig.size_of("a.pdf");
        rig.round(true);
        std::fs::remove_file(rig.dir.path().join("a.pdf")).unwrap();
        rig.size_of("b.pdf");
        assert_eq!(rig.round(false), (1, true));
        assert!(rig.size_of("b.pdf").is_some());
        assert!(rig.size_of("a.pdf").is_some(), "only the new one was read");
    }

    #[test]
    fn only_links_to_local_files_that_are_no_pictures_are_chips() {
        let folder = Path::new(r"C:\docs");
        for dest in [
            "",
            "#heading",
            "https://example.com/a.pdf",
            "mailto:me@example.com",
            "file:///C:/docs/a.pdf",
            "picture.png",
            "//server/share/a.pdf",
            r"\\server\share\a.pdf",
            "%5C%5Cserver%5Cshare%5Ca.pdf",
        ] {
            assert_eq!(linked_file(Some(folder), dest), None, "{dest}");
        }
        let file = |folder, dest| linked_file(folder, dest).unwrap();
        assert_eq!(file(Some(folder), "a%20b.pdf"), folder.join("a b.pdf"));
        assert_eq!(file(None, r"D:\x\a.pdf"), Path::new(r"D:\x\a.pdf"));
        assert_eq!(linked_file(None, "a.pdf"), None, "no folder to start from");

        let mut rig = Rig::new();
        assert_eq!(rig.size_of("https://example.com/a.pdf"), None);
        assert!(
            locked(&rig.chips.shared.state).files.is_empty(),
            "nothing to read"
        );
        std::fs::create_dir(rig.dir.path().join("sub")).unwrap();
        rig.size_of("sub");
        assert_eq!(rig.round(false), (0, false));
        assert_eq!(rig.size_of("sub"), None, "a folder");
    }

    #[test]
    fn a_file_with_an_impossible_date_shows_its_size_alone() {
        let rig = Rig::new();
        assert_eq!(rig.size_of("a.pdf"), None);
        let file = File {
            size: 2048,
            modified: FileTime(u64::MAX),
        };
        let path = rig.dir.path().join("a.pdf");
        assert!(locked(&rig.chips.shared.state).store(path, Some(file), None));
        let info = rig.chips.attachment("a.pdf").unwrap();
        assert_eq!(info.detail, Locale::user_default().format_file_size(2048));
    }

    #[test]
    fn a_failure_is_logged_and_gives_nothing() {
        let rig = Rig::new();
        let logger = &rig.chips.logger;
        let refused = Err::<DecodedImage, _>(WinError::Invalid("no shell"));
        let icon = logged(
            logger,
            format_args!("no icon for \"{}\" files", ".pdf"),
            refused,
        );
        assert!(icon.is_none());
        let log = std::fs::read_to_string(&logger.paths()[0]).unwrap();
        assert!(
            log.contains("no icon for \".pdf\" files: no shell"),
            "{log}"
        );
    }

    #[test]
    fn the_type_is_the_one_windows_goes_by() {
        let mut rig = Rig::new();
        let names = [
            ("setup.EXE", "EXE"),
            ("a%23b.tar.gz", "GZ"),
            ("LICENSE", "FILE"),
            ("Notes v1.final draft", "FILE"),
        ];
        for (dest, _) in names {
            rig.write(&link_path(dest), 1);
            rig.size_of(dest);
        }
        rig.round(false);
        for (dest, label) in names {
            assert_eq!(rig.chips.attachment(dest).unwrap().type_label, label);
        }
        assert_eq!(extension(Path::new(r"C:\setup.exe. ")), ".exe");
    }

    #[test]
    fn files_of_a_type_share_an_icon_and_another_scale_loads_another_one() {
        let mut rig = Rig::new();
        for name in ["a.pdf", "b.PDF", "c.odd"] {
            rig.write(name, 1);
            rig.size_of(name);
        }
        rig.round(false);
        let icon_of = |rig: &Rig, name| rig.chips.attachment(name).unwrap().icon;
        assert_eq!(rig.icons, [[4, 32, 0, 255]]);
        assert_eq!(icon_of(&rig, "a.pdf"), Some(ImageId(0)));
        assert_eq!(icon_of(&rig, "b.PDF"), Some(ImageId(0)));
        assert_eq!(icon_of(&rig, "c.odd"), None);

        // The window moves to a monitor with 200 % scaling.
        assert!(rig.turn(64));
        rig.reader.look(&rig.chips.shared, false, &|| ());
        assert!(rig.turn(64));
        assert_eq!(rig.icons, [[4, 32, 0, 255], [4, 64, 0, 255]]);
        assert_eq!(icon_of(&rig, "a.pdf"), Some(ImageId(1)));
    }

    #[test]
    fn an_icon_the_shell_could_not_give_is_asked_for_again_after_a_while() {
        let mut rig = Rig::new();
        for name in ["a.pdf", "b.pdf"] {
            rig.write(name, 1);
            rig.size_of(name);
        }
        let shell_answers = Arc::new(AtomicBool::new(false));
        let answers = Arc::clone(&shell_answers);
        let (tell, asked) = std::sync::mpsc::channel();
        rig.reader.icon = Box::new(move |extension, side| {
            tell.send(()).unwrap();
            icon(extension, side).filter(|_| answers.load(Ordering::Relaxed))
        });
        let icon_of = |rig: &Rig| rig.chips.attachment("b.pdf").unwrap().icon;
        assert_eq!(rig.round(true), (1, true), "the files are there");
        assert_eq!(rig.round(true), (0, false));
        assert_eq!(icon_of(&rig), None);
        assert_eq!(asked.try_iter().count(), 1, "not for every file and look");

        shell_answers.store(true, Ordering::Relaxed);
        for until in rig.reader.failed.values_mut() {
            *until = Instant::now();
        }
        assert_eq!(rig.round(true), (1, true));
        assert_eq!(icon_of(&rig), Some(ImageId(0)));
        assert_eq!(rig.round(true), (0, false));
        assert_eq!(asked.try_iter().count(), 1);
    }

    #[test]
    fn the_thread_reads_what_a_layout_asked_for_and_ends_with_the_window() {
        let rig = Rig::new();
        rig.write("a.pdf", 1);
        rig.size_of("a.pdf");
        let Rig {
            dir: _dir,
            chips,
            mut reader,
            ..
        } = rig;
        let shared = Arc::clone(&chips.shared);
        let (tell, woken) = std::sync::mpsc::channel();
        let thread = std::thread::spawn(move || {
            run(&shared, &mut reader, &|| tell.send(()).unwrap());
        });
        woken.recv().unwrap();
        assert!(chips.take_changes(32, |_| Some(ImageId(7))));
        assert_eq!(chips.attachment("a.pdf").unwrap().icon, Some(ImageId(7)));
        chips.close();
        thread.join().unwrap();
    }

    #[test]
    fn a_window_that_closes_while_its_files_are_read_is_not_woken_again() {
        let mut rig = Rig::new();
        for name in ["a.pdf", "b.zip"] {
            rig.write(name, 1);
            rig.size_of(name);
        }
        let shared = Arc::clone(&rig.chips.shared);
        let (tell, read) = std::sync::mpsc::channel();
        rig.reader.icon = Box::new(move |extension, side| {
            locked(&shared.state).closed = true;
            tell.send(()).unwrap();
            icon(extension, side)
        });
        assert_eq!(rig.round(true), (0, false));
        assert_eq!(read.try_iter().count(), 1, "the other file is left alone");
    }

    #[test]
    fn a_drive_that_is_slow_to_answer_is_left_alone_for_a_while() {
        let mut rig = Rig::new();
        rig.write("a.pdf", 1);
        rig.size_of("a.pdf");
        rig.reader.slow = Duration::ZERO;
        assert_eq!(rig.round(true), (1, true));
        std::fs::remove_file(rig.dir.path().join("a.pdf")).unwrap();
        assert_eq!(rig.round(true), (0, false), "not asked again yet");
        for until in rig.reader.resting.values_mut() {
            *until = Instant::now();
        }
        assert_eq!(rig.round(true), (1, true));
        assert_eq!(rig.size_of("a.pdf"), None);
    }

    #[test]
    fn paths_that_were_only_typed_through_are_forgotten() {
        let mut rig = Rig::new();
        rig.write("real.pdf", 1);
        rig.size_of("real.pdf");
        rig.round(true);
        for n in 0..MISSING_LIMIT + 5 {
            rig.size_of(&format!("{n}.pdf"));
        }
        rig.round(true);
        let state = locked(&rig.chips.shared.state);
        assert_eq!(state.files.len(), MISSING_LIMIT + 1);
        let has = |name: &str| state.files.contains_key(&rig.dir.path().join(name));
        assert!(has("real.pdf") && has("5.pdf") && !has("4.pdf"));
    }
}
