//! Bullet, numbered and task lists.
//!
//! The marker of an item is a filled dot at the top level, a ring one level deeper, a filled
//! square below that, then the cycle repeats; numbers are right-aligned in a column as wide as
//! the widest number; a task item shows a rounded checkbox instead (checked text is muted, never
//! struck through).

use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use ssw_core::markdown::ast::{Block, BlockKind, ListDelimiter};
use ssw_core::text::TextRange;

use crate::canvas::Canvas;
use crate::editor::block::{BlockCx, BlockLayout, BlockPaintCx, BlockRows, RowRenderer};
use crate::editor::config::EditorStrings;
use crate::text::{TextLayout, TextStyle};

use super::item::{self, ItemSpec, Shape};
use super::stack::{
    self, Spec, Stack, forward_backdrop, forward_geometry, forward_links, forward_task_box,
};
use super::{BlockStrings, Ctx, style};

/// A list: a stack of item layouts.
struct ListLayout {
    stack: Stack,
    label: String,
}

impl BlockLayout for ListLayout {
    fn height(&self) -> f32 {
        self.stack.bottom()
    }

    fn paint(&self, cx: &BlockPaintCx<'_>, canvas: &mut dyn Canvas) {
        self.stack.paint(cx, canvas);
    }

    forward_backdrop!(stack);
    forward_geometry!(stack);
    forward_task_box!(stack);
    forward_links!(stack);

    fn access_label(&self, _strings: &EditorStrings) -> String {
        self.label.clone()
    }
}

/// The items of a list block; a stray list item is a list of its own.
fn items(block: &Block) -> &[Block] {
    match block.kind {
        BlockKind::List { .. } => block.children.as_slice(),
        _ => std::slice::from_ref(block),
    }
}

/// The layout of a list block (a stray list item is laid out as a one-item list).
pub(super) fn measure(ctx: &Ctx<'_>, block: &Block) -> Box<dyn BlockLayout> {
    let shared = Shared::new(ctx, block, |style, numbering, count| {
        (0..count)
            .map(|index| numbering.layout(ctx.cx, style, index).size().width)
            .fold(0.0, f32::max)
    });
    layout(ctx, block, &shared, 0..items(block).len(), block.range)
}

/// Lays out the items `rows` of the list `block`, which cover the source `range`.
fn layout(
    ctx: &Ctx<'_>,
    block: &Block,
    shared: &Shared,
    rows: Range<usize>,
    range: TextRange,
) -> Box<dyn BlockLayout> {
    let cx = ctx.cx;
    let first = rows.start;
    let list_ctx = Ctx {
        color: cx.theme.tokens.text,
        shown: ctx.shown || cx.reveal.touches(block.range),
        ..*ctx
    };
    let stack = stack::build(
        &list_ctx,
        &Spec {
            children: &items(block)[rows],
            from: block.range.start,
            first_gap_line: cx.buffer.line_of(range.start),
            until: range.end,
            x: 0.0,
            y: 0.0,
            width: cx.width,
            show_prefix: list_ctx.shown,
        },
        &|item_ctx, index, item| measure_item(item_ctx, first + index, item, shared),
    );
    Box::new(ListLayout {
        stack,
        label: shared.label.clone(),
    })
}

/// Lays the items of long lists out one by one.
pub(super) struct ListRenderer {
    strings: Rc<BlockStrings>,
    widest: RefCell<WidestNumbers>,
}

impl ListRenderer {
    pub(super) fn new(strings: Rc<BlockStrings>) -> Self {
        Self {
            strings,
            widest: RefCell::default(),
        }
    }
}

impl RowRenderer for ListRenderer {
    fn rows(&self, cx: &BlockCx<'_>, block: &Block) -> Rc<dyn BlockRows> {
        let ctx = Ctx::top(cx, &self.strings);
        let shared = Shared::new(&ctx, block, |style, numbering, count| {
            let mut widest = self.widest.borrow_mut();
            widest.of_first(cx, style, numbering, count)
        });
        Rc::new(ListRows {
            strings: Rc::clone(&self.strings),
            shared,
        })
    }
}

/// The items of one long list.
struct ListRows {
    strings: Rc<BlockStrings>,
    shared: Shared,
}

