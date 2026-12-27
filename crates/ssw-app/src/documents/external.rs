//! External changes (spec §4.3): the folders of open files are watched; a change by another
//! program reloads a clean document with the caret kept, or raises the conflict state when
//! there are unsaved edits (Keep mine / Load theirs / Compare). Own writes never come back as
//! external changes (the stamps of [`ssw_io::watch::ExternalChanges`] recognize them).

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::Duration;

use ssw_io::encoding::TextEncoding;
use ssw_io::fs::FsError;
use ssw_io::history::SnapshotReason;
use ssw_io::save::SaveStamp;
use ssw_io::session::RecentKind;
use ssw_io::watch::{DocChange, ExternalChanges, FsEvent, FsEventKind, Watcher, path_key};

use crate::session::move_language;
use crate::workers::Waker;

use super::{
    DocEntry, DocError, DocState, Documents, ExternalState, Source, canonical_path, load_file,
    load_file_as, replace_text,
};

/// What happened to a document because its file changed on disk.
#[derive(Debug)]
pub enum ExternalAction {
    /// The document had no unsaved edits and now shows the new file content.
    Reloaded,
    /// The document has unsaved edits and the file changed: the conflict banner is due.
    Conflict,
    /// The file was deleted; the document keeps its text.
    Deleted,
    /// The file is again what the document was read from or saved as: the conflict or the
    /// deletion is over, and the document keeps its text.
    Restored,
    /// The file moved or was renamed; the document follows it.
    Renamed {
        /// The previous path.
        from: PathBuf,
        /// The new path.
        to: PathBuf,
    },
    /// The file changed but could not be re-read now (still being written, locked).
    ReloadFailed(DocError),
}

/// One document and what happened to it.
#[derive(Debug)]
pub struct ExternalOutcome {
    /// The affected document.
    pub entry: Rc<DocEntry>,
    /// What was done.
    pub action: ExternalAction,
}

/// The choices of the conflict banner (Compare is the UI showing [`Documents::external_text`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Resolution {
    /// Keep the unsaved edits; the next save overwrites the other program's change.
    KeepMine,
    /// Replace the text with the file content (the edits stay in the version history).
    LoadTheirs,
}

struct Watching {
    // Dropping the watcher stops its reader thread.
    _watcher: Watcher,
    events: Receiver<FsEvent>,
    /// The folder was not watched for a while before: what changed meanwhile has no event.
    missed: Cell<bool>,
    /// The watch broke (the folder was deleted, the share went away) and its reader ended.
    lost: Cell<bool>,
}

/// One watcher per watched folder: of the folder alone, or of the whole tree below it.
pub struct FolderWatches {
    waker: Arc<dyn Waker>,
    recursive: bool,
    watchers: HashMap<String, (PathBuf, Watching)>,
    /// When a folder that could not be watched, or whose watch broke, may be tried again
    /// (monotonic time).
    retry_at: HashMap<String, Duration>,
}

impl std::fmt::Debug for FolderWatches {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FolderWatches")
            .field("folders", &self.folders())
            .finish_non_exhaustive()
    }
}

impl FolderWatches {
    /// How long a folder that could not be watched is left alone before the next attempt: an
    /// offline share keeps the attempt waiting for a long time, and the caller is the UI thread.
    pub const RETRY_AFTER: Duration = Duration::from_secs(30);

    /// No folders watched; `waker` is called from the reader threads after each batch of events.
    /// Every folder is watched with the whole tree below it when `recursive`, alone otherwise.
    #[must_use]
    pub fn new(waker: Arc<dyn Waker>, recursive: bool) -> Self {
        Self {
            waker,
            recursive,
            watchers: HashMap::new(),
            retry_at: HashMap::new(),
        }
    }

