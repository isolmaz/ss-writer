//! One item of a list (or a footnote definition): a marker column and the child blocks beside
//! it.
//!
//! While the caret is not in the item's first block, the marker source (`- `, `1. `, `- [ ] `,
//! `[^id]: `) is replaced by its rendering: a dot, ring or square, a right-aligned number, a
//! rounded checkbox or the footnote label. While the caret touches the first block, or with
//! *Auto-hide Markdown* off, the source shows dimmed instead and the content moves right by its
//! width.

use ssw_core::markdown::ast::Block;
use ssw_core::text::TextRange;

use crate::canvas::{Canvas, IconFont};
use crate::editor::block::{BlockLayout, BlockPaintCx, TaskBox};
use crate::editor::config::EditorStrings;
use crate::geometry::{Color, CornerRadii, Point, Rect};
use crate::text::TextLayout;

use super::stack::{self, Spec, Stack, forward_backdrop, forward_links};
use super::{Ctx, MIN_WIDTH, composed_paragraph, style};

/// How the marker of an item is drawn while its source is hidden.
pub(super) enum Shape {
    Dot,
    Ring,
    Square,
    /// An ordered-list number, right-aligned in the marker column.
    Number(Box<dyn TextLayout>),
    /// A task checkbox; `true` when checked.
    Check(bool),
    /// A footnote label, right-aligned in the marker column.
    Label(Box<dyn TextLayout>),
}

/// The marker column of an item.
struct Marker {
    /// The source bytes of the zone: from the item start to the first child.
    zone: TextRange,
    shape: Shape,
    /// The `[ ]` / `[x]` source of a task.
    checkbox: Option<TextRange>,
    /// The dimmed source of the zone, laid out on one line.
    raw: Option<Box<dyn TextLayout>>,
    /// Replaces the colors of the shape while it is selected in high contrast, where they cannot
    /// be read on the selection fill.
    on_selection: Option<Color>,
    /// Width of the column the content is moved right by.
    width: f32,
    /// The marker column of the shapes (without the room the raw source needs).
    col: f32,
    line: f32,
    body: f32,
}

impl Marker {
    /// The rectangle of the drawn checkbox.
    fn box_rect(&self) -> Rect {
        let side = (0.95 * self.body).max(8.0);
        Rect::new(
            self.col - 0.4 * self.body - side,
            (self.line - side) / 2.0,
            side,
            side,
        )
    }

    fn task_box(&self) -> Option<TaskBox> {
        let checkbox = self.checkbox?;
        let rect = match &self.raw {
            // The source is one unwrapped line, so the checkbox is the span between its
            // carets.
            Some(raw) => {
                let from = raw.caret_rect(checkbox.start - self.zone.start, false);
                let to = raw.caret_rect(checkbox.end - self.zone.start, false);
                Rect::new(from.x, from.y, to.x - from.x, from.height)
            }
            None => self.box_rect(),
        };
        Some(TaskBox {
            rect: rect.outset(crate::geometry::Insets::uniform(2.0)),
            offset: checkbox.start,
        })
    }

    fn paint(&self, cx: &BlockPaintCx<'_>, canvas: &mut dyn Canvas) {
        let tokens = &cx.theme.tokens;
        if let Some(raw) = &self.raw {
            canvas.draw_text_layout(raw.as_ref(), Point::ZERO, tokens.marker);
            return;
        }
        let color = |own: Color| self.on_selection.unwrap_or(own);
        let center_x = self.col / 2.0;
        let center_y = self.line / 2.0;
        match &self.shape {
            Shape::Dot => {
                let diameter = 0.32 * self.body;
                canvas.fill_rounded_rect(
                    Rect::new(
                        center_x - diameter / 2.0,
                        center_y - diameter / 2.0,
                        diameter,
                        diameter,
                    ),
                    CornerRadii::uniform(diameter / 2.0),
                    color(tokens.accent),
                );
            }
            Shape::Ring => {
                let diameter = 0.4 * self.body;
                canvas.stroke_rounded_rect(
                    Rect::new(
                        center_x - diameter / 2.0,
                        center_y - diameter / 2.0,
                        diameter,
                        diameter,
                    ),
                    CornerRadii::uniform(diameter / 2.0),
                    color(tokens.accent),
                    1.3,
                );
            }
            Shape::Square => {
                let side = 0.3 * self.body;
                canvas.fill_rect(
                    Rect::new(center_x - side / 2.0, center_y - side / 2.0, side, side),
                    color(tokens.accent),
                );
            }
            Shape::Number(layout) => {
                let x = self.col - 0.4 * self.body - layout.size().width;
                let color = color(tokens.text_muted);
                canvas.draw_text_layout(layout.as_ref(), Point::new(x, 0.0), color);
            }
            Shape::Label(layout) => {
                let x = self.col - 0.4 * self.body - layout.size().width;
                canvas.draw_text_layout(layout.as_ref(), Point::new(x, 0.0), color(tokens.link));
            }
            Shape::Check(checked) => {
                let rect = self.box_rect();
                let radii = CornerRadii::uniform(4.0);
                if *checked {
                    canvas.fill_rounded_rect(rect, radii, tokens.accent);
                    canvas.draw_icon(
                        '\u{E73E}',
                        IconFont::SegoeFluent,
                        rect.height * 0.75,
                        tokens.accent_text_on,
                        rect.center(),
                    );
                } else {
                    canvas.stroke_rounded_rect(rect, radii, color(tokens.text_muted), 1.5);
                }
            }
        }
    }

