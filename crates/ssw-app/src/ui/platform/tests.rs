//! The platform wiring of a window over hidden windows of a real startup: the text store's
//! host, accessibility actions, the drop handler, the object provider, scrolling, the taskbar
//! button and every piece that cannot be created. Windows are never shown or activated; input
//! is made by calling the pieces, never by `SendInput`.

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use ssw_core::edit::Selection;
use ssw_core::settings::{AttachmentLocation, ExportSettings};
use ssw_core::text::TextRange;
use ssw_core::toc::Toc;
use ssw_io::logging::{LogOptions, Logger};
use ssw_io::net::{Http, HttpRequest, HttpResponse, NetError};
use ssw_ui::access::{AccessAction, Role};
use ssw_ui::canvas::{Canvas, DrawOp, RecordingCanvas};
use ssw_ui::editor::EditorEvent;
use ssw_ui::editor::object::{
    InlineObjectProvider, ObjectKind, ObjectRequest, ObjectState, ObjectVisual,
};
use ssw_ui::editor::spell::SpellProvider;
use ssw_ui::geometry::{Color, Point, Rect, Size};
use ssw_ui::input::{
    Event, ImeEvent, KeyEvent, Modifiers, PointerEvent, PointerEventKind, PointerType, TextInput,
    WheelEvent, vk,
};
use ssw_ui::scroll_physics::Extent;
use ssw_ui::services::{MemoryClipboard, MessageBoxResult};
use ssw_ui::shell::quick_open::QuickOpenMode;
use ssw_ui::shell::sidebar::SidebarEvent;
use ssw_ui::theme::{DEFAULT_ACCENT, Theme};
use ssw_ui::widget::WidgetId;
use ssw_ui::widgets::Control;
use ssw_ui::widgets::anim::Motion;
use ssw_win::canvas::{CanvasAssets, ImageStore};
use ssw_win::com::{ComGuard, WinError};
use ssw_win::dmanip::{ScrollLayout, client_area_animation};
use ssw_win::dragdrop::{
    AllowedEffects, DragContent, DragEvent, DragKeys, DragLoop, DropHandler, DropKinds, Effect,
    OleGuard,
};
use ssw_win::dwrite::DWriteEngine;
use ssw_win::gfx::{DeviceStartup, Driver};
use ssw_win::menus::{MenuEntry, MenuItem, MenuModel, PopupHost, PopupRequest};
use ssw_win::spell::SpellFactory;
use ssw_win::taskbar::{Progress, TaskbarApi, TaskbarFactory};
use ssw_win::tsf::TextStoreHost;
use ssw_win::uia::{ActionSink, TextSource};
use ssw_win::wic::{DecodedImage, Wic};
use ssw_win::window::{
    WakeHandle, WindowHandler, WindowHost, WindowInfo, WindowOptions, current_os_version,
    send_message,
};
use windows::Win32::Foundation::{
    CloseHandle, HANDLE, HWND, LPARAM, POINT, WAIT_ABANDONED, WAIT_OBJECT_0, WPARAM,
};
use windows::Win32::Graphics::Gdi::ClientToScreen;
use windows::Win32::System::Com::{CLSCTX_INPROC_SERVER, CoCreateInstance, IDataObject, SAFEARRAY};
use windows::Win32::System::Ole::{
    IDropSource, SafeArrayDestroy, SafeArrayGetElement, SafeArrayGetUBound,
};
use windows::Win32::System::Threading::{
    CreateMutexW, INFINITE, ReleaseMutex, WaitForSingleObject,
};
use windows::Win32::System::Variant::VARIANT;
use windows::Win32::UI::Accessibility::{
    CUIAutomation8, IUIAutomation, IUIAutomationTextPattern, TextUnit_Word, TreeScope_Descendants,
    UIA_ControlTypePropertyId, UIA_DocumentControlTypeId, UIA_TextPatternId,
};
use windows::Win32::UI::Shell::{TBPF_NOPROGRESS, TBPF_NORMAL, TBPFLAG};
use windows::Win32::UI::TextServices::{TF_ANCHOR_END, TF_ES_READ, TF_ES_READWRITE, TF_ES_SYNC};
use windows::Win32::UI::WindowsAndMessaging::{
    DM_POINTERHITTEST, DispatchMessageW, HMENU, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    WM_CHAR, WM_GETOBJECT, WM_PAINT, WM_POINTERDOWN, WM_SETTINGCHANGE,
};
use windows::core::{BSTR, HSTRING, IUnknown};

use super::{
    Done, EditorText, EditorTextHost, Entry, OBJECT_BUDGET, ObjectKey, ObjectProvider, Platform,
    WindowDrops, WindowsSpell, diff, fit, locked, scene_bytes, scroll_layout,
};
use crate::app::{AppCore, ShellHost, run};
use crate::args::Args;
use crate::documents::canonical_path;
use crate::startup::ProcessEnv;
use crate::ui::controller::Request;
use crate::ui::host::{UiApp, UiOptions, UiServices};
use crate::ui::overlays::Overlays;
use crate::ui::scripted_services::{Answer, DialogKind, ScriptedServices};
use crate::ui::shell_view::ShellAction;
use crate::workers::WindowId;

// ----- the harness ----------------------------------------------------------------------------

/// Menus are never shown in these tests: every popup is dismissed at once, and what was asked
/// of the modal call is recorded.
struct Dismissing(Rc<RefCell<Vec<PopupRequest>>>);

impl PopupHost for Dismissing {
    fn track(&mut self, _menu: HMENU, request: &PopupRequest) -> Option<u32> {
        self.0.borrow_mut().push(*request);
        None
    }
}

/// What a test substitutes for the real thing.
#[derive(Default)]
struct Seams {
    http: Option<Arc<dyn Http>>,
    taskbar: Option<Rc<dyn TaskbarFactory>>,
    /// Where the popup requests of the window are recorded.
    popups: Option<Rc<RefCell<Vec<PopupRequest>>>>,
}

struct Probe<F> {
    body: Option<F>,
    seams: Seams,
}

impl<F: FnOnce(&UiApp, &Path)> ShellHost for Probe<F> {
    fn run(&mut self, core: AppCore, args: &Args) -> i32 {
        // Declared first: dropped after every COM object of the window.
        let _ole = OleGuard::initialize().unwrap();
        let services = ScriptedServices::new();
        let seams = std::mem::take(&mut self.seams);
        let options = UiOptions {
            hidden: true,
            services: Some(UiServices {
                dialogs: services.dialogs(),
                shell: services.shell(),
                clipboard: Rc::new(RefCell::new(MemoryClipboard::default())),
                popups: Box::new(Dismissing(seams.popups.unwrap_or_default())),
            }),
            instance: None,
            jump_list: false,
            update_check: false,
            http: seams.http,
            taskbar: seams.taskbar,
        };
        let app = UiApp::new(core, options).unwrap();
        app.pump();
        let file = args.paths[0].clone();
        (self.body.take().unwrap())(&app, &file);
        0
    }
}

/// Runs `body` inside a real startup over a temporary profile with `notes.md` (holding `text`)
/// open in a hidden window and the platform of that window.
fn with_seams(text: &str, seams: Seams, body: impl FnOnce(&UiApp, &Rc<Platform>, &Path)) {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("notes.md");
    std::fs::write(&file, text).unwrap();
    let mut args = Args {
        paths: vec![file],
        ..Args::default()
    };
    args.test.hidden = true;
    args.test.profile = Some(tmp.path().join("profile"));
    let process = ProcessEnv {
        os: current_os_version(),
        env: args.environment().unwrap(),
        os_language: "en-US".to_owned(),
        driver: Driver::Hardware,
        install_crash_handler: false,
    };
    let mut dialogs = ScriptedServices::new().dialogs();
    let code = run(
        &args,
        process,
        &mut *dialogs,
        None,
        &mut Probe {
            body: Some(move |app: &UiApp, file: &Path| {
                let id = app.controller().windows()[0].id;
                let platform = app.platform(id).expect("the window has a platform");
                body(app, &platform, file);
            }),
            seams,
        },
    );
    assert_eq!(code, 0);
}

/// [`with_seams`] with the real seams; also the harness of the unit tests of the window owner
/// (`ui::host`).
pub(crate) fn with_app(text: &str, body: impl FnOnce(&UiApp, &Rc<Platform>, &Path)) {
    with_seams(text, Seams::default(), body);
}

/// A document of a few hundred screens.
fn long_document() -> String {
    (0..400)
        .map(|n| format!("Paragraph number {n} of a long document.\n\n"))
        .collect()
}

/// What a spare window handed to its handler.
#[derive(Default)]
struct Delivered {
    events: Vec<Event>,
    paints: u32,
}

struct Idle(Rc<RefCell<Delivered>>);

impl WindowHandler for Idle {
    fn on_event(&mut self, _info: &WindowInfo, event: Event) {
        self.0.borrow_mut().events.push(event);
    }

    fn on_paint(&mut self, _info: &WindowInfo, _canvas: &mut dyn Canvas) {
        self.0.borrow_mut().paints += 1;
    }
}

/// A second hidden window whose handler records into `delivered`.
fn spare_window_recording(delivered: Rc<RefCell<Delivered>>) -> WindowHost {
    let options = WindowOptions {
        title: "spare".to_owned(),
        rect: Some((-32000, -32000, 800, 600)),
        dark: false,
        no_activate: true,
    };
    WindowHost::create(
        &options,
        Box::new(Idle(delivered)),
        Theme::light(DEFAULT_ACCENT),
    )
    .unwrap()
}

/// A second hidden window, for platforms that are attached to a window of their own.
fn spare_window() -> WindowHost {
    spare_window_recording(Rc::default())
}

/// A platform over the shared window state that was never attached to a window.
fn bare(platform: &Platform) -> Rc<Platform> {
    Platform::new(Rc::clone(&platform.cell), Rc::clone(&platform.env))
}

fn text_host(platform: &Platform) -> Rc<EditorTextHost> {
    Rc::clone(&platform.text_host)
}

/// Lays the active editor out (what a paint does).
fn layout_now(platform: &Platform) {
    let mut canvas = RecordingCanvas::new();
    platform
        .cell
        .view
        .borrow_mut()
        .paint(&mut canvas, &platform.env.text, false);
}

fn doc_text(platform: &Platform) -> String {
    let view = platform.cell.view.borrow();
    view.active_tab().unwrap().entry.document().borrow().text()
}

fn hwnd_of(app: &UiApp, platform: &Platform) -> HWND {
    app.hwnd(platform.cell.id)
        .expect("the native window exists")
}

fn close_active_tab(platform: &Platform) {
    let mut view = platform.cell.view.borrow_mut();
    let key = view.active_tab().expect("a tab is open").key;
    view.close_tab(key);
    assert!(view.active_tab().is_none());
}

fn set_editor_scroll(platform: &Platform, y: f32) {
    platform
        .cell
        .view
        .borrow_mut()
        .active_editor_mut()
        .expect("a tab is open")
        .set_scroll_y(y);
}

/// A client pixel well inside the editor.
fn editor_pixel(platform: &Platform) -> (i32, i32) {
    let view = platform.cell.view.borrow();
    let area = view.layout().rects().editor;
    let scale = view.layout().scale();
    (
        ((area.x + area.width / 2.0) * scale) as i32,
        ((area.y + 80.0) * scale) as i32,
    )
}

fn drain_requests(platform: &Platform) -> Vec<Request> {
    let mut requests = Vec::new();
    while let Some(request) = platform.env.controller.take_request() {
        requests.push(request);
    }
    requests
}

fn log_of(logger: &Logger) -> String {
    logger
        .paths()
        .iter()
        .filter_map(|path| std::fs::read_to_string(path).ok())
        .collect::<Vec<_>>()
        .join("\n")
}

fn app_log(platform: &Platform) -> String {
    let logger = Arc::clone(&platform.env.controller.core().borrow().logger);
    log_of(&logger)
}

fn temp_logger(dir: &Path) -> Arc<Logger> {
    Arc::new(Logger::new(dir, LogOptions::default()).unwrap())
}

fn close(a: f32, b: f32) -> bool {
    (a - b).abs() < 0.5
}

fn wheel_event() -> WheelEvent {
    WheelEvent {
        delta: Point::new(0.0, -1.0),
        precise: false,
        position: Point::new(300.0, 300.0),
        mods: Modifiers::NONE,
    }
}

// ----- small pure helpers -----------------------------------------------------------------------

#[test]
fn diff_finds_the_changed_middle_on_char_boundaries() {
    assert_eq!(diff("hello world", "hello brave world"), (6, "", "brave "));
    assert_eq!(diff("abc", "abc"), (3, "", ""));
    assert_eq!(diff("aéb", "aèb"), (1, "é", "è"));
    assert_eq!(diff("", "x"), (0, "", "x"));
    // The two characters share their last byte: the common tail ends inside them.
    assert_eq!(diff("é", "©"), (0, "é", "©"));
    assert_eq!(diff("aé", "a©"), (1, "é", "©"));
}

#[test]
fn objects_are_scaled_down_to_the_column_but_never_up() {
    assert_eq!(fit(200.0, 100.0, 100.0), (100.0, 50.0));
    assert_eq!(fit(80.0, 40.0, 100.0), (80.0, 40.0));
    assert_eq!(fit(200.0, 100.0, 200.0), (200.0, 100.0));
    // No column at all: the object keeps its size.
    assert_eq!(fit(200.0, 100.0, 0.0), (200.0, 100.0));
}

// ----- the text store's host ----------------------------------------------------------------------

#[test]
fn the_text_host_reads_and_edits_the_active_document() {
    with_app("hello world\n", |_app, platform, _| {
        layout_now(platform);
        let host = text_host(platform);
        assert_eq!(host.text(), "hello world\n");
        host.set_selection(Selection {
            anchor: 6,
            head: 11,
        });
        assert_eq!(
            host.selection(),
            Selection {
                anchor: 6,
                head: 11
            }
        );

        // The edit is verbatim and the selection follows it.
        assert!(host.replace(0..5, "Hi"));
        assert_eq!(host.text(), "Hi world\n");
        assert_eq!(host.selection(), Selection { anchor: 3, head: 8 });
        // An edit outside the text is refused and changes nothing.
        assert!(!host.replace(3..99, "x"));
        assert_eq!(host.text(), "Hi world\n");
        assert!(!host.is_read_only());

        layout_now(platform);
        let area = platform.cell.view.borrow().layout().rects().editor;
        assert_eq!(host.view_rect(), Some(area));
        let caret = host.range_rect(3..3).expect("offset 3 is on screen");
        assert!(area.contains(Point::new(caret.x, caret.y)));
        let word = host.range_rect(3..8).expect("the word is on screen");
        assert!(word.width > caret.width);
        let at = Point::new(caret.x + 1.0, caret.y + caret.height / 2.0);
        assert_eq!(host.offset_at_point(at), Some(3));
        // The composition is drawn at the caret (offset 8).
        let head = host.range_rect(8..8);
        assert_eq!(host.composition_rect(0..0), head);
        assert!(head.is_some());
    });
}

#[test]
fn a_range_whose_end_is_off_screen_is_the_rectangle_of_its_start() {
    with_app(&long_document(), |_app, platform, _| {
        layout_now(platform);
        let host = text_host(platform);
        let start = host.range_rect(0..0).expect("the top is on screen");
        let far = host.text().len() - 2;
        assert_eq!(host.range_rect(far..far), None, "the end is not laid out");
        assert_eq!(host.range_rect(0..far), Some(start));
        assert_eq!(host.range_rect(far..far + 1), None);
        // A point outside the editor is over no text.
        assert_eq!(host.offset_at_point(Point::new(-5.0, -5.0)), None);
    });
}

fn assert_no_document(host: &EditorTextHost) {
    assert_eq!(host.text(), "");
    assert_eq!(host.selection(), Selection { anchor: 0, head: 0 });
    assert!(host.is_read_only());
    assert!(!host.replace(0..0, "x"));
    assert_eq!(host.view_rect(), None);
    assert_eq!(host.range_rect(0..1), None);
    assert_eq!(host.composition_rect(0..0), None);
    assert_eq!(host.offset_at_point(Point::new(300.0, 300.0)), None);
}

#[test]
fn a_busy_view_leaves_the_text_host_without_a_document_and_ignores_its_edits() {
    with_app("hello world\n", |_app, platform, _| {
        layout_now(platform);
        let host = text_host(platform);
        drain_requests(platform);
        {
            let _busy = platform.cell.view.borrow_mut();
            assert_no_document(&host);
            host.set_selection(Selection { anchor: 2, head: 4 });
            host.ime(ImeEvent::Commit("x".to_owned()));
        }
        assert_eq!(doc_text(platform), "hello world\n");
        assert_eq!(host.selection(), Selection { anchor: 0, head: 0 });
        assert!(drain_requests(platform).is_empty());
        assert_eq!(host.text(), "hello world\n");
    });
}

