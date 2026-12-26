//! Editor follow-ups: drag-and-drop of selected text, edge auto-scroll while dragging (driven by
//! a fake clock), and search highlights.

mod editor_common;

use std::time::Duration;

use editor_common::{Harness, LINE, TOP, close};
use ssw_core::edit::Selection;
use ssw_core::text::TextRange;
use ssw_ui::editor::{DocumentKind, EditorEvent};
use ssw_ui::geometry::Point;
use ssw_ui::input::{Event, Modifiers, PointerEventKind};
use ssw_ui::widget::TimerRequest;

/// "hello" is selected in "hello world".
fn selected_hello() -> Harness {
    let mut h = Harness::new("hello world\n");
    h.view.set_selection(Selection::new(0, 5));
    h
}

fn press_on_hello(h: &mut Harness) -> Point {
    let at = h.first_line_point(2);
    h.pointer(PointerEventKind::Down, at, 1, Modifiers::NONE);
    at
}

#[test]
fn dragging_the_selection_moves_it_as_one_undo_step() {
    let mut h = selected_hello();
    press_on_hello(&mut h);
    let end = h.first_line_point(11);
    h.pointer(PointerEventKind::Move, end, 0, Modifiers::NONE);
    h.pointer(PointerEventKind::Up, end, 0, Modifiers::NONE);
    assert_eq!(h.text(), " worldhello\n");
    assert_eq!(h.selection(), Selection::new(6, 11));
    assert!(h.doc.borrow_mut().undo().expect("undo"));
    assert_eq!(h.text(), "hello world\n");
    assert!(!h.doc.borrow().can_undo(), "the move was a single step");
}

#[test]
fn ctrl_drag_copies_the_selection() {
    let mut h = selected_hello();
    press_on_hello(&mut h);
    let end = h.first_line_point(11);
    h.pointer(PointerEventKind::Move, end, 0, Modifiers::CTRL);
    h.pointer(PointerEventKind::Up, end, 0, Modifiers::CTRL);
    assert_eq!(h.text(), "hello worldhello\n");
    assert_eq!(h.selection(), Selection::new(11, 16));
}

#[test]
fn a_press_and_release_on_the_selection_places_the_caret() {
    let mut h = selected_hello();
    let at = press_on_hello(&mut h);
    h.pointer(PointerEventKind::Up, at, 0, Modifiers::NONE);
    assert_eq!(h.text(), "hello world\n");
    assert_eq!(h.selection(), Selection::caret(2));
}

#[test]
fn dropping_inside_the_dragged_text_changes_nothing() {
    let mut h = selected_hello();
    press_on_hello(&mut h);
    let inside = h.first_line_point(3);
    h.pointer(PointerEventKind::Move, inside, 0, Modifiers::NONE);
    h.pointer(PointerEventKind::Up, inside, 0, Modifiers::NONE);
    assert_eq!(h.text(), "hello world\n");
    assert_eq!(h.selection(), Selection::new(0, 5));
}

#[test]
fn a_drag_that_loses_the_pointer_moves_and_selects_nothing_more() {
    let mut h = selected_hello();
    let gone = Point::new(-1.0, -1.0);
    press_on_hello(&mut h);
    let end = h.first_line_point(11);
    h.pointer(PointerEventKind::Move, end, 0, Modifiers::NONE);
    h.pointer(PointerEventKind::Cancel, gone, 0, Modifiers::NONE);
    h.pointer(PointerEventKind::Up, end, 0, Modifiers::NONE);
    assert_eq!(h.text(), "hello world\n");
    assert_eq!(h.selection(), Selection::new(0, 5));
    // The same for a drag that selects.
    let start = h.first_line_point(8);
    h.pointer(PointerEventKind::Down, start, 1, Modifiers::NONE);
    h.pointer(PointerEventKind::Cancel, gone, 0, Modifiers::NONE);
    h.pointer(PointerEventKind::Move, end, 0, Modifiers::NONE);
    assert_eq!(h.selection(), Selection::caret(8));
}

