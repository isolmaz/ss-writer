//! The window content (`ShellView`) over a started application in a temporary profile: pane
//! cycling, the splitter drag, the hidden chrome, tab reordering, zoom and the pill. Nothing is
//! shown: events are delivered to the view and what it reports or paints is read back.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use ssw_app::app::{AppCore, ShellHost, run};
use ssw_app::args::Args;
use ssw_app::startup::ProcessEnv;
use ssw_app::ui::controller::{Controller, WindowCell};
use ssw_app::ui::scripted_services::ScriptedServices;
use ssw_app::ui::shell_view::{ShellAction, ShellView, ViewConfig, sidebar_options};
use ssw_core::command::CommandId;
use ssw_core::settings::{Settings, SortBy};
use ssw_ui::access::{AccessAction, Role};
use ssw_ui::canvas::RecordingCanvas;
use ssw_ui::editor::EditorEvent;
use ssw_ui::geometry::{Point, Size};
use ssw_ui::input::{
    Event, FocusEvent, KeyEvent, Modifiers, PointerButton, PointerEvent, PointerEventKind,
    TextInput, vk,
};
use ssw_ui::services::{Clock, FakeClock, MemoryClipboard};
use ssw_ui::shell::layout::{ChromeHit, Pane, SIDEBAR_MAX_WIDTH, ShellMode};
use ssw_ui::shell::sidebar::{SidebarEvent, SortKey};
use ssw_ui::text::MonoTextEngine;
use ssw_ui::widgets::{Control, SharedClipboard};
use ssw_win::gfx::Driver;
use ssw_win::window::current_os_version;

const NO_AUTOSAVE: &str = r#"{"general":{"autosave":false}}"#;

struct Rig {
    controller: Rc<Controller>,
    engine: MonoTextEngine,
    work: std::path::PathBuf,
}

struct Host<B> {
    body: Option<B>,
    work: std::path::PathBuf,
}

impl<B: FnOnce(&Rig)> ShellHost for Host<B> {
    fn run(&mut self, core: AppCore, _args: &Args) -> i32 {
        let services = ScriptedServices::new();
        let clipboard: SharedClipboard = Rc::new(RefCell::new(MemoryClipboard::default()));
        let clock: Rc<dyn Clock> = Rc::new(FakeClock::default());
        let plan = core.plan.clone();
        let controller =
            Controller::new(core, services.dialogs(), services.shell(), clipboard, clock);
        controller.open_plan(&plan);
        let rig = Rig {
            controller,
            engine: MonoTextEngine::default(),
            work: self.work.clone(),
        };
        (self.body.take().expect("the body runs once"))(&rig);
        0
    }
}

