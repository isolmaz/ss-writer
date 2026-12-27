//! The failures [`AppCore`] survives and reports in its log: a folder that can no longer be
//! watched, a history purge the database refuses, a session that cannot be stored. The
//! database is broken by a second connection, the watched folder is really deleted.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use ssw_app::app::AppCore;
use ssw_app::args::Args;
use ssw_app::clock::{AppClock, ManualClock};
use ssw_app::documents::replace_text;
use ssw_app::startup::{Boot, ProcessEnv, boot};
use ssw_app::ui::scripted_services::ScriptedServices;
use ssw_app::workers::DeferredWaker;
use ssw_io::encoding::TextFormat;
use ssw_io::fs::RealFs;
use ssw_io::paths::Environment;
use ssw_io::recovery::{RecoveryDoc, RecoveryKind, RecoveryStore};
use ssw_io::session::{Session, SessionTab, SessionWindow, TabDocument, WindowPlacement};
use ssw_io::store::Store;
use ssw_win::gfx::Driver;
use ssw_win::window::OsVersion;

/// A core over a fresh profile in `root`, with a clock the test moves by hand.
fn core_in(root: &Path) -> (AppCore, Rc<ManualClock>) {
    let process = ProcessEnv {
        os: OsVersion {
            major: 10,
            build: 22621,
        },
        env: Environment {
            local_app_data: Some(root.join("local")),
            app_data: Some(root.join("roaming")),
            exe_dir: root.join("exe"),
        },
        os_language: "en-US".to_owned(),
        driver: Driver::Warp,
        install_crash_handler: false,
    };
    let mut dialogs = ScriptedServices::new().dialogs();
    let Boot::Ready(mut started) = boot(&Args::default(), process, &mut *dialogs, None).unwrap()
    else {
        panic!("startup did not finish");
    };
    let clock = Rc::new(ManualClock::new(1_000_000));
    started.clock = Rc::clone(&clock) as Rc<dyn AppClock>;
    (
        AppCore::new(*started, Arc::new(DeferredWaker::new())),
        clock,
    )
}

fn log_of(core: &AppCore) -> String {
    std::fs::read_to_string(core.paths.logs_dir().join("ssw.log")).unwrap()
}

fn break_tables(core: &AppCore, sql: &str) {
    rusqlite::Connection::open(core.paths.state_db())
        .unwrap()
        .execute_batch(sql)
        .unwrap();
}

#[test]
fn a_folder_that_vanished_cannot_be_watched_and_the_pump_says_so() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut core, _) = core_in(tmp.path());
    let notes = tmp.path().join("notes");
    std::fs::create_dir(&notes).unwrap();
    let file = notes.join("a.md");
    std::fs::write(&file, "one\n").unwrap();
    let entry = core.docs.open(&file).unwrap();

    std::fs::remove_dir_all(&notes).unwrap();
    core.pump();

    assert!(core.watches.folders().is_empty());
    let log = log_of(&core);
    assert!(log.contains("cannot watch"), "{log}");
    assert!(log.contains("notes"), "{log}");
    drop(entry);
}

#[test]
fn the_pump_reports_a_change_of_another_program_instead_of_writing_over_it() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut core, clock) = core_in(tmp.path());
    let file = tmp.path().join("a.md");
    std::fs::write(&file, "base\n").unwrap();
    let entry = core.docs.open(&file).unwrap();
    assert!(replace_text(&mut entry.document().borrow_mut(), "mine\n"));
    core.pump();
    std::fs::write(&file, "theirs, longer\n").unwrap();
    clock.advance(Duration::from_secs(5));

    let report = core.pump();

    // Found by the watcher or, when its event is not there yet, by the autosave that was due.
    assert_eq!(report.external.len(), 1);
    assert!(Rc::ptr_eq(&report.external[0].entry, &entry));
    assert!(report.tick.saved.is_empty());
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "theirs, longer\n");
}

#[test]
fn a_history_purge_the_database_refuses_is_logged_and_the_pump_goes_on() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut core, clock) = core_in(tmp.path());
    // The first turn starts the purge interval; the table then disappears.
    core.pump();
    break_tables(&core, "DROP TABLE history_snapshots");
    clock.advance(Duration::from_secs(2 * 3600));

    let report = core.pump();

    assert!(report.tick.purge_failed.is_some());
    assert_eq!(report.tick.purged, 0);
    let log = log_of(&core);
    assert!(log.contains("history purge failed"), "{log}");
}

#[test]
fn a_session_the_database_refuses_is_logged_and_the_exit_still_completes() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut core, _) = core_in(tmp.path());
    break_tables(&core, "DROP TABLE session_windows");

    assert!(!core.shutdown(&Session::default()));

    let log = log_of(&core);
    assert!(log.contains("session not saved"), "{log}");
    assert!(log.contains("SS Writer exiting"), "{log}");
}

