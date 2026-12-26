//! Rows of labelled controls: the layout, painting, input routing and accessibility shared by
//! the Settings pages and the export dialog.
//!
//! A [`Form`] is laid out in *content coordinates*: the owner passes the rectangle the form
//! starts at and receives the height it needs, then paints and routes events with the same
//! coordinates (a scrolling owner translates by its offset, as `ScrollView` does). A text row
//! always reserves the line under its control where a validation error appears, so showing or
//! clearing an error moves nothing. Only an error too long for the control column wraps and makes
//! its row taller.

use crate::access::{AccessAction, AccessNode, AccessTree, Role};
use crate::canvas::{Canvas, Dash};
use crate::geometry::{Point, Rect, Size};
use crate::input::{Event, PointerEvent, PointerEventKind, WheelEvent};
use crate::widget::{
    AccessCx, EventCx, EventResult, FocusManager, LayoutCx, PaintCx, Widget, WidgetId,
};
use crate::widgets::anim::Motion;
use crate::widgets::button::Button;
use crate::widgets::combo::ComboBox;
use crate::widgets::scroll::{Axis, BAR_WIDTH, ScrollBar};
use crate::widgets::slider::Slider;
use crate::widgets::textbox::TextBox;
use crate::widgets::toggle::ToggleSwitch;
use crate::widgets::{CONTROL_HEIGHT, Control, FONT_SIZE, ui_style};

/// Horizontal padding of the form.
pub(crate) const PAD: f32 = 24.0;
/// Gap between the label column and the control column.
const COLUMN_GAP: f32 = 16.0;
/// Width of the control column.
const CONTROL_WIDTH: f32 = 260.0;
/// Shortest row.
const ROW_MIN_HEIGHT: f32 = 52.0;
/// Vertical padding inside a row.
const ROW_PAD: f32 = 10.0;
/// Em size of the explanation under a label.
const HINT_SIZE: f32 = 12.0;
/// Em size of a validation message.
const ERROR_SIZE: f32 = 12.0;
/// Gap between a text box and its validation message.
const ERROR_GAP: f32 = 2.0;
/// Height reserved for the validation message.
const ERROR_LINE: f32 = 16.0;
/// Gap between a text box and its Browse button.
const ACCESSORY_GAP: f32 = 8.0;
/// Width reserved for the value shown beside a slider.
const SLIDER_LABEL_WIDTH: f32 = 56.0;
/// Space kept below an open drop-down that reaches past the last row.
const POPUP_MARGIN: f32 = 8.0;

/// The control of a row. The combo box is boxed: it carries its popup list and would make every
/// other row as large as itself.
#[derive(Debug)]
pub(crate) enum Input {
    Toggle(ToggleSwitch),
    Choice(Box<ComboBox>),
    Text(TextBox),
    /// A slider whose value is shown as `labels[value]` (one entry per integer value).
    Slider {
        slider: Slider,
        labels: Vec<String>,
    },
    Button(Button),
}

impl Input {
    fn control(&self) -> &dyn Control {
        match self {
            Input::Toggle(control) => control,
            Input::Choice(control) => control.as_ref(),
            Input::Text(control) => control,
            Input::Slider { slider, .. } => slider,
            Input::Button(control) => control,
        }
    }

    fn control_mut(&mut self) -> &mut dyn Control {
        match self {
            Input::Toggle(control) => control,
            Input::Choice(control) => control.as_mut(),
            Input::Text(control) => control,
            Input::Slider { slider, .. } => slider,
            Input::Button(control) => control,
        }
    }

    fn set_enabled(&mut self, enabled: bool) {
        match self {
            Input::Toggle(control) => control.set_enabled(enabled),
            Input::Choice(control) => control.set_enabled(enabled),
            Input::Text(control) => control.set_enabled(enabled),
            Input::Slider { slider, .. } => slider.set_enabled(enabled),
            Input::Button(control) => control.set_enabled(enabled),
        }
    }

    fn with_id(self, id: WidgetId) -> Self {
        match self {
            Input::Toggle(control) => Input::Toggle(control.with_id(id)),
            Input::Choice(control) => Input::Choice(Box::new(control.with_id(id))),
            Input::Text(control) => Input::Text(control.with_id(id)),
            Input::Slider { slider, labels } => Input::Slider {
                slider: slider.with_id(id),
                labels,
            },
            Input::Button(control) => Input::Button(control.with_id(id)),
        }
    }
}

/// What the user did to a row's control.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Change {
    Toggled(bool),
    Selected(usize),
    /// The text of a text box after an edit.
    Edited(String),
    Slid(f64),
    /// Enter in a text box.
    Submitted,
    /// A button row was activated.
    Pressed,
    /// The Browse button beside a text box was activated.
    Accessory,
}

/// A labelled control.
#[derive(Debug)]
pub(crate) struct Row<K> {
    key: K,
    label: String,
    hint: Option<String>,
    input: Input,
    accessory: Option<Button>,
    error: Option<String>,
    error_id: WidgetId,
    // Geometry in content coordinates, set by `Form::layout`.
    rect: Rect,
    control_rect: Rect,
    /// Where the validation message goes: under the control, as wide as the control column.
    error_rect: Rect,
    label_origin: Point,
    hint_origin: Point,
    label_width: f32,
}

impl<K> Row<K> {
    /// A row labelled `label` (drawn by the form, except for toggles which draw their own).
    pub(crate) fn new(key: K, label: String, hint: Option<String>, input: Input) -> Self {
        Self {
            key,
            label,
            hint,
            input,
            accessory: None,
            error: None,
            error_id: WidgetId::allocate(),
            rect: Rect::ZERO,
            control_rect: Rect::ZERO,
            error_rect: Rect::ZERO,
            label_origin: Point::ZERO,
            hint_origin: Point::ZERO,
            label_width: 0.0,
        }
    }

    /// Adds a button beside the control (the Browse button of a folder).
    pub(crate) fn with_accessory(mut self, button: Button) -> Self {
        self.accessory = Some(button);
        self
    }

    fn is_toggle(&self) -> bool {
        matches!(self.input, Input::Toggle(_))
    }