    /// The watched folders.
    #[must_use]
    pub fn folders(&self) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = self
            .watchers
            .values()
            .map(|(folder, _)| folder.clone())
            .collect();
        folders.sort();
        folders
    }

    /// Starts watchers for new folders and stops those no longer wanted. Returns the folders
    /// that could not be watched (deleted, access denied) with the reason; such a folder, and
    /// one whose watch broke, is tried again [`FolderWatches::RETRY_AFTER`] later (`now` is the
    /// monotonic time), and at once when it was not wanted in between.
    pub fn sync(&mut self, wanted: &[PathBuf], now: Duration) -> Vec<(PathBuf, FsError)> {
        let keys: Vec<String> = wanted.iter().map(|folder| path_key(folder)).collect();
        let retry_at = &mut self.retry_at;
        self.watchers.retain(|key, (_, watching)| {
            if watching.lost.get() {
                retry_at.insert(key.clone(), now + Self::RETRY_AFTER);
            }
            keys.contains(key) && !watching.lost.get()
        });
        retry_at.retain(|key, _| keys.contains(key));
        let mut failed = Vec::new();
        for (folder, key) in wanted.iter().zip(keys) {
            let waiting = self.retry_at.get(&key).is_some_and(|at| now < *at);
            if waiting || self.watchers.contains_key(&key) {
                continue;
            }
            let waker = Arc::clone(&self.waker);
            match Watcher::start(folder, self.recursive, move || waker.wake()) {
                Ok((watcher, events)) => {
                    let missed = Cell::new(self.retry_at.remove(&key).is_some());
                    self.watchers.insert(
                        key,
                        (
                            folder.clone(),
                            Watching {
                                _watcher: watcher,
                                events,
                                missed,
                                lost: Cell::new(false),
                            },
                        ),
                    );
                }
                Err(error) => {
                    self.retry_at.insert(key, now + Self::RETRY_AFTER);
                    failed.push((folder.clone(), error));
                }
            }
        }
        failed
    }

    /// Every event delivered since the last call. A folder that is watched again after a time
    /// without a watch starts with a rescan.
    #[must_use]
    pub fn drain(&self) -> Vec<FsEvent> {
        let mut drained = Vec::new();
        for (folder, watching) in self.watchers.values() {
            if watching.missed.take() {
                drained.push(FsEvent {
                    path: folder.clone(),
                    kind: FsEventKind::Rescan,
                });
            }
            let end = loop {
                match watching.events.try_recv() {
                    Ok(event) => drained.push(event),
                    Err(end) => break end,
                }
            };
            watching.lost.set(end == TryRecvError::Disconnected);
        }
        drained
    }
}

/// Whether one of `events` is about the file `path`; a rescan is about every file.
fn is_about(events: &[FsEvent], path: &Path) -> bool {
    let key = path_key(path);
    events
        .iter()
        .any(|event| event.kind == FsEventKind::Rescan || path_key(&event.path) == key)
}

/// Whether `path` is `folder` or below it.
pub(crate) fn is_within(folder: &Path, path: &Path) -> bool {
    let folder = path_key(folder);
    let path = path_key(path);
    path == folder || path.starts_with(&format!("{folder}\\"))
}

impl Documents {
    /// The folders that hold open files (what [`FolderWatches::sync`] should watch). The folder
    /// of a bundle is not watched: its text is compared with the disk when the window is
    /// activated and before every save.
    #[must_use]
    pub fn watch_folders(&self) -> Vec<PathBuf> {
        let mut folders: Vec<PathBuf> = Vec::new();
        for entry in self.entries.borrow().iter() {
            let state = entry.state.borrow();
            if matches!(state.source, Source::TextBundle { .. }) {
                continue;
            }
            if let Some(folder) = state.path.as_deref().and_then(Path::parent)
                && !folders
                    .iter()
                    .any(|known| path_key(known) == path_key(folder))
            {
                folders.push(folder.to_path_buf());
            }
        }
        folders
    }

    fn find_by_key(&self, key: &str) -> Option<Rc<DocEntry>> {
        self.entries
            .borrow()
            .iter()
            .find(|entry| {
                entry
                    .state
                    .borrow()
                    .path
                    .as_deref()
                    .is_some_and(|path| path_key(path) == key)
            })
            .cloned()
    }