#[test]
fn releasing_outside_the_editor_reports_the_text_and_leaves_the_document() {
    let mut h = selected_hello();
    press_on_hello(&mut h);
    let outside = Point::new(500.0, 100.0);
    h.pointer(PointerEventKind::Move, outside, 0, Modifiers::NONE);
    h.events();
    h.pointer(PointerEventKind::Up, outside, 0, Modifiers::NONE);
    let events = h.events();
    assert!(
        events.contains(&EditorEvent::TextDroppedOutside {
            text: "hello".to_owned(),
            source: TextRange::new(0, 5),
            copy: false,
            position: outside,
        }),
        "{events:?}"
    );
    assert_eq!(h.text(), "hello world\n");
    // The target accepted the text: the app removes the source.
    assert!(h.view.remove_range(TextRange::new(0, 5)));
    assert_eq!(h.text(), " world\n");
}

#[test]
fn text_dropped_from_elsewhere_is_inserted_where_the_point_is() {
    let mut h = Harness::new("hello world\n");
    h.paint();
    let at = h.first_line_point(5);
    assert!(h.view.set_drop_caret(Some(at)));
    assert!(h.view.drop_text(at, "XY"));
    assert_eq!(h.text(), "helloXY world\n");
    assert_eq!(h.selection(), Selection::new(5, 7));
    assert!(!h.view.drop_text(Point::new(5_000.0, 5_000.0), "never"));
    assert!(!h.view.set_drop_caret(Some(Point::new(5_000.0, 5_000.0))));
}

fn timer_ids(h: &Harness) -> Vec<ssw_ui::services::TimerId> {
    h.requests
        .timers()
        .iter()
        .filter_map(|request| match request {
            TimerRequest::Set { id, .. } => Some(*id),
            _ => None,
        })
        .collect()
}

fn tick(h: &mut Harness, by: Duration) {
    h.clock.advance(by);
    for id in timer_ids(h) {
        h.event(Event::Timer(id));
    }
}

#[test]
fn dragging_below_the_viewport_scrolls_in_proportion_to_the_distance() {
    let text: String = (0..100).map(|i| format!("para {i}\n\n")).collect();
    let mut h = Harness::new(&text);
    h.pointer(
        PointerEventKind::Down,
        h.first_line_point(0),
        1,
        Modifiers::NONE,
    );
    // 60 DIPs below the 200 DIP viewport: speed (60 + 12) × 20 = 1 440 DIPs per second.
    h.pointer(
        PointerEventKind::Move,
        Point::new(100.0, 260.0),
        0,
        Modifiers::NONE,
    );
    assert!(
        close(h.view.scroll_y(), 0.0),
        "nothing scrolls before a tick"
    );
    tick(&mut h, Duration::from_millis(50));
    assert!(close(h.view.scroll_y(), 72.0), "{}", h.view.scroll_y());
    assert!(
        h.selection().head > 0,
        "the selection follows the scrolled content"
    );

    // Releasing stops the timer: further clock time scrolls nothing.
    h.pointer(
        PointerEventKind::Up,
        Point::new(100.0, 260.0),
        0,
        Modifiers::NONE,
    );
    let settled = h.view.scroll_y();
    tick(&mut h, Duration::from_millis(500));
    assert!(close(h.view.scroll_y(), settled));
}

