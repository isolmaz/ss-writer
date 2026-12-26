//! The window, tab and command logic of the controller (`ui::controller`): title bar events,
//! tab and window commands, launches, startup plans, zoom, links, closing with unsaved changes,
//! the find / folder search commands and the folder search job. The real controller runs over a
//! started application in a temporary profile; dialogs and the shell are scripted. Nothing is
//! shown.

use std::cell::RefCell;
use std::os::windows::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ssw_app::app::{AppCore, ShellHost, run};
use ssw_app::args::{Args, Launch, LaunchItem};
use ssw_app::commands::Dispatch;
use ssw_app::documents::{DocEntry, ExternalState, replace_text};
use ssw_app::i18n::localizer_for;
use ssw_app::session::{PlannedDocument, PlannedTab, PlannedWindow, StartupPlan, plan_startup};
use ssw_app::startup::ProcessEnv;
use ssw_app::ui::controller::{CloseOutcome, Controller, Request, WindowCell, search_job};
use ssw_app::ui::menus::menu_id;
use ssw_app::ui::overlays::OverlayAction;
use ssw_app::ui::scripted_services::{Answer, DialogKind, ScriptedServices, ShellRecord};
use ssw_app::ui::shell_view::ShellAction;
use ssw_app::workers::WindowId;
use ssw_core::command::CommandId;
use ssw_core::edit::Selection;
use ssw_core::i18n::Arg;
use ssw_core::settings::{NewFileLocation, StartupBehavior};
use ssw_io::folder_search::SearchOptions;
use ssw_io::session::{
    RecentKind, Session, SessionTab, SessionWindow, TabDocument, WindowPlacement,
};
use ssw_ui::access::Role;
use ssw_ui::canvas::RecordingCanvas;
use ssw_ui::editor::blocks_media::MediaEvent;
use ssw_ui::editor::{EditorEvent, LinkTarget};
use ssw_ui::geometry::{Point, Size};
use ssw_ui::services::{
    Clipboard, Clock, Dialogs, FakeClock, MemoryClipboard, MessageBoxOptions, MessageBoxResult,
    OpenFileOptions, PickFolderOptions, SaveFileOptions, ServiceError,
};
use ssw_ui::shell::folder_search::{FolderSearchHit, FolderSearchRequest};
use ssw_ui::shell::layout::ShellMode;
use ssw_ui::shell::sidebar::SidebarEvent;
use ssw_ui::shell::tabs::{TabMenu, TabsEvent};
use ssw_ui::shell::titlebar::{FormatToggle, MenuKind, TitleEvent};
use ssw_ui::text::MonoTextEngine;
use ssw_ui::widgets::SharedClipboard;
use ssw_win::com::ComGuard;
use ssw_win::gfx::Driver;
use ssw_win::window::current_os_version;

/// Autosave would write the unsaved edits some tests keep.
const NO_AUTOSAVE: &str = r#"{"general":{"autosave":false}}"#;

/// The files of the work folder; `notes.md` is the first window's document.
const FILES: &[(&str, &str)] = &[
    ("notes.md", "# Notes\n"),
    ("a.md", "# A\nfind the needle\n"),
    ("b.md", "# B\n"),
    ("c.markdown", "c\n"),
    ("Upper.MD", "u\n"),
    ("d.md", "été\n"),
    ("pic.png", "png"),
    ("sub/inner.md", "inner needle\n"),
];

fn process(args: &Args) -> ProcessEnv {
    ProcessEnv {
        os: current_os_version(),
        env: args.environment().unwrap(),
        os_language: "en-US".to_owned(),
        driver: Driver::Warp,
        install_crash_handler: false,
    }
}

/// What a message box does before the scripted user answers it.
type Hook = Rc<RefCell<Option<Box<dyn FnMut()>>>>;

/// The scripted dialogs; a message box first runs the hook (once), like a window message that
/// arrives while the question is open.
struct HookedDialogs {
    inner: Box<dyn Dialogs>,
    hook: Hook,
}

impl Dialogs for HookedDialogs {
    fn open_file(
        &mut self,
        options: &OpenFileOptions,
    ) -> Result<Option<Vec<PathBuf>>, ServiceError> {
        self.inner.open_file(options)
    }

    fn save_file(&mut self, options: &SaveFileOptions) -> Result<Option<PathBuf>, ServiceError> {
        self.inner.save_file(options)
    }

    fn pick_folder(
        &mut self,
        options: &PickFolderOptions,
    ) -> Result<Option<PathBuf>, ServiceError> {
        self.inner.pick_folder(options)
    }

    fn message_box(
        &mut self,
        options: &MessageBoxOptions,
    ) -> Result<MessageBoxResult, ServiceError> {
        let hook = self.hook.borrow_mut().take();
        if let Some(mut hook) = hook {
            hook();
        }
        self.inner.message_box(options)
    }
}

struct Rig {
    controller: Rc<Controller>,
    services: ScriptedServices,
    clipboard: Rc<RefCell<MemoryClipboard>>,
    hook: Hook,
    work: PathBuf,
}

struct Host<B> {
    body: Option<B>,
    work: PathBuf,
}

impl<B: FnOnce(&Rig)> ShellHost for Host<B> {
    fn run(&mut self, core: AppCore, _args: &Args) -> i32 {
        // As on the UI thread of the app. Without it a shell call that asks about a file type
        // starts and ends COM by itself, which unloads code that still runs on another thread.
        let _com = ComGuard::apartment_threaded().unwrap();
        let services = ScriptedServices::new();
        let memory = Rc::new(RefCell::new(MemoryClipboard::default()));
        let clipboard: SharedClipboard = memory.clone();
        let time: Rc<dyn Clock> = Rc::new(FakeClock::default());
        let hook: Hook = Rc::default();
        let dialogs = Box::new(HookedDialogs {
            inner: services.dialogs(),
            hook: Rc::clone(&hook),
        });
        let plan = core.plan.clone();
        let controller = Controller::new(core, dialogs, services.shell(), clipboard, time);
        controller.open_plan(&plan);
        let rig = Rig {
            controller,
            services,
            clipboard: memory,
            hook,
            work: self.work.clone(),
        };
        (self.body.take().expect("the body runs once"))(&rig);
        assert_eq!(
            rig.services.take_unexpected(),
            None,
            "a dialog nobody expected"
        );
        assert!(
            rig.services.unused_answers().is_empty(),
            "an answer no dialog asked for"
        );
        0
    }
}

/// Runs `body` over a started application whose first window shows `notes.md` of `FILES`;
/// `settings` is the content of `settings.json`.
fn with_rig(settings: &str, body: impl FnOnce(&Rig)) {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    std::fs::create_dir_all(work.join("sub")).unwrap();
    for (name, text) in FILES {
        std::fs::write(work.join(name), text).unwrap();
    }
    let roaming = tmp.path().join("profile").join("roaming").join("SS Writer");
    std::fs::create_dir_all(&roaming).unwrap();
    std::fs::write(roaming.join("settings.json"), settings).unwrap();
    let mut args = Args {
        paths: vec![work.join("notes.md")],
        ..Args::default()
    };
    args.test.hidden = true;
    args.test.profile = Some(tmp.path().join("profile"));
    let mut startup_dialogs = ScriptedServices::new().dialogs();
    let code = run(
        &args,
        process(&args),
        &mut *startup_dialogs,
        None,
        &mut Host {
            body: Some(body),
            work,
        },
    );
    assert_eq!(code, 0);
}

fn text_of(id: &str) -> String {
    localizer_for("en").text(id)
}

/// The one box that names the files `paths`, none of which opened because it no longer exists.
fn gone_box(paths: &[PathBuf]) -> String {
    let heading = match paths {
        [_] => "The file could not be opened:".to_owned(),
        _ => format!("{} files could not be opened:", paths.len()),
    };
    let lines: Vec<String> = paths
        .iter()
        .map(|path| format!("{}: {}", path.display(), text_of("app-error-not-found")))
        .collect();
    format!("{heading}\n\n{}", lines.join("\n"))
}

fn set_readonly(path: &Path, readonly: bool) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    permissions.set_readonly(readonly);
    std::fs::set_permissions(path, permissions).unwrap();
}

/// The file names of the tabs of `cell`; `None` for an untitled buffer.
fn names(cell: &WindowCell) -> Vec<Option<String>> {
    cell.view
        .borrow()
        .tabs()
        .iter()
        .map(|tab| {
            tab.entry
                .path()
                .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
        })
        .collect()
}

fn file(name: &str) -> Option<String> {
    Some(name.to_owned())
}

fn keys(cell: &WindowCell) -> Vec<u64> {
    cell.view
        .borrow()
        .tabs()
        .iter()
        .map(|tab| tab.key)
        .collect()
}

fn active_key(cell: &WindowCell) -> u64 {
    cell.view.borrow().active_tab().expect("a tab is open").key
}

fn handled(outcome: &Dispatch) -> bool {
    matches!(outcome, Dispatch::Handled)
}

/// The document of the active tab of `cell`.
fn entry_of(cell: &WindowCell) -> Rc<DocEntry> {
    let view = cell.view.borrow();
    Rc::clone(&view.active_tab().expect("a tab is open").entry)
}

/// Replaces the text of `entry`; the windows show the change at their next refresh.
fn edit(entry: &DocEntry, text: &str) {
    assert!(replace_text(&mut entry.document().borrow_mut(), text));
}

/// The question that asks what to do with the unsaved changes of the document `name`.
fn unsaved_question(name: &str) -> String {
    localizer_for("en").format("window-unsaved-message", &[("name", Arg::Str(name))])
}

/// Whether each tab of `cell` shows the unsaved-changes dot, left to right.
fn dots(cell: &WindowCell) -> Vec<bool> {
    let engine = MonoTextEngine::default();
    let mut view = cell.view.borrow_mut();
    view.paint(&mut RecordingCanvas::new(), &engine, false);
    let unsaved = text_of("tabs-unsaved");
    view.access_tree(&engine, "SS Writer")
        .nodes()
        .iter()
        .filter(|node| node.role == Role::TabItem)
        .map(|node| node.description == unsaved)
        .collect()
}

/// A small Word document of the shared fixtures.
fn word_document() -> Vec<u8> {
    let path =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../../tests/fixtures/docx/mammoth_empty.docx");
    std::fs::read(path).unwrap()
}

impl Rig {
    fn window(&self) -> Rc<WindowCell> {
        Rc::clone(&self.controller.windows()[0])
    }

    fn id(&self) -> WindowId {
        self.window().id
    }

    fn cmd(&self, command: CommandId) -> Dispatch {
        self.controller.run_command(self.id(), command)
    }

    fn cmd_in(&self, cell: &WindowCell, command: CommandId) -> Dispatch {
        self.controller.run_command(cell.id, command)
    }

    fn act(&self, action: ShellAction) {
        self.controller.handle_action(self.id(), action);
    }

    fn open(&self, name: &str) {
        self.controller
            .open_file(&self.window(), &self.work.join(name))
            .unwrap();
        self.controller.refresh_all();
    }

    fn entry(&self) -> Rc<ssw_app::documents::DocEntry> {
        let window = self.window();
        let view = window.view.borrow();
        Rc::clone(&view.active_tab().expect("a tab is open").entry)
    }

    fn text(&self) -> String {
        self.entry().document().borrow().text()
    }

    fn set_text(&self, text: &str) {
        let changed = replace_text(&mut self.entry().document().borrow_mut(), text);
        assert!(changed, "the text differs");
        self.controller.refresh_all();
    }

    fn select(&self, selection: Selection) {
        self.window()
            .view
            .borrow_mut()
            .active_editor_mut()
            .expect("an editor")
            .go_to(selection);
    }

    fn answer(&self, button: MessageBoxResult) {
        self.services
            .answer(DialogKind::MessageBox, Answer::Button(button));
    }

    fn ok(&self) {
        self.answer(MessageBoxResult::Ok);
    }

    /// The user clicks the tab `key`.
    fn activate(&self, key: u64) {
        let event = TitleEvent::Tabs(TabsEvent::Activated(key));
        self.act(ShellAction::Title(event));
    }

    /// The user picks `path` in the next Save As dialog.
    fn pick_save_target(&self, path: &Path) {
        let answer = Answer::Paths(vec![path.to_path_buf()]);
        self.services.answer(DialogKind::SaveFile, answer);
    }

    fn messages(&self) -> Vec<String> {
        self.services
            .dialog_log()
            .into_iter()
            .map(|dialog| dialog.message)
            .collect()
    }

    /// How often the unsaved-changes question about the document `name` was shown.
    fn asked(&self, name: &str) -> usize {
        let question = unsaved_question(name);
        self.messages()
            .iter()
            .filter(|message| **message == question)
            .count()
    }

    fn requests(&self) -> Vec<Request> {
        std::iter::from_fn(|| self.controller.take_request()).collect()
    }

    fn zoom(&self) -> u32 {
        self.controller.settings().appearance.zoom_percent
    }

    /// Delivers worker results until nothing is pending.
    fn settle(&self) {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            self.controller.core().borrow_mut().pump();
            self.controller.refresh_all();
            if self.controller.core().borrow().workers.pending() == 0 {
                return;
            }
            assert!(Instant::now() < deadline, "the workers did not finish");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// A window without any tab.
    fn empty_window(&self) -> Rc<WindowCell> {
        self.controller
            .create_window(None, Size::new(800.0, 600.0), 1.0)
    }

    /// The matches the folder search panel of the first window shows.
    fn found(&self) -> Vec<String> {
        self.window()
            .view
            .borrow()
            .overlays()
            .folder_search()
            .files()
            .iter()
            .map(|file| file.path.clone())
            .collect()
    }

    fn search(&self, pattern: &str, regex: bool) {
        self.act(ShellAction::Overlay(OverlayAction::FolderSearch(
            FolderSearchRequest {
                pattern: pattern.to_owned(),
                case_sensitive: false,
                whole_word: false,
                regex,
            },
        )));
    }
}

// ----- debug output, active window, unknown windows --------------------------------------------

#[test]
fn windows_and_controller_describe_themselves() {
    with_rig(NO_AUTOSAVE, |rig| {
        let text = format!("{:?}", rig.window());
        assert!(
            text.starts_with("WindowCell { id: WindowId(1), placement: "),
            "{text}"
        );
        assert!(
            text.contains("width: 1280") && text.ends_with(", .. }"),
            "{text}"
        );
        assert_eq!(
            format!("{:?}", rig.controller),
            "Controller { windows: 1, active_window: Some(WindowId(1)), .. }"
        );
    });
}

#[test]
fn the_active_window_falls_back_to_the_last_one_and_unknown_windows_are_ignored() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        assert_eq!(rig.controller.active_window().unwrap().id, second.id);
        rig.controller.set_active_window(WindowId(999));
        assert_eq!(rig.controller.active_window().unwrap().id, second.id);
        rig.controller.set_active_window(first.id);
        assert_eq!(rig.controller.active_window().unwrap().id, first.id);

