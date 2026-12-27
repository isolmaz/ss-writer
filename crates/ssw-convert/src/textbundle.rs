//! TextBundle (`.textbundle` directory) and TextPack (`.textpack` zip) reading and writing.
//!
//! A bundle holds `info.json`, one `text.*` file (Markdown) and an `assets/` folder; the text
//! refers to assets as `assets/<name>`. A pack is the same layout zipped, optionally inside one
//! top-level folder.

use std::collections::{HashMap, HashSet};
use std::io::{Cursor, ErrorKind, Read, Seek, Write};
use std::path::Path;

use crate::fault;
use crate::import::Asset;

/// Per-file size cap when reading (guards against zip bombs and absurd bundles).
pub const MAX_ENTRY_BYTES: u64 = 256 * 1024 * 1024;
/// Total size cap of all assets of one bundle.
pub const MAX_TOTAL_BYTES: u64 = 1024 * 1024 * 1024;
/// Cap on the number of entries of a `.textpack` archive.
pub const MAX_ENTRIES: usize = 10_000;

/// Names tried, in order, for the text file; any other `text.*` file is the last resort.
const TEXT_NAMES: [&str; 6] = [
    "text.markdown",
    "text.md",
    "text.mdown",
    "text.mkdn",
    "text.mkd",
    "text.txt",
];

/// The text file [`write_dir`] and [`write_pack`] write.
const TEXT_NAME: &str = "text.markdown";

/// Contents of `info.json` written by [`write_dir`] and [`write_pack`].
pub const INFO_JSON: &str = "{\n  \"version\": 2,\n  \"type\": \"net.daringfireball.markdown\",\n  \"transient\": false,\n  \"creatorIdentifier\": \"app.sswriter\"\n}\n";

/// A bundle's text and assets (`Asset::relative_path` is `assets/<name>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextBundle {
    pub text: String,
    pub assets: Vec<Asset>,
}

#[derive(Debug, thiserror::Error)]
pub enum TextBundleError {
    #[error("the bundle has no text file")]
    MissingText,
    #[error("the bundle is too large: {0}")]
    TooLarge(String),
    #[error("invalid asset path: {0}")]
    InvalidAssetPath(String),
    #[error("zip error: {0}")]
    Zip(#[from] zip::result::ZipError),
    #[error("i/o error: {0}")]
    Io(#[from] std::io::Error),
}

fn decode_text(bytes: &[u8]) -> String {
    encoding_rs::UTF_8.decode(bytes).0.into_owned()
}

/// Whether a file called `name` is a text file of the bundle it lies in: `text.*`.
fn is_text_name(name: &str) -> bool {
    name.len() > 5 && name.as_bytes()[..5].eq_ignore_ascii_case(b"text.")
}

/// Picks the text file among `names` (file names inside one folder).
fn pick_text_name<'a>(names: &[&'a str]) -> Option<&'a str> {
    for wanted in TEXT_NAMES {
        if let Some(n) = names
            .iter()
            .copied()
            .find(|n| n.eq_ignore_ascii_case(wanted))
        {
            return Some(n);
        }
    }
    let mut others: Vec<&str> = names.iter().copied().filter(|n| is_text_name(n)).collect();
    others.sort_unstable();
    others.first().copied()
}

fn check_asset_path(path: &str) -> Result<(), TextBundleError> {
    let ok = path.strip_prefix("assets/").is_some_and(|rest| {
        !rest.is_empty()
            && !path.contains(['\\', '\0'])
            && rest
                .split('/')
                .all(|c| !c.is_empty() && c != "." && c != "..")
    });
    if ok {
        Ok(())
    } else {
        Err(TextBundleError::InvalidAssetPath(path.to_string()))
    }
}

/// Reads a `.textbundle` directory.
pub fn read_dir(dir: &Path) -> Result<TextBundle, TextBundleError> {
    read_dir_limited(dir, MAX_ENTRY_BYTES, MAX_TOTAL_BYTES)
}

/// The names of the files in the folder `dir`.
fn file_names(dir: &Path) -> Result<Vec<String>, TextBundleError> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = fault::io(entry)?;
        if fault::io(entry.file_type())?.is_file() {
            files.push(entry.file_name().to_string_lossy().into_owned());
        }
    }
    Ok(files)
}

fn read_dir_limited(
    dir: &Path,
    max_entry: u64,
    max_total: u64,
) -> Result<TextBundle, TextBundleError> {
    let files = file_names(dir)?;
    let names: Vec<&str> = files.iter().map(String::as_str).collect();
    let text_name = pick_text_name(&names).ok_or(TextBundleError::MissingText)?;
    let text = decode_text(&std::fs::read(dir.join(text_name))?);

    let mut assets = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![(dir.join("assets"), "assets".to_string())];
    while let Some((path, rel)) = stack.pop() {
        let entries = match fault::io(std::fs::read_dir(&path)) {
            Ok(entries) => entries,
            // A bundle without pictures needs no folder for them.
            Err(error)
                if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) =>
            {
                continue;
            }
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = fault::io(entry)?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let child_rel = format!("{rel}/{name}");
            let kind = fault::io(entry.file_type())?;
            if kind.is_dir() {
                stack.push((entry.path(), child_rel));
            } else if kind.is_file() {
                let len = fault::io(entry.metadata())?.len();
                total += len;
                if len > max_entry || total > max_total {
                    return Err(TextBundleError::TooLarge(child_rel));
                }
                assets.push(Asset {
                    relative_path: child_rel,
                    bytes: std::fs::read(entry.path())?,
                });
            }
        }
    }
    assets.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(TextBundle { text, assets })
}