#[test]
fn dragging_beyond_a_side_scrolls_unwrapped_lines_sideways() {
    // The line is 800 DIPs long, 352 of them are shown: it scrolls by up to 448.
    let mut h = Harness::new(&"x".repeat(100));
    h.config(|config| {
        config.document_kind = DocumentKind::PlainText;
        config.wrap = false;
    });
    let start = h.first_line_point(1);
    let scrolled = |h: &Harness| {
        let scroll = h.access().patterns.scroll.expect("scroll pattern");
        scroll.horizontal_percent * 4.48
    };
    h.pointer(PointerEventKind::Down, start, 1, Modifiers::NONE);
    let hold = |h: &mut Harness, x: f32| {
        let at = Point::new(x, start.y);
        h.pointer(PointerEventKind::Move, at, 0, Modifiers::NONE);
    };

    hold(&mut h, 420.0);
    assert_eq!(h.selection(), Selection::new(1, 47), "to the edge");
    // 32 DIPs past the inner edge of the zone, 20 DIPs per second for each.
    tick(&mut h, Duration::from_millis(50));
    assert!(close(scrolled(&h), 32.0), "{}", scrolled(&h));
    assert_eq!(h.selection(), Selection::new(1, 51), "what came into view");

    hold(&mut h, 1_000.0);
    for _ in 0..2 {
        tick(&mut h, Duration::from_millis(100));
    }
    assert!(close(scrolled(&h), 448.0), "{}", scrolled(&h));
    assert_eq!(h.selection(), Selection::new(1, 100), "the whole line");

    hold(&mut h, -100.0);
    for _ in 0..3 {
        tick(&mut h, Duration::from_millis(100));
    }
    assert!(close(scrolled(&h), 0.0), "{}", scrolled(&h));
    assert_eq!(h.selection(), Selection::new(1, 0));
}

#[test]
fn a_farther_pointer_scrolls_faster_and_the_pointer_inside_does_not_scroll() {
    let text: String = (0..100).map(|i| format!("para {i}\n\n")).collect();
    let distance = |y: f32| {
        let mut h = Harness::new(&text);
        h.pointer(
            PointerEventKind::Down,
            h.first_line_point(0),
            1,
            Modifiers::NONE,
        );
        h.pointer(
            PointerEventKind::Move,
            Point::new(100.0, y),
            0,
            Modifiers::NONE,
        );
        tick(&mut h, Duration::from_millis(100));
        h.view.scroll_y()
    };
    let near = distance(210.0);
    let far = distance(400.0);
    assert!(near > 0.0 && far > 3.0 * near, "{near} {far}");
    assert!(close(distance(100.0), 0.0));
}

#[test]
fn search_highlights_unfold_and_reveal_markers_through_the_view() {
    let mut h = Harness::new("a **bold** b\n");
    h.set_caret(0);
    assert_eq!(h.painted_texts(), ["a bold b"]);
    // The match sits inside the hidden markers' element: they show.
    h.view
        .set_search_highlights(vec![TextRange::new(4, 8)], Some(0));
    assert_eq!(h.painted_texts(), ["a **bold** b"]);
    h.view.clear_search_highlights();
    assert_eq!(h.painted_texts(), ["a bold b"]);

    // A current match inside a folded section asks for an unfold; other matches do not.
    h.view.set_folds(vec![TextRange::new(8, 12)], vec![]);
    h.events();
    h.view
        .set_search_highlights(vec![TextRange::new(0, 1), TextRange::new(9, 10)], Some(0));
    assert!(
        !h.events()
            .iter()
            .any(|event| matches!(event, EditorEvent::UnfoldRequested { .. }))
    );
    h.view
        .set_search_highlights(vec![TextRange::new(0, 1), TextRange::new(9, 10)], Some(1));
    assert!(h.events().contains(&EditorEvent::UnfoldRequested {
        range: TextRange::new(9, 10),
    }));
    // An index outside the matches is ignored.
    h.view
        .set_search_highlights(vec![TextRange::new(0, 1)], Some(7));
    assert!(h.events().is_empty());
}

#[test]
fn lines_of_the_editor_are_the_configured_line_height_tall() {
    let mut h = Harness::new("one\ntwo\n");
    h.set_caret(4);
    h.arrange();
    let caret = h.view.caret_rect().expect("caret in view");
    assert!(close(caret.height, LINE), "{caret:?}");
    assert!(close(caret.y, TOP + LINE), "{caret:?}");
    h.config(|config| config.line_height = 2.0);
    h.arrange();
    let caret = h.view.caret_rect().expect("caret in view");
    assert!(close(caret.height, 32.0), "{caret:?}");
    assert!(close(caret.y, TOP + 32.0), "{caret:?}");
}