        // Nothing happens for a window that does not exist.
        let unknown = WindowId(999);
        assert!(matches!(
            rig.controller.run_command(unknown, CommandId::FileNew),
            Dispatch::Unhandled
        ));
        rig.controller.handle_action(
            unknown,
            ShellAction::Title(TitleEvent::Tabs(TabsEvent::NewTab)),
        );
        rig.controller.close_window(unknown);
        assert!(rig.controller.request_close_window(unknown));
        assert_eq!(rig.controller.windows().len(), 2);
        assert_eq!(names(&first), [file("notes.md")]);

        // Closing the active window activates the remaining one; closing it too leaves none.
        rig.controller.close_window(first.id);
        assert_eq!(rig.controller.active_window().unwrap().id, second.id);
        rig.controller.close_window(second.id);
        assert!(rig.controller.active_window().is_none());
        assert!(rig.controller.windows().is_empty());
    });
}

#[test]
fn the_plain_editor_menu_is_left_to_the_loop_owner() {
    with_rig(NO_AUTOSAVE, |rig| {
        let key = active_key(&rig.window());
        rig.requests();
        rig.act(ShellAction::EditorContext {
            key,
            at: Point::new(3.0, 4.0),
        });
        assert_eq!(names(&rig.window()), [file("notes.md")]);
        assert!(rig.controller.take_request().is_none());
        assert!(rig.services.dialog_log().is_empty());
    });
}

// ----- title bar events ------------------------------------------------------------------------

#[test]
fn the_title_bar_toggles_the_panes_and_the_pill_formats_the_selection() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        assert_eq!(window.view.borrow().layout().mode(), ShellMode::EditorOnly);
        rig.act(ShellAction::Title(TitleEvent::ToggleSidebar));
        assert_eq!(window.view.borrow().layout().mode(), ShellMode::Normal);
        assert!(!window.view.borrow().layout().inspector_visible());
        rig.act(ShellAction::Title(TitleEvent::ToggleInspector));
        assert!(window.view.borrow().layout().inspector_visible());
        rig.act(ShellAction::Title(TitleEvent::ToggleInspector));
        assert!(!window.view.borrow().layout().inspector_visible());

        for (toggle, expected) in [
            (FormatToggle::Bold, "hello **world**"),
            (FormatToggle::Italic, "hello *world*"),
            (FormatToggle::Underline, "hello ~world~"),
        ] {
            rig.set_text("hello world");
            rig.select(Selection::new(6, 11));
            rig.act(ShellAction::Title(TitleEvent::Format(toggle)));
            assert_eq!(rig.text(), expected);
        }
    });
}

#[test]
fn the_tab_strip_events_close_add_and_reorder_tabs_and_menus_change_nothing() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.open("a.md");
        let window = rig.window();
        let ids = keys(&window);
        assert_eq!(names(&window), [file("notes.md"), file("a.md")]);

        rig.act(ShellAction::Title(TitleEvent::Tabs(TabsEvent::Reordered {
            key: ids[1],
            from: 1,
            to: 0,
        })));
        assert_eq!(names(&window), [file("a.md"), file("notes.md")]);
        assert_eq!(active_key(&window), ids[1], "the active tab moves along");

        rig.act(ShellAction::Title(TitleEvent::Tabs(
            TabsEvent::CloseRequested(ids[1]),
        )));
        assert_eq!(names(&window), [file("notes.md")]);
        rig.act(ShellAction::Title(TitleEvent::Tabs(TabsEvent::NewTab)));
        assert_eq!(names(&window), [file("notes.md"), None]);

        rig.requests();
        rig.act(ShellAction::Title(TitleEvent::MenuRequested {
            menu: MenuKind::File,
            anchor: Point::new(1.0, 2.0),
        }));
        rig.act(ShellAction::Title(TitleEvent::Tabs(
            TabsEvent::ContextMenu {
                key: ids[0],
                at: Point::new(1.0, 2.0),
                menu: TabMenu {
                    can_close_others: false,
                    can_close_to_right: false,
                    has_path: true,
                },
            },
        )));
        assert_eq!(names(&window), [file("notes.md"), None]);
        assert!(rig.controller.take_request().is_none());
    });
}

#[test]
fn a_dragged_out_tab_becomes_its_own_window() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        let root = rig.work.clone();
        rig.controller.show_workspace(&first, &root);
        let only = active_key(&first);
        let torn = |key: u64| {
            ShellAction::Title(TitleEvent::Tabs(TabsEvent::TornOut {
                key,
                at: Point::new(0.0, 0.0),
            }))
        };

        // The only tab stays: a window needs one.
        rig.act(torn(only));
        assert_eq!(rig.controller.windows().len(), 1);

        rig.open("a.md");
        let a_key = active_key(&first);
        // A key that is not a tab of the window tears nothing out.
        rig.act(torn(9999));
        assert_eq!(rig.controller.windows().len(), 1);
        assert_eq!(names(&first), [file("notes.md"), file("a.md")]);

        rig.requests();
        rig.act(torn(a_key));
        let windows = rig.controller.windows();
        assert_eq!(windows.len(), 2);
        let fresh = &windows[1];
        assert_eq!(names(&first), [file("notes.md")]);
        assert_eq!(names(fresh), [file("a.md")]);
        assert_eq!(
            fresh.view.borrow().tabs()[0].workspace.as_deref(),
            Some(root.as_path())
        );
        assert_eq!(
            fresh.view.borrow().layout().size(),
            first.view.borrow().layout().size()
        );
        assert_eq!(rig.controller.active_window().unwrap().id, fresh.id);
        assert!(rig.requests().contains(&Request::NewWindow(fresh.id)));
    });
}

// ----- windows: new window, merge, launches ----------------------------------------------------

#[test]
fn merging_moves_the_tabs_of_every_other_window_into_the_active_one() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        assert_eq!(
            names(&second),
            [None],
            "the new window starts with an untitled tab"
        );
        assert_eq!(
            second.view.borrow().layout().size(),
            first.view.borrow().layout().size()
        );
        rig.controller.open_launch(&Launch {
            items: vec![LaunchItem::File(rig.work.join("a.md"))],
            new_window: true,
        });
        let third = Rc::clone(&rig.controller.windows()[2]);
        assert_eq!(names(&third), [file("a.md")]);
        assert_eq!(rig.controller.active_window().unwrap().id, third.id);

        rig.requests();
        assert!(handled(&rig.cmd_in(&first, CommandId::WindowMergeAll)));
        assert_eq!(rig.controller.windows().len(), 1);
        assert_eq!(names(&first), [file("notes.md"), None, file("a.md")]);
        let requests = rig.requests();
        assert!(requests.contains(&Request::CloseWindow(second.id)));
        assert!(requests.contains(&Request::CloseWindow(third.id)));
        assert_eq!(rig.controller.active_window().unwrap().id, first.id);
    });
}

#[test]
fn a_launch_adds_tabs_to_the_active_window_and_gives_folders_their_own() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        let folder = rig.work.join("sub");
        rig.ok();
        rig.controller.open_launch(&Launch {
            items: vec![
                LaunchItem::File(rig.work.join("a.md")),
                LaunchItem::Folder(folder.clone()),
                LaunchItem::File(rig.work.join("missing.md")),
            ],
            new_window: false,
        });
        assert_eq!(names(&first), [file("notes.md"), file("a.md")]);
        assert_eq!(rig.messages(), [gone_box(&[rig.work.join("missing.md")])]);
        let windows = rig.controller.windows();
        assert_eq!(windows.len(), 2);
        let fresh = &windows[1];
        assert_eq!(names(fresh), [None]);
        assert!(fresh.tree.borrow().is_some());
        assert_eq!(
            fresh.view.borrow().tabs()[0].workspace.as_deref(),
            Some(folder.as_path())
        );
        assert_eq!(rig.controller.active_window().unwrap().id, fresh.id);
    });
}

#[test]
fn the_files_of_a_launch_that_do_not_open_are_named_in_one_box() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        let gone = [rig.work.join("gone-1.md"), rig.work.join("gone-2.md")];
        rig.ok();
        rig.controller.open_launch(&Launch {
            items: vec![
                LaunchItem::File(gone[0].clone()),
                LaunchItem::File(rig.work.join("a.md")),
                LaunchItem::File(gone[1].clone()),
            ],
            new_window: false,
        });
        assert_eq!(names(&first), [file("notes.md"), file("a.md")]);
        assert_eq!(rig.messages(), [gone_box(&gone)]);
    });
}

#[test]
fn file_open_names_every_file_it_could_not_open_in_one_box() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let gone = [rig.work.join("gone-1.md"), rig.work.join("gone-2.md")];
        let picked = vec![gone[0].clone(), rig.work.join("b.md"), gone[1].clone()];
        let services = &rig.services;
        services.answer(DialogKind::OpenFile, Answer::Paths(picked));
        rig.ok();
        assert!(handled(&rig.cmd(CommandId::FileOpen)));
        assert_eq!(names(&window), [file("notes.md"), file("b.md")]);
        let boxes: Vec<String> = services
            .dialog_log()
            .into_iter()
            .filter(|dialog| dialog.kind == DialogKind::MessageBox)
            .map(|dialog| dialog.message)
            .collect();
        assert_eq!(boxes, [gone_box(&gone)]);
    });
}

#[test]
fn a_file_that_vanished_is_taken_off_the_recent_list_when_it_fails_to_open() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let recent = || -> Vec<PathBuf> {
            let items = rig
                .controller
                .docs()
                .env()
                .store
                .borrow()
                .recent_items(RecentKind::File)
                .unwrap();
            items.into_iter().map(|item| item.path).collect()
        };
        let a = rig.work.join("a.md");
        rig.open("a.md");
        let key = active_key(&window);
        assert!(recent().iter().any(|path| path.ends_with("a.md")));
        rig.controller.close_tab(&window, key);

        std::fs::remove_file(&a).unwrap();
        rig.ok();
        rig.controller.open_launch(&Launch {
            items: vec![LaunchItem::File(a.clone())],
            new_window: false,
        });
        assert_eq!(rig.messages(), [gone_box(&[a])]);
        let left = recent();
        assert!(left.iter().all(|path| !path.ends_with("a.md")), "{left:?}");
        assert!(
            left.iter().any(|path| path.ends_with("notes.md")),
            "{left:?}"
        );
    });
}

#[test]
fn a_new_window_launch_opens_a_window_even_without_files() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.controller.open_launch(&Launch {
            items: vec![LaunchItem::File(rig.work.join("b.md"))],
            new_window: true,
        });
        let windows = rig.controller.windows();
        assert_eq!(windows.len(), 2);
        assert_eq!(names(&windows[1]), [file("b.md")]);
        assert_eq!(names(&windows[0]), [file("notes.md")]);

        rig.controller.open_launch(&Launch {
            items: Vec::new(),
            new_window: true,
        });
        let windows = rig.controller.windows();
        assert_eq!(windows.len(), 3);
        assert_eq!(rig.controller.active_window().unwrap().id, windows[2].id);
    });
}

#[test]
fn a_launch_without_any_window_opens_one_only_for_files() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.controller.close_window(rig.id());
        assert!(rig.controller.windows().is_empty());
        rig.controller.open_launch(&Launch {
            items: vec![LaunchItem::Folder(rig.work.join("sub"))],
            new_window: false,
        });
        assert!(
            rig.controller.windows().is_empty(),
            "a folder alone has no window to join"
        );
        rig.controller.open_launch(&Launch {
            items: vec![LaunchItem::File(rig.work.join("a.md"))],
            new_window: false,
        });
        let windows = rig.controller.windows();
        assert_eq!(windows.len(), 1);
        assert_eq!(names(&windows[0]), [file("a.md")]);
        assert_eq!(rig.controller.active_window().unwrap().id, windows[0].id);
    });
}

// ----- startup plans ---------------------------------------------------------------------------