#[test]
fn a_window_without_a_tab_gives_the_text_host_nothing_to_edit() {
    with_app("hello\n", |_app, platform, _| {
        let host = text_host(platform);
        close_active_tab(platform);
        drain_requests(platform);
        assert_no_document(&host);
        host.set_selection(Selection { anchor: 1, head: 2 });
        host.ime(ImeEvent::Start);
        assert_eq!(host.selection(), Selection { anchor: 0, head: 0 });
        assert!(drain_requests(platform).is_empty());
    });
}

#[test]
fn a_read_only_file_makes_the_text_host_read_only() {
    with_app("hello\n", |_app, platform, file| {
        let host = text_host(platform);
        let entry = Rc::clone(&platform.cell.view.borrow().active_tab().unwrap().entry);
        let set_read_only = |read_only: bool| {
            let mut permissions = std::fs::metadata(file).unwrap().permissions();
            permissions.set_readonly(read_only);
            std::fs::set_permissions(file, permissions).unwrap();
            platform.env.controller.docs().refresh_access(&entry);
        };
        set_read_only(true);
        let read_only = host.is_read_only();
        set_read_only(false);
        assert!(read_only);
        assert!(!host.is_read_only());
    });
}

#[test]
fn composition_events_reach_the_editor_and_its_events_the_controller() {
    with_app("hello world\n", |_app, platform, _| {
        layout_now(platform);
        let host = text_host(platform);
        drain_requests(platform);
        host.ime(ImeEvent::Start);
        host.ime(ImeEvent::Commit("é".to_owned()));
        host.ime(ImeEvent::End);
        assert_eq!(doc_text(platform), "éhello world\n");
        let requests = drain_requests(platform);
        let edited = requests.iter().any(|request| {
            matches!(
                request,
                Request::Action(id, ShellAction::Editor(_, EditorEvent::Edited))
                    if *id == platform.cell.id
            )
        });
        assert!(edited, "{requests:?}");
    });
}

// ----- accessibility --------------------------------------------------------------------------------

#[test]
fn queued_accessibility_actions_run_on_the_next_turn_and_survive_a_busy_view() {
    with_app(&long_document(), |_app, platform, _| {
        layout_now(platform);
        let editor = platform
            .cell
            .view
            .borrow()
            .active_tab()
            .unwrap()
            .editor
            .id();
        let scroll_to = |percent: f32| AccessAction::ScrollTo {
            horizontal: None,
            vertical: Some(percent),
        };
        // The sink answers the UIA thread at once; the UI thread does the work later.
        assert!(platform.actions.perform(editor, scroll_to(100.0)));
        assert_eq!(platform.editor_scroll(), Some(0.0));
        {
            let _busy = platform.cell.view.borrow_mut();
            platform.answer_access();
        }
        assert_eq!(platform.editor_scroll(), Some(0.0), "the action is kept");
        platform.answer_access();
        let end = platform.editor_scroll().unwrap();
        assert!(end > 100.0, "{end}");
        // Nothing is left to run.
        set_editor_scroll(platform, 0.0);
        platform.answer_access();
        assert_eq!(platform.editor_scroll(), Some(0.0));
    });
}

#[test]
fn an_accessibility_action_on_a_title_bar_item_reaches_the_shell() {
    with_app("hello\n", |app, platform, _| {
        let tree = platform.access_tree().expect("the view is free");
        let toggle = tree
            .nodes()
            .iter()
            .find(|node| node.role == Role::ToggleButton && node.name == "Sidebar")
            .expect("the sidebar toggle")
            .id;
        let before = platform.cell.view.borrow().layout().sidebar_visible();
        assert!(platform.actions.perform(toggle, AccessAction::Toggle));
        // The first turn takes the action, the second one runs what it asked for.
        app.pump();
        app.pump();
        let after = platform.cell.view.borrow().layout().sidebar_visible();
        assert_ne!(before, after);
    });
}

#[test]
fn the_accessibility_tree_is_published_once_a_client_asks_and_follows_the_view() {
    with_app("hello\n", |app, platform, _| {
        let hwnd = hwnd_of(app, platform);
        assert!(!platform.uia_active.get());
        send_message(hwnd, WM_GETOBJECT, 0, 0);
        assert!(platform.uia_active.get());
        let title = platform.env.controller.i18n().text("window-title-app");
        let tree = platform.uia.borrow().as_ref().unwrap().tree();
        assert!(tree.len() > 1);
        assert_eq!(tree.root().unwrap().name, title);

        // An edit repaints and publishes the new tree.
        send_message(hwnd, WM_CHAR, usize::from(b'!'), 0);
        app.pump();
        let published = platform.uia.borrow().as_ref().unwrap().tree();
        assert_eq!(published.len(), platform.access_tree().unwrap().len());

        // A busy view has no tree to publish.
        let _busy = platform.cell.view.borrow_mut();
        assert!(platform.access_tree().is_none());
    });
}

#[test]
fn a_platform_that_is_not_attached_still_answers_what_needs_no_window() {
    with_app(&long_document(), |_app, platform, _| {
        layout_now(platform);
        let spare = spare_window();
        let loose = bare(platform);
        assert_eq!(
            format!("{loose:?}"),
            format!(
                "Platform {{ window: {:?}, tsf: false, uia: false, .. }}",
                platform.cell.id
            )
        );
        assert!(format!("{platform:?}").contains("uia: true"));

        // It has no text services: nothing is recorded for them.
        loose.notify_text_services();
        assert!(loose.shadow.borrow().is_none());
        // A touch contact has no window to ask about, and the taskbar no window to decorate.
        assert!(
            loose
                .on_message(WM_POINTERDOWN, WPARAM(0x7777), LPARAM(0))
                .is_none()
        );
        assert_eq!(loose.scroll_offset(), None);
        // Nothing to detach.
        loose.disconnect();

        // Without objects it still takes the accessibility actions, once it has a window.
        *locked(&loose.actions.wake) = Some(WakeHandle::new(spare.hwnd()));
        let editor = platform
            .cell
            .view
            .borrow()
            .active_tab()
            .unwrap()
            .editor
            .id();
        let action = AccessAction::ScrollTo {
            horizontal: None,
            vertical: Some(100.0),
        };
        assert!(loose.actions.perform(editor, action));
        loose.sync(&spare, true);
        assert!(platform.editor_scroll().unwrap() > 100.0);
    });
}

// ----- the text for UI Automation -----------------------------------------------------------------------

/// What the bridge was given for the editor on screen, once a client asked for the window.
fn registered_text(app: &UiApp, platform: &Platform) -> Arc<EditorText> {
    send_message(hwnd_of(app, platform), WM_GETOBJECT, 0, 0);
    let text = platform.text.borrow().clone();
    text.expect("the editor is registered")
}

/// Runs `client` on a thread of its own, like a screen reader, while this one serves the window
/// as the loop of the application does.
fn with_client<T: Send>(app: &UiApp, client: impl FnOnce() -> T + Send) -> T {
    std::thread::scope(|scope| {
        let client = scope.spawn(client);
        while !client.is_finished() {
            let mut message = MSG::default();
            // SAFETY: a standard message pump on the calling thread with a valid MSG buffer.
            unsafe {
                while PeekMessageW(&mut message, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&message);
                    DispatchMessageW(&message);
                }
            }
            app.pump();
            std::thread::sleep(Duration::from_millis(1));
        }
        client.join().unwrap()
    })
}

/// Asks until there is an answer: a machine under load can need longer than the time limit of
/// one question, and what a client asks for happens in a later turn of the window.
fn answered<T>(mut ask: impl FnMut() -> Option<T>) -> T {
    std::iter::repeat_with(|| {
        std::thread::sleep(Duration::from_millis(10));
        ask()
    })
    .take(3000)
    .flatten()
    .next()
    .expect("an answer")
}

/// The numbers of an array UI Automation returned; destroys the array.
fn take_numbers(array: *mut SAFEARRAY) -> Vec<f64> {
    // SAFETY: the caller owns the array, its elements are doubles and every index is inside it.
    unsafe {
        let numbers = (0..=SafeArrayGetUBound(array, 1).unwrap())
            .map(|index| {
                let mut number = 0.0_f64;
                SafeArrayGetElement(array, &index, (&raw mut number).cast()).unwrap();
                number
            })
            .collect();
        SafeArrayDestroy(array).unwrap();
        numbers
    }
}

#[test]
fn a_screen_reader_reads_selects_and_scrolls_the_document_from_its_own_thread() {
    let text = format!(
        "Some **bold** words.\n\n{}",
        "One more line.\n\n".repeat(300)
    );
    with_app(&text, |app, platform, _| {
        layout_now(platform);
        let hwnd = hwnd_of(app, platform);
        let word = text_host(platform)
            .range_rect(7..11)
            .expect("the word is on screen");
        let scale = platform.cell.view.borrow().layout().scale();
        let mut middle = POINT {
            x: ((word.x + word.width / 2.0) * scale) as i32,
            y: ((word.y + word.height / 2.0) * scale) as i32,
        };
        // SAFETY: a live window of this thread and a valid POINT.
        unsafe { ClientToScreen(hwnd, &mut middle) }.unwrap();
        let handle = hwnd.0 as isize;

        with_client(app, || {
            let _com = ComGuard::multi_threaded().unwrap();
            // SAFETY: COM calls on live interfaces this thread owns; the arguments outlive them.
            unsafe {
                let automation: IUIAutomation =
                    CoCreateInstance(&CUIAutomation8, None::<&IUnknown>, CLSCTX_INPROC_SERVER)
                        .unwrap();
                let is_document = automation
                    .CreatePropertyCondition(
                        UIA_ControlTypePropertyId,
                        &VARIANT::from(UIA_DocumentControlTypeId.0),
                    )
                    .unwrap();
                let editor = answered(|| {
                    automation
                        .ElementFromHandle(HWND(handle as *mut c_void))
                        .and_then(|window| window.FindFirst(TreeScope_Descendants, &is_document))
                        .ok()
                });
                let pattern: IUIAutomationTextPattern =
                    editor.GetCurrentPatternAs(UIA_TextPatternId).unwrap();
                let selected = || {
                    let ranges = pattern.GetSelection().unwrap();
                    let range = ranges.GetElement(0).unwrap();
                    range.GetText(-1).unwrap().to_string()
                };
                let visible = || {
                    let ranges = pattern.GetVisibleRanges().unwrap();
                    let range = ranges.GetElement(0).unwrap();
                    range.GetText(-1).unwrap().to_string()
                };

                let whole = pattern.DocumentRange().unwrap();
                assert_eq!(whole.GetText(-1).unwrap().to_string(), text);
                assert_eq!(selected(), "", "a caret");
                let top = visible();
                assert!(top.starts_with("Some **bold** words.\n"), "{top:?}");
                assert!(top.len() < text.len() / 2, "{top:?}");

                // Where a word is, and which word is there.
                let word = whole.FindText(&BSTR::from("bold"), false, false).unwrap();
                let rect = answered(|| {
                    let numbers = take_numbers(word.GetBoundingRectangles().unwrap());
                    (!numbers.is_empty()).then_some(numbers)
                });
                assert_eq!(rect.len(), 4, "one rectangle: {rect:?}");
                let (x, y) = (f64::from(middle.x), f64::from(middle.y));
                assert!(rect[0] < x && x < rect[0] + rect[2], "{x} in {rect:?}");
                assert!(rect[1] < y && y < rect[1] + rect[3], "{y} in {rect:?}");
                let found = answered(|| pattern.RangeFromPoint(middle).ok());
                found.ExpandToEnclosingUnit(TextUnit_Word).unwrap();
                assert_eq!(found.GetText(-1).unwrap().to_string(), "bold");

                word.Select().unwrap();
                answered(|| (selected() == "bold").then_some(()));
                // Reading on scrolls the text and leaves the selection alone.
                let last = whole
                    .FindText(&BSTR::from("One more line."), true, false)
                    .unwrap();
                last.ScrollIntoView(false).unwrap();
                answered(|| (!visible().starts_with("Some")).then_some(()));
                assert_eq!(selected(), "bold");
            }
        });
        assert_eq!(text_host(platform).selection(), Selection::new(7, 11));
        assert!(platform.editor_scroll().unwrap() > 100.0);
    });
}

#[test]
fn a_question_about_the_text_on_screen_is_answered_or_given_up_but_never_waits_for_ever() {
    with_app("hello world\n", |app, platform, _| {
        layout_now(platform);
        let text = registered_text(app, platform);
        let word = text_host(platform).range_rect(0..5).unwrap();
        let middle = Point::new(word.x + word.width / 2.0, word.y + word.height / 2.0);

        // The UI thread asks itself: answered at once.
        assert_eq!(text.bounding_rects(0..5).len(), 1);
        let offset = text.offset_from_point(middle).expect("a point on the word");
        assert!((1..5).contains(&offset), "{offset}");
        // In the middle of an event the view cannot be asked.
        {
            let _busy = platform.cell.view.borrow_mut();
            assert!(text.bounding_rects(0..5).is_empty());
            assert_eq!(text.offset_from_point(middle), None);
        }
        // The UI thread waits for the thread that asks it.
        let rects = std::thread::scope(|scope| {
            let client = scope.spawn(|| text.bounding_rects(0..5));
            client.join().unwrap()
        });
        assert!(rects.is_empty(), "{rects:?}");
        // What was given up is gone with the next turn.
        app.pump();
        assert!(locked(&platform.actions.items).is_empty());

        // An editor that is not on screen (any more) has no geometry and is not changed.
        let gone = EditorText {
            editor: WidgetId::allocate(),
            snapshot: Mutex::new(text.document()),
            queue: Arc::clone(&platform.actions),
        };
        assert!(gone.bounding_rects(0..5).is_empty());
        assert_eq!(gone.offset_from_point(middle), None);
        gone.select(0..5);
        gone.scroll_into_view(0..5, true);
        platform.answer_access();
        assert_eq!(text_host(platform).selection(), Selection::caret(0));

        // The window goes while a client still holds the text: it can be read, nobody is asked,
        // and what the client wants done is not kept.
        platform.disconnect();
        assert!(platform.text.borrow().is_none());
        assert!(text.bounding_rects(0..5).is_empty());
        text.select(0..5);
        text.scroll_into_view(0..5, true);
        assert!(locked(&platform.actions.items).is_empty());
        assert_eq!(text.document().len(), 12);
    });
}

#[test]
fn text_that_assistive_technology_selects_or_scrolls_to_leaves_its_folded_section() {
    let text = format!("# One\n\nhidden words\n\n# Two\n\n{}", long_document());
    with_app(&text, |app, platform, _| {
        layout_now(platform);
        let text = registered_text(app, platform);
        let fold = || {
            let mut view = platform.cell.view.borrow_mut();
            let tab = view.active_tab_mut().unwrap();
            tab.folds.toggle(&mut tab.editor, 0);
        };
        let is_hidden = || {
            let view = platform.cell.view.borrow();
            view.active_tab().unwrap().editor.is_offset_hidden(10)
        };
        fold();
        assert!(is_hidden());
        text.select(7..13);
        platform.answer_access();
        assert!(!is_hidden());
        assert_eq!(text_host(platform).selection(), Selection::new(7, 13));

        text_host(platform).set_selection(Selection::caret(0));
        fold();
        assert!(is_hidden());
        text.scroll_into_view(7..13, true);
        platform.answer_access();
        assert!(!is_hidden());
        // A range of an older, longer text ends where the text ends now.
        text.scroll_into_view(0..usize::MAX, false);
        platform.answer_access();
        layout_now(platform);
        assert!(platform.editor_scroll().unwrap() > 100.0);
        assert_eq!(text_host(platform).selection(), Selection::caret(0));
    });
}

#[test]
fn the_registered_text_follows_the_edits_and_the_editor_on_screen() {
    with_app("first\n", |app, platform, _| {
        let read = |text: &EditorText| {
            let document = text.document();
            document.slice(0..document.len()).into_owned()
        };
        let text = registered_text(app, platform);
        assert_eq!(read(&text), "first\n");

        // An edit gives the same object a new snapshot; the one a client reads stays whole.
        let before = text.document();
        assert!(text_host(platform).replace(0..0, "the "));
        platform.publish_access();
        assert_eq!(read(&text), "the first\n");
        assert_eq!(before.len(), 6);
        let registered = || platform.text.borrow().clone();
        assert!(Arc::ptr_eq(&text, &registered().unwrap()));

        // Another tab is another editor, and without a tab there is none.
        platform.env.controller.new_untitled(&platform.cell);
        platform.publish_access();
        let other = registered().unwrap();
        assert_ne!(other.editor, text.editor);
        assert_eq!(read(&other), "");
        {
            let mut view = platform.cell.view.borrow_mut();
            while let Some(key) = view.active_tab().map(|tab| tab.key) {
                view.close_tab(key);
            }
        }
        platform.publish_access();
        assert!(registered().is_none());
    });
}

