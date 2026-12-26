//! Live rendering of the editor: marker hiding and reveal, caret and selection geometry, hit
//! testing through the display map, IME composition, inline objects, focus mode, folding hooks
//! and the accessibility node.

mod editor_common;

use std::cell::RefCell;
use std::rc::Rc;

use editor_common::{ADVANCE, Harness, LINE, TOP, VIEWPORT, close};
use ssw_core::edit::Selection;
use ssw_core::text::TextRange;
use ssw_ui::access::Role;
use ssw_ui::canvas::{DrawOp, SceneId};
use ssw_ui::editor::block::HEADING_LINE_HEIGHT;
use ssw_ui::editor::blocks_text;
use ssw_ui::editor::object::{
    InlineObjectProvider, ObjectInfo, ObjectKind, ObjectRequest, ObjectState, ObjectVisual,
};
use ssw_ui::editor::{EditorEvent, EditorStrings, LinkTarget};
use ssw_ui::geometry::{Color, Point, Size};
use ssw_ui::input::{
    Event, FocusEvent, ImeAttr, ImeAttrStyle, ImeEvent, Modifiers, PointerEventKind,
};
use ssw_ui::theme::{SystemColors, Theme};

#[test]
fn inline_markers_hide_until_the_caret_touches_the_element() {
    let mut h = Harness::new("a **bold** b\n");
    h.set_caret(13);
    assert_eq!(h.painted_texts(), ["a bold b"]);
    h.set_caret(4);
    assert_eq!(h.painted_texts(), ["a **bold** b"], "inside the element");
    h.set_caret(2);
    assert_eq!(
        h.painted_texts(),
        ["a **bold** b"],
        "the opening edge touches"
    );
    h.set_caret(10);
    assert_eq!(
        h.painted_texts(),
        ["a **bold** b"],
        "the closing edge touches"
    );
    h.set_caret(11);
    assert_eq!(h.painted_texts(), ["a bold b"], "past the element");
}

#[test]
fn a_selection_reveals_every_element_it_touches() {
    let mut h = Harness::new("*a* and `b` and ==c==\n");
    h.set_caret(22);
    assert_eq!(h.painted_texts(), ["a and b and c"]);
    h.view.set_selection(Selection::new(0, 9));
    assert_eq!(h.painted_texts(), ["*a* and `b` and c"]);
}

#[test]
fn turning_auto_hide_off_shows_every_marker() {
    let mut h = Harness::new("a **bold** b\n");
    h.set_caret(13);
    h.config(|config| config.auto_hide_markdown = false);
    assert_eq!(h.painted_texts(), ["a **bold** b"]);
}

#[test]
fn heading_markers_and_badge_show_only_with_the_caret_on_the_heading() {
    let mut h = Harness::new("# Title\n\nbody\n");
    h.set_caret(0);
    let texts = h.painted_texts();
    assert!(texts.contains(&"# Title".to_owned()), "{texts:?}");
    assert!(
        texts.contains(&"H1".to_owned()),
        "the gutter badge: {texts:?}"
    );
    h.set_caret(10);
    let texts = h.painted_texts();
    assert!(texts.contains(&"Title".to_owned()), "{texts:?}");
    assert!(!texts.contains(&"H1".to_owned()));
}

#[test]
fn headings_are_laid_out_at_their_scale() {
    let h = Harness::new("# Big\n");
    let canvas = h.paint();
    let text = canvas
        .recorded()
        .iter()
        .find(|entry| matches!(&entry.op, DrawOp::Text { text, .. } if text == "# Big"))
        .and_then(|entry| entry.bounds)
        .expect("heading text");
    // Body 16 × 1.75 = 28 DIP font. The line is the body line (LINE) or 1.3 × the font size,
    // whichever is taller (36.4), padded above by 0.35 em.
    let size = 28.0;
    assert!(
        close(text.height, LINE.max(size * HEADING_LINE_HEIGHT)),
        "{text:?}"
    );
    assert!(close(text.y, TOP + size * 0.35), "{text:?}");
}