#[test]
fn a_session_the_database_refuses_leaves_the_backups_of_this_run_for_the_next_start() {
    let tmp = tempfile::tempdir().unwrap();
    let folder = tmp.path().join("local").join("SS Writer").join("recovery");
    let store = RecoveryStore::new(Arc::new(RealFs), folder);
    let (mut core, _) = core_in(tmp.path());
    // This run backs up an untitled buffer of its own.
    let scratch = core.docs.new_untitled();
    assert!(replace_text(
        &mut scratch.document().borrow_mut(),
        "new words"
    ));
    core.pump();
    assert_eq!(store.list().unwrap().len(), 1);
    break_tables(&core, "DROP TABLE session_windows");

    assert!(!core.shutdown(&Session::default()));

    let left = store.list().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].kind, RecoveryKind::Untitled);
    assert_eq!(store.restore(&left[0].id).unwrap().text, "new words");
}

#[test]
fn the_crash_copy_of_a_buffer_the_session_restores_is_not_replaced_by_the_backup_of_its_tab() {
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("local").join("SS Writer");
    // The session stored each buffer; the crash handler kept what was typed since.
    let mut db = Store::open(&data.join("state.db")).unwrap();
    let buffers = ["newer", "same", "broken"];
    for id in buffers {
        db.untitled_put(id, "stored", 1).unwrap();
    }
    db.save_session(&Session {
        windows: vec![SessionWindow {
            placement: WindowPlacement {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                maximized: false,
            },
            tabs: buffers
                .map(|id| SessionTab {
                    document: TabDocument::Untitled(id.to_owned()),
                    workspace: None,
                })
                .to_vec(),
            active_tab: Some(0),
        }],
        active_window: Some(0),
    })
    .unwrap();
    drop(db);
    let store = RecoveryStore::new(Arc::new(RealFs), data.join("recovery"));
    let copies = [
        ("newer", "typed before the crash"),
        ("same", "stored"),
        ("broken", "unreadable"),
        ("other", "of no tab"),
    ];
    for (id, text) in copies {
        let copy = RecoveryDoc {
            id,
            kind: RecoveryKind::Untitled,
            original_path: None,
            display_name: "Untitled",
            text,
            format: TextFormat::default(),
        };
        store.backup(&copy, 5).unwrap();
    }
    std::fs::remove_file(store.dir().join("broken.txt")).unwrap();

    let (mut core, _) = core_in(tmp.path());

    // The tab has the text of the copy "same": there is nothing to offer.
    let offered: Vec<&str> = core.recoverable.iter().map(|e| e.id.as_str()).collect();
    assert_eq!(offered, ["newer", "broken", "other"]);
    assert!(store.restore("same").is_err(), "dropped");

    // The tab is restored and backed up, and the application left, without an answer.
    let tab = core.docs.restore_untitled("newer", "stored");
    core.pump();
    let backup = core.docs.recovery_id(&tab);
    assert_eq!(store.restore(&backup).unwrap().text, "stored");
    assert!(core.shutdown(&Session::default()));
    assert!(store.restore(&backup).is_err(), "a clean exit");
    let kept = store.restore("newer").unwrap();
    assert_eq!(kept.text, "typed before the crash");
    assert_eq!(kept.entry.saved_at_ms, 5);
}

#[test]
fn a_clean_exit_keeps_the_crash_recovery_nobody_answered_and_drops_its_own_backups() {
    let tmp = tempfile::tempdir().unwrap();
    // A crashed run left a document behind.
    let folder = tmp.path().join("local").join("SS Writer").join("recovery");
    let store = RecoveryStore::new(Arc::new(RealFs), folder);
    let lost = RecoveryDoc {
        id: "untitled-1",
        kind: RecoveryKind::Untitled,
        original_path: None,
        display_name: "Untitled",
        text: "lost words",
        format: TextFormat::default(),
    };
    store.backup(&lost, 5).unwrap();
    let (mut core, _) = core_in(tmp.path());
    // Showing the offer takes the entries out of the core; nobody answers it.
    let offered = std::mem::take(&mut core.recoverable);
    assert_eq!(offered.len(), 1);

    // This run backs up an untitled buffer of its own.
    let scratch = core.docs.new_untitled();
    let changed = replace_text(&mut scratch.document().borrow_mut(), "new words");
    assert!(changed);
    core.pump();
    assert_eq!(store.list().unwrap().len(), 2);

    assert!(core.shutdown(&Session::default()));

    let left = store.list().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0], offered[0]);
    assert_eq!(store.restore("untitled-1").unwrap().text, "lost words");
}
