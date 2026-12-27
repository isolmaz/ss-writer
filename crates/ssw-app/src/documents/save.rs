//! Saving (spec §4.3): atomic text writes in the document's own encoding, "Save as" including
//! the word-processor and bundle formats, and "Save back to Word / ODT / RTF" with the version
//! snapshot taken first.

use std::path::{Path, PathBuf};
use std::time::Duration;

use ssw_convert::assets::{AssetProvider, image_mime_for_path, is_external_url};
use ssw_convert::docx::{ExportOptions, MathImage, Resources};
use ssw_convert::import::Asset;
use ssw_convert::markdown_export::{rewrite_destinations, unique_name};
use ssw_convert::textbundle::{self, TextBundleError};
use ssw_core::links::{RelPath, eq_ordinal_ignore_case, percent_decode, readable_file};
use ssw_io::encoding::{self, TextFormat};
use ssw_io::fileops::{NameError, validate_name};
use ssw_io::fs::{FileSystem, FsError};
use ssw_io::history::SnapshotReason;
use ssw_io::save::{SaveError, SaveStamp, Sleeper, WriteAccess, save_atomic, with_retry};
use ssw_io::watch::path_key;

use crate::session::remember_language;

use super::{
    ConvertedFormat, DocEntry, DocError, Documents, ExternalState, Source, canonical_path,
    replace_text,
};

/// The folder of a TextBundle or TextPack that has its files.
const ASSETS_DIR: &str = "assets";

/// What a successful save wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Saved {
    /// The file (or bundle folder) written.
    pub path: PathBuf,
    /// Identity of the content on disk after the write.
    pub stamp: SaveStamp,
}

/// A sleeper that returns at once: a save made with it tries again right away after a sharing
/// violation instead of waiting for the other program to let go.
#[derive(Debug)]
struct NoSleep;

impl Sleeper for NoSleep {
    fn sleep(&self, _duration: Duration) {}
}

/// Images and math for exports: the importer's extracted images first, then files next to the
/// document. Math and Mermaid are not rendered here.
struct LocalAssets<'a> {
    fs: &'a dyn FileSystem,
    base_dir: &'a Path,
    assets: &'a [Asset],
}

impl LocalAssets<'_> {
    /// The file a Markdown picture names; its destination can be percent-encoded.
    fn read(&self, destination: &str) -> Option<Vec<u8>> {
        if is_external_url(destination) {
            return None;
        }
        let decoded = percent_decode(destination);
        if let Some(asset) = self
            .assets
            .iter()
            .find(|asset| asset.relative_path == destination || asset.relative_path == decoded)
        {
            return Some(asset.bytes.clone());
        }
        let file = readable_file(self.base_dir, &decoded)?;
        self.fs.read(&file).ok()
    }
}

impl AssetProvider for LocalAssets<'_> {
    fn image(&self, path: &str) -> Option<(Vec<u8>, &'static str)> {
        let mime = image_mime_for_path(path)?;
        Some((self.read(path)?, mime))
    }

    fn math_svg(&self, _latex: &str, _display: bool) -> Option<String> {
        None
    }

    fn mermaid_svg(&self, _source: &str) -> Option<String> {
        None
    }
}

/// A failed conversion step (an exporter, the TextBundle writer) by its message.
fn conversion_failed(error: impl ToString) -> DocError {
    DocError::Convert(error.to_string())
}

/// Where a picture that an importer or a bundle extracted goes.
struct Place {
    /// Its path below the folder of the text, with `/` between the parts.
    path: String,
    /// The picture is there already, from an earlier save.
    written: bool,
}

/// `name`, or a name like it when Windows cannot store a file of that name. One that is too long
/// stays too long: writing the file reports it.
fn valid_name(name: &str) -> String {
    let mut name = name.to_owned();
    while let Err(NameError::InvalidChar(invalid)) = validate_name(&name) {
        name = name.replace(invalid, "_");
    }
    // What is left then: a dot or space at the end, no name at all, or the name of a device.
    let name = name.trim_end_matches(['.', ' ']);
    if validate_name(name).is_ok() {
        name.to_owned()
    } else {
        format!("_{name}")
    }
}

