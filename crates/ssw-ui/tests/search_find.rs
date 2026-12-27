//! The find bar (spec §7): find as you type, navigation, the option toggles, the invalid-regex
//! state, replace and replace all (one undo step, `$1` captures), layout, access tree.

mod search_common;

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use search_common::{Host, child_names, clipboard, localizer, node_named};
use ssw_core::document::Document;
use ssw_core::edit::{Edit, Selection, Transaction};
use ssw_core::text::TextRange;
use ssw_ui::access::{AccessAction, Role, ToggleState};
use ssw_ui::canvas::DrawOp;
use ssw_ui::geometry::{Color, Point, Rect, Size};
use ssw_ui::input::{Event, FocusEvent, KeyEvent, Modifiers, PointerEventKind, vk};
use ssw_ui::shell::find::{CHIP_SIZE, FindBar, FindEvent, SharedDocument, ToggleChip};
use ssw_ui::theme::{SystemColors, Theme};
use ssw_ui::widget::{Invalidation, Widget};
use ssw_ui::widgets::Control;
use ssw_ui::widgets::anim::Motion;

const WINDOW: Rect = Rect::new(0.0, 0.0, 800.0, 600.0);

fn open_bar(doc: &SharedDocument, replace: bool) -> (Host, FindBar) {
    let mut host = Host::new();
    let mut bar =
        FindBar::new(Rc::clone(doc), localizer(), &clipboard()).with_motion(Motion::reduced());
    bar.open(replace);
    host.layout(&mut bar, WINDOW);
    let focus = bar.take_focus_request().expect("opening asks for focus");
    host.focus_on(focus);
    (host, bar)
}

fn setup(text: &str) -> (Host, FindBar, SharedDocument) {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new(text)));
    let (host, bar) = open_bar(&doc, false);
    (host, bar, doc)
}

fn selection(doc: &SharedDocument) -> (usize, usize) {
    let selection = doc.borrow().primary_selection();
    (selection.start(), selection.end())
}

fn range(start: usize, end: usize) -> TextRange {
    TextRange::new(start, end)
}

/// Clicks the control called `name` (a node of the bar's access tree).
fn click_named(host: &mut Host, bar: &mut FindBar, name: &str) {
    let tree = host.tree(bar);
    let at = node_named(&tree, name).bounds.center();
    host.click(bar, at);
}

#[test]
fn typing_selects_the_first_match_at_the_caret_and_counts_the_matches() {
    let (mut host, mut bar, doc) = setup("one two one two one");
    host.text(&mut bar, "one");
    assert_eq!(bar.matches(), &[range(0, 3), range(8, 11), range(16, 19)]);
    assert_eq!(bar.counter_text(), "1/3");
    assert_eq!(bar.current_match(), Some(range(0, 3)));
    assert_eq!(selection(&doc), (0, 3));
    assert_eq!(bar.take_events(), vec![FindEvent::Reveal(range(0, 3))]);
    // Typing on extends the match under the selection instead of jumping on.
    host.text(&mut bar, " two");
    assert_eq!(bar.matches(), &[range(0, 7), range(8, 15)]);
    assert_eq!(selection(&doc), (0, 7));
    assert_eq!(bar.counter_text(), "1/2");
}

#[test]
fn enter_and_f3_go_forward_shift_enter_and_shift_f3_go_back_and_both_wrap() {
    let (mut host, mut bar, doc) = setup("one two one two one");
    host.text(&mut bar, "one");
    host.key(&mut bar, vk::RETURN);
    assert_eq!(selection(&doc), (8, 11));
    assert_eq!(bar.counter_text(), "2/3");
    host.key(&mut bar, vk::F3);
    assert_eq!(selection(&doc), (16, 19));
    assert_eq!(bar.counter_text(), "3/3");
    host.key(&mut bar, vk::F3);
    assert_eq!(selection(&doc), (0, 3));
    host.key_with(&mut bar, vk::F3, Modifiers::SHIFT);
    assert_eq!(selection(&doc), (16, 19));
    assert_eq!(bar.counter_text(), "3/3");
    host.key_with(&mut bar, vk::RETURN, Modifiers::SHIFT);
    assert_eq!(selection(&doc), (8, 11));
    assert_eq!(bar.counter_text(), "2/3");
    // The buttons do the same.
    click_named(&mut host, &mut bar, "Next match");
    assert_eq!(selection(&doc), (16, 19));
    click_named(&mut host, &mut bar, "Previous match");
    assert_eq!(selection(&doc), (8, 11));
    // The host drives the same navigation without the keyboard.
    assert!(bar.find_next());
    assert_eq!(selection(&doc), (16, 19));
    assert!(bar.find_previous());
    assert_eq!(selection(&doc), (8, 11));
}