fn with_rig(files: &[(&str, &str)], body: impl FnOnce(&Rig)) {
    let tmp = tempfile::tempdir().unwrap();
    let work = tmp.path().join("work");
    for (name, text) in files {
        let path = work.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let roaming = tmp.path().join("profile").join("roaming").join("SS Writer");
    std::fs::create_dir_all(&roaming).unwrap();
    std::fs::write(roaming.join("settings.json"), NO_AUTOSAVE).unwrap();
    let mut args = Args {
        paths: vec![work.join(files[0].0)],
        ..Args::default()
    };
    args.test.hidden = true;
    args.test.profile = Some(tmp.path().join("profile"));
    let process = ProcessEnv {
        os: current_os_version(),
        env: args.environment().unwrap(),
        os_language: "en-US".to_owned(),
        driver: Driver::Warp,
        install_crash_handler: false,
    };
    let mut dialogs = ScriptedServices::new().dialogs();
    let code = run(
        &args,
        process,
        &mut *dialogs,
        None,
        &mut Host {
            body: Some(body),
            work,
        },
    );
    assert_eq!(code, 0);
}

impl Rig {
    fn window(&self) -> Rc<WindowCell> {
        Rc::clone(&self.controller.windows()[0])
    }

    fn paint(&self) -> RecordingCanvas {
        let mut canvas = RecordingCanvas::new();
        self.window()
            .view
            .borrow_mut()
            .paint(&mut canvas, &self.engine, false);
        canvas
    }

    /// Paints a view the caller already holds borrowed.
    fn paint_view(&self, view: &mut ShellView) {
        view.paint(&mut RecordingCanvas::new(), &self.engine, false);
    }

    fn pointer(&self, kind: PointerEventKind, at: Point) {
        let event = PointerEvent {
            click_count: 1,
            ..PointerEvent::mouse(kind, Some(PointerButton::Left), at)
        };
        let window = self.window();
        let actions = window
            .view
            .borrow_mut()
            .event(&Event::Pointer(event), &self.engine);
        for action in actions {
            self.controller.handle_action(window.id, action);
        }
    }
}

#[test]
fn the_sidebar_options_follow_every_sort_order_of_the_settings() {
    for (by, key) in [
        (SortBy::DateModified, SortKey::Modified),
        (SortBy::DateCreated, SortKey::Created),
        (SortBy::Kind, SortKey::Kind),
        (SortBy::Name, SortKey::Name),
    ] {
        let mut settings = Settings::default();
        settings.sidebar.sort_by = by;
        assert_eq!(sidebar_options(&settings).sort, key);
    }
}

#[test]
fn views_and_their_configuration_describe_themselves() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let config = ViewConfig {
            localizer: Rc::clone(rig.controller.i18n()),
            theme: rig.controller.theme(),
            size: Size::new(640.0, 480.0),
            scale: 1.5,
            clock: Rc::new(FakeClock::default()),
            clipboard: Rc::new(RefCell::new(MemoryClipboard::default())),
            settings: rig.controller.settings().clone(),
        };
        let text = format!("{config:?}");
        assert!(text.starts_with("ViewConfig { size:"), "{text}");
        assert!(text.contains("scale: 1.5"), "{text}");
        // A view without tabs has no plain-text file to wrap or render.
        let mut empty = ShellView::new(config);
        assert!(!empty.toggle_word_wrap());
        assert!(!empty.toggle_render_as_markdown());
        // An overlay closing while nothing has the focus hands the keyboard to the editor pane.
        empty.overlays_mut().close_folder_search();
        rig.paint_view(&mut empty);
        assert_eq!(empty.focused_pane(), Pane::Editor);
        let window = rig.window();
        let text = format!("{:?}", window.view.borrow());
        assert!(text.starts_with("ShellView { layout:"), "{text}");
        assert!(text.contains("tabs: 1"), "{text}");
        assert!(text.contains("active: Some(0)"), "{text}");
    });
}

#[test]
fn tabs_can_be_reordered_the_active_one_stays_and_unknown_tabs_are_refused() {
    with_rig(&[("a.md", "A\n"), ("b.md", "B\n")], |rig| {
        let window = rig.window();
        rig.controller
            .open_file(&window, &rig.work.join("b.md"))
            .unwrap();
        let mut view = window.view.borrow_mut();
        let keys: Vec<u64> = view.tabs().iter().map(|tab| tab.key).collect();
        assert_eq!(keys.len(), 2);
        let active = view.active_tab().unwrap().key;
        assert_eq!(active, keys[1]);
        view.reorder_tab(1, 0);
        let moved: Vec<u64> = view.tabs().iter().map(|tab| tab.key).collect();
        assert_eq!(moved, [keys[1], keys[0]]);
        assert_eq!(
            view.active_tab().unwrap().key,
            active,
            "still the active tab"
        );
        view.reorder_tab(0, 5);
        view.reorder_tab(7, 0);
        let same: Vec<u64> = view.tabs().iter().map(|tab| tab.key).collect();
        assert_eq!(same, moved, "out of range moves nothing");
        assert!(!view.activate_tab(9_999));
        assert!(view.close_tab(9_999).is_none());
        assert_eq!(view.tabs().len(), 2);
    });
}

#[test]
fn the_zoom_and_the_pill_reach_every_tab_and_the_title_bar() {
    with_rig(&[("a.md", "A\n"), ("b.md", "B\n")], |rig| {
        let window = rig.window();
        rig.controller
            .open_file(&window, &rig.work.join("b.md"))
            .unwrap();
        let mut view = window.view.borrow_mut();
        view.set_zoom_percent(150);
        assert!(
            view.tabs()
                .iter()
                .all(|tab| tab.editor.zoom_percent() == 150)
        );
        let shown = view.titlebar().pill_visible();
        view.toggle_format_pill();
        assert_eq!(view.titlebar().pill_visible(), !shown);
        view.toggle_format_pill();
        assert_eq!(view.titlebar().pill_visible(), shown);
        let options = view.sidebar_options();
        view.set_sidebar_options(options);
        assert_eq!(view.sidebar_options(), options);
    });
}