/// A place for each of `assets`, below the folder that `folder` returns for its top folder. Every
/// place has names that Windows can store, and no two assets share one: a bundle made on another
/// system can hold `a?.png` and `a*.png`, or `a.png` and `A.png`.
fn places(assets: &[Asset], folder: &dyn Fn(&str) -> String) -> Vec<Place> {
    let mut taken: Vec<String> = Vec::new();
    let mut places = Vec::with_capacity(assets.len());
    for asset in assets {
        let own = asset.relative_path.as_str();
        let (top, rest) = own.split_once('/').unwrap_or((ASSETS_DIR, own));
        let names: Vec<String> = rest.split('/').map(valid_name).collect();
        let path = unique_name(&format!("{}/{}", folder(top), names.join("/")), &taken);
        taken.push(path.to_lowercase());
        places.push(Place {
            path,
            written: false,
        });
    }
    places
}

/// The places of `assets` beside a text file in `dir`: the paths the text names them by or, when
/// another file is at one of those, the same paths with `-2`, `-3`… behind the name of the top
/// folder. That file can belong to another document: every bundle and every RTF import calls its
/// folder "assets". A file with the same content is the picture itself, from an earlier save.
///
/// # Errors
/// [`DocError::Save`] when it is not known whether a file is there.
fn places_beside(
    fs: &dyn FileSystem,
    dir: &Path,
    assets: &[Asset],
) -> Result<Vec<Place>, DocError> {
    let mut number = 1;
    'folder: loop {
        let mut places = places(assets, &|top| match number {
            1 => valid_name(top),
            _ => format!("{}-{number}", valid_name(top)),
        });
        for (asset, place) in assets.iter().zip(&mut places) {
            let file = dir.join(&place.path);
            place.written = match fs.metadata(&file) {
                Err(FsError::NotFound(_)) => false,
                Err(error) => return Err(SaveError::from(error).into()),
                Ok(meta) => {
                    let same = meta.size == asset.bytes.len() as u64
                        && fs.read(&file).is_ok_and(|there| there == asset.bytes);
                    if !same {
                        number += 1;
                        continue 'folder;
                    }
                    true
                }
            };
        }
        return Ok(places);
    }
}

/// `text` with its links and pictures pointing at the `places` of `assets`; `None` when every
/// asset is where the text says.
fn text_with_places(text: &str, assets: &[Asset], places: &[Place]) -> Option<String> {
    let moves: Vec<(&str, &str)> = assets
        .iter()
        .zip(places)
        .map(|(asset, place)| (asset.relative_path.as_str(), place.path.as_str()))
        .collect();
    if moves.iter().all(|(own, place)| own == place) {
        return None;
    }
    let place_of = |path: &str| {
        // `RelPath` knows only names that Windows can store.
        let path = RelPath::parse(path).map_or_else(
            |_| path.trim_start_matches("./").to_owned(),
            |path| path.as_str().to_owned(),
        );
        let any_case = |(own, _): &&(&str, &str)| eq_ordinal_ignore_case(own, &path);
        moves
            .iter()
            .find(|(own, _)| *own == path)
            .or_else(|| moves.iter().find(any_case))
            .filter(|(own, place)| own != place)
            .map(|(_, place)| (*place).to_owned())
    };
    Some(rewrite_destinations(text, &mut |dest| {
        // Importers name the folder of the pictures after the file and write a `#` or `%` in its
        // name as it is.
        if let Some(place) = place_of(dest) {
            return Some((place, ""));
        }
        let (path, fragment) = dest.split_at(dest.find('#').unwrap_or(dest.len()));
        Some((place_of(&percent_decode(path))?, fragment))
    }))
}

/// Moves `assets` into the folder where a bundle has its files. Returns `text` with its links
/// following them; `None` when they are there already.
fn move_into_bundle(text: &str, assets: &mut [Asset]) -> Option<String> {
    let places = places(assets, &|_| ASSETS_DIR.to_owned());
    let renamed = text_with_places(text, assets, &places);
    for (asset, place) in assets.iter_mut().zip(places) {
        asset.relative_path = place.path;
    }
    renamed
}

/// The bytes of `markdown` in the word-processor format `format`.
fn export_bytes(
    format: ConvertedFormat,
    markdown: &str,
    title: &str,
    provider: &LocalAssets<'_>,
) -> Result<Vec<u8>, DocError> {
    let options = ExportOptions {
        title: Some(title.to_owned()),
        ..ExportOptions::default()
    };
    let mut image = |destination: &str| provider.read(destination);
    let mut math = |_: &str, _: bool| -> Option<MathImage> { None };
    match format {
        ConvertedFormat::Docx => {
            let mut resources = Resources {
                image: &mut image,
                math: &mut math,
            };
            ssw_convert::docx::export_docx(markdown, &options, &mut resources)
                .map_err(conversion_failed)
        }
        ConvertedFormat::Odt => {
            let mut resources = Resources {
                image: &mut image,
                math: &mut math,
            };
            ssw_convert::odt::export_odt(markdown, &options, &mut resources)
                .map_err(conversion_failed)
        }
        ConvertedFormat::Rtf => {
            Ok(ssw_convert::rtf::markdown_to_rtf(markdown, provider).into_bytes())
        }
        ConvertedFormat::Doc => Err(DocError::Unsupported("Word 97-2003")),
    }
}