    /// Applies what the watchers reported: reloads clean documents, flags conflicts and
    /// deletions, ends those the other program took back, follows renames.
    pub fn handle_fs_events(&self, events: &[FsEvent]) -> Vec<ExternalOutcome> {
        let decisions = self.tracker.borrow().classify(events);
        let mut outcomes: Vec<ExternalOutcome> = Vec::new();
        for (path, change) in decisions {
            let renamed_to = match &change {
                DocChange::Renamed { to } => Some(to.clone()),
                _ => None,
            };
            // `classify` decides only for tracked paths, so every decision has a document.
            outcomes.extend(self.find_by_key(&path_key(&path)).and_then(|entry| {
                self.apply_change(&entry, &path, change)
                    .map(|action| ExternalOutcome { entry, action })
            }));
            // The file under the new name can hold other content than its document: it changed
            // right before the rename, or it took the place of the file of another open
            // document. `classify` knows the event as the rename only.
            outcomes.extend(
                renamed_to
                    .and_then(|to| self.find(&to))
                    .and_then(|entry| self.check_external(&entry)),
            );
        }
        // `classify` never reports an unchanged file: a document in conflict or deleted that got
        // no decision although an event is about its file is unchanged again.
        let unsettled: Vec<Rc<DocEntry>> = self
            .all()
            .into_iter()
            .filter(|entry| entry.external() != ExternalState::InSync)
            .filter(|entry| entry.path().is_some_and(|path| is_about(events, &path)))
            .filter(|entry| !outcomes.iter().any(|done| Rc::ptr_eq(&done.entry, entry)))
            .collect();
        outcomes.extend(
            unsettled
                .iter()
                .filter_map(|entry| self.check_external(entry)),
        );
        outcomes
    }

    /// Compares one document with its file now (window activation): the same decision as for a
    /// watcher event. `None` when nothing changed.
    pub fn check_external(&self, entry: &Rc<DocEntry>) -> Option<ExternalOutcome> {
        let action = self.look_at_file(entry)?;
        Some(ExternalOutcome {
            entry: Rc::clone(entry),
            action,
        })
    }

    /// Looks for a change by another program right before `entry` is written: its event may not
    /// have arrived yet, and none ever does from a folder that cannot be watched. `None` when the
    /// write can go on: nothing changed, the user knows of the conflict already, a deleted file is
    /// back as it was, or the file is not there or cannot be inspected and the write itself reports
    /// why.
    pub fn check_before_write(&self, entry: &DocEntry) -> Option<ExternalAction> {
        self.env.fs.metadata(&entry.on_disk()?.0).ok()?;
        if entry.external() == ExternalState::Conflict {
            return None;
        }
        self.look_at_file(entry)
            .filter(|action| !matches!(action, ExternalAction::Restored))
    }

    /// Compares the file of `entry` with what this document knows of it. The stamps the tracker
    /// has for the watcher events are not asked: the text of a bundle can be open as a document of
    /// its own too, and what that one saved is a change to the bundle.
    fn look_at_file(&self, entry: &DocEntry) -> Option<ExternalAction> {
        let (file, stamp) = entry.on_disk()?;
        let mut known = ExternalChanges::new(Arc::clone(&self.env.fs));
        known.track(&file, stamp);
        self.apply_change(entry, &file, known.check(&file))
    }

    /// Remembers `stamp` as what the file `path` of the document with `state` holds. Watcher
    /// events are about files, so the tracker does not know the folder of a bundle.
    pub(super) fn track(&self, state: &mut DocState, path: &Path, stamp: SaveStamp) {
        state.stamp = Some(stamp);
        if !matches!(state.source, Source::TextBundle { .. }) {
            self.tracker.borrow_mut().track(path, stamp);
        }
    }

