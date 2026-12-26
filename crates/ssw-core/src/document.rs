//! The editable document: text, tree, selections and undo history.

use std::collections::VecDeque;

use crate::edit::{Assoc, Edit, EditError, Selection, Transaction};
use crate::markdown::ast;
use crate::markdown::incremental::IncrementalParser;
use crate::ops::Ctx;
use crate::text::{Buffer, TextRange};
use crate::undo::{Timestamp, UndoStack};

/// How many versions back [`Document::map_since`] can follow a position.
const TRACKED_VERSIONS: usize = 256;

/// A replaced stretch of text: its range before the change and its length after it.
#[derive(Clone, Copy, Debug)]
struct Change {
    range: TextRange,
    len: usize,
}

impl Change {
    /// What differs when the text `removed` at `start` becomes `inserted`: an edit of whole lines
    /// may change a single word of them.
    fn new(start: usize, removed: &str, inserted: &str) -> Self {
        let (old, new) = (removed.as_bytes(), inserted.as_bytes());
        let common = |pair: &(&u8, &u8)| pair.0 == pair.1;
        let prefix = old.iter().zip(new).take_while(common).count();
        let (old_rest, new_rest) = (old[prefix..].iter().rev(), new[prefix..].iter().rev());
        let suffix = old_rest.zip(new_rest).take_while(common).count();
        Self {
            range: TextRange::new(start + prefix, start + removed.len() - suffix),
            len: inserted.len() - prefix - suffix,
        }
    }

    /// How far the change moves the old position `offset`. A position inside the replaced text
    /// keeps its distance from the start of it.
    fn shift(&self, offset: usize, assoc: Assoc) -> isize {
        let TextRange { start, end } = self.range;
        if offset > end || (offset == end && (start < end || assoc == Assoc::After)) {
            self.len as isize - self.range.len() as isize
        } else {
            let beyond = offset.saturating_sub(start).saturating_sub(self.len);
            -(beyond as isize)
        }
    }
}

/// Text plus its parsed tree, the selections (primary first), a version counter and the undo
/// history. Every change goes through [`Document::apply`], [`Document::apply_typing`],
/// [`Document::undo`] or [`Document::redo`], which keep the tree and the selections in sync.
#[derive(Clone, Debug)]
pub struct Document {
    buffer: Buffer,
    parser: IncrementalParser,
    selections: Vec<Selection>,
    version: u64,
    undo: UndoStack,
    /// What the last [`TRACKED_VERSIONS`] versions changed, the newest last.
    changes: VecDeque<Vec<Change>>,
}

impl Document {
    /// A document holding `text` with the caret at the start.
    pub fn new(text: &str) -> Self {
        let buffer = Buffer::from_text(text);
        Self {
            buffer,
            parser: IncrementalParser::new(text),
            selections: vec![Selection::caret(0)],
            version: 0,
            undo: UndoStack::new(),
            changes: VecDeque::new(),
        }
    }

    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    /// The whole text.
    pub fn text(&self) -> String {
        self.buffer.to_string()
    }

    pub fn ast(&self) -> &ast::Document {
        self.parser.document()
    }

    /// All selections; the primary selection is first. Never empty.
    pub fn selections(&self) -> &[Selection] {
        &self.selections
    }

    pub fn primary_selection(&self) -> Selection {
        self.selections[0]
    }

    /// Replaces the selections (clamped to the text). Does not change the version or the
    /// undo history.
    pub fn set_selections(&mut self, primary: Selection, extra: &[Selection]) {
        let len = self.buffer.len();
        self.selections.clear();
        self.selections.push(primary.clamped(len));
        self.selections.extend(extra.iter().map(|s| s.clamped(len)));
    }

    /// Increases with every text change, including undo and redo.
    pub fn version(&self) -> u64 {
        self.version
    }