fn title_of(path: &Path) -> String {
    path.file_stem()
        .map(|stem| stem.to_string_lossy().into_owned())
        .unwrap_or_default()
}

impl Documents {
    /// Saves a document to its file, in its own encoding and line endings, atomically. A file
    /// that another program holds is tried again after 50, 100, 200, 400 and 800 ms.
    ///
    /// # Errors
    /// [`DocError::Untitled`] for a buffer without a file, [`DocError::NeedsSaveAs`] for a
    /// converted document, [`DocError::Encode`] when the encoding cannot represent the text
    /// (offer UTF-8), [`DocError::Save`] for write failures (read-only: offer "Allow editing").
    pub fn save(&self, entry: &DocEntry) -> Result<Saved, DocError> {
        self.save_waiting(entry, self.env.sleeper.as_ref())
    }

    /// [`Documents::save`] for a caller that must not stall the UI (the autosave tick): it never
    /// sleeps. A file that another program holds is tried again at once instead of after the
    /// backoff, and the sharing violation is returned when it lasts; the caller decides when to
    /// try again.
    ///
    /// # Errors
    /// The errors of [`Documents::save`].
    pub fn save_without_waiting(&self, entry: &DocEntry) -> Result<Saved, DocError> {
        self.save_waiting(entry, &NoSleep)
    }

    fn save_waiting(&self, entry: &DocEntry, sleeper: &dyn Sleeper) -> Result<Saved, DocError> {
        let (path, source) = {
            let state = entry.state.borrow();
            (state.path.clone(), state.source.clone())
        };
        let path = path.ok_or(DocError::Untitled)?;
        let (text, version) = {
            let document = entry.document.borrow();
            (document.text(), document.version())
        };
        let format = entry.state.borrow().format;
        let stamp = match &source {
            Source::Text => {
                let bytes = encoding::encode(&text, &format)?;
                save_atomic(self.env.fs.as_ref(), sleeper, &path, &bytes)?
            }
            Source::TextBundle { text_file } => save_atomic(
                self.env.fs.as_ref(),
                sleeper,
                &path.join(text_file),
                text.as_bytes(),
            )?,
            Source::TextPack => {
                let bytes = self.pack_bytes(
                    sleeper,
                    Some(&path),
                    &path,
                    &text,
                    &entry.state.borrow().assets,
                )?;
                save_atomic(self.env.fs.as_ref(), sleeper, &path, &bytes)?
            }
            Source::Converted(_) => return Err(DocError::NeedsSaveAs),
        };
        self.finish_save(entry, &path, version, stamp);
        Ok(Saved { path, stamp })
    }

    /// The archive for the `.textpack` `target` with `text` and `assets`. What other applications
    /// keep in `old`, the pack the text comes from, stays in it. Without one, or when it is gone,
    /// the archive is a new one; so it is when `old` is another file that is out of reach, or when
    /// it is `target` itself and no pack any more: the user has chosen to overwrite it
    /// ([`Documents::check_before_write`]).
    ///
    /// # Errors
    /// [`DocError::Save`] when `old` cannot be read and [`DocError::Convert`] when it cannot be
    /// updated: a new archive would lack the files of other applications without a word.
    fn pack_bytes(
        &self,
        sleeper: &dyn Sleeper,
        old: Option<&Path>,
        target: &Path,
        text: &str,
        assets: &[Asset],
    ) -> Result<Vec<u8>, DocError> {
        let fs = self.env.fs.as_ref();
        let new_pack = || textbundle::write_pack(text, assets);
        let own = old.is_some_and(|old| path_key(old) == path_key(target));
        let pack = match old.map(|old| with_retry(sleeper, || fs.read(old))) {
            Some(Ok(pack)) => pack,
            Some(Err(FsError::NotFound(_))) | None => return new_pack().map_err(conversion_failed),
            // On a share that is away: the text must be savable elsewhere.
            Some(Err(_)) if !own && old.is_some_and(|old| fs.metadata(old).is_err()) => {
                return new_pack().map_err(conversion_failed);
            }
            Some(Err(error)) => return Err(SaveError::from(error).into()),
        };
        textbundle::update_pack(&pack, text, assets)
            .or_else(|error| {
                if own && textbundle::read_pack(&pack).is_err() {
                    new_pack()
                } else {
                    Err(error)
                }
            })
            .map_err(conversion_failed)
    }