    /// The source offset a click at `point` in the marker column goes to.
    fn hit(&self, point: Point) -> usize {
        match &self.raw {
            Some(raw) => {
                let hit = raw.hit_test_point(point);
                (self.zone.start + hit.insertion_offset()).min(self.zone.end)
            }
            None => self.zone.end,
        }
    }

    fn caret(&self, offset: usize) -> Rect {
        match &self.raw {
            Some(raw) => {
                let at = offset.saturating_sub(self.zone.start).min(self.zone.len());
                raw.caret_rect(at, false)
            }
            None => Rect::new(self.width, 0.0, 0.0, self.line),
        }
    }

    fn selection(&self, range: TextRange) -> Vec<Rect> {
        let Some(part) = range.intersection(self.zone) else {
            return Vec::new();
        };
        match &self.raw {
            Some(raw) => raw.range_rects(part.start - self.zone.start..part.end - self.zone.start),
            None => vec![Rect::new(0.0, 0.0, self.width, self.line)],
        }
    }
}

/// What [`measure`] needs to know about an item.
pub(super) struct ItemSpec<'a> {
    pub block: &'a Block,
    pub shape: Shape,
    /// Width of the marker column of the shapes.
    pub col: f32,
    /// The `[ ]` / `[x]` source of a task item.
    pub checkbox: Option<TextRange>,
    /// The task is done: its text is muted.
    pub checked: bool,
    /// Accessible description.
    pub label: String,
}

/// The layout of one item.
pub(super) struct ItemLayout {
    marker: Marker,
    stack: Stack,
    range: TextRange,
    /// Where the first child starts (the end of the marker zone).
    content_start: usize,
    height: f32,
    label: String,
}

/// Lays the item described by `spec` out in `ctx.cx.width`.
pub(super) fn measure(ctx: &Ctx<'_>, spec: ItemSpec<'_>) -> ItemLayout {
    let cx = ctx.cx;
    let block = spec.block;
    let tokens = &cx.theme.tokens;
    let body = cx.config.body_size();
    let line = cx.config.line_px();
    let content_start = block
        .children
        .first()
        .map_or(block.range.end, |child| child.range.start)
        .max(block.range.start);
    let zone = TextRange::new(block.range.start, content_start);
    let lead = block.children.first().map_or(block.range, |child| {
        TextRange::new(block.range.start, child.range.end)
    });
    let raw = cx.reveal.touches(lead).then(|| {
        let text = cx.buffer.slice(zone);
        let base = style(cx, &cx.config.text_font, body);
        let styles = cx.reveal.selection_styles(zone, tokens, &base);
        cx.text.layout(&text, &base, &styles, &[], f32::INFINITY)
    });
    let width = raw.as_ref().map_or(spec.col, |raw| {
        let advance = raw
            .size()
            .width
            .max(raw.caret_rect(raw.text().len(), false).x);
        spec.col.max(advance + 0.3 * body)
    });
    let marker = Marker {
        zone,
        shape: spec.shape,
        checkbox: spec.checkbox,
        raw,
        on_selection: cx.reveal.selection_color(zone, tokens),
        width,
        col: spec.col,
        line,
        body,
    };
    let item_ctx = Ctx {
        depth: ctx.depth + 1,
        color: if spec.checked {
            tokens.text_muted
        } else {
            tokens.text
        },
        ..*ctx
    };
    let composed = if block.children.is_empty() {
        let line = cx.buffer.line_range(cx.buffer.line_of(content_start));
        composed_paragraph(cx, TextRange::new(content_start, line.end))
    } else {
        None
    };
    let children = composed
        .as_ref()
        .map_or(block.children.as_slice(), std::slice::from_ref);
    let stack = stack::build(
        &item_ctx,
        &Spec {
            children,
            from: content_start,
            first_gap_line: cx.buffer.line_of(block.range.start) + 1,
            until: block.range.end,
            x: marker.width,
            y: 0.0,
            width: (cx.width - marker.width).max(MIN_WIDTH),
            show_prefix: ctx.shown,
        },
        &|child_ctx, _, child| super::measure_block(child_ctx, child),
    );
    let height = stack.bottom().max(line);
    ItemLayout {
        marker,
        stack,
        range: block.range,
        content_start,
        height,
        label: spec.label,
    }
}

impl BlockLayout for ItemLayout {
    fn height(&self) -> f32 {
        self.height
    }

    fn paint(&self, cx: &BlockPaintCx<'_>, canvas: &mut dyn Canvas) {
        self.marker.paint(cx, canvas);
        self.stack.paint(cx, canvas);
    }

    forward_backdrop!(stack);

    fn hit_test(&self, point: Point) -> usize {
        if point.x < self.marker.width && point.y < self.marker.line {
            return self.marker.hit(point);
        }
        self.stack.hit_test(point)
    }

    fn caret_rect(&self, offset: usize) -> Rect {
        if offset < self.content_start {
            self.marker.caret(offset)
        } else {
            self.stack.caret_rect(offset)
        }
    }

    fn selection_rects(&self, range: TextRange) -> Vec<Rect> {
        let mut rects = self.marker.selection(range);
        rects.extend(self.stack.selection_rects(range));
        rects
    }

    fn line_range(&self, offset: usize) -> TextRange {
        let line = self.stack.line_range(offset.max(self.content_start));
        if line.start <= self.content_start {
            TextRange::new(self.range.start, line.end.max(self.range.start))
        } else {
            line
        }
    }

    fn task_box_at(&self, point: Point) -> Option<TaskBox> {
        if let Some(found) = self.marker.task_box()
            && found.rect.contains(point)
        {
            return Some(found);
        }
        self.stack.task_box_at(point)
    }

    forward_links!(stack);

    fn access_label(&self, _strings: &EditorStrings) -> String {
        self.label.clone()
    }
}