// ----- the taskbar button -----------------------------------------------------------------------------

struct Recorder(Rc<RefCell<Vec<i32>>>);

impl TaskbarApi for Recorder {
    fn set_state(&mut self, _hwnd: HWND, state: TBPFLAG) -> windows::core::Result<()> {
        self.0.borrow_mut().push(state.0);
        Ok(())
    }

    fn set_value(
        &mut self,
        _hwnd: HWND,
        _completed: u64,
        _total: u64,
    ) -> windows::core::Result<()> {
        Ok(())
    }
}

#[derive(Debug)]
struct Taskbars {
    created: Rc<Cell<usize>>,
    states: Rc<RefCell<Vec<i32>>>,
    fail: bool,
}

impl TaskbarFactory for Taskbars {
    fn create(&self) -> Result<Box<dyn TaskbarApi>, WinError> {
        self.created.set(self.created.get() + 1);
        if self.fail {
            return Err(WinError::Invalid("no taskbar"));
        }
        Ok(Box::new(Recorder(Rc::clone(&self.states))))
    }
}

/// The seams, the number of taskbar objects made and the progress states they were given.
type TaskbarSeams = (Seams, Rc<Cell<usize>>, Rc<RefCell<Vec<i32>>>);

fn taskbar_seams(fail: bool) -> TaskbarSeams {
    let created = Rc::new(Cell::new(0));
    let states = Rc::new(RefCell::new(Vec::new()));
    let factory = Taskbars {
        created: Rc::clone(&created),
        states: Rc::clone(&states),
        fail,
    };
    let seams = Seams {
        taskbar: Some(Rc::new(factory)),
        ..Seams::default()
    };
    (seams, created, states)
}

#[test]
fn progress_is_shown_by_one_taskbar_object_per_window_made_on_the_first_request() {
    let (seams, created, states) = taskbar_seams(false);
    with_seams("hello\n", seams, |_app, platform, _| {
        let progress = Progress::Normal {
            completed: 3,
            total: 10,
        };
        // No window yet: nothing is asked of the taskbar.
        bare(platform).set_progress(progress);
        assert_eq!(created.get(), 0);
        // The taskbar object is in use (a modal loop): the request is dropped.
        {
            let _busy = platform.taskbar.borrow_mut();
            platform.set_progress(progress);
        }
        assert_eq!(created.get(), 0);
        assert!(states.borrow().is_empty());

        platform.set_progress(progress);
        assert_eq!(created.get(), 1);
        assert_eq!(*states.borrow(), [TBPF_NORMAL.0]);
        // The next request uses the object that exists.
        platform.set_progress(Progress::None);
        assert_eq!(created.get(), 1);
        assert_eq!(*states.borrow(), [TBPF_NORMAL.0, TBPF_NOPROGRESS.0]);
    });
}

#[test]
fn a_taskbar_that_cannot_be_made_is_asked_for_again_with_the_next_request() {
    let (seams, created, states) = taskbar_seams(true);
    with_seams("hello\n", seams, |_app, platform, _| {
        let progress = Progress::Normal {
            completed: 1,
            total: 2,
        };
        platform.set_progress(progress);
        assert!(platform.taskbar.borrow().is_none());
        platform.set_progress(progress);
        assert_eq!(created.get(), 2);
        assert!(states.borrow().is_empty());
    });
}

// ----- scrolling -------------------------------------------------------------------------------------------

#[test]
fn a_window_without_a_document_scrolls_a_range_as_tall_as_its_viewport() {
    with_app("hello\n", |_app, platform, _| {
        close_active_tab(platform);
        let view = platform.cell.view.borrow();
        let area = view.layout().rects().editor.size();
        let layout = scroll_layout(&view);
        let height = f64::from(area.height);
        assert_eq!(layout.viewport, area);
        assert_eq!(layout.extent, Extent::new(height, height));
        assert_eq!(layout.line_height, 1.0);
        assert_eq!(layout.scale, view.layout().scale());
    });
}

/// Gives the scroll driver of `platform` a step that ends with `outcome`. Every scenario goes
/// through this one closure type, so that one instance of the generic `Platform::with_scroll`
/// takes all of its paths (the closures of its callers are instances of their own).
fn run_scroll(platform: &Platform, outcome: Result<(), WinError>) -> Option<()> {
    platform.with_scroll(|_| outcome)
}

/// Delivers a wheel event whose `deliver` is `deliver`, through one closure type for the same
/// reason as [`run_scroll`].
fn wheel_with(platform: &Platform, wheel: &WheelEvent, deliver: &mut dyn FnMut()) {
    platform.wheel(wheel, deliver);
}

#[test]
fn a_scroll_driver_that_cannot_run_is_dropped_and_logged() {
    with_app("hello\n", |_app, platform, _| {
        assert_eq!(run_scroll(platform, Ok(())), Some(()));
        {
            let _held = platform.scroll.borrow_mut();
            assert_eq!(run_scroll(platform, Ok(())), None);
            assert_eq!(platform.scroll_offset(), None);
        }
        assert!(platform.scroll_offset().is_some());
        assert_eq!(run_scroll(&bare(platform), Ok(())), None);

        let failed = run_scroll(platform, Err(WinError::Invalid("boom")));
        assert_eq!(failed, None);
        assert_eq!(platform.scroll_offset(), None);
        assert!(app_log(platform).contains("touch and touchpad scrolling stopped: boom"));
        // Without a driver nothing runs.
        assert_eq!(run_scroll(platform, Ok(())), None);
    });
}

#[test]
fn a_busy_view_keeps_the_scroll_frames_coming_only_while_something_moves() {
    with_app(&long_document(), |_app, platform, _| {
        let guard = platform.cell.view.borrow_mut();
        assert_eq!(platform.editor_scroll(), None);
        assert!(!platform.over_editor((300, 300)));
        assert!(!platform.scroll_frame());
        platform.scroll.borrow_mut().as_mut().unwrap().more = true;
        assert!(platform.scroll_frame());
        platform.scroll.borrow_mut().as_mut().unwrap().more = false;
        drop(guard);
        assert!(!platform.scroll_frame());
    });
}

#[test]
fn only_touch_and_touchpad_moves_of_a_tracked_contact_are_scrolling_contacts() {
    with_app(&long_document(), |_app, platform, _| {
        let pointer = |kind: PointerEventKind, pointer_type: PointerType| PointerEvent {
            kind,
            button: None,
            position: Point::new(10.0, 10.0),
            pointer_type,
            click_count: 0,
            mods: Modifiers::NONE,
        };
        let touch_move = pointer(PointerEventKind::Move, PointerType::Touch);
        assert!(
            !platform.is_scrolling_contact(&touch_move),
            "no contact yet"
        );
        platform
            .scroll
            .borrow_mut()
            .as_mut()
            .unwrap()
            .driver
            .start_contact_with(5, &mut |_, _| Ok(()))
            .unwrap();
        assert!(platform.is_scrolling_contact(&touch_move));
        assert!(
            platform.is_scrolling_contact(&pointer(PointerEventKind::Move, PointerType::Touchpad))
        );
        assert!(
            !platform.is_scrolling_contact(&pointer(PointerEventKind::Move, PointerType::Mouse))
        );
        assert!(
            !platform.is_scrolling_contact(&pointer(PointerEventKind::Down, PointerType::Touch))
        );
        // The contact keeps the pump going until it lifts.
        assert!(platform.scroll.borrow().as_ref().unwrap().busy());
    });
}

#[test]
fn a_contact_on_the_editor_starts_from_the_position_the_editor_has() {
    with_app(&long_document(), |_app, platform, _| {
        layout_now(platform);
        // The driver learns the scroll range of the laid-out document in a pump turn; until
        // then it only knows the range of the empty editor of the attach (and clamps to it).
        assert!(!platform.scroll_frame());
        let inside = editor_pixel(platform);
        let msg = WM_POINTERDOWN;
        let wparam = WPARAM(0x7777);
        set_editor_scroll(platform, 400.0);
        // A pen stays a pointer; a pointer the system does not know, one on the title bar and a
        // busy driver leave the driver where it was.
        platform.route_contact(msg, wparam, true, Some(inside));
        platform.route_contact(msg, wparam, false, None);
        platform.route_contact(msg, wparam, false, Some((2, 2)));
        {
            let _busy = platform.scroll.borrow_mut();
            platform.route_contact(msg, wparam, false, Some(inside));
        }
        assert_eq!(platform.scroll_offset(), Some(0.0));
        // Over the editor the driver continues from the editor's own offset.
        platform.route_contact(msg, wparam, false, Some(inside));
        let offset = platform.scroll_offset().unwrap();
        assert!((offset - 400.0).abs() < 0.5, "{offset}");
        // Without a driver there is nobody to hand the contact to.
        bare(platform).route_contact(msg, wparam, false, Some(inside));
    });
}

#[test]
fn a_wheel_over_a_window_without_a_tab_is_delivered_and_nothing_else() {
    with_app(&long_document(), |app, platform, _| {
        layout_now(platform);
        app.pump();
        let wheel = wheel_event();
        close_active_tab(platform);
        let mut delivered = false;
        wheel_with(platform, &wheel, &mut || delivered = true);
        assert!(delivered);
        assert_eq!(platform.scroll_offset(), Some(0.0));
        // There is no motion to carry to a window without a document.
        assert!(!platform.scroll_frame());
    });
}

#[test]
fn a_wheel_is_not_undone_while_the_view_is_busy_or_the_editor_is_gone() {
    with_app(&long_document(), |app, platform, _| {
        layout_now(platform);
        app.pump();
        let wheel = wheel_event();
        // The view is busy when the editor has handled the wheel: nothing is undone.
        let reader = platform.cell.view.borrow();
        wheel_with(platform, &wheel, &mut || {});
        drop(reader);
        assert_eq!(platform.scroll_offset(), Some(0.0));
        // The editor loses its tab while it handles the wheel.
        wheel_with(platform, &wheel, &mut || close_active_tab(platform));
        assert_eq!(platform.scroll_offset(), Some(0.0));
    });
}

#[test]
fn activation_follows_the_window_without_losing_the_scroll_driver() {
    with_app("hello\n", |_app, platform, _| {
        platform.activation_changed(true);
        assert!(platform.scroll_offset().is_some());
        platform.activation_changed(false);
        assert!(platform.scroll_offset().is_some());
    });
}

#[test]
fn disconnecting_releases_what_is_not_in_use() {
    with_app("hello\n", |_app, platform, _| {
        {
            let _scroll = platform.scroll.borrow_mut();
            let _taskbar = platform.taskbar.borrow_mut();
            let _tsf = platform.tsf.borrow_mut();
            platform.disconnect();
        }
        assert!(platform.scroll_offset().is_some(), "the driver was in use");
        assert!(platform.tsf.borrow().is_some(), "they were in use");
        platform.disconnect();
        assert_eq!(platform.scroll_offset(), None);
        assert!(platform.tsf.borrow().is_none());
    });
}

#[test]
fn nothing_holds_the_database_when_the_application_has_left() {
    let mut store = std::rc::Weak::new();
    with_app("hello\n", |app, platform, _| {
        assert!(platform.drops.borrow().is_some());
        assert!(platform.tsf.borrow().is_some());
        store = Rc::downgrade(&app.controller().docs().env().store);
    });
    // SQLite writes its log back into the database and deletes it when the last connection
    // closes, so one that stays open leaves the log on disk at every exit.
    assert_eq!(store.strong_count(), 0);
}

// ----- the text store's view of the document ------------------------------------------------------------

#[test]
fn text_services_are_told_only_what_changed_while_the_view_is_free() {
    with_app("hello\n", |_app, platform, _| {
        platform.notify_text_services();
        let first = platform
            .shadow
            .borrow()
            .as_ref()
            .map(|s| (s.version, s.text.clone()));
        assert_eq!(first.as_ref().map(|s| s.1.as_str()), Some("hello\n"));

        let host = text_host(platform);
        assert!(host.replace(0..0, "oh "));
        {
            let _busy = platform.cell.view.borrow_mut();
            platform.notify_text_services();
        }
        assert_eq!(
            platform.shadow.borrow().as_ref().map(|s| s.text.clone()),
            Some("hello\n".to_owned())
        );
        platform.notify_text_services();
        {
            let slot = platform.shadow.borrow();
            let shadow = slot.as_ref().unwrap();
            assert_eq!(shadow.text, "oh hello\n");
            assert!(shadow.version > first.unwrap().0);
        }

        // Nothing changed: the shadow stays as it is.
        let told = platform
            .shadow
            .borrow()
            .as_ref()
            .map(|s| (s.version, s.selection));
        platform.notify_text_services();
        let unchanged = platform
            .shadow
            .borrow()
            .as_ref()
            .map(|s| (s.version, s.selection));
        assert_eq!(unchanged, told);
        // A moved selection alone is noted without a new text version.
        host.set_selection(Selection { anchor: 1, head: 3 });
        platform.notify_text_services();
        {
            let slot = platform.shadow.borrow();
            let shadow = slot.as_ref().unwrap();
            assert_eq!(shadow.selection, Selection { anchor: 1, head: 3 });
            assert_eq!(Some(shadow.version), told.map(|(version, _)| version));
        }

        // Without a tab there is nothing to follow.
        close_active_tab(platform);
        platform.notify_text_services();
        assert!(platform.shadow.borrow().is_none());
    });
}

/// The whole text as the text services read it through an edit session of the real thread
/// manager.
fn tsf_text(platform: &Platform) -> String {
    let slot = platform.tsf.borrow();
    let services = slot.as_ref().expect("text services are running");
    services.set_focus();
    let context = services.context().clone();
    let text = Rc::new(RefCell::new(String::new()));
    let read = Rc::clone(&text);
    let session = services
        .edit_session(TF_ES_READ | TF_ES_SYNC, move |ec| {
            // SAFETY: plain calls on the live context of the window and the ranges it hands out;
            // the buffer outlives the call.
            unsafe {
                let range = context.GetStart(ec).expect("the start of the text");
                let end = context.GetEnd(ec).expect("the end of the text");
                range
                    .ShiftEndToRange(ec, &end, TF_ANCHOR_END)
                    .expect("the range spans the text");
                let mut buffer = vec![0u16; 256];
                let mut got = 0u32;
                range
                    .GetText(ec, 0, &mut buffer, &mut got)
                    .expect("the text is read");
                *read.borrow_mut() = String::from_utf16_lossy(&buffer[..got as usize]);
            }
            Ok(())
        })
        .expect("the edit session is requested");
    assert!(session.is_ok(), "read session: {session:?}");
    text.take()
}

/// Writes `text` at the start of the text through an edit session, as a text service does.
fn tsf_write(platform: &Platform, text: &str) {
    let slot = platform.tsf.borrow();
    let services = slot.as_ref().expect("text services are running");
    let context = services.context().clone();
    let units: Vec<u16> = text.encode_utf16().collect();
    let session = services
        .edit_session(TF_ES_READWRITE | TF_ES_SYNC, move |ec| {
            // SAFETY: plain calls on the live context of the window and the range it hands out;
            // the text outlives the call.
            unsafe {
                let range = context.GetStart(ec).expect("the start of the text");
                range.SetText(ec, 0, &units)
            }
        })
        .expect("the edit session is requested");
    assert!(session.is_ok(), "write session: {session:?}");
}

#[test]
fn a_tab_switch_gives_text_services_the_text_of_the_new_document() {
    with_app("first\n", |_app, platform, _| {
        platform.notify_text_services();
        // The text services read the first document: the store caches its text.
        assert_eq!(tsf_text(platform), "first\n");

        platform.env.controller.new_untitled(&platform.cell);
        assert!(text_host(platform).replace(0..0, "second\n"));
        platform.notify_text_services();
        assert_eq!(tsf_text(platform), "second\n");
    });
}