#[test]
fn next_continues_after_a_caret_moved_by_the_user() {
    let (mut host, mut bar, doc) = setup("aa bb aa bb aa");
    host.text(&mut bar, "aa");
    doc.borrow_mut().set_selections(Selection::caret(7), &[]);
    assert!(bar.find_next());
    assert_eq!(selection(&doc), (12, 14));
    doc.borrow_mut().set_selections(Selection::caret(7), &[]);
    assert!(bar.find_previous());
    assert_eq!(selection(&doc), (6, 8));
}

#[test]
fn the_toggles_narrow_the_search() {
    let (mut host, mut bar, _doc) = setup("Foo foo FOO cat concat cat");
    host.text(&mut bar, "foo");
    assert_eq!(bar.matches().len(), 3);
    let tree = host.tree(&bar);
    let case = node_named(&tree, "Match case");
    assert_eq!(case.role, Role::ToggleButton);
    assert_eq!(case.state.toggle, Some(ToggleState::Off));
    click_named(&mut host, &mut bar, "Match case");
    assert!(bar.query().match_case);
    assert_eq!(bar.matches(), &[range(4, 7)]);
    let tree = host.tree(&bar);
    assert_eq!(
        node_named(&tree, "Match case").state.toggle,
        Some(ToggleState::On)
    );
    bar.set_pattern("cat");
    assert_eq!(
        bar.matches(),
        &[range(12, 15), range(19, 22), range(23, 26)]
    );
    click_named(&mut host, &mut bar, "Whole word");
    assert!(bar.query().whole_word);
    assert_eq!(bar.matches(), &[range(12, 15), range(23, 26)]);
    click_named(&mut host, &mut bar, "Whole word");
    click_named(&mut host, &mut bar, "Regular expression");
    assert!(bar.query().regex);
    bar.set_pattern("c.t");
    assert_eq!(bar.matches().len(), 3);
    assert_eq!(bar.counter_text(), "1/3");
}

#[test]
fn an_invalid_regex_is_shown_as_an_error_not_as_no_results() {
    let (mut host, mut bar, _doc) = setup("a(b");
    click_named(&mut host, &mut bar, "Regular expression");
    // Clicking a toggle moves focus to it; typing goes back to the find box.
    host.focus_on(bar.find_box().id());
    host.text(&mut bar, "(");
    assert!(bar.error().is_some());
    assert!(bar.matches().is_empty());
    assert_eq!(bar.counter_text(), "Invalid regular expression");
    let error = host.theme.tokens.error;
    let canvas = host.paint(&bar);
    assert!(
        canvas
            .ops()
            .any(|op| matches!(op, DrawOp::StrokeRoundedRect { color, .. } if *color == error)),
        "the find box is outlined in the error color"
    );
    let tree = host.tree(&bar);
    assert_eq!(
        node_named(&tree, "Find").description,
        bar.error().expect("an error").to_owned()
    );
    // Fixing the pattern clears the state.
    host.key(&mut bar, vk::BACK);
    assert!(bar.error().is_none());
    assert_eq!(bar.counter_text(), "");
    host.text(&mut bar, r"\(");
    assert_eq!(bar.matches(), &[range(1, 2)]);
}

#[test]
fn no_matches_say_so_and_nothing_navigates_or_replaces() {
    let (mut host, mut bar, doc) = setup("alpha beta");
    assert_eq!(bar.counter_text(), "");
    host.text(&mut bar, "zzz");
    assert_eq!(bar.counter_text(), "No results");
    assert_eq!(bar.current_index(), None);
    assert!(!bar.find_next());
    assert!(!bar.find_previous());
    assert!(!bar.replace_current());
    assert_eq!(bar.replace_all(), 0);
    assert_eq!(doc.borrow().text(), "alpha beta");
    assert!(!doc.borrow().can_undo());
}

#[test]
fn replace_replaces_the_current_match_and_selects_the_next_replace_all_does_the_rest() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("foo foo foo foo")));
    let (mut host, mut bar) = open_bar(&doc, true);
    assert!(bar.is_replace_open());
    host.text(&mut bar, "foo");
    let replace_id = bar.replace_box().id();
    host.focus_on(replace_id);
    host.text(&mut bar, "bar");
    assert_eq!(bar.replace_box().text(), "bar");
    bar.take_events();
    click_named(&mut host, &mut bar, "Replace");
    assert_eq!(doc.borrow().text(), "bar foo foo foo");
    assert_eq!(selection(&doc), (4, 7));
    assert_eq!(bar.counter_text(), "1/3");
    assert_eq!(
        bar.take_events(),
        vec![
            FindEvent::Replaced { count: 1 },
            FindEvent::Reveal(range(4, 7))
        ]
    );
    click_named(&mut host, &mut bar, "Replace all");
    assert_eq!(doc.borrow().text(), "bar bar bar bar");
    assert_eq!(bar.take_events(), vec![FindEvent::Replaced { count: 3 }]);
    assert!(bar.matches().is_empty());
    // Replace all was one undo step; the single replace is another.
    assert!(doc.borrow_mut().undo().expect("undo"));
    assert_eq!(doc.borrow().text(), "bar foo foo foo");
    assert!(doc.borrow_mut().undo().expect("undo"));
    assert_eq!(doc.borrow().text(), "foo foo foo foo");
}