#[test]
fn the_caret_is_drawn_where_the_source_offset_maps_to() {
    let mut h = Harness::new("abc\n");
    h.set_caret(2);
    let canvas = h.paint();
    let rect = h.view.caret_rect().expect("caret in view");
    assert!(close(rect.x, h.left + 2.0 * ADVANCE), "{rect:?}");
    assert!(close(rect.y, TOP), "{rect:?}");
    assert!(close(rect.height, LINE), "{rect:?}");
    let caret_color = h.theme.tokens.caret;
    let drawn = canvas
        .recorded()
        .iter()
        .find(|entry| matches!(&entry.op, DrawOp::FillRect { color, .. } if *color == caret_color))
        .and_then(|entry| entry.bounds)
        .expect("caret fill");
    assert!(
        close(drawn.x, rect.x) && close(drawn.width, 1.5),
        "{drawn:?}"
    );
    // Hidden markers do not shift the caret: `**ab**` shows `ab`, the caret after `a`.
    let mut h = Harness::new("**ab**\n");
    h.set_caret(7);
    h.paint();
    h.set_caret(3);
    h.paint();
    assert_eq!(
        h.painted_texts(),
        ["**ab**"],
        "touched: markers are visible"
    );
    let rect = h.view.caret_rect().expect("caret");
    assert!(close(rect.x, h.left + 3.0 * ADVANCE), "{rect:?}");
}

#[test]
fn the_caret_blinks_on_the_timer_and_stops_drawing_when_unfocused() {
    let mut h = Harness::new("abc\n");
    let caret_color = h.theme.tokens.caret;
    let carets = |h: &Harness| {
        h.paint()
            .ops()
            .filter(|op| matches!(op, DrawOp::FillRect { color, .. } if *color == caret_color))
            .count()
    };
    assert_eq!(carets(&h), 1);
    let timer = h
        .requests
        .timers()
        .iter()
        .find_map(|request| match request {
            ssw_ui::widget::TimerRequest::Set { id, .. } => Some(*id),
            ssw_ui::widget::TimerRequest::Kill(_) => None,
        })
        .expect("the view started its blink timer on focus");
    h.event(Event::Timer(timer));
    assert_eq!(carets(&h), 0, "blinked off");
    h.event(Event::Timer(timer));
    assert_eq!(carets(&h), 1, "blinked on");
    h.press(0x27);
    h.event(Event::Timer(timer));
    h.press(0x27);
    assert_eq!(carets(&h), 1, "typing and navigation show the caret");
    h.event(Event::Focus(FocusEvent::Lost));
    assert_eq!(carets(&h), 0, "no caret without focus");
}

#[test]
fn the_caret_blinks_at_the_rate_the_system_has_or_not_at_all() {
    use ssw_ui::widget::TimerRequest;

    let mut h = Harness::new("abc\n");
    let caret_color = h.theme.tokens.caret;
    let shown = |h: &Harness| {
        h.paint()
            .ops()
            .any(|op| matches!(op, DrawOp::FillRect { color, .. } if *color == caret_color))
    };
    let second = std::time::Duration::from_secs(1);
    h.view.set_caret_blink(Some(second));
    h.press(0x27);
    let Some(TimerRequest::Set { id, interval, .. }) = h.requests.timers().last().copied() else {
        panic!("no timer: {:?}", h.requests.timers());
    };
    assert_eq!(interval, second);

    // The user turned blinking off: a last tick does not hide the caret, input stops the timer.
    h.event(Event::Timer(id));
    assert!(!shown(&h));
    h.view.set_caret_blink(None);
    h.event(Event::Timer(id));
    assert!(shown(&h));
    h.event(Event::Timer(id));
    assert!(shown(&h));
    h.press(0x27);
    assert_eq!(h.requests.timers().last(), Some(&TimerRequest::Kill(id)));

    // And on again.
    h.view.set_caret_blink(Some(second));
    h.press(0x27);
    assert!(matches!(
        h.requests.timers().last(),
        Some(TimerRequest::Set { interval, .. }) if *interval == second
    ));
}