#[test]
fn a_synced_window_without_a_tab_or_with_a_busy_view_keeps_what_it_has() {
    with_app("hello\n", |_app, platform, _| {
        let spare = spare_window();
        let provider = Rc::clone(&platform.objects.borrow().clone().unwrap());
        let key = ObjectKey {
            kind: ObjectKind::Math as u8,
            source: "k".to_owned(),
            font_bits: 0,
            color: [0, 0, 0, 255],
            base: None,
        };
        // A finished job is stored even when the view cannot be told.
        provider
            .done
            .borrow_mut()
            .push(Done::Scene(key.clone(), None));
        let entry_of = |key: &ObjectKey| provider.entries.borrow().get(key).map(|slot| slot.entry);
        // Nor is anything dropped then, whatever the budget is: what is shown is not known.
        let budget = provider.budget.replace(0);
        {
            let _busy = platform.cell.view.borrow_mut();
            platform.sync(&spare, true);
        }
        provider.budget.set(budget);
        assert_eq!(entry_of(&key), Some(Entry::Failed));
        // Pictures that cannot be decoded (here: no graphics on this window) fail.
        let picture = ObjectKey {
            source: "p".to_owned(),
            ..key
        };
        provider
            .done
            .borrow_mut()
            .push(Done::Image(picture.clone(), Some(b"not an image".to_vec())));
        close_active_tab(platform);
        platform.sync(&spare, true);
        assert_eq!(entry_of(&picture), Some(Entry::Failed));
    });
}

// ----- spelling ----------------------------------------------------------------------------------------------------

/// Exclusive use of a resource of the machine across processes (the same named mutex as the
/// spelling tests of `ssw-win`).
struct MachineLock(HANDLE);

impl MachineLock {
    fn acquire(resource: &str) -> Self {
        let name = HSTRING::from(format!(r"Local\ssw-win-tests-{resource}"));
        // SAFETY: `name` is a valid NUL-terminated string; default security attributes.
        let handle = unsafe { CreateMutexW(None, false, &name) }.expect("CreateMutexW");
        // SAFETY: `handle` is the mutex that was just created or opened.
        let outcome = unsafe { WaitForSingleObject(handle, INFINITE) };
        assert!(
            [WAIT_OBJECT_0, WAIT_ABANDONED].contains(&outcome),
            "the lock was not acquired: wait result {}",
            outcome.0
        );
        Self(handle)
    }
}

impl Drop for MachineLock {
    fn drop(&mut self) {
        // SAFETY: releases and closes the mutex this value acquired on this thread.
        unsafe {
            let _ = ReleaseMutex(self.0);
            let _ = CloseHandle(self.0);
        }
    }
}

/// The kinds of user dictionary file of a language folder.
const DICTIONARY_FILE_NAMES: [&str; 3] = ["default.dic", "default.exc", "default.acl"];

/// The user's dictionary files of the folders `neutral` and `languages`, put back on drop.
struct DictionaryFiles {
    /// Every file with its content, `None` for a file that did not exist.
    saved: Vec<(PathBuf, Option<Vec<u8>>)>,
    /// Declared after `saved`: released once the files are restored. Tests that can change the
    /// dictionary files run one at a time across the processes of a parallel run: a snapshot
    /// taken while another test's changes are in place would "restore" them.
    _exclusive: MachineLock,
}

impl DictionaryFiles {
    /// Snapshots the files of the user's spelling folder (`%APPDATA%\Microsoft\Spelling`).
    fn protect(languages: &[String]) -> Self {
        let appdata = std::env::var_os("APPDATA").expect("APPDATA is set for a user session");
        Self::protect_in(&Path::new(&appdata).join(r"Microsoft\Spelling"), languages)
    }

    /// Snapshots the files of the `neutral` folder and of the folders of `languages` below
    /// `root`.
    fn protect_in(root: &Path, languages: &[String]) -> Self {
        let exclusive = MachineLock::acquire("spelling-dictionaries");
        let mut saved = Vec::new();
        let folders = std::iter::once("neutral").chain(languages.iter().map(String::as_str));
        for folder in folders {
            for name in DICTIONARY_FILE_NAMES {
                let path = root.join(folder).join(name);
                let content = std::fs::read(&path).ok();
                saved.push((path, content));
            }
        }
        Self {
            saved,
            _exclusive: exclusive,
        }
    }

    /// True when every file is as it was.
    fn unchanged(&self) -> bool {
        self.saved
            .iter()
            .all(|(path, content)| std::fs::read(path).ok() == *content)
    }

    fn restore(&self) {
        for (path, content) in &self.saved {
            // Best effort: a file the service holds open for a moment is retried by `drop`.
            match content {
                Some(bytes) => {
                    if std::fs::read(path).ok().as_ref() != Some(bytes) {
                        // Every snapshotted path is `root\<folder>\<name>`: it has a folder.
                        let folder = path.parent().expect("a dictionary file lies in a folder");
                        let _ = std::fs::create_dir_all(folder);
                        let _ = std::fs::write(path, bytes);
                    }
                }
                None => {
                    let _ = std::fs::remove_file(path);
                }
            }
        }
    }
}

impl Drop for DictionaryFiles {
    fn drop(&mut self) {
        // The spell checking service may write its files a moment after the call that caused
        // it: restore until the files have been unchanged twice in a row (a file that changed
        // again starts the count anew).
        let deadline = Instant::now() + Duration::from_secs(5);
        let mut stable = 0;
        while stable < 2 && Instant::now() < deadline {
            self.restore();
            std::thread::sleep(Duration::from_millis(150));
            stable = u32::from(self.unchanged()) * (stable + 1);
        }
    }
}

/// Polls `condition`, a first time after a pause, until it holds or five seconds have passed;
/// the answer is the last one (the service applies dictionary changes on its own schedule).
fn eventually(mut condition: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
        std::thread::sleep(Duration::from_millis(50));
        let holds = condition();
        if holds | (Instant::now() >= deadline) {
            return holds;
        }
    }
}

fn unique_word() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_nanos());
    let letters: String = nanos
        .to_string()
        .bytes()
        .map(|digit| char::from(b'a' + (digit - b'0')))
        .collect();
    format!(
        "zqx{letters}{}",
        char::from(b'a' + (std::process::id() % 26) as u8)
    )
}

#[test]
fn the_spell_provider_suggests_ignores_and_adds_words_of_the_windows_checker() {
    let _com = ComGuard::apartment_threaded().unwrap();
    let factory = SpellFactory::new().unwrap();
    // The checker of the OS language, whichever language packs this machine has; a second one
    // of the same language answers what the adapter is compared with.
    let checker = factory.checker(&[]).unwrap();
    let direct = factory.checker(&[]).unwrap();
    let languages: Vec<String> = checker.languages().map(str::to_owned).collect();
    let spell = WindowsSpell(RefCell::new(checker));
    // Declared last: the files are restored before the checkers are released.
    let _files = DictionaryFiles::protect(&languages);

    // A word no dictionary knows is reported over its whole length, not with the full stop.
    let ignored = unique_word();
    let text = format!("{ignored}.");
    assert_eq!(spell.check(&text), [0..ignored.len()]);

    // The suggestions are the ones the checker makes, in its order.
    let word = unique_word();
    assert_eq!(spell.suggestions(&word), direct.suggestions(&word).unwrap());

    // An ignored word is accepted for the session.
    spell.ignore(&ignored);
    assert!(eventually(|| spell.check(&text).is_empty()));

    // A word added to the user dictionary is accepted (the guard puts the dictionary back).
    let added = format!("{}x", unique_word());
    let text = format!("{added}.");
    assert_eq!(spell.check(&text), [0..added.len()]);
    spell.add_to_dictionary(&added);
    assert!(eventually(|| spell.check(&text).is_empty()));
}

#[test]
fn the_dictionary_guard_puts_back_changed_and_removed_files_and_removes_new_ones() {
    let root = tempfile::tempdir().unwrap();
    let file = |folder: &str, name: &str| root.path().join(folder).join(name);
    std::fs::create_dir_all(root.path().join("neutral")).unwrap();
    std::fs::write(file("neutral", "default.dic"), "alpha").unwrap();
    std::fs::write(file("neutral", "default.acl"), "gamma").unwrap();
    {
        let languages = ["xx-XX".to_owned()];
        let guard = DictionaryFiles::protect_in(root.path(), &languages);
        assert!(guard.unchanged());
        // The folder with its files is gone, and files of folders that were not there appear.
        std::fs::remove_dir_all(root.path().join("neutral")).unwrap();
        std::fs::create_dir_all(root.path().join("xx-XX")).unwrap();
        std::fs::write(file("xx-XX", "default.exc"), "delta").unwrap();
        assert!(!guard.unchanged());
    }
    assert_eq!(
        std::fs::read(file("neutral", "default.dic")).unwrap(),
        b"alpha"
    );
    assert_eq!(
        std::fs::read(file("neutral", "default.acl")).unwrap(),
        b"gamma"
    );
    assert!(!file("neutral", "default.exc").exists());
    assert!(!file("xx-XX", "default.exc").exists());
}

// ----- dropping on the window --------------------------------------------------------------------------------------

fn drop_carets(platform: &Platform) -> usize {
    drop_caret_rects(platform).len()
}

fn drop_caret_rects(platform: &Platform) -> Vec<Rect> {
    let mut canvas = RecordingCanvas::new();
    platform
        .cell
        .view
        .borrow_mut()
        .paint(&mut canvas, &platform.env.text, false);
    canvas
        .ops()
        .filter_map(|op| match op {
            DrawOp::FillRect { rect, .. } if (rect.width - 2.0).abs() < 1e-3 => Some(*rect),
            _ => None,
        })
        .collect()
}

fn drops_of(platform: &Platform) -> WindowDrops {
    WindowDrops {
        cell: Rc::clone(&platform.cell),
        env: Rc::clone(&platform.env),
    }
}

/// A drag at the DIP position `at` of the window.
fn drag_at(platform: &Platform, at: Point, text: bool) -> DragEvent<'static> {
    let scale = platform.cell.view.borrow().layout().scale();
    DragEvent {
        x: (at.x * scale).round() as i32,
        y: (at.y * scale).round() as i32,
        keys: DragKeys::default(),
        allowed: AllowedEffects::ALL,
        kinds: DropKinds {
            files: false,
            text,
            html: false,
        },
        files: &[],
    }
}

#[test]
fn dragged_text_shows_a_drop_caret_until_the_drag_leaves() {
    with_app("hello world\n", |_app, platform, _| {
        layout_now(platform);
        let drops = drops_of(platform);
        let caret: Rect = text_host(platform).range_rect(6..6).unwrap();
        let over = Point::new(caret.x + 1.0, caret.y + caret.height / 2.0);
        let event = drag_at(platform, over, true);
        let base = drop_carets(platform);

        // Over text the drop caret appears; the answer is the effect Windows would pick.
        assert_eq!(drops.drag_enter(&event), Effect::Copy);
        assert_eq!(drop_carets(platform), base + 1);
        assert_eq!(drops.drag_over(&event), Effect::Copy);
        let moved = drag_at(platform, Point::new(caret.x + 1.0, caret.y + 1.0), true);
        assert_eq!(drops.drag_over(&moved), Effect::Copy);
        drops.drag_leave();
        assert_eq!(drop_carets(platform), base);

        // Files and other kinds of data show no caret.
        let files = drag_at(platform, over, false);
        assert_eq!(drops.drag_over(&files), Effect::Copy);
        assert_eq!(drop_carets(platform), base);

        // A busy view is not touched; the pointer is taken as DIPs (scale 1).
        let _busy = platform.cell.view.borrow_mut();
        assert_eq!(drops.drag_over(&event), Effect::Copy);
        drops.drag_leave();
        let at = drops.point(&event);
        assert_eq!(at, Point::new(event.x as f32, event.y as f32));
    });
}

#[test]
fn the_drop_caret_is_under_the_pointer_at_any_scale() {
    let text = long_document();
    // In a line with others above and below it.
    let offset = text.find("number 4 ").unwrap();
    with_app(&text, |_app, platform, _| {
        for scale in [1.0, 2.0] {
            let size = platform.cell.view.borrow().layout().size();
            platform.cell.view.borrow_mut().resize(size, scale);
            layout_now(platform);
            let caret = text_host(platform).range_rect(offset..offset).unwrap();
            let before = drop_caret_rects(platform);
            let event = drag_at(platform, text_point(platform, offset), true);
            assert_eq!(drops_of(platform).drag_over(&event), Effect::Copy);
            let mut shown = drop_caret_rects(platform);
            shown.retain(|rect| !before.contains(rect));
            assert_eq!(shown.len(), 1, "at scale {scale}");
            assert!(
                close(shown[0].x, caret.x)
                    && close(shown[0].y, caret.y)
                    && close(shown[0].height, caret.height),
                "at scale {scale}: {:?} for {caret:?}",
                shown[0]
            );
            drops_of(platform).drag_leave();
        }
    });
}

#[test]
fn text_is_refused_where_the_document_is_not_in_view() {
    with_app("hello world\n", |app, platform, _| {
        layout_now(platform);
        let drops = drops_of(platform);
        let caret = text_host(platform).range_rect(6..6).unwrap();
        let over = Point::new(caret.x + 1.0, caret.y + caret.height / 2.0);
        let content = DragContent {
            text: Some("lost ".to_owned()),
            ..DragContent::default()
        };
        let base = drop_carets(platform);
        let refuse = |at: Point, reason: &str| {
            let event = drag_at(platform, at, true);
            assert_eq!(drops.drag_over(&event), Effect::None, "{reason}");
            assert_eq!(drops.dropped(&event, &content), Effect::None, "{reason}");
            assert_eq!(doc_text(platform), "hello world\n", "{reason}");
        };
        refuse(Point::new(2.0, 2.0), "over the title bar");
        assert_eq!(drop_carets(platform), base);

        app.controller().open_history(platform.cell.id, None);
        layout_now(platform);
        refuse(over, "under the version history");
        // Files are opened there as anywhere in the window.
        let mut files = drag_at(platform, over, true);
        files.kinds.files = true;
        assert_eq!(drops.drag_over(&files), Effect::Copy);

        app.controller().close_history(&platform.cell);
        layout_now(platform);
        let event = drag_at(platform, over, true);
        assert_eq!(drops.drag_over(&event), Effect::Copy);
        assert_eq!(drops.dropped(&event, &content), Effect::Copy);
        assert_eq!(doc_text(platform), "hello lost world\n");
    });
}

#[test]
fn text_is_refused_over_an_open_overlay_and_taken_beside_it() {
    let text = long_document();
    with_app(&text, |_app, platform, _| {
        layout_now(platform);
        let drops = drops_of(platform);
        let content = DragContent {
            text: Some("lost ".to_owned()),
            ..DragContent::default()
        };
        let offset = text.find("Paragraph number 4 ").unwrap();
        let beside = text_point(platform, offset);
        let over_text = drag_at(platform, beside, true);
        // The caret of a drag that comes from the text goes, and nothing is dropped.
        let refuse = |at: Point, reason: &str| {
            let event = drag_at(platform, at, true);
            assert_eq!(drops.drag_over(&event), Effect::None, "{reason}");
            let carets = drop_carets(platform);
            drops.drag_leave();
            assert_eq!(drop_carets(platform), carets, "{reason}");
            assert_eq!(drops.dropped(&event, &content), Effect::None, "{reason}");
            assert_eq!(doc_text(platform), text, "{reason}");
        };
        let overlays = |open: fn(&mut Overlays)| {
            open(platform.cell.view.borrow_mut().overlays_mut());
            layout_now(platform);
        };

        overlays(|overlays| overlays.open_find(false));
        let bar = platform.cell.view.borrow().overlays().find().panel();
        assert!(!bar.contains(beside));
        assert_eq!(drops.drag_over(&over_text), Effect::Copy);
        refuse(bar.center(), "over the find bar");

        // The dialog is modal: it takes the whole window.
        assert_eq!(drops.drag_over(&over_text), Effect::Copy);
        overlays(|overlays| overlays.open_export(&ExportSettings::default(), Motion::default()));
        refuse(beside, "behind the export dialog");
        let escape = Event::Key(KeyEvent::press(vk::ESCAPE, Modifiers::NONE));
        text_host(platform).deliver(&escape);
        layout_now(platform);

        // The find bar is still open.
        assert!(platform.cell.view.borrow().overlays().find_visible());
        assert_eq!(drops.dropped(&over_text, &content), Effect::Copy);
        assert_eq!(doc_text(platform).len(), text.len() + "lost ".len());
    });
}