#[test]
fn hidden_chrome_is_neither_laid_out_nor_painted_nor_hit() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let window = rig.window();
        let shown = rig.paint().texts().len();
        let at_caption = Point::new(640.0, 10.0);
        assert_eq!(
            window.view.borrow().chrome_hit(at_caption),
            ChromeHit::Caption
        );

        window
            .view
            .borrow_mut()
            .layout_mut()
            .set_status_bar_visible(false);
        let without_status = rig.paint().texts().len();
        assert!(without_status < shown, "{without_status} < {shown}");

        window.view.borrow_mut().set_mode(ShellMode::Zen);
        let zen = rig.paint().texts().len();
        assert!(zen < without_status, "{zen} < {without_status}");
        assert_ne!(
            window.view.borrow().chrome_hit(at_caption),
            ChromeHit::Caption
        );
    });
}

#[test]
fn f6_moves_the_focus_through_the_visible_panes_in_order() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        {
            let mut view = window.view.borrow_mut();
            if !view.layout().inspector_visible() {
                view.toggle_inspector();
            }
        }
        rig.paint();
        let mut view = window.view.borrow_mut();
        assert_eq!(view.focused_pane(), Pane::Editor);
        assert!(view.layout().panes().contains(&Pane::CommandRow));
        let mut step = |forward: bool| {
            let pane = view.next_pane(forward);
            assert_eq!(view.focused_pane(), pane, "the focus is where F6 said");
            pane
        };
        // The title row and the command row are one stop of the cycle: the title bar owns the
        // focus of both.
        let forward: Vec<Pane> = (0..5).map(|_| step(true)).collect();
        assert_eq!(
            forward,
            [
                Pane::Inspector,
                Pane::StatusBar,
                Pane::TitleRow,
                Pane::Sidebar,
                Pane::Editor
            ],
            "the cycle ends where it began"
        );
        let backward: Vec<Pane> = (0..5).map(|_| step(false)).collect();
        assert_eq!(
            backward,
            [
                Pane::Sidebar,
                Pane::TitleRow,
                Pane::StatusBar,
                Pane::Inspector,
                Pane::Editor
            ]
        );
    });
}

#[test]
fn f6_still_visits_the_sidebar_and_the_editor_when_there_is_no_workspace_and_no_document() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let fresh = rig
            .controller
            .create_window(None, Size::new(800.0, 600.0), 1.0);
        let mut view = fresh.view.borrow_mut();
        if !view.layout().sidebar_visible() {
            view.toggle_sidebar();
        }
        rig.paint_view(&mut view);
        assert!(view.sidebar().is_none() && view.active_tab().is_none());
        assert!(view.layout().panes().contains(&Pane::Sidebar));
        // The panes stay stops of the cycle although neither has a widget to take the focus.
        let visited: Vec<Pane> = (0..4)
            .map(|_| {
                let pane = view.next_pane(true);
                assert_eq!(view.focused_pane(), pane, "the focus is where F6 said");
                pane
            })
            .collect();
        assert_eq!(
            visited,
            [Pane::StatusBar, Pane::TitleRow, Pane::Sidebar, Pane::Editor]
        );
    });
}

#[test]
fn a_rename_of_an_entry_the_sidebar_does_not_show_opens_no_rename_box_and_keeps_the_focus() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        rig.paint();
        let mut view = window.view.borrow_mut();
        assert_eq!(view.focused_pane(), Pane::Editor);

        view.request_rename(u64::MAX);
        rig.paint_view(&mut view);
        assert_eq!(view.sidebar().expect("a sidebar").renaming(), None);
        assert_eq!(view.focused_pane(), Pane::Editor);

        // An entry that is shown gets its rename box, and the sidebar the focus.
        let key = view
            .sidebar()
            .and_then(|sidebar| sidebar.row_key(0))
            .expect("the sidebar shows a row");
        view.request_rename(key);
        rig.paint_view(&mut view);
        assert_eq!(view.sidebar().expect("a sidebar").renaming(), Some(key));
        assert_eq!(view.focused_pane(), Pane::Sidebar);
    });
}

