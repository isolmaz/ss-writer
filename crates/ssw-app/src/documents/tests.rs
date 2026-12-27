use std::path::PathBuf;

use ssw_convert::ooxml::{Package, PackageWriter};
use ssw_core::edit::{Edit, Transaction};
use ssw_core::i18n::Localizer;
use ssw_io::encoding::{LineEnding, TextEncoding};
use ssw_io::fs::{FaultFs, FsFailure, FsOp, RealFs};
use ssw_io::save::ThreadSleeper;
use ssw_io::session::ViewState;
use ssw_io::watch::{FsEvent, FsEventKind};

use super::*;
use crate::clock::ManualClock;

struct Fixture {
    tmp: tempfile::TempDir,
    docs: Documents,
    store: SharedStore,
}

fn fixture() -> Fixture {
    fixture_on(Arc::new(RealFs))
}

/// A fixture whose documents reach the disk through `fs`.
fn fixture_on(fs: Arc<dyn FileSystem>) -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    std::fs::create_dir(tmp.path().join("notes")).unwrap();
    let store: SharedStore = Rc::new(RefCell::new(
        Store::open(&tmp.path().join("state").join("state.db")).unwrap(),
    ));
    let clock: Rc<dyn AppClock> = Rc::new(ManualClock::new(1_000_000));
    let env = DocEnv {
        fs,
        sleeper: Arc::new(ThreadSleeper),
        clock,
        store: Rc::clone(&store),
        recovery: Arc::new(RecoveryStore::new(
            Arc::new(RealFs),
            tmp.path().join("recovery"),
        )),
        tld: None,
    };
    Fixture {
        docs: Documents::new(env),
        store,
        tmp,
    }
}

impl Fixture {
    fn write(&self, name: &str, bytes: &[u8]) -> PathBuf {
        let path = self.tmp.path().join("notes").join(name);
        std::fs::write(&path, bytes).unwrap();
        canonical_path(&path)
    }

    fn event(path: &Path, kind: FsEventKind) -> FsEvent {
        FsEvent {
            path: path.to_path_buf(),
            kind,
        }
    }
}

fn type_at_end(entry: &DocEntry, text: &str) {
    let mut document = entry.document().borrow_mut();
    let end = document.buffer().len();
    let transaction = Transaction::single(
        Edit::insert(end, text),
        Selection::caret(end),
        Selection::caret(end + text.len()),
    );
    document.apply(transaction).unwrap();
}

/// What an external change did to a document, as a comparable name.
fn action_name(action: &ExternalAction) -> &'static str {
    match action {
        ExternalAction::Reloaded => "reloaded",
        ExternalAction::Conflict => "conflict",
        ExternalAction::Deleted => "deleted",
        ExternalAction::Restored => "restored",
        ExternalAction::Renamed { .. } => "renamed",
        ExternalAction::ReloadFailed(_) => "reload failed",
    }
}

fn fixture_file(relative: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join("..")
        .join("tests")
        .join("fixtures")
        .join(relative)
}

#[test]
fn two_tabs_share_one_document_until_the_last_one_closes() {
    let f = fixture();
    let path = f.write("a.md", b"hello\n");
    let a = f.docs.open(&path).unwrap();
    let dotted = f
        .tmp
        .path()
        .join("notes")
        .join("..")
        .join("notes")
        .join("a.md");
    let b = f.docs.open(&dotted).unwrap();
    assert!(Rc::ptr_eq(&a, &b));
    assert!(Rc::ptr_eq(a.document(), b.document()));
    assert_eq!(a.users(), 2);
    type_at_end(&a, "more\n");
    assert_eq!(b.document().borrow().text(), "hello\nmore\n");
    assert!(a.is_dirty() && b.is_dirty());
    assert!(Rc::ptr_eq(&f.docs.find(&path).unwrap(), &a));

    assert!(!f.docs.release(&a));
    assert_eq!(f.docs.all().len(), 1);
    assert!(f.docs.release(&b));
    assert!(f.docs.all().is_empty());
    let history = f
        .store
        .borrow()
        .history_list(&canonical_path(&path))
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].reason, SnapshotReason::Close);
}

#[test]
fn saving_restores_bom_and_line_endings_and_own_writes_are_not_external() {
    let f = fixture();
    let path = f.write("a.md", b"\xEF\xBB\xBFone\r\ntwo\r\n");
    let entry = f.docs.open(&path).unwrap();
    assert!(entry.format().bom);
    assert_eq!(entry.document().borrow().text(), "one\ntwo\n");
    type_at_end(&entry, "three\n");
    let saved = f.docs.save(&entry).unwrap();
    assert_eq!(saved.path, canonical_path(&path));
    assert_eq!(
        std::fs::read(&path).unwrap(),
        b"\xEF\xBB\xBFone\r\ntwo\r\nthree\r\n"
    );
    assert!(!entry.is_dirty());
    let events = [Fixture::event(&path, FsEventKind::Modified)];
    assert!(f.docs.handle_fs_events(&events).is_empty());
    assert!(f.docs.check_external(&entry).is_none());
}

#[test]
fn an_external_change_reloads_a_clean_document_and_keeps_the_caret() {
    let f = fixture();
    let path = f.write("a.md", b"alpha\nbeta\ngamma\n");
    let entry = f.docs.open(&path).unwrap();
    let caret = "alpha\nbeta\nga".len();
    entry
        .document()
        .borrow_mut()
        .set_selections(Selection::caret(caret), &[]);
    std::fs::write(&path, b"intro\nalpha\nbeta\ngamma\n").unwrap();
    let outcomes = f
        .docs
        .handle_fs_events(&[Fixture::event(&path, FsEventKind::Modified)]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(action_name(&outcomes[0].action), "reloaded");
    assert_eq!(
        entry.document().borrow().text(),
        "intro\nalpha\nbeta\ngamma\n"
    );
    assert_eq!(
        entry.document().borrow().primary_selection(),
        Selection::caret(caret + "intro\n".len())
    );
    assert!(!entry.is_dirty());
    let history = f
        .store
        .borrow()
        .history_list(&canonical_path(&path))
        .unwrap();
    assert!(
        history
            .iter()
            .any(|snapshot| snapshot.reason == SnapshotReason::BeforeExternalReload)
    );
}

#[test]
fn an_external_change_with_unsaved_edits_is_a_conflict() {
    let f = fixture();
    let path = f.write("a.md", b"base\n");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "mine\n");
    std::fs::write(&path, b"theirs\n").unwrap();
    let event = [Fixture::event(&path, FsEventKind::Modified)];
    let outcomes = f.docs.handle_fs_events(&event);
    assert_eq!(action_name(&outcomes[0].action), "conflict");
    assert_eq!(entry.external(), ExternalState::Conflict);
    assert_eq!(f.docs.external_text(&entry).unwrap(), "theirs\n");

    // Keep mine: the next save overwrites their version.
    f.docs
        .resolve_conflict(&entry, Resolution::KeepMine)
        .unwrap();
    assert_eq!(entry.external(), ExternalState::InSync);
    assert!(entry.is_dirty());
    f.docs.save(&entry).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"base\nmine\n");
    assert!(f.docs.handle_fs_events(&event).is_empty());

    // Load theirs: the text is replaced, the edits stay in the history.
    type_at_end(&entry, "again\n");
    std::fs::write(&path, b"theirs two\n").unwrap();
    assert_eq!(
        action_name(&f.docs.handle_fs_events(&event)[0].action),
        "conflict"
    );
    f.docs
        .resolve_conflict(&entry, Resolution::LoadTheirs)
        .unwrap();
    assert_eq!(entry.document().borrow().text(), "theirs two\n");
    assert!(!entry.is_dirty());
    assert_eq!(entry.external(), ExternalState::InSync);
}

#[test]
fn deleted_and_renamed_files_are_followed() {
    let f = fixture();
    let path = f.write("a.md", b"text\n");
    let entry = f.docs.open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    let outcomes = f
        .docs
        .handle_fs_events(&[Fixture::event(&path, FsEventKind::Removed)]);
    assert_eq!(action_name(&outcomes[0].action), "deleted");
    assert_eq!(entry.external(), ExternalState::Deleted);
    // The file comes back with other content: a clean document reloads.
    std::fs::write(&path, b"text again, longer\n").unwrap();
    let outcomes = f
        .docs
        .handle_fs_events(&[Fixture::event(&path, FsEventKind::Created)]);
    assert_eq!(action_name(&outcomes[0].action), "reloaded");
    assert_eq!(entry.external(), ExternalState::InSync);

    let moved = path.with_file_name("b.md");
    std::fs::rename(&path, &moved).unwrap();
    let outcomes = f.docs.handle_fs_events(&[Fixture::event(
        &moved,
        FsEventKind::Renamed { from: path.clone() },
    )]);
    assert_eq!(action_name(&outcomes[0].action), "renamed");
    assert_eq!(entry.path(), Some(canonical_path(&moved)));
    assert!(f.docs.find(&moved).is_some());
}

#[test]
fn saving_back_to_word_snapshots_first_and_round_trips_the_edit() {
    let f = fixture();
    let bytes = std::fs::read(fixture_file("docx/poi_heading123.docx")).unwrap();
    let path = f.write("report.docx", &bytes);
    let entry = f.docs.open(&path).unwrap();
    assert_eq!(entry.source(), Source::Converted(ConvertedFormat::Docx));
    assert!(entry.can_save_back());
    type_at_end(&entry, "\nTyped by the test.\n");
    assert_eq!(
        f.docs.save(&entry).unwrap_err().message_id(),
        "app-error-needs-save-as"
    );
    f.docs.save_back(&entry).unwrap();
    assert!(!entry.is_dirty());
    let history = f
        .store
        .borrow()
        .history_list(&canonical_path(&path))
        .unwrap();
    assert!(
        history
            .iter()
            .any(|snapshot| snapshot.reason == SnapshotReason::BeforeSaveBack)
    );
    let reloaded = load_file(&RealFs, &path, None).unwrap();
    assert!(
        reloaded.text.contains("Typed by the test."),
        "{}",
        reloaded.text
    );
    assert!(reloaded.text.starts_with("# First paragraph"));

    let doc = f.write(
        "old.doc",
        &std::fs::read(fixture_file("doc/simple-list.doc")).unwrap(),
    );
    let old = f.docs.open(&doc).unwrap();
    // Neither the import-only .doc nor a text file nor an untitled buffer can be written back.
    assert!(!old.can_save_back());
    let plain = f.docs.open(&f.write("plain.md", b"text\n")).unwrap();
    assert!(!plain.can_save_back());
    assert!(!f.docs.new_untitled().can_save_back());
    assert_eq!(
        f.docs.save_back(&old).unwrap_err().message_id(),
        "app-error-unsupported"
    );
    let target = f.tmp.path().join("notes").join("old.doc.docx");
    f.docs.save_as(&old, &target).unwrap();
    assert_eq!(old.source(), Source::Converted(ConvertedFormat::Docx));
}

