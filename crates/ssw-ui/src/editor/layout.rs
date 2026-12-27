//! The vertical structure of the document: layout items and the height index.
//!
//! The document is a sequence of *items*: one per top-level block and one per blank source line
//! between blocks (so the caret can sit on blank lines). A long list is one item per list item
//! instead, so that an edit in it lays out only what is visible. Items are measured lazily; until
//! an item is measured its height is an estimate from its line count. The [`HeightIndex`] keeps
//! all heights in a Fenwick tree so the top of any item, the total height and the item at a given
//! y are `O(log n)`, and scrolling a 60 000-line document touches only the visible items.

use std::ops::Range;

use ssw_core::document::Document;
use ssw_core::markdown::ast::{Block, BlockKind, CodeBlock, Markers, VerbatimLine};
use ssw_core::text::{Buffer, TextRange};

use super::config::DocumentKind;

/// The most items of a list that are laid out as one; a longer list is split into its rows.
const MAX_WHOLE_LIST: usize = 64;

/// What an item is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ItemKind {
    /// The top-level block with this index in the AST.
    Block(usize),
    /// Item `row` of the long list with the index `block` in the AST.
    Row { block: usize, row: usize },
    /// A blank source line; `separator` marks the first blank line after a block, which renders
    /// as the paragraph spacing instead of a full line. `split` is the index of the long list the
    /// line is in.
    Gap {
        separator: bool,
        split: Option<usize>,
    },
}

impl ItemKind {
    /// The index of the long list the item is a part of.
    pub fn split(self) -> Option<usize> {
        match self {
            ItemKind::Block(_) => None,
            ItemKind::Row { block, .. } => Some(block),
            ItemKind::Gap { split, .. } => split,
        }
    }
}

/// One vertical slice of the document.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Item {
    /// Source range the item owns: the block range, or the blank line including its line break.
    pub range: TextRange,
    /// For a blank line its content without the line break; for a block its range.
    pub content: TextRange,
    pub kind: ItemKind,
    /// Source lines covered (for estimates).
    pub lines: u32,
    /// Inside a folded section: height 0, never laid out.
    pub hidden: bool,
}

impl Item {
    /// Whether two items are interchangeable for height reuse.
    fn same_shape(&self, other: &Item) -> bool {
        let class = |item: &Item| match item.kind {
            ItemKind::Block(_) => 0,
            ItemKind::Gap {
                separator: true, ..
            } => 1,
            ItemKind::Gap {
                separator: false, ..
            } => 2,
            ItemKind::Row { .. } => 3,
        };
        class(self) == class(other)
            && self.range.len() == other.range.len()
            && self.hidden == other.hidden
    }
}

fn push_gap_lines(
    buffer: &Buffer,
    items: &mut Vec<Item>,
    lines: Range<usize>,
    after_block: bool,
    split: Option<usize>,
) {
    for (n, line) in lines.enumerate() {
        items.push(Item {
            range: buffer.line_range_with_terminator(line),
            content: buffer.line_range(line),
            kind: ItemKind::Gap {
                separator: after_block && n == 0,
                split,
            },
            lines: 1,
            hidden: false,
        });
    }
}

/// The items of the long list `block` with the index `index`: a row for every item of the list and
/// the blank lines between and behind them.
fn push_rows(buffer: &Buffer, items: &mut Vec<Item>, index: usize, block: &Block) {
    let split = Some(index);
    let mut next_line = buffer.line_of(block.range.start);
    for (row, child) in block.children.iter().enumerate() {
        let first = buffer.line_of(child.range.start);
        let last = buffer.line_of(child.range.end).max(first);
        push_gap_lines(buffer, items, next_line..first, row > 0, split);
        // The indentation in front of a list item belongs to its row.
        let start = buffer.line_range(first).start.max(block.range.start);
        let range = TextRange::new(start, child.range.end);
        items.push(Item {
            range,
            content: range,
            kind: ItemKind::Row { block: index, row },
            lines: u32::try_from(last - first + 1).unwrap_or(u32::MAX),
            hidden: false,
        });
        next_line = last + 1;
    }
    let end = buffer.line_of(block.range.end) + 1;
    push_gap_lines(buffer, items, next_line..end, true, split);
}