    fn apply_change(
        &self,
        entry: &DocEntry,
        path: &Path,
        change: DocChange,
    ) -> Option<ExternalAction> {
        match change {
            DocChange::Unchanged => {
                let mut state = entry.state.borrow_mut();
                let before = std::mem::replace(&mut state.external, ExternalState::InSync);
                (before != ExternalState::InSync).then_some(ExternalAction::Restored)
            }
            DocChange::Changed => Some(self.on_changed(entry)),
            DocChange::Deleted => Some(Self::on_deleted(entry)),
            DocChange::Renamed { to } => self.on_renamed(entry, path, to),
        }
    }

    fn on_deleted(entry: &DocEntry) -> ExternalAction {
        entry.state.borrow_mut().external = ExternalState::Deleted;
        ExternalAction::Deleted
    }

    fn on_changed(&self, entry: &DocEntry) -> ExternalAction {
        if entry.is_dirty() {
            entry.state.borrow_mut().external = ExternalState::Conflict;
            return ExternalAction::Conflict;
        }
        match self.reload(entry) {
            Ok(()) => ExternalAction::Reloaded,
            // Deleted between the look at the file and the read, as by a program that saves by
            // deleting and renaming: the file usually comes back, with an event of its own.
            Err(error) if error.is_missing_file() => Self::on_deleted(entry),
            Err(error) => ExternalAction::ReloadFailed(error),
        }
    }

    fn on_renamed(&self, entry: &DocEntry, from: &Path, to: PathBuf) -> Option<ExternalAction> {
        if path_key(&to) != path_key(from) && self.env.fs.metadata(from).is_ok() {
            // The name is taken again: a program moved the old version aside and wrote a new
            // one. The document stays with its file, not with the backup.
            return self.look_at_file(entry);
        }
        Some(match self.rebind_path(entry, &to) {
            Ok(()) => ExternalAction::Renamed {
                from: from.to_path_buf(),
                to,
            },
            // The file took the place of another open document's file: this one has none left.
            Err(DocError::AlreadyOpen(_)) => Self::on_deleted(entry),
            Err(error) => ExternalAction::ReloadFailed(error),
        })
    }

    /// Replaces the text with the file's content, keeping the caret through a line diff. The
    /// text before the reload is snapshotted in the version history (spec §4.5).
    ///
    /// # Errors
    /// [`DocError::Load`] when the file cannot be read, [`DocError::Untitled`] for buffers.
    pub fn reload(&self, entry: &DocEntry) -> Result<(), DocError> {
        self.reload_with(entry, None)
    }

    /// "Reopen with encoding" (spec §4.2): [`Documents::reload`] decoding the file as
    /// `encoding` instead of the detected one. The BOM, if the file has one for that encoding,
    /// and the line endings are recorded as for any load.
    ///
    /// # Errors
    /// As [`Documents::reload`].
    pub fn reload_as(&self, entry: &DocEntry, encoding: TextEncoding) -> Result<(), DocError> {
        self.reload_with(entry, Some(encoding))
    }

    fn reload_with(&self, entry: &DocEntry, forced: Option<TextEncoding>) -> Result<(), DocError> {
        let path = entry.path().ok_or(DocError::Untitled)?;
        let loaded = load_file_as(self.env.fs.as_ref(), &path, self.env.tld.as_deref(), forced)?;
        // The history is a safety net: a failed snapshot must not block the reload.
        let _ = self.snapshot(entry, SnapshotReason::BeforeExternalReload);
        let version = {
            let mut document = entry.document.borrow_mut();
            replace_text(&mut document, &loaded.text);
            document.version()
        };
        let mut state = entry.state.borrow_mut();
        state.saved_version = version;
        state.format = loaded.format;
        state.source = loaded.source;
        state.access = loaded.access;
        state.losses = loaded.losses;
        state.assets = loaded.assets;
        state.picture_dir = None;
        state.lossy = loaded.lossy;
        state.external = ExternalState::InSync;
        self.track(&mut state, &path, loaded.stamp);
        Ok(())
    }