    /// True for a row whose control can show a validation message under it.
    fn can_error(&self) -> bool {
        matches!(self.input, Input::Text(_))
    }
}

/// The horizontal split of a form.
#[derive(Debug, Clone, Copy)]
struct Columns {
    /// The width inside the padding.
    inner: f32,
    control: f32,
    label: f32,
}

impl Columns {
    /// The columns of a form `width` wide.
    fn of(width: f32) -> Self {
        let inner = (width - 2.0 * PAD).max(0.0);
        let control = CONTROL_WIDTH.min(inner / 2.0);
        Self {
            inner,
            control,
            label: (inner - control - COLUMN_GAP).max(0.0),
        }
    }
}

/// How tall a row is and how its texts stack.
#[derive(Debug, Clone, Copy)]
struct RowMetrics {
    height: f32,
    text_height: f32,
    label_height: f32,
    /// Height of the validation message, or of the line reserved for it.
    error_height: f32,
    /// Width the label and hint wrap at.
    text_width: f32,
}

impl RowMetrics {
    fn of<K>(cx: &LayoutCx, row: &Row<K>, columns: Columns) -> Self {
        let toggle = row.is_toggle();
        let text_width = if toggle { columns.inner } else { columns.label };
        let label_height = if toggle {
            CONTROL_HEIGHT
        } else {
            text_size(cx, &row.label, FONT_SIZE, text_width).height
        };
        let hint_height = row.hint.as_ref().map_or(0.0, |hint| {
            text_size(cx, hint, HINT_SIZE, text_width).height
        });
        let text_height = label_height + hint_height;
        let error_height = row.error.as_ref().map_or(ERROR_LINE, |error| {
            text_size(cx, error, ERROR_SIZE, columns.control)
                .height
                .max(ERROR_LINE)
        });
        let control_block = if row.can_error() {
            CONTROL_HEIGHT + ERROR_GAP + error_height
        } else {
            CONTROL_HEIGHT
        };
        Self {
            height: (2.0 * ROW_PAD + text_height.max(control_block)).max(ROW_MIN_HEIGHT),
            text_height,
            label_height,
            error_height,
            text_width,
        }
    }
}

/// A column of rows keyed by `K`.
#[derive(Debug)]
pub(crate) struct Form<K> {
    rows: Vec<Row<K>>,
    changes: Vec<(K, Change)>,
}

/// The size of `text` in the UI font of `size` DIPs, wrapped at `width`.
pub(crate) fn text_size(cx: &LayoutCx, text: &str, size: f32, width: f32) -> Size {
    cx.text
        .layout(text, &ui_style(cx.theme, size), &[], &[], width)
        .size()
}

/// Delivers `e` to `control` with a context for its id and gives it the keyboard when it asks
/// for it (a click on a text box or a drop-down). The host only knows the window, not which of
/// its controls was clicked, so the focus has to be granted here.
pub(crate) fn forward(control: &mut dyn Control, cx: &mut EventCx, e: &Event) -> EventResult {
    let id = control.id();
    let result = control.event(&mut cx.for_widget(id), e);
    if result.request_focus {
        cx.focus.focus(id);
    }
    EventResult {
        request_focus: false,
        ..result
    }
}

impl<K: Copy + PartialEq> Form<K> {
    pub(crate) fn new(rows: Vec<Row<K>>) -> Self {
        Self {
            rows,
            changes: Vec::new(),
        }
    }

    /// Gives the controls the ids they have in `old`, the same form before it was rebuilt: the
    /// keyboard and assistive technology stay on the control they are on.
    pub(crate) fn keep_ids(mut self, old: &Self) -> Self {
        self.rows = self
            .rows
            .into_iter()
            .zip(&old.rows)
            .map(|(mut row, old)| {
                row.input = row.input.with_id(old.input.control().id());
                row.accessory = row
                    .accessory
                    .zip(old.accessory.as_ref())
                    .map(|(button, old)| button.with_id(old.id()));
                row
            })
            .collect();
        self
    }

    /// Arranges every row below `bounds.origin()` over `bounds.width` and returns the height
    /// the form needs, an open drop-down included.
    pub(crate) fn layout(&mut self, cx: &mut LayoutCx, bounds: Rect) -> f32 {
        let inner_x = bounds.x + PAD;
        let columns = Columns::of(bounds.width);
        let Columns {
            inner: inner_width,
            control: column_width,
            ..
        } = columns;
        let column_x = inner_x + inner_width - column_width;
        let mut y = bounds.y;
        let mut total = 0.0;
        for row in &mut self.rows {
            let toggle = row.is_toggle();
            let can_error = row.can_error();
            let RowMetrics {
                height,
                text_height,
                label_height,
                error_height,
                text_width,
            } = RowMetrics::of(cx, row, columns);
            let text_top = y + (height - text_height) / 2.0;
            row.label_origin = Point::new(inner_x, text_top);
            row.hint_origin = Point::new(inner_x, text_top + label_height);
            row.label_width = text_width;
            let id = row.input.control().id();
            if toggle {
                let size = row.input.control_mut().measure(
                    &mut cx.for_widget(id),
                    Size::new(inner_width, f32::INFINITY),
                );
                let rect = Rect::new(
                    inner_x,
                    text_top,
                    size.width.min(inner_width),
                    CONTROL_HEIGHT,
                );
                row.input
                    .control_mut()
                    .arrange(&mut cx.for_widget(id), rect);
                row.control_rect = rect;
            } else {
                let control_top = if can_error {
                    y + ROW_PAD
                } else {
                    y + (height - CONTROL_HEIGHT) / 2.0
                };
                let mut rect = Rect::new(column_x, control_top, column_width, CONTROL_HEIGHT);
                if let Some(button) = row.accessory.as_mut() {
                    let button_id = button.id();
                    let size = button.measure(&mut cx.for_widget(button_id), Size::UNBOUNDED);
                    let width = size.width.min(column_width / 2.0);
                    let button_rect =
                        Rect::new(rect.right() - width, control_top, width, CONTROL_HEIGHT);
                    button.arrange(&mut cx.for_widget(button_id), button_rect);
                    rect.width = (rect.width - width - ACCESSORY_GAP).max(0.0);
                }
                if matches!(row.input, Input::Slider { .. }) {
                    rect.width = (rect.width - SLIDER_LABEL_WIDTH).max(0.0);
                }
                row.input
                    .control_mut()
                    .arrange(&mut cx.for_widget(id), rect);
                row.control_rect = rect;
                row.error_rect = Rect::new(
                    column_x,
                    rect.bottom() + ERROR_GAP,
                    column_width,
                    error_height,
                );
            }
            row.rect = Rect::new(bounds.x, y, bounds.width, height);
            y += height;
            total += height;
        }
        let popup = self
            .open_popup()
            .map_or(0.0, |popup| popup.bottom() - bounds.y + POPUP_MARGIN);
        (total + PAD).max(popup)
    }