#[test]
fn selections_paint_in_the_active_and_inactive_colors() {
    let mut h = Harness::new("hello world\n");
    h.view.set_selection(Selection::new(0, 5));
    let active = h.theme.tokens.selection_bg;
    let canvas = h.paint();
    let rects: Vec<_> = canvas
        .recorded()
        .iter()
        .filter(|entry| matches!(&entry.op, DrawOp::FillRect { color, .. } if *color == active))
        .filter_map(|entry| entry.bounds)
        .collect();
    assert_eq!(rects.len(), 1);
    assert!(close(rects[0].x, h.left) && close(rects[0].width, 5.0 * ADVANCE));
    assert!(close(rects[0].y, TOP) && close(rects[0].height, LINE));
    h.event(Event::Focus(FocusEvent::Lost));
    let inactive = h.theme.tokens.selection_inactive_bg;
    let canvas = h.paint();
    assert!(
        canvas
            .ops()
            .any(|op| matches!(op, DrawOp::FillRect { color, .. } if *color == inactive))
    );
}

#[test]
fn multi_block_selections_paint_every_line() {
    let mut h = Harness::new("one\n\ntwo\n");
    h.view.set_selection(Selection::new(1, 7));
    let active = h.theme.tokens.selection_bg;
    let rects: Vec<_> = h
        .paint()
        .recorded()
        .iter()
        .filter(|entry| matches!(&entry.op, DrawOp::FillRect { color, .. } if *color == active))
        .filter_map(|entry| entry.bounds)
        .collect();
    // `ne` in the first block, the blank line between, `tw` in the second.
    assert_eq!(rects.len(), 3, "{rects:?}");
    assert!(rects[0].y < rects[1].y && rects[1].y < rects[2].y);
}

#[test]
fn a_selection_taller_than_the_viewport_is_painted_only_where_it_shows() {
    // One paragraph of 100 lines, all of it selected.
    let text = "selected ".repeat(400);
    let mut h = Harness::new(&text);
    h.view
        .set_selection(Selection::new(0, text.trim_end().len()));
    let active = h.theme.tokens.selection_bg;
    let rects: Vec<_> = h
        .paint()
        .recorded()
        .iter()
        .filter(|entry| matches!(&entry.op, DrawOp::FillRect { color, .. } if *color == active))
        .filter_map(|entry| entry.bounds)
        .collect();
    assert!((5..=9).contains(&rects.len()), "{rects:?}");
    assert!(
        rects
            .iter()
            .all(|rect| rect.y < VIEWPORT.height && rect.bottom() > 0.0),
        "{rects:?}"
    );
}

#[test]
fn clicks_map_through_hidden_markers_and_then_reveal_them() {
    let mut h = Harness::new("**ab**\n");
    h.set_caret(7);
    h.paint();
    assert_eq!(h.painted_texts(), ["ab"]);
    h.click(h.first_line_point(1), 1, Modifiers::NONE);
    assert_eq!(h.selection(), Selection::caret(3), "between a and b");
    assert_eq!(h.painted_texts(), ["**ab**"]);
    let rect = h.view.caret_rect().expect("caret");
    assert!(close(rect.x, h.left + 3.0 * ADVANCE), "{rect:?}");
}

#[test]
fn double_and_triple_clicks_select_a_word_and_a_paragraph() {
    let mut h = Harness::new("one two three\nfour\n\nnext\n");
    h.click(h.first_line_point(5), 2, Modifiers::NONE);
    assert_eq!(h.selection(), Selection::new(4, 7), "two");
    h.click(h.first_line_point(5), 3, Modifiers::NONE);
    assert_eq!(h.selection(), Selection::new(0, 18), "the whole paragraph");
    h.click(h.first_line_point(1), 1, Modifiers::NONE);
    h.click(h.first_line_point(6), 1, Modifiers::SHIFT);
    assert_eq!(h.selection(), Selection::new(1, 6), "shift+click extends");
}