#[test]
fn the_splitter_follows_the_pointer_while_it_is_dragged() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        rig.paint();
        let sidebar = window
            .view
            .borrow()
            .layout()
            .rects()
            .sidebar
            .expect("a sidebar");
        let edge = Point::new(sidebar.x + sidebar.width, 300.0);
        // Hovering the edge (the resize cursor) does not start a drag; pressing it does.
        rig.pointer(PointerEventKind::Move, edge);
        assert!(window.view.borrow().layout().dragging().is_none());
        rig.pointer(PointerEventKind::Down, edge);
        assert!(window.view.borrow().layout().dragging().is_some());
        rig.pointer(PointerEventKind::Move, Point::new(edge.x + 60.0, 300.0));
        let wider = window
            .view
            .borrow()
            .layout()
            .rects()
            .sidebar
            .expect("a sidebar");
        assert!(
            wider.width > sidebar.width,
            "{} > {}",
            wider.width,
            sidebar.width
        );
        rig.pointer(PointerEventKind::Leave, Point::new(edge.x + 60.0, 300.0));
        assert!(window.view.borrow().layout().dragging().is_some());
        rig.pointer(PointerEventKind::Up, Point::new(edge.x + 60.0, 300.0));
        assert!(window.view.borrow().layout().dragging().is_none());
    });
}

#[test]
fn a_splitter_dragged_past_its_limit_stays_at_the_limit() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        rig.paint();
        let sidebar = window
            .view
            .borrow()
            .layout()
            .rects()
            .sidebar
            .expect("a sidebar");
        let width = || window.view.borrow().layout().sidebar_width();
        rig.pointer(
            PointerEventKind::Down,
            Point::new(sidebar.x + sidebar.width, 300.0),
        );
        rig.pointer(PointerEventKind::Move, Point::new(900.0, 300.0));
        assert_eq!(width(), SIDEBAR_MAX_WIDTH);
        // Dragging on past the limit changes nothing: the pane stays as wide as it can be.
        rig.pointer(PointerEventKind::Move, Point::new(1000.0, 300.0));
        assert_eq!(width(), SIDEBAR_MAX_WIDTH);
        rig.pointer(PointerEventKind::Up, Point::new(1000.0, 300.0));
        assert!(window.view.borrow().layout().dragging().is_none());
    });
}

#[test]
fn pointers_crossing_panes_leave_the_old_one_and_outside_the_window_hits_nothing() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        rig.paint();
        let window = rig.window();
        rig.pointer(PointerEventKind::Move, Point::new(640.0, 400.0));
        rig.pointer(PointerEventKind::Move, Point::new(640.0, 10.0));
        rig.pointer(PointerEventKind::Move, Point::new(-50.0, -50.0));
        assert!(window.view.borrow().layout().dragging().is_none());
    });
}

#[test]
fn a_window_without_tabs_ignores_text_and_focus_events() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let fresh = rig
            .controller
            .create_window(None, Size::new(800.0, 600.0), 1.0);
        let mut view = fresh.view.borrow_mut();
        let text = Event::Text(TextInput("x".to_owned()));
        assert!(view.event(&text, &rig.engine).is_empty());
        assert!(
            view.event(&Event::Focus(FocusEvent::Gained), &rig.engine)
                .is_empty()
        );
        assert!(!view.run_table_command(CommandId::FileNew));
    });
}

#[test]
fn the_link_command_opens_the_link_popup_over_the_active_editor() {
    with_rig(&[("a.md", "[text](target.md)\n")], |rig| {
        let window = rig.window();
        assert!(!window.view.borrow().overlays().link_visible());
        let _ = rig.controller.run_command(window.id, CommandId::FormatLink);
        assert!(window.view.borrow().overlays().link_visible());
    });
}

#[test]
fn the_link_command_has_nothing_to_edit_in_a_window_without_a_document() {
    with_rig(&[("a.md", "[text](target.md)\n")], |rig| {
        let fresh = rig
            .controller
            .create_window(None, Size::new(800.0, 600.0), 1.0);
        let _ = rig.controller.run_command(fresh.id, CommandId::FormatLink);
        assert!(!fresh.view.borrow().overlays().link_visible());
    });
}

#[test]
fn what_the_editor_of_a_background_tab_reports_reaches_the_controller_under_its_own_key() {
    with_rig(&[("a.md", "A\n"), ("b.md", "B\n")], |rig| {
        let window = rig.window();
        rig.controller
            .open_file(&window, &rig.work.join("b.md"))
            .unwrap();
        let mut view = window.view.borrow_mut();
        let background = view.tabs()[0].key;
        assert_ne!(Some(background), view.active_tab().map(|tab| tab.key));

        // The text of a tab that is not shown changes (a drop from another window, say).
        view.tabs_mut()[0].editor.insert_date("1 January 2000");
        let actions = view.event(&Event::AnimationFrame(Duration::ZERO), &rig.engine);
        let reported: Vec<&ShellAction> = actions
            .iter()
            .filter(|action| matches!(action, ShellAction::Editor(..)))
            .collect();
        assert_eq!(
            reported,
            [&ShellAction::Editor(background, EditorEvent::Edited)]
        );
    });
}