#[test]
fn an_untitled_buffer_becomes_a_file_with_save_as() {
    let f = fixture();
    let i18n = Localizer::new(
        "en",
        &[(
            "en",
            "app-untitled = Untitled\napp-untitled-numbered = Untitled { $n }\n",
        )],
    );
    let first = f.docs.new_untitled();
    let second = f.docs.new_untitled();
    assert_eq!(first.title(&i18n), "Untitled");
    assert_eq!(second.title(&i18n), "Untitled 2");
    assert!(first.is_untitled() && !first.is_dirty());
    assert_eq!(
        f.docs.save(&first).unwrap_err().message_id(),
        "app-error-untitled"
    );
    assert!(first.is_pristine_untitled());
    // A restored buffer counts as unsaved even when it is empty; a file is no scratch buffer.
    assert!(
        !f.docs
            .restore_untitled("restored", "")
            .is_pristine_untitled()
    );
    let file = f.docs.open(&f.write("file.md", b"x\n")).unwrap();
    assert!(!file.is_pristine_untitled());
    type_at_end(&first, "# Draft\n");
    assert!(!first.is_pristine_untitled(), "it has text now");
    // Typing and undoing leaves an empty buffer that is not the one nobody touched.
    let scratch = f.docs.new_untitled();
    type_at_end(&scratch, "x");
    assert!(scratch.document().borrow_mut().undo().unwrap());
    assert!(scratch.document().borrow().buffer().is_empty());
    assert!(!scratch.is_pristine_untitled());
    let id = first.untitled_id().unwrap();
    f.store.borrow().untitled_put(&id, "# Draft\n", 5).unwrap();

    let target = f.tmp.path().join("notes").join("draft.md");
    f.docs.save_as(&first, &target).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"# Draft\n");
    assert!(!first.is_untitled() && !first.is_dirty());
    assert_eq!(first.title(&i18n), "draft");
    assert_eq!(f.store.borrow().untitled_get(&id).unwrap(), None);
    assert_eq!(
        f.docs.save_as(&second, &target).unwrap_err().message_id(),
        "app-error-already-open"
    );
    // The number 1 is free again now that the first buffer has a file.
    assert_eq!(f.docs.new_untitled().title(&i18n), "Untitled");
}

#[test]
fn a_read_only_file_blocks_saving_until_editing_is_allowed() {
    let f = fixture();
    let path = f.write("locked.md", b"locked\n");
    let mut permissions = std::fs::metadata(&path).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&path, permissions).unwrap();
    let entry = f.docs.open(&path).unwrap();
    assert!(entry.is_read_only());
    type_at_end(&entry, "edit\n");
    let error = f.docs.save(&entry).unwrap_err();
    assert_eq!(error.message_id(), "app-error-read-only");
    f.docs.allow_editing(&entry).unwrap();
    assert!(!entry.is_read_only());
    f.docs.save(&entry).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"locked\nedit\n");
}

#[test]
fn the_remembered_caret_is_restored_and_recents_are_recorded() {
    let f = fixture();
    let path = f.write("a.md", "héllo wörld\n".as_bytes());
    let view = ViewState {
        caret: 2,
        scroll_anchor: 0,
        scroll_delta: 0.0,
        folds: vec![],
    };
    f.store
        .borrow()
        .view_state_put(&canonical_path(&path), &view, 1)
        .unwrap();
    let entry = f.docs.open(&path).unwrap();
    // Byte 2 is inside "é": the caret moves to a character boundary.
    assert_eq!(
        entry.document().borrow().primary_selection(),
        Selection::caret(1)
    );
    assert_eq!(f.docs.view_state(&path).unwrap().caret, 2);
    let recent = f.store.borrow().recent_items(RecentKind::File).unwrap();
    assert_eq!(recent[0].path, canonical_path(&path));
}

#[test]
fn text_that_the_encoding_cannot_hold_is_not_written() {
    let f = fixture();
    let path = f.write("a.md", b"plain\n");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "日本語\n");
    entry.set_save_encoding(TextEncoding::from_label("windows-1252").unwrap(), true);
    let error = f.docs.save(&entry).unwrap_err();
    assert_eq!(error.message_id(), "app-error-encoding");
    assert_eq!(std::fs::read(&path).unwrap(), b"plain\n");
    entry.set_save_encoding(TextEncoding::Utf16Le, true);
    f.docs.save(&entry).unwrap();
    assert!(std::fs::read(&path).unwrap().starts_with(&[0xFF, 0xFE]));
    entry.set_save_line_ending(ssw_io::encoding::LineEnding::Crlf);
    assert!(entry.is_dirty());
}

#[test]
fn recovered_text_comes_back_as_unsaved_edits() {
    let f = fixture();
    let path = f.write("a.md", b"on disk\n");
    let doc = ssw_io::recovery::RecoveryDoc {
        id: "doc-1",
        kind: RecoveryKind::Dirty,
        original_path: Some(path.as_path()),
        display_name: "a.md",
        text: "recovered edits\n",
        format: TextFormat::default(),
    };
    f.docs.env().recovery.backup(&doc, 1).unwrap();
    let restored = f.docs.env().recovery.restore("doc-1").unwrap();
    let entry = f.docs.restore_recovered(restored);
    assert_eq!(entry.path(), Some(canonical_path(&path)));
    assert_eq!(entry.document().borrow().text(), "recovered edits\n");
    assert!(entry.is_dirty());
    assert_eq!(std::fs::read(&path).unwrap(), b"on disk\n");
    assert!(f.docs.env().recovery.list().unwrap().is_empty());

    let untitled = ssw_io::recovery::RecoveryDoc {
        id: "untitled-7",
        kind: RecoveryKind::Untitled,
        original_path: None,
        display_name: "Untitled",
        text: "scratch\n",
        format: TextFormat::default(),
    };
    f.docs.env().recovery.backup(&untitled, 2).unwrap();
    let restored = f.docs.env().recovery.restore("untitled-7").unwrap();
    let entry = f.docs.restore_recovered(restored);
    assert!(entry.is_untitled() && entry.is_dirty());
    // An id of its own: a tab of the session can have the one of the copy.
    assert_ne!(entry.untitled_id().as_deref(), Some("untitled-7"));
    assert!(f.docs.env().recovery.list().unwrap().is_empty());
}

#[test]
fn watch_folders_list_each_folder_of_an_open_file_once() {
    let f = fixture();
    let first = f.write("a.md", b"a\n");
    let second = f.write("b.md", b"b\n");
    f.docs.open(&first).unwrap();
    f.docs.open(&second).unwrap();
    let _untitled = f.docs.new_untitled();
    assert_eq!(f.docs.watch_folders().len(), 1);
}

#[test]
fn every_error_has_a_message_id_in_the_app_catalog() {
    let catalog = include_str!("../../../../assets/i18n/en/app.ftl");
    let errors = [
        DocError::Untitled,
        DocError::NeedsSaveAs,
        DocError::Unsupported("x"),
        DocError::AlreadyOpen(PathBuf::from("a")),
        DocError::Convert("x".to_owned()),
        DocError::Fs(FsError::NotFound(PathBuf::from("a"))),
        DocError::Load(LoadError::Fs(FsError::NotFound(PathBuf::from("a")))),
        DocError::Load(LoadError::Import(
            ssw_convert::import::ImportError::Encrypted,
        )),
        DocError::Load(LoadError::Import(
            ssw_convert::import::ImportError::Corrupt("x".to_owned()),
        )),
        DocError::Load(LoadError::Bundle(
            ssw_convert::textbundle::TextBundleError::MissingText,
        )),
        DocError::Load(LoadError::NotText(PathBuf::from("a"))),
        DocError::Load(LoadError::Unreachable(PathBuf::from("a"))),
        DocError::Save(SaveError::SharingViolation(PathBuf::from("a"))),
        DocError::Save(SaveError::DiskFull(PathBuf::from("a"))),
        DocError::Save(SaveError::AccessDenied(PathBuf::from("a"))),
        DocError::Save(SaveError::Fs(FsError::NotFound(PathBuf::from("a")))),
        DocError::Save(SaveError::TempKept {
            temp: PathBuf::from("a"),
            source: FsError::NotFound(PathBuf::from("a")),
        }),
    ];
    let missing: Vec<&str> = errors
        .iter()
        .map(DocError::message_id)
        .filter(|id| !catalog.contains(&format!("{id} =")))
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
    for kind in [
        ssw_convert::import::LossKind::MergedCells,
        ssw_convert::import::LossKind::CorruptParts,
        ssw_convert::import::LossKind::Comments,
    ] {
        assert!(catalog.contains(&format!("{} =", loss_message_id(kind))));
    }
}

/// A PNG that only has the signature and the header chunk start: enough for the exporters,
/// which read the size of an image from it.
fn png(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR".to_vec();
    bytes.extend_from_slice(&width.to_be_bytes());
    bytes.extend_from_slice(&height.to_be_bytes());
    bytes.extend_from_slice(&[8, 6, 0, 0, 0]);
    bytes
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(readonly);
    std::fs::set_permissions(path, permissions).unwrap();
}