    /// The text of the file on disk, for the conflict banner's "Compare".
    ///
    /// # Errors
    /// [`DocError::Load`] when the file cannot be read.
    pub fn external_text(&self, entry: &DocEntry) -> Result<String, DocError> {
        let path = entry.path().ok_or(DocError::Untitled)?;
        Ok(load_file(self.env.fs.as_ref(), &path, self.env.tld.as_deref())?.text)
    }

    /// Resolves the conflict (or deleted) state of `entry`.
    ///
    /// # Errors
    /// [`DocError::Load`] when "Load theirs" cannot read the file.
    pub fn resolve_conflict(
        &self,
        entry: &DocEntry,
        resolution: Resolution,
    ) -> Result<(), DocError> {
        match resolution {
            Resolution::LoadTheirs => self.reload(entry),
            Resolution::KeepMine => {
                let (file, _) = entry.on_disk().ok_or(DocError::Untitled)?;
                // Remember what is on disk now so the same foreign version is not reported
                // again; the next save replaces it. A missing file stays untracked-as-is.
                let fs = self.env.fs.as_ref();
                let mut state = entry.state.borrow_mut();
                if let (Ok(meta), Ok(bytes)) = (fs.metadata(&file), fs.read(&file)) {
                    self.track(&mut state, &file, SaveStamp::from_read(&meta, &bytes));
                }
                state.external = ExternalState::InSync;
                Ok(())
            }
        }
    }

    /// The path of the open document that keeps the file or folder `from` from being renamed or
    /// moved to `to`: it holds `to` or a path below it, and two documents never share one path.
    /// Its file is gone then, but saving it would create the file again. `None` as well when `to`
    /// exists on disk: a rename fails there by itself, and a move takes another name.
    #[must_use]
    pub fn held_target(&self, from: &Path, to: &Path) -> Option<PathBuf> {
        if self.env.fs.metadata(to).is_ok() {
            return None;
        }
        let (from, to) = (canonical_path(from), canonical_path(to));
        self.all()
            .iter()
            .filter_map(|entry| entry.path())
            .find(|open| is_within(&to, open) && !is_within(&from, open))
    }

    /// Points `entry` at `to` after its file was renamed or moved (by the sidebar or by another
    /// program). The version history, the change tracking, the entry in the recent list and the
    /// language the user chose for the file follow it; nothing stays behind at the old path.
    ///
    /// # Errors
    /// [`DocError::AlreadyOpen`] when another open document holds `to` (nothing changes then),
    /// [`DocError::Store`] when the history or the language choice cannot be moved (the document
    /// is rebound anyway; the history is moved even when the language is not, and the other way
    /// round), [`DocError::Untitled`] for buffers.
    pub fn rebind_path(&self, entry: &DocEntry, to: &Path) -> Result<(), DocError> {
        let old = entry.path().ok_or(DocError::Untitled)?;
        let to = canonical_path(to);
        if self.find(&to).is_some_and(|open| open.id != entry.id) {
            return Err(DocError::AlreadyOpen(to));
        }
        {
            let mut tracker = self.tracker.borrow_mut();
            if let Some(stamp) = tracker.stamp(&old) {
                tracker.untrack(&old);
                tracker.track(&to, stamp);
            }
        }
        entry.state.borrow_mut().path = Some(to.clone());
        self.move_recent(&old, &to);
        // Both are tried: a history that cannot follow must not leave the language behind.
        let store = self.env.store.borrow();
        let history = store.history_move(&old, &to);
        let language = move_language(&store, &old, &to, entry.language_choice());
        Ok(history.and(language)?)
    }

    /// Makes the recent list name a renamed file by its new path, if it has the file. A list that
    /// cannot be written keeps the old name, nothing else.
    fn move_recent(&self, from: &Path, to: &Path) {
        let now = self.env.clock.unix_seconds();
        let mut store = self.env.store.borrow_mut();
        let recent = store.recent_items(RecentKind::File).unwrap_or_default();
        let known = path_key(from);
        if recent.iter().any(|item| path_key(&item.path) == known) {
            let _ = store.recent_remove(RecentKind::File, from);
            let _ = store.recent_add(RecentKind::File, to, now);
        }
    }
}