    /// The height [`layout`](Self::layout) returns for a form `width` wide with its drop-downs
    /// closed, without arranging anything.
    pub(crate) fn height(&self, cx: &LayoutCx, width: f32) -> f32 {
        let columns = Columns::of(width);
        self.rows
            .iter()
            .map(|row| RowMetrics::of(cx, row, columns).height)
            .sum::<f32>()
            + PAD
    }

    /// The ids of the controls and Browse buttons, in tab order.
    pub(crate) fn ids(&self) -> impl Iterator<Item = WidgetId> {
        self.rows.iter().flat_map(|row| {
            let accessory = row.accessory.as_ref().map(|button| button.id());
            std::iter::once(row.input.control().id()).chain(accessory)
        })
    }

    /// Draws the rows (content coordinates).
    pub(crate) fn paint(&self, cx: &PaintCx, canvas: &mut dyn Canvas) {
        let tokens = &cx.theme.tokens;
        for row in &self.rows {
            if !cx.needs_paint(row.rect) {
                continue;
            }
            canvas.stroke_line(
                Point::new(row.rect.x + PAD, row.rect.bottom() - 0.5),
                Point::new(row.rect.right() - PAD, row.rect.bottom() - 0.5),
                tokens.hairline,
                1.0,
                Dash::Solid,
            );
            let enabled = !is_disabled(&row.input);
            if !row.is_toggle() {
                let layout = cx.text.layout(
                    &row.label,
                    &ui_style(cx.theme, FONT_SIZE),
                    &[],
                    &[],
                    row.label_width,
                );
                let color = if enabled {
                    tokens.text
                } else {
                    tokens.text_disabled
                };
                canvas.draw_text_layout(layout.as_ref(), row.label_origin, color);
            }
            if let Some(hint) = &row.hint {
                let layout = cx.text.layout(
                    hint,
                    &ui_style(cx.theme, HINT_SIZE),
                    &[],
                    &[],
                    row.label_width,
                );
                canvas.draw_text_layout(layout.as_ref(), row.hint_origin, tokens.text_muted);
            }
            if let Some(error) = &row.error {
                let layout = cx.text.layout(
                    error,
                    &ui_style(cx.theme, ERROR_SIZE),
                    &[],
                    &[],
                    row.error_rect.width,
                );
                let origin = Point::new(
                    row.error_rect.right() - layout.size().width,
                    row.error_rect.y,
                );
                canvas.draw_text_layout(layout.as_ref(), origin, tokens.error);
            }
            if let Input::Slider { slider, labels } = &row.input {
                let index = slider.value().round().max(0.0) as usize;
                if let Some(text) = labels.get(index) {
                    let layout = cx.text.layout(
                        text,
                        &ui_style(cx.theme, FONT_SIZE),
                        &[],
                        &[],
                        f32::INFINITY,
                    );
                    let origin = Point::new(
                        row.control_rect.right() + ACCESSORY_GAP,
                        row.control_rect.y + (CONTROL_HEIGHT - layout.size().height) / 2.0,
                    );
                    canvas.draw_text_layout(layout.as_ref(), origin, tokens.text_muted);
                }
            }
            if let Input::Choice(combo) = &row.input {
                combo.paint_box(&cx.for_widget(combo.id()), canvas);
            } else {
                let control = row.input.control();
                control.paint(&cx.for_widget(control.id()), canvas);
            }
            if let Some(button) = &row.accessory {
                button.paint(&cx.for_widget(button.id()), canvas);
            }
        }
        // An open drop-down hangs over the rows below its box: it is drawn after all of them.
        for row in &self.rows {
            if let Input::Choice(combo) = &row.input {
                combo.paint_popup(&cx.for_widget(combo.id()), canvas);
            }
        }
    }

    /// The row whose combo box is open: while a popup is open it gets every pointer and wheel
    /// event so a click that dismisses it does not also reach the control below.
    fn open_combo(&self) -> Option<usize> {
        self.rows
            .iter()
            .position(|row| matches!(&row.input, Input::Choice(combo) if combo.is_open()))
    }

    /// Delivers `e` to the controls and collects what they report.
    pub(crate) fn event(&mut self, cx: &mut EventCx, e: &Event) -> EventResult {
        let exclusive = if matches!(e, Event::Pointer(_) | Event::Wheel(_)) {
            self.open_combo()
        } else {
            None
        };
        let mut result = EventResult::ignored();
        for (index, row) in self.rows.iter_mut().enumerate() {
            if exclusive.is_some_and(|open| open != index) {
                continue;
            }
            result = result.or(forward(row.input.control_mut(), cx, e));
            if let Some(button) = row.accessory.as_mut() {
                result = result.or(forward(button, cx, e));
            }
        }
        self.collect();
        result
    }

    fn collect(&mut self) {
        for row in &mut self.rows {
            let key = row.key;
            match &mut row.input {
                Input::Toggle(toggle) => {
                    if let Some(on) = toggle.take_changed() {
                        self.changes.push((key, Change::Toggled(on)));
                    }
                }
                Input::Choice(combo) => {
                    if let Some(index) = combo.take_changed() {
                        self.changes.push((key, Change::Selected(index)));
                    }
                }
                Input::Text(text) => {
                    if text.take_changed() {
                        self.changes
                            .push((key, Change::Edited(text.text().to_owned())));
                    }
                    if text.take_submitted() {
                        self.changes.push((key, Change::Submitted));
                    }
                }
                Input::Slider { slider, .. } => {
                    if let Some(value) = slider.take_changed() {
                        self.changes.push((key, Change::Slid(value)));
                    }
                }
                Input::Button(button) => {
                    if button.take_activated() {
                        self.changes.push((key, Change::Pressed));
                    }
                }
            }
            if let Some(button) = row.accessory.as_mut()
                && button.take_activated()
            {
                self.changes.push((key, Change::Accessory));
            }
        }
    }