#[test]
fn every_loss_kind_has_its_own_catalog_message() {
    use ssw_convert::import::LossKind as K;
    let catalog = include_str!("../../../../assets/i18n/en/app.ftl");
    let kinds = [
        K::MergedCells,
        K::HeadersFooters,
        K::Columns,
        K::TextBoxes,
        K::Comments,
        K::TrackedChanges,
        K::VectorShapes,
        K::UnsupportedEquations,
        K::UnsupportedImages,
        K::Alignment,
        K::Underline,
        K::FontsAndColors,
        K::SubSuperscript,
        K::NestedTables,
        K::MultiParagraphCells,
        K::Fields,
        K::HiddenText,
        K::SymbolFontCharacters,
        K::ListNumberingStyle,
        K::SectionBreaks,
        K::CorruptParts,
    ];
    let ids: std::collections::BTreeSet<&str> = kinds.into_iter().map(loss_message_id).collect();
    assert_eq!(ids.len(), kinds.len(), "one message per kind");
    let missing: Vec<&&str> = ids
        .iter()
        .filter(|id| !catalog.contains(&format!("{id} =")))
        .collect();
    assert!(missing.is_empty(), "{missing:?}");
}

#[test]
fn save_as_converts_by_extension_and_later_saves_follow_the_new_source() {
    let f = fixture();
    let notes = f.tmp.path().join("notes");
    let picture = png(3, 2);
    std::fs::write(notes.join("pic.png"), &picture).unwrap();
    std::fs::write(notes.join("readme.txt"), "text").unwrap();
    let markdown = "# Title\n\n![pic](pic.png)\n\n![gone](missing.png)\n\n![web](https://example.com/a.png)\n\n![doc](readme.txt)\n\nInline $x^2$ here.\n";
    let open = |name: &str| f.docs.open(&f.write(name, markdown.as_bytes())).unwrap();

    // Word: the picture next to the document is embedded, the others stay text.
    let entry = open("word.md");
    f.docs.save_as(&entry, &notes.join("out.docx")).unwrap();
    assert_eq!(entry.source(), Source::Converted(ConvertedFormat::Docx));
    assert!(entry.can_save_back());
    let docx = load_file(&RealFs, &notes.join("out.docx"), None).unwrap();
    assert!(docx.text.contains("Title"), "{}", docx.text);
    assert_eq!(docx.assets.len(), 1);
    assert_eq!(docx.assets[0].bytes, picture);

    let entry = open("open.md");
    f.docs.save_as(&entry, &notes.join("out.odt")).unwrap();
    assert_eq!(entry.source(), Source::Converted(ConvertedFormat::Odt));
    let odt = load_file(&RealFs, &notes.join("out.odt"), None).unwrap();
    assert!(odt.text.contains("Title"), "{}", odt.text);

    let entry = open("rich.md");
    f.docs.save_as(&entry, &notes.join("out.rtf")).unwrap();
    assert_eq!(entry.source(), Source::Converted(ConvertedFormat::Rtf));
    let rtf = std::fs::read_to_string(notes.join("out.rtf")).unwrap();
    assert!(rtf.starts_with("{\\rtf"), "{rtf}");
    assert!(rtf.contains("pngblip"), "{rtf}");

    let error = f
        .docs
        .save_as(&open("old.md"), &notes.join("x.doc"))
        .unwrap_err();
    assert_eq!(error.message_id(), "app-error-unsupported");

    // TextPack: later plain saves rewrite the archive.
    let entry = open("pack.md");
    f.docs.save_as(&entry, &notes.join("out.textpack")).unwrap();
    assert_eq!(entry.source(), Source::TextPack);
    type_at_end(&entry, "more\n");
    f.docs.save(&entry).unwrap();
    let pack = load_file(&RealFs, &notes.join("out.textpack"), None).unwrap();
    assert_eq!(pack.text, format!("{markdown}more\n"));

    // TextBundle: later saves rewrite the text file inside the folder.
    let entry = open("bundle.md");
    let bundle = notes.join("out.textbundle");
    f.docs.save_as(&entry, &bundle).unwrap();
    assert_eq!(
        entry.source(),
        Source::TextBundle {
            text_file: "text.markdown".to_owned()
        }
    );
    assert_eq!(entry.path(), Some(canonical_path(&bundle)));
    type_at_end(&entry, "more\n");
    f.docs.save(&entry).unwrap();
    assert_eq!(
        std::fs::read_to_string(bundle.join("text.markdown")).unwrap(),
        format!("{markdown}more\n")
    );

    // Folders of bundles are not watched; the folder of a file is.
    let only = fixture();
    let lone = only.tmp.path().join("notes").join("only.textbundle");
    ssw_convert::textbundle::write_dir(&lone, "# B\n", &[]).unwrap();
    only.docs.open(&lone).unwrap();
    assert!(only.docs.watch_folders().is_empty());
}

#[test]
fn save_as_text_writes_extracted_pictures_beside_it_and_never_outside_its_folder() {
    let f = fixture();
    let notes = f.tmp.path().join("notes");
    let bytes = std::fs::read(fixture_file("docx/mammoth_tiny-picture.docx")).unwrap();
    let entry = f.docs.open(&f.write("tiny.docx", &bytes)).unwrap();
    for (relative_path, byte) in [("../escape.png", 1), ("deep/er/x.png", 2)] {
        entry.state.borrow_mut().assets.push(Asset {
            relative_path: relative_path.to_owned(),
            bytes: vec![byte],
        });
    }
    f.docs.save_as(&entry, &notes.join("tiny.md")).unwrap();
    assert_eq!(entry.source(), Source::Text);
    assert!(notes.join("tiny_assets").join("image-1.png").is_file());
    assert_eq!(
        std::fs::read(notes.join("deep").join("er").join("x.png")).unwrap(),
        [2]
    );
    assert!(!f.tmp.path().join("escape.png").exists());
    assert_eq!(
        std::fs::read(notes.join("_").join("escape.png")).unwrap(),
        [1]
    );

    // A TextPack keeps its pictures when it is saved under another name.
    let picture = Asset {
        relative_path: "assets/pic.png".to_owned(),
        bytes: vec![7, 7],
    };
    let packed =
        ssw_convert::textbundle::write_pack("# Pack\n", std::slice::from_ref(&picture)).unwrap();
    let pack = f.docs.open(&f.write("with.textpack", &packed)).unwrap();
    f.docs.save_as(&pack, &notes.join("copy.textpack")).unwrap();
    assert_eq!(pack.source(), Source::TextPack);
    let copy = load_file(&RealFs, &notes.join("copy.textpack"), None).unwrap();
    assert_eq!(copy.assets, [picture]);
}

/// The `info.json` of [`foreign_pack`].
const FOREIGN_INFO: &str = r#"{"version":2,"com.example.app":{"id":7}}"#;

/// A TextPack with the data and a file of another application.
fn foreign_pack() -> Vec<u8> {
    let mut pack = PackageWriter::new();
    pack.add("info.json", FOREIGN_INFO);
    pack.add("text.md", "old\n");
    pack.add("notes/extra.txt", "extra");
    pack.finish().unwrap()
}

/// The content of the file `name` in the pack at `path`.
fn packed_file(path: &Path, name: &str) -> Option<String> {
    let bytes = std::fs::read(path).unwrap();
    let content = Package::open(&bytes).unwrap().read_part(name).unwrap();
    content.map(|content| String::from_utf8(content).unwrap())
}

#[test]
fn a_saved_textpack_keeps_what_other_applications_put_into_it() {
    let f = fixture();
    let path = f.write("foreign.textpack", &foreign_pack());
    let copy = path.with_file_name("copy.textpack");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "more\n");
    f.docs.save(&entry).unwrap();
    f.docs.save_as(&entry, &copy).unwrap();
    for pack in [&path, &copy] {
        let shown = pack.display();
        for (name, content) in [
            ("info.json", Some(FOREIGN_INFO)),
            ("notes/extra.txt", Some("extra")),
            ("text.md", Some("old\nmore\n")),
            ("text.markdown", None),
        ] {
            let packed = packed_file(pack, name);
            assert_eq!(packed.as_deref(), content, "{name} in {shown}");
        }
    }
}

#[test]
fn a_textpack_is_built_anew_when_its_file_is_gone_but_never_because_it_is_locked() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let packed = foreign_pack();
    let path = f.write("foreign.textpack", &packed);
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "more\n");
    fault.fail(FsOp::Read, FsFailure::AccessDenied, 1);
    let error = f.docs.save(&entry).unwrap_err();
    assert_eq!(error.message_id(), "app-error-access-denied");
    assert_eq!(std::fs::read(&path).unwrap(), packed);
    assert!(entry.is_dirty());
    // Another program lets go of the file while the save waits.
    fault.fail(FsOp::Read, FsFailure::SharingViolation, 1);
    f.docs.save(&entry).unwrap();
    let info = packed_file(&path, "info.json");
    assert_eq!(info.as_deref(), Some(FOREIGN_INFO));

    std::fs::remove_file(&path).unwrap();
    f.docs.save(&entry).unwrap();
    let text = packed_file(&path, "text.markdown");
    assert_eq!(text.as_deref(), Some("old\nmore\n"));

    // Something that is no pack took its place, and the user saves over it.
    type_at_end(&entry, "again\n");
    std::fs::write(&path, b"no pack").unwrap();
    let action = f.docs.check_before_write(&entry).unwrap();
    assert_eq!(action_name(&action), "conflict");
    f.docs.save(&entry).unwrap();
    let text = packed_file(&path, "text.markdown");
    assert_eq!(text.as_deref(), Some("old\nmore\nagain\n"));

    // So does "Save as" when the name of the file has another case by now.
    let upper = path.with_file_name("FOREIGN.TEXTPACK");
    std::fs::rename(&path, &upper).unwrap();
    std::fs::write(&upper, b"no pack").unwrap();
    assert_eq!(canonical_path(&path), upper);
    f.docs.save_as(&entry, &path).unwrap();
    let text = packed_file(&upper, "text.markdown");
    assert_eq!(text.as_deref(), Some("old\nmore\nagain\n"));
}