#[test]
fn dropped_text_lands_under_the_pointer_and_dropped_files_open_in_tabs() {
    with_app("hello world\n", |app, platform, file| {
        layout_now(platform);
        let drops = drops_of(platform);
        let host = text_host(platform);
        let caret = host.range_rect(6..6).unwrap();
        let over = Point::new(caret.x + 1.0, caret.y + caret.height / 2.0);
        let text = |text: &str| DragContent {
            text: Some(text.to_owned()),
            ..DragContent::default()
        };

        // Over the title bar there is no text to drop on; an empty drop is refused too.
        let outside = drag_at(platform, Point::new(2.0, 2.0), true);
        assert_eq!(drops.dropped(&outside, &text("lost ")), Effect::None);
        assert_eq!(
            drops.dropped(&outside, &DragContent::default()),
            Effect::None
        );
        assert_eq!(doc_text(platform), "hello world\n");

        let event = drag_at(platform, over, true);
        assert_eq!(drops.dropped(&event, &text("big ")), Effect::Copy);
        assert_eq!(doc_text(platform), "hello big world\n");

        // A read-only editor refuses it.
        layout_now(platform);
        platform
            .cell
            .view
            .borrow_mut()
            .active_editor_mut()
            .unwrap()
            .set_read_only(true);
        assert_eq!(drops.dropped(&event, &text("more ")), Effect::None);
        assert_eq!(doc_text(platform), "hello big world\n");

        // Files are not opened inside the drop, which the drag source waits for and which can
        // arrive while a dialog is up: the drop queues them, in order, and answers with a copy.
        let second = file.with_file_name("second.md");
        std::fs::write(&second, "second\n").unwrap();
        let content = DragContent {
            files: vec![second.clone()],
            ..DragContent::default()
        };
        drain_requests(platform);
        {
            let _dialog_up = platform.env.controller.dialogs.borrow_mut();
            assert_eq!(drops.dropped(&event, &content), Effect::Copy);
        }
        assert_eq!(platform.cell.view.borrow().tabs().len(), 1);
        assert_eq!(
            drain_requests(platform),
            [Request::OpenFiles(platform.cell.id, vec![second])]
        );

        // The loop owner opens the queued files in the window that got them.
        assert_eq!(drops.dropped(&event, &content), Effect::Copy);
        app.pump();
        let view = platform.cell.view.borrow();
        let path = view.active_tab().unwrap().entry.path().unwrap();
        assert_eq!(path.file_name().unwrap(), "second.md");
    });
}

/// A drag of `files` from Explorer at the DIP position `at` with `keys` held.
fn drag_files<'a>(
    platform: &Platform,
    at: Point,
    files: &'a [PathBuf],
    keys: DragKeys,
) -> DragEvent<'a> {
    DragEvent {
        keys,
        kinds: DropKinds {
            files: true,
            ..DropKinds::default()
        },
        files,
        ..drag_at(platform, at, false)
    }
}

/// Shows a workspace beside the document `file`. Its rows: the folder `inbox`, then `a.md` and
/// `p.png`.
fn show_space(app: &UiApp, platform: &Platform, file: &Path) -> PathBuf {
    let space = file.with_file_name("space");
    std::fs::create_dir_all(space.join("inbox")).unwrap();
    std::fs::write(space.join("a.md"), "# A\n").unwrap();
    std::fs::write(space.join("p.png"), b"png").unwrap();
    let space = canonical_path(&space);
    app.controller().show_workspace(&platform.cell, &space);
    layout_now(platform);
    space
}

/// The key and the center of the sidebar row `index`.
fn tree_row(platform: &Platform, index: usize) -> (u64, Point) {
    let view = platform.cell.view.borrow();
    let sidebar = view.sidebar().expect("a workspace is shown");
    (
        sidebar.row_key(index).expect("the row exists"),
        sidebar.row_rect(index).center(),
    )
}

/// A point that belongs to the text offset `offset` of the active document.
fn text_point(platform: &Platform, offset: usize) -> Point {
    let view = platform.cell.view.borrow();
    let caret = view.active_tab().unwrap().editor.rect_at(offset).unwrap();
    Point::new(caret.x + 1.0, caret.y + caret.height / 2.0)
}

fn files_content(files: &[PathBuf]) -> DragContent {
    DragContent {
        files: files.to_vec(),
        ..DragContent::default()
    }
}

#[test]
fn files_dropped_on_the_tree_go_into_the_folder_by_the_rules_of_windows() {
    with_app("hello\n", |app, platform, file| {
        let space = show_space(app, platform, file);
        let inbox = space.join("inbox");
        let files = ["one.md", "two.md"].map(|name| file.with_file_name(name));
        for file in &files {
            std::fs::write(file, "x\n").unwrap();
        }
        let content = files_content(&files);
        let drops = drops_of(platform);
        let (_, folder) = tree_row(platform, 0);
        let plain = DragKeys::default();
        let shift = DragKeys {
            shift: true,
            ..plain
        };
        let ctrl = DragKeys {
            ctrl: true,
            ..plain
        };
        let alt = DragKeys { alt: true, ..plain };
        // The files lie on the volume of the folder: they move unless a key asks for a copy.
        for (keys, effect) in [
            (plain, Effect::Move),
            (shift, Effect::Move),
            (ctrl, Effect::Copy),
            (alt, Effect::None),
        ] {
            let event = drag_files(platform, folder, &files, keys);
            assert_eq!(drops.drag_over(&event), effect, "{keys:?}");
        }

        // The drop queues the work. Explorer is told of a copy even for a move: it would delete
        // the originals itself.
        drain_requests(platform);
        for (keys, copy) in [(shift, false), (ctrl, true)] {
            let event = drag_files(platform, folder, &files, keys);
            assert_eq!(drops.dropped(&event, &content), Effect::Copy);
            assert_eq!(
                drain_requests(platform),
                [Request::FilesIntoFolder {
                    window: platform.cell.id,
                    folder: inbox.clone(),
                    files: files.to_vec(),
                    copy,
                }]
            );
        }
        let refused = drag_files(platform, folder, &files, alt);
        assert_eq!(drops.dropped(&refused, &content), Effect::None);
        assert!(drain_requests(platform).is_empty());

        // The loop owner carries it out: a copy leaves the files, a move takes them away.
        let event = drag_files(platform, folder, &files, ctrl);
        assert_eq!(drops.dropped(&event, &content), Effect::Copy);
        app.pump();
        assert!(files.iter().all(|file| file.is_file()));
        assert!(inbox.join("one.md").is_file() && inbox.join("two.md").is_file());
        let event = drag_files(platform, folder, &files, plain);
        assert_eq!(drops.dropped(&event, &content), Effect::Copy);
        app.pump();
        assert!(!files.iter().any(|file| file.exists()));
        assert!(inbox.join("one (2).md").is_file() && inbox.join("two (2).md").is_file());
        assert_eq!(
            platform.cell.view.borrow().tabs().len(),
            1,
            "nothing opened"
        );
    });
}

#[test]
fn a_tree_the_user_does_not_see_takes_no_files() {
    with_app("hello\n", |app, platform, file| {
        show_space(app, platform, file);
        let files = [file.with_file_name("one.md")];
        let content = files_content(&files);
        let drops = drops_of(platform);
        let (_, folder) = tree_row(platform, 0);
        let event = drag_files(platform, folder, &files, DragKeys::default());
        let opens = || {
            assert_eq!(drops.drag_over(&event), Effect::Copy);
            drain_requests(platform);
            assert_eq!(drops.dropped(&event, &content), Effect::Copy);
            assert_eq!(
                drain_requests(platform),
                [Request::OpenFiles(platform.cell.id, files.to_vec())]
            );
        };
        // The folder search covers the tree.
        platform
            .cell
            .view
            .borrow_mut()
            .overlays_mut()
            .open_folder_search(None);
        opens();
        platform
            .cell
            .view
            .borrow_mut()
            .overlays_mut()
            .close_folder_search();
        assert_eq!(drops.drag_over(&event), Effect::Move);
        // The sidebar is hidden.
        platform.cell.view.borrow_mut().toggle_sidebar();
        opens();
        platform.cell.view.borrow_mut().toggle_sidebar();
        assert_eq!(drops.drag_over(&event), Effect::Move);
        // A busy view cannot tell where its tree is.
        let _busy = platform.cell.view.borrow_mut();
        opens();
    });
}

#[test]
fn dropped_files_that_cannot_go_into_the_folder_are_named_in_one_box() {
    with_app("hello\n", |app, platform, file| {
        let space = show_space(app, platform, file);
        let inbox = space.join("inbox");
        let (gone, loose) = (
            file.with_file_name("gone.md"),
            file.with_file_name("loose.md"),
        );
        std::fs::write(&loose, "x\n").unwrap();
        let services = ScriptedServices::new();
        *app.controller().dialogs.borrow_mut() = services.dialogs();
        services.answer(DialogKind::MessageBox, Answer::Button(MessageBoxResult::Ok));
        let into = |window, folder: &Path, files: &[PathBuf]| {
            app.controller().push(Request::FilesIntoFolder {
                window,
                folder: folder.to_path_buf(),
                files: files.to_vec(),
                copy: false,
            });
            app.pump();
        };
        // One of the three still arrives.
        into(
            platform.cell.id,
            &inbox,
            &[gone.clone(), inbox.clone(), loose.clone()],
        );
        assert!(inbox.join("loose.md").is_file());
        // A folder and a window that are gone take nothing, and nobody is asked anything.
        std::fs::write(&loose, "x\n").unwrap();
        let files = [loose.clone()];
        into(platform.cell.id, &space.join("nowhere"), &files);
        into(WindowId(999), &inbox, &files);
        app.controller().push(Request::LinkEntry(
            WindowId(999),
            loose.clone(),
            Point::ZERO,
        ));
        app.pump();
        assert!(loose.is_file());
        let shown: Vec<String> = services
            .dialog_log()
            .into_iter()
            .map(|dialog| dialog.message)
            .collect();
        assert_eq!(
            shown,
            [format!(
                "2 items could not be copied or moved:\n\n\
                 {}: The file could not be read or written.\n\
                 {}: A folder cannot be moved or copied into itself.",
                gone.display(),
                inbox.display()
            )]
        );
    });
}

#[test]
fn an_entry_of_the_tree_dropped_in_the_text_is_linked_there_and_nowhere_else() {
    with_app("hello world\n", |app, platform, file| {
        show_space(app, platform, file);
        let release = |row: usize, at: Point| {
            let (source, _) = tree_row(platform, row);
            app.controller().handle_action(
                platform.cell.id,
                ShellAction::Sidebar(SidebarEvent::DragReleased {
                    source,
                    at,
                    copy: false,
                }),
            );
            layout_now(platform);
        };
        let set_read_only = |read_only: bool| {
            let mut view = platform.cell.view.borrow_mut();
            view.active_editor_mut().unwrap().set_read_only(read_only);
        };

        // Not over the text, a folder, a document that cannot be changed, the version history.
        release(1, Point::new(2.0, 2.0));
        release(0, text_point(platform, 6));
        set_read_only(true);
        release(1, text_point(platform, 6));
        set_read_only(false);
        app.controller().open_history(platform.cell.id, None);
        layout_now(platform);
        release(1, text_point(platform, 6));
        app.controller().close_history(&platform.cell);
        layout_now(platform);
        assert_eq!(doc_text(platform), "hello world\n");

        // A file becomes a link, a picture an image.
        release(1, text_point(platform, 6));
        assert_eq!(doc_text(platform), "hello [a.md](space/a.md)world\n");
        release(2, text_point(platform, 0));
        assert_eq!(
            doc_text(platform),
            "![](space/p.png)hello [a.md](space/a.md)world\n"
        );

        // Plain text has no links.
        let log = file.with_file_name("log.txt");
        std::fs::write(&log, "plain\n").unwrap();
        app.controller().open_file(&platform.cell, &log).unwrap();
        layout_now(platform);
        release(1, text_point(platform, 0));
        assert_eq!(doc_text(platform), "plain\n");
    });
}

#[test]
fn a_picture_from_another_window_that_cannot_be_copied_is_told_and_not_linked() {
    with_app("hello\n", |app, platform, file| {
        // The picture lies outside of the document's folder, so the document gets a copy. A file
        // is in the way of the folder for it.
        let picture = file.with_file_name("p.png");
        std::fs::write(&picture, red_picture()).unwrap();
        let folder = file.with_file_name("elsewhere");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("assets"), "a file").unwrap();
        let document = folder.join("doc.md");
        std::fs::write(&document, "text\n").unwrap();
        let controller = app.controller();
        let mut settings = controller.settings().clone();
        settings.attachments.location = AttachmentLocation::AssetsFolder;
        controller.install_settings(settings, false);
        controller.open_file(&platform.cell, &document).unwrap();
        layout_now(platform);
        let services = ScriptedServices::new();
        *controller.dialogs.borrow_mut() = services.dialogs();
        services.answer(DialogKind::MessageBox, Answer::Button(MessageBoxResult::Ok));

        let at = text_point(platform, 0);
        controller.push(Request::LinkEntry(platform.cell.id, picture, at));
        app.pump();
        assert_eq!(doc_text(platform), "text\n");
        assert_eq!(services.dialog_log().len(), 1);
    });
}

#[test]
fn an_entry_dragged_out_of_the_window_is_offered_and_linked_when_it_comes_back() {
    with_app("hello world\n", |app, platform, file| {
        let space = show_space(app, platform, file);
        let entry = space.join("a.md");
        let (source, _) = tree_row(platform, 1);
        let controller = app.controller();
        let drops = drops_of(platform);
        let event = drag_at(platform, text_point(platform, 6), false);
        let offered = Rc::new(RefCell::new(Vec::new()));
        let seen = Rc::clone(&offered);
        // The pointer comes back during the drag and the button goes up over the text.
        controller.set_drag_out(Box::new(move |content| {
            seen.borrow_mut().extend(content.files.clone());
            Ok(drops.dropped(&event, content))
        }));
        controller.push(Request::Action(
            platform.cell.id,
            ShellAction::DragOut(source),
        ));
        app.pump();
        assert_eq!(*offered.borrow(), std::slice::from_ref(&entry));
        assert_eq!(doc_text(platform), "hello [a.md](space/a.md)world\n");
        assert_eq!(platform.cell.view.borrow().tabs().len(), 1, "not opened");

        // An entry nobody knows starts no drag; one that fails is logged and disturbs nobody.
        controller.handle_action(platform.cell.id, ShellAction::DragOut(9_999));
        assert_eq!(offered.borrow().len(), 1);
        controller.set_drag_out(Box::new(|_| Err(WinError::Invalid("no pointer"))));
        controller.handle_action(platform.cell.id, ShellAction::DragOut(source));
        assert!(log_of(&controller.logger).contains("cannot drag a file: no pointer"));

        // The drag is over: the same file from Explorer opens.
        layout_now(platform);
        drain_requests(platform);
        let content = files_content(std::slice::from_ref(&entry));
        assert_eq!(drops_of(platform).dropped(&event, &content), Effect::Copy);
        assert_eq!(
            drain_requests(platform),
            [Request::OpenFiles(platform.cell.id, vec![entry])]
        );
    });
}

/// Stands in for the pointer: takes a drag that left the app over a window and drops it there.
struct ComesBack {
    drops: WindowDrops,
    event: DragEvent<'static>,
    /// What the window answered while the drag was over it, and to the drop.
    answers: Rc<Cell<(Effect, Effect)>>,
}

impl DragLoop for ComesBack {
    fn run(
        &mut self,
        data: &IDataObject,
        _source: &IDropSource,
        allowed: AllowedEffects,
    ) -> Result<Effect, WinError> {
        let only_copies = AllowedEffects {
            copy: true,
            ..AllowedEffects::default()
        };
        assert_eq!(allowed, only_copies, "no program may take the file away");
        let content = DragContent::from_data_object(data);
        let event = DragEvent {
            allowed,
            files: &content.files,
            ..self.event
        };
        let over = self.drops.drag_over(&event);
        let dropped = self.drops.dropped(&event, &content);
        self.answers.set((over, dropped));
        Ok(dropped)
    }
}

/// The answers to a drop that does something and to one that does nothing (see [`ComesBack`]).
const TAKEN: (Effect, Effect) = (Effect::Copy, Effect::Copy);
const REFUSED: (Effect, Effect) = (Effect::None, Effect::None);

/// The key and the center of the sidebar row `name` (a file without its extension).
fn row_named(platform: &Platform, name: &str) -> (u64, Point) {
    let rows = {
        let view = platform.cell.view.borrow();
        view.sidebar().expect("a workspace is shown").row_names()
    };
    let index = rows.iter().position(|row| row == name);
    tree_row(platform, index.expect("the sidebar shows the entry"))
}

/// Agrees to the next question `services` is asked.
fn say_yes(services: &ScriptedServices) {
    let yes = Answer::Button(MessageBoxResult::Yes);
    services.answer(DialogKind::MessageBox, yes);
}

/// Drags the sidebar entry `name` out of the window `from`, drops it at `at` in the window `to`
/// and lets the loop owner carry it out. Returns the answers of `to` (see [`ComesBack`]).
fn drag_around(
    app: &UiApp,
    from: &Platform,
    name: &str,
    to: &Platform,
    at: Point,
    keys: DragKeys,
) -> (Effect, Effect) {
    let (source, _) = row_named(from, name);
    let answers = Rc::new(Cell::new(REFUSED));
    let mut pointer = ComesBack {
        drops: drops_of(to),
        event: drag_files(to, at, &[], keys),
        answers: Rc::clone(&answers),
    };
    let controller = app.controller();
    controller.set_drag_out(Box::new(move |content| {
        crate::ui::files::offer_copies(&mut pointer, content)
    }));
    controller.handle_action(from.cell.id, ShellAction::DragOut(source));
    app.pump();
    layout_now(from);
    layout_now(to);
    answers.get()
}