    /// The changes since the last call, oldest first.
    pub(crate) fn take_changes(&mut self) -> Vec<(K, Change)> {
        std::mem::take(&mut self.changes)
    }

    /// Shows (or clears) the validation message of the row `key`.
    pub(crate) fn set_error(&mut self, key: K, message: Option<String>) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            row.error = message;
        }
    }

    /// The validation message of the row `key`.
    pub(crate) fn error(&self, key: K) -> Option<&str> {
        self.rows
            .iter()
            .find(|row| row.key == key)
            .and_then(|row| row.error.as_deref())
    }

    /// True when any row shows a validation message.
    pub(crate) fn has_error(&self) -> bool {
        self.rows.iter().any(|row| row.error.is_some())
    }

    /// Replaces the text of the text box of the row `key` without reporting a change.
    pub(crate) fn set_text(&mut self, key: K, text: &str) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key)
            && let Input::Text(text_box) = &mut row.input
        {
            text_box.set_text(text);
        }
    }

    /// Enables or disables the controls of the row `key`.
    pub(crate) fn set_enabled(&mut self, key: K, enabled: bool) {
        if let Some(row) = self.rows.iter_mut().find(|row| row.key == key) {
            row.input.set_enabled(enabled);
            if let Some(button) = row.accessory.as_mut() {
                button.set_enabled(enabled);
            }
        }
    }

    /// The bounds (content coordinates) of the row holding the focused control.
    pub(crate) fn focused_row(&self, focus: &FocusManager) -> Option<Rect> {
        self.rows
            .iter()
            .find(|row| {
                focus.is_focused(row.input.control().id())
                    || row
                        .accessory
                        .as_ref()
                        .is_some_and(|button| focus.is_focused(button.id()))
            })
            .map(|row| row.rect)
    }

    /// The bounds of the open combo box with its popup (content coordinates).
    pub(crate) fn open_popup(&self) -> Option<Rect> {
        self.rows.iter().find_map(|row| match &row.input {
            Input::Choice(combo) => combo
                .popup_bounds()
                .map(|popup| combo.bounds().union(popup)),
            _ => None,
        })
    }

    /// Describes the controls and validation messages in `out`, translated by `-offset` and
    /// flagged off-screen when outside `viewport`. Returns the ids to list as children of the
    /// page node.
    pub(crate) fn access(
        &self,
        cx: &AccessCx,
        out: &mut AccessTree,
        offset: Point,
        viewport: Rect,
    ) -> Vec<WidgetId> {
        let mut ids = Vec::new();
        for row in &self.rows {
            let accessory = row.accessory.as_ref().map(|button| button as &dyn Control);
            let controls =
                std::iter::once((row.input.control(), true)).chain(accessory.map(|b| (b, false)));
            for (control, described) in controls {
                let id = control.id();
                let mut sub = AccessTree::new(id);
                control.access(&cx.for_widget(id), &mut sub);
                for node in sub.nodes() {
                    let mut node = node.clone();
                    node.bounds = node.bounds.translate(-offset.x, -offset.y);
                    node.state.offscreen |= !node.bounds.intersects(viewport);
                    if node.id == id
                        && described
                        && let Some(hint) = &row.hint
                    {
                        node.description.clone_from(hint);
                    }
                    out.insert(node);
                }
                ids.push(id);
            }
            if let Some(error) = &row.error {
                let bounds = row.error_rect.translate(-offset.x, -offset.y);
                let mut node = AccessNode::new(row.error_id, Role::Text, error.clone(), bounds);
                node.state.offscreen = !bounds.intersects(viewport);
                out.insert(node);
                ids.push(row.error_id);
            }
        }
        ids
    }

    /// Carries out `a` on the control, or the row of an open drop-down, with id `cx.id` and
    /// collects the resulting changes.
    pub(crate) fn perform(&mut self, cx: &mut EventCx, a: &AccessAction) -> bool {
        let target = cx.id;
        let mut handled = false;
        for row in &mut self.rows {
            if let Input::Choice(combo) = &mut row.input
                && combo.perform_item(&mut cx.for_widget(target), target, a)
            {
                handled = true;
                break;
            }
            let control: Option<&mut dyn Control> = if row.input.control().id() == target {
                Some(row.input.control_mut())
            } else {
                row.accessory
                    .as_mut()
                    .filter(|button| button.id() == target)
                    .map(|button| button as &mut dyn Control)
            };
            if let Some(control) = control {
                handled = control.perform(&mut cx.for_widget(target), a);
                break;
            }
        }
        self.collect();
        handled
    }
}

/// A [`Form`] shown through a viewport that scrolls vertically: the Settings pages and the
/// export options.
///
/// The form is laid out in content coordinates that start at the viewport's origin. This type
/// clips painting to the viewport, translates painting, pointer and wheel input and access
/// bounds by the scroll offset, and scrolls the focused row and an open drop-down into view.
#[derive(Debug)]
pub(crate) struct FormScroll {
    bar: ScrollBar,
    viewport: Rect,
    /// The control focus was last revealed for.
    revealed_focus: Option<WidgetId>,
    popup_revealed: bool,
}

impl FormScroll {
    /// A scroller whose bar has the accessible name `name`.
    pub(crate) fn new(name: impl Into<String>, motion: Motion) -> Self {
        Self {
            bar: ScrollBar::new(Axis::Vertical, name).with_motion(motion),
            viewport: Rect::ZERO,
            revealed_focus: None,
            popup_revealed: false,
        }
    }

    /// Shows the top of the content again and forgets what was revealed (another page).
    pub(crate) fn reset(&mut self) {
        self.bar.model_mut().jump(0.0);
        self.revealed_focus = None;
        self.popup_revealed = false;
    }

