//! What a screen reader asks the view for: the visual lines on screen, the rectangles of a range
//! and scrolling to a range without moving the caret.

mod editor_common;

use std::ops::Range;

use editor_common::{ADVANCE, COLUMN_LEFT, Harness, LINE, TOP, VIEWPORT, close};
use ssw_core::edit::Selection;
use ssw_core::text::TextRange;
use ssw_ui::editor::blocks_media;
use ssw_ui::geometry::Rect;

/// `count` words of nine letters: four of them fill a line of 40 bytes.
fn words(count: usize) -> String {
    format!("{}\n", "aaaaaaaaa ".repeat(count).trim_end())
}

#[track_caller]
fn assert_rect(rect: Rect, x: f32, y: f32, width: f32) {
    assert!(
        close(rect.x, x) && close(rect.y, y) && close(rect.width, width),
        "{rect:?} is not at ({x}, {y}) with the width {width}"
    );
}

#[test]
fn a_wrapped_paragraph_has_one_range_and_one_rectangle_per_visual_line() {
    let mut h = Harness::new(&format!("{}\nend\n", words(6)));
    h.set_caret(61);
    h.arrange();
    assert_eq!(h.view.visual_lines(), [0..40, 40..60, 60..61, 61..65]);

    // From the second word of the first line to the first word of the second one.
    let rects = h.view.range_rects(10..49);
    assert_eq!(rects.len(), 2, "{rects:?}");
    assert_rect(rects[0], COLUMN_LEFT + 10.0 * ADVANCE, TOP, 30.0 * ADVANCE);
    assert_rect(rects[1], COLUMN_LEFT, TOP + LINE, 9.0 * ADVANCE);
    assert!(h.view.range_rects(10..10).is_empty(), "nothing is covered");
}

#[test]
fn hidden_marks_belong_to_the_line_they_are_in_and_have_no_rectangle() {
    let mut h = Harness::new("**bold** text\n\n# Title\n\nlast\n");
    h.set_caret(26);
    h.arrange();
    assert_eq!(
        h.view.visual_lines(),
        [0..14, 14..15, 15..23, 23..24, 24..29]
    );
    assert!(h.view.range_rects(0..2).is_empty());
    let bold = h.view.range_rects(0..8);
    assert_eq!(bold.len(), 1, "{bold:?}");
    assert_rect(bold[0], COLUMN_LEFT, TOP, 4.0 * ADVANCE);

    // The hidden fences of a code block belong to its first and its last line.
    let mut h = Harness::new("x\n\n```\nab\ncd\n```\n");
    blocks_media::register(h.view.registry_mut());
    h.set_caret(0);
    h.arrange();
    assert_eq!(h.view.visual_lines(), [0..2, 2..3, 3..10, 10..17]);
}

#[test]
fn a_folded_section_has_neither_lines_nor_rectangles() {
    let mut h = Harness::new("intro\n\n# H\n\nbody\n\n# Next\n\nend\n");
    h.view.set_folds(vec![TextRange::new(11, 18)], vec![7]);
    h.arrange();
    assert_eq!(
        h.view.visual_lines(),
        [0..6, 6..7, 7..11, 18..25, 25..26, 26..30]
    );
    assert!(h.view.range_rects(12..16).is_empty());
    // A range over the fold covers what is left of it on screen.
    assert_eq!(h.view.range_rects(8..24).len(), 2);
}

#[test]
fn only_the_lines_in_the_viewport_count() {
    // Twenty lines of one paragraph, scrolled to the sixth.
    let mut h = Harness::new(&words(80));
    h.view.set_scroll_y(TOP + 5.0 * LINE);
    h.arrange();
    let expected: Vec<Range<usize>> = (5..13).map(|line| line * 40..(line + 1) * 40).collect();
    assert_eq!(h.view.visual_lines(), expected);
    let rects = h.view.range_rects(0..799);
    assert_eq!(rects.len(), expected.len(), "{rects:?}");
    assert_rect(rects[0], COLUMN_LEFT, 0.0, 40.0 * ADVANCE);
    let last = rects[rects.len() - 1];
    assert!(
        close(last.bottom(), VIEWPORT.height),
        "cut at the edge: {last:?}"
    );
}

#[test]
fn lines_and_rectangles_wait_for_the_layout_of_an_edited_document() {
    let mut h = Harness::new("one\n");
    assert_eq!(h.view.visual_lines(), [Range { start: 0, end: 4 }]);
    h.type_text("x");
    assert!(h.view.visual_lines().is_empty());
    assert!(h.view.range_rects(0..3).is_empty());
    h.arrange();
    assert_eq!(h.view.visual_lines(), [Range { start: 0, end: 5 }]);
    assert_eq!(h.view.range_rects(0..99).len(), 1);
}

#[test]
fn scrolling_to_a_range_puts_its_line_at_an_edge_and_leaves_the_caret() {
    let text: String = (0..40).map(|n| format!("line {n:02}\n\n")).collect();
    let mut h = Harness::new(&text);
    h.set_caret(3);
    let line = |n: usize| 9 * n..9 * n + 7;

    h.view.scroll_to(line(20), true);
    h.arrange();
    let top = h.view.rect_at(line(20).start).expect("on screen");
    assert!(close(top.y, 0.0), "{top:?}");

    h.view.scroll_to(line(10).start..line(30).end, false);
    h.arrange();
    let bottom = h.view.rect_at(line(30).end).expect("on screen");
    assert!(close(bottom.bottom(), VIEWPORT.height), "{bottom:?}");
    assert_eq!(h.selection(), Selection::caret(3));

    // A folded line is nowhere to scroll to.
    h.view.set_folds(vec![TextRange::new(9, 18)], vec![0]);
    h.arrange();
    let before = h.view.scroll_y();
    h.view.scroll_to(line(1), true);
    h.arrange();
    assert_eq!(h.view.scroll_y(), before);
}