/// The names in `folder`, sorted.
fn names_in(folder: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(folder)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Opens `links.md`, which links to `a.md` beside it, in the workspace `space`.
fn open_linking_note(app: &UiApp, platform: &Platform, space: &Path) {
    let links = space.join("links.md");
    std::fs::write(&links, "[a](a.md)\n").unwrap();
    app.controller().open_file(&platform.cell, &links).unwrap();
    layout_now(platform);
}

#[test]
fn an_entry_that_comes_back_to_the_tree_is_dropped_as_if_it_had_stayed_inside() {
    with_app("hello\n", |app, platform, file| {
        let space = show_space(app, platform, file);
        open_linking_note(app, platform, &space);
        let services = ScriptedServices::new();
        *app.controller().dialogs.borrow_mut() = services.dialogs();
        let plain = DragKeys::default();
        let ctrl = DragKeys {
            ctrl: true,
            ..plain
        };
        let drop_on = |name: &str, target: &str, keys: DragKeys| {
            let (_, at) = row_named(platform, target);
            drag_around(app, platform, name, platform, at, keys)
        };

        // The row of a file stands for the folder it is in, which is that of `a.md` too. A folder
        // does not go into itself.
        assert_eq!(drop_on("a", "p", plain), REFUSED);
        assert_eq!(drop_on("inbox", "inbox", plain), REFUSED);
        assert_eq!(drop_on("inbox", "inbox", ctrl), REFUSED);
        assert_eq!(names_in(&space), ["a.md", "inbox", "links.md", "p.png"]);

        // Ctrl copies, also into the folder the entry is in.
        assert_eq!(drop_on("p", "a", ctrl), TAKEN);
        assert_eq!(
            names_in(&space),
            ["a.md", "inbox", "links.md", "p (2).png", "p.png"]
        );

        // Without a key the entry moves, and the links to it follow.
        say_yes(&services);
        assert_eq!(drop_on("a", "inbox", plain), TAKEN);
        assert_eq!(names_in(&space.join("inbox")), ["a.md"]);
        assert_eq!(
            names_in(&space),
            ["inbox", "links.md", "p (2).png", "p.png"]
        );
        assert_eq!(doc_text(platform), "[a](inbox/a.md)\n");
        assert_eq!(services.dialog_log().len(), 1);
    });
}

#[test]
fn an_entry_moves_between_the_trees_of_two_windows_and_its_links_follow() {
    with_app("hello\n", |app, platform, file| {
        let space = show_space(app, platform, file);
        let inbox = space.join("inbox");
        open_linking_note(app, platform, &space);
        // The workspace of the other window is a folder of the first one's.
        let cell = app
            .controller()
            .create_window(None, Size::new(900.0, 700.0), 1.0);
        app.controller().new_untitled(&cell);
        app.controller().show_workspace(&cell, &inbox);
        app.pump();
        let other = app.platform(cell.id).expect("the window has a platform");
        layout_now(&other);
        let services = ScriptedServices::new();
        *app.controller().dialogs.borrow_mut() = services.dialogs();
        let plain = DragKeys::default();

        // Into the empty tree of the other window. Only the first window's workspace holds the
        // entry and the note that links to it.
        let sidebar = other.cell.view.borrow().layout().rects().sidebar;
        let empty = sidebar.expect("the sidebar is shown").center();
        say_yes(&services);
        let answers = drag_around(app, platform, "a", &other, empty, plain);
        assert_eq!(answers, TAKEN);
        assert_eq!(names_in(&inbox), ["a.md"]);
        assert_eq!(doc_text(platform), "[a](inbox/a.md)\n");

        // The first window shows the folder the entry is in as well: nothing to do there.
        let (_, folder) = row_named(platform, "inbox");
        let answers = drag_around(app, &other, "a", platform, folder, plain);
        assert_eq!(answers, REFUSED);
        assert_eq!(names_in(&inbox), ["a.md"]);

        // Back to the folder it came from. The first window's workspace holds both ends.
        let (_, beside) = row_named(platform, "p");
        say_yes(&services);
        let answers = drag_around(app, &other, "a", platform, beside, plain);
        assert_eq!(answers, TAKEN);
        assert_eq!(names_in(&space), ["a.md", "inbox", "links.md", "p.png"]);
        assert!(names_in(&inbox).is_empty());
        assert_eq!(doc_text(platform), "[a](a.md)\n");
        assert_eq!(services.dialog_log().len(), 2);
    });
}

#[test]
fn the_system_drag_needs_ole() {
    // No `OleGuard` on this thread: `DoDragDrop` refuses at once, before any pointer is
    // involved, so no drag starts.
    let content = files_content(&[PathBuf::from(r"C:\a.md")]);
    let refused = crate::ui::files::system_drag_out(&content).unwrap_err();
    assert!(
        matches!(
            refused,
            WinError::Os {
                context: "DoDragDrop",
                ..
            }
        ),
        "{refused:?}"
    );
}

#[test]
fn dropped_folders_open_as_workspaces_and_the_files_with_them_in_tabs() {
    with_app("hello\n", |app, platform, file| {
        let [first, second, bundle, loose] =
            ["one", "two", "note.textbundle", "loose.md"].map(|name| file.with_file_name(name));
        for folder in [&first, &second] {
            std::fs::create_dir(folder).unwrap();
        }
        ssw_convert::textbundle::write_dir(&bundle, "# Bundle\n", &[]).unwrap();
        std::fs::write(&loose, "loose\n").unwrap();
        layout_now(platform);
        // A window that is gone opens nothing, and no other one does it instead.
        let gone = Request::OpenFiles(WindowId(9_999), vec![first.clone(), second.clone()]);
        app.controller().push(gone);
        app.pump();
        assert_eq!(app.controller().windows().len(), 1);
        assert!(platform.cell.tree.borrow().is_none());

        let content = files_content(&[first.clone(), bundle, loose, second.clone()]);
        let event = drag_at(platform, text_point(platform, 0), false);
        assert_eq!(drops_of(platform).dropped(&event, &content), Effect::Copy);
        app.pump();

        let windows = app.controller().windows();
        let roots: Vec<Option<PathBuf>> = windows
            .iter()
            .map(|cell| cell.tree.borrow().as_ref().and_then(|tree| tree.path(0)))
            .collect();
        assert_eq!(roots, [Some(first), Some(second)]);
        let view = windows[0].view.borrow();
        let names: Vec<String> = view
            .tabs()
            .iter()
            .map(|tab| {
                let path = tab.entry.path().unwrap();
                path.file_name().unwrap().to_string_lossy().into_owned()
            })
            .collect();
        assert_eq!(names, ["notes.md", "note.textbundle", "loose.md"]);
    });
}

// ----- objects -------------------------------------------------------------------------------------------------------------

const BLACK: Color = Color {
    r: 0.0,
    g: 0.0,
    b: 0.0,
    a: 1.0,
};
const WHITE: Color = Color {
    r: 1.0,
    g: 1.0,
    b: 1.0,
    a: 1.0,
};

fn provider_of(platform: &Platform) -> Rc<ObjectProvider> {
    Rc::clone(platform.objects.borrow().as_ref().expect("attached"))
}

fn request(kind: ObjectKind, source: &str, color: Color) -> ObjectRequest<'_> {
    ObjectRequest {
        kind,
        source,
        alt: "",
        width: None,
        height: None,
        font_size: 16.0,
        max_width: 10_000.0,
        text_color: color,
        range: TextRange::new(0, 1),
    }
}

/// Asks for the object until it is no longer pending (the pump delivers the worker's result).
fn settled(app: &UiApp, platform: &Platform, request: &ObjectRequest<'_>) -> ObjectState {
    let provider = provider_of(platform);
    let hwnd = hwnd_of(app, platform);
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        let state = provider.object(request);
        if state != ObjectState::Pending {
            return state;
        }
        assert!(
            Instant::now() < deadline,
            "timed out for {:?}",
            request.source
        );
        app.pump();
        send_message(hwnd, WM_PAINT, 0, 0);
        std::thread::sleep(Duration::from_millis(10));
    }
}

#[track_caller]
fn ready(state: ObjectState) -> ssw_ui::editor::object::ObjectInfo {
    match state {
        ObjectState::Ready(info) => info,
        other => panic!("not ready: {other:?}"),
    }
}

#[test]
#[should_panic(expected = "not ready: Pending")]
fn an_object_that_is_not_ready_has_no_size_to_look_at() {
    ready(ObjectState::Pending);
}

/// What an object is drawn with.
fn drawn_as(visual: ObjectVisual) -> &'static str {
    match visual {
        ObjectVisual::Scene(_) => "scene",
        ObjectVisual::Image(_) => "image",
    }
}

#[test]
fn math_and_diagrams_are_typeset_in_the_background_and_fitted_to_the_column() {
    with_app("hello\n", |app, platform, _| {
        let provider = provider_of(platform);
        let inline = request(ObjectKind::Math, "x^2", BLACK);
        assert_eq!(provider.object(&inline), ObjectState::Pending);
        let info = ready(settled(app, platform, &inline));
        assert_eq!(drawn_as(info.visual), "scene");
        assert!(info.size.width > 0.0 && info.size.height > 0.0);
        assert!(info.baseline > 0.0 && info.baseline <= info.size.height + 0.01);

        let display = request(ObjectKind::DisplayMath, "\\frac{a}{b}", BLACK);
        let shown = ready(settled(app, platform, &display));
        assert_ne!(
            shown.visual, info.visual,
            "every scene has an id of its own"
        );

        // Dark text gets the dark diagram theme, black text the light one; a narrow column
        // scales the diagram down.
        let source = "graph TD\n  A-->B\n";
        let light = ready(settled(
            app,
            platform,
            &request(ObjectKind::Mermaid, source, BLACK),
        ));
        let mut narrow = request(ObjectKind::Mermaid, source, WHITE);
        narrow.max_width = 40.0;
        let dark = ready(settled(app, platform, &narrow));
        assert!(dark.size.width <= 40.01, "{:?}", dark.size);
        assert!(light.size.width > dark.size.width);
        assert_ne!(light.visual, dark.visual);

        // Formulas and diagrams that cannot be drawn fail, and stay failed.
        let broken = request(ObjectKind::Math, "\\left x", BLACK);
        assert_eq!(settled(app, platform, &broken), ObjectState::Failed);
        assert_eq!(provider.object(&broken), ObjectState::Failed);
        let nonsense = request(ObjectKind::Mermaid, "this is not a diagram", BLACK);
        assert_eq!(settled(app, platform, &nonsense), ObjectState::Failed);
    });
}

#[test]
fn local_images_are_read_next_to_the_document_and_sized_by_the_request() {
    let _com = ComGuard::apartment_threaded().unwrap();
    let wic = Wic::new().unwrap();
    let pixels = vec![255; 240 * 180 * 4];
    let picture = wic
        .encode_png(&DecodedImage {
            width: 240,
            height: 180,
            bgra: pixels,
        })
        .unwrap();
    drop(wic);
    drop(_com);
    with_app("hello\n", move |app, platform, file| {
        let dir = file.parent().unwrap();
        std::fs::write(dir.join("pic.png"), &picture).unwrap();
        std::fs::write(dir.join("bad.png"), b"not an image").unwrap();
        let size = |request: &ObjectRequest<'_>| {
            let info = ready(settled(app, platform, request));
            assert_eq!(drawn_as(info.visual), "image");
            assert_eq!(info.baseline, info.size.height);
            (info.size.width, info.size.height)
        };
        let base = request(ObjectKind::Image, "pic.png", BLACK);
        assert_eq!(size(&base), (240.0, 180.0));

        let mut width = base.clone();
        width.width = Some(120);
        let (w, h) = size(&width);
        assert!(close(w, 120.0) && close(h, 90.0), "{w} x {h}");
        let mut height = base.clone();
        height.height = Some(90);
        let (w, h) = size(&height);
        assert!(close(w, 120.0) && close(h, 90.0), "{w} x {h}");
        let mut both = base.clone();
        both.width = Some(50);
        both.height = Some(60);
        assert_eq!(size(&both), (50.0, 60.0));
        let mut column = base.clone();
        column.max_width = 100.0;
        let (w, h) = size(&column);
        assert!(close(w, 100.0) && close(h, 75.0), "{w} x {h}");

        // An absolute path needs no document; a missing or undecodable file fails.
        let absolute = dir.join("pic.png").to_string_lossy().into_owned();
        assert_eq!(
            size(&request(ObjectKind::Image, &absolute, BLACK)),
            (240.0, 180.0)
        );
        let missing = request(ObjectKind::Image, "nope.png", BLACK);
        assert_eq!(settled(app, platform, &missing), ObjectState::Failed);
        let bad = request(ObjectKind::Image, "bad.png", BLACK);
        assert_eq!(settled(app, platform, &bad), ObjectState::Failed);

        // An untitled document has no folder to resolve a relative path against.
        platform.env.controller.new_untitled(&platform.cell);
        app.pump();
        assert_eq!(settled(app, platform, &base), ObjectState::Failed);
    });
}

#[test]
fn objects_of_a_window_whose_jobs_were_cancelled_fail_at_once() {
    with_app("hello\n", |_app, platform, _| {
        let workers = Rc::clone(&platform.env.controller.core().borrow().workers);
        workers.cancel_window(platform.cell.id);
        let provider = provider_of(platform);
        let state = provider.object(&request(ObjectKind::Math, "y^2", BLACK));
        assert_eq!(state, ObjectState::Failed);
    });
}

#[test]
fn a_picture_over_plain_http_is_not_loaded_before_the_user_asks_for_it() {
    with_app("hello\n", |_app, platform, _| {
        let picture = request(ObjectKind::Image, "http://example.com/pic.png", BLACK);
        let provider = provider_of(platform);
        assert_eq!(provider.object(&picture), ObjectState::Blocked);
        let workers = Rc::clone(&platform.env.controller.core().borrow().workers);
        assert_eq!(workers.pending(), 0, "nothing is on its way");
    });
}

#[derive(Debug)]
struct PanickingHttp;

impl Http for PanickingHttp {
    fn get(&self, _request: &HttpRequest<'_>) -> Result<HttpResponse, NetError> {
        panic!("the network is gone");
    }
}

#[test]
fn a_remote_image_whose_job_panics_fails_and_the_reason_is_logged() {
    let seams = Seams {
        http: Some(Arc::new(PanickingHttp)),
        ..Seams::default()
    };
    with_seams("hello\n", seams, |app, platform, _| {
        let url = "https://example.com/pic.png";
        let remote = request(ObjectKind::Image, url, BLACK);
        assert_eq!(settled(app, platform, &remote), ObjectState::Failed);
        let log = app_log(platform);
        assert!(
            log.contains(&format!("{url}: job panicked: the network is gone")),
            "{log}"
        );
    });
}

// ----- the pieces that cannot be created -----------------------------------------------------------------------------

#[test]
fn a_window_that_is_already_a_drop_target_is_logged_and_left_without_drops() {
    with_app("hello\n", |_app, platform, _| {
        let spare = spare_window();
        let dir = tempfile::tempdir().unwrap();
        let (first_log, second_log) = (
            temp_logger(&dir.path().join("first")),
            temp_logger(&dir.path().join("second")),
        );
        let first = bare(platform);
        first.attach(&spare, &first_log);
        let second = bare(platform);
        second.attach(&spare, &second_log);
        assert!(first.drops.borrow().is_some());
        assert!(second.drops.borrow().is_none());
        assert!(log_of(&second_log).contains("drag and drop unavailable"));
        assert!(!log_of(&first_log).contains("unavailable"));
        // The rest was attached all the same.
        assert!(second.uia.borrow().is_some());
        assert!(second.scroll_offset().is_some());
    });
}

#[cfg(feature = "fault-injection")]
fn scrolling_stops_when(prepare: impl FnOnce(&Platform), act: impl FnOnce(&Platform)) {
    with_app(&long_document(), |app, platform, _| {
        layout_now(platform);
        app.pump();
        platform.scroll_frame();
        prepare(platform);
        ssw_win::fault::arm(0);
        act(platform);
        let reached = ssw_win::fault::tripped();
        ssw_win::fault::disarm();
        assert!(reached, "the action made a DirectManipulation call");
        assert_eq!(
            platform.scroll_offset(),
            None,
            "the failed driver is dropped"
        );
        assert!(app_log(platform).contains("touch and touchpad scrolling stopped"));
    });
}