    /// Places the viewport over content `content` tall and the bar along its right edge.
    pub(crate) fn arrange(&mut self, cx: &mut LayoutCx, viewport: Rect, content: f32) {
        self.viewport = viewport;
        self.bar.model_mut().set_extent(viewport.height, content);
        let id = self.bar.id();
        self.bar.arrange(
            &mut cx.for_widget(id),
            Rect::new(
                viewport.right() - BAR_WIDTH,
                viewport.y,
                BAR_WIDTH,
                viewport.height,
            ),
        );
    }

    /// Draws `form` clipped to the viewport and the bar over it.
    pub(crate) fn paint<K: Copy + PartialEq>(
        &self,
        cx: &PaintCx,
        canvas: &mut dyn Canvas,
        form: &Form<K>,
    ) {
        let offset = self.bar.offset();
        canvas.push_clip_rect(self.viewport);
        canvas.save();
        canvas.translate(0.0, -offset);
        let mut content = *cx;
        content.damage = cx.damage.map(|damage| damage.translate(0.0, offset));
        form.paint(&content, canvas);
        canvas.restore();
        canvas.pop_clip();
        self.bar.paint(&cx.for_widget(self.bar.id()), canvas);
    }

    /// A position of the window in content coordinates.
    fn content_point(&self, position: Point) -> Point {
        Point::new(position.x, position.y + self.bar.offset())
    }

    /// Routes `e` to the bar and the controls of `form`: pointer and wheel positions are
    /// translated into content coordinates, pointer events outside the viewport reach the
    /// controls only while one holds the pointer, a drop-down is open or the pointer leaves,
    /// and a wheel the controls do not use scrolls the content.
    pub(crate) fn event<K: Copy + PartialEq>(
        &mut self,
        cx: &mut EventCx,
        form: &mut Form<K>,
        e: &Event,
    ) -> EventResult {
        let bar_id = self.bar.id();
        match e {
            Event::Pointer(pointer) => {
                let bar = self.bar.event(&mut cx.for_widget(bar_id), e);
                if self.bar.take_changed() {
                    cx.invalidate(self.viewport);
                }
                if bar.handled {
                    return bar;
                }
                let owner = cx.capture.owner();
                let captured = owner.is_some() && form.ids().any(|id| owner == Some(id));
                let inside = self.viewport.contains(pointer.position);
                let leaving = pointer.kind == PointerEventKind::Leave;
                if !(inside || captured || leaving || form.open_popup().is_some()) {
                    return EventResult::ignored();
                }
                let moved = Event::Pointer(PointerEvent {
                    position: self.content_point(pointer.position),
                    ..*pointer
                });
                form.event(cx, &moved)
            }
            Event::Wheel(wheel) => {
                if !self.viewport.contains(wheel.position) {
                    return EventResult::ignored();
                }
                let moved = Event::Wheel(WheelEvent {
                    position: self.content_point(wheel.position),
                    ..*wheel
                });
                let inner = form.event(cx, &moved);
                if inner.handled {
                    return inner;
                }
                if self.bar.wheel(&mut cx.for_widget(bar_id), wheel) {
                    self.bar.take_changed();
                    cx.invalidate(self.viewport);
                    EventResult::handled()
                } else {
                    EventResult::ignored()
                }
            }
            Event::AnimationFrame(now) => {
                if self.bar.animate(&mut cx.for_widget(bar_id), *now) {
                    cx.invalidate(self.viewport);
                }
                form.event(cx, e)
            }
            _ => form.event(cx, e),
        }
    }

    /// Scrolls so the focused control and an open drop-down are visible, once per change of
    /// focus or popup (so the user's own scrolling is never undone).
    pub(crate) fn reveal<K: Copy + PartialEq>(&mut self, cx: &mut EventCx, form: &Form<K>) {
        let focused = cx.focus.focused();
        let focus_row = if focused == self.revealed_focus {
            None
        } else {
            form.focused_row(cx.focus)
        };
        let popup = form.open_popup();
        let reveal_popup = popup.is_some() != self.popup_revealed;
        self.revealed_focus = focused;
        self.popup_revealed = popup.is_some();
        for rect in focus_row.into_iter().chain(popup.filter(|_| reveal_popup)) {
            let top = rect.top() - self.viewport.y;
            let bottom = rect.bottom() - self.viewport.y;
            let model = self.bar.model_mut();
            // A drop-down that just opened can reach past the content of the last layout.
            let content = model.content().max(bottom + POPUP_MARGIN);
            model.set_extent(self.viewport.height, content);
            if model.ensure_visible(top, bottom) {
                cx.invalidate(self.viewport);
            }
        }
    }

    /// Describes `form` (translated by the scroll offset, flagged off-screen outside the
    /// viewport) and, while the content is taller than the viewport, the bar. Returns the ids
    /// to list as children of the owner's node.
    pub(crate) fn access<K: Copy + PartialEq>(
        &self,
        cx: &AccessCx,
        out: &mut AccessTree,
        form: &Form<K>,
    ) -> Vec<WidgetId> {
        let offset = Point::new(0.0, self.bar.offset());
        let mut ids = form.access(cx, out, offset, self.viewport);
        if self.bar.model().is_scrollable() {
            let id = self.bar.id();
            self.bar.access(&cx.for_widget(id), out);
            ids.push(id);
        }
        ids
    }

    /// Carries out `a` on the bar or the control of `form` with id `cx.id`.
    pub(crate) fn perform<K: Copy + PartialEq>(
        &mut self,
        cx: &mut EventCx,
        form: &mut Form<K>,
        a: &AccessAction,
    ) -> bool {
        let target = cx.id;
        if target == self.bar.id() {
            let performed = self.bar.perform(&mut cx.for_widget(target), a);
            if performed {
                self.bar.take_changed();
                cx.invalidate(self.viewport);
            }
            performed
        } else {
            form.perform(cx, a)
        }
    }
}