/// An archive path with `/` between its parts and without `.` and `..`; `None` when it leads out
/// of the archive or holds a NUL. The names stay as they are: a colon, which no Windows file name
/// can have, is common in packs made on a Mac.
fn entry_path(name: &str) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    for part in name.split(['/', '\\']) {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            _ => parts.push(part),
        }
    }
    (!name.contains('\0')).then(|| parts.join("/"))
}

/// Splits an archive path into its folder (empty at the root) and its file name.
fn split_folder(path: &str) -> (&str, &str) {
    path.rsplit_once('/').unwrap_or(("", path))
}

/// Where the bundle lies in a `.textpack` archive.
struct PackLayout {
    /// The archive index and the cleaned path ([`entry_path`]) of every file. Of files with the
    /// same path only the first one is here.
    files: Vec<(usize, String)>,
    /// The other ones.
    repeated: Vec<(usize, String)>,
    /// The position of the text file in `files`.
    text: usize,
    /// The folder of the bundle with a `/` at the end; empty at the root of the archive.
    root: String,
}

fn pack_layout(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
) -> Result<PackLayout, TextBundleError> {
    if archive.len() > MAX_ENTRIES {
        return Err(TextBundleError::TooLarge(format!(
            "{} entries (limit {MAX_ENTRIES})",
            archive.len()
        )));
    }
    let mut files: Vec<(usize, String)> = Vec::new();
    let mut repeated = Vec::new();
    let mut seen = HashSet::new();
    for i in 0..archive.len() {
        let file = archive.by_index(i)?;
        if file.is_dir() {
            continue;
        }
        let Some(path) = file.name().ok().and_then(|name| entry_path(&name)) else {
            continue;
        };
        if seen.insert(path.clone()) {
            files.push((i, path));
        } else {
            repeated.push((i, path));
        }
    }
    let (text, root) = {
        let mut folders: HashMap<&str, Vec<&str>> = HashMap::new();
        for (_, name) in &files {
            let (dir, file) = split_folder(name);
            folders.entry(dir).or_default().push(file);
        }
        let text_names: HashMap<&str, &str> = folders
            .iter()
            .filter_map(|(dir, files)| Some((*dir, pick_text_name(files)?)))
            .collect();
        // The text file closest to the root decides the bundle folder.
        // (depth, position of the text file, its folder)
        let mut best: Option<(usize, usize, &str)> = None;
        for (position, (_, name)) in files.iter().enumerate() {
            let (dir, file) = split_folder(name);
            if text_names.get(dir) == Some(&file) {
                let depth = name.matches('/').count();
                if best.is_none_or(|(d, ..)| depth < d) {
                    best = Some((depth, position, dir));
                }
            }
        }
        let (_, text, root) = best.ok_or(TextBundleError::MissingText)?;
        let root = if root.is_empty() {
            String::new()
        } else {
            format!("{root}/")
        };
        (text, root)
    };
    Ok(PackLayout {
        files,
        repeated,
        text,
        root,
    })
}

/// Reads a `.textpack` archive.
pub fn read_pack(bytes: &[u8]) -> Result<TextBundle, TextBundleError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes))?;
    let layout = pack_layout(&mut archive)?;
    let text = decode_text(&read_entry(&mut archive, layout.files[layout.text].0, 0)?.0);

    let assets_prefix = format!("{}assets/", layout.root);
    let mut assets = Vec::new();
    let mut total = 0u64;
    for (i, name) in &layout.files {
        let Some(rest) = name.strip_prefix(assets_prefix.as_str()) else {
            continue;
        };
        let (bytes, read) = read_entry(&mut archive, *i, total)?;
        total += read;
        assets.push(Asset {
            relative_path: format!("assets/{rest}"),
            bytes,
        });
    }
    assets.sort_by(|a, b| a.relative_path.cmp(&b.relative_path));
    Ok(TextBundle { text, assets })
}

/// Reads entry `index`, enforcing the per-entry and total caps. Returns bytes and their count.
fn read_entry(
    archive: &mut zip::ZipArchive<Cursor<&[u8]>>,
    index: usize,
    total_so_far: u64,
) -> Result<(Vec<u8>, u64), TextBundleError> {
    let file = archive.by_index(index)?;
    let limit = MAX_ENTRY_BYTES.min(MAX_TOTAL_BYTES.saturating_sub(total_so_far));
    let mut out = Vec::new();
    file.take(limit + 1).read_to_end(&mut out)?;
    let len = out.len() as u64;
    if len > limit {
        return Err(TextBundleError::TooLarge(format!("entry {index}")));
    }
    Ok((out, len))
}

/// Writes a `.textbundle` directory at `dir` (created when missing; existing files are
/// overwritten, and the text file of a bundle that was there goes).
pub fn write_dir(dir: &Path, text: &str, assets: &[Asset]) -> Result<(), TextBundleError> {
    for a in assets {
        check_asset_path(&a.relative_path)?;
        // In a folder a colon would name a drive or a stream of another file.
        if a.relative_path.contains(':') {
            return Err(TextBundleError::InvalidAssetPath(a.relative_path.clone()));
        }
    }
    std::fs::create_dir_all(dir.join("assets"))?;
    std::fs::write(dir.join("info.json"), INFO_JSON)?;
    // The pictures go first: when one fails, the text that names them is not there.
    for a in assets {
        let target = dir.join(&a.relative_path);
        // a validated asset path always has at least the `assets` folder above it
        std::fs::create_dir_all(target.parent().unwrap_or(dir))?;
        std::fs::write(target, &a.bytes)?;
    }
    std::fs::write(dir.join(TEXT_NAME), text)?;
    for name in file_names(dir)? {
        if is_text_name(&name) && !name.eq_ignore_ascii_case(TEXT_NAME) {
            std::fs::remove_file(dir.join(name))?;
        }
    }
    Ok(())
}