#[test]
fn a_startup_plan_restores_tabs_skips_what_is_gone_and_picks_the_active_window() {
    with_rig(NO_AUTOSAVE, |rig| {
        let sub = rig.work.join("sub");
        rig.controller
            .docs()
            .env()
            .store
            .borrow()
            .untitled_put("u-1", "restored draft\n", 10)
            .unwrap();
        let tab = |document: PlannedDocument, workspace: Option<PathBuf>| PlannedTab {
            document,
            workspace,
            requested: true,
        };
        let plan = StartupPlan {
            windows: vec![
                PlannedWindow {
                    placement: Some(WindowPlacement {
                        x: 5,
                        y: 6,
                        width: 700,
                        height: 500,
                        maximized: false,
                    }),
                    tabs: vec![
                        tab(PlannedDocument::File(rig.work.join("missing.md")), None),
                        tab(PlannedDocument::RestoredUntitled("u-1".to_owned()), None),
                        tab(PlannedDocument::RestoredUntitled("u-gone".to_owned()), None),
                        tab(
                            PlannedDocument::File(rig.work.join("a.md")),
                            Some(sub.clone()),
                        ),
                    ],
                    active_tab: Some(3),
                },
                PlannedWindow {
                    placement: None,
                    tabs: Vec::new(),
                    active_tab: None,
                },
                PlannedWindow {
                    placement: None,
                    tabs: vec![tab(PlannedDocument::File(rig.work.join("b.md")), None)],
                    active_tab: None,
                },
                PlannedWindow {
                    placement: None,
                    tabs: vec![
                        tab(PlannedDocument::NewUntitled, None),
                        tab(PlannedDocument::NewUntitled, None),
                    ],
                    active_tab: Some(0),
                },
            ],
            active_window: Some(2),
        };
        rig.ok();
        rig.controller.open_plan(&plan);
        assert_eq!(rig.messages(), [gone_box(&[rig.work.join("missing.md")])]);

        let windows = rig.controller.windows();
        assert_eq!(windows.len(), 5);
        let restored = &windows[1];
        assert_eq!(restored.placement.get().width, 700);
        assert_eq!(names(restored), [None, file("a.md")]);
        assert_eq!(
            restored.view.borrow().tabs()[0]
                .entry
                .document()
                .borrow()
                .text(),
            "restored draft\n"
        );
        assert_eq!(active_key(restored), keys(restored)[1]);
        assert!(
            restored.tree.borrow().is_some(),
            "the tab's workspace is shown"
        );

        assert_eq!(
            names(&windows[2]),
            [None],
            "an empty window gets an untitled tab"
        );
        assert_eq!(names(&windows[3]), [file("b.md")]);
        assert_eq!(
            windows[3].view.borrow().layout().mode(),
            ShellMode::EditorOnly,
            "a single file opens editor-only"
        );
        assert_eq!(names(&windows[4]), [None, None]);
        assert_eq!(windows[4].view.borrow().layout().mode(), ShellMode::Normal);
        assert_eq!(rig.controller.active_window().unwrap().id, windows[3].id);

        // A plan without an active window leaves the active window alone.
        rig.controller.open_plan(&StartupPlan::default());
        rig.controller.open_plan(&StartupPlan {
            windows: Vec::new(),
            active_window: Some(7),
        });
        assert_eq!(rig.controller.active_window().unwrap().id, windows[3].id);
        assert_eq!(rig.controller.windows().len(), 5);
    });
}

#[test]
fn a_startup_plan_names_every_file_it_could_not_open_in_one_box() {
    with_rig(NO_AUTOSAVE, |rig| {
        let gone = [
            rig.work.join("gone-1.md"),
            rig.work.join("gone-2.md"),
            rig.work.join("sub").join("gone-3.md"),
        ];
        let tab = |path: &Path| PlannedTab {
            document: PlannedDocument::File(path.to_path_buf()),
            workspace: None,
            requested: true,
        };
        let plan = StartupPlan {
            windows: vec![
                PlannedWindow {
                    placement: None,
                    tabs: vec![tab(&gone[0]), tab(&gone[1])],
                    active_tab: Some(0),
                },
                PlannedWindow {
                    placement: None,
                    tabs: vec![tab(&gone[2])],
                    active_tab: None,
                },
            ],
            active_window: Some(0),
        };
        rig.ok();
        rig.controller.open_plan(&plan);
        assert_eq!(rig.messages(), [gone_box(&gone)]);
        assert_eq!(rig.controller.windows().len(), 3);
    });
}

/// Starts from a stored session of one window that shows the files `names` of the work folder,
/// `active` being the active one, with a launch that names the files `launched`.
fn restore(rig: &Rig, names: &[&str], active: usize, launched: &[&str]) -> Rc<WindowCell> {
    let session = Session {
        windows: vec![SessionWindow {
            placement: WindowPlacement {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
                maximized: false,
            },
            tabs: names
                .iter()
                .map(|name| SessionTab {
                    document: TabDocument::File(rig.work.join(name)),
                    workspace: None,
                })
                .collect(),
            active_tab: Some(active),
        }],
        active_window: Some(0),
    };
    let launch = Launch {
        items: launched
            .iter()
            .map(|name| LaunchItem::File(rig.work.join(name)))
            .collect(),
        new_window: false,
    };
    let plan = plan_startup(StartupBehavior::RestoreSession, None, &session, &launch);
    rig.controller.open_plan(&plan);
    rig.controller.active_window().unwrap()
}

/// Whether the recent list has the file `name` of the work folder.
fn is_recent(rig: &Rig, name: &str) -> bool {
    let store = &rig.controller.docs().env().store;
    let items = store.borrow().recent_items(RecentKind::File).unwrap();
    items.iter().any(|item| item.path.ends_with(name))
}

#[test]
fn a_restored_tab_whose_file_is_gone_is_dropped_without_a_message() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.open("d.md");
        rig.controller.close_tab(&window, active_key(&window));
        std::fs::remove_file(rig.work.join("d.md")).unwrap();
        assert!(is_recent(rig, "d.md"));
        let cell = restore(rig, &["d.md"], 0, &["a.md"]);
        assert!(rig.messages().is_empty(), "the file asked for opened");
        assert_eq!(names(&cell), [file("a.md")]);
        assert!(!is_recent(rig, "d.md"));
    });
}

#[test]
fn the_neighbour_of_an_active_restored_tab_whose_file_is_gone_becomes_active() {
    with_rig(NO_AUTOSAVE, |rig| {
        let cell = restore(rig, &["a.md", "gone.md", "b.md", "d.md"], 1, &[]);
        assert_eq!(names(&cell), [file("a.md"), file("b.md"), file("d.md")]);
        assert_eq!(active_key(&cell), keys(&cell)[1], "the next tab");
        let cell = restore(rig, &["a.md", "b.md", "gone.md"], 2, &[]);
        assert_eq!(names(&cell), [file("a.md"), file("b.md")]);
        assert_eq!(active_key(&cell), keys(&cell)[1], "the last tab");
        assert!(rig.messages().is_empty());
    });
}

#[test]
fn a_restored_window_without_any_file_left_gets_an_untitled_tab() {
    with_rig(NO_AUTOSAVE, |rig| {
        let cell = restore(rig, &["gone-1.md", "gone-2.md"], 1, &[]);
        assert!(rig.messages().is_empty());
        assert_eq!(names(&cell), [None]);
        assert!(entry_of(&cell).is_pristine_untitled());
    });
}

#[test]
fn a_restored_file_that_exists_but_cannot_be_read_is_reported() {
    with_rig(NO_AUTOSAVE, |rig| {
        let locked = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(rig.work.join("b.md"))
            .unwrap();
        rig.ok();
        let cell = restore(rig, &["a.md", "b.md", "gone.md"], 0, &[]);
        drop(locked);
        assert_eq!(
            rig.messages(),
            [format!(
                "The file could not be opened:\n\n{}: {}",
                rig.work.join("b.md").display(),
                text_of("app-error-file")
            )]
        );
        assert_eq!(names(&cell), [file("a.md")]);
    });
}

#[test]
fn a_missing_file_the_launch_names_is_reported_also_when_the_session_has_it() {
    with_rig(NO_AUTOSAVE, |rig| {
        let reported = gone_box(&[rig.work.join("gone.md")]);
        rig.ok();
        let cell = restore(rig, &["gone.md", "a.md"], 1, &["GONE.md"]);
        assert_eq!(rig.messages(), std::slice::from_ref(&reported));
        assert_eq!(names(&cell), [file("a.md")]);
        rig.ok();
        restore(rig, &["a.md"], 0, &["gone.md"]);
        assert_eq!(rig.messages(), [reported.clone(), reported]);
    });
}

#[test]
fn a_startup_plan_shows_a_file_once_per_window_without_leaking_a_user_of_it() {
    with_rig(NO_AUTOSAVE, |rig| {
        let a = rig.work.join("a.md");
        let b = rig.work.join("b.md");
        let tab = |path: &Path| PlannedTab {
            document: PlannedDocument::File(path.to_path_buf()),
            workspace: None,
            requested: false,
        };
        let plan = StartupPlan {
            windows: vec![PlannedWindow {
                placement: None,
                tabs: vec![tab(&a), tab(&b), tab(&a)],
                active_tab: Some(2),
            }],
            active_window: Some(0),
        };
        rig.controller.open_plan(&plan);
        assert!(rig.messages().is_empty());
        let restored = Rc::clone(&rig.controller.windows()[1]);
        assert_eq!(names(&restored), [file("a.md"), file("b.md")]);
        assert_eq!(
            active_key(&restored),
            keys(&restored)[0],
            "the repeated tab activates the tab that shows the file"
        );

        rig.controller.close_tab(&restored, keys(&restored)[0]);
        assert!(
            rig.controller.docs().find(&a).is_none(),
            "closing its only tab closes the document"
        );
        assert!(rig.controller.docs().find(&b).is_some());
    });
}

// ----- zoom ------------------------------------------------------------------------------------

#[test]
fn the_zoom_is_clamped_and_follows_every_window_and_the_zoom_commands() {
    with_rig(NO_AUTOSAVE, |rig| {
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let windows = rig.controller.windows();
        let key = active_key(&windows[0]);
        rig.act(ShellAction::Editor(key, EditorEvent::ZoomChanged(500)));
        assert_eq!(rig.zoom(), 400);
        for window in &windows {
            assert_eq!(window.view.borrow().tabs()[0].editor.zoom_percent(), 400);
        }
        rig.controller.set_zoom(10);
        assert_eq!(rig.zoom(), 50);
        for window in &windows {
            assert_eq!(window.view.borrow().tabs()[0].editor.zoom_percent(), 50);
        }
        assert!(handled(&rig.cmd(CommandId::ViewZoomReset)));
        assert_eq!(rig.zoom(), 100);
        assert!(handled(&rig.cmd(CommandId::ViewZoomIn)));
        assert_eq!(rig.zoom(), 110);
        assert!(handled(&rig.cmd(CommandId::ViewZoomOut)));
        assert!(handled(&rig.cmd(CommandId::ViewZoomOut)));
        assert_eq!(rig.zoom(), 90);
        assert_eq!(windows[1].view.borrow().tabs()[0].editor.zoom_percent(), 90);
    });
}

// ----- links in the editor ---------------------------------------------------------------------

#[test]
fn links_open_the_browser_documents_and_files_in_the_documents_folder() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let key = active_key(&window);
        let link = |url: &str| {
            ShellAction::Editor(
                key,
                EditorEvent::LinkActivated(LinkTarget::Url(url.to_owned())),
            )
        };
        rig.act(link("https://example.com/a"));
        rig.act(link("http://example.com/b"));
        rig.act(link("mailto:someone@example.com"));
        assert_eq!(
            rig.services.shell_log(),
            [
                ShellRecord::OpenUrl("https://example.com/a".to_owned()),
                ShellRecord::OpenUrl("http://example.com/b".to_owned()),
                ShellRecord::OpenUrl("mailto:someone@example.com".to_owned())
            ]
        );
        assert_eq!(names(&window), [file("notes.md")]);

        rig.act(link("a.md#needle"));
        assert_eq!(names(&window), [file("notes.md"), file("a.md")]);
        rig.act(link("c.markdown"));
        rig.act(link("Upper.MD"));
        assert_eq!(
            names(&window),
            [
                file("notes.md"),
                file("a.md"),
                file("c.markdown"),
                file("Upper.MD")
            ]
        );
        // A document that is open already is activated, not opened a second time.
        let a_key = keys(&window)[1];
        assert_ne!(active_key(&window), a_key);
        rig.act(link("a.md"));
        assert_eq!(names(&window).len(), 4);
        assert_eq!(active_key(&window), a_key);

        // Text opens in the app next to the document, and so does a document at an absolute
        // path.
        std::fs::write(rig.work.join("notes.txt"), "text\n").unwrap();
        let absolute_markdown = rig.work.join("d.md").to_string_lossy().into_owned();
        rig.act(link("notes.txt"));
        rig.act(link(&absolute_markdown));
        assert_eq!(names(&window)[4..], [file("notes.txt"), file("d.md")]);
        // A missing document is reported, by name.
        let missing = rig.entry().path().unwrap().with_file_name("missing.md");
        rig.ok();
        rig.act(link("missing.md"));
        assert_eq!(rig.messages(), [gone_box(&[missing])]);
        assert_eq!(names(&window).len(), 6);
        assert_eq!(
            rig.services.shell_log().len(),
            3,
            "only the web links so far"
        );

        // Other files go to their default app from the document's folder and below.
        std::fs::write(rig.work.join("sub").join("pic.png"), "png").unwrap();
        rig.act(link("pic.png"));
        rig.act(link("sub/pic.png"));
        assert_eq!(
            rig.services.shell_log()[3..],
            [
                ShellRecord::OpenPath(rig.work.join("pic.png")),
                ShellRecord::OpenPath(rig.work.join("sub").join("pic.png"))
            ]
        );
        assert_eq!(names(&window).len(), 6);

        // Everything else is ignored: no tab, no error, nothing for the shell. The fake shell
        // does not apply the real one's refusals, so each of these must stop in the controller.
        let outside = rig.work.parent().unwrap().join("outside.png");
        std::fs::write(&outside, "png").unwrap();
        std::fs::write(rig.work.join("tool.exe"), "MZ").unwrap();
        let absolute_picture = rig.work.join("pic.png").to_string_lossy().into_owned();
        let ignored = [
            // Executable content, also behind the dots Windows strips from the name.
            "tool.exe",
            "tool.exe.",
            // A picture outside the document's folder, by `..`, absolute path and share.
            "../outside.png",
            absolute_picture.as_str(),
            "//host/share/r.pdf",
            r"\\host\share\r.pdf",
            // Other schemes, and names that are no file.
            "file:///C:/x.md",
            "foo:bar.pdf",
            "ms-settings:display.pdf",
            "javascript:alert(1)",
            "readme",
        ];
        let log = rig.services.shell_log();
        let tabs = names(&window);
        let messages = rig.messages();
        for target in ignored {
            rig.act(link(target));
            assert_eq!(
                rig.services.shell_log(),
                log,
                "{target:?} reaches the shell"
            );
            assert_eq!(names(&window), tabs, "{target:?} opens a tab");
            assert_eq!(rig.messages(), messages, "{target:?} shows an error");
        }

        // An untitled document has no folder to resolve the link in.
        assert!(handled(&rig.cmd(CommandId::TabNew)));
        rig.act(link("b.md"));
        assert_eq!(names(&window).len(), tabs.len() + 1);
    });
}