#[test]
fn save_as_of_a_textpack_never_drops_the_files_of_other_applications_without_an_error() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let path = f.write("foreign.textpack", &foreign_pack());
    let copy = path.with_file_name("copy.textpack");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "more\n");

    fault.fail(FsOp::Read, FsFailure::AccessDenied, 1);
    let error = f.docs.save_as(&entry, &copy).unwrap_err();
    assert_eq!(error.message_id(), "app-error-access-denied");
    // Another program is still writing the pack: half of it cannot be updated.
    let packed = foreign_pack();
    std::fs::write(&path, &packed[..packed.len() / 2]).unwrap();
    let error = f.docs.save_as(&entry, &copy).unwrap_err();
    assert_eq!(error.message_id(), "app-error-conversion");
    assert!(!copy.exists());
    assert_eq!(entry.path(), Some(path.clone()));
    assert!(entry.is_dirty());

    // It is complete, and the other program lets go of it while the save waits.
    std::fs::write(&path, &packed).unwrap();
    fault.fail(FsOp::Read, FsFailure::SharingViolation, 1);
    f.docs.save_as(&entry, &copy).unwrap();
    let extra = packed_file(&copy, "notes/extra.txt");
    assert_eq!(extra.as_deref(), Some("extra"));
    let text = packed_file(&copy, "text.md");
    assert_eq!(text.as_deref(), Some("old\nmore\n"));

    // A pack that is gone does not keep its text from being saved.
    std::fs::remove_file(&copy).unwrap();
    let rescued = path.with_file_name("rescued.textpack");
    f.docs.save_as(&entry, &rescued).unwrap();
    let text = packed_file(&rescued, "text.markdown");
    assert_eq!(text.as_deref(), Some("old\nmore\n"));

    // Neither does one on a share that is away.
    let away = entry.path().unwrap();
    fault.fail_for_path(FsOp::Read, &away, FsFailure::AccessDenied, 1);
    fault.fail_for_path(FsOp::Metadata, &away, FsFailure::AccessDenied, 1);
    let local = path.with_file_name("local.textpack");
    f.docs.save_as(&entry, &local).unwrap();
    let text = packed_file(&local, "text.markdown");
    assert_eq!(text.as_deref(), Some("old\nmore\n"));
}

/// The pictures inside the word-processor file at `path`.
fn embedded(path: &Path) -> Vec<Vec<u8>> {
    let loaded = load_file(&RealFs, path, None).unwrap();
    loaded.assets.into_iter().map(|asset| asset.bytes).collect()
}

#[test]
fn a_word_copy_in_another_folder_keeps_the_pictures_of_the_document_also_when_saved_back() {
    let f = fixture();
    let copies = f.tmp.path().join("copies");
    std::fs::create_dir(&copies).unwrap();
    let picture = png(3, 2);
    std::fs::write(f.tmp.path().join("notes").join("pic.png"), &picture).unwrap();
    let entry = f.docs.open(&f.write("a.md", b"![pic](pic.png)\n")).unwrap();
    for name in ["first.docx", "second.docx"] {
        let target = copies.join(name);
        f.docs.save_as(&entry, &target).unwrap();
        assert_eq!(embedded(&target), std::slice::from_ref(&picture), "{name}");
        type_at_end(&entry, "more\n");
        f.docs.save_back(&entry).unwrap();
        assert_eq!(
            embedded(&target),
            std::slice::from_ref(&picture),
            "{name} saved back"
        );
    }

    // A new document has no folder yet: its pictures are beside the file it is saved as.
    std::fs::write(copies.join("near.png"), &picture).unwrap();
    let scratch = f.docs.new_untitled();
    type_at_end(&scratch, "![near](near.png)\n");
    let target = copies.join("scratch.docx");
    f.docs.save_as(&scratch, &target).unwrap();
    assert_eq!(embedded(&target), [picture]);

    // The pictures the importer extracted go along as well.
    let word = f.write("tiny.docx", &tiny_picture_docx());
    let entry = f.docs.open(&word).unwrap();
    let target = copies.join("tiny copy.docx");
    f.docs.save_as(&entry, &target).unwrap();
    type_at_end(&entry, "more\n");
    f.docs.save_back(&entry).unwrap();
    assert_eq!(embedded(&target), embedded(&word));

    // Text read again from the file has the pictures of the file.
    f.docs.reload(&entry).unwrap();
    f.docs.save_back(&entry).unwrap();
    assert_eq!(embedded(&target), embedded(&word));
}

#[test]
fn the_pictures_of_a_bundle_go_along_when_it_is_saved_in_another_format() {
    let f = fixture();
    let copies = f.tmp.path().join("copies");
    std::fs::create_dir(&copies).unwrap();
    let picture = Asset {
        relative_path: "assets/pic.png".to_owned(),
        bytes: png(3, 2),
    };
    let bundle = f.tmp.path().join("notes").join("b.textbundle");
    let text = "![pic](assets/pic.png)\n";
    ssw_convert::textbundle::write_dir(&bundle, text, std::slice::from_ref(&picture)).unwrap();
    let save_as = |from: &Path, name: &str| {
        let entry = f.docs.open(from).unwrap();
        let target = copies.join(name);
        f.docs.save_as(&entry, &target).unwrap();
        f.docs.release(&entry);
        target
    };

    let docx = save_as(&bundle, "b.docx");
    assert_eq!(embedded(&docx), std::slice::from_ref(&picture.bytes));
    let pack = save_as(&bundle, "b.textpack");
    assert_eq!(embedded(&pack), std::slice::from_ref(&picture.bytes));
    save_as(&bundle, "b.md");
    let beside = copies.join("assets").join("pic.png");
    assert_eq!(std::fs::read(&beside).unwrap(), picture.bytes);

    // Its picture is there already: it is used as it is.
    set_readonly(&beside, true);
    let again = save_as(&bundle, "again.md");
    set_readonly(&beside, false);
    assert_eq!(std::fs::read_to_string(&again).unwrap(), text);

    // A picture of another document that has the same name is neither replaced nor shown.
    std::fs::write(&beside, b"of another document").unwrap();
    for (source, name) in [(&bundle, "from bundle.md"), (&pack, "from pack.md")] {
        let saved = save_as(source, name);
        assert_eq!(
            std::fs::read_to_string(&saved).unwrap(),
            "![pic](assets-2/pic.png)\n",
            "{name}"
        );
    }
    assert_eq!(std::fs::read(&beside).unwrap(), b"of another document");
    let own = copies.join("assets-2").join("pic.png");
    assert_eq!(std::fs::read(&own).unwrap(), picture.bytes);
    assert!(!copies.join("assets-3").exists(), "both use the same copy");

    // The text of a bundle that was deleted meanwhile is saved without them.
    let entry = f.docs.open(&bundle).unwrap();
    std::fs::remove_dir_all(&bundle).unwrap();
    let target = copies.join("rescued.md");
    f.docs.save_as(&entry, &target).unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
}

#[test]
fn a_bundle_is_saved_without_its_pictures_only_when_it_is_no_bundle_any_more() {
    use std::os::windows::fs::OpenOptionsExt;
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let notes = f.tmp.path().join("notes");
    let bundle = notes.join("b.textbundle");
    let text = "![pic](assets/pic.png)\n";
    let picture = Asset {
        relative_path: "assets/pic.png".to_owned(),
        bytes: png(3, 2),
    };
    ssw_convert::textbundle::write_dir(&bundle, text, &[picture]).unwrap();
    let entry = f.docs.open(&bundle).unwrap();
    let target = notes.join("b.md");

    // Another program holds the picture.
    let held = std::fs::OpenOptions::new()
        .read(true)
        .share_mode(0)
        .open(bundle.join("assets").join("pic.png"))
        .unwrap();
    let error = f.docs.save_as(&entry, &target).unwrap_err();
    drop(held);
    assert_eq!(error.message_id(), "app-error-conversion");
    assert!(!target.exists());
    assert_eq!(entry.path(), Some(canonical_path(&bundle)));

    // Without its text file the folder is no bundle: the text is rescued.
    std::fs::remove_file(bundle.join("text.markdown")).unwrap();
    f.docs.save_as(&entry, &target).unwrap();
    assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
    assert!(!notes.join("assets").exists());

    // So is that of a bundle on a share that is away: asking for it fails, not with "not found".
    ssw_convert::textbundle::write_dir(&bundle, text, &[]).unwrap();
    let entry = f.docs.open(&bundle).unwrap();
    std::fs::remove_dir_all(&bundle).unwrap();
    let away = entry.path().unwrap();
    fault.fail_for_path(FsOp::Metadata, &away, FsFailure::AccessDenied, 1);
    let local = notes.join("local.md");
    f.docs.save_as(&entry, &local).unwrap();
    assert_eq!(std::fs::read_to_string(&local).unwrap(), text);

    // And that of a bundle whose place a file has taken.
    ssw_convert::textbundle::write_dir(&bundle, text, &[]).unwrap();
    let entry = f.docs.open(&bundle).unwrap();
    std::fs::remove_dir_all(&bundle).unwrap();
    std::fs::write(&bundle, "a file").unwrap();
    let beside = notes.join("beside.md");
    f.docs.save_as(&entry, &beside).unwrap();
    assert_eq!(std::fs::read_to_string(&beside).unwrap(), text);
}

#[test]
fn pictures_of_an_import_never_replace_those_of_another_document() {
    let f = fixture();
    let word = f.write("tiny.docx", &tiny_picture_docx());
    let picture = embedded(&word).remove(0);
    let folder = canonical_path(f.tmp.path()).join("other");
    let theirs = folder.join("tiny_assets").join("image-1.png");
    std::fs::create_dir_all(theirs.parent().unwrap()).unwrap();
    // As long as the picture: only the content tells them apart.
    let foreign = vec![0_u8; picture.len()];
    std::fs::write(&theirs, &foreign).unwrap();
    let target = folder.join("tiny.md");

    // The second import finds its picture where the first one put it.
    for round in 1..=2 {
        let entry = f.docs.open(&word).unwrap();
        let before = entry.document().borrow().text();
        let after = before.replace("tiny_assets/", "tiny_assets-2/");
        assert_ne!(before, after);
        f.docs.save_as(&entry, &target).unwrap();
        assert_eq!(std::fs::read(&theirs).unwrap(), foreign, "round {round}");
        let own = folder.join("tiny_assets-2").join("image-1.png");
        assert_eq!(std::fs::read(&own).unwrap(), picture, "round {round}");
        assert!(!folder.join("tiny_assets-3").exists(), "round {round}");

        // The file and the open document are the same text.
        assert_eq!(std::fs::read_to_string(&target).unwrap(), after);
        assert_eq!(entry.document().borrow().text(), after);
        assert!(!entry.is_dirty());
        assert!(f.docs.check_external(&entry).is_none(), "an own write");
        // The new destinations are one step that can be undone.
        assert!(entry.document().borrow_mut().undo().unwrap());
        assert_eq!(entry.document().borrow().text(), before);
        assert!(entry.is_dirty());
        assert!(!entry.document().borrow_mut().undo().unwrap());
        f.docs.release(&entry);
    }
}