    /// Updates the state after the content at `path` was written.
    fn finish_save(&self, entry: &DocEntry, path: &Path, version: u64, stamp: SaveStamp) {
        let mut state = entry.state.borrow_mut();
        state.saved_version = version;
        state.saves += 1;
        state.external = ExternalState::InSync;
        state.access = WriteAccess::Writable;
        state.format.had_mixed_endings = false;
        state.lossy = false;
        self.track(&mut state, path, stamp);
    }

    /// "Save back to Word / ODT / RTF": converts the Markdown text, snapshots it in the version
    /// history and replaces the original file.
    ///
    /// # Errors
    /// [`DocError::Unsupported`] for `.doc` (import only) and for documents that were not
    /// imported, [`DocError::Convert`] when the exporter fails, [`DocError::Store`] when the
    /// snapshot cannot be taken (nothing is replaced then), [`DocError::Save`] for write
    /// failures.
    pub fn save_back(&self, entry: &DocEntry) -> Result<Saved, DocError> {
        let (path, source) = {
            let state = entry.state.borrow();
            (state.path.clone(), state.source.clone())
        };
        let path = path.ok_or(DocError::Untitled)?;
        let Source::Converted(format) = source else {
            return Err(DocError::Unsupported("non-converted"));
        };
        let (text, version) = {
            let document = entry.document.borrow();
            (document.text(), document.version())
        };
        let (assets, base_dir) = {
            let state = entry.state.borrow();
            let base_dir = state.picture_dir.as_deref().or_else(|| path.parent());
            (
                state.assets.clone(),
                base_dir.map(Path::to_path_buf).unwrap_or_default(),
            )
        };
        let provider = LocalAssets {
            fs: self.env.fs.as_ref(),
            base_dir: &base_dir,
            assets: &assets,
        };
        let bytes = export_bytes(format, &text, &title_of(&path), &provider)?;
        self.snapshot(entry, SnapshotReason::BeforeSaveBack)?;
        let stamp = save_atomic(
            self.env.fs.as_ref(),
            self.env.sleeper.as_ref(),
            &path,
            &bytes,
        )?;
        self.finish_save(entry, &path, version, stamp);
        Ok(Saved { path, stamp })
    }

    /// Writes `assets` to their `places` below `dir`, except those that are there already.
    fn write_pictures(
        &self,
        dir: &Path,
        assets: &[Asset],
        places: &[Place],
    ) -> Result<(), DocError> {
        let fs = self.env.fs.as_ref();
        for (asset, place) in assets.iter().zip(places) {
            if place.written {
                continue;
            }
            let target = dir.join(&place.path);
            // The path has at least one part, so the target always has a parent.
            fs.create_dir_all(target.parent().unwrap_or(dir))?;
            save_atomic(fs, self.env.sleeper.as_ref(), &target, &asset.bytes)?;
        }
        Ok(())
    }