#[test]
fn a_double_click_on_the_far_half_of_the_last_letter_selects_the_word() {
    let mut h = Harness::new("one two three\n");
    // Three quarters into a letter: the caret position there is the one behind it.
    let far_half =
        |h: &Harness, column: f32| Point::new(h.left + (column + 0.75) * ADVANCE, TOP + LINE / 2.0);
    let two = far_half(&h, 6.0);
    h.pointer(PointerEventKind::Down, two, 2, Modifiers::NONE);
    assert_eq!(h.selection(), Selection::new(4, 7), "two");
    // Dragging on selects by words the same way.
    let one = far_half(&h, 2.0);
    h.pointer(PointerEventKind::Move, one, 0, Modifiers::NONE);
    assert_eq!(h.selection(), Selection::new(7, 0), "one two");
    h.pointer(PointerEventKind::Up, one, 0, Modifiers::NONE);
}

#[test]
fn dragging_selects_and_releases_the_pointer() {
    let mut h = Harness::new("abcdefgh\n");
    let start = h.first_line_point(1);
    h.pointer(PointerEventKind::Down, start, 1, Modifiers::NONE);
    assert!(
        h.capture.owner().is_some(),
        "the press captures the pointer"
    );
    h.pointer(
        PointerEventKind::Move,
        h.first_line_point(5),
        0,
        Modifiers::NONE,
    );
    assert_eq!(h.selection(), Selection::new(1, 5));
    // Dragging back past the anchor reverses the selection.
    h.pointer(
        PointerEventKind::Move,
        h.first_line_point(0),
        0,
        Modifiers::NONE,
    );
    assert_eq!(h.selection(), Selection::new(1, 0));
    h.pointer(
        PointerEventKind::Up,
        h.first_line_point(0),
        0,
        Modifiers::NONE,
    );
    assert!(h.capture.owner().is_none());
    assert!(
        h.events()
            .iter()
            .any(|event| matches!(event, EditorEvent::SelectionToolbar { .. })),
        "a mouse selection offers the toolbar"
    );
}

#[test]
fn ctrl_click_on_a_link_reports_its_target() {
    let mut h = Harness::new("[t](http://x)\n");
    h.set_caret(14);
    h.paint();
    assert_eq!(h.painted_texts(), ["t"]);
    h.click(h.first_line_point(0), 1, Modifiers::CTRL);
    assert_eq!(
        h.events()
            .into_iter()
            .filter(|event| matches!(event, EditorEvent::LinkActivated(_)))
            .collect::<Vec<_>>(),
        [EditorEvent::LinkActivated(LinkTarget::Url(
            "http://x".into()
        ))]
    );
    assert_eq!(
        h.selection(),
        Selection::caret(14),
        "the caret did not move"
    );
}

#[test]
fn clicking_a_footnote_reference_jumps_to_its_definition() {
    let mut h = Harness::new("a[^1]\n\n[^1]: note\n");
    h.set_caret(18);
    h.paint();
    assert_eq!(h.painted_texts()[0], "a1");
    h.click(h.first_line_point(1), 1, Modifiers::NONE);
    assert_eq!(h.selection(), Selection::caret(7), "the definition block");
}

#[test]
fn ime_composition_is_displayed_with_an_underline_and_not_written() {
    let mut h = Harness::new("ab\n");
    h.set_caret(2);
    h.ime(ImeEvent::Start);
    h.ime(ImeEvent::Update {
        text: "かな".into(),
        caret: 3,
        attrs: vec![
            ImeAttr {
                range: 0..3,
                style: ImeAttrStyle::TargetConverted,
            },
            ImeAttr {
                range: 3..6,
                style: ImeAttrStyle::Input,
            },
        ],
    });
    let canvas = h.paint();
    assert_eq!(canvas.texts(), ["abかな"]);
    assert_eq!(h.text(), "ab\n", "nothing is written before the commit");
    let widths: Vec<f32> = canvas
        .ops()
        .filter_map(|op| match op {
            DrawOp::StrokeLine { width, .. } => Some(*width),
            _ => None,
        })
        .collect();
    assert_eq!(widths, [2.0, 1.0], "the converted target is thicker");
    let caret = h.view.caret_rect().expect("caret");
    assert!(
        close(caret.x, h.left + 3.0 * ADVANCE),
        "inside the composition: {caret:?}"
    );
    h.ime(ImeEvent::Commit("か".into()));
    h.ime(ImeEvent::End);
    assert_eq!(h.text(), "abか\n");
    assert_eq!(h.painted_texts(), ["abか"]);
    assert_eq!(h.selection(), Selection::caret(5));
}