#[test]
fn every_way_to_name_a_picture_follows_it_to_another_folder() {
    let f = fixture();
    let copies = f.tmp.path().join("copies");
    std::fs::create_dir_all(copies.join("assets")).unwrap();
    std::fs::write(copies.join("assets").join("pic.png"), b"theirs").unwrap();
    let asset = |name: &str| Asset {
        relative_path: format!("assets/{name}"),
        bytes: png(3, 2),
    };
    // No picture is called like the one in the folder "other", and the web has its own.
    let unrelated = "![c](other/pic.png) <img src=\"other/pic.png\"> \
                     <img src=\"https://example.com/assets/pic.png\"> ![d][gone]";
    let text = format!(
        "![a](Assets/pic.png \"title\")\n\n\
         ![b][ref] [file](./assets/pic.png#top) <img src='assets\\pic.png'>\n\n\
         A bare <img src=assets/pic.png width=9>\n\n\
         <img width=\"9\" src=\"assets/it's%2050%25%20%231.png\">\n\n\
         {unrelated}\n\n\
         [ref]: <assets/it's 50%25 %231.png>\n[gone]: pic.png\n"
    );
    let bundle = f.tmp.path().join("notes").join("b.textbundle");
    let assets = [asset("it's 50% #1.png"), asset("pic.png")];
    ssw_convert::textbundle::write_dir(&bundle, &text, &assets).unwrap();
    let entry = f.docs.open(&bundle).unwrap();
    let target = copies.join("b.md");
    f.docs.save_as(&entry, &target).unwrap();
    assert_eq!(
        std::fs::read_to_string(&target).unwrap(),
        format!(
            "![a](assets-2/pic.png \"title\")\n\n\
             ![b][ref] [file](assets-2/pic.png#top) <img src='assets-2/pic.png'>\n\n\
             A bare <img src=assets-2/pic.png width=9>\n\n\
             <img width=\"9\" src=\"assets-2/it%27s%2050%25%20%231.png\">\n\n\
             {unrelated}\n\n\
             [ref]: <assets-2/it%27s%2050%25%20%231.png>\n[gone]: pic.png\n"
        )
    );
    for name in ["it's 50% #1.png", "pic.png"] {
        let written = copies.join("assets-2").join(name);
        assert_eq!(std::fs::read(&written).unwrap(), png(3, 2), "{name}");
    }
}

#[test]
fn pictures_with_names_that_windows_cannot_store_get_names_that_it_can() {
    let f = fixture();
    // A pack made on a Mac. Every picture has a content of its own.
    let names = [
        "What?.png",
        "What*.png",
        "CON.png",
        "end.",
        "a.png",
        "A.png",
    ];
    let assets: Vec<Asset> = names
        .iter()
        .zip(1_u8..)
        .map(|(name, byte)| Asset {
            relative_path: format!("assets/{name}"),
            bytes: vec![byte],
        })
        .collect();
    let text = "![](assets/What?.png) ![](./assets/What*.png) ![](assets/CON.png)\n\n\
                ![](assets/a.png) ![](assets/A.png) <img src=assets/end.>\n";
    let packed = ssw_convert::textbundle::write_pack(text, &assets).unwrap();
    let source = f.write("mac.textpack", &packed);
    for (name, folder) in [
        ("mac.md", "assets"),
        ("mac.textbundle", r"mac.textbundle\assets"),
    ] {
        let entry = f.docs.open(&source).unwrap();
        f.docs
            .save_as(&entry, &source.with_file_name(name))
            .unwrap();
        assert_eq!(
            entry.document().borrow().text(),
            "![](assets/What_-2.png) ![](assets/What_.png) ![](assets/_CON.png)\n\n\
             ![](assets/a-2.png) ![](assets/A.png) <img src=assets/end>\n",
            "{name}"
        );
        for (stored, byte) in [
            ("What_-2.png", 1),
            ("What_.png", 2),
            ("_CON.png", 3),
            ("end", 4),
            ("a-2.png", 5),
            ("A.png", 6),
        ] {
            let stored = source.with_file_name(folder).join(stored);
            let shown = stored.display();
            assert_eq!(std::fs::read(&stored).unwrap(), [byte], "{shown}");
        }
        f.docs.release(&entry);
    }
}

#[test]
fn save_back_refuses_buffers_and_files_that_cannot_be_replaced() {
    let f = fixture();
    let error = f.docs.save_back(&f.docs.new_untitled()).unwrap_err();
    assert_eq!(error.message_id(), "app-error-untitled");
    let bytes = std::fs::read(fixture_file("docx/mammoth_tiny-picture.docx")).unwrap();
    let path = f.write("locked.docx", &bytes);
    let entry = f.docs.open(&path).unwrap();
    // The picture the importer extracted is embedded again.
    f.docs.save_back(&entry).unwrap();
    assert_eq!(load_file(&RealFs, &path, None).unwrap().assets.len(), 1);
    type_at_end(&entry, "more\n");
    set_readonly(&path, true);
    let error = f.docs.save_back(&entry).unwrap_err();
    set_readonly(&path, false);
    assert_eq!(error.message_id(), "app-error-read-only");
    assert!(entry.is_dirty());
}

#[test]
fn untitled_buffers_have_no_file_to_reload_compare_rebind_or_make_editable() {
    let f = fixture();
    let scratch = f.docs.new_untitled();
    let ids = [
        f.docs.reload(&scratch).unwrap_err().message_id(),
        f.docs.external_text(&scratch).unwrap_err().message_id(),
        f.docs
            .resolve_conflict(&scratch, Resolution::KeepMine)
            .unwrap_err()
            .message_id(),
        f.docs
            .rebind_path(&scratch, Path::new("x.md"))
            .unwrap_err()
            .message_id(),
        f.docs.allow_editing(&scratch).unwrap_err().message_id(),
    ];
    assert_eq!(ids, ["app-error-untitled"; 5]);
    assert!(f.docs.check_external(&scratch).is_none());
    assert!(
        f.docs
            .snapshot(&scratch, SnapshotReason::Periodic)
            .unwrap()
            .is_none()
    );
    let view = ViewState {
        caret: 0,
        scroll_anchor: 0,
        scroll_delta: 0.0,
        folds: vec![],
    };
    f.docs.remember_view(&scratch, &view).unwrap();
    assert!(f.docs.view_state(Path::new("never-opened.md")).is_none());
}

#[test]
fn recovered_text_of_a_vanished_file_becomes_an_untitled_buffer() {
    let f = fixture();
    let gone = f.tmp.path().join("notes").join("gone.md");
    let doc = ssw_io::recovery::RecoveryDoc {
        id: "doc-9",
        kind: RecoveryKind::Dirty,
        original_path: Some(gone.as_path()),
        display_name: "gone.md",
        text: "what was typ\u{E9}d\n",
        format: TextFormat {
            encoding: TextEncoding::from_label("windows-1252").unwrap(),
            line_ending: LineEnding::Crlf,
            ..TextFormat::default()
        },
    };
    f.docs.env().recovery.backup(&doc, 1).unwrap();
    let restored = f.docs.env().recovery.restore("doc-9").unwrap();
    let entry = f.docs.restore_recovered(restored);
    assert!(entry.is_untitled() && entry.is_dirty());
    assert_eq!(entry.document().borrow().text(), "what was typ\u{E9}d\n");
    // Its encoding and line endings are those of the lost file.
    f.docs.save_as(&entry, &gone).unwrap();
    assert_eq!(std::fs::read(&gone).unwrap(), b"what was typ\xE9d\r\n");
}

#[test]
fn debug_output_names_its_parts() {
    let f = fixture();
    let env = format!("{:?}", f.docs.env());
    assert!(env.starts_with("DocEnv {"), "{env}");
    assert!(env.contains("tld: None"), "{env}");
    let watches = FolderWatches::new(Arc::new(crate::workers::DeferredWaker::new()), false);
    assert_eq!(format!("{watches:?}"), "FolderWatches { folders: [], .. }");
}