#[test]
fn assistive_technology_acts_on_the_tabs_and_the_editor_and_sees_the_inspector() {
    let text: String = (0..300)
        .map(|n| format!("Paragraph {n} of the text.\n\n"))
        .collect();
    with_rig(&[("a.md", text.as_str()), ("b.md", "B\n")], |rig| {
        let window = rig.window();
        rig.controller
            .open_file(&window, &rig.work.join("b.md"))
            .unwrap();
        {
            let mut view = window.view.borrow_mut();
            if !view.layout().inspector_visible() {
                view.toggle_inspector();
            }
        }
        rig.paint();
        let mut view = window.view.borrow_mut();
        let tree = view.access_tree(&rig.engine, "Window");
        assert!(
            tree.node(view.inspector().id()).is_some(),
            "the inspector is part of the tree while it is shown"
        );

        // Selecting the tab item of the first tab (b.md is active) is the title bar's business.
        let tabs = tree
            .node(view.titlebar().tabs().id())
            .expect("the tab strip");
        let first_item = tabs.children[0];
        let actions = view.perform_access(first_item, &AccessAction::Select, &rig.engine);
        assert!(!actions.is_empty(), "the tab item reported nothing");
        assert!(
            actions
                .iter()
                .all(|action| matches!(action, ShellAction::Title(_))),
            "{actions:?}"
        );

        // Anything else that is not a title bar item goes to the editor of the active tab: the
        // long document of a.md.
        let first_key = view.tabs()[0].key;
        assert!(view.activate_tab(first_key));
        rig.paint_view(&mut view);
        let editor = view.active_tab().unwrap().editor.id();
        view.perform_access(
            editor,
            &AccessAction::ScrollTo {
                horizontal: None,
                vertical: Some(100.0),
            },
            &rig.engine,
        );
        assert!(view.active_tab().unwrap().editor.scroll_y() > 0.0);
        // A node that is neither is left alone.
        let before = view.active_tab().unwrap().editor.scroll_y();
        let stranger = view.root_id();
        assert!(
            view.perform_access(stranger, &AccessAction::Invoke, &rig.engine)
                .is_empty()
        );
        assert_eq!(view.active_tab().unwrap().editor.scroll_y(), before);
    });
}

#[test]
fn a_tab_that_moves_to_another_window_stays_read_only() {
    with_rig(&[("a.md", "A\n"), ("b.md", "B\n")], |rig| {
        let window = rig.window();
        rig.controller
            .open_file(&window, &rig.work.join("b.md"))
            .unwrap();
        let moved = window.view.borrow_mut().active_tab().unwrap().key;
        window
            .view
            .borrow_mut()
            .active_editor_mut()
            .unwrap()
            .set_read_only(true);
        let tab = window.view.borrow_mut().close_tab(moved).unwrap();
        let mut view = window.view.borrow_mut();
        view.add_moved_tab(tab);
        assert!(view.active_tab().unwrap().editor.is_read_only());
    });
}

#[test]
fn a_tab_that_moves_to_another_window_keeps_how_it_shows_its_text() {
    with_rig(&[("a.md", "A\n"), ("b.md", "B\n")], |rig| {
        let window = rig.window();
        rig.controller
            .open_file(&window, &rig.work.join("b.md"))
            .unwrap();
        let mut view = window.view.borrow_mut();
        let key = view.active_tab().unwrap().key;
        let editor = view.active_editor_mut().unwrap();
        let mut config = editor.config().clone();
        config.wrap = !config.wrap;
        let wrap = config.wrap;
        editor.set_config(config);
        editor.set_typewriter(true);
        editor.set_focus_mode(true);

        let tab = view.close_tab(key).unwrap();
        view.add_moved_tab(tab);
        let editor = &view.active_tab().unwrap().editor;
        assert_eq!(editor.config().wrap, wrap);
        assert!(editor.typewriter());
        assert!(editor.focus_mode());
    });
}