// ----- unsaved changes, closing tabs and windows ------------------------------------------------

/// Closing the active tab of `window` asks about its unsaved changes: Cancel keeps the tab and
/// Don't save closes it.
fn closing_asks(rig: &Rig, window: &Rc<WindowCell>) {
    let key = active_key(window);
    let tabs = keys(window).len();
    let name = entry_of(window).title(rig.controller.i18n());
    let before = rig.asked(&name);

    rig.answer(MessageBoxResult::Cancel);
    let outcome = rig.controller.close_tab(window, key);
    assert_eq!(outcome, CloseOutcome::Cancelled);
    assert_eq!(keys(window).len(), tabs);

    rig.answer(MessageBoxResult::DontSave);
    let outcome = rig.controller.close_tab(window, key);
    assert_eq!(outcome, CloseOutcome::Closed);
    assert_eq!(keys(window).len(), tabs - 1);
    assert_eq!(rig.asked(&name), before + 2);
}

#[test]
fn a_failing_autosave_is_reported_once_and_closing_asks_what_to_do_with_the_changes() {
    with_rig("{}", |rig| {
        rig.open("a.md");
        let window = rig.window();
        let ids = keys(&window);
        let a_path = rig.work.join("a.md");
        let name = entry_of(&window).title(rig.controller.i18n());
        // The file turns read-only behind the document's back.
        set_readonly(&a_path, true);
        rig.set_text("changed\n");

        // Leaving the tab writes the document and shows the failure.
        rig.ok();
        rig.activate(ids[0]);
        assert_eq!(rig.messages(), [text_of("app-error-read-only")]);
        assert_eq!(active_key(&window), ids[0]);

        // The same failure of the same document is not shown again.
        rig.activate(ids[1]);
        rig.activate(ids[0]);
        rig.activate(ids[1]);
        assert_eq!(rig.messages().len(), 1);

        // Closing asks instead: Cancel keeps the tab, Save shows why it fails, Don't save drops
        // the changes.
        rig.answer(MessageBoxResult::Cancel);
        let outcome = rig.controller.close_tab(&window, ids[1]);
        assert_eq!(outcome, CloseOutcome::Cancelled);
        rig.answer(MessageBoxResult::Save);
        rig.ok();
        let outcome = rig.controller.close_tab(&window, ids[1]);
        assert_eq!(outcome, CloseOutcome::Cancelled);
        assert_eq!(names(&window), [file("notes.md"), file("a.md")]);
        let messages = rig.messages();
        assert_eq!(messages.last(), Some(&text_of("app-error-read-only")));
        rig.answer(MessageBoxResult::DontSave);
        let outcome = rig.controller.close_tab(&window, ids[1]);
        assert_eq!(outcome, CloseOutcome::Closed);
        assert_eq!(names(&window), [file("notes.md")]);
        assert_eq!(rig.asked(&name), 3);

        set_readonly(&a_path, false);
        let on_disk = std::fs::read_to_string(&a_path).unwrap();
        assert_eq!(on_disk, "# A\nfind the needle\n");
    });
}

#[test]
fn closing_an_untitled_tab_with_text_asks_even_though_autosave_is_on() {
    with_rig("{}", |rig| {
        let window = rig.window();
        assert!(handled(&rig.cmd(CommandId::TabNew)));
        rig.set_text("draft\n");
        let key = active_key(&window);
        let name = entry_of(&window).title(rig.controller.i18n());
        assert_eq!(dots(&window), [false, true]);

        rig.answer(MessageBoxResult::Cancel);
        let outcome = rig.controller.close_tab(&window, key);
        assert_eq!(outcome, CloseOutcome::Cancelled);
        assert_eq!(names(&window), [file("notes.md"), None]);
        assert_eq!(rig.asked(&name), 1);

        let target = rig.work.join("draft.md");
        rig.answer(MessageBoxResult::Save);
        rig.pick_save_target(&target);
        let outcome = rig.controller.close_tab(&window, key);
        assert_eq!(outcome, CloseOutcome::Closed);
        assert_eq!(names(&window), [file("notes.md")]);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "draft\n");

        assert!(handled(&rig.cmd(CommandId::TabNew)));
        rig.set_text("again\n");
        let key = active_key(&window);
        rig.answer(MessageBoxResult::DontSave);
        let outcome = rig.controller.close_tab(&window, key);
        assert_eq!(outcome, CloseOutcome::Closed);
        assert_eq!(names(&window), [file("notes.md")]);
    });
}

#[test]
fn documents_autosave_cannot_write_show_the_dot_and_ask_when_closed() {
    with_rig("{}", |rig| {
        let window = rig.window();
        std::fs::write(rig.work.join("w.docx"), word_document()).unwrap();

        // A read-only file.
        let read_only = rig.work.join("a.md");
        set_readonly(&read_only, true);
        rig.open("a.md");
        rig.set_text("changed\n");
        assert_eq!(dots(&window), [false, true]);
        closing_asks(rig, &window);
        set_readonly(&read_only, false);

        // A document imported from Word is written by its converter on request only.
        rig.open("w.docx");
        rig.set_text("changed\n");
        assert_eq!(dots(&window), [false, true]);
        closing_asks(rig, &window);

        // The file changed on disk while the document has unsaved edits.
        rig.open("b.md");
        rig.set_text("mine\n");
        std::fs::write(rig.work.join("b.md"), "theirs, and more\n").unwrap();
        rig.controller.check_external_changes(window.id);
        assert_eq!(dots(&window), [false, true]);
        closing_asks(rig, &window);

        // The file was deleted.
        rig.open("c.markdown");
        rig.set_text("mine\n");
        std::fs::remove_file(rig.work.join("c.markdown")).unwrap();
        rig.controller.check_external_changes(window.id);
        assert_eq!(dots(&window), [false, true]);
        closing_asks(rig, &window);

        // A document autosave writes shows no dot and closes without a question.
        rig.open("d.md");
        rig.set_text("x\n");
        assert_eq!(dots(&window), [false, false]);
        let outcome = rig.controller.close_tab(&window, active_key(&window));
        assert_eq!(outcome, CloseOutcome::Closed);
        let on_disk = std::fs::read_to_string(rig.work.join("d.md")).unwrap();
        assert_eq!(on_disk, "x\n");
    });
}

#[test]
fn a_read_only_file_is_read_only_to_assistive_technology() {
    with_rig("{}", |rig| {
        let window = rig.window();
        let read_only = || {
            let engine = MonoTextEngine::default();
            let mut view = window.view.borrow_mut();
            view.paint(&mut RecordingCanvas::new(), &engine, false);
            view.access_tree(&engine, "SS Writer")
                .nodes()
                .iter()
                .find(|node| node.role == Role::Document)
                .expect("the editor's node")
                .state
                .read_only
        };
        assert!(!read_only());
        let path = rig.work.join("a.md");
        set_readonly(&path, true);
        rig.open("a.md");
        assert!(read_only());
        set_readonly(&path, false);
    });
}

#[test]
fn a_deactivated_window_writes_its_own_documents_at_once() {
    with_rig("{}", |rig| {
        let first = rig.window();
        rig.open("a.md");
        edit(&entry_of(&first), "a edited\n");
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        let b_path = rig.work.join("b.md");
        rig.controller.open_file(&second, &b_path).unwrap();
        edit(&entry_of(&second), "b edited\n");
        let disk = |name: &str| std::fs::read_to_string(rig.work.join(name)).unwrap();

        rig.controller.window_deactivated(WindowId(999));
        assert_eq!(disk("a.md"), "# A\nfind the needle\n");
        assert_eq!(disk("b.md"), "# B\n");

        rig.controller.window_deactivated(second.id);
        assert_eq!(disk("a.md"), "# A\nfind the needle\n");
        assert_eq!(disk("b.md"), "b edited\n");

        rig.controller.window_deactivated(first.id);
        assert_eq!(disk("a.md"), "a edited\n");
    });
}

#[test]
fn a_tab_switch_or_a_deactivated_window_neither_waits_for_nor_reports_a_held_file() {
    with_rig("{}", |rig| {
        let window = rig.window();
        rig.open("a.md");
        let entry = entry_of(&window);
        edit(&entry, "a edited\n");
        let path = rig.work.join("a.md");
        // Another program has the file open without sharing it; an unexpected box would fail
        // the rig, so the lock goes unreported.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(handled(&rig.cmd(CommandId::TabNext)));
        assert!(
            entry.is_dirty(),
            "the tab switch leaves it to the autosave timer"
        );
        rig.controller.window_deactivated(window.id);
        assert!(entry.is_dirty(), "left to the autosave timer");
        drop(lock);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "# A\nfind the needle\n"
        );

        rig.controller.window_deactivated(window.id);
        assert!(!entry.is_dirty());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "a edited\n");
    });
}

#[test]
fn closing_a_tab_with_unsaved_changes_asks_and_saves_or_discards() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let key = active_key(&window);
        let notes = rig.work.join("notes.md");
        assert_eq!(
            rig.controller.close_tab(&window, 9999),
            CloseOutcome::Closed
        );
        assert_eq!(names(&window), [file("notes.md")]);

        rig.set_text("edited\n");
        rig.answer(MessageBoxResult::Cancel);
        assert_eq!(
            rig.controller.close_tab(&window, key),
            CloseOutcome::Cancelled
        );
        assert_eq!(names(&window), [file("notes.md")]);

        // "Save" fails: the error is shown and the tab stays.
        set_readonly(&notes, true);
        rig.answer(MessageBoxResult::Save);
        rig.ok();
        assert_eq!(
            rig.controller.close_tab(&window, key),
            CloseOutcome::Cancelled
        );
        assert_eq!(
            rig.messages().last().unwrap(),
            &text_of("app-error-read-only")
        );
        set_readonly(&notes, false);
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "# Notes\n");

        // "Save" works: the file is written and the last tab is replaced by an empty one.
        rig.answer(MessageBoxResult::Save);
        assert_eq!(rig.controller.close_tab(&window, key), CloseOutcome::Closed);
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "edited\n");
        assert_eq!(names(&window), [None]);

        // "Save" of an untitled document asks for a file; cancelling that keeps the tab.
        rig.set_text("draft\n");
        let untitled = active_key(&window);
        rig.answer(MessageBoxResult::Save);
        rig.services.answer(DialogKind::SaveFile, Answer::Cancel);
        assert_eq!(
            rig.controller.close_tab(&window, untitled),
            CloseOutcome::Cancelled
        );
        rig.answer(MessageBoxResult::DontSave);
        assert_eq!(
            rig.controller.close_tab(&window, untitled),
            CloseOutcome::Closed
        );
        assert_eq!(names(&window), [None]);
        assert_eq!(rig.text(), "");
    });
}

#[test]
fn a_tab_that_vanishes_while_the_question_is_open_is_just_closed() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.open("a.md");
        let window = rig.window();
        let key = active_key(&window);
        rig.set_text("edited\n");
        let target = Rc::clone(&window);
        *rig.hook.borrow_mut() = Some(Box::new(move || {
            target.view.borrow_mut().close_tab(key);
        }));
        rig.answer(MessageBoxResult::DontSave);
        assert_eq!(rig.controller.close_tab(&window, key), CloseOutcome::Closed);
        assert_eq!(names(&window), [file("notes.md")]);
    });
}

#[test]
fn the_last_tab_of_a_second_window_closes_that_window() {
    with_rig(NO_AUTOSAVE, |rig| {
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        let key = active_key(&second);
        rig.requests();
        assert_eq!(rig.controller.close_tab(&second, key), CloseOutcome::Closed);
        assert_eq!(rig.controller.windows().len(), 1);
        assert!(rig.requests().contains(&Request::CloseWindow(second.id)));
    });
}

#[test]
fn closing_a_window_asks_about_every_tab_until_one_is_cancelled() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.set_text("notes edited\n");
        rig.open("a.md");
        rig.set_text("a edited\n");
        let id = window.id;

        rig.answer(MessageBoxResult::DontSave);
        rig.answer(MessageBoxResult::Cancel);
        assert!(!rig.controller.request_close_window(id));
        assert_eq!(names(&window).len(), 2);

        rig.answer(MessageBoxResult::DontSave);
        rig.answer(MessageBoxResult::DontSave);
        assert!(rig.controller.request_close_window(id));
    });
}

#[test]
fn a_document_shown_in_two_windows_is_asked_about_when_the_last_window_goes() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        rig.open("a.md");
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        let a_path = rig.work.join("a.md");
        rig.controller.open_file(&second, &a_path).unwrap();
        let entry = entry_of(&first);
        assert_eq!(entry.users(), 2);
        edit(&entry, "edited\n");
        let name = entry.title(rig.controller.i18n());

        // The other window keeps the document open: closing either window asks nothing.
        assert!(rig.controller.request_close_window(first.id));
        assert!(rig.controller.request_close_window(second.id));
        assert!(rig.messages().is_empty());

        // Closing both asks once.
        let both = [first.id, second.id];
        rig.answer(MessageBoxResult::Cancel);
        assert!(!rig.controller.request_close_windows(&both));
        assert_eq!(rig.asked(&name), 1);
        rig.answer(MessageBoxResult::DontSave);
        assert!(rig.controller.request_close_windows(&both));
        assert_eq!(rig.asked(&name), 2);
    });
}