#[test]
fn a_recent_list_the_database_refuses_does_not_fail_the_open() {
    let f = fixture();
    let path = f.write("a.md", b"one\n");
    rusqlite::Connection::open(f.tmp.path().join("state").join("state.db"))
        .unwrap()
        .execute_batch("DROP TABLE recent_items")
        .unwrap();
    let entry = f.docs.open(&path).unwrap();
    assert_eq!(entry.document().borrow().text(), "one\n");
    assert_eq!(f.docs.all().len(), 1);
    // The file is tracked like any other: another program's change reloads it.
    std::fs::write(&path, b"two, longer\n").unwrap();
    let outcomes = f
        .docs
        .handle_fs_events(&[Fixture::event(&path, FsEventKind::Modified)]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(action_name(&outcomes[0].action), "reloaded");
    assert_eq!(entry.document().borrow().text(), "two, longer\n");
}

/// A file name with half of a surrogate pair (a name cut in an emoji): NTFS takes any UTF-16
/// units.
fn cut_name() -> std::ffi::OsString {
    use std::os::windows::ffi::OsStringExt;
    let mut units: Vec<u16> = "cut ".encode_utf16().collect();
    units.push(0xD83D);
    units.extend(".md".encode_utf16());
    std::ffi::OsString::from_wide(&units)
}

#[test]
fn save_as_under_a_name_that_is_not_valid_unicode_succeeds() {
    let f = fixture();
    let target = f.tmp.path().join("notes").join(cut_name());
    let entry = f.docs.new_untitled();
    type_at_end(&entry, "text\n");
    entry.set_language_choice(Some(Language::Rust));
    let saved = f.docs.save_as(&entry, &target).unwrap();
    assert_eq!(std::fs::read(&target).unwrap(), b"text\n");
    assert_eq!(entry.path(), Some(saved.path));
    assert!(!entry.is_untitled() && !entry.is_dirty());
}

#[test]
fn a_file_whose_name_is_not_valid_unicode_opens() {
    let f = fixture();
    let path = f.tmp.path().join("notes").join(cut_name());
    std::fs::write(&path, b"text\n").unwrap();
    let entry = f.docs.open(&path).unwrap();
    assert_eq!(entry.document().borrow().text(), "text\n");
    assert!(Rc::ptr_eq(&f.docs.find(&path).unwrap(), &entry));
}

/// The paths of the recent files, newest first.
fn recent_files(f: &Fixture) -> Vec<PathBuf> {
    let items = f.store.borrow().recent_items(RecentKind::File).unwrap();
    items.into_iter().map(|item| item.path).collect()
}

#[test]
fn a_file_that_no_longer_exists_is_taken_off_the_recent_list_when_it_fails_to_open() {
    let f = fixture();
    let kept = f.write("kept.md", b"kept\n");
    let gone = f.write("gone.md", b"gone\n");
    for path in [&gone, &kept] {
        let entry = f.docs.open(path).unwrap();
        f.docs.release(&entry);
    }
    assert_eq!(recent_files(&f), [kept.clone(), gone.clone()]);

    std::fs::remove_file(&gone).unwrap();
    let error = f.docs.open(&gone).unwrap_err();
    assert_eq!(error.message_id(), "app-error-not-found");
    assert!(error.is_missing_file());
    assert_eq!(recent_files(&f), [kept]);
}

#[test]
fn the_recent_list_names_a_renamed_file_by_its_new_path() {
    let f = fixture();
    let path = f.write("a.md", b"a\n");
    let other = f.write("other.md", b"other\n");
    let entry = f.docs.open(&path).unwrap();
    f.docs.open(&other).unwrap();
    let moved = path.with_file_name("b.md");
    std::fs::rename(&path, &moved).unwrap();
    f.docs.rebind_path(&entry, &moved).unwrap();
    assert_eq!(recent_files(&f), [moved.clone(), other.clone()]);

    // An entry the user removed does not come back.
    let store = &f.store;
    store
        .borrow()
        .recent_remove(RecentKind::File, &moved)
        .unwrap();
    std::fs::rename(&moved, &path).unwrap();
    f.docs.rebind_path(&entry, &path).unwrap();
    assert_eq!(recent_files(&f), [other]);
}

#[test]
fn a_file_that_fails_to_open_for_another_reason_stays_on_the_recent_list() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let path = f.write("a.md", b"one\n");
    let entry = f.docs.open(&path).unwrap();
    f.docs.release(&entry);

    fault.fail(FsOp::Read, FsFailure::AccessDenied, 1);
    let error = f.docs.open(&path).unwrap_err();
    assert_eq!(error.message_id(), "app-error-file");
    assert_eq!(recent_files(&f), std::slice::from_ref(&path));

    // An unplugged drive answers like a deleted folder, for the file and for its root.
    let gone = FsFailure::Code(ssw_io::fs::win32::PATH_NOT_FOUND);
    let root = path.ancestors().last().unwrap();
    fault.fail_for_path(FsOp::Metadata, &path, gone, 1);
    fault.fail_for_path(FsOp::Metadata, root, gone, 1);
    let error = f.docs.open(&path).unwrap_err();
    assert_eq!(error.message_id(), "app-error-unreachable");
    assert!(!error.is_missing_file());
    assert_eq!(recent_files(&f), [path]);
}

#[test]
fn a_rename_the_history_cannot_follow_still_rebinds_the_document() {
    let f = fixture();
    let path = f.write("a.md", b"text\n");
    let entry = f.docs.open(&path).unwrap();
    rusqlite::Connection::open(f.tmp.path().join("state").join("state.db"))
        .unwrap()
        .execute_batch("DROP TABLE history_snapshots")
        .unwrap();
    let moved = path.with_file_name("b.md");
    std::fs::rename(&path, &moved).unwrap();
    let outcomes = f.docs.handle_fs_events(&[Fixture::event(
        &moved,
        FsEventKind::Renamed { from: path.clone() },
    )]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(action_name(&outcomes[0].action), "reload failed");
    let action = format!("{:?}", outcomes[0].action);
    assert!(
        action.contains("no such table: history_snapshots"),
        "{action}"
    );
    assert_eq!(entry.path(), Some(canonical_path(&moved)));
}

fn tiny_picture_docx() -> Vec<u8> {
    std::fs::read(fixture_file("docx/mammoth_tiny-picture.docx")).unwrap()
}

#[test]
fn a_file_that_cannot_be_read_after_it_changed_reports_a_failed_reload_and_is_retried() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let path = f.write("a.md", b"base\n");
    let entry = f.docs.open(&path).unwrap();
    std::fs::write(&path, b"changed and longer\n").unwrap();
    fault.fail(FsOp::Read, FsFailure::SharingViolation, 1);
    let outcomes = f
        .docs
        .handle_fs_events(&[Fixture::event(&path, FsEventKind::Modified)]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(action_name(&outcomes[0].action), "reload failed");
    let action = format!("{:?}", outcomes[0].action);
    assert!(action.contains("SharingViolation"), "{action}");
    assert_eq!(entry.document().borrow().text(), "base\n");
    // The next look at the file finds it readable.
    let outcome = f.docs.check_external(&entry).unwrap();
    assert_eq!(action_name(&outcome.action), "reloaded");
    assert_eq!(entry.document().borrow().text(), "changed and longer\n");
}

#[test]
fn a_file_that_is_back_as_it_was_ends_the_deletion_and_the_conflict() {
    let f = fixture();
    let path = f.write("a.md", b"base\n");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "mine\n");
    let one = |events: &[FsEvent]| -> &'static str {
        let outcomes = f.docs.handle_fs_events(events);
        assert_eq!(outcomes.len(), 1);
        assert!(Rc::ptr_eq(&outcomes[0].entry, &entry));
        action_name(&outcomes[0].action)
    };

    // Another program deletes the file and puts it back (a branch switch, a stash).
    std::fs::remove_file(&path).unwrap();
    let event = |kind| [Fixture::event(&path, kind)];
    assert_eq!(one(&event(FsEventKind::Removed)), "deleted");
    std::fs::write(&path, b"base\n").unwrap();
    assert_eq!(one(&event(FsEventKind::Created)), "restored");
    assert_eq!(entry.external(), ExternalState::InSync);
    assert_eq!(entry.document().borrow().text(), "base\nmine\n");
    assert!(entry.is_dirty());

    // It changes the file and takes the change back.
    std::fs::write(&path, b"theirs, longer\n").unwrap();
    assert_eq!(one(&event(FsEventKind::Modified)), "conflict");
    std::fs::write(&path, b"base\n").unwrap();
    let elsewhere = path.with_file_name("other.md");
    let unrelated = [Fixture::event(&elsewhere, FsEventKind::Modified)];
    assert!(f.docs.handle_fs_events(&unrelated).is_empty());
    assert_eq!(entry.external(), ExternalState::Conflict);
    let rescan = Fixture::event(path.parent().unwrap(), FsEventKind::Rescan);
    assert_eq!(one(&[rescan]), "restored");
    assert_eq!(entry.external(), ExternalState::InSync);
    // The next save writes the edits.
    f.docs.save(&entry).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"base\nmine\n");
}

#[test]
fn a_program_that_moves_the_old_version_aside_does_not_take_the_document_along() {
    let f = fixture();
    let path = f.write("a.md", b"old\n");
    let entry = f.docs.open(&path).unwrap();
    let backup = path.with_file_name("a.md~");
    std::fs::rename(&path, &backup).unwrap();
    std::fs::write(&path, b"new version\n").unwrap();
    // The event of the rename alone: that of the new file comes with the next batch.
    let outcomes = f.docs.handle_fs_events(&[Fixture::event(
        &backup,
        FsEventKind::Renamed { from: path.clone() },
    )]);
    assert_eq!(outcomes.len(), 1);
    assert_eq!(action_name(&outcomes[0].action), "reloaded");
    assert_eq!(entry.path(), Some(path));
    assert_eq!(entry.document().borrow().text(), "new version\n");
}

#[test]
fn a_change_right_before_a_rename_is_not_lost_with_the_old_name() {
    let f = fixture();
    let path = f.write("a.md", b"base\n");
    let moved = path.with_file_name("b.md");
    let entry = f.docs.open(&path).unwrap();
    // Both events arrive in one batch, when the old name is gone already.
    let change_and_move = |from: &Path, to: &Path, text: &str| -> Vec<&'static str> {
        std::fs::write(from, text).unwrap();
        std::fs::rename(from, to).unwrap();
        let from = from.to_path_buf();
        let outcomes = f.docs.handle_fs_events(&[
            Fixture::event(&from, FsEventKind::Modified),
            Fixture::event(to, FsEventKind::Renamed { from }),
        ]);
        outcomes.iter().map(|o| action_name(&o.action)).collect()
    };
    assert_eq!(
        change_and_move(&path, &moved, "changed\n"),
        ["renamed", "reloaded"]
    );
    assert_eq!(entry.path(), Some(moved.clone()));
    assert_eq!(entry.document().borrow().text(), "changed\n");

    type_at_end(&entry, "mine\n");
    assert_eq!(
        change_and_move(&moved, &path, "changed again\n"),
        ["renamed", "conflict"]
    );
    assert_eq!(entry.path(), Some(path));
    assert_eq!(entry.external(), ExternalState::Conflict);
    assert_eq!(entry.document().borrow().text(), "changed\nmine\n");
}

#[test]
fn a_file_moved_over_the_file_of_another_document_leaves_each_document_its_own_path() {
    let f = fixture();
    let a_path = f.write("a.md", b"from a\n");
    let b_path = f.write("b.md", b"b\n");
    let a = f.docs.open(&a_path).unwrap();
    let b = f.docs.open(&b_path).unwrap();
    std::fs::rename(&a_path, &b_path).unwrap();
    let outcomes = f.docs.handle_fs_events(&[Fixture::event(
        &b_path,
        FsEventKind::Renamed {
            from: a_path.clone(),
        },
    )]);
    let actions: Vec<&str> = outcomes.iter().map(|o| action_name(&o.action)).collect();
    assert_eq!(actions, ["deleted", "reloaded"]);
    assert_eq!(a.path(), Some(a_path));
    assert_eq!(a.external(), ExternalState::Deleted);
    assert_eq!(b.path(), Some(b_path));
    assert_eq!(b.document().borrow().text(), "from a\n");
}