#[test]
fn enter_in_the_replace_box_replaces_and_ctrl_enter_replaces_all() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("a a a")));
    let (mut host, mut bar) = open_bar(&doc, true);
    host.text(&mut bar, "a");
    let replace_id = bar.replace_box().id();
    host.focus_on(replace_id);
    host.text(&mut bar, "b");
    host.key(&mut bar, vk::RETURN);
    assert_eq!(doc.borrow().text(), "b a a");
    host.key_with(&mut bar, vk::RETURN, Modifiers::CTRL);
    assert_eq!(doc.borrow().text(), "b b b");
}

#[test]
fn regex_replace_all_expands_capture_groups_in_one_undo_step() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("John Smith, Jane Doe")));
    let (mut host, mut bar) = open_bar(&doc, true);
    click_named(&mut host, &mut bar, "Regular expression");
    host.focus_on(bar.find_box().id());
    host.text(&mut bar, r"(\w+) (\w+)");
    let replace_id = bar.replace_box().id();
    host.focus_on(replace_id);
    host.text(&mut bar, "$2 $1");
    host.key_with(&mut bar, vk::RETURN, Modifiers::CTRL);
    assert_eq!(doc.borrow().text(), "Smith John, Doe Jane");
    assert!(
        bar.take_events()
            .contains(&FindEvent::Replaced { count: 2 })
    );
    assert!(doc.borrow_mut().undo().expect("undo"));
    assert_eq!(doc.borrow().text(), "John Smith, Jane Doe");
    assert!(!doc.borrow().can_undo());
}

#[test]
fn a_dollar_is_literal_outside_regex_mode() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("price price")));
    let (mut host, mut bar) = open_bar(&doc, true);
    host.text(&mut bar, "price");
    bar.set_replacement("$1");
    assert_eq!(bar.replace_all(), 2);
    assert_eq!(doc.borrow().text(), "$1 $1");
}

#[test]
fn tab_and_shift_tab_move_between_the_find_and_the_replace_box() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("foo")));
    let (mut host, mut bar) = open_bar(&doc, true);
    let (find_id, replace_id) = (bar.find_box().id(), bar.replace_box().id());
    host.text(&mut bar, "foo");
    assert!(host.key(&mut bar, vk::TAB).handled);
    assert!(host.focus.is_focused(replace_id));
    host.text(&mut bar, "bar");
    assert_eq!(
        (bar.find_box().text(), bar.replace_box().text()),
        ("foo", "bar")
    );
    // The box entered is selected: typing replaces what it held.
    assert!(host.key_with(&mut bar, vk::TAB, Modifiers::SHIFT).handled);
    assert!(host.focus.is_focused(find_id));
    assert_eq!(bar.find_box().selection(), 0..3);
    host.text(&mut bar, "o");
    assert_eq!(bar.find_box().text(), "o");
    assert!(host.key(&mut bar, vk::TAB).handled);
    assert!(host.focus.is_focused(replace_id));
    assert_eq!(bar.replace_box().selection(), 0..3);
}

#[test]
fn tab_reaches_every_control_of_the_bar_and_stays_in_it() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("text")));
    let (mut host, mut bar) = open_bar(&doc, true);
    let focused_name = |host: &Host, bar: &FindBar| {
        let id = host.focus.focused().expect("focus");
        host.tree(bar).node(id).expect("node").name.clone()
    };
    let order = [
        "Replace with",
        "Match case",
        "Whole word",
        "Regular expression",
        "Previous match",
        "Next match",
        "Replace",
        "Replace all",
        "Close",
        "Toggle replace",
        "Find",
    ];
    for name in order {
        assert!(host.key(&mut bar, vk::TAB).handled);
        assert_eq!(focused_name(&host, &bar), name);
    }
    for name in order.iter().rev().skip(1) {
        assert!(host.key_with(&mut bar, vk::TAB, Modifiers::SHIFT).handled);
        assert_eq!(focused_name(&host, &bar), *name);
    }
    // Without the replace row its controls are skipped.
    let (mut host, mut bar, _doc) = setup("text");
    host.key(&mut bar, vk::TAB);
    assert_eq!(focused_name(&host, &bar), "Match case");
    // Tab with another modifier, or while the editor has the keyboard, is not the bar's.
    assert!(!host.key_with(&mut bar, vk::TAB, Modifiers::CTRL).handled);
    host.focus.blur();
    assert!(!host.key(&mut bar, vk::TAB).handled);
    assert_eq!(host.focus.focused(), None);
}