#[test]
fn two_tabs_of_one_document_are_asked_about_once() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        rig.open("a.md");
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        let a_path = rig.work.join("a.md");
        rig.controller.open_file(&second, &a_path).unwrap();
        let entry = entry_of(&first);
        edit(&entry, "edited\n");
        let name = entry.title(rig.controller.i18n());
        // Merging puts both tabs into one window (the file replaced the second window's
        // untitled tab).
        assert!(handled(&rig.cmd_in(&first, CommandId::WindowMergeAll)));
        assert_eq!(
            names(&first),
            [file("notes.md"), file("a.md"), file("a.md")]
        );
        let tabs = keys(&first);

        rig.answer(MessageBoxResult::DontSave);
        assert!(rig.controller.request_close_window(first.id));
        assert_eq!(rig.asked(&name), 1);

        // A tab whose document another tab shows closes without a question.
        let outcome = rig.controller.close_tab(&first, tabs[2]);
        assert_eq!(outcome, CloseOutcome::Closed);
        assert_eq!(entry.users(), 1);
        assert_eq!(rig.asked(&name), 1);
        rig.answer(MessageBoxResult::Cancel);
        let outcome = rig.controller.close_tab(&first, tabs[1]);
        assert_eq!(outcome, CloseOutcome::Cancelled);
        assert_eq!(rig.asked(&name), 2);
    });
}

#[test]
fn quitting_keeps_untitled_buffers_for_the_session_without_asking() {
    with_rig("{}", |rig| {
        let window = rig.window();
        assert!(handled(&rig.cmd(CommandId::TabNew)));
        rig.set_text("draft\n");
        let name = entry_of(&window).title(rig.controller.i18n());

        // The last window goes: the session stores the buffer.
        assert!(rig.controller.request_close_window(window.id));
        assert!(rig.messages().is_empty());

        // Another window stays: the buffer is lost with this one.
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        rig.answer(MessageBoxResult::Cancel);
        assert!(!rig.controller.request_close_window(window.id));
        assert_eq!(rig.asked(&name), 1);

        // Exit closes both.
        let both = [window.id, second.id];
        assert!(rig.controller.request_close_windows(&both));
        assert_eq!(rig.asked(&name), 1);
    });
}

#[test]
fn quitting_asks_about_untitled_buffers_when_the_session_is_not_restored() {
    with_rig(r#"{"general":{"on_startup":"new_document"}}"#, |rig| {
        let window = rig.window();
        assert!(handled(&rig.cmd(CommandId::TabNew)));
        rig.set_text("draft\n");
        let name = entry_of(&window).title(rig.controller.i18n());

        rig.answer(MessageBoxResult::Cancel);
        assert!(!rig.controller.request_close_window(window.id));
        assert_eq!(rig.asked(&name), 1);
        rig.answer(MessageBoxResult::DontSave);
        assert!(rig.controller.request_close_window(window.id));
        assert_eq!(rig.asked(&name), 2);
    });
}

// ----- tab commands ----------------------------------------------------------------------------

#[test]
fn tab_commands_cycle_close_and_reopen_tabs_and_copy_or_reveal_the_path() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        // One tab: nothing to switch to.
        assert!(handled(&rig.cmd(CommandId::TabNext)));
        assert_eq!(names(&window), [file("notes.md")]);
        assert!(handled(&rig.cmd(CommandId::TabReopenClosed)));
        assert_eq!(names(&window).len(), 1, "nothing was closed yet");

        rig.open("a.md");
        rig.open("b.md");
        let ids = keys(&window);
        assert_eq!(active_key(&window), ids[2]);
        assert!(handled(&rig.cmd(CommandId::TabNext)));
        assert_eq!(active_key(&window), ids[0], "wraps to the first tab");
        assert!(handled(&rig.cmd(CommandId::TabPrevious)));
        assert_eq!(active_key(&window), ids[2], "wraps to the last tab");
        assert!(handled(&rig.cmd(CommandId::TabPrevious)));
        assert_eq!(active_key(&window), ids[1]);

        let a_path = rig.work.join("a.md");
        assert!(handled(&rig.cmd(CommandId::TabCopyPath)));
        let copied = rig
            .clipboard
            .borrow()
            .text()
            .unwrap()
            .expect("a path was copied");
        assert!(copied.ends_with("a.md"), "{copied}");
        assert!(handled(&rig.cmd(CommandId::TabRevealInExplorer)));
        let revealed = rig.services.shell_log();
        assert_eq!(revealed.len(), 1);
        assert!(
            matches!(&revealed[0], ShellRecord::Reveal(path) if path.ends_with("a.md")),
            "{revealed:?} for {}",
            a_path.display()
        );

        assert!(handled(&rig.cmd(CommandId::TabCloseToRight)));
        assert_eq!(names(&window), [file("notes.md"), file("a.md")]);
        assert!(handled(&rig.cmd(CommandId::TabReopenClosed)));
        assert_eq!(
            names(&window),
            [file("notes.md"), file("a.md"), file("b.md")]
        );
        let b_key = active_key(&window);
        assert_eq!(b_key, *keys(&window).last().unwrap());

        assert!(handled(&rig.cmd(CommandId::TabCloseOthers)));
        assert_eq!(names(&window), [file("b.md")]);
        for expected in [2, 3, 3] {
            assert!(handled(&rig.cmd(CommandId::TabReopenClosed)));
            assert_eq!(names(&window).len(), expected);
        }

        // An untitled document has no path to copy or reveal.
        assert!(handled(&rig.cmd(CommandId::TabNew)));
        assert!(handled(&rig.cmd(CommandId::TabCopyPath)));
        assert!(handled(&rig.cmd(CommandId::TabRevealInExplorer)));
        assert_eq!(rig.clipboard.borrow().text().unwrap().unwrap(), copied);
        assert_eq!(rig.services.shell_log().len(), 1);
    });
}

#[test]
fn a_window_without_tabs_ignores_tab_commands() {
    with_rig(NO_AUTOSAVE, |rig| {
        let empty = rig.empty_window();
        for command in [
            CommandId::TabClose,
            CommandId::TabCloseOthers,
            CommandId::TabCloseToRight,
            CommandId::TabNext,
            CommandId::TabCopyPath,
            CommandId::TabRevealInExplorer,
        ] {
            assert!(handled(&rig.cmd_in(&empty, command)), "{command}");
        }
        rig.controller.handle_action(
            empty.id,
            ShellAction::Title(TitleEvent::Tabs(TabsEvent::Activated(5))),
        );
        assert!(empty.view.borrow().tabs().is_empty());
        assert_eq!(rig.controller.windows().len(), 2);
        assert!(rig.services.shell_log().is_empty());
        assert!(rig.clipboard.borrow().text().unwrap().is_none());
    });
}

// ----- the workspace of a window ---------------------------------------------------------------

#[test]
fn showing_a_workspace_follows_the_sidebar_state_and_reports_missing_folders() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        let root = rig.work.clone();
        // Editor-only mode returns to the normal one.
        rig.controller.show_workspace(&first, &root);
        assert_eq!(first.view.borrow().layout().mode(), ShellMode::Normal);
        assert!(first.view.borrow().layout().sidebar_visible());
        assert_eq!(
            first.view.borrow().tabs()[0].workspace.as_deref(),
            Some(root.as_path())
        );
        // A hidden sidebar is shown, a shown one stays.
        first
            .view
            .borrow_mut()
            .layout_mut()
            .set_sidebar_visible(false);
        rig.controller.show_workspace(&first, &root);
        assert!(first.view.borrow().layout().sidebar_visible());
        rig.controller.show_workspace(&first, &root);
        assert!(first.view.borrow().layout().sidebar_visible());

        // A window without a tab has no tab to remember the folder.
        let empty = rig.empty_window();
        rig.controller.show_workspace(&empty, &root);
        assert!(empty.tree.borrow().is_some());

        let missing = root.join("nowhere");
        let other = rig.empty_window();
        rig.ok();
        rig.controller.show_workspace(&other, &missing);
        assert!(other.tree.borrow().is_none());
        let log = rig.services.dialog_log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].title, text_of("window-error-title"));
        assert_eq!(
            log[0].message,
            localizer_for("en").format(
                "window-folder-missing",
                &[("path", Arg::Str(&missing.to_string_lossy()))]
            )
        );
    });
}

#[test]
fn the_sidebar_opens_files_and_ignores_other_events() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let root = rig.work.clone();
        rig.controller.show_workspace(&window, &root);
        window.view.borrow_mut().paint(
            &mut RecordingCanvas::new(),
            &MonoTextEngine::default(),
            false,
        );
        let (b_key, png_key) = {
            let view = window.view.borrow();
            let sidebar = view.sidebar().expect("a sidebar");
            let rows = sidebar.row_names();
            let key = |name: &str| {
                let index = rows.iter().position(|row| row == name).expect(name);
                sidebar.row_key(index).unwrap()
            };
            // The tree hides the extensions by default.
            (key("b"), key("pic"))
        };
        rig.act(ShellAction::Sidebar(SidebarEvent::Selected(b_key)));
        rig.act(ShellAction::Sidebar(SidebarEvent::Open {
            key: 99_999,
            new_tab: false,
        }));
        assert_eq!(names(&window), [file("notes.md")]);
        rig.act(ShellAction::Sidebar(SidebarEvent::Open {
            key: b_key,
            new_tab: false,
        }));
        assert_eq!(names(&window), [file("notes.md"), file("b.md")]);
        rig.act(ShellAction::Sidebar(SidebarEvent::Open {
            key: png_key,
            new_tab: true,
        }));
        let log = rig.services.shell_log();
        assert_eq!(log.len(), 1);
        assert!(
            matches!(&log[0], ShellRecord::OpenPath(path) if path.ends_with("pic.png")),
            "{log:?}"
        );
        assert_eq!(names(&window).len(), 2);
    });
}

// ----- view commands ---------------------------------------------------------------------------

#[test]
fn view_commands_toggle_the_panes_and_modes() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        // A window starts with the sidebar hidden. In the editor-only window of a single file
        // the first toggle shows the folder of the file, the second hides the sidebar, the
        // third shows the folder that is already loaded.
        assert!(!window.view.borrow().layout().sidebar_visible());
        assert!(window.tree.borrow().is_none());
        assert!(handled(&rig.cmd(CommandId::ViewToggleSidebar)));
        assert_eq!(window.view.borrow().layout().mode(), ShellMode::Normal);
        assert!(window.view.borrow().layout().sidebar_visible());
        assert!(window.tree.borrow().is_some());
        let parent = rig.entry().path().unwrap().parent().unwrap().to_path_buf();
        assert_eq!(
            window.view.borrow().tabs()[0].workspace.as_deref(),
            Some(parent.as_path())
        );
        assert!(handled(&rig.cmd(CommandId::ViewToggleSidebar)));
        assert!(!window.view.borrow().layout().sidebar_visible());
        assert!(handled(&rig.cmd(CommandId::ViewToggleSidebar)));
        assert!(window.view.borrow().layout().sidebar_visible());

        // An untitled document has no folder to show: the sidebar just toggles.
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        assert!(!second.view.borrow().layout().sidebar_visible());
        assert!(handled(&rig.cmd_in(&second, CommandId::ViewToggleSidebar)));
        assert!(second.view.borrow().layout().sidebar_visible());
        assert!(second.tree.borrow().is_none());
        assert!(handled(&rig.cmd_in(&second, CommandId::ViewToggleSidebar)));
        assert!(!second.view.borrow().layout().sidebar_visible());

        assert!(handled(&rig.cmd(CommandId::ViewToggleInspector)));
        assert!(window.view.borrow().layout().inspector_visible());
        assert!(handled(&rig.cmd(CommandId::ViewToggleStatusBar)));
        assert!(!window.view.borrow().layout().status_bar_visible());
        assert!(handled(&rig.cmd(CommandId::ViewToggleFormatPill)));
        assert!(!window.view.borrow().titlebar().pill_visible());

        for (command, mode) in [
            (CommandId::ViewZenMode, ShellMode::Zen),
            (CommandId::ViewFullScreen, ShellMode::FullScreen),
        ] {
            assert!(handled(&rig.cmd(command)));
            assert_eq!(window.view.borrow().layout().mode(), mode);
            assert!(handled(&rig.cmd(command)));
            assert_eq!(window.view.borrow().layout().mode(), ShellMode::Normal);
        }

        let pane = window.view.borrow().focused_pane();
        assert!(handled(&rig.cmd(CommandId::ViewNextPane)));
        assert_ne!(window.view.borrow().focused_pane(), pane);

        assert!(!window.view.borrow().tabs()[0].editor.typewriter());
        assert!(handled(&rig.cmd(CommandId::ViewTypewriterMode)));
        assert!(window.view.borrow().tabs()[0].editor.typewriter());
    });
}

#[test]
fn the_link_command_opens_the_link_popup_and_unhandled_commands_are_reported() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        assert!(!window.view.borrow().overlays().link_visible());
        assert!(handled(&rig.cmd(CommandId::FormatLink)));
        assert!(window.view.borrow().overlays().link_visible());
        assert!(matches!(
            rig.cmd(CommandId::SidebarRename),
            Dispatch::Unhandled
        ));
    });
}

const OUTLINE: &str = "# One\n\nbody one\n\n# Two\n\nbody two\n";