#[test]
fn ime_composition_on_a_blank_line_is_displayed_with_the_caret_inside_it() {
    let mut h = Harness::new(
        "a

b
",
    );
    h.set_caret(2);
    h.ime(ImeEvent::Start);
    h.ime(ImeEvent::Update {
        text: "か".into(),
        caret: 3,
        attrs: vec![],
    });
    let canvas = h.paint();
    assert_eq!(canvas.texts(), ["a", "か", "b"]);
    assert_eq!(
        h.text(),
        "a

b
",
        "nothing is written before the commit"
    );
    let shown = canvas
        .recorded()
        .iter()
        .find_map(|entry| match &entry.op {
            DrawOp::Text { text, .. } if text == "か" => entry.bounds,
            _ => None,
        })
        .expect("the composition is painted");
    let caret = h.view.caret_rect().expect("caret");
    assert!(close(caret.x, h.left + ADVANCE), "{caret:?}");
    assert!(
        caret.y >= shown.y - 0.01 && caret.bottom() <= shown.bottom() + 0.01,
        "caret {caret:?} inside {shown:?}"
    );
    h.ime(ImeEvent::End);
    assert_eq!(
        h.painted_texts(),
        ["a", "b"],
        "the blank line is blank again"
    );
}

#[test]
fn composition_replaces_a_selection_and_end_cancels() {
    let mut h = Harness::new("abcd\n");
    h.view.set_selection(Selection::new(1, 3));
    h.ime(ImeEvent::Start);
    h.ime(ImeEvent::Update {
        text: "x".into(),
        caret: 1,
        attrs: vec![],
    });
    assert_eq!(
        h.text(),
        "ad\n",
        "the selected text is replaced by the composition"
    );
    assert_eq!(h.painted_texts(), ["axd"]);
    h.ime(ImeEvent::End);
    assert_eq!(h.painted_texts(), ["ad"]);
}

#[test]
fn committing_nothing_drops_the_composition_without_writing() {
    let mut h = Harness::new("ab\n");
    h.set_caret(2);
    h.ime(ImeEvent::Update {
        text: "か".into(),
        caret: 3,
        attrs: vec![],
    });
    assert_eq!(h.painted_texts(), ["abか"]);
    h.ime(ImeEvent::Commit(String::new()));
    assert_eq!(h.text(), "ab\n");
    assert_eq!(h.painted_texts(), ["ab"]);
    assert_eq!(h.selection(), Selection::caret(2));
}

struct MathProvider;

impl InlineObjectProvider for MathProvider {
    fn object(&self, request: &ObjectRequest<'_>) -> ObjectState {
        match (request.kind, request.source) {
            (ObjectKind::Math, "x^2") => ObjectState::Ready(ObjectInfo {
                visual: ObjectVisual::Scene(SceneId(5)),
                size: Size::new(30.0, 20.0),
                baseline: 15.0,
            }),
            (ObjectKind::Math, _) => ObjectState::Failed,
            (ObjectKind::Image | ObjectKind::DisplayMath | ObjectKind::Mermaid, _) => {
                ObjectState::Pending
            }
        }
    }
}

#[test]
fn inline_math_becomes_a_scene_at_the_placeholder() {
    let mut h = Harness::new("a $x^2$ b\n");
    h.view.set_object_provider(Rc::new(MathProvider));
    h.set_caret(10);
    let canvas = h.paint();
    assert_eq!(canvas.texts(), ["a \u{FFFC} b"]);
    let scene = canvas
        .recorded()
        .iter()
        .find_map(|entry| match (&entry.op, entry.bounds) {
            (DrawOp::Scene { scene, dest }, _) => Some((*scene, *dest)),
            _ => None,
        })
        .expect("a scene was drawn");
    assert_eq!(scene.0, SceneId(5));
    assert!(close(scene.1.width, 30.0) && close(scene.1.height, 20.0));
    // Touching the element shows the TeX source instead.
    h.set_caret(4);
    assert_eq!(h.painted_texts(), ["a $x^2$ b"]);
}