#[test]
fn a_document_never_takes_the_path_another_open_document_holds() {
    let f = fixture();
    let a_path = f.write("a.md", b"from a\n");
    let b_path = f.write("b.md", b"b\n");
    let a = f.docs.open(&a_path).unwrap();
    let b = f.docs.open(&b_path).unwrap();
    type_at_end(&b, "mine\n");
    assert_eq!(
        f.docs.held_target(&a_path, &b_path),
        None,
        "the name is taken"
    );
    std::fs::remove_file(&b_path).unwrap();
    let deleted = f.docs.check_external(&b).unwrap();
    assert_eq!(action_name(&deleted.action), "deleted");
    assert_eq!(
        f.docs.held_target(&a_path, &b_path),
        Some(b_path.clone()),
        "the file is gone, its document is not"
    );
    assert_eq!(f.docs.held_target(&b_path, &b_path), None, "its own path");

    // The file gets there anyway: each document keeps its path and what it knows of its file.
    std::fs::rename(&a_path, &b_path).unwrap();
    let error = f.docs.rebind_path(&a, &b_path).unwrap_err();
    assert_eq!(error.message_id(), "app-error-already-open");
    assert_eq!(a.path(), Some(a_path));
    let found = f.docs.check_external(&b).unwrap();
    assert_eq!(action_name(&found.action), "conflict");
    assert_eq!(b.external(), ExternalState::Conflict);
    assert_eq!(std::fs::read(&b_path).unwrap(), b"from a\n");
}

#[test]
fn a_file_that_vanishes_while_it_is_read_again_counts_as_deleted_until_it_is_back() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let path = f.write("a.md", b"base\n");
    let entry = f.docs.open(&path).unwrap();
    std::fs::write(&path, b"changed and longer\n").unwrap();
    fault.fail(FsOp::Read, FsFailure::NotFound, 1);
    let event = [Fixture::event(&path, FsEventKind::Modified)];
    let outcomes = f.docs.handle_fs_events(&event);
    assert_eq!(action_name(&outcomes[0].action), "deleted");
    assert_eq!(entry.external(), ExternalState::Deleted);
    let outcomes = f.docs.handle_fs_events(&event);
    assert_eq!(action_name(&outcomes[0].action), "reloaded");
    assert_eq!(entry.external(), ExternalState::InSync);
    assert_eq!(entry.document().borrow().text(), "changed and longer\n");
}

#[test]
fn a_write_goes_on_unless_another_program_changed_the_file_unnoticed() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    assert!(f.docs.check_before_write(&f.docs.new_untitled()).is_none());
    let path = f.write("a.md", b"base\n");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "mine\n");
    assert!(f.docs.check_before_write(&entry).is_none());

    std::fs::write(&path, b"theirs, longer\n").unwrap();
    // A share that does not answer: the write itself says so.
    fault.fail(FsOp::Metadata, FsFailure::AccessDenied, 1);
    assert!(f.docs.check_before_write(&entry).is_none());
    assert_eq!(entry.external(), ExternalState::InSync);
    let action = f.docs.check_before_write(&entry).unwrap();
    assert_eq!(action_name(&action), "conflict");
    assert_eq!(entry.external(), ExternalState::Conflict);
    // The user knows now: the next save is the answer.
    assert!(f.docs.check_before_write(&entry).is_none());
}

#[test]
fn a_deleted_file_that_another_program_creates_again_is_compared_before_it_is_overwritten() {
    let f = fixture();
    let path = f.write("a.md", b"base\n");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "mine\n");
    let delete = || {
        std::fs::remove_file(&path).unwrap();
        let outcome = f.docs.check_external(&entry).unwrap();
        assert_eq!(action_name(&outcome.action), "deleted");
    };

    // A file that is still absent is created again by the save.
    delete();
    assert!(f.docs.check_before_write(&entry).is_none());
    assert_eq!(entry.external(), ExternalState::Deleted);
    // One that is back as it was holds nothing the user does not know of.
    std::fs::write(&path, b"base\n").unwrap();
    assert!(f.docs.check_before_write(&entry).is_none());

    delete();
    std::fs::write(&path, b"theirs\n").unwrap();
    let action = f.docs.check_before_write(&entry).unwrap();
    assert_eq!(action_name(&action), "conflict");
    assert_eq!(entry.external(), ExternalState::Conflict);
    // The user knows now: the next save is the answer.
    assert!(f.docs.check_before_write(&entry).is_none());
}

#[test]
fn a_bundle_reloads_and_follows_a_rename_without_being_tracked() {
    let f = fixture();
    let bundle = f.tmp.path().join("notes").join("b.textbundle");
    ssw_convert::textbundle::write_dir(&bundle, "# B\n", &[]).unwrap();
    let entry = f.docs.open(&bundle).unwrap();
    assert_eq!(
        entry.source(),
        Source::TextBundle {
            text_file: "text.markdown".to_owned()
        }
    );
    std::fs::write(bundle.join("text.markdown"), "# B\nedited elsewhere\n").unwrap();
    f.docs.reload(&entry).unwrap();
    assert_eq!(entry.document().borrow().text(), "# B\nedited elsewhere\n");
    assert!(!entry.is_dirty());
    // Nothing tracks the folder: an event for it changes nothing.
    let events = [Fixture::event(&bundle, FsEventKind::Modified)];
    assert!(f.docs.handle_fs_events(&events).is_empty());

    let moved = bundle.with_file_name("moved.textbundle");
    std::fs::rename(&bundle, &moved).unwrap();
    f.docs.rebind_path(&entry, &moved).unwrap();
    assert_eq!(entry.path(), Some(canonical_path(&moved)));
}

#[test]
fn what_another_program_writes_into_a_bundle_is_not_overwritten() {
    let f = fixture();
    let bundle = f.tmp.path().join("notes").join("b.textbundle");
    let text_file = bundle.join("text.markdown");
    let entry = f.docs.open(&f.write("a.md", b"# A\n")).unwrap();
    f.docs.save_as(&entry, &bundle).unwrap();
    assert!(f.docs.check_external(&entry).is_none(), "an own write");
    type_at_end(&entry, "mine\n");
    assert!(f.docs.check_before_write(&entry).is_none());

    std::fs::write(&text_file, "# Theirs\n").unwrap();
    let action = f.docs.check_before_write(&entry).unwrap();
    assert_eq!(action_name(&action), "conflict");
    // The answer of the user settles it once.
    f.docs
        .resolve_conflict(&entry, Resolution::KeepMine)
        .unwrap();
    assert!(f.docs.check_before_write(&entry).is_none());
    f.docs.save(&entry).unwrap();
    assert_eq!(std::fs::read(&text_file).unwrap(), b"# A\nmine\n");
    assert!(f.docs.check_external(&entry).is_none(), "an own write");

    // The text of the bundle is open as a document of its own: a save there is a change here.
    let inner = f.docs.open(&text_file).unwrap();
    type_at_end(&inner, "inner\n");
    type_at_end(&entry, "outer\n");
    f.docs.save(&inner).unwrap();
    let action = f.docs.check_before_write(&entry).unwrap();
    assert_eq!(action_name(&action), "conflict");
    f.docs
        .resolve_conflict(&entry, Resolution::LoadTheirs)
        .unwrap();
    assert_eq!(entry.document().borrow().text(), "# A\nmine\ninner\n");

    // Without unsaved edits the new text is shown, also after the bundle was read again.
    std::fs::write(&text_file, "# Changed\n").unwrap();
    let outcome = f.docs.check_external(&entry).unwrap();
    assert_eq!(action_name(&outcome.action), "reloaded");
    assert_eq!(entry.document().borrow().text(), "# Changed\n");
    assert!(f.docs.check_external(&entry).is_none());
}

#[test]
fn a_deleted_file_cannot_be_compared_and_keep_mine_lets_the_next_save_recreate_it() {
    let f = fixture();
    let path = f.write("a.md", b"base\n");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "mine\n");
    std::fs::remove_file(&path).unwrap();
    let outcomes = f
        .docs
        .handle_fs_events(&[Fixture::event(&path, FsEventKind::Removed)]);
    assert_eq!(action_name(&outcomes[0].action), "deleted");
    assert_eq!(
        f.docs.external_text(&entry).unwrap_err().message_id(),
        "app-error-not-found"
    );
    f.docs
        .resolve_conflict(&entry, Resolution::KeepMine)
        .unwrap();
    assert_eq!(entry.external(), ExternalState::InSync);
    assert!(entry.is_dirty());
    f.docs.save(&entry).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"base\nmine\n");
}

#[test]
fn reopening_with_an_encoding_decodes_the_file_again() {
    let f = fixture();
    let path = f.write("latin.md", b"caf\xE9\n");
    let entry = f.docs.open(&path).unwrap();
    let windows_1251 = TextEncoding::from_label("windows-1251").unwrap();
    f.docs.reload_as(&entry, windows_1251).unwrap();
    assert_eq!(entry.document().borrow().text(), "caf\u{439}\n");
    assert_eq!(entry.format().encoding, windows_1251);
    let windows_1252 = TextEncoding::from_label("windows-1252").unwrap();
    f.docs.reload_as(&entry, windows_1252).unwrap();
    assert_eq!(entry.document().borrow().text(), "caf\u{E9}\n");
    assert_eq!(entry.format().encoding, windows_1252);
    assert!(!entry.is_dirty());
}

#[test]
fn a_file_read_elsewhere_joins_the_document_that_is_open_already() {
    let f = fixture();
    let path = f.write("a.md", b"one\n");
    let entry = f.docs.open(&path).unwrap();
    let loaded = load_file(&RealFs, &path, None).unwrap();
    let again = f.docs.open_loaded(&path, loaded);
    assert!(Rc::ptr_eq(&entry, &again));
    assert_eq!(entry.users(), 2);
    assert_eq!(f.docs.all().len(), 1);
}