#[test]
fn folding_commands_chevrons_and_search_hits_fold_and_unfold_sections() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.set_text(OUTLINE);
        let window = rig.window();
        let key = active_key(&window);
        let hidden = |needle: &str| {
            let at = OUTLINE.find(needle).unwrap() + 1;
            window
                .view
                .borrow()
                .tab(key)
                .unwrap()
                .editor
                .is_offset_hidden(at)
        };
        assert!(handled(&rig.cmd(CommandId::ViewFoldAll)));
        assert!(hidden("body one") && hidden("body two"));
        assert!(handled(&rig.cmd(CommandId::ViewUnfoldAll)));
        assert!(!hidden("body one") && !hidden("body two"));

        let two = OUTLINE.find("# Two").unwrap();
        let toggle = |key| {
            rig.act(ShellAction::Editor(
                key,
                EditorEvent::ToggleFold { heading_start: two },
            ));
        };
        toggle(key);
        assert!(hidden("body two") && !hidden("body one"));
        // A find hit inside the fold opens it; one outside changes nothing.
        let body = OUTLINE.find("body two").unwrap();
        rig.act(ShellAction::Editor(
            key,
            EditorEvent::UnfoldRequested {
                range: ssw_core::text::TextRange::new(body, body + 4),
            },
        ));
        assert!(!hidden("body two"));
        toggle(key);
        rig.act(ShellAction::Editor(
            key,
            EditorEvent::UnfoldRequested {
                range: ssw_core::text::TextRange::new(0, 2),
            },
        ));
        assert!(hidden("body two"));
        // Events of a tab that is gone are ignored.
        toggle(key + 100);
        rig.act(ShellAction::Editor(
            key + 100,
            EditorEvent::UnfoldRequested {
                range: ssw_core::text::TextRange::new(body, body + 4),
            },
        ));
        assert!(hidden("body two"));

        // The folds follow edits made through the document (another tab, a reload).
        let longer = OUTLINE.replace("# One", "# One and only");
        rig.set_text(&longer);
        let at = longer.find("body two").unwrap() + 1;
        assert!(
            window
                .view
                .borrow()
                .tab(key)
                .unwrap()
                .editor
                .is_offset_hidden(at)
        );

        // Plain text has no headings to fold; a window without a tab has nothing.
        std::fs::write(rig.work.join("plain.txt"), "# not a heading\n\nx\n").unwrap();
        rig.open("plain.txt");
        assert!(matches!(
            rig.cmd(CommandId::ViewFoldAll),
            Dispatch::Unhandled
        ));
        let empty = rig.empty_window();
        assert!(matches!(
            rig.cmd_in(&empty, CommandId::ViewUnfoldAll),
            Dispatch::Unhandled
        ));
    });
}

#[test]
fn the_session_remembers_caret_scroll_and_folds_of_open_tabs_and_tabs_restore_them() {
    with_rig(NO_AUTOSAVE, |rig| {
        std::fs::write(rig.work.join("a.md"), OUTLINE).unwrap();
        rig.open("a.md");
        let window = rig.window();
        let key = active_key(&window);
        let path = rig.entry().path().unwrap();
        rig.select(Selection::caret(3));
        window
            .view
            .borrow_mut()
            .active_editor_mut()
            .unwrap()
            .set_scroll_y(120.0);
        assert!(handled(&rig.cmd(CommandId::ViewFoldAll)));
        let session = rig.controller.session();
        assert_eq!(session.windows[0].tabs.len(), 2);
        let stored = rig.controller.docs().view_state(&path).unwrap();
        assert_eq!(stored.caret, 3);
        assert_eq!(stored.scroll_delta, 120.0);
        assert_eq!(
            stored.folds,
            vec![
                OUTLINE.find("# One").unwrap(),
                OUTLINE.find("# Two").unwrap()
            ]
        );

        // Closing the tab stores the same; reopening the file restores scroll and folds.
        assert!(handled(&rig.cmd(CommandId::TabClose)));
        assert_eq!(rig.controller.docs().view_state(&path).unwrap(), stored);
        rig.open("a.md");
        let restored = active_key(&window);
        assert_ne!(restored, key);
        let view = window.view.borrow();
        let editor = &view.tab(restored).unwrap().editor;
        assert_eq!(editor.scroll_y(), 120.0);
        assert!(editor.is_offset_hidden(OUTLINE.find("body two").unwrap() + 1));
        assert_eq!(editor.document().borrow().primary_selection().head, 3);
    });
}

/// What the active tab of `cell` shows of [`OUTLINE`]: whether the bodies of `# One` and
/// `# Two` are folded away, and the scroll position.
fn outline_view(cell: &WindowCell) -> ([bool; 2], f32) {
    let view = cell.view.borrow();
    let editor = &view.active_tab().expect("a tab is open").editor;
    let hidden = |needle: &str| editor.is_offset_hidden(OUTLINE.find(needle).unwrap() + 1);
    ([hidden("body one"), hidden("body two")], editor.scroll_y())
}

fn toggle_fold(rig: &Rig, cell: &WindowCell, heading: &str) {
    let key = active_key(cell);
    let heading_start = OUTLINE.find(heading).unwrap();
    rig.controller.handle_action(
        cell.id,
        ShellAction::Editor(key, EditorEvent::ToggleFold { heading_start }),
    );
}

fn scroll_to(cell: &WindowCell, y: f32) {
    cell.view
        .borrow_mut()
        .active_editor_mut()
        .expect("an editor")
        .set_scroll_y(y);
}

#[test]
fn a_dragged_out_tab_keeps_the_folds_and_scroll_it_has_now() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        std::fs::write(rig.work.join("a.md"), OUTLINE).unwrap();
        rig.open("a.md");
        // Closing the tab remembers both folds and the scroll position for the next opening.
        assert!(handled(&rig.cmd(CommandId::ViewFoldAll)));
        scroll_to(&first, 120.0);
        assert!(handled(&rig.cmd(CommandId::TabClose)));
        rig.open("a.md");
        assert_eq!(outline_view(&first), ([true, true], 120.0));

        // Changed since the file was opened: `# One` unfolded, scrolled elsewhere.
        toggle_fold(rig, &first, "# One");
        scroll_to(&first, 40.0);
        assert_eq!(outline_view(&first), ([false, true], 40.0));

        let key = active_key(&first);
        rig.act(ShellAction::Title(TitleEvent::Tabs(TabsEvent::TornOut {
            key,
            at: Point::new(0.0, 0.0),
        })));
        let windows = rig.controller.windows();
        assert_eq!(windows.len(), 2);
        let fresh = &windows[1];
        assert_eq!(names(fresh), [file("a.md")]);
        assert_eq!(outline_view(fresh), ([false, true], 40.0));

        // The moved tab owns its folds: the chevron works there.
        toggle_fold(rig, fresh, "# Two");
        assert_eq!(outline_view(fresh), ([false, false], 40.0));
        toggle_fold(rig, fresh, "# One");
        assert_eq!(outline_view(fresh), ([true, false], 40.0));
    });
}

#[test]
fn merged_tabs_keep_the_folds_and_scroll_they_have_now() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window();
        std::fs::write(rig.work.join("a.md"), OUTLINE).unwrap();
        rig.controller.open_launch(&Launch {
            items: vec![LaunchItem::File(rig.work.join("a.md"))],
            new_window: true,
        });
        let second = Rc::clone(&rig.controller.windows()[1]);
        toggle_fold(rig, &second, "# Two");
        scroll_to(&second, 120.0);
        assert_eq!(outline_view(&second), ([false, true], 120.0));

        assert!(handled(&rig.cmd_in(&first, CommandId::WindowMergeAll)));
        assert_eq!(rig.controller.windows().len(), 1);
        assert_eq!(names(&first), [file("notes.md"), file("a.md")]);
        assert_eq!(outline_view(&first), ([false, true], 120.0));
    });
}

#[test]
fn insert_date_puts_todays_long_date_at_the_caret() {
    with_rig(NO_AUTOSAVE, |rig| {
        let (year, month, day) = ssw_win::locale::local_today();
        let expected = ssw_win::locale::Locale::user_default()
            .format_date_long(year, month, day)
            .unwrap();
        rig.select(Selection::caret(8));
        assert!(handled(&rig.cmd(CommandId::EditInsertDate)));
        assert_eq!(rig.text(), format!("# Notes\n{expected}"));
        assert!(rig.entry().is_dirty());

        // A plain-text document takes the date as it is (no Markdown escape).
        std::fs::write(rig.work.join("plain.txt"), "1\n").unwrap();
        rig.open("plain.txt");
        assert!(handled(&rig.cmd(CommandId::EditInsertDate)));
        assert_eq!(rig.text(), format!("{expected}1\n"));

        // Nothing to insert into without a tab.
        let empty = rig.empty_window();
        assert!(matches!(
            rig.cmd_in(&empty, CommandId::EditInsertDate),
            Dispatch::Unhandled
        ));
    });
}

#[test]
fn the_copy_button_of_a_code_block_fills_the_clipboard() {
    with_rig(NO_AUTOSAVE, |rig| {
        let key = active_key(&rig.window());
        rig.act(ShellAction::Editor(
            key,
            EditorEvent::Media(MediaEvent::CopyCode {
                range: ssw_core::text::TextRange::new(0, 0),
                text: "let a = 1;\n".to_owned(),
            }),
        ));
        assert_eq!(
            rig.clipboard.borrow().text(),
            Ok(Some("let a = 1;\n".to_owned()))
        );
    });
}

#[test]
fn format_image_asks_for_pictures_and_inserts_them_like_pasted_files() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.select(Selection::caret(8));
        // Cancelling changes nothing.
        rig.services.answer(DialogKind::OpenFile, Answer::Cancel);
        assert!(handled(&rig.cmd(CommandId::FormatImage)));
        assert_eq!(rig.text(), "# Notes\n");
        let log = rig.services.dialog_log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].title, text_of("clipboard-insert-image-title"));

        // A picture next to the document is linked where it is.
        rig.services.answer(
            DialogKind::OpenFile,
            Answer::Paths(vec![rig.work.join("pic.png")]),
        );
        assert!(handled(&rig.cmd(CommandId::FormatImage)));
        assert_eq!(rig.text(), "# Notes\n![](pic.png)");
        assert!(!rig.work.join("pic-1.png").exists());

        // A read-only editor and a plain-text document are left alone.
        window
            .view
            .borrow_mut()
            .active_editor_mut()
            .unwrap()
            .set_read_only(true);
        assert!(handled(&rig.cmd(CommandId::FormatImage)));
        assert_eq!(rig.text(), "# Notes\n![](pic.png)");
        std::fs::write(rig.work.join("plain.txt"), "1\n").unwrap();
        rig.open("plain.txt");
        assert!(handled(&rig.cmd(CommandId::FormatImage)));
        assert_eq!(rig.text(), "1\n");
        assert_eq!(rig.services.dialog_log().len(), 2);

        let empty = rig.empty_window();
        assert!(matches!(
            rig.cmd_in(&empty, CommandId::FormatImage),
            Dispatch::Unhandled
        ));
    });
}

#[test]
fn clicking_a_footnote_reference_jumps_to_its_definition() {
    with_rig(NO_AUTOSAVE, |rig| {
        let text = "Hello[^1] and[^x].\n\n[^1]:   the note\n";
        rig.set_text(text);
        let window = rig.window();
        let key = active_key(&window);
        let footnote = |key, label: &str| {
            rig.act(ShellAction::Editor(
                key,
                EditorEvent::LinkActivated(LinkTarget::Footnote(label.to_owned())),
            ));
            rig.entry().document().borrow().primary_selection()
        };
        assert_eq!(
            footnote(key, "1"),
            Selection::caret(text.find("the note").unwrap())
        );
        // No definition, no tab: the caret stays.
        assert_eq!(
            footnote(key, "x"),
            Selection::caret(text.find("the note").unwrap())
        );
        assert_eq!(
            footnote(key + 100, "1"),
            Selection::caret(text.find("the note").unwrap())
        );
    });
}

#[test]
fn a_footnote_reference_finds_its_definition_whatever_the_case_of_the_label() {
    with_rig(NO_AUTOSAVE, |rig| {
        let text = "Hello[^Note].\n\n[^note]:  the note\n";
        rig.set_text(text);
        let window = rig.window();
        let key = active_key(&window);
        let footnote = |label: &str| {
            rig.act(ShellAction::Editor(
                key,
                EditorEvent::LinkActivated(LinkTarget::Footnote(label.to_owned())),
            ));
            rig.entry().document().borrow().primary_selection()
        };
        assert_eq!(
            footnote("Note"),
            Selection::caret(text.find("the note").unwrap())
        );
    });
}

#[test]
fn text_dropped_on_a_read_only_tab_stays_in_its_source() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.open("a.md");
        rig.open("b.md");
        window.view.borrow_mut().paint(
            &mut RecordingCanvas::new(),
            &MonoTextEngine::default(),
            false,
        );
        let keys = keys(&window);
        let (a, b) = (keys[1], keys[2]);
        let centre = |key: u64| {
            let view = window.view.borrow();
            let strip = view.titlebar().tabs().strip();
            let index = keys.iter().position(|&k| k == key).unwrap();
            strip.tab_rect(index).center()
        };
        let text_of = |key: u64| {
            let view = window.view.borrow();
            view.tab(key).unwrap().entry.document().borrow().text()
        };
        let source = ssw_core::text::TextRange::new(0, 4);
        let (a_before, b_before) = (text_of(a), text_of(b));
        assert_eq!(b_before, "# B\n");
        window
            .view
            .borrow_mut()
            .tabs_mut()
            .iter_mut()
            .find(|tab| tab.key == a)
            .unwrap()
            .editor
            .set_read_only(true);
        let on_a = centre(a);
        for copy in [false, true] {
            let taken = window
                .view
                .borrow_mut()
                .drop_text_on_tab(b, "# B\n", source, copy, on_a);
            assert!(!taken, "a read-only tab takes nothing (copy: {copy})");
            assert_eq!(text_of(b), b_before, "the source keeps its text");
            assert_eq!(text_of(a), a_before, "the target is unchanged");
        }
        // Writable again: the same drop is taken and moves the text.
        window
            .view
            .borrow_mut()
            .tabs_mut()
            .iter_mut()
            .find(|tab| tab.key == a)
            .unwrap()
            .editor
            .set_read_only(false);
        assert!(
            window
                .view
                .borrow_mut()
                .drop_text_on_tab(b, "# B\n", source, false, on_a)
        );
        assert_eq!(text_of(b), "");
        assert_eq!(text_of(a), format!("# B\n{a_before}"));
    });
}