#[cfg(feature = "fault-injection")]
#[test]
fn a_failing_call_while_the_driver_follows_the_editor_stops_touch_scrolling() {
    scrolling_stops_when(
        |platform| set_editor_scroll(platform, 400.0),
        |platform| {
            platform.scroll_frame();
        },
    );
}

#[cfg(feature = "fault-injection")]
#[test]
fn a_failing_call_while_a_new_layout_reaches_the_driver_stops_touch_scrolling() {
    scrolling_stops_when(
        |platform| {
            platform
                .scroll
                .borrow_mut()
                .as_mut()
                .unwrap()
                .layout
                .viewport = ssw_ui::geometry::Size::new(1.0, 1.0);
        },
        |platform| {
            platform.scroll_frame();
        },
    );
}

#[cfg(feature = "fault-injection")]
#[test]
fn a_failing_frame_stops_touch_scrolling() {
    scrolling_stops_when(
        |platform| platform.scroll.borrow_mut().as_mut().unwrap().more = true,
        |platform| {
            platform.scroll_frame();
        },
    );
}

#[cfg(feature = "fault-injection")]
#[test]
fn a_failing_call_while_a_wheel_step_is_handed_over_stops_touch_scrolling() {
    // The editor had moved by itself: the driver is brought along before the step.
    scrolling_stops_when(
        |platform| set_editor_scroll(platform, 400.0),
        |platform| platform.wheel(&wheel_event(), || set_editor_scroll(platform, 450.0)),
    );
    // The driver is in step with the editor: the step itself fails.
    scrolling_stops_when(
        |_| {},
        |platform| platform.wheel(&wheel_event(), || set_editor_scroll(platform, 50.0)),
    );
}

#[cfg(feature = "fault-injection")]
#[test]
fn a_failing_deactivation_stops_touch_scrolling() {
    scrolling_stops_when(|_| {}, |platform| platform.activation_changed(false));
    scrolling_stops_when(|_| {}, |platform| platform.activation_changed(true));
}

#[cfg(feature = "fault-injection")]
#[test]
fn a_contact_that_cannot_be_handed_over_is_not_an_error() {
    with_app(&long_document(), |app, platform, _| {
        layout_now(platform);
        app.pump();
        platform.scroll_frame();
        let inside = editor_pixel(platform);
        set_editor_scroll(platform, 400.0);
        ssw_win::fault::arm(0);
        platform.route_contact(WM_POINTERDOWN, WPARAM(0x7777), false, Some(inside));
        let reached = ssw_win::fault::tripped();
        ssw_win::fault::disarm();
        assert!(reached);
        // The driver goes on: a quick tap is still a pointer for the editor.
        assert!(platform.scroll_offset().is_some());
        assert!(!app_log(platform).contains("scrolling stopped"));
    });
}

#[cfg(feature = "fault-injection")]
#[test]
fn every_piece_that_cannot_be_created_is_logged_and_left_out() {
    with_app("hello\n", |_app, platform, _| {
        let dir = tempfile::tempdir().unwrap();
        let (mut scroll_lost, mut tsf_lost, mut spell_lost) = (false, false, false);
        for call in 0u32.. {
            let spare = spare_window();
            let logger = temp_logger(&dir.path().join(format!("run{call}")));
            let fresh = bare(platform);
            ssw_win::fault::arm(call);
            fresh.attach(&spare, &logger);
            let reached = ssw_win::fault::tripped();
            ssw_win::fault::disarm();
            if !reached {
                break;
            }
            let log = log_of(&logger);
            let scroll = fresh.scroll.borrow().is_none();
            let tsf = fresh.tsf.borrow().is_none();
            assert_eq!(
                scroll,
                log.contains("touch and touchpad scrolling unavailable"),
                "{log}"
            );
            assert_eq!(tsf, log.contains("text services unavailable"), "{log}");
            scroll_lost |= scroll;
            tsf_lost |= tsf;
            spell_lost |= log.contains("spell checker unavailable");
            // Whatever was left out, the window still has its accessibility bridge and objects.
            assert!(fresh.uia.borrow().is_some());
            assert!(fresh.objects.borrow().is_some());
        }
        assert!(scroll_lost && tsf_lost && spell_lost);
    });
}

// ----- the pump of the scroll driver, with nothing failing -----------------------------------------------

/// Lays the document out and lets a pump turn hand the laid-out range to the driver.
fn settle_scroll(app: &UiApp, platform: &Platform) {
    layout_now(platform);
    app.pump();
    assert!(!platform.scroll_frame());
}

#[test]
fn a_new_layout_reaches_the_driver_and_the_offset_it_clamps_reaches_the_editor() {
    with_app(&long_document(), |app, platform, _| {
        settle_scroll(app, platform);
        let real = scroll_layout(&platform.cell.view.borrow());
        let driver_layout = || platform.scroll.borrow().as_ref().unwrap().layout;

        // A layout the driver was not given (the window was resized, say) reaches it in the next
        // turn.
        platform.scroll.borrow_mut().as_mut().unwrap().layout = ScrollLayout {
            viewport: Size::new(1.0, 1.0),
            ..real
        };
        assert!(eventually(|| !platform.scroll_frame()));
        assert_eq!(driver_layout(), real);

        // A driver left past the end of a shorter range is clamped to it, and the editor is
        // brought to where the driver is.
        let tall = ScrollLayout {
            extent: Extent::new(real.extent.viewport, real.extent.content * 4.0),
            ..real
        };
        {
            let mut slot = platform.scroll.borrow_mut();
            let scroll = slot.as_mut().unwrap();
            scroll.driver.set_layout(&tall).unwrap();
            assert!(scroll.driver.jump_to(tall.extent.max_offset()).unwrap());
            scroll.layout = tall;
        }
        assert_eq!(platform.editor_scroll(), Some(0.0));
        assert!(eventually(|| !platform.scroll_frame()));
        assert_eq!(driver_layout(), real);
        let end = real.extent.max_offset() as f32;
        let shown = platform.editor_scroll().unwrap();
        assert!(close(shown, end), "{shown} of {end}");

        // A frame that finds nothing moving ends the pump.
        platform.scroll.borrow_mut().as_mut().unwrap().more = true;
        assert!(eventually(|| !platform.scroll_frame()));
        assert!(!platform.scroll.borrow().as_ref().unwrap().more);
    });
}

#[test]
fn a_wheel_step_is_taken_from_the_editor_and_animated_by_the_driver() {
    with_app(&long_document(), |app, platform, _| {
        settle_scroll(app, platform);
        let wheel = wheel_event();

        // A wheel that moves nothing is not the driver's business.
        wheel_with(platform, &wheel, &mut || {});
        assert!(!platform.scroll.borrow().as_ref().unwrap().more);
        assert_eq!(platform.scroll_offset(), Some(0.0));

        // The editor jumped by a step: it is undone and the driver scrolls instead, frame by
        // frame, and the editor follows it to where it stops.
        wheel_with(platform, &wheel, &mut || set_editor_scroll(platform, 60.0));
        assert_eq!(platform.editor_scroll(), Some(0.0));
        assert!(eventually(|| !platform.scroll_frame()));
        let shown = platform.editor_scroll().unwrap();
        let driver = platform.scroll_offset().unwrap();
        assert!(shown > 0.0, "{shown}");
        assert!(
            (f64::from(shown) - driver).abs() < 0.5,
            "{shown} / {driver}"
        );
    });
}

#[test]
fn a_frame_offset_the_editor_already_has_is_not_written_and_one_without_an_editor_is_remembered() {
    with_app(&long_document(), |app, platform, _| {
        settle_scroll(app, platform);
        close_active_tab(platform);
        let mut slot = platform.scroll.borrow_mut();
        let scroll = slot.as_mut().unwrap();
        let mut view = platform.cell.view.borrow_mut();
        let _ = view.requests_mut().take_invalidation();

        // The offset is the one the editor was given last: nothing is written or repainted.
        scroll.write(&mut view, f64::from(scroll.written));
        assert_eq!(scroll.written, 0.0);
        assert!(view.requests_mut().take_invalidation().is_clean());

        // Without an editor to move the offset is only remembered.
        scroll.write(&mut view, 80.0);
        assert_eq!(scroll.written, 80.0);
    });
}

#[test]
fn a_failing_scroll_driver_of_a_platform_without_a_log_is_dropped_silently() {
    with_app("hello\n", |_app, platform, _| {
        let loose = bare(platform);
        *loose.scroll.borrow_mut() = platform.scroll.borrow_mut().take();
        assert!(loose.scroll_offset().is_some());
        let failed = run_scroll(&loose, Err(WinError::Invalid("quiet")));
        assert_eq!(failed, None);
        assert_eq!(loose.scroll_offset(), None);
        assert!(!app_log(platform).contains("quiet"));
    });
}

// ----- the messages and the tree the platform watches ----------------------------------------------------

#[test]
fn the_messages_the_platform_watches_are_never_consumed() {
    let (seams, created, states) = taskbar_seams(false);
    with_seams("hello\n", seams, |_app, platform, _| {
        // A pointer id the system does not know.
        let send = |msg: u32| platform.on_message(msg, WPARAM(0x7777), LPARAM(0));

        // A UI Automation client asks: the tree is published at the first request, later ones
        // leave it to the syncs.
        assert!(!platform.uia_active.get());
        assert!(send(WM_GETOBJECT).is_none());
        assert!(platform.uia_active.get());
        let published = platform.uia.borrow().as_ref().unwrap().tree();
        assert!(published.len() > 1);
        assert!(send(WM_GETOBJECT).is_none());
        assert!(Arc::ptr_eq(
            &published,
            &platform.uia.borrow().as_ref().unwrap().tree()
        ));

        // A touch or touchpad contact is looked up in the system: this pointer is not known,
        // so no contact starts.
        assert!(send(WM_POINTERDOWN).is_none());
        assert!(send(DM_POINTERHITTEST).is_none());
        assert!(
            !platform
                .scroll
                .borrow()
                .as_ref()
                .unwrap()
                .driver
                .has_contact()
        );

        // A settings change makes the driver read the scrolling settings again.
        assert!(send(WM_SETTINGCHANGE).is_none());
        {
            let slot = platform.scroll.borrow();
            let scroll = slot.as_ref().unwrap();
            assert_eq!(
                scroll.driver.scroller().animations(),
                client_area_animation()
            );
            assert!(!scroll.more);
        }

        // The taskbar creating the button anew: the progress is shown again, by the taskbar
        // object that exists and not while it is in use.
        let button = platform.button_created;
        assert!(send(button).is_none());
        assert_eq!(created.get(), 0, "there is no taskbar object to ask");
        platform.set_progress(Progress::Normal {
            completed: 1,
            total: 4,
        });
        assert_eq!(*states.borrow(), [TBPF_NORMAL.0]);
        assert!(send(button).is_none());
        assert_eq!(*states.borrow(), [TBPF_NORMAL.0, TBPF_NORMAL.0]);
        {
            let _busy = platform.taskbar.borrow_mut();
            assert!(send(button).is_none());
        }
        assert_eq!(states.borrow().len(), 2);

        // Anything else is none of its business.
        assert!(send(WM_CHAR).is_none());
    });
}

#[test]
fn the_tree_is_published_to_the_bridge_only_while_the_view_is_free() {
    with_app("hello\n", |_app, platform, _| {
        let bridge_tree = || platform.uia.borrow().as_ref().unwrap().tree();
        let before = bridge_tree();
        // A busy view has no tree to publish.
        {
            let _busy = platform.cell.view.borrow_mut();
            platform.publish_access();
        }
        assert!(Arc::ptr_eq(&before, &bridge_tree()));
        // A platform without a bridge has nobody to tell.
        bare(platform).publish_access();
        platform.publish_access();
        let after = bridge_tree();
        assert!(!Arc::ptr_eq(&before, &after));
        assert_eq!(after.len(), platform.access_tree().unwrap().len());
    });
}

// ----- the substitutes of the harness ------------------------------------------------------------------

#[test]
fn a_popup_menu_the_user_dismisses_chooses_nothing_and_belongs_to_its_window() {
    let shown = Rc::new(RefCell::new(Vec::new()));
    let seams = Seams {
        popups: Some(Rc::clone(&shown)),
        ..Seams::default()
    };
    with_seams("hello\n", seams, |app, platform, _| {
        let model = MenuModel::new(vec![MenuEntry::Item(MenuItem::new(1, "&Copy"))]);
        let chosen = app.show_popup(platform.cell.id, &model, Point::new(20.0, 30.0));
        assert_eq!(chosen, None);
        let requests = shown.borrow();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].owner, hwnd_of(app, platform));
    });
}

#[test]
fn a_spare_window_hands_its_text_and_its_paints_to_its_handler() {
    // COM first: it is torn down last, after the window released its D2D and WIC objects.
    let _com = ComGuard::apartment_threaded().unwrap();
    let delivered = Rc::new(RefCell::new(Delivered::default()));
    let spare = spare_window_recording(Rc::clone(&delivered));
    send_message(spare.hwnd(), WM_CHAR, usize::from(b'x'), 0);
    let typed = Event::Text(TextInput("x".to_owned()));
    assert!(delivered.borrow().events.contains(&typed));

    // Nothing is painted before the window has devices to draw with.
    send_message(spare.hwnd(), WM_PAINT, 0, 0);
    assert_eq!(delivered.borrow().paints, 0);
    let devices = DeviceStartup::spawn().wait().unwrap();
    let images = ImageStore::new(Wic::new().unwrap());
    spare.set_assets(CanvasAssets::new(images, DWriteEngine::new().unwrap()));
    spare.attach_graphics(devices).unwrap();
    send_message(spare.hwnd(), WM_PAINT, 0, 0);
    assert!(delivered.borrow().paints >= 1);
}

// ----- the keyboard elsewhere, one load per object, encoded paths, spell languages -----------------------

/// Writes "한" as an input method does.
fn compose(host: &EditorTextHost) {
    host.ime(ImeEvent::Start);
    host.ime(ImeEvent::Update {
        text: "ㅎ".to_owned(),
        caret: 3,
        attrs: Vec::new(),
    });
    host.ime(ImeEvent::Commit("한".to_owned()));
    host.ime(ImeEvent::End);
}

#[test]
fn a_composition_never_reaches_the_document_behind_the_find_bar_or_a_read_only_page() {
    with_app("hello\n", |_app, platform, _| {
        layout_now(platform);
        let host = text_host(platform);
        platform
            .cell
            .view
            .borrow_mut()
            .overlays_mut()
            .open_find(false);
        layout_now(platform);
        assert_eq!(host.text(), "");
        assert!(host.is_read_only());
        assert!(!host.replace(0..0, "x"));
        compose(&host);
        assert_eq!(focused_value(platform).as_deref(), Some("한"));
        assert_eq!(doc_text(platform), "hello\n");
    });
    with_app("hello\n", |_app, platform, _| {
        layout_now(platform);
        let host = text_host(platform);
        assert!(!host.is_read_only());
        compose(&host);
        assert_eq!(doc_text(platform), "한hello\n");
        platform
            .cell
            .view
            .borrow_mut()
            .active_editor_mut()
            .unwrap()
            .set_read_only(true);
        assert!(host.is_read_only());
        compose(&host);
        assert_eq!(doc_text(platform), "한hello\n");
    });
}

/// What the control that has the keyboard holds.
fn focused_value(platform: &Platform) -> Option<String> {
    let tree = platform.access_tree().expect("the view is free");
    let node = tree.focused().expect("a control has the keyboard");
    node.value.clone()
}

/// Opens an overlay with a text box and runs the turns that give the box the keyboard.
fn open_overlay(app: &UiApp, platform: &Platform, open: impl FnOnce(&mut Overlays)) {
    open(platform.cell.view.borrow_mut().overlays_mut());
    layout_now(platform);
    app.pump();
}

#[test]
fn a_composition_in_the_find_bar_or_quick_open_writes_into_its_text_box() {
    with_app("hello\n", |app, platform, _| {
        let host = text_host(platform);
        let compose_in_box = || {
            assert!(!host.is_read_only());
            assert_eq!(host.text(), "");
            compose(&host);
            assert_eq!(host.text(), "한");
            assert_eq!(host.selection(), Selection::caret(3));
            assert_eq!(focused_value(platform).as_deref(), Some("한"));
        };
        // Escape gives the keyboard back to the document, and text services with it.
        let leave = || {
            host.deliver(&Event::Key(KeyEvent::press(vk::ESCAPE, Modifiers::NONE)));
            layout_now(platform);
            app.pump();
            assert_eq!(host.text(), "hello\n");
        };
        open_overlay(app, platform, |overlays| overlays.open_find(false));
        compose_in_box();
        leave();
        open_overlay(app, platform, |overlays| {
            let files = vec!["한글.md".to_owned()];
            overlays.open_quick_open(QuickOpenMode::Files, files, Vec::new(), &Toc::default());
        });
        compose_in_box();
        leave();
    });
}