/// The items of `doc`; items inside a `hidden` range (sorted, disjoint) are marked hidden.
/// `splits` tells whether the items of a list can be laid out one by one.
pub(crate) fn build_items(
    doc: &Document,
    hidden: &[TextRange],
    splits: &dyn Fn(&Block) -> bool,
) -> Vec<Item> {
    let buffer = doc.buffer();
    let blocks = &doc.ast().blocks;
    let mut items = Vec::with_capacity(blocks.len() * 2 + 1);
    let mut next_line = 0usize;
    let mut after_block = false;
    for (index, block) in blocks.iter().enumerate() {
        let first = buffer.line_of(block.range.start);
        let last = buffer.line_of(block.range.end).max(first);
        push_gap_lines(buffer, &mut items, next_line..first, after_block, None);
        if block.children.len() > MAX_WHOLE_LIST && splits(block) {
            push_rows(buffer, &mut items, index, block);
        } else {
            items.push(Item {
                range: block.range,
                content: block.range,
                kind: ItemKind::Block(index),
                lines: u32::try_from(last - first + 1).unwrap_or(u32::MAX),
                hidden: false,
            });
        }
        next_line = last + 1;
        after_block = true;
    }
    push_gap_lines(
        buffer,
        &mut items,
        next_line..buffer.line_count(),
        after_block,
        None,
    );
    let mut h = 0;
    for item in &mut items {
        while h < hidden.len() && hidden[h].end < item.range.end {
            h += 1;
        }
        if let Some(range) = hidden.get(h)
            && range.start <= item.range.start
            && item.range.end <= range.end
        {
            item.hidden = true;
        }
    }
    items
}

/// The items of `doc` presented as `kind`: the Markdown blocks, one raw item per source line
/// (plain text), or a single item holding the whole document (Mermaid). Plain and Mermaid
/// documents have no folds and no lists.
pub(crate) fn build_document_items(
    doc: &Document,
    hidden: &[TextRange],
    kind: DocumentKind,
    splits: &dyn Fn(&Block) -> bool,
) -> Vec<Item> {
    let buffer = doc.buffer();
    match kind {
        DocumentKind::Markdown => build_items(doc, hidden, splits),
        DocumentKind::PlainText => (0..buffer.line_count())
            .map(|line| Item {
                range: buffer.line_range_with_terminator(line),
                content: buffer.line_range(line),
                kind: ItemKind::Block(line),
                lines: 1,
                hidden: false,
            })
            .collect(),
        DocumentKind::Mermaid => {
            let whole = TextRange::new(0, buffer.len());
            vec![Item {
                range: whole,
                content: whole,
                kind: ItemKind::Block(0),
                lines: u32::try_from(buffer.line_count()).unwrap_or(u32::MAX),
                hidden: false,
            }]
        }
    }
}

/// The block a non-Markdown item stands for: a plain line (a paragraph without inlines) or the
/// whole document as one unfenced code block of verbatim lines (Mermaid source).
pub(crate) fn document_block(doc: &Document, item: &Item, kind: DocumentKind) -> Block {
    let buffer = doc.buffer();
    let (block_kind, range) = match kind {
        DocumentKind::Mermaid => (
            BlockKind::CodeBlock(CodeBlock {
                fence: None,
                info: None,
                lines: (0..buffer.line_count())
                    .map(|line| VerbatimLine {
                        range: buffer.line_range(line),
                        pad: 0,
                    })
                    .collect(),
            }),
            item.range,
        ),
        _ => (BlockKind::Paragraph, item.content),
    };
    Block {
        range,
        content: range,
        markers: Markers::new(),
        kind: block_kind,
        children: Vec::new(),
        inlines: Vec::new(),
    }
}

/// The item that owns source `offset`: the last item starting at or before it.
pub(crate) fn item_at(items: &[Item], offset: usize) -> usize {
    items
        .partition_point(|item| item.range.start <= offset)
        .saturating_sub(1)
}

/// Item heights with prefix sums.
#[derive(Debug, Clone, Default)]
pub(crate) struct HeightIndex {
    /// Fenwick tree over `heights` (1-based).
    tree: Vec<f64>,
    heights: Vec<f32>,
}

impl HeightIndex {
    pub fn new(heights: Vec<f32>) -> Self {
        let n = heights.len();
        let mut tree = vec![0.0f64; n + 1];
        for i in 1..=n {
            tree[i] += f64::from(heights[i - 1]);
            let parent = i + i.isolate_lowest_one();
            if parent <= n {
                let value = tree[i];
                tree[parent] += value;
            }
        }
        Self { tree, heights }
    }

    pub fn height(&self, index: usize) -> f32 {
        self.heights[index]
    }

    /// Sets the height of `index`.
    pub fn set(&mut self, index: usize, height: f32) {
        let delta = f64::from(height) - f64::from(self.heights[index]);
        self.heights[index] = height;
        let mut i = index + 1;
        while i < self.tree.len() {
            self.tree[i] += delta;
            i += i.isolate_lowest_one();
        }
    }