#[test]
fn a_narrow_editor_gives_the_find_box_a_row_of_its_own() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("one two one")));
    let (mut host, mut bar) = open_bar(&doc, true);
    // What is left of the editor between two open panes.
    host.layout(&mut bar, Rect::new(0.0, 0.0, 320.0, 400.0));
    assert_eq!(bar.panel().height, 120.0);
    assert!(bar.find_box().bounds().width > 200.0);
    let tree = host.tree(&bar);
    let root = tree.root().expect("root").id;
    let bounds: Vec<Rect> = tree.children(root).map(|node| node.bounds).collect();
    for (index, one) in bounds.iter().enumerate() {
        assert!(bar.panel().intersect(*one) == Some(*one), "inside: {one:?}");
        for other in &bounds[index + 1..] {
            assert!(!one.intersects(*other), "{one:?} covers {other:?}");
        }
    }
    host.layout(&mut bar, WINDOW);
    assert_eq!(bar.panel().height, 80.0);
}

#[test]
fn a_long_counter_text_stays_clear_of_the_buttons() {
    let (mut host, mut bar, _doc) = setup("one two one");
    let widths = |host: &mut Host, bar: &mut FindBar| {
        host.layout(bar, WINDOW);
        let tree = host.tree(bar);
        let counter = node_named(&tree, &bar.counter_text()).bounds;
        let previous = node_named(&tree, "Previous match").bounds;
        assert!(counter.right() <= previous.x);
        // The text is clipped to its place.
        assert!(
            host.paint(bar)
                .ops()
                .any(|op| matches!(op, DrawOp::PushClipRect(clip) if *clip == counter))
        );
        (counter.width, bar.find_box().bounds().width)
    };
    bar.set_pattern("one");
    let (counter, find) = widths(&mut host, &mut bar);
    assert_eq!((counter, find), (72.0, 224.0));
    bar.set_options(false, false, true);
    bar.set_pattern("(");
    let (counter, find) = widths(&mut host, &mut bar);
    assert_eq!((counter, find), (196.0, 100.0));
}

#[test]
fn next_steps_past_empty_matches() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("a\nb\nc")));
    let (_host, mut bar) = open_bar(&doc, false);
    bar.set_options(false, false, true);
    bar.set_pattern("(?m)^");
    assert_eq!(bar.current_match(), Some(range(0, 0)));
    let mut starts = Vec::new();
    for _ in 0..3 {
        assert!(bar.find_next());
        starts.push(bar.current_match().expect("match").start);
    }
    assert_eq!(starts, vec![2, 4, 0]);
}

#[test]
fn opening_the_replace_row_of_an_open_bar_keeps_the_pattern() {
    let (mut host, mut bar, doc) = setup("a 12 b 345");
    bar.set_options(false, false, true);
    bar.set_pattern(r"\d+");
    assert_eq!(bar.current_match(), Some(range(2, 4)));
    // The selection is the match the bar found, not a text to look for.
    bar.open(true);
    host.layout(&mut bar, WINDOW);
    assert_eq!(bar.find_box().text(), r"\d+");
    assert_eq!(bar.counter_text(), "1/2");
    // A selection of the user still is one.
    doc.borrow_mut().set_selections(Selection::new(0, 1), &[]);
    bar.open(false);
    assert_eq!(bar.find_box().text(), "a");
}

#[test]
fn hovered_chips_are_readable_in_high_contrast() {
    let (mut host, mut bar, _doc) = setup("text");
    host.theme = Theme::high_contrast(SystemColors {
        window: Color::BLACK,
        window_text: Color::WHITE,
        gray_text: Color::from_rgb_u32(0x3FF23F),
        highlight: Color::from_rgb_u32(0x1AEBFF),
        highlight_text: Color::from_rgb_u32(0x101010),
        button_face: Color::BLACK,
        button_text: Color::WHITE,
        hotlight: Color::from_rgb_u32(0xFFFF00),
    });
    let chip_color = |host: &Host, bar: &FindBar| {
        host.paint(bar).ops().find_map(|op| match op {
            DrawOp::Text { text, color, .. } if text == "Aa" => Some(*color),
            _ => None,
        })
    };
    assert_eq!(chip_color(&host, &bar), Some(host.theme.tokens.text));
    let at = node_named(&host.tree(&bar), "Match case").bounds.center();
    host.pointer(&mut bar, PointerEventKind::Move, at);
    assert_eq!(chip_color(&host, &bar), Some(host.theme.tokens.hover_text));
}

#[test]
fn escape_closes_the_bar_and_hands_focus_back() {
    let (mut host, mut bar, _doc) = setup("text");
    assert!(host.key(&mut bar, vk::ESCAPE).handled);
    assert!(!bar.is_visible());
    assert_eq!(bar.take_events(), vec![FindEvent::Closed]);
    // Closing a hidden bar again reports nothing.
    bar.close();
    assert!(bar.take_events().is_empty());
    host.layout(&mut bar, WINDOW);
    assert!(host.focus.tab_order().is_empty());
    assert_eq!(host.focus.focused(), None);
    assert!(host.paint(&bar).recorded().is_empty());
    let tree = host.tree(&bar);
    let root = tree.root().expect("root");
    assert!(root.state.offscreen);
    assert!(root.children.is_empty());
    // A hidden bar ignores input.
    assert!(!host.key(&mut bar, vk::F3).handled);
    assert!(!host.text(&mut bar, "x").handled);
    assert!(!bar.find_next());
}