/// Builds a `.textpack` archive.
pub fn write_pack(text: &str, assets: &[Asset]) -> Result<Vec<u8>, TextBundleError> {
    for a in assets {
        check_asset_path(&a.relative_path)?;
    }
    zip_into(Cursor::new(Vec::new()), text, assets).map(Cursor::into_inner)
}

/// Puts `text` and `assets` into `pack`, a `.textpack` archive, in place of its own. Everything
/// else stays as it is: the name of the text file, `info.json` with the data other applications
/// keep in it, and their files.
pub fn update_pack(pack: &[u8], text: &str, assets: &[Asset]) -> Result<Vec<u8>, TextBundleError> {
    for a in assets {
        check_asset_path(&a.relative_path)?;
    }
    update_into(Cursor::new(Vec::new()), pack, text, assets).map(Cursor::into_inner)
}

/// Writes the archive of [`update_pack`] into `sink`.
fn update_into<W: Write + Seek>(
    sink: W,
    pack: &[u8],
    text: &str,
    assets: &[Asset],
) -> Result<W, TextBundleError> {
    let mut archive = zip::ZipArchive::new(Cursor::new(pack))?;
    let PackLayout {
        files,
        repeated,
        text: text_position,
        root,
    } = pack_layout(&mut archive)?;
    let (text_index, text_path) = &files[text_position];
    let assets_prefix = format!("{root}assets/");
    let replaced: HashSet<usize> = files
        .iter()
        .chain(&repeated)
        .filter(|(_, path)| path == text_path || path.starts_with(&assets_prefix))
        .map(|(index, _)| *index)
        .collect();
    let mut zip = zip::ZipWriter::new(sink);
    let info_path = format!("{root}info.json");
    if !files
        .iter()
        .any(|(_, path)| path.eq_ignore_ascii_case(&info_path))
    {
        add_file(&mut zip, &info_path, INFO_JSON.as_bytes())?;
    }
    for index in 0..archive.len() {
        if index == *text_index {
            // In its old place: of two bundles in one archive, `pack_layout` takes the first.
            add_file(&mut zip, text_path, text.as_bytes())?;
        } else if !replaced.contains(&index) {
            let file = fault::io(archive.by_index_raw(index))?;
            let modified = file.last_modified().unwrap_or_default();
            // Not `raw_copy_file`: it fails for the user and group ids `zip` on a Mac stores.
            zip.raw_copy_file_touch(file, modified, None)?;
        }
    }
    for asset in assets {
        let path = format!("{root}{}", asset.relative_path);
        add_file(&mut zip, &path, &asset.bytes)?;
    }
    Ok(zip.finish()?)
}

/// Zips a new bundle into `sink`.
fn zip_into<W: Write + Seek>(sink: W, text: &str, assets: &[Asset]) -> Result<W, TextBundleError> {
    let mut zip = zip::ZipWriter::new(sink);
    add_file(&mut zip, "info.json", INFO_JSON.as_bytes())?;
    add_file(&mut zip, TEXT_NAME, text.as_bytes())?;
    for asset in assets {
        add_file(&mut zip, &asset.relative_path, &asset.bytes)?;
    }
    Ok(zip.finish()?)
}