    /// Sum of the heights of the first `count` items: the top of item `count`.
    pub fn prefix(&self, count: usize) -> f64 {
        let mut sum = 0.0;
        let mut i = count.min(self.heights.len());
        while i > 0 {
            sum += self.tree[i];
            i -= i.isolate_lowest_one();
        }
        sum
    }

    pub fn total(&self) -> f64 {
        self.prefix(self.heights.len())
    }

    /// The item whose vertical extent contains `y` (zero-height items are skipped); the last
    /// item for `y` beyond the end. The index must not be empty.
    pub fn find(&self, y: f64) -> usize {
        let n = self.heights.len();
        let mut position = 0usize;
        let mut remaining = y.max(0.0);
        let mut step = 1usize << (usize::BITS - 1 - n.leading_zeros());
        while step > 0 {
            let next = position + step;
            if next <= n && self.tree[next] <= remaining {
                position = next;
                remaining -= self.tree[next];
            }
            step >>= 1;
        }
        position.min(n - 1)
    }

    /// Heights for `new_items` that reuse the heights of `old_items` for the unchanged prefix
    /// and suffix and use `estimate` for what changed in between.
    pub fn remapped(
        &self,
        old_items: &[Item],
        new_items: &[Item],
        estimate: &dyn Fn(&Item) -> f32,
    ) -> HeightIndex {
        let (old_n, new_n) = (old_items.len(), new_items.len());
        let common = old_n.min(new_n);
        let mut prefix = 0;
        while prefix < common && old_items[prefix].same_shape(&new_items[prefix]) {
            prefix += 1;
        }
        let mut suffix = 0;
        while suffix < common - prefix
            && old_items[old_n - 1 - suffix].same_shape(&new_items[new_n - 1 - suffix])
        {
            suffix += 1;
        }
        let heights = new_items
            .iter()
            .enumerate()
            .map(|(i, item)| {
                if item.hidden {
                    0.0
                } else if i < prefix {
                    self.heights[i]
                } else if i >= new_n - suffix {
                    self.heights[old_n - (new_n - i)]
                } else {
                    estimate(item)
                }
            })
            .collect();
        HeightIndex::new(heights)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) -> bool {
        (a - b).abs() < 1e-6
    }

    #[test]
    fn prefix_sums_and_find_agree_with_a_plain_scan() {
        let heights: Vec<f32> = (0..37).map(|i| (i % 5) as f32 * 3.0).collect();
        let index = HeightIndex::new(heights.clone());
        let mut sum = 0.0;
        for (i, h) in heights.iter().enumerate() {
            assert!(close(index.prefix(i), sum), "prefix {i}");
            assert_eq!(index.height(i), *h);
            sum += f64::from(*h);
        }
        assert!(close(index.total(), sum));
        for y in [0.0, 0.5, 2.9, 3.0, 7.0, 50.0, 1e9] {
            let expected = heights
                .iter()
                .scan(0.0f64, |top, h| {
                    let range = (*top, *top + f64::from(*h));
                    *top = range.1;
                    Some(range)
                })
                .position(|(_, bottom)| bottom > y)
                .unwrap_or(heights.len() - 1);
            assert_eq!(index.find(y), expected, "y = {y}");
        }
    }

    #[test]
    fn set_updates_prefixes_and_zero_height_items_are_skipped() {
        let mut index = HeightIndex::new(vec![10.0, 0.0, 10.0, 10.0]);
        assert_eq!(index.find(10.0), 2, "the zero-height item is skipped");
        index.set(0, 4.0);
        assert!(close(index.prefix(2), 4.0));
        assert!(close(index.total(), 24.0));
        assert_eq!(index.find(3.9), 0);
        assert_eq!(index.find(4.0), 2);
        assert_eq!(index.find(-5.0), 0);
        let single = HeightIndex::new(vec![7.0]);
        assert_eq!(single.find(100.0), 0);
        assert_eq!(HeightIndex::default().total(), 0.0);
    }

    fn gap(start: usize, len: usize, separator: bool) -> Item {
        Item {
            range: TextRange::new(start, start + len),
            content: TextRange::new(start, start + len),
            kind: ItemKind::Gap {
                separator,
                split: None,
            },
            lines: 1,
            hidden: false,
        }
    }