#[test]
fn keys_outside_the_bar_are_not_taken() {
    let (mut host, mut bar, _doc) = setup("text");
    host.focus.blur();
    assert!(!host.key(&mut bar, vk::ESCAPE).handled);
    assert!(bar.is_visible());
    assert!(!host.key(&mut bar, vk::F3).handled);
}

#[test]
fn the_close_button_and_clicks_on_the_panel_behave() {
    let (mut host, mut bar, _doc) = setup("text");
    let panel = bar.panel();
    let inside = Point::new(panel.x + 1.0, panel.y + 1.0);
    assert!(host.click(&mut bar, inside).handled);
    assert!(!host.click(&mut bar, Point::new(10.0, 10.0)).handled);
    click_named(&mut host, &mut bar, "Close");
    assert!(!bar.is_visible());
    assert_eq!(bar.take_events(), vec![FindEvent::Closed]);
}

#[test]
fn the_bar_floats_at_the_top_right_and_grows_a_replace_row() {
    let (mut host, mut bar, _doc) = setup("text");
    assert_eq!(
        bar.panel(),
        Rect::new(800.0 - 12.0 - 520.0, 12.0, 520.0, 40.0)
    );
    let texts_find = host.paint(&bar);
    let texts = texts_find.texts();
    assert!(texts.contains(&"Aa") && texts.contains(&"ab") && texts.contains(&".*"));
    assert!(!texts.contains(&"Replace all"));
    // Ctrl+H adds the second row.
    bar.open(true);
    host.layout(&mut bar, WINDOW);
    assert_eq!(
        bar.panel(),
        Rect::new(800.0 - 12.0 - 520.0, 12.0, 520.0, 80.0)
    );
    let canvas = host.paint(&bar);
    let texts = canvas.texts();
    assert!(texts.contains(&"Replace") && texts.contains(&"Replace all"));
    // A narrow editor shrinks the bar.
    host.layout(&mut bar, Rect::new(0.0, 0.0, 300.0, 400.0));
    assert_eq!(bar.panel().width, 276.0);
    assert_eq!(bar.panel().right(), 288.0);
}

#[test]
fn the_access_tree_names_every_control_and_the_counter() {
    let (mut host, mut bar, _doc) = setup("one two one");
    let tree = host.tree(&bar);
    let root = tree.root().expect("root").clone();
    assert_eq!(root.role, Role::Group);
    assert_eq!(root.name, "Find and replace");
    assert_eq!(
        child_names(&tree, root.id),
        [
            "Toggle replace",
            "Find",
            "Match case",
            "Whole word",
            "Regular expression",
            "",
            "Previous match",
            "Next match",
            "Close"
        ]
    );
    host.text(&mut bar, "one");
    let tree = host.tree(&bar);
    let find = node_named(&tree, "Find");
    assert_eq!(find.role, Role::Edit);
    assert_eq!(find.value.as_deref(), Some("one"));
    assert!(find.state.focused);
    let counter = tree
        .children(root.id)
        .find(|node| node.role == Role::Text)
        .expect("counter");
    assert_eq!(counter.name, "1/2");
    assert_eq!(node_named(&tree, "Next match").role, Role::Button);
    // With the replace row open, its controls join the tree.
    bar.open(true);
    host.layout(&mut bar, WINDOW);
    let tree = host.tree(&bar);
    let names = child_names(&tree, root.id);
    assert_eq!(
        &names[names.len() - 3..],
        ["Replace with", "Replace", "Replace all"]
    );
    assert_eq!(
        node_named(&tree, "Toggle replace").state.toggle,
        Some(ToggleState::On)
    );
}

#[test]
fn assistive_technology_can_toggle_and_focus_the_controls() {
    let (mut host, mut bar, _doc) = setup("Aa aa");
    host.text(&mut bar, "aa");
    assert_eq!(bar.matches().len(), 2);
    let tree = host.tree(&bar);
    let case_id = node_named(&tree, "Match case").id;
    let next_id = node_named(&tree, "Next match").id;
    assert!(bar.owns(case_id) && bar.owns(bar.id()));
    assert!(!bar.owns(ssw_ui::widget::WidgetId::allocate()));
    let mut cx = host.cx(bar.id());
    assert!(bar.perform_child(&mut cx, case_id, &AccessAction::Toggle));
    assert!(bar.query().match_case);
    assert_eq!(bar.matches(), &[range(3, 5)]);
    assert!(bar.perform_child(&mut cx, next_id, &AccessAction::Invoke));
    assert!(!bar.perform_child(&mut cx, next_id, &AccessAction::Toggle));
    assert!(!bar.perform_child(
        &mut cx,
        ssw_ui::widget::WidgetId::allocate(),
        &AccessAction::Invoke
    ));
    // Setting the value of the find box through the tree searches again.
    let find_id = node_named(&host.tree(&bar), "Find").id;
    let mut cx = host.cx(bar.id());
    assert!(bar.perform_child(&mut cx, find_id, &AccessAction::SetValue("Aa".into())));
    assert_eq!(bar.matches(), &[range(0, 2)]);
    // A hidden bar refuses.
    bar.close();
    let mut cx = host.cx(bar.id());
    assert!(!bar.perform_child(&mut cx, find_id, &AccessAction::Focus));
}