/// Remembers the TeX source of every equation it is asked for.
#[derive(Default)]
struct RecordedMath(RefCell<Vec<String>>);

impl InlineObjectProvider for RecordedMath {
    fn object(&self, request: &ObjectRequest<'_>) -> ObjectState {
        self.0.borrow_mut().push(request.source.to_owned());
        ObjectState::Pending
    }
}

#[test]
fn an_equation_in_a_quote_is_drawn_without_the_quote_markers() {
    let mut h = Harness::new("> a $x =\n> y$\n\nend\n");
    blocks_text::register(h.view.registry_mut());
    let math = Rc::new(RecordedMath::default());
    h.view.set_object_provider(math.clone());
    h.set_caret(h.text().len());
    h.paint();
    let mut sources = math.0.take();
    sources.dedup();
    assert_eq!(sources, ["x =\ny"]);
}

#[test]
fn failed_and_pending_objects_show_their_source() {
    let mut h = Harness::new("$bad$ ![i](p.png)\n");
    h.view.set_object_provider(Rc::new(MathProvider));
    h.set_caret(18);
    assert_eq!(h.painted_texts(), ["$bad$ ![i](p.png)"]);
}

#[test]
fn focus_mode_dims_every_block_but_the_current_one() {
    let mut h = Harness::new("one\n\ntwo\n\nthree\n");
    h.view.set_focus_mode(true);
    h.set_caret(5);
    let canvas = h.paint();
    let layers: Vec<f32> = canvas
        .ops()
        .filter_map(|op| match op {
            DrawOp::PushLayer { opacity } => Some(*opacity),
            _ => None,
        })
        .collect();
    assert_eq!(layers.len(), 2);
    assert!(layers.iter().all(|opacity| *opacity < 0.5));
    h.view.set_focus_mode(false);
    assert!(
        h.paint()
            .ops()
            .all(|op| !matches!(op, DrawOp::PushLayer { .. }))
    );
}

#[test]
fn folded_sections_are_not_laid_out_and_the_heading_shows_a_pill() {
    let mut h = Harness::new("# H\n\nbody\n\nnext\n");
    h.set_caret(11);
    h.view.set_folds(vec![TextRange::new(3, 9)], vec![0]);
    assert_eq!(h.painted_texts(), ["H", "…", "next"]);
    assert!(h.view.is_offset_hidden(6));
    assert!(
        !h.view.is_offset_hidden(3),
        "the heading itself stays visible"
    );
    // The chevron of the heading toggles the fold.
    let chevron = Point::new(h.left - 10.0, TOP + 26.0);
    h.click(chevron, 1, Modifiers::NONE);
    assert_eq!(
        h.events()
            .into_iter()
            .filter(|event| matches!(event, EditorEvent::ToggleFold { .. }))
            .collect::<Vec<_>>(),
        [EditorEvent::ToggleFold { heading_start: 0 }]
    );
    h.view.set_folds(Vec::new(), Vec::new());
    assert!(h.painted_texts().contains(&"body".to_owned()));
}

#[test]
fn the_heading_badge_opens_the_level_menu() {
    let mut h = Harness::sized("## Two\n", Size::new(1000.0, 400.0));
    h.set_caret(3);
    h.paint();
    let badge = Point::new(h.left - 40.0, TOP + 26.0);
    h.click(badge, 1, Modifiers::NONE);
    let events = h.events();
    let menu = events
        .iter()
        .find_map(|event| match event {
            EditorEvent::HeadingMenu { level, range, .. } => Some((*level, *range)),
            _ => None,
        })
        .expect("a menu request");
    assert_eq!(menu, (2, TextRange::new(0, 6)));
}