#[test]
fn a_tiny_movement_does_not_start_the_text_drag() {
    let mut h = selected_hello();
    let at = press_on_hello(&mut h);
    let result = h.pointer(
        PointerEventKind::Move,
        Point::new(at.x + 1.0, at.y),
        0,
        Modifiers::NONE,
    );
    assert!(result.handled);
    assert_eq!(h.selection(), Selection::new(0, 5), "still just a press");
    assert_eq!(h.text(), "hello world\n");
}

#[test]
fn a_text_drag_outside_the_editor_has_no_drop_point() {
    let mut h = selected_hello();
    press_on_hello(&mut h);
    h.pointer(
        PointerEventKind::Move,
        Point::new(500.0, 100.0),
        0,
        Modifiers::NONE,
    );
    assert_eq!(h.requests.take_cursor(), Some(ssw_ui::input::Cursor::Arrow));
    let caret = h.paint().recorded().len();
    h.pointer(
        PointerEventKind::Move,
        h.first_line_point(11),
        0,
        Modifiers::NONE,
    );
    assert!(
        h.paint().recorded().len() > caret,
        "the drop caret is drawn inside"
    );
}

#[test]
fn a_text_drag_below_a_section_that_is_folded_away_has_no_drop_point() {
    let text = "hello\n\n# H\n\nbody\n";
    let mut h = Harness::new(text);
    h.view.set_folds(vec![TextRange::new(11, 17)], vec![7]);
    h.arrange();
    h.view.set_selection(Selection::new(0, 5));
    press_on_hello(&mut h);
    // Under the heading there is only the folded section.
    let below = Point::new(200.0, 195.0);
    h.pointer(PointerEventKind::Move, below, 0, Modifiers::NONE);
    assert_eq!(
        h.requests.take_cursor(),
        Some(ssw_ui::input::Cursor::NotAllowed)
    );
    h.pointer(PointerEventKind::Up, below, 0, Modifiers::NONE);
    assert_eq!(h.text(), text, "nothing was dropped there");
    assert_eq!(h.selection(), Selection::new(0, 5));
}

#[test]
fn a_text_drag_scrolls_with_the_edge_timer_and_follows_the_pointer() {
    let text: String = format!(
        "hello world\n\n{}",
        (0..100)
            .map(|i| format!("para {i}\n\n"))
            .collect::<String>()
    );
    let mut h = Harness::new(&text);
    h.view.set_selection(Selection::new(0, 5));
    press_on_hello(&mut h);
    h.pointer(
        PointerEventKind::Move,
        Point::new(100.0, 199.0),
        0,
        Modifiers::NONE,
    );
    tick(&mut h, Duration::from_millis(100));
    assert!(h.view.scroll_y() > 0.0, "the view scrolled under the drag");
}

#[test]
fn a_move_whose_source_vanished_changes_nothing() {
    let mut h = selected_hello();
    press_on_hello(&mut h);
    h.pointer(
        PointerEventKind::Move,
        h.first_line_point(11),
        0,
        Modifiers::NONE,
    );
    // The text goes away under the running drag.
    assert!(h.view.remove_range(TextRange::new(0, 12)));
    assert_eq!(h.text(), "");
    h.pointer(
        PointerEventKind::Up,
        h.first_line_point(0),
        0,
        Modifiers::CTRL,
    );
    assert_eq!(h.text(), "", "nothing was copied from the stale range");
}

#[test]
fn dragging_the_selection_to_an_earlier_place_moves_it_before() {
    let mut h = Harness::new("hello world\n");
    h.view.set_selection(Selection::new(6, 11));
    let press = h.first_line_point(8);
    h.pointer(PointerEventKind::Down, press, 1, Modifiers::NONE);
    let target = h.first_line_point(0);
    h.pointer(PointerEventKind::Move, target, 0, Modifiers::NONE);
    h.pointer(PointerEventKind::Up, target, 0, Modifiers::NONE);
    assert_eq!(h.text(), "worldhello \n");
    assert_eq!(
        h.selection(),
        Selection::new(0, 5),
        "the moved text is selected"
    );
    h.key(editor_common::KEY_Z, Modifiers::CTRL);
    assert_eq!(h.text(), "hello world\n", "one undo step");
}