#[test]
fn matches_follow_edits_made_elsewhere() {
    let (mut host, mut bar, doc) = setup("one");
    host.text(&mut bar, "one");
    assert_eq!(bar.matches().len(), 1);
    let before = doc.borrow().primary_selection();
    doc.borrow_mut()
        .apply(Transaction::single(
            Edit::insert(0, "one "),
            before,
            Selection::caret(4),
        ))
        .expect("edit");
    bar.refresh();
    assert_eq!(bar.matches(), &[range(0, 3), range(4, 7)]);
    assert_eq!(bar.counter_text(), "2/2");
    // Moving the caret only moves the counter.
    doc.borrow_mut().set_selections(Selection::caret(0), &[]);
    bar.refresh();
    assert_eq!(bar.counter_text(), "1/2");
    // Another document can be searched.
    let other: SharedDocument = Rc::new(RefCell::new(Document::new("none one one")));
    bar.set_document(other);
    assert_eq!(bar.matches().len(), 3);
}

#[test]
fn a_search_runs_only_for_a_changed_query_or_document() {
    let (mut host, mut bar, doc) = setup("one");
    host.text(&mut bar, "one");
    let searches = bar.generation();
    bar.refresh();
    doc.borrow_mut().set_selections(Selection::caret(1), &[]);
    bar.refresh();
    assert_eq!(bar.generation(), searches, "a caret move searches nothing");
    let before = doc.borrow().primary_selection();
    doc.borrow_mut()
        .apply(Transaction::single(
            Edit::insert(0, "one "),
            before,
            Selection::caret(4),
        ))
        .expect("edit");
    bar.refresh();
    assert_eq!(bar.generation(), searches + 1);
    assert_eq!(bar.matches().len(), 2);
}

#[test]
fn a_hidden_bar_searches_another_document_only_when_it_is_shown() {
    let (_host, mut bar, _doc) = setup("one one");
    bar.set_pattern("one");
    assert_eq!(bar.matches().len(), 2);
    bar.close();
    let searches = bar.generation();
    let other: SharedDocument = Rc::new(RefCell::new(Document::new("one two one one")));
    bar.set_document(other);
    assert_eq!(
        bar.generation(),
        searches,
        "the hidden bar searched nothing"
    );
    bar.open(false);
    assert_eq!(bar.generation(), searches + 1);
    assert_eq!(bar.matches().len(), 3);
}

#[test]
fn a_single_line_selection_seeds_the_find_box() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("hello world\nsecond line")));
    doc.borrow_mut().set_selections(Selection::new(6, 11), &[]);
    let (_host, bar) = open_bar(&doc, false);
    assert_eq!(bar.find_box().text(), "world");
    assert_eq!(bar.find_box().selection(), 0..5);
    assert_eq!(bar.matches(), &[range(6, 11)]);
    // A multi-line selection does not.
    let multi: SharedDocument = Rc::new(RefCell::new(Document::new("a\nb")));
    multi.borrow_mut().set_selections(Selection::new(0, 3), &[]);
    let (_host, bar) = open_bar(&multi, false);
    assert_eq!(bar.find_box().text(), "");
}

#[test]
fn options_set_by_the_host_search_again() {
    let (_host, mut bar, doc) = setup("Cat cat");
    bar.set_pattern("cat");
    assert_eq!(bar.matches().len(), 2);
    bar.set_options(true, false, false);
    assert_eq!(bar.matches(), &[range(4, 7)]);
    assert_eq!(selection(&doc), (4, 7));
    assert!(bar.query().match_case && !bar.query().regex);
}

#[test]
fn a_toggle_chip_is_a_fixed_size_square_that_registers_one_tab_stop() {
    let mut host = Host::new();
    let mut chip = ToggleChip::text("Aa", "Match case", false);
    let size = host.measure(&mut chip, Size::UNBOUNDED);
    assert_eq!(size, Size::new(CHIP_SIZE, CHIP_SIZE));
    assert_eq!(host.measure(&mut chip, Size::new(5.0, 5.0)), size);
    let bounds = Rect::new(10.0, 10.0, CHIP_SIZE, CHIP_SIZE);
    host.layout(&mut chip, bounds);
    assert_eq!(chip.bounds(), bounds);
    assert_eq!(host.focus.tab_order(), [chip.id()]);
}