/// True when the control of an input is disabled.
fn is_disabled(input: &Input) -> bool {
    match input {
        Input::Toggle(control) => !control.is_enabled(),
        Input::Choice(control) => !control.is_enabled(),
        Input::Text(control) => !control.is_enabled(),
        Input::Slider { slider, .. } => !slider.is_enabled(),
        Input::Button(control) => !control.is_enabled(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::canvas::{DrawOp, RecordingCanvas};
    use crate::geometry::Color;
    use crate::widgets::button::ButtonKind;
    use crate::widgets::testkit::Harness;

    fn button_form() -> Form<u8> {
        let row = |key: u8, label: &str, button: &str| {
            Row::new(
                key,
                label.to_owned(),
                None,
                Input::Button(Button::new(ButtonKind::Standard, button)),
            )
        };
        Form::new(vec![
            row(1, "First action", "Run"),
            row(2, "Second action", "Stop"),
        ])
    }

    fn laid_out(harness: &mut Harness, form: &mut Form<u8>) {
        let mut cx = LayoutCx::new(
            WidgetId::allocate(),
            &harness.theme,
            1.0,
            &harness.engine,
            &mut harness.focus,
            &mut harness.requests,
        );
        form.layout(&mut cx, Rect::new(0.0, 0.0, 600.0, 400.0));
    }

    fn label_color(harness: &Harness, form: &Form<u8>, label: &str) -> Option<Color> {
        let cx = PaintCx::new(
            WidgetId::allocate(),
            &harness.theme,
            1.0,
            &harness.engine,
            &harness.focus,
            &harness.capture,
            None,
        );
        let mut canvas = RecordingCanvas::new();
        form.paint(&cx, &mut canvas);
        canvas.ops().find_map(|op| match op {
            DrawOp::Text { text, color, .. } if text == label => Some(*color),
            _ => None,
        })
    }

    #[test]
    fn a_disabled_button_row_draws_its_label_dimmed() {
        let mut harness = Harness::new();
        let mut form = button_form();
        laid_out(&mut harness, &mut form);
        let tokens = harness.theme.tokens;
        assert_eq!(
            label_color(&harness, &form, "First action"),
            Some(tokens.text)
        );
        form.set_enabled(1, false);
        assert_eq!(
            label_color(&harness, &form, "First action"),
            Some(tokens.text_disabled)
        );
        assert_eq!(
            label_color(&harness, &form, "Second action"),
            Some(tokens.text)
        );
        form.set_enabled(1, true);
        assert_eq!(
            label_color(&harness, &form, "First action"),
            Some(tokens.text)
        );
    }

    #[test]
    fn enabling_an_unknown_row_changes_nothing() {
        let mut harness = Harness::new();
        let mut form = button_form();
        laid_out(&mut harness, &mut form);
        form.set_enabled(99, false);
        let tokens = harness.theme.tokens;
        for label in ["First action", "Second action"] {
            assert_eq!(label_color(&harness, &form, label), Some(tokens.text));
        }
    }

    #[test]
    fn a_wheel_over_an_open_drop_down_scrolls_its_list_not_the_page() {
        let items = (0..12).map(|index| format!("Font {index}")).collect();
        let mut form = Form::new(vec![Row::new(
            1u8,
            "Font".to_owned(),
            None,
            Input::Choice(Box::new(ComboBox::new("Font", items, Some(0)))),
        )]);
        let mut harness = Harness::new();
        laid_out(&mut harness, &mut form);
        let mut scroll = FormScroll::new("Page", Motion::reduced());
        let viewport = Rect::new(0.0, 0.0, 600.0, 400.0);
        {
            let mut cx = LayoutCx::new(
                WidgetId::allocate(),
                &harness.theme,
                1.0,
                &harness.engine,
                &mut harness.focus,
                &mut harness.requests,
            );
            scroll.arrange(&mut cx, viewport, 1000.0);
        }
        let combo = form.rows[0].input.control_mut();
        assert!(harness.perform(combo, AccessAction::Expand));
        let popup = form.open_popup().expect("the drop-down is open");
        let wheel = Event::Wheel(WheelEvent {
            delta: Point::new(0.0, -2.0),
            precise: false,
            position: popup.center(),
            mods: crate::input::Modifiers::NONE,
        });
        let id = WidgetId::allocate();
        let mut cx = harness.event_cx(id);
        assert!(scroll.event(&mut cx, &mut form, &wheel).handled);
        assert_eq!(scroll.bar.offset(), 0.0);
    }

    fn text_and_button_form() -> Form<u8> {
        let clipboard: crate::widgets::SharedClipboard = std::rc::Rc::new(std::cell::RefCell::new(
            crate::services::MemoryClipboard::default(),
        ));
        Form::new(vec![
            Row::new(
                1u8,
                "Action".to_owned(),
                None,
                Input::Button(Button::new(ButtonKind::Standard, "Run")),
            ),
            Row::new(
                2u8,
                "Name".to_owned(),
                None,
                Input::Text(TextBox::new("Name", "alpha", clipboard)),
            ),
        ])
    }

    fn text_of(form: &Form<u8>, key: u8) -> Option<String> {
        form.rows
            .iter()
            .find(|row| row.key == key)
            .and_then(|row| match &row.input {
                Input::Text(text_box) => Some(text_box.text().to_owned()),
                _ => None,
            })
    }

    #[test]
    fn a_message_or_text_for_a_row_that_does_not_exist_or_has_no_text_box_is_dropped() {
        let mut form = text_and_button_form();
        form.set_error(99, Some("Nobody home".to_owned()));
        assert!(!form.has_error());
        assert_eq!(form.error(99), None);
        form.set_text(99, "ghost");
        form.set_text(1, "on a button");
        assert_eq!(text_of(&form, 2).as_deref(), Some("alpha"));
        assert_eq!(text_of(&form, 1), None);

        form.set_error(2, Some("Too short".to_owned()));
        form.set_text(2, "beta");
        assert!(form.has_error());
        assert_eq!(form.error(2), Some("Too short"));
        assert_eq!(text_of(&form, 2).as_deref(), Some("beta"));
        form.set_error(2, None);
        assert!(!form.has_error());
    }

    fn captioned_slider(value: f64) -> Form<u8> {
        let labels = ["Off", "Low", "High"].map(str::to_owned).to_vec();
        Form::new(vec![Row::new(
            1u8,
            "Zoom".to_owned(),
            None,
            Input::Slider {
                slider: Slider::new("Zoom", 0.0, 5.0, value, 1.0),
                labels,
            },
        )])
    }

    fn painted(harness: &Harness, form: &Form<u8>) -> RecordingCanvas {
        let cx = PaintCx::new(
            WidgetId::allocate(),
            &harness.theme,
            1.0,
            &harness.engine,
            &harness.focus,
            &harness.capture,
            None,
        );
        let mut canvas = RecordingCanvas::new();
        form.paint(&cx, &mut canvas);
        canvas
    }

    fn drawn_texts(harness: &Harness, form: &Form<u8>) -> Vec<String> {
        let canvas = painted(harness, form);
        canvas.texts().into_iter().map(str::to_owned).collect()
    }

    #[test]
    fn a_slider_shows_the_caption_of_its_value_and_none_beyond_the_last_caption() {
        let mut harness = Harness::new();
        let mut form = captioned_slider(1.0);
        laid_out(&mut harness, &mut form);
        assert_eq!(drawn_texts(&harness, &form), ["Zoom", "Low"]);

        let mut beyond = captioned_slider(4.0);
        laid_out(&mut harness, &mut beyond);
        assert_eq!(drawn_texts(&harness, &beyond), ["Zoom"]);
    }

    /// One row of every kind of control (the last with a Browse button beside it).
    fn every_input_form() -> Form<u8> {
        let clipboard: crate::widgets::SharedClipboard = std::rc::Rc::new(std::cell::RefCell::new(
            crate::services::MemoryClipboard::default(),
        ));
        let items = ["A", "B"].map(str::to_owned).to_vec();
        Form::new(vec![
            Row::new(
                1u8,
                "Wrap".to_owned(),
                None,
                Input::Toggle(ToggleSwitch::new("Wrap", false)),
            ),
            Row::new(
                2u8,
                "Font".to_owned(),
                None,
                Input::Choice(Box::new(ComboBox::new("Font", items, Some(0)))),
            ),
            Row::new(
                3u8,
                "Name".to_owned(),
                Some("Shown under the label".to_owned()),
                Input::Text(TextBox::new(
                    "Name",
                    "alpha",
                    std::rc::Rc::clone(&clipboard),
                )),
            ),
            Row::new(
                4u8,
                "Zoom".to_owned(),
                None,
                Input::Slider {
                    slider: Slider::new("Zoom", 0.0, 5.0, 1.0, 1.0),
                    labels: Vec::new(),
                },
            ),
            Row::new(
                5u8,
                "Run".to_owned(),
                None,
                Input::Button(Button::new(ButtonKind::Standard, "Run")),
            ),
            Row::new(
                6u8,
                "Folder".to_owned(),
                None,
                Input::Text(TextBox::new("Folder", "", clipboard)),
            )
            .with_accessory(Button::new(ButtonKind::Standard, "Browse")),
        ])
    }

    #[test]
    fn every_kind_of_control_can_be_disabled_and_enabled_with_its_accessory() {
        let mut form = every_input_form();
        for key in 1..=6u8 {
            form.set_enabled(key, false);
            let disabled = form
                .rows
                .iter()
                .filter(|row| is_disabled(&row.input))
                .count();
            assert_eq!(disabled, 1, "only row {key} is disabled");
            let row = form.rows.iter().find(|row| row.key == key).expect("row");
            assert!(is_disabled(&row.input));
            assert!(
                row.accessory
                    .as_ref()
                    .is_none_or(|button| !button.is_enabled())
            );
            form.set_enabled(key, true);
            let row = form.rows.iter().find(|row| row.key == key).expect("row");
            assert!(!is_disabled(&row.input));
            assert!(
                row.accessory
                    .as_ref()
                    .is_none_or(|button| button.is_enabled())
            );
        }
    }

    #[test]
    fn painting_shows_hints_and_messages_and_skips_rows_outside_the_damage() {
        let mut harness = Harness::new();
        let mut form = every_input_form();
        form.set_error(3, Some("Too short".to_owned()));
        laid_out(&mut harness, &mut form);
        let texts = drawn_texts(&harness, &form);
        assert!(texts.iter().any(|text| text == "Shown under the label"));
        assert!(texts.iter().any(|text| text == "Too short"));
        assert!(texts.iter().any(|text| text == "Name"));
        assert_eq!(
            texts.iter().filter(|text| *text == "Wrap").count(),
            1,
            "a toggle draws its own label, the form adds none"
        );

        let cx = PaintCx::new(
            WidgetId::allocate(),
            &harness.theme,
            1.0,
            &harness.engine,
            &harness.focus,
            &harness.capture,
            Some(Rect::new(5000.0, 5000.0, 10.0, 10.0)),
        );
        let mut canvas = RecordingCanvas::new();
        form.paint(&cx, &mut canvas);
        assert_eq!(canvas.ops().count(), 0, "no row is in the damaged area");
    }

    #[test]
    fn a_message_too_long_for_the_control_column_wraps_and_makes_its_row_taller() {
        let mut harness = Harness::new();
        let mut form = every_input_form();
        laid_out(&mut harness, &mut form);
        let valid = form.rows[2].rect;
        form.set_error(3, Some("Too short".to_owned()));
        laid_out(&mut harness, &mut form);
        assert_eq!(form.rows[2].rect, valid, "one line is always reserved");

        let message = "A message that is far too long for one line";
        form.set_error(3, Some(message.to_owned()));
        laid_out(&mut harness, &mut form);
        let row = &form.rows[2];
        assert!(row.rect.height > valid.height);
        assert!(row.rect.contains_rect(row.error_rect));
        let canvas = painted(&harness, &form);
        let drawn = canvas
            .ops()
            .find_map(|op| match op {
                DrawOp::Text {
                    text, origin, size, ..
                } if text == message => Some(Rect::from_origin_size(*origin, *size)),
                _ => None,
            })
            .expect("the message is drawn");
        assert!(row.error_rect.contains_rect(drawn), "{drawn:?}");
    }

    fn scrolling_form() -> (Harness, Form<u8>, FormScroll) {
        let mut harness = Harness::new();
        let mut form = button_form();
        laid_out(&mut harness, &mut form);
        let mut scroll = FormScroll::new("Page", Motion::full());
        {
            let mut cx = LayoutCx::new(
                WidgetId::allocate(),
                &harness.theme,
                1.0,
                &harness.engine,
                &mut harness.focus,
                &mut harness.requests,
            );
            scroll.arrange(&mut cx, Rect::new(0.0, 0.0, 600.0, 400.0), 1000.0);
        }
        (harness, form, scroll)
    }

    fn deliver(
        harness: &mut Harness,
        form: &mut Form<u8>,
        scroll: &mut FormScroll,
        event: &Event,
    ) -> EventResult {
        let mut cx = harness.event_cx(WidgetId::allocate());
        scroll.event(&mut cx, form, event)
    }

    #[test]
    fn a_wheel_the_controls_ignore_scrolls_the_page_and_frames_ease_it() {
        let (mut harness, mut form, mut scroll) = scrolling_form();
        let wheel = |position: Point, dy: f32| {
            Event::Wheel(WheelEvent {
                delta: Point::new(0.0, dy),
                precise: false,
                position,
                mods: crate::input::Modifiers::NONE,
            })
        };
        let inside = Point::new(100.0, 100.0);
        let outside = wheel(Point::new(700.0, 100.0), -1.0);
        assert!(!deliver(&mut harness, &mut form, &mut scroll, &outside).handled);
        let no_distance = wheel(inside, 0.0);
        assert!(!deliver(&mut harness, &mut form, &mut scroll, &no_distance).handled);

        harness.requests.take_invalidation();
        let notch = wheel(inside, -1.0);
        assert!(deliver(&mut harness, &mut form, &mut scroll, &notch).handled);
        assert!(!harness.requests.invalidation().is_clean());
        assert_eq!(scroll.bar.offset(), 0.0, "the easing starts with a frame");
        assert_eq!(
            scroll.bar.model().target(),
            crate::widgets::scroll::WHEEL_STEP
        );

        harness.requests.take_invalidation();
        let first = Event::AnimationFrame(harness.now);
        deliver(&mut harness, &mut form, &mut scroll, &first);
        assert!(
            !harness.requests.invalidation().is_clean(),
            "a moving page repaints its viewport"
        );
        let last = Event::AnimationFrame(harness.now + crate::widgets::scroll::SMOOTH_DURATION);
        deliver(&mut harness, &mut form, &mut scroll, &last);
        assert_eq!(scroll.bar.offset(), crate::widgets::scroll::WHEEL_STEP);

        // Events that are neither pointer, wheel nor frame go straight to the form.
        let focus = Event::Focus(crate::input::FocusEvent::Gained);
        assert!(!deliver(&mut harness, &mut form, &mut scroll, &focus).handled);
    }

    #[test]
    fn pointers_reach_the_form_inside_the_viewport_while_captured_and_when_leaving() {
        use crate::input::PointerButton;
        let (mut harness, mut form, mut scroll) = scrolling_form();
        let pointer = |kind, position| {
            Event::Pointer(PointerEvent::mouse(
                kind,
                Some(PointerButton::Left),
                position,
            ))
        };
        let button = form.rows[0].control_rect.center();
        let button_id = form.rows[0].input.control().id();
        let outside = Point::new(900.0, 900.0);

        let stray = pointer(PointerEventKind::Move, outside);
        assert!(!deliver(&mut harness, &mut form, &mut scroll, &stray).handled);
        assert_eq!(harness.capture.owner(), None);

        // Pressing the button captures the pointer: it still reaches the form outside the
        // viewport, and releasing there activates nothing.
        let down = pointer(PointerEventKind::Down, button);
        deliver(&mut harness, &mut form, &mut scroll, &down);
        assert_eq!(harness.capture.owner(), Some(button_id));
        let away = pointer(PointerEventKind::Move, outside);
        deliver(&mut harness, &mut form, &mut scroll, &away);
        let up = pointer(PointerEventKind::Up, outside);
        deliver(&mut harness, &mut form, &mut scroll, &up);
        assert_eq!(harness.capture.owner(), None);
        assert!(form.take_changes().is_empty());

        // A pointer that leaves the window is always passed on.
        let leave = pointer(PointerEventKind::Leave, outside);
        deliver(&mut harness, &mut form, &mut scroll, &leave);

        // A click inside the viewport activates the button.
        let down = pointer(PointerEventKind::Down, button);
        deliver(&mut harness, &mut form, &mut scroll, &down);
        let up = pointer(PointerEventKind::Up, button);
        deliver(&mut harness, &mut form, &mut scroll, &up);
        assert_eq!(form.take_changes(), vec![(1u8, Change::Pressed)]);

        // The bar answers a click on its track by scrolling a page and repainting.
        harness.requests.take_invalidation();
        let track = Point::new(scroll.viewport.right() - BAR_WIDTH / 2.0, 390.0);
        let page = pointer(PointerEventKind::Down, track);
        assert!(deliver(&mut harness, &mut form, &mut scroll, &page).handled);
        assert!(!harness.requests.invalidation().is_clean());
        assert!(scroll.bar.model().target() > 0.0);
    }

    #[test]
    fn an_animation_frame_while_nothing_eases_repaints_nothing() {
        let mut harness = Harness::new();
        let mut form = button_form();
        laid_out(&mut harness, &mut form);
        let mut scroll = FormScroll::new("Page", Motion::full());
        {
            let mut cx = LayoutCx::new(
                WidgetId::allocate(),
                &harness.theme,
                1.0,
                &harness.engine,
                &mut harness.focus,
                &mut harness.requests,
            );
            scroll.arrange(&mut cx, Rect::new(0.0, 0.0, 600.0, 400.0), 1000.0);
        }
        harness.requests.take_invalidation();
        let frame = Event::AnimationFrame(harness.now);
        let mut cx = harness.event_cx(WidgetId::allocate());
        let result = scroll.event(&mut cx, &mut form, &frame);
        assert!(!result.handled);
        assert!(harness.requests.invalidation().is_clean());
        assert!(!harness.requests.animation_frame_requested());
        assert_eq!(scroll.bar.offset(), 0.0);
    }
}
