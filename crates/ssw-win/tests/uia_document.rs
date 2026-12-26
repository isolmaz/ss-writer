//! The Text pattern's document model: unit navigation over a snapshot of the text and of the
//! visual lines on screen. Pure logic, no UI Automation client involved.

use std::ops::Range;

use ssw_core::text::Buffer;
use ssw_win::uia::text_pattern::{Document, Unit};
use windows::Win32::UI::Accessibility::{
    TextUnit_Character, TextUnit_Document, TextUnit_Format, TextUnit_Line, TextUnit_Page,
    TextUnit_Paragraph, TextUnit_Word,
};

/// `text` with the visual lines `lines` on screen.
fn on_screen(text: &str, lines: &[Range<usize>]) -> Document {
    Document::new(Buffer::from_text(text), lines.to_vec())
}

/// `text` with nothing on screen.
fn off_screen(text: &str) -> Document {
    on_screen(text, &[])
}

#[test]
fn uia_document_keeps_every_offset_inside_the_text_and_on_a_character() {
    // 'a', 'é' (2 bytes), '😀' (4 bytes, 2 UTF-16 units), 'b'.
    let document = off_screen("a\u{e9}\u{1F600}b");
    assert_eq!(document.len(), 8);
    assert!(!document.is_empty());
    assert_eq!(document.clamp(1..7), 1..7);
    // An offset inside a char rounds down, one past the end is the end.
    assert_eq!(document.clamp(2..5), 1..3);
    assert_eq!(document.clamp(7..99), 7..8);
    assert_eq!(document.slice(1..7), "\u{e9}\u{1F600}");
    // A reversed range (end before start) is empty, not a panic.
    let (start, end) = (7, 1);
    assert_eq!(document.slice(Range { start, end }), "");
    // A limit counts UTF-16 units and never splits the pair of the emoji.
    assert_eq!(document.text_up_to(0..8, usize::MAX), "a\u{e9}\u{1F600}b");
    assert_eq!(document.text_up_to(0..8, 4), "a\u{e9}\u{1F600}");
    assert_eq!(document.text_up_to(0..8, 3), "a\u{e9}");
    assert_eq!(document.text_up_to(1..3, 0), "");
}

#[test]
fn uia_document_enclosing_units() {
    let document = on_screen("Hello, world.\nSecond line", &[0..8, 8..14, 14..21, 21..25]);
    let table = [
        (Unit::Character, 1..1, 1..2),
        // A range over several units shrinks to the one it starts in.
        (Unit::Character, 1..3, 1..2),
        (Unit::Line, 9..25, 8..14),
        (Unit::Word, 1..1, 0..5),
        (Unit::Word, 5..5, 5..7),
        // Punctuation is its own word: "world" ends where "." starts, and the "." word
        // takes the line break up to the next word.
        (Unit::Word, 7..7, 7..12),
        (Unit::Word, 12..12, 12..14),
        (Unit::Paragraph, 3..3, 0..14),
        (Unit::Paragraph, 20..20, 14..25),
        (Unit::Document, 3..4, 0..25),
        (Unit::Line, 3..3, 0..8),
        // A soft line break belongs to the line after it.
        (Unit::Line, 8..8, 8..14),
        // The end of the text belongs to the last unit.
        (Unit::Line, 25..25, 21..25),
        (Unit::Word, 25..25, 21..25),
        (Unit::Character, 25..25, 24..25),
    ];
    for (unit, range, expected) in table {
        assert_eq!(
            document.enclosing(unit, range.clone()),
            expected,
            "{unit:?} {range:?}"
        );
    }
    // The empty document has one empty unit.
    let empty = off_screen("");
    assert!(empty.is_empty());
    for unit in [Unit::Character, Unit::Word, Unit::Line, Unit::Document] {
        assert_eq!(empty.enclosing(unit, 0..0), 0..0, "{unit:?}");
        assert_eq!(empty.step(unit, 0, 3), (0, 0), "{unit:?}");
    }
}

#[test]
fn uia_a_character_is_what_the_caret_steps_over() {
    // An 'e' with a combining accent, and an emoji with a skin tone.
    let document = off_screen("e\u{301}\u{1F44D}\u{1F3FD}x");
    assert_eq!(document.enclosing(Unit::Character, 0..0), 0..3);
    assert_eq!(document.enclosing(Unit::Character, 1..1), 0..3);
    assert_eq!(document.moved(Unit::Character, 0..3, 1), (3..11, 1));
    assert_eq!(document.step(Unit::Character, 11, -1), (3, -1));
}