#[test]
fn text_services_select_and_replace_what_they_wrote_in_a_text_box() {
    with_app("hello\n", |app, platform, _| {
        let host = text_host(platform);
        open_overlay(app, platform, |overlays| overlays.open_find(false));
        // The store and the box hold the same text after every step.
        let assert_text = |text: &str| {
            assert_eq!(host.text(), text);
            assert_eq!(focused_value(platform).as_deref(), Some(text));
        };
        let commit = |text: &str| {
            host.ime(ImeEvent::Start);
            host.ime(ImeEvent::Commit(text.to_owned()));
            host.ime(ImeEvent::End);
        };
        commit("abc déf");
        assert_text("abc déf");
        host.set_selection(Selection::new(4, 8));
        assert_eq!(host.selection(), Selection::new(4, 8));
        commit("x");
        assert_text("abc x");
        // Backwards, and from one selection to the next.
        host.set_selection(Selection::new(5, 3));
        commit("y");
        assert_text("abcy");
        host.set_selection(Selection::new(0, 2));
        host.set_selection(Selection::new(1, 4));
        commit("z");
        assert_text("az");

        // An edit keeps the caret where it is in the text.
        assert!(host.replace(0..1, "one"));
        assert_text("onez");
        assert_eq!(host.selection(), Selection::caret(4));
        commit("!");
        assert_text("onez!");
        // What is not in the text is refused.
        assert!(!host.replace(3..99, "x"));
        host.set_selection(Selection::caret(99));
        assert_eq!(host.selection(), Selection::caret(5));
        assert_text("onez!");
        assert_eq!(doc_text(platform), "hello\n");

        // The candidate window opens at the box, not at the caret of the document.
        let tree = platform.access_tree().unwrap();
        let bounds = tree.focused().unwrap().bounds;
        assert_eq!(host.view_rect(), Some(bounds));
        assert_eq!(host.range_rect(0..1), Some(bounds));
        assert_eq!(host.composition_rect(0..1), Some(bounds));
        assert_eq!(host.offset_at_point(Point::new(bounds.x, bounds.y)), None);
    });
}

#[test]
fn text_services_write_into_the_find_box_and_start_over_after_every_word() {
    with_app("hello\n", |app, platform, _| {
        app.pump();
        assert_eq!(tsf_text(platform), "hello\n");
        open_overlay(app, platform, |overlays| overlays.open_find(false));
        assert_eq!(tsf_text(platform), "");
        tsf_write(platform, "한글");
        assert_eq!(focused_value(platform).as_deref(), Some("한글"));
        assert_eq!(tsf_text(platform), "한글");
        // The next turn makes the word a part of the box, and an empty line follows it.
        app.pump();
        assert_eq!(tsf_text(platform), "");
        tsf_write(platform, "!");
        assert_eq!(focused_value(platform).as_deref(), Some("한글!"));
        assert_eq!(doc_text(platform), "hello\n");
    });
}

#[test]
fn objects_that_no_layout_shows_are_dropped_beyond_the_budget_and_the_shown_ones_stay() {
    with_app("first\n\n$x^2$\n", |_app, platform, _| {
        let spare = spare_window();
        let images = ImageStore::new(Wic::new().unwrap());
        spare.set_assets(CanvasAssets::new(images, DWriteEngine::new().unwrap()));
        let provider = provider_of(platform);
        layout_now(platform);
        let asked_for = provider.entries.borrow().keys().next().cloned();
        let shown = asked_for.expect("the layout asks for the formula");
        let key = |kind: ObjectKind, source: &str| ObjectKey {
            kind: kind as u8,
            source: source.to_owned(),
            font_bits: 0,
            color: [0, 0, 0, 255],
            base: None,
        };
        let finish = |done: Done| {
            provider.done.borrow_mut().push(done);
            platform.apply_objects(&spare);
        };
        let visual_of = |key: &ObjectKey| match provider.entries.borrow().get(key)?.entry {
            Entry::Ready(loaded) => Some(loaded.visual),
            Entry::Pending | Entry::Failed => None,
        };
        let scene = || {
            let size = ssw_render::scene::Size::new(10.0, 10.0);
            Some(ssw_render::scene::Scene::new(size))
        };

        // Within the budget everything stays.
        let diagram = key(ObjectKind::Mermaid, "diagram");
        let picture = key(ObjectKind::Image, "picture");
        assert_eq!(visual_of(&shown), None, "still loading");
        finish(Done::Scene(shown.clone(), scene()));
        finish(Done::Scene(diagram.clone(), scene()));
        finish(Done::Image(picture.clone(), Some(red_picture())));
        provider.store(key(ObjectKind::Math, "loading"), Entry::Pending, 0);
        let [shown_as, diagram_as, picture_as] =
            [&shown, &diagram, &picture].map(|key| visual_of(key).expect("loaded"));

        // One byte too much: the object that was not needed for the longest time goes. The
        // formula is older, but it is on screen.
        provider.budget.set(0);
        let bytes = provider.excess();
        provider.budget.set(bytes + "failed".len() - 1);
        finish(Done::Scene(key(ObjectKind::Math, "failed"), None));
        assert_eq!(visual_of(&diagram), None);
        assert_eq!(visual_of(&picture), Some(picture_as));
        assert_eq!(visual_of(&shown), Some(shown_as));

        // No room at all: what is on screen and what is loading still stays.
        provider.budget.set(0);
        finish(Done::Scene(key(ObjectKind::Math, "failed too"), None));
        assert_eq!(provider.entries.borrow().len(), 2);
        assert_eq!(visual_of(&shown), Some(shown_as));
        // The window let go of what was dropped.
        let removed = |visual: ObjectVisual| {
            spare.with_assets(|assets| match visual {
                ObjectVisual::Image(id) => assets.images.remove(id),
                ObjectVisual::Scene(id) => assets.remove_scene(id),
            })
        };
        assert_eq!(removed(diagram_as), Some(false));
        assert_eq!(removed(picture_as), Some(false));
        assert_eq!(removed(shown_as), Some(true));
    });
}

#[test]
fn objects_beyond_the_budget_go_once_they_are_out_of_view() {
    let text = format!("first\n\n# Math\n\n$x^2$\n\n# Rest\n\n{}", long_document());
    with_app(&text, |_app, platform, _| {
        let spare = spare_window();
        let images = ImageStore::new(Wic::new().unwrap());
        spare.set_assets(CanvasAssets::new(images, DWriteEngine::new().unwrap()));
        let provider = provider_of(platform);
        layout_now(platform);
        let asked_for = provider.entries.borrow().keys().next().cloned();
        let formula = asked_for.expect("the layout asks for the formula");
        let is_loaded = || {
            let entries = provider.entries.borrow();
            let slot = entries.get(&formula);
            slot.is_some_and(|slot| matches!(slot.entry, Entry::Ready(_)))
        };
        let load = || {
            let size = ssw_render::scene::Size::new(10.0, 10.0);
            let scene = ssw_render::scene::Scene::new(size);
            let done = Done::Scene(formula.clone(), Some(scene));
            provider.done.borrow_mut().push(done);
            platform.apply_objects(&spare);
            assert!(is_loaded());
        };
        // One turn of the window: whether it had the editor lay its objects out again.
        let turn = || {
            let invalidation = || {
                let mut view = platform.cell.view.borrow_mut();
                view.requests_mut().take_invalidation()
            };
            layout_now(platform);
            let _ = invalidation();
            platform.apply_objects(&spare);
            !invalidation().is_clean()
        };
        let set_moving = |moving: bool| {
            let mut scroll = platform.scroll.borrow_mut();
            scroll.as_mut().expect("the scroll driver").more = moving;
        };
        let toggle_section = || {
            let mut view = platform.cell.view.borrow_mut();
            let tab = view.active_tab_mut().unwrap();
            tab.folds.toggle(&mut tab.editor, "first\n\n".len());
        };

        // Too much, but on screen: it stays, and no turn tries again.
        provider.budget.set(0);
        load();
        assert!(!turn());
        assert!(is_loaded());

        // Folded away it goes, although the editor did not scroll. Unfolded it is asked for again.
        toggle_section();
        assert!(turn());
        assert!(!is_loaded());
        toggle_section();
        assert!(!turn());
        load();

        set_editor_scroll(platform, 5_000.0);
        set_moving(true);
        assert!(!turn(), "not while the editor moves");
        assert!(is_loaded());
        set_moving(false);
        assert!(turn());
        assert!(!is_loaded());
        assert_eq!(provider.excess(), 0);

        // What comes into view again is loaded again. Within the budget it stays when the
        // editor scrolls, and nothing is laid out for it.
        set_editor_scroll(platform, 0.0);
        assert!(!turn());
        provider.budget.set(OBJECT_BUDGET);
        load();
        set_editor_scroll(platform, 5_000.0);
        assert!(!turn());
        assert!(is_loaded());
    });
}

#[test]
fn a_scene_takes_the_memory_of_everything_it_draws() {
    use ssw_render::scene::{
        Color, Fill, FillRule, FontRef, Glyph, Glyphs, Group, Image, ImageData, LineCap, LineJoin,
        Paint, Path, PathVerb, Rect, SceneItem, Stroke,
    };
    let paint = Paint::Solid(Color::BLACK);
    let mut path = Path::new();
    path.move_to(0.0, 0.0);
    path.line_to(9.0, 9.0);
    let fill = SceneItem::Fill(Fill {
        path: path.clone(),
        rule: FillRule::NonZero,
        paint: paint.clone(),
    });
    let stroke = SceneItem::Stroke(Stroke {
        path,
        paint: paint.clone(),
        width: 1.0,
        cap: LineCap::Butt,
        join: LineJoin::Miter,
        dash: None,
        miter_limit: 4.0,
    });
    let glyph = Glyph {
        id: 1,
        x: 0.0,
        y: 0.0,
    };
    let glyphs = SceneItem::Glyphs(Glyphs {
        font: FontRef(0),
        size: 16.0,
        glyphs: vec![glyph; 3],
        width: 27.0,
        paint,
    });
    let picture = SceneItem::Image(Image {
        data: Arc::new(ImageData::rgba8(10, 10, vec![0; 400])),
        rect: Rect::new(0.0, 0.0, 10.0, 10.0),
    });
    let group = SceneItem::Group(Group::new(vec![glyphs, picture]));
    assert_eq!(
        scene_bytes(&[fill, stroke, group]),
        5 * size_of::<SceneItem>() + 4 * size_of::<PathVerb>() + 3 * size_of::<Glyph>() + 400
    );
}

#[test]
fn one_load_of_an_object_serves_every_column_width() {
    with_app("hello\n", |app, platform, _| {
        let wide = request(ObjectKind::Mermaid, "graph TD\n  A-->B\n", BLACK);
        let shown = ready(settled(app, platform, &wide));
        let mut narrow = wide.clone();
        narrow.max_width = 40.0;
        // Ready at once: nothing is drawn or registered again.
        let scaled = ready(provider_of(platform).object(&narrow));
        assert_eq!(scaled.visual, shown.visual);
        assert!(scaled.size.width <= 40.01 && shown.size.width > 40.01);
    });
}

/// A PNG file of 2 × 2 pixels.
fn red_picture() -> Vec<u8> {
    let mut png = std::io::Cursor::new(Vec::new());
    image::RgbaImage::from_pixel(2, 2, image::Rgba([255, 0, 0, 255]))
        .write_to(&mut png, image::ImageFormat::Png)
        .unwrap();
    png.into_inner()
}

#[test]
fn a_percent_encoded_picture_path_names_the_file() {
    with_app("hello\n", |app, platform, file| {
        let folder = file.parent().unwrap();
        std::fs::write(folder.join("my pic.png"), red_picture()).unwrap();
        let picture = request(ObjectKind::Image, "my%20pic.png", BLACK);
        ready(settled(app, platform, &picture));
    });
}

#[test]
fn a_picture_path_that_could_reach_another_computer_is_not_read() {
    with_app("hello\n", |app, platform, file| {
        let path = file.with_file_name("pic.png");
        std::fs::write(&path, red_picture()).unwrap();
        let path = path.to_string_lossy();
        let picture = request(ObjectKind::Image, &path, BLACK);
        ready(settled(app, platform, &picture));
        // Windows opens the file by its device path too, but such a path can name a share.
        let device = format!(r"\\.\{path}");
        assert!(std::fs::read(&device).is_ok());
        for source in [device.replace('\\', "%5C"), device] {
            let picture = request(ObjectKind::Image, &source, BLACK);
            assert_eq!(
                settled(app, platform, &picture),
                ObjectState::Failed,
                "{source}"
            );
        }
    });
}

/// Runs turns of the loop until `condition` holds for what the window paints.
#[track_caller]
fn until_painted(app: &UiApp, platform: &Platform, condition: impl Fn(&RecordingCanvas) -> bool) {
    let hwnd = hwnd_of(app, platform);
    let deadline = Instant::now() + Duration::from_secs(90);
    loop {
        app.pump();
        send_message(hwnd, WM_PAINT, 0, 0);
        let mut canvas = RecordingCanvas::new();
        platform
            .cell
            .view
            .borrow_mut()
            .paint(&mut canvas, &platform.env.text, false);
        if condition(&canvas) {
            return;
        }
        let texts = canvas.texts();
        assert!(Instant::now() < deadline, "painted {texts:?}");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Whether `canvas` shows the chip of `report.pdf` with the icon of its type.
fn shows_report(canvas: &RecordingCanvas) -> bool {
    let texts = canvas.texts();
    texts.contains(&"report.pdf")
        && texts.contains(&"PDF")
        && canvas.ops().any(|op| matches!(op, DrawOp::Image { .. }))
}

const REPORT_LINK: &str = "text\n\n[The report](report.pdf)\n";

#[test]
fn a_link_to_a_file_is_a_chip_from_when_the_file_is_there_until_it_goes() {
    with_app(REPORT_LINK, |app, platform, file| {
        let is_link = |canvas: &RecordingCanvas| canvas.texts().contains(&"The report");
        until_painted(app, platform, is_link);
        let report = file.with_file_name("report.pdf");
        std::fs::write(&report, b"%PDF").unwrap();
        until_painted(app, platform, shows_report);
        std::fs::remove_file(&report).unwrap();
        until_painted(app, platform, is_link);
    });
}

#[test]
fn a_link_names_a_file_next_to_the_document_wherever_it_is_saved() {
    with_app(REPORT_LINK, |app, platform, file| {
        layout_now(platform);
        app.pump();
        let folder = file.with_file_name("elsewhere");
        std::fs::create_dir(&folder).unwrap();
        std::fs::write(folder.join("report.pdf"), b"%PDF").unwrap();
        let entry = Rc::clone(&platform.cell.view.borrow().active_tab().unwrap().entry);
        let docs = platform.env.controller.docs();
        docs.save_as(&entry, &folder.join("notes.md")).unwrap();
        until_painted(app, platform, shows_report);
    });
}

#[test]
fn changed_spell_languages_apply_to_the_open_window() {
    with_app("hello\n", |app, platform, _| {
        let reported = || {
            let spelling = platform.spelling.borrow();
            let spelling = spelling.as_ref().expect("Windows checks a language");
            spelling.check.misspellings("wrrrong").len()
        };
        // Only the checker that was told to ignore a word accepts it, whatever its language is:
        // once the word is reported again, the window has another one and asks it anew.
        {
            let spelling = platform.spelling.borrow();
            let spelling = spelling.as_ref().expect("Windows checks a language");
            spelling.provider.ignore("wrrrong");
            assert!(eventually(|| spelling.provider.check("wrrrong").is_empty()));
        }
        assert_eq!(reported(), 0);

        let controller = &platform.env.controller;
        let mut settings = controller.settings().clone();
        settings.editor.spell_languages = vec!["en-US".to_owned()];
        controller.install_settings(settings, false);
        app.pump();
        assert_eq!(reported(), 1);
    });
}

#[cfg(feature = "fault-injection")]
#[test]
fn spelling_is_still_checked_when_there_is_no_checker_for_the_new_languages() {
    with_app("hello\n", |_app, platform, _| {
        let controller = &platform.env.controller;
        let mut settings = controller.settings().clone();
        settings.editor.spell_languages = vec!["en-US".to_owned()];
        controller.install_settings(settings, false);
        let refused = || {
            ssw_win::fault::arm(0);
            platform.apply_spell_languages();
            let refused = ssw_win::fault::tripped();
            ssw_win::fault::disarm();
            refused
        };
        assert!(refused());
        assert!(!refused(), "not tried again every turn");

        let spelling = platform.spelling.borrow();
        let spelling = spelling.as_ref().expect("Windows checks a language");
        assert_eq!(spelling.provider.check("wrrrong").len(), 1);
    });
}