#[test]
fn a_file_that_vanished_cannot_be_made_editable_and_keeps_its_access_until_it_is_back() {
    let f = fixture();
    let path = f.write("locked.md", b"locked\n");
    set_readonly(&path, true);
    let entry = f.docs.open(&path).unwrap();
    assert!(entry.is_read_only());
    set_readonly(&path, false);
    std::fs::remove_file(&path).unwrap();
    assert_eq!(
        f.docs.allow_editing(&entry).unwrap_err().message_id(),
        "app-error-file"
    );
    f.docs.refresh_access(&entry);
    assert!(entry.is_read_only(), "nothing was learned about the file");
    // The file is back and writable: the next look updates the access.
    std::fs::write(&path, b"back\n").unwrap();
    f.docs.refresh_access(&entry);
    assert!(!entry.is_read_only());
    // A buffer has no file to look at.
    let scratch = f.docs.new_untitled();
    f.docs.refresh_access(&scratch);
    assert!(!scratch.is_read_only());
}

#[test]
fn a_history_that_cannot_store_snapshots_fails_snapshots_and_save_back_replaces_nothing() {
    let f = fixture();
    let bytes = std::fs::read(fixture_file("docx/poi_heading123.docx")).unwrap();
    let path = f.write("report.docx", &bytes);
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "\nTyped by the test.\n");
    rusqlite::Connection::open(f.tmp.path().join("state").join("state.db"))
        .unwrap()
        .execute_batch("DROP TABLE history_snapshots")
        .unwrap();
    let error = f
        .docs
        .snapshot(&entry, SnapshotReason::Periodic)
        .unwrap_err();
    assert_eq!(error.message_id(), "app-error-file");
    let error = f.docs.save_back(&entry).unwrap_err();
    assert_eq!(error.message_id(), "app-error-file");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    assert!(entry.is_dirty());
}

#[test]
fn the_pictures_of_an_import_go_into_the_assets_of_a_bundle() {
    use ssw_convert::textbundle::{read_dir, read_pack};
    let f = fixture();
    // The importer writes the `#` into the links as it is.
    let word = f.write("C# notes.docx", &tiny_picture_docx());
    let picture = Asset {
        relative_path: "assets/image-1.png".to_owned(),
        bytes: embedded(&word).remove(0),
    };
    for name in ["notes.textpack", "notes.textbundle"] {
        let entry = f.docs.open(&word).unwrap();
        let before = entry.document().borrow().text();
        assert!(before.contains("C# notes_assets/image-1.png"), "{before}");
        let target = word.with_file_name(name);
        f.docs.save_as(&entry, &target).unwrap();
        let after = before.replace("C# notes_assets/", "assets/");
        assert_eq!(entry.document().borrow().text(), after, "{name}");
        assert!(!entry.is_dirty(), "{name}");

        // The picture stays when the document is saved again.
        type_at_end(&entry, "more\n");
        f.docs.save(&entry).unwrap();
        let bundle = if target.is_dir() {
            read_dir(&target)
        } else {
            read_pack(&std::fs::read(&target).unwrap())
        };
        let bundle = bundle.unwrap();
        assert_eq!(bundle.text, format!("{after}more\n"), "{name}");
        assert_eq!(bundle.assets, std::slice::from_ref(&picture), "{name}");
        f.docs.release(&entry);
    }
}

#[test]
fn a_textpack_with_an_asset_the_format_cannot_hold_is_not_rewritten() {
    let f = fixture();
    let packed = ssw_convert::textbundle::write_pack("# P\n", &[]).unwrap();
    let path = f.write("a.textpack", &packed);
    let entry = f.docs.open(&path).unwrap();
    entry.state.borrow_mut().assets.push(Asset {
        relative_path: "pic.png".to_owned(),
        bytes: vec![1],
    });
    type_at_end(&entry, "more\n");
    let error = f.docs.save(&entry).unwrap_err();
    assert_eq!(
        error.to_string(),
        "conversion failed: invalid asset path: pic.png"
    );
    assert_eq!(std::fs::read(&path).unwrap(), packed);
    assert!(entry.is_dirty());
}

#[test]
fn a_target_that_cannot_be_replaced_fails_every_kind_of_save_as() {
    let f = fixture();
    let path = f.write("a.md", b"# A\n");
    let entry = f.docs.open(&path).unwrap();
    for name in ["locked.docx", "locked.textpack", "locked.md"] {
        let target = f.write(name, b"locked");
        set_readonly(&target, true);
        let error = f.docs.save_as(&entry, &target).unwrap_err();
        set_readonly(&target, false);
        assert_eq!(error.message_id(), "app-error-read-only", "{name}");
        assert_eq!(std::fs::read(&target).unwrap(), b"locked", "{name}");
    }
    assert_eq!(entry.path(), Some(path));
    assert_eq!(entry.source(), Source::Text);
}

#[test]
fn saving_a_bundle_or_a_pack_reports_a_file_that_cannot_be_replaced() {
    let f = fixture();
    let notes = f.tmp.path().join("notes");
    let packed = ssw_convert::textbundle::write_pack("# P\n", &[]).unwrap();
    let pack_path = f.write("p.textpack", &packed);
    let pack = f.docs.open(&pack_path).unwrap();
    type_at_end(&pack, "more\n");
    set_readonly(&pack_path, true);
    let error = f.docs.save(&pack).unwrap_err();
    set_readonly(&pack_path, false);
    assert_eq!(error.message_id(), "app-error-read-only");
    assert_eq!(std::fs::read(&pack_path).unwrap(), packed);

    let bundle = notes.join("b.textbundle");
    ssw_convert::textbundle::write_dir(&bundle, "# B\n", &[]).unwrap();
    let entry = f.docs.open(&bundle).unwrap();
    type_at_end(&entry, "more\n");
    let text_file = bundle.join("text.markdown");
    set_readonly(&text_file, true);
    let error = f.docs.save(&entry).unwrap_err();
    set_readonly(&text_file, false);
    assert_eq!(error.message_id(), "app-error-read-only");
    assert!(entry.is_dirty());
    f.docs.save(&entry).unwrap();
    assert!(!entry.is_dirty());
    assert_eq!(std::fs::read_to_string(&text_file).unwrap(), "# B\nmore\n");
}

#[test]
fn a_bundle_that_cannot_be_written_or_inspected_is_reported() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let notes = f.tmp.path().join("notes");
    let entry = f.docs.open(&f.write("a.md", b"# A\n")).unwrap();
    // A file is in the way of the folder.
    let blocked = notes.join("blocked.textbundle");
    std::fs::write(&blocked, b"a file").unwrap();
    let error = f.docs.save_as(&entry, &blocked).unwrap_err();
    assert_eq!(error.message_id(), "app-error-conversion");
    assert_eq!(std::fs::read(&blocked).unwrap(), b"a file");
    // The folder is written, then its state cannot be read.
    let target = notes.join("fresh.textbundle");
    fault.fail(FsOp::Metadata, FsFailure::AccessDenied, 1);
    let error = f.docs.save_as(&entry, &target).unwrap_err();
    assert_eq!(error.message_id(), "app-error-file");
    assert!(target.join("text.markdown").is_file());
    assert_eq!(entry.source(), Source::Text);
}

#[test]
fn save_as_changes_nothing_when_a_picture_cannot_be_written_or_compared() {
    let fault = Arc::new(FaultFs::new());
    let f = fixture_on(fault.clone());
    let path = f.write("tiny.docx", &tiny_picture_docx());
    let entry = f.docs.open(&path).unwrap();
    let before = entry.document().borrow().text();
    let target = f.write("tiny.md", b"as it was\n");
    let refused = |message: &str| {
        let error = f.docs.save_as(&entry, &target).unwrap_err();
        assert_eq!(error.message_id(), message);
        assert_eq!(std::fs::read(&target).unwrap(), b"as it was\n", "{message}");
        assert_eq!(entry.document().borrow().text(), before, "{message}");
        assert_eq!(entry.path().as_ref(), Some(&path), "{message}");
    };
    // A file where the folder of the pictures should be.
    let folder = path.with_file_name("tiny_assets");
    std::fs::write(&folder, b"a file").unwrap();
    refused("app-error-file");
    std::fs::remove_file(&folder).unwrap();
    fault.fail(FsOp::WriteNew, FsFailure::DiskFull, 1);
    refused("app-error-disk-full");
    // A picture that cannot be looked at just now is neither a free place nor the own picture.
    let picture = folder.join("image-1.png");
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(&picture, b"theirs").unwrap();
    fault.fail_for_path(FsOp::Metadata, &picture, FsFailure::AccessDenied, 1);
    refused("app-error-access-denied");

    f.docs.save_as(&entry, &target).unwrap();
    assert_eq!(std::fs::read(&picture).unwrap(), b"theirs");
    let own = path.with_file_name("tiny_assets-2").join("image-1.png");
    assert!(own.is_file());
    assert_eq!(entry.source(), Source::Text);
}

#[test]
fn save_as_in_an_encoding_that_cannot_hold_the_text_writes_nothing() {
    let f = fixture();
    let path = f.write("a.md", b"plain\n");
    let entry = f.docs.open(&path).unwrap();
    type_at_end(&entry, "\u{65E5}\u{672C}\u{8A9E}\n");
    entry.set_save_encoding(TextEncoding::from_label("windows-1252").unwrap(), false);
    let target = f.tmp.path().join("notes").join("copy.md");
    let error = f.docs.save_as(&entry, &target).unwrap_err();
    assert_eq!(error.message_id(), "app-error-encoding");
    assert!(!target.exists());
    assert_eq!(entry.path(), Some(path));
}

#[test]
fn a_save_that_lost_the_file_names_the_temp_file_that_holds_the_text() {
    let i18n = crate::i18n::localizer_for("en");
    let temp = r"C:\notes\.a.md.1-2.ssw-tmp";
    let error = DocError::Save(SaveError::TempKept {
        temp: PathBuf::from(temp),
        source: FsError::AccessDenied(PathBuf::from("a.md")),
    });
    let message = error.message(&i18n);
    assert!(message.contains(temp), "{message}");
    assert_ne!(message, i18n.text("app-error-file"));
}

#[test]
fn every_other_failure_is_described_by_its_message_id() {
    let i18n = crate::i18n::localizer_for("en");
    let error = DocError::Save(SaveError::DiskFull(PathBuf::from("a")));
    assert_eq!(error.message(&i18n), i18n.text("app-error-disk-full"));
}