#[test]
fn uia_the_empty_line_after_the_last_break_is_a_unit_of_its_own() {
    let text = "\u{e9}b\ncd\n";
    for document in [off_screen(text), on_screen(text, &[0..4, 4..7])] {
        for unit in [Unit::Line, Unit::Paragraph] {
            assert_eq!(document.enclosing(unit, 5..5), 4..7, "{unit:?}");
            assert_eq!(document.enclosing(unit, 7..7), 7..7, "{unit:?}");
            assert_eq!(document.step(unit, 7, -1), (4, -1), "{unit:?}");
            assert_eq!(document.moved(unit, 4..7, 5), (7..7, 1), "{unit:?}");
        }
    }
}

#[test]
fn uia_document_moves_ranges_by_units() {
    let document = off_screen("ab cd\nef");
    let table = [
        // The unit further on, whatever part of which units the range covered.
        (Unit::Character, 1..2, 2, (3..4, 2)),
        (Unit::Word, 1..5, 1, (3..6, 1)),
        (Unit::Word, 4..5, -1, (0..3, -1)),
        // No count: the unit the range starts in.
        (Unit::Word, 4..5, 0, (3..6, 0)),
        // Only as far as there are units: the last one is not left again and again.
        (Unit::Character, 6..7, 9, (7..8, 1)),
        (Unit::Character, 7..8, 1, (7..8, 0)),
        (Unit::Word, 4..5, i32::MIN, (0..3, -1)),
        // An insertion point stays one, also at the end of the text.
        (Unit::Character, 1..1, 2, (3..3, 2)),
        (Unit::Word, 4..4, -1, (3..3, -1)),
        (Unit::Character, 7..7, 9, (8..8, 1)),
        (Unit::Character, 8..8, 1, (8..8, 0)),
    ];
    for (unit, range, count, expected) in table {
        assert_eq!(
            document.moved(unit, range.clone(), count),
            expected,
            "{unit:?} {range:?} {count}"
        );
    }
}

#[test]
fn uia_document_steps_by_units() {
    let document = off_screen("ab cd\nef");
    assert_eq!(document.step(Unit::Character, 0, 3), (3, 3));
    assert_eq!(document.step(Unit::Character, 3, -2), (1, -2));
    assert_eq!(document.step(Unit::Character, 6, 10), (8, 2));
    assert_eq!(document.step(Unit::Character, 2, -10), (0, -2));
    assert_eq!(document.step(Unit::Word, 0, 1), (3, 1));
    assert_eq!(document.step(Unit::Word, 0, 2), (6, 2));
    assert_eq!(document.step(Unit::Paragraph, 0, 1), (6, 1));
    assert_eq!(document.step(Unit::Paragraph, 8, -1), (6, -1));
    assert_eq!(document.step(Unit::Document, 0, 1), (8, 1));
    assert_eq!(document.step(Unit::Line, 0, 9), (8, 2));
    assert_eq!(document.step(Unit::Character, 2, 0), (2, 0));
}

#[test]
fn uia_text_around_the_screen_is_read_by_its_source_lines() {
    // Two source lines of ten characters; the screen shows the middle of them in lines of
    // four and a folded part between the two is not shown.
    let document = on_screen("abcdefghi\njklmnopqrs", &[4..8, 12..16]);
    let lines: Vec<Range<usize>> = [0, 5, 8, 10, 13, 17]
        .into_iter()
        .map(|at| document.enclosing(Unit::Line, at..at))
        .collect();
    assert_eq!(lines, [0..4, 4..8, 8..10, 10..12, 12..16, 16..20]);
    // Every line is reached once, forward and backward.
    assert_eq!(document.moved(Unit::Line, 0..1, 5), (16..20, 5));
    assert_eq!(document.moved(Unit::Line, 16..17, -5), (0..4, -5));
}

#[test]
fn uia_the_visible_text_joins_the_lines_that_follow_each_other() {
    let document = on_screen("ab\ncd\nhidden\nef", &[0..3, 3..6, 13..15]);
    assert_eq!(document.visible(), [0..6, 13..15]);
    assert!(off_screen("nothing on screen").visible().is_empty());
}

#[test]
fn uia_unit_mapping() {
    assert_eq!(Unit::from_uia(TextUnit_Character), Unit::Character);
    assert_eq!(Unit::from_uia(TextUnit_Word), Unit::Word);
    assert_eq!(Unit::from_uia(TextUnit_Line), Unit::Line);
    assert_eq!(Unit::from_uia(TextUnit_Paragraph), Unit::Paragraph);
    // Pages and formats have no meaning for the editor: they are the whole document.
    assert_eq!(Unit::from_uia(TextUnit_Page), Unit::Document);
    assert_eq!(Unit::from_uia(TextUnit_Format), Unit::Document);
    assert_eq!(Unit::from_uia(TextUnit_Document), Unit::Document);
}