    /// "Save as": writes the document to `target`, chosen by its extension: `.docx` `.odt`
    /// `.rtf` convert, `.textpack` / `.textbundle` write a bundle, anything else is text. The
    /// document is bound to the new file afterwards (an untitled buffer stops being untitled,
    /// its backups are removed) and the language the user chose for it is remembered for that
    /// file; the file it came from keeps its own choice, as it keeps its own history.
    ///
    /// The pictures of an import or a bundle go beside a text file, and into the `assets` folder of
    /// a bundle. Beside a text file they get a folder of their own when another file has the place
    /// of one. The open document names them where they are, like the saved text. When a picture
    /// cannot be written, neither the document nor a text file at `target` changes.
    ///
    /// # Errors
    /// [`DocError::AlreadyOpen`] when another tab shows `target`, [`DocError::Unsupported`] for
    /// `.doc`, [`DocError::Convert`] when the conversion fails or the pictures of a bundle cannot
    /// be read, [`DocError::Store`] when the language choice cannot be stored (the file is saved
    /// and the document bound anyway), plus the errors of [`Documents::save`].
    pub fn save_as(&self, entry: &DocEntry, target: &Path) -> Result<Saved, DocError> {
        let target = canonical_path(target);
        if let Some(open) = self.find(&target)
            && !std::ptr::eq(open.as_ref(), entry)
        {
            return Err(DocError::AlreadyOpen(target));
        }
        let extension = target
            .extension()
            .map(|extension| extension.to_string_lossy().to_ascii_lowercase())
            .unwrap_or_default();
        let (text, mut version) = {
            let document = entry.document.borrow();
            (document.text(), document.version())
        };
        let (old_source, old_format, old_path, old_pictures, mut assets) = {
            let state = entry.state.borrow();
            (
                state.source.clone(),
                state.format,
                state.path.clone(),
                state.picture_dir.clone(),
                state.assets.clone(),
            )
        };
        let fs = self.env.fs.as_ref();
        let sleeper = self.env.sleeper.as_ref();
        if let (Source::TextBundle { .. }, Some(bundle)) = (&old_source, &old_path) {
            // The pictures of an open bundle stay on disk. A bundle that is gone or out of reach
            // must not keep its text from being saved; one that is there but cannot be read would
            // lose them without a word.
            assets = match textbundle::read_dir(bundle) {
                Ok(read) => read.assets,
                Err(TextBundleError::MissingText) => Vec::new(),
                Err(_) if !fs.metadata(bundle).is_ok_and(|meta| meta.is_dir()) => Vec::new(),
                Err(error) => return Err(conversion_failed(error)),
            };
        }
        let base_dir = target.parent().map(Path::to_path_buf).unwrap_or_default();
        let mut new_format = TextFormat::default();
        let mut keep_assets = Vec::new();
        let mut renamed = None;
        let mut picture_dir = None;
        let converted = ConvertedFormat::from_extension(&extension);
        let (stamp, new_source) = match (converted, extension.as_str()) {
            // `.doc` is a converted format too: its exporter refuses it.
            (Some(format), _) => {
                // The text names its pictures relative to the file it came from; they are needed
                // again when it is saved back.
                let pictures = old_pictures
                    .or_else(|| old_path.as_deref()?.parent().map(Path::to_path_buf))
                    .unwrap_or_else(|| base_dir.clone());
                let provider = LocalAssets {
                    fs,
                    base_dir: &pictures,
                    assets: &assets,
                };
                let bytes = export_bytes(format, &text, &title_of(&target), &provider)?;
                keep_assets = assets.clone();
                picture_dir = Some(pictures);
                (
                    save_atomic(fs, sleeper, &target, &bytes)?,
                    Source::Converted(format),
                )
            }
            (None, "textpack") => {
                renamed = move_into_bundle(&text, &mut assets);
                let text = renamed.as_deref().unwrap_or(&text);
                let old = old_path
                    .as_deref()
                    .filter(|_| matches!(old_source, Source::TextPack));
                let bytes = self.pack_bytes(sleeper, old, &target, text, &assets)?;
                keep_assets = assets.clone();
                (save_atomic(fs, sleeper, &target, &bytes)?, Source::TextPack)
            }
            (None, "textbundle") => {
                renamed = move_into_bundle(&text, &mut assets);
                let text = renamed.as_deref().unwrap_or(&text);
                textbundle::write_dir(&target, text, &assets).map_err(conversion_failed)?;
                let text_file = "text.markdown".to_owned();
                let meta = fs.metadata(&target.join(&text_file))?;
                (
                    SaveStamp::from_read(&meta, text.as_bytes()),
                    Source::TextBundle { text_file },
                )
            }
            (None, _) => {
                if matches!(old_source, Source::Text) {
                    new_format = old_format;
                }
                let places = places_beside(fs, &base_dir, &assets)?;
                renamed = text_with_places(&text, &assets, &places);
                let bytes = encoding::encode(renamed.as_deref().unwrap_or(&text), &new_format)?;
                // The pictures go first: without them the file at `target` stays as it was. A new
                // try finds those that are written.
                self.write_pictures(&base_dir, &assets, &places)?;
                (save_atomic(fs, sleeper, &target, &bytes)?, Source::Text)
            }
        };
        if let Some(renamed) = renamed {
            let mut document = entry.document.borrow_mut();
            replace_text(&mut document, &renamed);
            version = document.version();
        }
        let untitled_id = entry.untitled_id();
        {
            let mut state = entry.state.borrow_mut();
            if let Some(old) = state.path.take() {
                self.tracker.borrow_mut().untrack(&old);
            }
            state.path = Some(target.clone());
            state.untitled = None;
            state.source = new_source;
            state.format = new_format;
            state.assets = keep_assets;
            state.picture_dir = picture_dir;
            state.losses.clear();
        }
        if let Some(id) = untitled_id {
            self.drop_untitled_backups(entry, &id);
        }
        self.finish_save(entry, &target, version, stamp);
        // The database has no key for a name with half of a surrogate pair: no choice can be stored
        // for such a file.
        if target.to_str().is_some() {
            remember_language(&self.env.store.borrow(), &target, entry.language_choice())?;
        }
        Ok(Saved {
            path: target,
            stamp,
        })
    }
}