#[test]
fn a_toggle_chip_reports_one_change_per_flip_from_clicks_keys_and_assistive_technology() {
    let mut host = Host::new();
    let mut chip = ToggleChip::text("Aa", "Match case", false);
    let bounds = Rect::new(10.0, 10.0, CHIP_SIZE, CHIP_SIZE);
    host.layout(&mut chip, bounds);
    // A click flips it and reports the new state once.
    assert!(host.click(&mut chip, bounds.center()).handled);
    assert!(chip.is_on());
    assert_eq!(chip.take_changed(), Some(true));
    assert_eq!(chip.take_changed(), None);
    // Keys only count while the chip has focus, without modifiers.
    assert!(!host.key(&mut chip, vk::SPACE).handled);
    assert_eq!(chip.take_changed(), None);
    host.focus_on(chip.id());
    assert!(
        !host
            .key_with(&mut chip, vk::RETURN, Modifiers::SHIFT)
            .handled
    );
    // Only Space and Return flip it, even with focus.
    assert!(!host.key(&mut chip, vk::ESCAPE).handled);
    assert_eq!(chip.take_changed(), None);
    assert!(host.key(&mut chip, vk::SPACE).handled);
    assert_eq!(chip.take_changed(), Some(false));
    // A held key does not flip it again.
    let held = KeyEvent {
        repeat: true,
        ..KeyEvent::press(vk::SPACE, Modifiers::NONE)
    };
    assert!(host.send(&mut chip, Event::Key(held)).handled);
    assert_eq!(chip.take_changed(), None);
    assert!(!chip.is_on());
    // Assistive technology toggles and focuses; anything else is refused.
    let id = chip.id();
    let mut cx = host.cx(id);
    assert!(chip.perform(&mut cx, &AccessAction::Toggle));
    assert_eq!(chip.take_changed(), Some(true));
    assert!(!chip.perform(&mut cx, &AccessAction::Invoke));
    host.focus.blur();
    let mut cx = host.cx(id);
    assert!(chip.perform(&mut cx, &AccessAction::Focus));
    assert!(host.focus.is_focused(id));
    // The host can set the state without a change being reported.
    chip.set_on(false);
    assert!(!chip.is_on());
    assert_eq!(chip.take_changed(), None);
}

#[test]
fn a_toggle_chip_repaints_its_focus_halo_and_eases_its_hover() {
    let mut host = Host::new();
    let mut chip = ToggleChip::text("Aa", "Match case", false);
    let bounds = Rect::new(10.0, 10.0, CHIP_SIZE, CHIP_SIZE);
    host.layout(&mut chip, bounds);
    host.requests.take_invalidation();
    // Gaining focus repaints the chip with room for the ring around it.
    assert!(
        !host
            .send(&mut chip, Event::Focus(FocusEvent::Gained))
            .handled
    );
    assert_eq!(
        host.requests.take_invalidation(),
        Invalidation::Rect(Rect::new(8.0, 8.0, CHIP_SIZE + 4.0, CHIP_SIZE + 4.0))
    );
    // Hovering starts a transition that every animation frame repaints until it settles.
    host.pointer(&mut chip, PointerEventKind::Move, bounds.center());
    assert!(host.requests.animation_frame_requested());
    host.requests.take_invalidation();
    for (millis, repaints) in [(100, true), (300, true), (600, false)] {
        let frame = Event::AnimationFrame(Duration::from_millis(millis));
        assert!(!host.send(&mut chip, frame).handled);
        assert_eq!(
            host.requests.take_invalidation(),
            if repaints {
                Invalidation::Rect(bounds)
            } else {
                Invalidation::Clean
            },
            "frame at {millis} ms"
        );
    }
    // Only a focused chip is drawn with the focus ring.
    let ring = host.theme.tokens.focus_ring;
    let has_ring = |canvas: ssw_ui::canvas::RecordingCanvas| {
        canvas
            .ops()
            .any(|op| matches!(op, DrawOp::StrokeRoundedRect { color, .. } if *color == ring))
    };
    assert!(!has_ring(host.paint(&chip)));
    host.focus_on(chip.id());
    assert!(has_ring(host.paint(&chip)));
    // A repaint that does not reach the chip draws nothing of it.
    let away = Rect::new(500.0, 500.0, 5.0, 5.0);
    assert_eq!(host.paint_damaged(&chip, Some(away)).ops().count(), 0);
}

#[test]
fn the_replace_chip_opens_and_closes_the_replace_row() {
    let (mut host, mut bar, _doc) = setup("text");
    assert!(!bar.is_replace_open());
    click_named(&mut host, &mut bar, "Toggle replace");
    assert!(bar.is_replace_open());
    host.layout(&mut bar, WINDOW);
    assert_eq!(bar.panel().height, 80.0);
    click_named(&mut host, &mut bar, "Toggle replace");
    assert!(!bar.is_replace_open());
    host.layout(&mut bar, WINDOW);
    assert_eq!(bar.panel().height, 40.0);
}