#[test]
fn tab_moves_the_keyboard_between_the_controls_of_a_pane() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let window = rig.window();
        window.view.borrow_mut().toggle_inspector();
        rig.controller.refresh_all();
        let mut view = window.view.borrow_mut();
        rig.paint_view(&mut view);
        while view.next_pane(true) != Pane::Inspector {}
        rig.paint_view(&mut view);

        let press_tab = |view: &mut ShellView, mods: Modifiers| {
            let press = Event::Key(KeyEvent::press(vk::TAB, mods));
            view.event(&press, &rig.engine);
            view.focused_widget().expect("a control has the keyboard")
        };
        let first = view.focused_widget().expect("the pane has the keyboard");
        let next = press_tab(&mut view, Modifiers::NONE);
        assert_ne!(next, first);
        assert_eq!(press_tab(&mut view, Modifiers::SHIFT), first);
        // The controls form a ring.
        let previous = press_tab(&mut view, Modifiers::SHIFT);
        assert!(previous != first && previous != next);
        assert_eq!(press_tab(&mut view, Modifiers::NONE), first);
        assert_eq!(view.focused_pane(), Pane::Inspector);
        // With Ctrl it belongs to the tabs of the window.
        assert_eq!(press_tab(&mut view, Modifiers::CTRL), first);

        while view.next_pane(true) != Pane::StatusBar {}
        rig.paint_view(&mut view);
        let first = view.focused_widget().expect("the pane has the keyboard");
        assert_ne!(press_tab(&mut view, Modifiers::NONE), first);
        assert_eq!(press_tab(&mut view, Modifiers::SHIFT), first);
        assert_eq!(view.focused_pane(), Pane::StatusBar);

        // Without a document there is nothing to step to.
        while view.next_pane(true) != Pane::Editor {}
        let key = view.active_tab().unwrap().key;
        view.close_tab(key);
        rig.paint_view(&mut view);
        let focused = view.focused_widget();
        let press = Event::Key(KeyEvent::press(vk::TAB, Modifiers::NONE));
        assert!(view.event(&press, &rig.engine).is_empty());
        assert_eq!(view.focused_widget(), focused);
        assert_eq!(view.focused_pane(), Pane::Editor);
    });
}