/// Adds the file `name` to `zip`.
fn add_file<W: Write + Seek>(
    zip: &mut zip::ZipWriter<W>,
    name: &str,
    bytes: &[u8],
) -> Result<(), TextBundleError> {
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file(name, options)?;
    zip.write_all(bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::test_sink::{Limited, noise};

    fn asset(path: &str, bytes: &[u8]) -> Asset {
        Asset {
            relative_path: path.to_string(),
            bytes: bytes.to_vec(),
        }
    }

    fn sample_assets() -> Vec<Asset> {
        vec![
            asset("assets/b.png", &[1, 2, 3]),
            asset("assets/sub/a.bin", &[9; 10]),
        ]
    }

    #[test]
    fn dir_round_trip_keeps_text_and_assets() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("doc.textbundle");
        write_dir(&dir, "# Hi ğ\n\n![](assets/b.png)\n", &sample_assets()).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("info.json")).unwrap(),
            INFO_JSON
        );
        assert!(dir.join("text.markdown").is_file());
        let back = read_dir(&dir).unwrap();
        assert_eq!(back.text, "# Hi ğ\n\n![](assets/b.png)\n");
        assert_eq!(
            back.assets,
            vec![
                asset("assets/b.png", &[1, 2, 3]),
                asset("assets/sub/a.bin", &[9; 10])
            ]
        );
    }

    #[test]
    fn pack_round_trip_and_zip_layout() {
        let bytes = write_pack("text ü", &sample_assets()).unwrap();
        let mut archive = zip::ZipArchive::new(Cursor::new(&bytes[..])).unwrap();
        let names: Vec<String> = (0..archive.len())
            .map(|i| archive.by_index(i).unwrap().name().unwrap().into_owned())
            .collect();
        assert_eq!(
            names,
            [
                "info.json",
                "text.markdown",
                "assets/b.png",
                "assets/sub/a.bin"
            ]
        );
        let back = read_pack(&bytes).unwrap();
        assert_eq!(back.text, "text ü");
        assert_eq!(back.assets, sample_assets_sorted());
    }

    fn sample_assets_sorted() -> Vec<Asset> {
        vec![
            asset("assets/b.png", &[1, 2, 3]),
            asset("assets/sub/a.bin", &[9; 10]),
        ]
    }

    /// An archive of `entries` (names ending in `/` are folders), stored uncompressed so that the
    /// bytes of every entry can be found in it.
    fn zip_of(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let options = zip::write::SimpleFileOptions::default()
            .compression_method(zip::CompressionMethod::Stored);
        let mut zip = zip::ZipWriter::new(Cursor::new(Vec::new()));
        for (name, bytes) in entries {
            if name.ends_with('/') {
                zip.add_directory(*name, options).unwrap();
            } else {
                zip.start_file(*name, options).unwrap();
                zip.write_all(bytes).unwrap();
            }
        }
        zip.finish().unwrap().into_inner()
    }

    #[test]
    fn pack_with_top_level_folder_and_alternative_text_names() {
        let bytes = zip_of(&[
            ("My.textbundle/", b""),
            ("My.textbundle/info.json", b"{}"),
            ("My.textbundle/text.md", b"\xEF\xBB\xBFbody"),
            ("My.textbundle/assets/p.png", b"PNG"),
            ("other/assets/x.png", b"no"),
            ("../evil.txt", b"x"),
        ]);
        let b = read_pack(&bytes).unwrap();
        assert_eq!(b.text, "body");
        assert_eq!(b.assets, vec![asset("assets/p.png", b"PNG")]);
    }

    #[test]
    fn pack_prefers_the_text_file_closest_to_the_root() {
        let bytes = zip_of(&[
            ("deep/inner/text.md", b"deep"),
            ("deep/inner/assets/d.png", b"D"),
            ("one/text.md", b"one"),
            ("one/assets/o.png", b"O"),
            ("text.md", b"root"),
            ("assets/r.png", b"R"),
            ("other/text.md", b"other"),
        ]);
        let b = read_pack(&bytes).unwrap();
        assert_eq!(b.text, "root");
        assert_eq!(b.assets, vec![asset("assets/r.png", b"R")]);
    }

    #[test]
    fn text_file_preference_order() {
        let table: &[(&[&str], Option<&str>)] = &[
            (&["info.json", "text.txt", "text.md"], Some("text.md")),
            (&["text.markdown", "text.md"], Some("text.markdown")),
            (&["TEXT.MD"], Some("TEXT.MD")),
            (&["text.weird", "text.abc"], Some("text.abc")),
            (&["text.", "info.json"], None),
            (&["readme.md"], None),
            (&[], None),
        ];
        for (names, expected) in table {
            assert_eq!(pick_text_name(names), *expected, "{names:?}");
        }
    }

    /// The entries of `pack` in the order of the archive: names and contents.
    fn entries_of(pack: &[u8]) -> Vec<(String, Vec<u8>)> {
        let mut archive = zip::ZipArchive::new(Cursor::new(pack)).unwrap();
        (0..archive.len())
            .map(|index| {
                let mut file = archive.by_index(index).unwrap();
                let name = file.name().unwrap().into_owned();
                let mut bytes = Vec::new();
                file.read_to_end(&mut bytes).unwrap();
                (name, bytes)
            })
            .collect()
    }

    /// A pack with data of another application, in a folder of its own.
    fn foreign_pack() -> Vec<u8> {
        zip_of(&[
            ("My.textbundle/", b""),
            (
                "My.textbundle/info.json",
                b"{\"com.example.app\":{\"id\":7}}",
            ),
            ("My.textbundle/text.md", b"old"),
            ("My.textbundle/assets/", b""),
            ("My.textbundle/assets/gone.png", b"G"),
            ("My.textbundle/assets/kept.png", b"K"),
            ("My.textbundle/notes/extra.txt", b"extra"),
            ("other/text.txt", b"other"),
        ])
    }

    #[test]
    fn updating_a_pack_replaces_only_its_text_and_its_assets() {
        let assets = [
            asset("assets/kept.png", b"K2"),
            asset("assets/new.png", b"N"),
        ];
        let updated = update_pack(&foreign_pack(), "new ü", &assets).unwrap();
        let expected: [(&str, &[u8]); 8] = [
            ("My.textbundle/", b""),
            (
                "My.textbundle/info.json",
                b"{\"com.example.app\":{\"id\":7}}",
            ),
            ("My.textbundle/text.md", "new ü".as_bytes()),
            ("My.textbundle/assets/", b""),
            ("My.textbundle/notes/extra.txt", b"extra"),
            ("other/text.txt", b"other"),
            ("My.textbundle/assets/kept.png", b"K2"),
            ("My.textbundle/assets/new.png", b"N"),
        ];
        assert_eq!(
            entries_of(&updated),
            expected.map(|(name, bytes)| (name.to_owned(), bytes.to_vec()))
        );
        let back = read_pack(&updated).unwrap();
        assert_eq!(back.text, "new ü");
        assert_eq!(back.assets, assets);
        // A bundle needs its `info.json`.
        let updated = update_pack(&zip_of(&[("text.txt", b"old")]), "new", &[]).unwrap();
        assert_eq!(
            entries_of(&updated),
            [
                ("info.json".to_owned(), INFO_JSON.as_bytes().to_vec()),
                ("text.txt".to_owned(), b"new".to_vec())
            ]
        );
    }

    /// An archive of empty files with the user and group ids that `zip` on a Mac stores.
    fn zip_from_a_mac(names: &[&str]) -> Vec<u8> {
        let ids = b"ux\x0b\0\x01\x04\xf5\x01\0\0\x04\x14\0\0\0";
        let mut files: Vec<u8> = Vec::new();
        let mut directory: Vec<u8> = Vec::new();
        for name in names {
            let offset = files.len() as u32;
            // Version, flags, method, time, date (1980-01-01); checksum and sizes; lengths.
            let mut header: Vec<u8> = vec![10, 0, 0, 0, 0, 0, 0, 0, 0x21, 0];
            header.extend([0; 12]);
            header.extend((name.len() as u16).to_le_bytes());
            header.extend((ids.len() as u16).to_le_bytes());
            files.extend(b"PK\x03\x04");
            files.extend(&header);
            files.extend(name.as_bytes());
            files.extend(ids);
            directory.extend(b"PK\x01\x02\x1e\x03");
            directory.extend(&header);
            directory.extend([0; 10]);
            directory.extend(offset.to_le_bytes());
            directory.extend(name.as_bytes());
            directory.extend(ids);
        }
        let start = files.len() as u32;
        files.extend(&directory);
        files.extend(b"PK\x05\x06\0\0\0\0");
        files.extend((names.len() as u16).to_le_bytes());
        files.extend((names.len() as u16).to_le_bytes());
        files.extend((directory.len() as u32).to_le_bytes());
        files.extend(start.to_le_bytes());
        files.extend([0; 2]);
        files
    }

    #[test]
    fn a_pack_made_on_a_mac_can_be_updated() {
        let pack = zip_from_a_mac(&["info.json", "text.md", "extra.txt"]);
        let updated = update_pack(&pack, "new", &[]).unwrap();
        assert_eq!(
            entries_of(&updated),
            [("info.json", ""), ("text.md", "new"), ("extra.txt", "")]
                .map(|(name, text)| (name.to_owned(), text.as_bytes().to_vec()))
        );
    }

    /// The error of an update into a sink that has room for everything.
    fn update_error(pack: &[u8]) -> String {
        let sink = Limited {
            inner: Cursor::new(Vec::new()),
            budget: u64::MAX,
        };
        update_into(sink, pack, "t", &[]).unwrap_err().to_string()
    }

    #[test]
    fn what_is_no_pack_cannot_be_updated() {
        for (pack, message) in [
            (b"not a zip".to_vec(), "zip error: "),
            (
                zip_of(&[("info.json", b"{}")]),
                "the bundle has no text file",
            ),
        ] {
            let error = update_pack(&pack, "t", &[]).unwrap_err().to_string();
            assert!(error.starts_with(message), "{error}");
            assert_eq!(update_error(&pack), error, "whatever the sink is");
        }
    }

    #[test]
    fn a_sink_that_gives_out_at_any_byte_fails_the_update() {
        let pack = foreign_pack();
        let assets = sample_assets();
        let full = update_pack(&pack, "text ü", &assets).unwrap();
        for budget in 0..full.len() as u64 {
            let sink = Limited {
                inner: Cursor::new(Vec::new()),
                budget,
            };
            let err = update_into(sink, &pack, "text ü", &assets)
                .expect_err(&format!("a budget of {budget} bytes cannot hold the pack"));
            assert!(err.to_string().contains("sink is full"), "{budget}: {err}");
        }
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn an_entry_that_cannot_be_copied_fails_the_update() {
        crate::fault::arm(0);
        let message = update_error(&foreign_pack());
        crate::fault::disarm();
        assert!(message.contains(crate::fault::INJECTED), "{message}");
    }

    #[test]
    fn a_bundle_written_over_another_one_has_one_text_file() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        for name in ["TEXT.md", "text.txt", "texture.md", "notes.md"] {
            std::fs::write(dir.join(name), "old").unwrap();
        }
        write_dir(dir, "new", &[]).unwrap();
        let mut files = file_names(dir).unwrap();
        files.sort_unstable();
        assert_eq!(
            files,
            ["info.json", "notes.md", "text.markdown", "texture.md"]
        );
        assert_eq!(read_dir(dir).unwrap().text, "new");
        // The same name in another case is the same file.
        std::fs::rename(dir.join("text.markdown"), dir.join("Text.Markdown")).unwrap();
        write_dir(dir, "newer", &[]).unwrap();
        assert_eq!(read_dir(dir).unwrap().text, "newer");
    }

    #[test]
    fn missing_text_is_an_error() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("info.json"), "{}").unwrap();
        let missing = "the bundle has no text file";
        assert_eq!(read_dir(tmp.path()).unwrap_err().to_string(), missing);
        let bytes = zip_of(&[("info.json", b"{}")]);
        assert_eq!(read_pack(&bytes).unwrap_err().to_string(), missing);
        let message = read_pack(b"not a zip").unwrap_err().to_string();
        assert!(message.starts_with("zip error: "), "{message}");
        let message = read_dir(&tmp.path().join("nope")).unwrap_err().to_string();
        assert!(message.starts_with("i/o error: "), "{message}");
    }

    #[test]
    fn a_pack_with_too_many_entries_is_refused() {
        let names: Vec<String> = (0..=MAX_ENTRIES).map(|i| format!("f{i}")).collect();
        let entries: Vec<(&str, &[u8])> = names.iter().map(|n| (n.as_str(), &b""[..])).collect();
        let error = read_pack(&zip_of(&entries)).unwrap_err();
        assert_eq!(
            error.to_string(),
            format!(
                "the bundle is too large: {} entries (limit {MAX_ENTRIES})",
                MAX_ENTRIES + 1
            )
        );
    }

    #[test]
    fn bundle_without_assets_folder_reads_empty_assets() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("text.txt"), "t").unwrap();
        let b = read_dir(tmp.path()).unwrap();
        assert_eq!((b.text.as_str(), b.assets.len()), ("t", 0));
    }

    /// Makes `link` a directory link to `target`; `false` when the platform refuses.
    fn link_dir(link: &Path, target: &Path) -> bool {
        #[cfg(windows)]
        {
            // a junction needs no privilege
            std::process::Command::new("cmd")
                .args(["/C", "mklink", "/J"])
                .arg(link)
                .arg(target)
                .output()
                .is_ok_and(|o| o.status.success())
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(target, link).is_ok()
        }
    }

    #[test]
    fn linked_folders_inside_assets_are_not_followed() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("text.md"), "t").unwrap();
        let assets = tmp.path().join("assets");
        std::fs::create_dir(&assets).unwrap();
        std::fs::write(assets.join("a.bin"), [1u8]).unwrap();
        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("secret.bin"), [2u8]).unwrap();
        assert!(link_dir(&assets.join("link"), outside.path()));
        let bundle = read_dir(tmp.path()).unwrap();
        let paths: Vec<&str> = bundle
            .assets
            .iter()
            .map(|a| a.relative_path.as_str())
            .collect();
        assert_eq!(paths, ["assets/a.bin"]);
    }

    #[test]
    fn invalid_asset_paths_are_rejected_when_writing() {
        let tmp = tempfile::tempdir().unwrap();
        for bad in [
            "x.png",
            "assets/",
            "assets/../x",
            "assets//x",
            "assets/./x",
            "assets\\x",
            "assets/x\0",
            "/assets/x",
        ] {
            let assets = [asset(bad, b"x")];
            let expected = TextBundleError::InvalidAssetPath(bad.to_string()).to_string();
            let from_dir = write_dir(&tmp.path().join("b"), "t", &assets).unwrap_err();
            assert_eq!(from_dir.to_string(), expected, "{bad}");
            let from_pack = write_pack("t", &assets).unwrap_err();
            assert_eq!(from_pack.to_string(), expected, "{bad}");
            let from_update = update_pack(&foreign_pack(), "t", &assets).unwrap_err();
            assert_eq!(from_update.to_string(), expected, "{bad}");
        }
    }

    #[test]
    fn a_pack_keeps_names_a_windows_folder_cannot_have() {
        let assets = [
            asset("assets/a:b.png", b"1"),
            asset("assets/shot 10:30.png", b"2"),
        ];
        let pack = write_pack("t", &assets).unwrap();
        assert_eq!(read_pack(&pack).unwrap().assets, assets);
        let tmp = tempfile::tempdir().unwrap();
        for one in assets {
            let expected = TextBundleError::InvalidAssetPath(one.relative_path.clone()).to_string();
            let error = write_dir(&tmp.path().join("b"), "t", &[one]).unwrap_err();
            assert_eq!(error.to_string(), expected);
        }
        assert!(!tmp.path().join("b").exists());
    }

    #[test]
    fn archive_paths_are_cleaned() {
        let table = [
            ("assets/a.png", Some("assets/a.png")),
            (
                "My.textbundle\\assets\\a.png",
                Some("My.textbundle/assets/a.png"),
            ),
            ("/x/./assets//a.png", Some("x/assets/a.png")),
            ("x/../text.md", Some("text.md")),
            ("../text.md", None),
            ("x/../../text.md", None),
            ("a\0b", None),
        ];
        for (name, path) in table {
            assert_eq!(entry_path(name).as_deref(), path, "{name:?}");
        }
    }

    #[test]
    fn oversized_directory_assets_are_rejected() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("text.md"), "t").unwrap();
        std::fs::create_dir(tmp.path().join("assets")).unwrap();
        std::fs::write(tmp.path().join("assets").join("a.bin"), [0u8; 6]).unwrap();
        std::fs::write(tmp.path().join("assets").join("b.bin"), [0u8; 6]).unwrap();
        // Each file fits the per-entry cap but together they exceed the total cap.
        let err = read_dir_limited(tmp.path(), 8, 10).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("the bundle is too large: assets/"),
            "{err}"
        );
        // A single file above the per-entry cap.
        let err = read_dir_limited(tmp.path(), 5, 100).unwrap_err();
        assert!(
            err.to_string()
                .starts_with("the bundle is too large: assets/"),
            "{err}"
        );
        let ok = read_dir_limited(tmp.path(), 6, 12).unwrap();
        assert_eq!(ok.assets.len(), 2);
    }

    #[test]
    fn oversized_entries_are_rejected() {
        let big = vec![0u8; 16];
        let bytes = zip_of(&[("text.md", b"t"), ("assets/a.bin", &big)]);
        let mut archive = zip::ZipArchive::new(Cursor::new(&bytes[..])).unwrap();
        let index = (0..archive.len())
            .find(|i| archive.by_index(*i).unwrap().name().unwrap() == "assets/a.bin")
            .unwrap();
        // A remaining total budget of 8 bytes makes the 16-byte entry exceed the limit.
        let err = read_entry(&mut archive, index, MAX_TOTAL_BYTES - 8).unwrap_err();
        assert!(
            err.to_string().starts_with("the bundle is too large: "),
            "{err}"
        );
        let ok = read_entry(&mut archive, index, 0).unwrap();
        assert_eq!(ok.1, 16);
    }

    /// `entries` stored in an archive in which one byte of `needle` (the contents of one entry)
    /// is flipped: the checksum of that entry no longer matches.
    fn zip_with_damaged_entry(entries: &[(&str, &[u8])], needle: &[u8]) -> Vec<u8> {
        let mut bytes = zip_of(entries);
        let at = bytes
            .windows(needle.len())
            .position(|window| window == needle)
            .unwrap();
        bytes[at] ^= 0xFF;
        bytes
    }

    #[test]
    fn entries_that_cannot_be_read_fail_the_pack() {
        let entries: &[(&str, &[u8])] =
            &[("text.md", b"text-body"), ("assets/a.bin", b"asset-bytes")];
        // The contents of the text file, then of an asset, do not match their checksum.
        for needle in [&b"text-body"[..], b"asset-bytes"] {
            let bytes = zip_with_damaged_entry(entries, needle);
            assert_eq!(
                read_pack(&bytes).unwrap_err().to_string(),
                "i/o error: Invalid checksum",
                "{needle:?}"
            );
        }
        // The first entry has lost its local header.
        let mut bytes = zip_of(entries);
        bytes[0] = b'X';
        assert_eq!(
            read_pack(&bytes).unwrap_err().to_string(),
            "zip error: invalid Zip archive: Invalid local file header"
        );
        // An index beyond the archive.
        let bytes = zip_of(entries);
        let mut archive = zip::ZipArchive::new(Cursor::new(&bytes[..])).unwrap();
        assert_eq!(
            read_entry(&mut archive, 9, 0).unwrap_err().to_string(),
            "zip error: specified file not found in archive"
        );
    }

    #[test]
    fn a_path_that_a_pack_repeats_in_another_spelling_is_one_file() {
        let pack = zip_of(&[
            ("info.json", b"{}"),
            ("text.md", b"first"),
            ("x/../text.md", b"second"),
            ("assets/a.png", b"1"),
            ("./assets//a.png", b"2"),
            ("../outside.txt", b"o"),
            ("notes/n.txt", b"n1"),
            ("notes//n.txt", b"n2"),
        ]);
        let bundle = read_pack(&pack).unwrap();
        assert_eq!(bundle.text, "first");
        assert_eq!(bundle.assets, [asset("assets/a.png", b"1")]);
        // The old text must not come back, the pack can be saved, and the files of other
        // applications stay as they are.
        let updated = update_pack(&pack, "new", &bundle.assets).unwrap();
        let expected: [(&str, &[u8]); 6] = [
            ("info.json", b"{}"),
            ("text.md", b"new"),
            ("../outside.txt", b"o"),
            ("notes/n.txt", b"n1"),
            ("notes//n.txt", b"n2"),
            ("assets/a.png", b"1"),
        ];
        assert_eq!(
            entries_of(&updated),
            expected.map(|(name, bytes)| (name.to_owned(), bytes.to_vec()))
        );
    }

    #[test]
    fn assets_that_share_a_path_cannot_be_packed() {
        let assets = [asset("assets/a.png", b"1"), asset("assets/a.png", b"2")];
        let message = write_pack("t", &assets).unwrap_err().to_string();
        assert!(message.starts_with("zip error: "), "{message}");
        assert!(message.contains("Duplicate filename"), "{message}");
    }

    /// Asserts that `write` reports every sink too small for `full` and fills one of its size
    /// with it.
    fn assert_needs_every_byte(
        full: &[u8],
        write: impl Fn(Limited) -> Result<Limited, TextBundleError>,
    ) {
        let sink = |budget| Limited {
            inner: Cursor::new(Vec::new()),
            budget,
        };
        // The failure lands in a header, in the data of an entry or in the central directory,
        // depending on the budget; every one of them is reported.
        for budget in 0..full.len() as u64 {
            let err = write(sink(budget))
                .expect_err(&format!("a budget of {budget} bytes cannot hold the pack"));
            assert!(err.to_string().contains("sink is full"), "{budget}: {err}");
        }
        let written = write(sink(full.len() as u64)).unwrap();
        assert_eq!(written.inner.into_inner(), full);
    }

    #[test]
    fn a_sink_that_gives_out_at_any_byte_fails_the_pack() {
        let assets = sample_assets();
        let full = write_pack("text ü", &assets).unwrap();
        assert_needs_every_byte(&full, |sink| zip_into(sink, "text ü", &assets));
        // An update adds the missing `info.json` and copies the file of another application.
        let old = zip_of(&[("text.md", b"old"), ("notes.txt", b"kept")]);
        let full = update_pack(&old, "text ü", &assets).unwrap();
        assert_needs_every_byte(&full, |sink| update_into(sink, &old, "text ü", &assets));
    }

    #[test]
    fn a_sink_that_gives_out_while_large_entries_are_deflated_fails_the_pack() {
        // Incompressible entries: the deflater passes output on to the sink during the write of
        // the entry itself, so these budgets fail inside the text and inside the asset.
        let text: String = noise(150_000)
            .iter()
            .map(|b| char::from(b'a' + b % 26))
            .collect();
        let assets = [asset("assets/big.bin", &noise(150_000))];
        let full = write_pack(&text, &assets).unwrap();
        let step = full.len() / 40;
        for budget in (0..full.len() as u64).step_by(step) {
            let sink = Limited {
                inner: Cursor::new(Vec::new()),
                budget,
            };
            let err = zip_into(sink, &text, &assets)
                .expect_err(&format!("a budget of {budget} bytes cannot hold the pack"));
            assert!(err.to_string().contains("sink is full"), "{budget}: {err}");
        }
        let back = read_pack(&full).unwrap();
        assert_eq!(back.text, text);
        assert_eq!(back.assets, assets);
    }

    /// Asserts that `result` fails with an I/O error.
    fn assert_io_failure(result: Result<(), TextBundleError>) {
        let message = result.unwrap_err().to_string();
        assert!(message.starts_with("i/o error: "), "{message}");
    }

    #[test]
    fn a_bundle_that_cannot_be_written_reports_the_io_error() {
        let tmp = tempfile::tempdir().unwrap();
        // The bundle folder is a file.
        let file = tmp.path().join("file");
        std::fs::write(&file, "x").unwrap();
        assert_io_failure(write_dir(&file, "t", &[]));
        // `info.json`, then `text.markdown`, is a folder.
        for name in ["info.json", "text.markdown"] {
            let dir = tmp.path().join(format!("blocked-{name}"));
            std::fs::create_dir_all(dir.join(name)).unwrap();
            assert_io_failure(write_dir(&dir, "t", &[]));
        }
        // A folder an asset belongs in is a file.
        let dir = tmp.path().join("blocked-folder");
        std::fs::create_dir_all(dir.join("assets")).unwrap();
        std::fs::write(dir.join("assets").join("sub"), "x").unwrap();
        assert_io_failure(write_dir(&dir, "t", &[asset("assets/sub/a.bin", b"1")]));
        // An asset is a folder.
        let dir = tmp.path().join("blocked-asset");
        std::fs::create_dir_all(dir.join("assets").join("a.bin")).unwrap();
        assert_io_failure(write_dir(&dir, "t", &[asset("assets/a.bin", b"1")]));
        assert!(!dir.join(TEXT_NAME).exists(), "the text goes last");
    }

    /// Holds `path` open without sharing, so that nobody else can read it.
    #[cfg(windows)]
    fn lock(path: &Path) -> std::fs::File {
        use std::os::windows::fs::OpenOptionsExt;
        std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(path)
            .unwrap()
    }

    #[cfg(windows)]
    #[test]
    fn an_old_text_file_that_cannot_be_removed_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        let old = tmp.path().join("text.md");
        std::fs::write(&old, "old").unwrap();
        let guard = lock(&old);
        assert_io_failure(write_dir(tmp.path(), "new", &[]));
        drop(guard);
        write_dir(tmp.path(), "new", &[]).unwrap();
        assert!(!old.exists());
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn a_bundle_whose_folder_cannot_be_listed_is_reported() {
        let tmp = tempfile::tempdir().unwrap();
        crate::fault::arm(0);
        let result = write_dir(tmp.path(), "new", &[]);
        crate::fault::disarm();
        assert_io_failure(result);
    }

    #[cfg(windows)]
    #[test]
    fn files_that_cannot_be_read_fail_the_bundle() {
        let tmp = tempfile::tempdir().unwrap();
        let text = tmp.path().join("text.md");
        std::fs::write(&text, "t").unwrap();
        let guard = lock(&text);
        let message = read_dir(tmp.path()).unwrap_err().to_string();
        assert!(message.starts_with("i/o error: "), "{message}");
        drop(guard);

        std::fs::create_dir(tmp.path().join("assets")).unwrap();
        let asset = tmp.path().join("assets").join("a.bin");
        std::fs::write(&asset, [1u8]).unwrap();
        let guard = lock(&asset);
        let message = read_dir(tmp.path()).unwrap_err().to_string();
        assert!(message.starts_with("i/o error: "), "{message}");
        drop(guard);
        assert_eq!(read_dir(tmp.path()).unwrap().assets.len(), 1);
    }

    #[cfg(feature = "fault-injection")]
    #[test]
    fn a_folder_that_fails_while_it_is_listed_is_reported_wherever_it_fails() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("text.md"), "t").unwrap();
        std::fs::create_dir_all(tmp.path().join("assets").join("sub")).unwrap();
        std::fs::write(tmp.path().join("assets").join("a.bin"), [1u8]).unwrap();
        std::fs::write(tmp.path().join("assets").join("sub").join("b.bin"), [2u8]).unwrap();
        let expected = read_dir(tmp.path()).unwrap();
        assert_eq!(expected.assets.len(), 2);
        let mut calls = 0;
        loop {
            crate::fault::arm(calls);
            let result = read_dir(tmp.path());
            crate::fault::disarm();
            if !crate::fault::tripped() {
                assert_eq!(
                    result.unwrap(),
                    expected,
                    "{calls} checked calls all passed"
                );
                break;
            }
            assert_eq!(
                result.unwrap_err().to_string(),
                format!("i/o error: {}", crate::fault::INJECTED),
                "call {calls}"
            );
            calls += 1;
        }
        assert!(calls > 0, "the listing makes checked calls");
    }
}