#[test]
fn text_dragged_onto_another_tab_moves_or_copies_there() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.open("a.md");
        rig.open("b.md");
        window.view.borrow_mut().paint(
            &mut RecordingCanvas::new(),
            &MonoTextEngine::default(),
            false,
        );
        let keys = keys(&window);
        let (notes, a, b) = (keys[0], keys[1], keys[2]);
        let centre = |key: u64| {
            let view = window.view.borrow();
            let strip = view.titlebar().tabs().strip();
            let index = keys.iter().position(|&k| k == key).unwrap();
            strip.tab_rect(index).center()
        };
        let text_of = |key: u64| {
            let view = window.view.borrow();
            view.tab(key).unwrap().entry.document().borrow().text()
        };
        let drop = |from: u64, source: (usize, usize), copy: bool, at: Point| {
            rig.act(ShellAction::Editor(
                from,
                EditorEvent::TextDroppedOutside {
                    text: text_of(from)[source.0..source.1].to_owned(),
                    source: ssw_core::text::TextRange::new(source.0, source.1),
                    copy,
                    position: at,
                },
            ));
        };
        // "# B\n" dragged from b.md onto a.md moves it (a.md's caret is at 0).
        drop(b, (0, 4), false, centre(a));
        assert_eq!(text_of(b), "");
        assert_eq!(text_of(a), "# B\n# A\nfind the needle\n");
        // With Ctrl the source keeps its text.
        drop(a, (0, 4), true, centre(notes));
        assert_eq!(text_of(a), "# B\n# A\nfind the needle\n");
        assert_eq!(text_of(notes), "# B\n# Notes\n");
        // Released on its own tab (also on its close button), beside the row, or on a second
        // tab of the same document: nothing.
        drop(a, (0, 4), false, centre(a));
        let own_close = {
            let view = window.view.borrow();
            let index = keys.iter().position(|&k| k == a).unwrap();
            view.titlebar().tabs().strip().close_rect(index).center()
        };
        drop(a, (0, 4), false, own_close);
        drop(a, (0, 4), false, Point::new(-10.0, -10.0));
        let entry = {
            let view = window.view.borrow();
            Rc::clone(&view.tab(a).unwrap().entry)
        };
        let twin = window.view.borrow_mut().add_tab(entry, None);
        assert_ne!(twin, a);
        window.view.borrow_mut().paint(
            &mut RecordingCanvas::new(),
            &MonoTextEngine::default(),
            false,
        );
        let (twin_centre, twin_close) = {
            let view = window.view.borrow();
            let index = view.tabs().iter().position(|tab| tab.key == twin).unwrap();
            let strip = view.titlebar().tabs().strip();
            (
                strip.tab_rect(index).center(),
                strip.close_rect(index).center(),
            )
        };
        drop(a, (0, 4), false, twin_centre);
        drop(a, (0, 4), false, twin_close);
        assert_eq!(text_of(a), "# B\n# A\nfind the needle\n");
        // A tab that no longer exists is no source.
        rig.act(ShellAction::Editor(
            a + 100,
            EditorEvent::TextDroppedOutside {
                text: "gone".to_owned(),
                source: ssw_core::text::TextRange::new(0, 4),
                copy: false,
                position: centre(notes),
            },
        ));
        assert_eq!(text_of(notes), "# B\n# Notes\n");
    });
}

#[test]
fn sidebar_commands_from_the_palette_act_on_the_selected_entry() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        // No workspace: nothing to act on.
        assert!(matches!(
            rig.cmd(CommandId::SidebarCollapseAll),
            Dispatch::Unhandled
        ));
        let state = rig.controller.menu_state(&window);
        assert!(!state.workspace && !state.sidebar_entry && !state.sidebar_file);
        rig.controller.show_workspace(&window, &rig.work);
        window.view.borrow_mut().paint(
            &mut RecordingCanvas::new(),
            &MonoTextEngine::default(),
            false,
        );
        // Root commands work without a selection, entry commands do not.
        assert!(handled(&rig.cmd(CommandId::SidebarCollapseAll)));
        assert!(handled(&rig.cmd(CommandId::SidebarExpandAll)));
        assert!(matches!(
            rig.cmd(CommandId::SidebarCopyPath),
            Dispatch::Unhandled
        ));
        let key = {
            let view = window.view.borrow();
            let sidebar = view.sidebar().expect("a sidebar");
            let index = sidebar
                .row_names()
                .iter()
                .position(|row| row == "b")
                .unwrap();
            sidebar.row_key(index).unwrap()
        };
        window
            .view
            .borrow_mut()
            .sidebar_mut()
            .unwrap()
            .select_key(key);
        assert!(rig.controller.menu_state(&window).sidebar_entry);
        assert!(handled(&rig.cmd(CommandId::SidebarCopyPath)));
        assert_eq!(
            rig.clipboard.borrow().text(),
            Ok(Some(rig.work.join("b.md").to_string_lossy().into_owned()))
        );
        assert!(handled(&rig.cmd(CommandId::SidebarOpenInNewTab)));
        assert_eq!(names(&window).last().unwrap().as_deref(), Some("b.md"));

        // A selected folder is not opened: the open commands are disabled and do nothing (no
        // error dialog, no empty window, no tab); the other entry commands still apply.
        let folder = {
            let view = window.view.borrow();
            let sidebar = view.sidebar().expect("a sidebar");
            let index = sidebar
                .row_names()
                .iter()
                .position(|row| row == "sub")
                .unwrap();
            sidebar.row_key(index).unwrap()
        };
        window
            .view
            .borrow_mut()
            .sidebar_mut()
            .unwrap()
            .select_key(folder);
        let state = rig.controller.menu_state(&window);
        assert!(state.sidebar_entry && !state.sidebar_file);
        let tabs = names(&window);
        let windows = rig.controller.windows().len();
        for command in [
            CommandId::SidebarOpen,
            CommandId::SidebarOpenInNewTab,
            CommandId::SidebarOpenInNewWindow,
        ] {
            assert!(!state.enabled(command), "{command}");
            assert!(matches!(rig.cmd(command), Dispatch::Unhandled), "{command}");
            assert_eq!(names(&window), tabs, "{command}");
            assert_eq!(rig.controller.windows().len(), windows, "{command}");
        }
        assert!(rig.services.dialog_log().is_empty());
        assert!(state.enabled(CommandId::SidebarRename));
        assert!(handled(&rig.cmd(CommandId::SidebarCopyPath)));
        assert_eq!(
            rig.clipboard.borrow().text(),
            Ok(Some(rig.work.join("sub").to_string_lossy().into_owned()))
        );

        // A hidden sidebar has no entry to act on: the entry commands wait until it is shown.
        window
            .view
            .borrow_mut()
            .layout_mut()
            .set_sidebar_visible(false);
        let state = rig.controller.menu_state(&window);
        assert!(!state.sidebar_entry && !state.sidebar_file);
        assert!(state.workspace);
        assert!(matches!(
            rig.cmd(CommandId::SidebarRename),
            Dispatch::Unhandled
        ));
        assert!(matches!(
            rig.cmd(CommandId::SidebarDelete),
            Dispatch::Unhandled
        ));
        assert!(handled(&rig.cmd(CommandId::SidebarCollapseAll)));
    });
}

#[test]
fn search_commands_open_the_find_bar_go_to_line_and_the_folder_search() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let repainted = |command: CommandId| {
            window.dirty.set(false);
            assert!(handled(&rig.cmd(command)), "{command}");
            assert!(window.dirty.get(), "{command} asks for a repaint");
        };
        repainted(CommandId::SearchFind);
        assert!(window.view.borrow().overlays().find_visible());
        repainted(CommandId::SearchReplace);
        repainted(CommandId::SearchFindNext);
        repainted(CommandId::SearchFindPrevious);
        assert!(window.view.borrow().overlays().find_visible());
        assert!(!window.view.borrow().overlays().goto_visible());
        repainted(CommandId::SearchGoToLine);
        assert!(window.view.borrow().overlays().goto_visible());

        // F3 and Shift+F3 open the bar when it is closed.
        for command in [CommandId::SearchFindNext, CommandId::SearchFindPrevious] {
            assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
            let fresh = Rc::clone(rig.controller.windows().last().unwrap());
            assert!(!fresh.view.borrow().overlays().find_visible());
            assert!(handled(&rig.cmd_in(&fresh, command)));
            assert!(fresh.view.borrow().overlays().find_visible());
        }

        // The selection seeds the folder search, which needs the sidebar.
        rig.select(Selection::new(2, 7));
        window
            .view
            .borrow_mut()
            .layout_mut()
            .set_sidebar_visible(false);
        repainted(CommandId::SearchInFolder);
        assert!(window.view.borrow().layout().sidebar_visible());
        assert!(window.view.borrow().overlays().folder_search_visible());
        assert_eq!(
            window
                .view
                .borrow()
                .overlays()
                .folder_search()
                .input()
                .text(),
            "Notes"
        );
        repainted(CommandId::SearchInFolder);
        assert!(window.view.borrow().layout().sidebar_visible());
    });
}

// ----- folder search and opening matches -------------------------------------------------------

#[test]
fn a_folder_search_runs_on_a_worker_and_a_newer_or_cleared_search_replaces_it() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let root = rig.work.clone();
        rig.controller.show_workspace(&window, &root);
        rig.search("needle", false);
        rig.settle();
        let mut found = rig.found();
        found.sort();
        assert_eq!(found.len(), 2, "{found:?}");
        assert!(found[0].ends_with("a.md"), "{found:?}");
        assert!(found[1].ends_with("inner.md"), "{found:?}");

        // An invalid pattern finds nothing and leaves the shown matches alone.
        rig.search("(", true);
        rig.settle();
        assert_eq!(rig.found().len(), 2);

        // A search that was cleared again before its result arrived shows nothing.
        rig.search("inner", false);
        rig.act(ShellAction::Overlay(OverlayAction::FolderSearchCleared));
        rig.settle();
        assert_eq!(rig.found().len(), 2);

        // Without a workspace there is nothing to search or open.
        let untitled = rig.empty_window();
        rig.controller.new_untitled(&untitled);
        rig.controller.handle_action(
            untitled.id,
            ShellAction::Overlay(OverlayAction::FolderSearch(FolderSearchRequest {
                pattern: "needle".to_owned(),
                case_sensitive: false,
                whole_word: false,
                regex: false,
            })),
        );
        rig.controller.handle_action(
            untitled.id,
            ShellAction::Overlay(OverlayAction::OpenFile("a.md".to_owned())),
        );
        rig.controller.handle_action(
            untitled.id,
            ShellAction::Overlay(OverlayAction::OpenMatch(FolderSearchHit {
                path: "a.md".to_owned(),
                line: 1,
                range: 0..1,
            })),
        );
        assert_eq!(rig.controller.core().borrow().workers.pending(), 0);
        assert_eq!(names(&untitled), [None]);
    });
}

#[test]
fn the_search_job_collects_matches_and_stops_when_cancelled() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("one.md"), "needle\n").unwrap();
    std::fs::write(dir.path().join("two.md"), "needle again\n").unwrap();
    let options = SearchOptions::literal("needle");

    let (files, summary) = search_job(dir.path(), &options, &|| false).unwrap();
    assert_eq!(files.len(), 2);
    assert!(!summary.cancelled);

    let (files, summary) = search_job(dir.path(), &options, &|| true).unwrap();
    assert_eq!(files.len(), 1, "the search stops after the first file");
    assert!(summary.cancelled);

    let invalid = SearchOptions {
        regex: true,
        ..SearchOptions::literal("(")
    };
    assert!(search_job(dir.path(), &invalid, &|| false).is_none());
    assert!(search_job(dir.path(), &SearchOptions::literal(""), &|| false).is_none());
}

#[test]
fn overlay_actions_open_files_and_select_the_match() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let root = rig.work.clone();
        rig.controller.show_workspace(&window, &root);
        let selection = |rig: &Rig| {
            let entry = rig.entry();
            let document = entry.document().borrow();
            let selection = document.primary_selection();
            (selection.anchor, selection.head)
        };
        let open_match = |path: &str, line: u64, range: std::ops::Range<usize>| {
            rig.act(ShellAction::Overlay(OverlayAction::OpenMatch(
                FolderSearchHit {
                    path: path.to_owned(),
                    line,
                    range,
                },
            )));
        };

        // "# A\n" is 4 bytes: the second line starts at 4.
        open_match("a.md", 2, 9..15);
        assert_eq!(names(&window), [file("notes.md"), file("a.md")]);
        assert_eq!(selection(rig), (13, 19));
        // A range past the end of the line stops at the line end.
        open_match("a.md", 2, 9..99);
        assert_eq!(selection(rig).0, 13);
        assert!(
            (19..=20).contains(&selection(rig).1),
            "{:?}",
            selection(rig)
        );
        // A range that starts after the line, or inside a character, puts the caret at its start.
        open_match("a.md", 2, 50..60);
        assert_eq!(selection(rig), (4, 4));
        open_match("d.md", 1, 1..2);
        assert_eq!(selection(rig), (0, 0));
        // Line 0 is the first line.
        open_match("a.md", 0, 0..1);
        assert_eq!(selection(rig), (0, 1));
        assert_eq!(names(&window).len(), 3);

        // Quick Open opens documents, hands other files to the shell and reports missing ones.
        rig.act(ShellAction::Overlay(OverlayAction::OpenFile(
            "b.md".to_owned(),
        )));
        assert_eq!(names(&window).len(), 4);
        rig.act(ShellAction::Overlay(OverlayAction::OpenFile(
            "pic.png".to_owned(),
        )));
        assert_eq!(
            rig.services.shell_log(),
            [ShellRecord::OpenPath(root.join("pic.png"))]
        );
        rig.ok();
        rig.act(ShellAction::Overlay(OverlayAction::OpenFile(
            "gone.md".to_owned(),
        )));
        assert_eq!(rig.messages(), [gone_box(&[root.join("gone.md")])]);
        assert_eq!(names(&window).len(), 4);

        // If every tab disappears while the error is shown, there is no tab to select in.
        let target = Rc::clone(&window);
        *rig.hook.borrow_mut() = Some(Box::new(move || {
            for key in keys(&target) {
                target.view.borrow_mut().close_tab(key);
            }
        }));
        rig.ok();
        open_match("gone.md", 1, 0..1);
        assert!(window.view.borrow().tabs().is_empty());
    });
}