#[test]
fn f6_gives_the_keyboard_to_the_folder_search_that_covers_the_tree() {
    with_rig(&[("a.md", "A\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        let mut view = window.view.borrow_mut();
        view.overlays_mut().open_folder_search(None);
        rig.paint_view(&mut view);
        while view.next_pane(true) != Pane::Editor {}
        rig.paint_view(&mut view);
        assert!(!view.keyboard_is_elsewhere());
        while view.next_pane(true) != Pane::Sidebar {}
        rig.paint_view(&mut view);
        let focused = view.focused_widget().expect("the pane has the keyboard");
        assert!(view.overlays().folder_search().owns(focused));
    });
}

#[test]
fn zen_mode_describes_only_the_text_and_has_no_row_to_drop_a_tab_on() {
    with_rig(&[("a.md", "A\n")], |rig| {
        let window = rig.window();
        let mut view = window.view.borrow_mut();
        rig.paint_view(&mut view);
        let described = |view: &ShellView| {
            let tree = view.access_tree(&rig.engine, "SS Writer");
            let editor = view.active_tab().unwrap().editor.id();
            [view.titlebar().id(), view.statusbar().id(), editor].map(|id| tree.node(id).is_some())
        };
        let tab = {
            let tree = view.access_tree(&rig.engine, "SS Writer");
            let strip = tree.node(view.titlebar().tabs().id()).unwrap();
            tree.node(strip.children[0]).unwrap().bounds.center()
        };
        assert_eq!(described(&view), [true, true, true]);
        assert!(view.tab_drop_index(tab).is_some());

        view.set_mode(ShellMode::Zen);
        rig.paint_view(&mut view);
        assert_eq!(described(&view), [false, false, true]);
        assert_eq!(view.tab_drop_index(tab), None);
    });
}

#[test]
fn assistive_technology_acts_on_every_pane_and_sees_the_open_overlays() {
    with_rig(&[("a.md", "# A\n"), ("b.md", "# B\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        window.view.borrow_mut().toggle_inspector();
        rig.controller.refresh_all();
        let mut view = window.view.borrow_mut();
        view.banners_mut().show_conflict();
        rig.paint_view(&mut view);
        // The node with this role whose name starts with `name`.
        let node = |view: &ShellView, role: Role, name: &str| {
            let tree = view.access_tree(&rig.engine, "SS Writer");
            tree.nodes()
                .iter()
                .find(|node| node.role == role && node.name.starts_with(name))
                .unwrap_or_else(|| panic!("no {role:?} named {name:?}"))
                .id
        };

        let file = node(&view, Role::TreeItem, "b");
        let actions = view.perform_access(file, &AccessAction::Invoke, &rig.engine);
        assert!(
            matches!(actions[..], [ShellAction::Sidebar(_), ..]),
            "{actions:?}"
        );
        view.perform_access(file, &AccessAction::Select, &rig.engine);
        assert_eq!(view.focused_pane(), Pane::Sidebar);

        let keep = node(&view, Role::Button, "Keep mine");
        let actions = view.perform_access(keep, &AccessAction::Invoke, &rig.engine);
        assert!(
            matches!(actions[..], [ShellAction::Banner(_), ..]),
            "{actions:?}"
        );

        let encoding = node(&view, Role::Button, "UTF-8");
        let actions = view.perform_access(encoding, &AccessAction::Invoke, &rig.engine);
        assert!(
            matches!(actions[..], [ShellAction::Status(_), ..]),
            "{actions:?}"
        );

        let info = node(&view, Role::TabItem, "Info");
        view.perform_access(info, &AccessAction::Select, &rig.engine);
        assert_eq!(view.focused_pane(), Pane::Inspector);
        rig.paint_view(&mut view);
        // The Info tab is the one shown.
        node(&view, Role::ListItem, "Words");

        // An overlay is described while it is open.
        let find = view.overlays().find().id();
        let described = |view: &ShellView| {
            view.access_tree(&rig.engine, "SS Writer")
                .node(find)
                .is_some()
        };
        assert!(!described(&view));
        view.open_find(false);
        rig.paint_view(&mut view);
        assert!(described(&view));
    });
}

#[test]
fn typing_goes_to_the_document_again_after_a_command_of_the_palette() {
    with_rig(&[("a.md", "A\n")], |rig| {
        let window = rig.window();
        rig.controller
            .run_command(window.id, CommandId::SearchCommandPalette);
        rig.paint();
        assert!(window.view.borrow().keyboard_is_elsewhere());
        let actions = {
            let mut view = window.view.borrow_mut();
            let palette = view.overlays_mut().quick_open_mut();
            palette.set_input(">Status bar");
            assert!(palette.activate());
            view.pump_overlays()
        };
        assert_eq!(actions.len(), 1);
        for action in actions {
            rig.controller
                .handle_action(window.id, ShellAction::Overlay(action));
        }
        rig.paint();

        let mut view = window.view.borrow_mut();
        view.event(&Event::Text(TextInput("x".to_owned())), &rig.engine);
        let tab = view.active_tab().unwrap();
        assert_eq!(view.focused_widget(), Some(tab.editor.id()));
        assert_eq!(tab.entry.document().borrow().text(), "xA\n");
    });
}

#[test]
fn f6_gives_the_keyboard_to_the_tree_and_a_hidden_sidebar_is_not_described() {
    with_rig(&[("a.md", "A\n"), ("b.md", "B\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        let mut view = window.view.borrow_mut();
        rig.paint_view(&mut view);
        let trees = |view: &ShellView| {
            view.access_tree(&rig.engine, "SS Writer")
                .nodes()
                .iter()
                .filter(|node| node.role == Role::Tree)
                .count()
        };
        assert!(trees(&view) > 0);
        while view.next_pane(true) != Pane::Sidebar {}
        rig.paint_view(&mut view);
        assert!(view.keyboard_is_elsewhere());
        let down = Event::Key(KeyEvent::press(vk::DOWN, Modifiers::NONE));
        view.event(&down, &rig.engine);
        assert!(view.sidebar().unwrap().selected_key().is_some());

        view.toggle_sidebar();
        rig.paint_view(&mut view);
        assert_eq!(trees(&view), 0);
        assert_eq!(view.focused_pane(), Pane::Editor);
        assert!(!view.keyboard_is_elsewhere());
    });
}

/// The node with this role whose name starts with `name`.
fn find_node(rig: &Rig, view: &ShellView, role: Role, name: &str) -> ssw_ui::widget::WidgetId {
    let tree = view.access_tree(&rig.engine, "SS Writer");
    tree.nodes()
        .iter()
        .find(|node| node.role == role && node.name.starts_with(name))
        .unwrap_or_else(|| panic!("no {role:?} named {name:?}"))
        .id
}

#[test]
fn a_rename_is_committed_whichever_way_the_keyboard_leaves_its_box() {
    with_rig(&[("a.md", "# A\n"), ("b.md", "# B\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        rig.paint();
        let mut view = window.view.borrow_mut();
        let key = view.sidebar().unwrap().row_key(1).expect("b.md is listed");
        for way in ["click", "Shift+F6", "assistive technology", "other window"] {
            view.request_rename(key);
            rig.paint_view(&mut view);
            view.event(&Event::Text(TextInput("c".to_owned())), &rig.engine);
            assert_eq!(view.sidebar().unwrap().renaming(), Some(key), "{way}");
            let actions = match way {
                "click" => {
                    let at = Point::new(640.0, 400.0);
                    let button = Some(PointerButton::Left);
                    let down = PointerEvent::mouse(PointerEventKind::Down, button, at);
                    let up = PointerEvent::mouse(PointerEventKind::Up, button, at);
                    let mut actions = view.event(&Event::Pointer(down), &rig.engine);
                    actions.extend(view.event(&Event::Pointer(up), &rig.engine));
                    actions
                }
                "Shift+F6" => {
                    assert_eq!(view.next_pane(false), Pane::TitleRow);
                    rig.paint_view(&mut view);
                    let release = KeyEvent {
                        is_down: false,
                        ..KeyEvent::press(vk::F6, Modifiers::SHIFT)
                    };
                    view.event(&Event::Key(release), &rig.engine)
                }
                "assistive technology" => {
                    let encoding = find_node(rig, &view, Role::Button, "UTF-8");
                    view.perform_access(encoding, &AccessAction::Focus, &rig.engine)
                }
                _ => view.event(&Event::Focus(FocusEvent::Lost), &rig.engine),
            };
            let committed = actions.iter().any(|action| {
                matches!(action, ShellAction::Sidebar(SidebarEvent::RenameCommitted { name, .. })
                    if name == "c.md")
            });
            assert!(committed, "{way}: {actions:?}");
            assert_eq!(view.sidebar().unwrap().renaming(), None, "{way}");
        }
    });
}

#[test]
fn assistive_technology_uses_an_overlay_of_the_window() {
    with_rig(&[("a.md", "A\n")], |rig| {
        let window = rig.window();
        let mut view = window.view.borrow_mut();
        view.open_find(false);
        rig.paint_view(&mut view);
        let edit = find_node(rig, &view, Role::Edit, "Find");
        let text = AccessAction::SetValue("A".to_owned());
        view.perform_access(edit, &text, &rig.engine);
        assert_eq!(view.overlays().find().find_box().text(), "A");
        let close = find_node(rig, &view, Role::Button, "Close");
        view.perform_access(close, &AccessAction::Focus, &rig.engine);
        assert_eq!(view.focused_widget(), Some(close));
        view.perform_access(close, &AccessAction::Invoke, &rig.engine);
        assert!(!view.overlays().find_visible());
        rig.paint_view(&mut view);
        assert!(!view.keyboard_is_elsewhere());
    });
}

#[test]
fn a_splitter_drag_that_loses_the_mouse_gives_the_pane_its_width_back() {
    with_rig(&[("a.md", "# A\n")], |rig| {
        let window = rig.window();
        rig.controller.show_workspace(&window, &rig.work);
        rig.paint();
        let width = || window.view.borrow().layout().sidebar_width();
        let before = width();
        let sidebar = window.view.borrow().layout().rects().sidebar.unwrap();
        let edge = Point::new(sidebar.right(), 300.0);
        rig.pointer(PointerEventKind::Down, edge);
        // Lost before it moved, the drag leaves nothing to put back.
        rig.pointer(PointerEventKind::Cancel, Point::new(-1.0, -1.0));
        assert!(window.view.borrow().layout().dragging().is_none());
        rig.pointer(PointerEventKind::Down, edge);
        rig.pointer(PointerEventKind::Move, Point::new(edge.x + 60.0, 300.0));
        assert!(width() > before);
        rig.pointer(PointerEventKind::Cancel, Point::new(-1.0, -1.0));
        assert_eq!(width(), before);
        rig.pointer(PointerEventKind::Move, Point::new(edge.x + 60.0, 300.0));
        assert_eq!(width(), before);
    });
}
