//! File operations behind the sidebar context menu (spec §5): rename with Windows name
//! validation, duplicate, new file/folder, copy/move with conflict naming.

use std::path::{Path, PathBuf};

use crate::fs::{FileMeta, FileSystem, FsError, win32};
use crate::watch::path_key;

/// Longest file name Windows accepts, in UTF-16 units.
pub const MAX_NAME_UTF16: usize = 255;

/// A file name Windows would reject.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    /// Empty or only spaces.
    #[error("the name is empty")]
    Empty,
    /// Longer than [`MAX_NAME_UTF16`] UTF-16 units.
    #[error("the name is too long")]
    TooLong,
    /// Contains one of `< > : " / \ | ? *` or a control character.
    #[error("the name contains the invalid character {0:?}")]
    InvalidChar(char),
    /// A DOS device name such as `CON`, `NUL`, `COM1` (with or without extension).
    #[error("{0} is a reserved name")]
    Reserved(String),
    /// Ends with a dot or a space (also covers `.` and `..`).
    #[error("the name ends with a dot or a space")]
    TrailingDotOrSpace,
}

/// Why a file operation failed.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum FileOpError {
    /// The requested name is not valid.
    #[error(transparent)]
    Name(#[from] NameError),
    /// A folder cannot be copied or moved into itself.
    #[error("cannot place a folder inside itself: {}", .0.display())]
    IntoSelf(PathBuf),
    /// The OS call failed.
    #[error(transparent)]
    Fs(#[from] FsError),
}

const RESERVED: [&str; 28] = [
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "COM¹", "COM²", "COM³", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8",
    "LPT9", "LPT¹", "LPT²", "LPT³",
];

/// Validates a single file or folder name (no path separators) against Windows rules.
///
/// # Errors
/// The first violated rule as a [`NameError`].
pub fn validate_name(name: &str) -> Result<(), NameError> {
    if name.trim().is_empty() {
        return Err(NameError::Empty);
    }
    if name.encode_utf16().count() > MAX_NAME_UTF16 {
        return Err(NameError::TooLong);
    }
    if let Some(invalid) = name
        .chars()
        .find(|c| matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') || *c < ' ')
    {
        return Err(NameError::InvalidChar(invalid));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err(NameError::TrailingDotOrSpace);
    }
    let device = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_uppercase();
    if RESERVED.contains(&device.as_str()) {
        return Err(NameError::Reserved(device));
    }
    Ok(())
}

/// How a free name is derived from a base name.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NameStyle {
    /// `Untitled`, `Untitled 2`, `Untitled 3`, …
    Numbered,
    /// `name copy`, `name copy 2`, …
    Copy,
    /// `name`, `name (2)`, `name (3)`, … (the plain name is used when it is free).
    Conflict,
}

fn candidate(stem: &str, style: NameStyle, number: u32) -> String {
    match (style, number) {
        (NameStyle::Numbered | NameStyle::Conflict, 1) => stem.to_owned(),
        (NameStyle::Numbered, n) => format!("{stem} {n}"),
        (NameStyle::Copy, 1) => format!("{stem} copy"),
        (NameStyle::Copy, n) => format!("{stem} copy {n}"),
        (NameStyle::Conflict, n) => format!("{stem} ({n})"),
    }
}

/// First name derived from `stem`/`ext` that does not exist in `dir`.
///
/// # Errors
/// Failures of the existence checks other than "not found".
pub fn free_name(
    fs: &dyn FileSystem,
    dir: &Path,
    stem: &str,
    ext: &str,
    style: NameStyle,
) -> Result<String, FsError> {
    let mut number = 1u32;
    loop {
        let base = candidate(stem, style, number);
        let name = if ext.is_empty() {
            base
        } else {
            format!("{base}.{ext}")
        };
        match fs.metadata(&dir.join(&name)) {
            Err(FsError::NotFound(_)) => return Ok(name),
            Ok(_) => number += 1,
            Err(error) => return Err(error),
        }
    }
}

fn split_name(path: &Path, is_dir: bool) -> (String, String) {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_default();
    if is_dir {
        return (name, String::new());
    }
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default();
    let ext = path
        .extension()
        .map(|ext| ext.to_string_lossy().into_owned())
        .unwrap_or_default();
    (stem, ext)
}

fn parent_of(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// Renames `path` to `new_name` (a bare name) inside the same folder.
///
/// # Errors
/// [`FileOpError::Name`] for invalid names, [`FsError::AlreadyExists`] when the name is taken.
pub fn rename(fs: &dyn FileSystem, path: &Path, new_name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(new_name)?;
    let target = parent_of(path).join(new_name);
    if target != path {
        fs.rename(path, &target)?;
    }
    Ok(target)
}

/// Creates a new file `name` in `dir` with `content`.
///
/// # Errors
/// [`FileOpError::Name`], [`FsError::AlreadyExists`], …
pub fn new_file(
    fs: &dyn FileSystem,
    dir: &Path,
    name: &str,
    content: &[u8],
) -> Result<PathBuf, FileOpError> {
    validate_name(name)?;
    let path = dir.join(name);
    fs.write_new(&path, content)?;
    Ok(path)
}

/// Creates the next free `Untitled.<ext>` / `Untitled 2.<ext>` in `dir` (empty file).
///
/// # Errors
/// Failures of the name search or the file creation.
pub fn new_untitled_file(
    fs: &dyn FileSystem,
    dir: &Path,
    ext: &str,
) -> Result<PathBuf, FileOpError> {
    let name = crate::workspace::untitled_name(fs, dir, ext)?;
    new_file(fs, dir, &name, b"")
}

/// Creates a new folder `name` in `dir`.
///
/// # Errors
/// [`FileOpError::Name`], [`FsError::AlreadyExists`], …
pub fn new_folder(fs: &dyn FileSystem, dir: &Path, name: &str) -> Result<PathBuf, FileOpError> {
    validate_name(name)?;
    let path = dir.join(name);
    fs.create_dir(&path)?;
    Ok(path)
}

/// Creates the next free `New folder` / `New folder 2` in `dir`.
///
/// # Errors
/// Failures of the name search or the folder creation.
pub fn new_untitled_folder(
    fs: &dyn FileSystem,
    dir: &Path,
    base: &str,
) -> Result<PathBuf, FileOpError> {
    let name = free_name(fs, dir, base, "", NameStyle::Numbered)?;
    new_folder(fs, dir, &name)
}

/// Recursively copies the folder `from` to the new folder `to`. Folder links (symbolic links and
/// junctions) inside `from` are left out: recreating one needs privileges, and following it
/// would copy what it points to a second time (or, for a link back into the tree, forever).
///
/// # Errors
/// The first failing OS call.
pub fn copy_tree(fs: &dyn FileSystem, from: &Path, to: &Path) -> Result<(), FsError> {
    copy_entries(fs, None, from, to, &mut Vec::new())
}

/// [`copy_tree`] that lists in `seen` what `from` holds, a folder before its content, with the
/// metadata each item had right before it was copied. `root` is the folder a move started at:
/// the copy then stops with [`FsError::NotFound`] at a folder that another program took away
/// since it was listed, also when a link or a file is in its place. The content that belongs into
/// the copy is somewhere else by then, and the link can lead to other content.
fn copy_entries(
    fs: &dyn FileSystem,
    root: Option<&Path>,
    from: &Path,
    to: &Path,
    seen: &mut Vec<(PathBuf, FileMeta)>,
) -> Result<(), FsError> {
    fs.create_dir(to)?;
    for entry in fs.list_dir(from)? {
        if root.is_some_and(|root| !stays_inside(fs, root, from)) {
            return Err(FsError::NotFound(from.to_path_buf()));
        }
        let source = from.join(&entry.name);
        let target = to.join(&entry.name);
        // The listing can lag behind the size and time of a file, and since it was made another
        // program can have put a link or a file in the place of a folder.
        let meta = fs.metadata(&source).unwrap_or(entry.meta);
        let is_folder = |meta: FileMeta| meta.is_dir() && !meta.link;
        if root.is_some() && is_folder(entry.meta) && !is_folder(meta) {
            return Err(FsError::NotFound(source));
        }
        seen.push((source.clone(), meta));
        if !meta.is_dir() {
            fs.copy_file(&source, &target)?;
        } else if !meta.link {
            copy_entries(fs, root, &source, &target, seen)?;
        }
    }
    Ok(())
}

/// Whether every path from `root` down to `folder` is a folder and no link, so that `folder` leads
/// to content of `root` and not to something somewhere else.
fn stays_inside(fs: &dyn FileSystem, root: &Path, folder: &Path) -> bool {
    folder
        .ancestors()
        .take_while(|above| above.starts_with(root))
        .all(|above| {
            fs.metadata(above)
                .is_ok_and(|now| now.is_dir() && !now.link)
        })
}

/// Moves the folder `from` with the metadata `meta` to the new folder `to` on another volume:
/// copies it and deletes what was copied. A folder link in it is removed as the link it is, never
/// through to what it points to. An item another program added or changed meanwhile stays, and
/// with it its folder. At a folder that another program took away or replaced with a link the
/// move stops with [`FsError::NotFound`].
fn move_tree(fs: &dyn FileSystem, from: &Path, meta: FileMeta, to: &Path) -> Result<(), FsError> {
    let mut seen = vec![(from.to_path_buf(), meta)];
    copy_entries(fs, Some(from), from, to, &mut seen)?;
    for (path, copied) in seen.iter().rev() {
        let folder: &Path = if copied.is_dir() && !copied.link {
            path
        } else {
            parent_of(path)
        };
        if !stays_inside(fs, from, folder) {
            return Err(FsError::NotFound(folder.to_path_buf()));
        }
        if copied.is_dir() {
            fs.remove_dir(path)?;
        } else if fs
            .metadata(path)
            .is_ok_and(|now| (now.size, now.modified) == (copied.size, copied.modified))
        {
            fs.delete_file(path)?;
        }
    }
    Ok(())
}

/// Whether `candidate` is `folder` or below it (case-insensitive like NTFS).
fn is_inside(folder: &Path, candidate: &Path) -> bool {
    let folder = path_key(folder);
    let candidate = path_key(candidate);
    candidate == folder || candidate.starts_with(&format!("{folder}\\"))
}

fn copy_item(
    fs: &dyn FileSystem,
    source: &Path,
    target: &Path,
    is_dir: bool,
) -> Result<(), FsError> {
    if is_dir {
        copy_tree(fs, source, target)
    } else {
        fs.copy_file(source, target)
    }
}

/// Duplicates a file or folder next to itself as `name copy.ext`, `name copy 2.ext`, ….
///
/// # Errors
/// OS failures.
pub fn duplicate(fs: &dyn FileSystem, path: &Path) -> Result<PathBuf, FileOpError> {
    let is_dir = fs.metadata(path)?.is_dir();
    let (stem, ext) = split_name(path, is_dir);
    let dir = parent_of(path);
    let target = dir.join(free_name(fs, dir, &stem, &ext, NameStyle::Copy)?);
    copy_item(fs, path, &target, is_dir)?;
    Ok(target)
}

/// Copies `source` into the folder `dest_dir`; a name clash becomes `name (2).ext`.
///
/// # Errors
/// [`FileOpError::IntoSelf`] when a folder would be copied into itself, OS failures.
pub fn copy_into(
    fs: &dyn FileSystem,
    source: &Path,
    dest_dir: &Path,
) -> Result<PathBuf, FileOpError> {
    let is_dir = fs.metadata(source)?.is_dir();
    if is_dir && is_inside(source, dest_dir) {
        return Err(FileOpError::IntoSelf(source.to_path_buf()));
    }
    let (stem, ext) = split_name(source, is_dir);
    let target = dest_dir.join(free_name(fs, dest_dir, &stem, &ext, NameStyle::Conflict)?);
    copy_item(fs, source, &target, is_dir)?;
    Ok(target)
}

/// Moves `source` into the folder `dest_dir`; a name clash becomes `name (2).ext`. Moving into
/// the current folder is a no-op. Folders across volumes are copied and then removed; a folder
/// link (symbolic link or junction) is not moved across volumes, which would copy what it points
/// to.
///
/// # Errors
/// [`FileOpError::IntoSelf`] when a folder would be moved into itself, OS failures;
/// [`FsError::DirectoryNotEmpty`] when another program added or changed something in a folder
/// while it was copied to another volume (the copy is complete, and what was added or changed is
/// still in `source`); [`FsError::NotFound`] when another program took a folder away during
/// that copy, also when it left a link in its place (the copy can be incomplete; the link and what
/// it leads to are not touched).
pub fn move_into(
    fs: &dyn FileSystem,
    source: &Path,
    dest_dir: &Path,
) -> Result<PathBuf, FileOpError> {
    let meta = fs.metadata(source)?;
    let is_dir = meta.is_dir();
    if is_dir && is_inside(source, dest_dir) {
        return Err(FileOpError::IntoSelf(source.to_path_buf()));
    }
    if path_key(parent_of(source)) == path_key(dest_dir) {
        return Ok(source.to_path_buf());
    }
    let (stem, ext) = split_name(source, is_dir);
    let target = dest_dir.join(free_name(fs, dest_dir, &stem, &ext, NameStyle::Conflict)?);
    match fs.rename(source, &target) {
        Ok(()) => {}
        // Another program can have put a link in the place of the folder just before this.
        Err(FsError::Os { code, .. })
            if code == win32::NOT_SAME_DEVICE && stays_inside(fs, source, source) =>
        {
            move_tree(fs, source, meta, &target)?;
        }
        Err(error) => return Err(error.into()),
    }
    Ok(target)
}