    /// Where the position `offset` of the text at `version` is in the text now; `assoc` places it
    /// at text inserted exactly there. `None` when `version` is too long ago or not one of this
    /// document.
    pub fn map_since(&self, version: u64, offset: usize, assoc: Assoc) -> Option<usize> {
        let steps = self.version.checked_sub(version)? as usize;
        let first = self.changes.len().checked_sub(steps)?;
        let mapped = self.changes.range(first..).fold(offset, |offset, changes| {
            // Edits are disjoint, so each contributes an independent displacement.
            let shifts = changes.iter().map(|change| change.shift(offset, assoc));
            offset.saturating_add_signed(shifts.sum())
        });
        Some(self.buffer.floor_char_boundary(mapped))
    }

    /// Context for the editing operations of [`crate::ops`], over the primary selection.
    pub fn ctx(&self) -> Ctx<'_> {
        Ctx::new(
            &self.buffer,
            self.parser.document(),
            self.primary_selection(),
        )
    }

    pub fn can_undo(&self) -> bool {
        self.undo.can_undo()
    }

    pub fn can_redo(&self) -> bool {
        self.undo.can_redo()
    }

    /// Applies a command transaction as one undo step. A transaction without edits only moves
    /// the selection.
    pub fn apply(&mut self, tx: Transaction) -> Result<(), EditError> {
        if tx.is_empty() {
            self.set_selections(tx.selection_after, &[]);
            return Ok(());
        }
        let inverse = self.apply_transaction(&tx)?;
        self.undo.push_command(inverse);
        Ok(())
    }

    /// Applies a keystroke at time `now`; it joins the previous typing run when it continues
    /// it (see [`crate::undo`] for the grouping rules).
    pub fn apply_typing(&mut self, tx: Transaction, now: Timestamp) -> Result<(), EditError> {
        if tx.is_empty() {
            self.set_selections(tx.selection_after, &[]);
            return Ok(());
        }
        let inverse = self.apply_transaction(&tx)?;
        self.undo.push_typing(&tx, inverse, now);
        Ok(())
    }

    /// Ends the current typing run (focus change, explicit boundary).
    pub fn break_undo_group(&mut self) {
        self.undo.break_group();
    }

    /// Undoes the newest step and restores the selection from before it. Returns `false`
    /// when there is nothing to undo.
    pub fn undo(&mut self) -> Result<bool, EditError> {
        let Some(step) = self.undo.pop_undo() else {
            return Ok(false);
        };
        let redo = self.apply_transaction(&step)?;
        self.undo.push_redo(redo);
        Ok(true)
    }

    /// Redoes the newest undone step. Returns `false` when there is nothing to redo.
    pub fn redo(&mut self) -> Result<bool, EditError> {
        let Some(step) = self.undo.pop_redo() else {
            return Ok(false);
        };
        let inverse = self.apply_transaction(&step)?;
        self.undo.push_undo(inverse);
        Ok(true)
    }

    /// Applies `tx` to the text, selections and tree; returns its inverse.
    fn apply_transaction(&mut self, tx: &Transaction) -> Result<Transaction, EditError> {
        let inverse = tx.apply(&mut self.buffer)?;
        self.version += 1;
        if self.changes.len() == TRACKED_VERSIONS {
            self.changes.pop_front();
        }
        let edits = tx.edits.iter().zip(&inverse.edits);
        self.changes.push_back(
            edits
                .map(|(edit, undone)| Change::new(edit.range.start, &undone.text, &edit.text))
                .collect(),
        );
        let len = self.buffer.len();
        let extra: Vec<Selection> = self
            .selections
            .iter()
            .skip(1)
            .map(|s| s.map_through(tx).clamped(len))
            .filter(|s| *s != tx.selection_after)
            .collect();
        self.selections.clear();
        self.selections.push(tx.selection_after.clamped(len));
        self.selections.extend(extra);
        self.refresh_ast(&tx.edits);
        Ok(inverse)
    }

    /// Brings the tree in line with the text after `edits` (old-document coordinates): only
    /// the blocks around the edits are parsed again.
    fn refresh_ast(&mut self, edits: &[Edit]) {
        self.parser.apply(&self.buffer.to_string(), edits);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::ast::BlockKind;
    use crate::text::TextError;

    fn insert(at: usize, text: &str) -> Transaction {
        Transaction::single(
            Edit::insert(at, text),
            Selection::caret(at),
            Selection::caret(at + text.len()),
        )
    }

    fn ms(v: u64) -> Timestamp {
        Timestamp::from_millis(v)
    }

    #[test]
    fn new_document_parses_and_starts_at_origin() {
        let doc = Document::new("# Hi\n");
        assert_eq!(doc.text(), "# Hi\n");
        assert_eq!(doc.version(), 0);
        assert_eq!(doc.primary_selection(), Selection::caret(0));
        assert_eq!(doc.selections(), [Selection::caret(0)]);
        assert_eq!(doc.ast().blocks[0].heading_level(), Some(1));
        assert_eq!(doc.buffer().len(), 5);
        assert!(!doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn apply_updates_text_tree_selection_and_version() {
        let mut doc = Document::new("Hi\n");
        doc.apply(insert(0, "# ")).expect("apply");
        assert_eq!(doc.text(), "# Hi\n");
        assert_eq!(doc.version(), 1);
        assert_eq!(doc.primary_selection(), Selection::caret(2));
        assert_eq!(doc.ast().blocks[0].heading_level(), Some(1));
        assert!(doc.can_undo());
    }

    #[test]
    fn invalid_transaction_leaves_document_untouched() {
        let mut doc = Document::new("ab");
        let bad = Transaction::single(
            Edit::insert(9, "x"),
            Selection::caret(0),
            Selection::caret(1),
        );
        assert!(doc.apply(bad).is_err());
        assert_eq!(doc.text(), "ab");
        assert_eq!(doc.version(), 0);
        assert!(!doc.can_undo());
    }

    #[test]
    fn invalid_typing_transaction_leaves_document_and_history_untouched() {
        let mut doc = Document::new("ab");
        let bad = Transaction::single(
            Edit::insert(9, "x"),
            Selection::caret(0),
            Selection::caret(1),
        );
        assert_eq!(
            doc.apply_typing(bad, ms(0)),
            Err(EditError::Text(TextError::OutOfBounds {
                offset: 9,
                len: 2
            }))
        );
        assert_eq!(doc.text(), "ab");
        assert_eq!(doc.version(), 0);
        assert!(!doc.can_undo());
    }

    #[test]
    fn undo_and_redo_report_a_history_step_that_no_longer_fits() {
        let stale = Transaction::single(
            Edit::insert(9, "x"),
            Selection::caret(0),
            Selection::caret(1),
        );
        let out_of_bounds = Err(EditError::Text(TextError::OutOfBounds {
            offset: 9,
            len: 2,
        }));

        let mut doc = Document::new("ab");
        doc.undo.push_command(stale.clone());
        assert_eq!(doc.undo(), out_of_bounds);
        assert_eq!(doc.text(), "ab");
        assert_eq!(doc.version(), 0);
        assert!(!doc.can_redo(), "a failed undo records no redo step");

        let mut doc = Document::new("ab");
        doc.undo.push_redo(stale);
        assert_eq!(doc.redo(), out_of_bounds);
        assert_eq!(doc.text(), "ab");
        assert_eq!(doc.version(), 0);
        assert!(!doc.can_undo(), "a failed redo records no undo step");
    }

    #[test]
    fn empty_transaction_only_moves_selection() {
        let mut doc = Document::new("abc");
        doc.apply(Transaction::new(
            vec![],
            Selection::caret(0),
            Selection::new(1, 3),
        ))
        .expect("apply");
        assert_eq!(doc.primary_selection(), Selection::new(1, 3));
        assert_eq!(doc.version(), 0);
        assert!(!doc.can_undo());
        doc.apply_typing(
            Transaction::new(vec![], Selection::caret(0), Selection::caret(2)),
            ms(0),
        )
        .expect("typing");
        assert_eq!(doc.primary_selection(), Selection::caret(2));
        assert_eq!(doc.version(), 0);
        assert!(!doc.can_undo());
    }

    #[test]
    fn a_position_is_followed_through_the_edits_of_later_versions() {
        let at = |doc: &Document, offset| doc.map_since(0, offset, Assoc::After);
        let mut doc = Document::new("one\ntwo\nthree\n");
        assert_eq!(at(&doc, 8), Some(8), "nothing changed yet");
        // One step inserts a line above "two" and removes the last line.
        let caret = Selection::caret(0);
        let edits = vec![
            Edit::insert(4, "new\n"),
            Edit::delete(TextRange::new(8, 14)),
        ];
        doc.apply(Transaction::new(edits, caret, caret))
            .expect("apply");
        assert_eq!(at(&doc, 0), Some(0), "before the edits");
        assert_eq!(at(&doc, 4), Some(8), "behind text inserted at it");
        assert_eq!(doc.map_since(0, 4, Assoc::Before), Some(4));
        assert_eq!(at(&doc, 10), Some(12), "inside the removed text");
        assert_eq!(at(&doc, 14), Some(12), "at its end");
        // A later version adds its own displacement; undo takes both back.
        doc.apply(insert(0, "xy")).expect("apply");
        assert_eq!(at(&doc, 4), Some(10));
        assert_eq!(doc.map_since(1, 8, Assoc::After), Some(10));
        doc.undo().expect("undo");
        doc.undo().expect("undo");
        assert_eq!(at(&doc, 4), Some(4));
        assert_eq!(at(&doc, 14), Some(14), "behind the line that came back");
        assert_eq!(doc.map_since(9, 0, Assoc::After), None, "a later version");
    }

    #[test]
    fn a_position_in_a_replaced_line_follows_the_part_that_changed() {
        let replace = |doc: &mut Document, range: TextRange, text: &str| {
            let caret = Selection::caret(0);
            doc.apply(Transaction::single(
                Edit::replace(range, text),
                caret,
                caret,
            ))
            .expect("apply");
        };
        // The whole line is replaced, but only one word of it is new.
        let mut doc = Document::new("a word here\n");
        replace(&mut doc, TextRange::new(0, 12), "a longer word here\n");
        assert_eq!(doc.map_since(0, 7, Assoc::After), Some(14));
        assert_eq!(doc.map_since(0, 1, Assoc::After), Some(1));
        // Inside the changed part the distance from its start is kept, cut to the new text and
        // to whole characters.
        let mut doc = Document::new("abcdef");
        replace(&mut doc, TextRange::new(0, 6), "xö");
        assert_eq!(doc.map_since(0, 1, Assoc::After), Some(1));
        assert_eq!(doc.map_since(0, 2, Assoc::After), Some(1));
        assert_eq!(doc.map_since(0, 5, Assoc::After), Some(3));
    }

    #[test]
    fn positions_of_very_old_versions_are_forgotten() {
        let mut doc = Document::new("");
        for _ in 0..=TRACKED_VERSIONS {
            doc.apply(insert(0, "a")).expect("apply");
        }
        assert_eq!(doc.map_since(0, 0, Assoc::After), None);
        assert_eq!(
            doc.map_since(1, 0, Assoc::After),
            Some(TRACKED_VERSIONS),
            "the oldest version that is still known"
        );
    }

    #[test]
    fn set_selections_clamps_and_keeps_primary_first() {
        let mut doc = Document::new("abc");
        doc.set_selections(
            Selection::new(1, 99),
            &[Selection::caret(50), Selection::caret(2)],
        );
        assert_eq!(
            doc.selections(),
            [
                Selection::new(1, 3),
                Selection::caret(3),
                Selection::caret(2)
            ]
        );
        assert_eq!(doc.version(), 0);
    }

    #[test]
    fn other_selections_follow_edits_and_duplicates_merge() {
        let mut doc = Document::new("abcdef");
        doc.set_selections(
            Selection::caret(0),
            &[Selection::caret(4), Selection::caret(1)],
        );
        doc.apply(insert(0, "XY")).expect("apply");
        // The caret at 1 was mapped to 3; the primary caret is at 2.
        assert_eq!(
            doc.selections(),
            [
                Selection::caret(2),
                Selection::caret(6),
                Selection::caret(3)
            ]
        );
        // A secondary selection that collapses onto the primary is dropped.
        let mut doc = Document::new("abc");
        doc.set_selections(Selection::caret(1), &[Selection::caret(0)]);
        let tx = Transaction::single(
            Edit::insert(0, "Z"),
            Selection::caret(1),
            Selection::caret(1),
        );
        doc.apply(tx).expect("apply");
        assert_eq!(doc.selections(), [Selection::caret(1)]);
    }

    #[test]
    fn undo_and_redo_restore_text_selection_and_tree() {
        let mut doc = Document::new("Hi\n");
        doc.set_selections(Selection::new(0, 2), &[]);
        let tx = Transaction::single(
            Edit::insert(0, "# "),
            Selection::new(0, 2),
            Selection::new(2, 4),
        );
        doc.apply(tx).expect("apply");
        assert_eq!(doc.version(), 1);

        assert!(doc.undo().expect("undo"));
        assert_eq!(doc.text(), "Hi\n");
        assert_eq!(doc.primary_selection(), Selection::new(0, 2));
        assert_eq!(doc.ast().blocks[0].kind, BlockKind::Paragraph);
        assert_eq!(doc.version(), 2);
        assert!(doc.can_redo());
        assert!(!doc.can_undo());

        assert!(doc.redo().expect("redo"));
        assert_eq!(doc.text(), "# Hi\n");
        assert_eq!(doc.primary_selection(), Selection::new(2, 4));
        assert_eq!(doc.ast().blocks[0].heading_level(), Some(1));
        assert!(doc.can_undo());
        assert!(!doc.can_redo());
    }

    #[test]
    fn the_tree_after_several_edits_in_one_step_and_their_undo_equals_a_full_parse() {
        let mut doc = Document::new("one\n\n```\ntwo\n```\n\n[ref]: /u\n\nsee [x][ref]\n");
        // A fence opened at the top and a definition renamed far below change blocks on both
        // sides of each edit.
        let tx = Transaction::new(
            vec![
                Edit::insert(0, "```\n"),
                Edit::replace(TextRange::new(16, 19), "r"),
            ],
            Selection::caret(0),
            Selection::caret(4),
        );
        doc.apply(tx).expect("apply");
        assert_eq!(doc.ast(), &crate::markdown::parse_document(&doc.text()));
        assert!(doc.undo().expect("undo"));
        assert_eq!(doc.ast(), &crate::markdown::parse_document(&doc.text()));
        assert_eq!(doc.ast().blocks.len(), 4);
    }

    #[test]
    fn undo_redo_with_nothing_to_do_return_false() {
        let mut doc = Document::new("a");
        assert!(!doc.undo().expect("undo"));
        assert!(!doc.redo().expect("redo"));
        assert_eq!(doc.version(), 0);
    }

    #[test]
    fn new_edit_discards_redo() {
        let mut doc = Document::new("");
        doc.apply(insert(0, "a")).expect("apply");
        doc.undo().expect("undo");
        assert!(doc.can_redo());
        doc.apply(insert(0, "b")).expect("apply");
        assert!(!doc.can_redo());
        assert!(!doc.redo().expect("redo"));
        assert_eq!(doc.text(), "b");
    }

    #[test]
    fn typing_timeline_groups_runs() {
        let mut doc = Document::new("");
        let mut at = 0usize;
        let mut clock = 0u64;
        let mut type_text = |doc: &mut Document, text: &str, dt: u64| {
            for ch in text.chars() {
                clock += dt;
                let s = ch.to_string();
                doc.apply_typing(insert(at, &s), ms(clock)).expect("typing");
                at += s.len();
            }
        };
        type_text(&mut doc, "hello", 100); // run 1
        type_text(&mut doc, " world", 100); // run 2: whitespace after word starts it
        type_text(&mut doc, "!", 2000); // run 3: pause
        assert_eq!(doc.text(), "hello world!");

        doc.undo().expect("undo");
        assert_eq!(doc.text(), "hello world");
        assert_eq!(doc.primary_selection(), Selection::caret(11));
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "hello");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "");
        assert_eq!(doc.primary_selection(), Selection::caret(0));
        assert!(!doc.can_undo());
        doc.redo().expect("redo");
        doc.redo().expect("redo");
        doc.redo().expect("redo");
        assert_eq!(doc.text(), "hello world!");
        assert_eq!(doc.primary_selection(), Selection::caret(12));
    }

    #[test]
    fn caret_jump_and_explicit_boundary_break_runs() {
        let mut doc = Document::new("abcdef");
        doc.apply_typing(insert(0, "x"), ms(0)).expect("typing");
        doc.apply_typing(insert(4, "y"), ms(10)).expect("typing");
        assert_eq!(doc.text(), "xabcydef");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "xabcdef");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "abcdef");

        let mut doc = Document::new("");
        doc.apply_typing(insert(0, "a"), ms(0)).expect("typing");
        doc.break_undo_group();
        doc.apply_typing(insert(1, "b"), ms(10)).expect("typing");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "a");
    }

    #[test]
    fn backspace_run_undoes_in_one_step() {
        let mut doc = Document::new("hello");
        doc.set_selections(Selection::caret(5), &[]);
        for (i, end) in [5usize, 4, 3].into_iter().enumerate() {
            let tx = Transaction::single(
                Edit::delete(TextRange::new(end - 1, end)),
                Selection::caret(end),
                Selection::caret(end - 1),
            );
            doc.apply_typing(tx, ms(i as u64 * 50)).expect("typing");
        }
        assert_eq!(doc.text(), "he");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "hello");
        assert_eq!(doc.primary_selection(), Selection::caret(5));
        doc.redo().expect("redo");
        assert_eq!(doc.text(), "he");
        assert_eq!(doc.primary_selection(), Selection::caret(2));
    }

    #[test]
    fn typing_in_an_ordered_list_item_undoes_in_one_step() {
        // The repeated `l` is where a keystroke edit used to slip away from the caret there.
        let mut doc = Document::new("1. hello");
        doc.set_selections(Selection::caret(6), &[]);
        for i in 0..2 {
            let tx = crate::ops::typing::insert_text(doc.ctx(), "l");
            doc.apply_typing(tx, ms(i * 50)).expect("typing");
        }
        assert_eq!(doc.text(), "1. hellllo");
        assert_eq!(doc.primary_selection(), Selection::caret(8));
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "1. hello");
        assert_eq!(doc.primary_selection(), Selection::caret(6));
        assert!(!doc.can_undo());
    }

    #[test]
    fn commands_break_typing_runs_and_are_single_steps() {
        let mut doc = Document::new("");
        doc.apply_typing(insert(0, "a"), ms(0)).expect("typing");
        let wrap = Transaction::new(
            vec![Edit::insert(0, "**"), Edit::insert(1, "**")],
            Selection::caret(1),
            Selection::caret(3),
        );
        doc.apply(wrap).expect("apply");
        assert_eq!(doc.text(), "**a**");
        doc.apply_typing(insert(3, "b"), ms(20)).expect("typing");
        assert_eq!(doc.text(), "**ab**");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "**a**");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "a");
        doc.undo().expect("undo");
        assert_eq!(doc.text(), "");
    }
}