#[test]
fn quick_open_lists_the_workspace_even_when_open_documents_lie_outside_it() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        // notes.md is open, but the workspace is the sub folder: it is not a recent file there.
        let sub = rig.work.join("sub");
        rig.controller.show_workspace(&window, &sub);
        assert!(handled(&rig.cmd(CommandId::SearchQuickOpen)));
        assert!(window.view.borrow().overlays().quick_open_visible());
    });
}

// ----- app commands ----------------------------------------------------------------------------

#[test]
fn the_folder_command_shows_the_chosen_folder_and_cancelling_changes_nothing() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.services.answer(DialogKind::PickFolder, Answer::Cancel);
        assert!(handled(&rig.cmd(CommandId::FileOpenFolder)));
        assert!(window.tree.borrow().is_none());

        let sub = rig.work.join("sub");
        rig.services
            .answer(DialogKind::PickFolder, Answer::Paths(vec![sub.clone()]));
        assert!(handled(&rig.cmd(CommandId::FileOpenFolder)));
        assert!(window.tree.borrow().is_some());
        assert_eq!(
            window.view.borrow().tabs()[0].workspace.as_deref(),
            Some(sub.as_path())
        );
    });
}

#[test]
fn exit_settings_and_the_logs_folder_ask_the_loop_owner_and_the_shell() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.requests();
        assert!(handled(&rig.cmd(CommandId::FileExit)));
        assert!(handled(&rig.cmd(CommandId::SettingsOpen)));
        let requests = rig.requests();
        assert!(requests.contains(&Request::Quit), "{requests:?}");
        assert!(requests.contains(&Request::OpenSettings), "{requests:?}");

        let logs = rig.controller.core().borrow().paths.logs_dir();
        assert!(handled(&rig.cmd(CommandId::SettingsOpenLogsFolder)));
        assert_eq!(
            rig.services.shell_log(),
            [ShellRecord::OpenPath(logs.clone())]
        );
        assert!(logs.is_dir());
    });
}

#[test]
fn resetting_the_settings_needs_a_yes() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.controller.set_zoom(150);
        rig.answer(MessageBoxResult::No);
        assert!(handled(&rig.cmd(CommandId::SettingsReset)));
        assert_eq!(rig.zoom(), 150);
        rig.answer(MessageBoxResult::Yes);
        assert!(handled(&rig.cmd(CommandId::SettingsReset)));
        assert_eq!(rig.zoom(), 100);
    });
}

#[test]
fn saving_a_read_only_file_reports_the_failure() {
    with_rig(NO_AUTOSAVE, |rig| {
        let notes = rig.work.join("notes.md");
        set_readonly(&notes, true);
        rig.set_text("edited\n");
        rig.ok();
        let outcome = rig.cmd(CommandId::FileSave);
        set_readonly(&notes, false);
        match outcome {
            Dispatch::Failed(error) => assert_eq!(error.message_id(), "app-error-read-only"),
            other => panic!("{other:?}"),
        }
        assert_eq!(rig.messages(), [text_of("app-error-read-only")]);
        assert_eq!(std::fs::read_to_string(&notes).unwrap(), "# Notes\n");
    });
}

// ----- background tabs, workspaces of tabs, new windows ------------------------------------------

#[test]
fn closing_a_background_tab_keeps_the_active_one() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.open("a.md");
        rig.open("b.md");
        let ids = keys(&window);
        rig.activate(ids[0]);
        rig.act(ShellAction::Title(TitleEvent::Tabs(
            TabsEvent::CloseRequested(ids[1]),
        )));
        assert_eq!(names(&window), [file("notes.md"), file("b.md")]);
        assert_eq!(active_key(&window), ids[0]);
    });
}

#[test]
fn cancelling_one_question_stops_closing_the_other_tabs() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.set_text("changed\n");
        rig.open("a.md");
        rig.open("b.md");
        rig.answer(MessageBoxResult::Cancel);
        assert!(handled(&rig.cmd(CommandId::TabCloseOthers)));
        assert_eq!(
            names(&window),
            [file("notes.md"), file("a.md"), file("b.md")]
        );
    });
}

#[test]
fn the_menu_of_a_background_tab_acts_on_that_tab_and_leaves_the_active_one() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.open("a.md");
        let ids = keys(&window);
        let menu = window.view.borrow().titlebar().tabs().menu_for(ids[0]);
        let action = ShellAction::Title(TitleEvent::Tabs(TabsEvent::ContextMenu {
            key: ids[0],
            at: Point::new(1.0, 2.0),
            menu,
        }));
        let popup = rig.controller.popup_for(window.id, &action).unwrap();
        let choose = |command| {
            rig.controller
                .run_popup_choice(window.id, &popup, menu_id(command));
        };
        choose(CommandId::TabCopyPath);
        let copied = rig.clipboard.borrow().text().unwrap().unwrap();
        assert!(copied.ends_with("notes.md"), "{copied}");
        assert_eq!(active_key(&window), ids[1]);
        choose(CommandId::TabClose);
        assert_eq!(names(&window), [file("a.md")]);
    });
}

#[test]
fn the_sidebar_shows_the_workspace_of_the_active_tab_and_folders_are_recent() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        let sub = rig.work.join("sub");
        let root = || window.tree.borrow().as_ref().unwrap().path(0).unwrap();
        rig.controller.show_workspace(&window, &rig.work);
        let first = active_key(&window);
        rig.open("a.md");
        rig.controller.show_workspace(&window, &sub);
        assert_eq!(root(), sub);
        rig.activate(first);
        assert_eq!(root(), rig.work);

        let docs = rig.controller.docs();
        let folders: Vec<PathBuf> = docs
            .env()
            .store
            .borrow()
            .recent_items(RecentKind::Folder)
            .unwrap()
            .into_iter()
            .map(|item| item.path)
            .collect();
        assert_eq!(folders, [sub, rig.work.clone()]);
    });
}

#[test]
fn new_file_creates_a_file_in_the_workspace_or_the_default_folder() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        assert!(handled(&rig.cmd(CommandId::FileNew)));
        assert_eq!(names(&window), [file("notes.md"), None]);

        rig.controller.show_workspace(&window, &rig.work);
        assert!(handled(&rig.cmd(CommandId::FileNew)));
        assert!(rig.work.join("Untitled.md").is_file());
        // The unused untitled tab is replaced, as by every other file that opens.
        assert_eq!(names(&window), [file("notes.md"), file("Untitled.md")]);

        let sub = rig.work.join("sub");
        let mut settings = rig.controller.settings().clone();
        settings.general.new_file_location = NewFileLocation::DefaultFolder;
        settings.general.default_folder = Some(sub.to_string_lossy().into_owned());
        rig.controller.install_settings(settings, false);
        assert!(handled(&rig.cmd(CommandId::FileNew)));
        assert!(sub.join("Untitled.md").is_file());
    });
}

#[test]
fn new_file_goes_into_the_selected_folder_and_a_folder_that_is_gone_is_told() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        let sub = {
            let tree = window.tree.borrow();
            let paths = tree.as_ref().expect("a workspace is shown");
            (0..10).find(|&key| paths.path(key).is_some_and(|path| path.ends_with("sub")))
        };
        let select = |key| {
            let mut view = window.view.borrow_mut();
            view.sidebar_mut().unwrap().select_key(key);
        };
        select(sub.expect("the folder is listed"));
        assert!(handled(&rig.cmd(CommandId::FileNew)));
        assert!(rig.work.join("sub").join("Untitled.md").is_file());
        assert!(!rig.work.join("Untitled.md").exists());

        let gone = rig.work.join("gone");
        let mut settings = rig.controller.settings().clone();
        settings.general.new_file_location = NewFileLocation::DefaultFolder;
        settings.general.default_folder = Some(gone.to_string_lossy().into_owned());
        rig.controller.install_settings(settings, false);
        let open = names(&window);
        rig.ok();
        assert!(handled(&rig.cmd(CommandId::FileNew)));
        assert_eq!(rig.services.dialog_log().len(), 1);
        assert_eq!(names(&window), open);
        assert!(!gone.exists());
    });
}

#[test]
fn a_percent_encoded_link_opens_its_file_and_cannot_hide_a_program() {
    with_rig(NO_AUTOSAVE, |rig| {
        let window = rig.window();
        std::fs::write(rig.work.join("my file.md"), "x\n").unwrap();
        std::fs::write(rig.work.join("evil#.exe"), "x").unwrap();
        let follow = |url: &str| {
            let target = LinkTarget::Url(url.to_owned());
            rig.act(ShellAction::Editor(
                active_key(&window),
                EditorEvent::LinkActivated(target),
            ));
        };
        follow("evil%23.exe");
        assert!(rig.services.shell_log().is_empty());
        follow("my%20file.md");
        assert_eq!(names(&window), [file("notes.md"), file("my file.md")]);
    });
}

#[test]
fn save_as_offers_a_plain_text_file_its_own_name() {
    with_rig(NO_AUTOSAVE, |rig| {
        std::fs::write(rig.work.join("data.json"), "{}\n").unwrap();
        for (name, offered) in [("data.json", "data.json"), ("c.markdown", "c.md")] {
            rig.open(name);
            rig.services.answer(DialogKind::SaveFile, Answer::Cancel);
            assert!(handled(&rig.cmd(CommandId::FileSaveAs)));
            assert_eq!(rig.messages().last().unwrap(), offered);
        }
    });
}

#[test]
fn the_status_bar_command_is_the_setting_and_reaches_every_window() {
    with_rig(NO_AUTOSAVE, |rig| {
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        assert!(handled(&rig.cmd(CommandId::ViewToggleStatusBar)));
        assert!(!rig.controller.settings().appearance.show_status_bar);
        for window in rig.controller.windows() {
            assert!(!window.view.borrow().layout().status_bar_visible());
        }
    });
}

#[test]
fn the_formatting_pill_command_is_the_setting_and_reaches_every_window() {
    with_rig(NO_AUTOSAVE, |rig| {
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let before = rig.controller.settings().appearance.show_format_pill;
        assert!(handled(&rig.cmd(CommandId::ViewToggleFormatPill)));
        let after = rig.controller.settings().appearance.show_format_pill;
        assert_eq!(after, !before);
        for window in rig.controller.windows() {
            assert_eq!(window.view.borrow().titlebar().pill_visible(), after);
        }
    });
}

#[test]
fn a_folder_search_finds_the_folder_of_a_single_file_and_ends_where_there_is_none() {
    with_rig(NO_AUTOSAVE, |rig| {
        assert!(rig.window().tree.borrow().is_none(), "no workspace yet");
        assert!(handled(&rig.cmd(CommandId::SearchInFolder)));
        rig.search("needle", false);
        rig.settle();
        assert_eq!(rig.found().len(), 2);

        // An untitled buffer has no folder.
        let untitled = rig.empty_window();
        rig.controller.new_untitled(&untitled);
        assert!(handled(&rig.cmd_in(&untitled, CommandId::SearchInFolder)));
        rig.controller.handle_action(
            untitled.id,
            ShellAction::Overlay(OverlayAction::FolderSearch(FolderSearchRequest {
                pattern: "needle".to_owned(),
                case_sensitive: false,
                whole_word: false,
                regex: false,
            })),
        );
        let view = untitled.view.borrow();
        assert_eq!(
            view.overlays().folder_search().status_text(),
            text_of("search-folder-no-results")
        );
    });
}

#[test]
fn a_new_window_opens_beside_the_active_one() {
    with_rig(NO_AUTOSAVE, |rig| {
        let first = rig.window().placement.get();
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = rig.controller.windows()[1].placement.get();
        assert_eq!((second.x, second.y), (first.x + 32, first.y + 32));
        assert_eq!((second.width, second.height), (first.width, first.height));
    });
}

#[test]
fn a_search_match_that_does_not_open_leaves_the_caret_of_the_open_document() {
    with_rig(NO_AUTOSAVE, |rig| {
        rig.controller.show_workspace(&rig.window(), &rig.work);
        rig.select(Selection::caret(3));
        rig.ok();
        rig.act(ShellAction::Overlay(OverlayAction::OpenMatch(
            FolderSearchHit {
                path: "gone.md".to_owned(),
                line: 1,
                range: 0..1,
            },
        )));
        let caret = rig.entry().document().borrow().primary_selection();
        assert_eq!(caret, Selection::caret(3));
    });
}

#[test]
fn closing_a_window_remembers_where_its_files_were_left() {
    with_rig(NO_AUTOSAVE, |rig| {
        assert!(handled(&rig.cmd(CommandId::FileNewWindow)));
        let second = Rc::clone(&rig.controller.windows()[1]);
        rig.controller
            .open_file(&second, &rig.work.join("a.md"))
            .unwrap();
        second
            .view
            .borrow_mut()
            .active_editor_mut()
            .unwrap()
            .go_to(Selection::caret(5));
        rig.controller.close_window(second.id);
        rig.open("a.md");
        let caret = rig.entry().document().borrow().primary_selection();
        assert_eq!(caret, Selection::caret(5));
    });
}

#[test]
fn closing_a_tab_whose_file_just_changed_shows_the_conflict_instead_of_asking() {
    with_rig("{}", |rig| {
        let window = rig.window();
        let path = rig.work.join("notes.md");
        rig.set_text("mine\n");
        std::fs::write(&path, "theirs, and more\n").unwrap();
        let outcome = rig.controller.close_tab(&window, active_key(&window));
        assert_eq!(outcome, CloseOutcome::Cancelled);
        assert_eq!(rig.entry().external(), ExternalState::Conflict);
        assert!(rig.messages().is_empty(), "nothing was asked");
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "theirs, and more\n"
        );
    });
}