#[cfg(test)]
mod tests {
    use ssw_io::fs::RealFs;

    use super::*;

    #[test]
    fn images_come_from_the_importer_first_then_from_next_to_the_document() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::create_dir(tmp.path().join("img")).unwrap();
        std::fs::write(tmp.path().join("img").join("disk.png"), b"disk").unwrap();
        std::fs::write(tmp.path().join("plain.JPG"), b"jpeg").unwrap();
        std::fs::write(tmp.path().join("notes.txt"), b"text").unwrap();
        let assets = [
            Asset {
                relative_path: "img/disk.png".to_owned(),
                bytes: b"imported".to_vec(),
            },
            Asset {
                relative_path: "my doc/a.png".to_owned(),
                bytes: b"imported too".to_vec(),
            },
        ];
        let provider = LocalAssets {
            fs: &RealFs,
            base_dir: tmp.path(),
            assets: &assets,
        };
        // The importer's copy wins over the file of the same name.
        assert_eq!(
            provider.image("img/disk.png"),
            Some((b"imported".to_vec(), "image/png"))
        );
        // Anything else is read below the document's folder, the MIME type from the extension.
        assert_eq!(
            provider.image("plain.JPG"),
            Some((b"jpeg".to_vec(), "image/jpeg"))
        );
        assert_eq!(provider.image("gone.png"), None);
        // A space in a name is percent-encoded in Markdown.
        std::fs::write(tmp.path().join("my pic.png"), b"spaced").unwrap();
        assert_eq!(provider.read("my%20pic.png"), Some(b"spaced".to_vec()));
        assert_eq!(
            provider.read("my%20doc/a.png"),
            Some(b"imported too".to_vec())
        );
        // Files that are no images and addresses on the web are never read.
        assert_eq!(provider.image("notes.txt"), None);
        assert_eq!(provider.read("notes.txt"), Some(b"text".to_vec()));
        assert_eq!(provider.read("https://example.com/a.png"), None);
        assert_eq!(provider.image("https://example.com/a.png"), None);
    }

    #[test]
    fn a_picture_path_that_could_reach_another_computer_is_not_read() {
        let tmp = tempfile::tempdir().unwrap();
        let picture = tmp.path().join("a.png");
        std::fs::write(&picture, b"png").unwrap();
        // Windows opens the file by its device path too, but such a path can name a share.
        let device = format!("//./{}", picture.to_string_lossy().replace('\\', "/"));
        assert_eq!(std::fs::read(&device).unwrap(), b"png");
        let provider = LocalAssets {
            fs: &RealFs,
            base_dir: tmp.path(),
            assets: &[],
        };
        assert_eq!(provider.read(&device), None);
        assert_eq!(
            provider.read(&picture.to_string_lossy()),
            Some(b"png".to_vec())
        );
    }

    #[test]
    fn math_and_diagrams_are_not_rendered_for_exports() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = LocalAssets {
            fs: &RealFs,
            base_dir: tmp.path(),
            assets: &[],
        };
        assert_eq!(provider.math_svg("x^2", false), None);
        assert_eq!(provider.math_svg("x^2", true), None);
        assert_eq!(provider.mermaid_svg("graph TD\n  A --> B"), None);
    }

    #[test]
    fn every_word_processor_format_has_its_own_package_and_doc_cannot_be_written() {
        let tmp = tempfile::tempdir().unwrap();
        let provider = LocalAssets {
            fs: &RealFs,
            base_dir: tmp.path(),
            assets: &[],
        };
        let export = |format| export_bytes(format, "# Title\n\nBody $x$\n", "Title", &provider);
        assert!(export(ConvertedFormat::Docx).unwrap().starts_with(b"PK"));
        assert!(export(ConvertedFormat::Odt).unwrap().starts_with(b"PK"));
        assert!(export(ConvertedFormat::Rtf).unwrap().starts_with(b"{\\rtf"));
        assert_eq!(
            export(ConvertedFormat::Doc).unwrap_err().message_id(),
            "app-error-unsupported"
        );
    }
}