#[test]
fn a_read_only_document_is_searched_without_any_way_to_replace() {
    let doc: SharedDocument = Rc::new(RefCell::new(Document::new("one two one")));
    let (mut host, mut bar) = open_bar(&doc, true);
    bar.set_pattern("one");
    bar.set_replacement("1");
    host.focus_on(bar.replace_box().id());
    // The tab changes to a read-only document while the replace row is open.
    bar.set_read_only(true);
    host.layout(&mut bar, WINDOW);
    assert!(!bar.is_replace_open());
    assert_eq!(bar.panel().height, 40.0);
    let tree = host.tree(&bar);
    let root = tree.root().expect("root").id;
    assert_eq!(
        child_names(&tree, root),
        [
            "Find",
            "Match case",
            "Whole word",
            "Regular expression",
            "1/2",
            "Previous match",
            "Next match",
            "Close"
        ]
    );
    // The find box takes the place of the expander, which has no tooltip there.
    let corner = Point::new(bar.panel().x + 5.0, bar.panel().y + 20.0);
    assert!(bar.find_box().bounds().contains(corner));
    assert_eq!(bar.tooltip_at(corner), None);
    // No key and no caller changes the text; the search goes on.
    host.key_with(&mut bar, vk::RETURN, Modifiers::CTRL);
    host.key(&mut bar, vk::RETURN);
    assert!(!bar.replace_current());
    assert_eq!(bar.replace_all(), 0);
    assert_eq!(doc.borrow().text(), "one two one");
    assert!(bar.find_next());

    // Replace opens a plain find bar, also for the next document.
    let mut plain = FindBar::new(Rc::clone(&doc), localizer(), &clipboard());
    plain.set_read_only(true);
    plain.open(true);
    plain.set_read_only(false);
    assert!(!plain.is_replace_open());

    // A document that can be edited gets the row back.
    bar.set_read_only(false);
    host.layout(&mut bar, WINDOW);
    assert!(bar.is_replace_open());
    assert_eq!(bar.replace_all(), 2);
    assert_eq!(doc.borrow().text(), "1 two 1");
}

#[test]
fn the_bar_measures_one_or_two_rows_and_nothing_while_hidden() {
    let (mut host, mut bar, _doc) = setup("text");
    assert_eq!(
        host.measure(&mut bar, Size::new(800.0, 600.0)),
        Size::new(520.0, 40.0)
    );
    // A narrow editor leaves the margin on both sides and has the options below the find box; a
    // tiny one leaves nothing.
    assert_eq!(
        host.measure(&mut bar, Size::new(300.0, 600.0)),
        Size::new(276.0, 80.0)
    );
    assert_eq!(
        host.measure(&mut bar, Size::new(10.0, 600.0)),
        Size::new(0.0, 80.0)
    );
    assert_eq!(
        host.measure(&mut bar, Size::UNBOUNDED),
        Size::new(520.0, 40.0)
    );
    bar.open(true);
    assert_eq!(
        host.measure(&mut bar, Size::new(800.0, 600.0)),
        Size::new(520.0, 80.0)
    );
    bar.close();
    assert_eq!(host.measure(&mut bar, Size::new(800.0, 600.0)), Size::ZERO);
}

#[test]
fn the_counter_is_muted_while_a_match_is_current_and_red_without_one() {
    let (mut host, mut bar, _doc) = setup("one two one");
    host.text(&mut bar, "one");
    assert_eq!(bar.counter_text(), "1/2");
    let tokens = host.theme.tokens;
    let counter_color = |host: &Host, bar: &FindBar, text: &str| {
        host.paint(bar).ops().find_map(|op| match op {
            DrawOp::Text {
                text: drawn, color, ..
            } if drawn == text => Some(*color),
            _ => None,
        })
    };
    assert_eq!(counter_color(&host, &bar, "1/2"), Some(tokens.text_muted));
    bar.set_pattern("zzz");
    assert_eq!(counter_color(&host, &bar, "No results"), Some(tokens.error));
}

#[test]
fn the_bar_itself_takes_no_accessibility_actions() {
    let (mut host, mut bar, _doc) = setup("text");
    let id = bar.id();
    let mut cx = host.cx(id);
    for action in [AccessAction::Invoke, AccessAction::Focus] {
        assert!(!Widget::perform(&mut bar, &mut cx, &action));
    }
}

#[test]
fn toggles_and_buttons_ask_for_the_hand_the_boxes_for_the_beam_and_the_padding_for_nothing() {
    use ssw_ui::input::Cursor;
    let (mut host, mut bar, _) = setup("one two");
    let tree = host.tree(&bar);
    let panel = tree.root().expect("root").bounds;
    let targets = [
        (
            node_named(&tree, "Match case").bounds.center(),
            Some(Cursor::Hand),
        ),
        (
            node_named(&tree, "Next match").bounds.center(),
            Some(Cursor::Hand),
        ),
        (
            node_named(&tree, "Find").bounds.center(),
            Some(Cursor::IBeam),
        ),
        (Point::new(panel.x + 1.0, panel.y + 1.0), None),
    ];
    for (at, cursor) in targets {
        host.requests.take_cursor();
        host.pointer(&mut bar, PointerEventKind::Move, at);
        assert_eq!(host.requests.take_cursor(), cursor, "{at:?}");
    }
}