    #[test]
    fn remapping_keeps_unchanged_prefix_and_suffix() {
        let old = [gap(0, 5, false), gap(5, 6, false), gap(11, 7, false)];
        let heights = HeightIndex::new(vec![10.0, 20.0, 30.0]);
        // The middle item changed length and one item was inserted.
        let new = [
            gap(0, 5, false),
            gap(5, 9, false),
            gap(14, 1, false),
            gap(15, 7, false),
        ];
        let remapped = heights.remapped(&old, &new, &|_| 99.0);
        let got: Vec<f32> = (0..4).map(|i| remapped.height(i)).collect();
        assert_eq!(got, vec![10.0, 99.0, 99.0, 30.0]);
        let mut hidden = new;
        hidden[1].hidden = true;
        let remapped = heights.remapped(&old, &hidden, &|_| 99.0);
        assert_eq!(remapped.height(1), 0.0);
    }

    #[test]
    fn items_cover_blocks_and_blank_lines() {
        let doc = Document::new("# T\n\n\npara\nmore\n");
        let items = build_items(&doc, &[], &|_| true);
        let kinds: Vec<ItemKind> = items.iter().map(|i| i.kind).collect();
        let blank = |separator| ItemKind::Gap {
            separator,
            split: None,
        };
        assert_eq!(
            kinds,
            vec![
                ItemKind::Block(0),
                blank(true),
                blank(false),
                ItemKind::Block(1),
                blank(true),
            ]
        );
        assert_eq!(items[0].range, TextRange::new(0, 3));
        assert_eq!(items[1].range, TextRange::new(4, 5));
        assert_eq!(items[1].content, TextRange::new(4, 4));
        assert_eq!(items[3].lines, 2);
        assert_eq!(
            items[4].range,
            TextRange::new(16, 16),
            "the empty last line"
        );
        assert_eq!(item_at(&items, 0), 0);
        assert_eq!(item_at(&items, 3), 0, "the end of a block belongs to it");
        assert_eq!(item_at(&items, 4), 1);
        assert_eq!(item_at(&items, 6), 3);
        assert_eq!(item_at(&items, 16), 4);
        assert_eq!(item_at(&items, 99), 4);
    }

    #[test]
    fn an_empty_document_has_one_blank_line() {
        let items = build_items(&Document::new(""), &[], &|_| true);
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].kind,
            ItemKind::Gap {
                separator: false,
                split: None,
            }
        );
    }

    #[test]
    fn folded_ranges_hide_the_items_inside() {
        let doc = Document::new("# A\n\nbody\n\n# B\n");
        // Hide from the end of the first heading to the end of "body".
        let items = build_items(&doc, &[TextRange::new(3, 9)], &|_| true);
        let hidden: Vec<bool> = items.iter().map(|i| i.hidden).collect();
        assert_eq!(hidden, vec![false, true, true, false, false, false]);
    }

    #[test]
    fn a_long_list_is_split_into_its_items_and_the_blank_lines_between_them() {
        // Item 1 has a second line and two blank lines behind it, item 2 is indented.
        let rest = "- x\n".repeat(MAX_WHOLE_LIST - 2);
        let doc = Document::new(&format!("p\n\n- a\n- b\n  c\n\n\n - d\n{rest}\nq\n"));
        let items = build_items(&doc, &[], &|_| true);
        let row = |row| ItemKind::Row { block: 1, row };
        let blank = |separator| ItemKind::Gap {
            separator,
            split: Some(1),
        };
        let head: Vec<(ItemKind, TextRange, u32)> = items[2..8]
            .iter()
            .map(|item| (item.kind, item.range, item.lines))
            .collect();
        assert_eq!(
            head,
            [
                (row(0), TextRange::new(3, 6), 1),
                (row(1), TextRange::new(7, 14), 2),
                (blank(true), TextRange::new(15, 16), 1),
                (blank(false), TextRange::new(16, 17), 1),
                (row(2), TextRange::new(17, 21), 1),
                (row(3), TextRange::new(22, 25), 1),
            ]
        );
        assert_eq!(items[6].kind.split(), Some(1));
        assert_eq!(items[4].kind.split(), Some(1));
        assert_eq!(items[0].kind.split(), None);
        // "p", its blank line, the rows with two blank lines, the blank line behind the list, "q"
        // and the empty last line.
        assert_eq!(items.len(), 2 + MAX_WHOLE_LIST + 1 + 2 + 3);

        // A list the renderer cannot split and a shorter one are laid out as a whole.
        let whole = |doc: &Document, splits: bool| {
            build_items(doc, &[], &|_| splits)
                .iter()
                .all(|item| item.kind.split().is_none())
        };
        assert!(whole(&doc, false));
        let short = Document::new(&"- x\n".repeat(MAX_WHOLE_LIST));
        assert!(whole(&short, true));
    }
}