impl BlockRows for ListRows {
    fn measure(
        &self,
        cx: &BlockCx<'_>,
        block: &Block,
        rows: Range<usize>,
        range: TextRange,
    ) -> Box<dyn BlockLayout> {
        let ctx = Ctx::top(cx, &self.strings);
        layout(&ctx, block, &self.shared, rows, range)
    }
}

/// The numbers of an ordered list.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Numbering {
    start: usize,
    delimiter: ListDelimiter,
}

impl Numbering {
    /// The number of item `index`.
    fn layout(self, cx: &BlockCx<'_>, style: &TextStyle, index: usize) -> Box<dyn TextLayout> {
        let number = format!("{}{}", self.start + index, self.delimiter.as_char());
        cx.text.layout(&number, style, &[], &[], f32::INFINITY)
    }
}

/// The width of the widest of the first numbers of a list, for every count of them that was asked
/// for: a list that grows by an item measures one number and not all of them again.
#[derive(Default)]
struct WidestNumbers {
    /// What `widths` belongs to.
    key: Option<(TextStyle, Numbering)>,
    /// The width of the widest of the first `n + 1` numbers.
    widths: Vec<f32>,
}

impl WidestNumbers {
    /// The width of the widest of the first `count` numbers; `count` is not zero.
    fn of_first(
        &mut self,
        cx: &BlockCx<'_>,
        style: &TextStyle,
        numbering: Numbering,
        count: usize,
    ) -> f32 {
        let key = Some((style.clone(), numbering));
        if self.key != key {
            self.key = key;
            self.widths.clear();
        }
        let mut widest = self.widths.last().copied().unwrap_or(0.0);
        for index in self.widths.len()..count {
            widest = widest.max(numbering.layout(cx, style, index).size().width);
            self.widths.push(widest);
        }
        self.widths[count - 1]
    }
}

/// What every item of one list shares.
struct Shared {
    /// The numbers of an ordered list.
    numbering: Option<Numbering>,
    text_style: TextStyle,
    /// Width of the marker column.
    col: f32,
    label: String,
}

impl Shared {
    /// What the items of the list `block` share. `widest` measures the widest of the first
    /// numbers of an ordered list; it is given their style and count.
    fn new(
        ctx: &Ctx<'_>,
        block: &Block,
        widest: impl FnOnce(&TextStyle, Numbering, usize) -> f32,
    ) -> Self {
        let cx = ctx.cx;
        let items = items(block);
        let numbering = match &block.kind {
            BlockKind::List {
                ordered: true,
                start,
                delimiter,
                ..
            } => Some(Numbering {
                start: *start as usize,
                delimiter: *delimiter,
            }),
            _ => None,
        };
        let body = cx.config.body_size();
        let text_style = style(cx, &cx.config.text_font, body);
        let widest = numbering.map_or(0.0, |numbering| widest(&text_style, numbering, items.len()));
        let tasks = items
            .iter()
            .any(|item| matches!(item.kind, BlockKind::ListItem { task: Some(_), .. }));
        let label = if tasks {
            ctx.strings.task_list.clone()
        } else if numbering.is_some() {
            ctx.strings.numbered_list.clone()
        } else {
            ctx.strings.bullet_list.clone()
        };
        Self {
            numbering,
            text_style,
            col: (1.5 * body).max(widest + 0.9 * body),
            label,
        }
    }
}

/// Lays out item `index` of a list.
fn measure_item(
    ctx: &Ctx<'_>,
    index: usize,
    item: &Block,
    shared: &Shared,
) -> Box<dyn BlockLayout> {
    let task = match &item.kind {
        BlockKind::ListItem { task: Some(t), .. } => Some(*t),
        _ => None,
    };
    let shape = match (task, shared.numbering) {
        (Some(task), _) => Shape::Check(task.checked),
        (None, Some(numbering)) => {
            Shape::Number(numbering.layout(ctx.cx, &shared.text_style, index))
        }
        (None, None) => match ctx.depth % 3 {
            0 => Shape::Dot,
            1 => Shape::Ring,
            _ => Shape::Square,
        },
    };
    Box::new(item::measure(
        ctx,
        ItemSpec {
            block: item,
            shape,
            col: shared.col,
            checkbox: task.map(|task| task.checkbox),
            checked: task.is_some_and(|task| task.checked),
            label: shared.label.clone(),
        },
    ))
}