#[test]
fn the_access_node_describes_a_document_with_text_pattern_data() {
    let mut h = Harness::new("# Title\n\nbody\n");
    h.view.set_selection(Selection::new(2, 5));
    let node = h.access();
    assert_eq!(node.role, Role::Document);
    assert_eq!(node.name, "Editor");
    assert_eq!(node.description, "Heading level 1");
    assert!(node.state.focused && node.state.multiline);
    let text = node.patterns.text.expect("text pattern");
    assert_eq!(text.len, 14);
    assert_eq!(text.selection, [2..5]);
    assert_eq!(text.caret, 5);
    assert_eq!(text.visible, 0..14);
    assert!(
        !node
            .patterns
            .scroll
            .expect("scroll pattern")
            .vertically_scrollable
    );
}

/// The Windows "Contrast Black" palette.
fn contrast_black() -> Theme {
    let hex = |text: &str| Color::from_hex(text).expect("a color");
    Theme::high_contrast(SystemColors {
        window: hex("#000000"),
        window_text: hex("#FFFFFF"),
        gray_text: hex("#3FF23F"),
        highlight: hex("#1AEBFF"),
        highlight_text: hex("#000000"),
        button_face: hex("#202020"),
        button_text: hex("#FFFFFF"),
        hotlight: hex("#FFFF00"),
    })
}

#[test]
fn high_contrast_keeps_the_highlight_behind_an_unfocused_selection() {
    // The selected text is drawn in the color that belongs to the system highlight, focused or
    // not, so the fill behind it stays the highlight.
    let mut h = Harness::new("hello world\n");
    h.theme = contrast_black();
    h.view.set_selection(Selection::new(0, 5));
    h.event(Event::Focus(FocusEvent::Lost));
    let highlight = h.theme.tokens.selection_bg;
    assert!(
        h.paint()
            .ops()
            .any(|op| matches!(op, DrawOp::FillRect { color, .. } if *color == highlight))
    );
}

#[test]
fn high_contrast_outlines_the_matches_that_are_not_current() {
    let mut h = Harness::new("aa bb\n");
    h.theme = contrast_black();
    h.view
        .set_search_highlights(vec![TextRange::new(0, 2), TextRange::new(3, 5)], Some(0));
    let canvas = h.paint();
    let current = h.theme.tokens.highlight.orange.background;
    let fills = canvas
        .ops()
        .filter(|op| matches!(op, DrawOp::FillRoundedRect { color, .. } if *color == current))
        .count();
    assert_eq!(fills, 1, "only the current match is filled");
    let text = h.theme.tokens.text;
    let outlines = canvas
        .ops()
        .filter(|op| matches!(op, DrawOp::StrokeRoundedRect { color, .. } if *color == text))
        .count();
    assert_eq!(outlines, 1, "the other one is outlined");
}

#[test]
fn high_contrast_labels_on_the_highlight_use_its_text_color() {
    let mut h = Harness::new("# H\n\nbody\n");
    h.theme = contrast_black();
    h.view.set_folds(vec![TextRange::new(3, 9)], vec![0]);
    let canvas = h.paint();
    let tokens = h.theme.tokens;
    let pill = EditorStrings::default().fold_pill;
    for label in ["H1", pill.as_str()] {
        let color = canvas.ops().find_map(|op| match op {
            DrawOp::Text { text, color, .. } if text == label => Some(*color),
            _ => None,
        });
        assert_eq!(color, Some(tokens.hover_text), "{label}");
    }
}

#[test]
fn hovering_a_footnote_reference_finds_the_text_of_its_note() {
    let text = "a[^n] b[^x] c[^e]\n\n[^n]: The *note*\n    goes on.\n\n[^e]:\n";
    let mut h = Harness::new(text);
    h.set_caret(text.len());
    h.arrange();
    // A reference is displayed as its label, and one without a definition is text: `an b[^x] ce`.
    let (rect, note) = h
        .view
        .footnote_at(h.first_line_point(1))
        .expect("the reference");
    assert_eq!(note, "The *note* goes on.");
    assert!(close(rect.x, h.left + ADVANCE) && close(rect.width, ADVANCE));
    for (column, what) in [
        (2, "behind it"),
        (3, "text"),
        (6, "no definition"),
        (10, "an empty definition"),
    ] {
        let point = h.first_line_point(column);
        assert!(h.view.footnote_at(point).is_none(), "{what}");
    }
    assert!(h.view.footnote_at(Point::new(-1.0, 0.0)).is_none());
}
