//! The setting "Sync file name with first heading" (spec §4.4): a Markdown file takes its first
//! heading as its name when the user changes that heading.
//!
//! The title a file has when it is seen first is what its name goes with, whatever that name is.
//! It counts as seen first again when it gets another path and when its text is read from the
//! disk again. So only an edit renames a file: opening it, naming it in the sidebar or with Save
//! as, or another program changing it does not.
//!
//! An edited title is taken once the document is saved and the caret has left the heading, or
//! when the document closes. The rename is the one of the sidebar: open documents follow, and so
//! do the links to the file, on request. A title that is no valid file name, or the name of
//! another file, leaves the file as it is; the next save tries again.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use ssw_core::document::Document;
use ssw_core::links::eq_ordinal_ignore_case;
use ssw_core::markdown::ast::{Block, BlockKind};
use ssw_core::toc::plain_text;
use ssw_io::fileops::validate_name;
use ssw_io::logging::Level;

use super::controller::{Controller, tab_entries};
use super::files::{relative_to, workspace_root};
use crate::documents::{DocEntry, DocId, DocMode, Source, mode_for_path};

/// The title an open file has its name with.
#[derive(Debug)]
pub struct Title {
    path: PathBuf,
    /// The document version that was looked at last, and how often the document was saved then.
    seen: (u64, u64),
    text: Option<String>,
}

fn first_heading(document: &Document) -> Option<&Block> {
    document
        .ast()
        .blocks
        .iter()
        .find(|block| matches!(block.kind, BlockKind::Heading { .. }))
}

/// The text of the first heading, without its formatting; `None` when there is none or it is
/// empty.
fn title_of(document: &Document) -> Option<String> {
    let heading = first_heading(document)?;
    let title = plain_text(&heading.inlines, &document.text());
    (!title.is_empty()).then_some(title)
}

impl Controller {
    /// One turn of the setting: every open file with a new, saved title takes it as its name.
    /// Call it after [`Controller::note_reload`] saw the files other programs changed.
    pub fn sync_file_names(&self) {
        if !self.settings().general.sync_file_name_with_heading {
            self.titles.borrow_mut().clear();
            return;
        }
        let mut open = HashSet::new();
        for cell in self.windows() {
            for (_, entry) in tab_entries(&cell) {
                open.insert(entry.id());
                self.sync_file_name(&entry, false);
            }
        }
        self.titles.borrow_mut().retain(|id, _| open.contains(id));
    }

    /// The document `entry` is about to close: its title counts now, even with the caret still in
    /// it. Call it while its tab is open.
    pub(super) fn name_closing_file(&self, entry: &Rc<DocEntry>) {
        if self.settings().general.sync_file_name_with_heading {
            self.sync_file_name(entry, true);
        }
    }

    /// The text of the document `doc` was read from its file again: its title is no edit.
    pub(super) fn forget_title(&self, doc: DocId) {
        self.titles.borrow_mut().remove(&doc);
    }

    fn sync_file_name(&self, entry: &Rc<DocEntry>, closing: bool) {
        let path = entry.path().filter(|path| {
            matches!(entry.source(), Source::Text) && mode_for_path(path) == DocMode::Markdown
        });
        let Some(path) = path else {
            // An untitled buffer is seen first when it is saved, under the name the user chose.
            self.forget_title(entry.id());
            return;
        };
        if let Some(title) = self.edited_title(entry, &path, closing) {
            self.name_file(entry, &path, &title);
        }
    }

    /// The title the file `path` of `entry` has to be named after: a saved edit of its first
    /// heading that was not looked at yet.
    fn edited_title(&self, entry: &Rc<DocEntry>, path: &Path, closing: bool) -> Option<String> {
        let document = entry.document().borrow();
        let seen = (document.version(), entry.saves());
        let mut titles = self.titles.borrow_mut();
        let known = titles
            .get_mut(&entry.id())
            .filter(|known| known.path == path);
        let Some(known) = known else {
            let title = Title {
                path: path.to_path_buf(),
                seen,
                text: title_of(&document),
            };
            titles.insert(entry.id(), title);
            return None;
        };
        if known.seen == seen
            || entry.is_dirty()
            || (!closing && self.writes_title(entry, &document))
        {
            return None;
        }
        known.seen = seen;
        title_of(&document).filter(|title| known.text.as_ref() != Some(title))
    }

    /// Whether the user is still in the first heading of `entry`: a window shows the document
    /// and the caret is on that line.
    fn writes_title(&self, entry: &Rc<DocEntry>, document: &Document) -> bool {
        let line = |offset| document.buffer().line_of(offset);
        let caret = document.primary_selection().head;
        first_heading(document).is_some_and(|heading| line(heading.range.start) == line(caret))
            && self.windows().iter().any(|cell| {
                let view = cell.view.borrow();
                view.active_tab()
                    .is_some_and(|tab| Rc::ptr_eq(&tab.entry, entry))
            })
    }

    /// The workspace of a tab with `entry` that holds its file `path`: the one whose links to the
    /// file follow a new name. The sidebar can show the workspace of another tab by then.
    fn workspace_of(&self, entry: &Rc<DocEntry>, path: &Path) -> Option<PathBuf> {
        self.windows().iter().find_map(|cell| {
            let view = cell.view.borrow();
            let tabs = view
                .tabs()
                .iter()
                .filter(|tab| Rc::ptr_eq(&tab.entry, entry));
            tabs.filter_map(|tab| tab.workspace.clone().or_else(|| workspace_root(cell)))
                .find(|root| relative_to(root, path).is_some())
        })
    }

    /// Renames the file `path` of `entry` to `title`, keeping its extension, unless the name is
    /// not valid or taken. Nothing is asked for but the update of the links to the file.
    fn name_file(&self, entry: &Rc<DocEntry>, path: &Path, title: &str) {
        let current = path.file_name().unwrap_or_default().to_string_lossy();
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        let name = format!("{title}.{extension}");
        // A new spelling of the same name finds the file itself. An open document keeps its name
        // when its file is gone.
        let taken = || {
            let target = path.with_file_name(&name);
            !eq_ordinal_ignore_case(&name, &current)
                && (self.docs().env().fs.metadata(&target).is_ok()
                    || self.docs().find(&target).is_some())
        };
        if name == current || validate_name(&name).is_err() || taken() {
            return;
        }
        let root = self.workspace_of(entry, path);
        match self.rename_path(root.as_deref(), path, &name) {
            Ok(()) => {
                for window in self.windows() {
                    window.dirty.set(true);
                }
                self.refresh_all();
            }
            Err(error) => self.logger.log(
                Level::Warn,
                "files",
                &format!("cannot name {} after its heading: {error}", path.display()),
            ),
        }
    }
}
