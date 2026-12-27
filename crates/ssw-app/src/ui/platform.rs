//! The platform wiring of one window: text services (TSF) over the active editor, the system
//! caret, the UI Automation bridge, the OLE drop target, the spell checker, the editor block
//! renderers and the provider of math, Mermaid and image objects.
//!
//! [`Platform`] is created before the native window exists ([`Platform::new`]) so the window
//! handler can hold it, and connected to the window by [`Platform::attach`]. A piece that
//! cannot be created (no TSF, no spell checker) is logged and left out; typing then still works
//! through `WM_CHAR`.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::ops::Range;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, mpsc};
use std::time::{Duration, Instant};

use ssw_core::edit::{Edit, Selection, Transaction};
use ssw_core::links::{percent_decode, readable_file};
use ssw_core::text::{Buffer, TextRange};
use ssw_io::logging::{Level, Logger};
use ssw_io::net::Http;
use ssw_render::mermaid::{MermaidOutcome, MermaidTheme, render_mermaid};
use ssw_render::scene::{Color as SceneColor, Scene, SceneItem};
use ssw_ui::access::{AccessAction, AccessTree, Role};
use ssw_ui::canvas::{ImageId, SceneId};
use ssw_ui::editor::blocks_media::AttachmentProvider;
use ssw_ui::editor::object::{
    InlineObjectProvider, ObjectInfo, ObjectKind, ObjectRequest, ObjectState, ObjectVisual,
};
use ssw_ui::editor::spell::{SpellCheck, SpellProvider};
use ssw_ui::editor::{EditorView, blocks_media, blocks_table, blocks_text, spell};
use ssw_ui::geometry::{Point, Rect, Size};
use ssw_ui::input::{
    Event, ImeEvent, KeyEvent, Modifiers, PointerEvent, PointerEventKind, PointerType, WheelEvent,
    vk,
};
use ssw_ui::scroll_physics::Extent;
use ssw_ui::widget::WidgetId;
use ssw_ui::widgets::Control;
use ssw_win::caret::{SystemCaret, blink_time};
use ssw_win::com::WinError;
use ssw_win::dmanip::{
    DmConfig, ScrollDriver, ScrollLayout, pointer_client_position, pointer_is_pen,
};
use ssw_win::dragdrop::{DragContent, DragEvent, DropHandler, Effect, WindowDropTarget};
use ssw_win::spell::{SpellChecker, SpellFactory};
use ssw_win::taskbar::{Progress, Taskbar, TaskbarApi, taskbar_button_created_message};
use ssw_win::tsf::{TextServices, TextStoreHost};
use ssw_win::uia::text_pattern::Document as TextSnapshot;
use ssw_win::uia::{ActionSink, TextSource, UiaBridge};
use ssw_win::window::{WM_ASK, WakeHandle, WindowHost};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::UI::WindowsAndMessaging::{
    DM_POINTERHITTEST, WM_GETOBJECT, WM_POINTERDOWN, WM_SETTINGCHANGE,
};

use super::attachments::Attachments;
use super::controller::{Request, WindowCell};
use super::remote_images::{RemoteImagePolicy, fetch_remote_image, is_https, is_remote};
use super::shell_view::ShellView;
use super::window::WindowEnv;
use crate::documents::DocId;
use crate::workers::{JobKey, JobKind, JobSpec, Workers};

// ----- text services ----------------------------------------------------------------------

/// The active editor of a window as the TSF text store sees it. While another control has the
/// keyboard there is no document: a composition in Quick Open must not reach the text behind it,
/// it goes to the text box that has the keyboard.
struct EditorTextHost {
    cell: Rc<WindowCell>,
    env: Rc<WindowEnv>,
    text_box: RefCell<Option<TextBoxInput>>,
}

/// A text box outside the document as the text store sees it: a line that holds only what text
/// services wrote since they were last told of new text. The box is somewhere inside an overlay
/// or a pane, which takes nothing but events; so what it held before stays unknown here, and
/// its selection moves by keys.
struct TextBoxInput {
    id: WidgetId,
    bounds: Rect,
    /// The part of the box's text in front of its caret that text services wrote.
    text: String,
    /// In `text`.
    selection: Selection,
}

impl EditorTextHost {
    fn new(cell: Rc<WindowCell>, env: Rc<WindowEnv>) -> Self {
        Self {
            cell,
            env,
            text_box: RefCell::new(None),
        }
    }

    fn document(&self) -> Option<Rc<std::cell::RefCell<ssw_core::document::Document>>> {
        let view = self.cell.view.try_borrow().ok()?;
        view.active_tab()
            .filter(|_| !view.keyboard_is_elsewhere())
            .map(|tab| Rc::clone(tab.entry.document()))
    }

    /// Hands the text box that has the keyboard, if one does, to `visit`.
    fn text_box<R>(&self, visit: impl FnOnce(&mut TextBoxInput) -> R) -> Option<R> {
        let focused = self.cell.view.try_borrow().ok()?.focused_widget()?;
        let mut slot = self.text_box.borrow_mut();
        slot.as_mut().filter(|input| input.id == focused).map(visit)
    }

    /// The text box `found` (its id and its place) has the keyboard now, or none has.
    fn follow_text_box(&self, found: Option<(WidgetId, Rect)>) {
        let mut slot = self.text_box.borrow_mut();
        let known = slot.take();
        *slot = found.map(|(id, bounds)| match known {
            Some(input) if input.id == id => TextBoxInput { bounds, ..input },
            _ => TextBoxInput {
                id,
                bounds,
                text: String::new(),
                selection: Selection::caret(0),
            },
        });
    }

    /// Starts the text box over with an empty line behind what text services wrote. Returns
    /// whether they wrote anything.
    fn forget_text_box_text(&self) -> bool {
        self.text_box.borrow_mut().as_mut().is_some_and(|input| {
            input.selection = Selection::caret(0);
            !std::mem::take(&mut input.text).is_empty()
        })
    }

    /// Delivers `event` to the view and queues what the widgets asked for. Returns whether the
    /// view was free to take it.
    fn deliver(&self, event: &Event) -> bool {
        let Ok(mut view) = self.cell.view.try_borrow_mut() else {
            return false;
        };
        let actions = view.event(event, &self.env.text);
        drop(view);
        for action in actions {
            self.env
                .controller
                .push(Request::Action(self.cell.id, action));
        }
        true
    }

    /// Selects `to` in the text box with the keys a user would press. A selection outside the
    /// text changes nothing.
    fn select_in_text_box(&self, to: Selection) {
        let before = self.text_box(|input| {
            let inside = input.text.get(to.start()..to.end()).is_some();
            (inside && input.selection != to).then(|| {
                let from = std::mem::replace(&mut input.selection, to);
                (input.text.clone(), from)
            })
        });
        let Some((text, from)) = before.flatten() else {
            return;
        };
        let press = |from: usize, to: usize, mods: Modifiers| {
            let key = if to < from { vk::LEFT } else { vk::RIGHT };
            for _ in 0..characters(&text[from.min(to)..from.max(to)]) {
                self.deliver(&Event::Key(KeyEvent::press(key, mods)));
            }
        };
        if !from.is_caret() {
            // Leaves the caret at the end of the selection.
            self.deliver(&Event::Key(KeyEvent::press(vk::RIGHT, Modifiers::NONE)));
        }
        press(from.end(), to.anchor, Modifiers::NONE);
        press(to.anchor, to.head, Modifiers::SHIFT);
    }

    /// Replaces `range` of what text services wrote in the text box by `text`, as a composition
    /// over it would. Returns false when there is no such text.
    fn replace_in_text_box(&self, range: Range<usize>, text: &str) -> bool {
        let before = self.text_box(|input| {
            let known = input.text.get(range.clone()).is_some();
            known.then_some(input.selection)
        });
        let Some(before) = before.flatten() else {
            return false;
        };
        self.select_in_text_box(Selection::new(range.start, range.end));
        self.ime(ImeEvent::Start);
        self.ime(ImeEvent::Commit(text.to_owned()));
        self.ime(ImeEvent::End);
        let edit = Edit::replace(TextRange::from(range), text);
        let edit = Transaction::single(edit, before, before);
        self.select_in_text_box(before.map_through(&edit));
        true
    }
}

/// The number of characters the caret steps over in `text`.
fn characters(text: &str) -> usize {
    let buffer = Buffer::from_text(text);
    let next = |at: &usize| (*at < buffer.len()).then(|| buffer.next_grapheme_boundary(*at));
    std::iter::successors(next(&0), next).count()
}

impl TextStoreHost for EditorTextHost {
    fn text(&self) -> String {
        self.document()
            .map(|doc| doc.borrow().text())
            .or_else(|| self.text_box(|input| input.text.clone()))
            .unwrap_or_default()
    }

    fn selection(&self) -> Selection {
        self.document()
            .map(|doc| doc.borrow().primary_selection())
            .or_else(|| self.text_box(|input| input.selection))
            .unwrap_or(Selection { anchor: 0, head: 0 })
    }

    fn set_selection(&self, selection: Selection) {
        match self.document() {
            Some(doc) => doc.borrow_mut().set_selections(selection, &[]),
            None => self.select_in_text_box(selection),
        }
    }

    fn replace(&self, range: Range<usize>, text: &str) -> bool {
        let Some(doc) = self.document() else {
            return self.replace_in_text_box(range, text);
        };
        let mut doc = doc.borrow_mut();
        let before = doc.primary_selection();
        let edit = Edit::replace(TextRange::new(range.start, range.end), text);
        let provisional = Transaction::single(edit.clone(), before, before);
        let after = before.map_through(&provisional);
        doc.apply(Transaction::single(edit, before, after)).is_ok()
    }

    fn is_read_only(&self) -> bool {
        if self.text_box(|_| ()).is_some() {
            return false;
        }
        self.cell
            .view
            .try_borrow()
            .ok()
            .and_then(|view| {
                view.active_tab()
                    .filter(|_| !view.keyboard_is_elsewhere())
                    .map(|tab| tab.entry.is_read_only() || tab.editor.is_read_only())
            })
            .unwrap_or(true)
    }

    fn view_rect(&self) -> Option<Rect> {
        if let Some(bounds) = self.text_box(|input| input.bounds) {
            return Some(bounds);
        }
        let view = self.cell.view.try_borrow().ok()?;
        view.active_tab()?;
        Some(view.layout().rects().editor)
    }

    fn range_rect(&self, range: Range<usize>) -> Option<Rect> {
        if let Some(bounds) = self.text_box(|input| input.bounds) {
            return Some(bounds);
        }
        let view = self.cell.view.try_borrow().ok()?;
        let editor = &view.active_tab()?.editor;
        let start = editor.rect_at(range.start)?;
        let end = editor.rect_at(range.end).unwrap_or(start);
        Some(start.union(end))
    }

    fn composition_rect(&self, _range: Range<usize>) -> Option<Rect> {
        // The candidate window opens below the text box.
        if let Some(bounds) = self.text_box(|input| input.bounds) {
            return Some(bounds);
        }
        let view = self.cell.view.try_borrow().ok()?;
        view.active_tab()?.editor.caret_rect()
    }

    fn offset_at_point(&self, point: Point) -> Option<usize> {
        if self.text_box(|_| ()).is_some() {
            return None;
        }
        let view = self.cell.view.try_borrow().ok()?;
        view.active_tab()?.editor.offset_at(point)
    }

    fn ime(&self, event: ImeEvent) {
        // What the event writes over the selection of the text box; the box does the same.
        let written = match &event {
            ImeEvent::Start => Some(String::new()),
            ImeEvent::Commit(text) => Some(text.clone()),
            ImeEvent::Update { .. } | ImeEvent::End => None,
        };
        let in_text_box = self.text_box(|_| ()).is_some();
        if self.deliver(&Event::Ime(event))
            && in_text_box
            && let Some(written) = written
            && let Some(input) = self.text_box.borrow_mut().as_mut()
        {
            let (start, end) = (input.selection.start(), input.selection.end());
            input.text.replace_range(start..end, &written);
            input.selection = Selection::caret(start + written.len());
        }
    }
}

/// What the text store was last told about the document.
struct TsfShadow {
    tab: u64,
    version: u64,
    text: String,
    selection: Selection,
}

// ----- accessibility ------------------------------------------------------------------------

/// The longest time a UI Automation thread waits for an answer of the UI thread.
const ANSWER_LIMIT: Duration = Duration::from_millis(250);

/// What assistive technology asks of the window. Ranges and editors can be out of date when the
/// UI thread gets to them.
enum AccessRequest {
    Act(WidgetId, AccessAction),
    /// Select a range in the editor with this id.
    Select(WidgetId, Range<usize>),
    /// Scroll the start of a range to the top (`true`) or its end to the bottom.
    ScrollTo(WidgetId, Range<usize>, bool),
    /// The rectangles of a range on screen.
    Rects(WidgetId, Range<usize>, mpsc::Sender<Vec<Rect>>),
    /// The offset at a window point.
    OffsetAt(WidgetId, Point, mpsc::Sender<Option<usize>>),
}

/// Requests of assistive technology, handed from UIA threads to the UI thread in their order.
struct AccessQueue {
    items: Mutex<Vec<AccessRequest>>,
    /// The window that works them off; `None` before it exists and once it is going. Without it
    /// nothing is queued.
    wake: Mutex<Option<WakeHandle>>,
}

pub(super) fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl AccessQueue {
    /// Queues `request` and returns the window to tell about it. A request of a client that
    /// outlives the window is dropped: nobody would take it out again.
    fn push(&self, request: AccessRequest) -> Option<WakeHandle> {
        // Locked until the request is in, so that none slips in behind [`AccessQueue::close`].
        let wake = locked(&self.wake);
        if wake.is_some() {
            locked(&self.items).push(request);
        }
        *wake
    }

    /// Leaves `request` to the next turn of the UI thread.
    fn post(&self, request: AccessRequest) {
        if let Some(wake) = self.push(request) {
            wake.wake();
        }
    }

    /// Asks the UI thread and waits for the answer. `None`: the window is gone, or the UI
    /// thread did not come to it within [`ANSWER_LIMIT`].
    ///
    /// Nobody can wait for ever: no lock is held while waiting, the question is a sent message,
    /// which every message loop takes and which calls the window procedure directly on the UI
    /// thread itself, and the wait ends with the limit whatever the UI thread waits for.
    fn ask<T>(&self, question: impl FnOnce(mpsc::Sender<T>) -> AccessRequest) -> Option<T> {
        let (sender, answer) = mpsc::channel();
        self.push(question(sender))?.ask(ANSWER_LIMIT);
        answer.try_recv().ok()
    }

    /// The window goes: nobody is asked any more, and what is still queued is dropped.
    fn close(&self) {
        *locked(&self.wake) = None;
        locked(&self.items).clear();
    }
}

impl ActionSink for AccessQueue {
    fn perform(&self, id: WidgetId, action: AccessAction) -> bool {
        self.post(AccessRequest::Act(id, action));
        true
    }
}

/// The text of one editor for UI Automation. What concerns the text alone is answered from the
/// snapshot of the last published frame; only the geometry of a range needs the UI thread.
struct EditorText {
    editor: WidgetId,
    snapshot: Mutex<Arc<TextSnapshot>>,
    queue: Arc<AccessQueue>,
}

impl TextSource for EditorText {
    fn document(&self) -> Arc<TextSnapshot> {
        Arc::clone(&locked(&self.snapshot))
    }

    fn bounding_rects(&self, range: Range<usize>) -> Vec<Rect> {
        self.queue
            .ask(|answer| AccessRequest::Rects(self.editor, range, answer))
            .unwrap_or_default()
    }

    fn offset_from_point(&self, point: Point) -> Option<usize> {
        self.queue
            .ask(|answer| AccessRequest::OffsetAt(self.editor, point, answer))
            .flatten()
    }

    fn select(&self, range: Range<usize>) {
        self.queue.post(AccessRequest::Select(self.editor, range));
    }

    fn scroll_into_view(&self, range: Range<usize>, align_to_top: bool) {
        self.queue
            .post(AccessRequest::ScrollTo(self.editor, range, align_to_top));
    }
}

/// `range` in the text of `editor`, on characters.
fn in_text(editor: &EditorView, range: Range<usize>) -> Range<usize> {
    let document = editor.document().borrow();
    let start = document.buffer().floor_char_boundary(range.start);
    start..document.buffer().floor_char_boundary(range.end).max(start)
}

/// The editor `id`, if it is the one on screen, about to show source `offset`: a folded section
/// that hides it opens, and the window is drawn again.
fn editor_to_show(view: &mut ShellView, id: WidgetId, offset: usize) -> Option<&mut EditorView> {
    view.requests_mut().invalidate_all();
    let tab = view.active_tab_mut().filter(|tab| tab.editor.id() == id)?;
    if tab.editor.is_offset_hidden(offset) {
        tab.folds
            .unfold_containing(&mut tab.editor, TextRange::at(offset));
    }
    Some(&mut tab.editor)
}

// ----- spell checking -----------------------------------------------------------------------

/// [`SpellProvider`] over the Windows spell checker.
struct WindowsSpell(RefCell<SpellChecker>);

/// The spell checking of a window and the languages of the settings it was made for.
struct Spelling {
    provider: Rc<WindowsSpell>,
    check: Rc<SpellCheck>,
    languages: Vec<String>,
}

impl SpellProvider for WindowsSpell {
    fn check(&self, text: &str) -> Vec<Range<usize>> {
        self.0
            .borrow()
            .check(text)
            .map(|errors| {
                errors
                    .into_iter()
                    .map(|error| error.range.start..error.range.end)
                    .collect()
            })
            .unwrap_or_default()
    }

    fn suggestions(&self, word: &str) -> Vec<String> {
        self.0.borrow().suggestions(word).unwrap_or_default()
    }

    fn add_to_dictionary(&self, word: &str) {
        let _ = self.0.borrow().add(word);
    }

    fn ignore(&self, word: &str) {
        let _ = self.0.borrow().ignore(word);
    }
}

// ----- objects ------------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct ObjectKey {
    kind: u8,
    source: String,
    /// Formulas only: a picture and a diagram are the same at every font size.
    font_bits: u32,
    /// Not for pictures, which look the same in every color.
    color: [u8; 4],
    base: Option<PathBuf>,
}

impl ObjectKey {
    fn job_key(&self) -> JobKey {
        let mut hasher = DefaultHasher::new();
        self.hash(&mut hasher);
        JobKey(hasher.finish())
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Entry {
    Pending,
    Failed,
    Ready(Loaded),
}

/// An object the provider knows.
struct Slot {
    entry: Entry,
    /// The memory it takes, roughly.
    bytes: usize,
    /// When a layout asked for it last ([`ObjectProvider::tick`]).
    used: u64,
}

/// The memory the objects of a window may take before the ones that no layout shows are dropped.
const OBJECT_BUDGET: usize = 256 * 1024 * 1024;

/// The memory the display list `items` takes, roughly.
fn scene_bytes(items: &[SceneItem]) -> usize {
    items
        .iter()
        .map(|item| {
            let content = match item {
                SceneItem::Group(group) => scene_bytes(&group.items),
                SceneItem::Fill(fill) => size_of_val(fill.path.verbs.as_slice()),
                SceneItem::Stroke(stroke) => size_of_val(stroke.path.verbs.as_slice()),
                SceneItem::Glyphs(run) => size_of_val(run.glyphs.as_slice()),
                SceneItem::Image(image) => image.data.bytes.len(),
            };
            size_of::<SceneItem>() + content
        })
        .sum()
}

/// A finished object in its natural size: one load serves every column width and requested size.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Loaded {
    visual: ObjectVisual,
    size: Size,
    /// From the top; `None`: the bottom edge.
    baseline: Option<f32>,
}

impl Loaded {
    /// The object in the size `request` asks for, at most as wide as the column.
    fn info(&self, request: &ObjectRequest<'_>) -> ObjectInfo {
        let (w, h) = (self.size.width, self.size.height);
        let (w, h) = match (request.width, request.height) {
            (Some(rw), Some(rh)) => (rw as f32, rh as f32),
            (Some(rw), None) => (rw as f32, h * rw as f32 / w.max(1.0)),
            (None, Some(rh)) => (w * rh as f32 / h.max(1.0), rh as f32),
            (None, None) => (w, h),
        };
        let (width, height) = fit(w, h, request.max_width);
        ObjectInfo {
            visual: self.visual,
            size: Size::new(width, height),
            baseline: self.baseline.map_or(height, |baseline| {
                baseline * height / self.size.height.max(f32::EPSILON)
            }),
        }
    }
}

/// A finished background job, applied on the UI thread.
enum Done {
    Scene(ObjectKey, Option<Scene>),
    Image(ObjectKey, Option<Vec<u8>>),
}

/// Math, Mermaid and image objects of the editors of one window.
struct ObjectProvider {
    window: crate::workers::WindowId,
    workers: Rc<Workers>,
    entries: RefCell<HashMap<ObjectKey, Slot>>,
    /// The time of the last request ([`ObjectProvider::tick`]).
    clock: Cell<u64>,
    /// [`OBJECT_BUDGET`], less in tests.
    budget: Cell<usize>,
    /// The place of the editor ([`Platform::editor_place`]) when the objects around its viewport
    /// alone took more than the budget; `None` while everything fits.
    crowded: Cell<Option<(f32, Extent)>>,
    done: Rc<RefCell<Vec<Done>>>,
    next_id: Cell<u64>,
    base: RefCell<Option<PathBuf>>,
    remote: RemoteSource,
}

/// What the provider needs to load images from the network.
struct RemoteSource {
    http: Arc<dyn Http>,
    /// The state database and the image cache folder, for the worker's own connection.
    database: PathBuf,
    cache_dir: PathBuf,
    /// What the user allowed and opted out of, per document.
    policy: Rc<RemoteImagePolicy>,
    logger: Arc<Logger>,
    /// The document whose objects are being laid out (set by [`Platform::sync`]: the view is
    /// borrowed while it lays out, so the provider cannot ask for it).
    doc: Cell<Option<DocId>>,
    /// Settings → Attachments → "Load remote images" as of the last sync.
    auto_load: Cell<bool>,
    /// What the layout last depended on: when it changes the objects are laid out again.
    stamp: Cell<RemoteStamp>,
}

/// The facts the remote images of a layout depend on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RemoteStamp {
    doc: Option<DocId>,
    epoch: u64,
    auto_load: bool,
}

impl RemoteSource {
    /// Whether the image at `url` may be fetched now: `https` by itself unless the setting is
    /// off or the document opted out; anything the user asked for with "Click to load".
    fn allowed(&self, url: &str) -> bool {
        let doc = self.doc.get();
        let clicked = doc.is_some_and(|doc| self.policy.url_allowed(doc, url));
        let by_default = is_https(url)
            && self.auto_load.get()
            && !doc.is_some_and(|doc| self.policy.is_disabled(doc));
        clicked || by_default
    }
}

impl ObjectProvider {
    /// A new time on the clock that orders the requests: no two of them share one.
    fn tick(&self) -> u64 {
        let now = self.clock.get() + 1;
        self.clock.set(now);
        now
    }

    /// An id that no scene or image of the window has.
    fn new_id(&self) -> u64 {
        self.next_id.replace(self.next_id.get() + 1)
    }

    fn store(&self, key: ObjectKey, entry: Entry, bytes: usize) {
        let slot = Slot {
            entry,
            // The source is part of the key: a diagram has one entry per edit.
            bytes: bytes + key.source.len(),
            used: self.tick(),
        };
        self.entries.borrow_mut().insert(key, slot);
    }

    /// By how much the objects exceed the budget.
    fn excess(&self) -> usize {
        let bytes: usize = self.entries.borrow().values().map(|slot| slot.bytes).sum();
        bytes.saturating_sub(self.budget.get())
    }

    /// Forgets objects nobody asked for since `since`, the least recently used first, until the
    /// others fit the budget. Returns what was drawn with them. One that is needed again later
    /// is loaded again.
    fn evict(&self, since: u64) -> Vec<ObjectVisual> {
        let mut excess = self.excess();
        let mut entries = self.entries.borrow_mut();
        let unused = |slot: &Slot| slot.used < since && slot.entry != Entry::Pending;
        let mut candidates: Vec<(u64, usize)> = entries
            .values()
            .filter(|slot| unused(slot))
            .map(|slot| (slot.used, slot.bytes))
            .collect();
        candidates.sort_unstable();
        // Requests up to this time are dropped.
        let mut last = 0;
        for (used, bytes) in candidates {
            if excess == 0 {
                break;
            }
            excess = excess.saturating_sub(bytes);
            last = used;
        }
        entries
            .extract_if(|_, slot| unused(slot) && slot.used <= last)
            .filter_map(|(_, slot)| match slot.entry {
                Entry::Ready(loaded) => Some(loaded.visual),
                Entry::Pending | Entry::Failed => None,
            })
            .collect()
    }

    fn start(&self, key: &ObjectKey, request: &ObjectRequest<'_>) -> Entry {
        let remote = request.kind == ObjectKind::Image && is_remote(request.source);
        let spec = JobSpec {
            kind: match request.kind {
                ObjectKind::Image if remote => JobKind::Io,
                ObjectKind::Image => JobKind::Decode,
                _ => JobKind::Render,
            },
            window: Some(self.window),
            key: key.job_key(),
            generation: 1,
        };
        let done = Rc::clone(&self.done);
        let owned = key.clone();
        let source = request.source.to_owned();
        let submitted = match request.kind {
            ObjectKind::Math | ObjectKind::DisplayMath => {
                let display = request.kind == ObjectKind::DisplayMath;
                let font = request.font_size;
                let [r, g, b, a] = key.color;
                let color = SceneColor { r, g, b, a };
                self.workers.submit(
                    spec,
                    move |_| ssw_render::math::render_math(&source, display, font, color).ok(),
                    move |result| {
                        done.borrow_mut()
                            .push(Done::Scene(owned, result.ok().flatten()))
                    },
                )
            }
            ObjectKind::Mermaid => {
                let dark = {
                    let c = request.text_color;
                    (c.r + c.g + c.b) / 3.0 > 0.5
                };
                let theme = if dark {
                    MermaidTheme::Dark
                } else {
                    MermaidTheme::Light
                };
                self.workers.submit(
                    spec,
                    move |_| match render_mermaid(&source, theme) {
                        MermaidOutcome::Diagram(scene, _) => Some(scene),
                        MermaidOutcome::Unsupported { .. } => None,
                    },
                    move |result| {
                        done.borrow_mut()
                            .push(Done::Scene(owned, result.ok().flatten()))
                    },
                )
            }
            ObjectKind::Image if remote => {
                let http = Arc::clone(&self.remote.http);
                let database = self.remote.database.clone();
                let cache_dir = self.remote.cache_dir.clone();
                let logger = Arc::clone(&self.remote.logger);
                // An `http` image only gets here after the user asked for it.
                let allow_http = !is_https(&source);
                self.workers.submit(
                    spec,
                    {
                        let source = source.clone();
                        move |_| {
                            fetch_remote_image(
                                http.as_ref(),
                                &database,
                                &cache_dir,
                                &source,
                                allow_http,
                            )
                        }
                    },
                    move |result| {
                        let bytes = match result
                            .map_err(|error| error.to_string())
                            .and_then(|fetched| fetched)
                        {
                            Ok(bytes) => Some(bytes),
                            Err(error) => {
                                logger.log(Level::Warn, "images", &format!("{source}: {error}"));
                                None
                            }
                        };
                        done.borrow_mut().push(Done::Image(owned, bytes));
                    },
                )
            }
            ObjectKind::Image => {
                let base = key.base.clone();
                self.workers.submit(
                    spec,
                    move |_| {
                        let base = base.unwrap_or_default();
                        let read = |source: &str| std::fs::read(readable_file(&base, source)?).ok();
                        // Other programs and a link update write `my%20picture.png`.
                        read(&source).or_else(|| read(&percent_decode(&source)))
                    },
                    move |result| {
                        done.borrow_mut()
                            .push(Done::Image(owned, result.ok().flatten()))
                    },
                )
            }
        };
        if submitted.is_ok() {
            Entry::Pending
        } else {
            Entry::Failed
        }
    }
}

impl InlineObjectProvider for ObjectProvider {
    fn object(&self, request: &ObjectRequest<'_>) -> ObjectState {
        let remote = request.kind == ObjectKind::Image && is_remote(request.source);
        if remote && !self.remote.allowed(request.source) {
            // `http` images and the images of an opted-out document show "Click to load"
            // (spec §3).
            return ObjectState::Blocked;
        }
        let formula = matches!(request.kind, ObjectKind::Math | ObjectKind::DisplayMath);
        let key = ObjectKey {
            kind: request.kind as u8,
            source: request.source.to_owned(),
            font_bits: if formula {
                request.font_size.to_bits()
            } else {
                0
            },
            color: if request.kind == ObjectKind::Image {
                [0; 4]
            } else {
                request.text_color.to_rgba8()
            },
            // A relative path depends on the document's folder, a URL does not.
            base: (request.kind == ObjectKind::Image && !remote)
                .then(|| self.base.borrow().clone())
                .flatten(),
        };
        let now = self.tick();
        let existing = self.entries.borrow_mut().get_mut(&key).map(|slot| {
            slot.used = now;
            slot.entry
        });
        let entry = existing.unwrap_or_else(|| {
            let entry = self.start(&key, request);
            self.store(key, entry, 0);
            entry
        });
        match entry {
            Entry::Pending => ObjectState::Pending,
            Entry::Failed => ObjectState::Failed,
            Entry::Ready(loaded) => ObjectState::Ready(loaded.info(request)),
        }
    }
}

/// `size` scaled down to `max_width` when wider.
pub(super) fn fit(width: f32, height: f32, max_width: f32) -> (f32, f32) {
    if width > max_width && max_width > 0.0 {
        let scale = max_width / width;
        (width * scale, height * scale)
    } else {
        (width, height)
    }
}

// ----- drop target --------------------------------------------------------------------------

/// Files and text dropped on the window.
struct WindowDrops {
    cell: Rc<WindowCell>,
    env: Rc<WindowEnv>,
}

impl WindowDrops {
    fn point(&self, event: &DragEvent<'_>) -> Point {
        let scale = self
            .cell
            .view
            .try_borrow()
            .map_or(1.0, |view| view.layout().scale());
        Point::new(event.x as f32 / scale, event.y as f32 / scale)
    }

    /// The folder of the tree under the pointer and what a drop there does: with an entry of a
    /// sidebar of the app the same as a drag inside the tree, with other files what Windows'
    /// rules say (spec §5). The tree makes no shortcuts: a link is refused.
    fn tree_target(&self, event: &DragEvent<'_>) -> Option<(PathBuf, Effect)> {
        let folder = self.cell.tree_folder_at(self.point(event))?;
        let controller = &self.env.controller;
        let effect = controller
            .dragged_entry_effect(&folder, event.keys.ctrl)
            .unwrap_or_else(|| match event.effect_into_folder(&folder) {
                Effect::Link => Effect::None,
                effect => effect,
            });
        Some((folder, effect))
    }
}

impl DropHandler for WindowDrops {
    fn drag_enter(&self, event: &DragEvent<'_>) -> Effect {
        self.drag_over(event)
    }

    fn drag_over(&self, event: &DragEvent<'_>) -> Effect {
        // Before the view is borrowed: the point needs its scale.
        let point = self.point(event);
        if event.kinds.text
            && let Ok(mut view) = self.cell.view.try_borrow_mut()
        {
            let over_text = view.is_over_text(point).then_some(point);
            let accepted = view
                .active_editor_mut()
                .is_some_and(|editor| editor.set_drop_caret(over_text));
            if !accepted && !event.kinds.files {
                return Effect::None;
            }
        }
        if event.kinds.files
            && let Some((_, effect)) = self.tree_target(event)
        {
            // An entry of a sidebar is offered for copying only, and OLE refuses any other
            // answer, also where the app moves the entry.
            return if event.allowed.allows(effect) {
                effect
            } else {
                Effect::Copy
            };
        }
        event.effect_into_document()
    }

    fn drag_leave(&self) {
        if let Ok(mut view) = self.cell.view.try_borrow_mut()
            && let Some(editor) = view.active_editor_mut()
        {
            editor.set_drop_caret(None);
        }
    }

    fn dropped(&self, event: &DragEvent<'_>, content: &DragContent) -> Effect {
        self.drag_leave();
        let point = self.point(event);
        if !content.files.is_empty() {
            // Files can bring up a dialog; a drop callback must neither block the drag source
            // nor reach into the dialogs while one is up, so the loop owner deals with them.
            let controller = &self.env.controller;
            let files = content.files.clone();
            match self.tree_target(event) {
                Some((_, Effect::None)) => return Effect::None,
                Some((folder, effect)) => {
                    controller.queue_into_folder(&self.cell, folder, files, effect == Effect::Copy);
                }
                None => controller.queue_dropped_files(self.cell.id, point, files),
            }
            // Also for a move: the source of one would delete the files it offered.
            return Effect::Copy;
        }
        if let Some(text) = &content.text
            && let Ok(mut view) = self.cell.view.try_borrow_mut()
            && view.is_over_text(point)
            && let Some(editor) = view.active_editor_mut()
            && editor.drop_text(point, text)
        {
            return Effect::Copy;
        }
        Effect::None
    }
}

// ----- scrolling ----------------------------------------------------------------------------

/// Scroll offsets (DIPs) closer than this are the same offset.
const SCROLL_EPSILON: f32 = 0.01;

/// What the scroll driver scrolls: the editor's area and range, the DPI and the line height
/// (the wheel's notch). Without a document there is nothing to scroll.
fn scroll_layout(view: &ShellView) -> ScrollLayout {
    let layout = view.layout();
    let viewport = layout.rects().editor.size();
    let (extent, line_height) = view.active_tab().map_or_else(
        || {
            let height = f64::from(viewport.height);
            (Extent::new(height, height), 1.0)
        },
        |tab| {
            (
                tab.editor.scroll_extent(),
                f64::from(tab.editor.config().line_px()),
            )
        },
    );
    ScrollLayout {
        viewport,
        extent,
        scale: layout.scale(),
        line_height,
    }
}

/// Scrolling of the active editor through DirectManipulation (touch and precision touchpad
/// with inertia) and the animated wheel, over the editor's own scroll offset.
///
/// The driver owns the motion; the editor owns the position it draws. Every pump the driver's
/// offset is written to the editor, and an editor that moved by itself (caret, search, a new
/// tab, typing at the bottom) is followed by the driver.
struct EditorScroll {
    driver: ScrollDriver,
    /// The offset last written to the editor: a different `scroll_y` means the editor moved by
    /// itself.
    written: f32,
    /// The layout the driver was last given.
    layout: ScrollLayout,
    /// The last frame asked for another one (a spring or inertia runs).
    more: bool,
}

impl EditorScroll {
    fn new(hwnd: HWND, view: &ShellView) -> Result<Self, WinError> {
        let layout = scroll_layout(view);
        Ok(Self {
            driver: ScrollDriver::new(hwnd, DmConfig::default(), &layout)?,
            written: 0.0,
            layout,
            more: false,
        })
    }

    /// Whether a contact is down or the offset is still moving.
    fn busy(&self) -> bool {
        self.more || self.driver.has_contact()
    }

    /// The editor moved by itself: the driver continues from where it is.
    fn follow(&mut self, editor_y: f32) -> Result<(), WinError> {
        if (editor_y - self.written).abs() > SCROLL_EPSILON {
            self.driver.jump_to(f64::from(editor_y))?;
            self.written = editor_y;
        }
        Ok(())
    }

    /// Hands `offset` to the editor, which draws the part of it inside its range (the viewport
    /// rubber-bands past the ends).
    fn write(&mut self, view: &mut ShellView, offset: f64) {
        let wanted = self.layout.extent.clamp(offset) as f32;
        if (wanted - self.written).abs() <= SCROLL_EPSILON {
            return;
        }
        let area = view.layout().rects().editor;
        if let Some(editor) = view.active_editor_mut() {
            editor.set_scroll_y(wanted);
        }
        view.requests_mut().invalidate(area);
        self.written = wanted;
    }

    /// One turn of the pump: a new size, DPI or document length reaches the driver while
    /// nothing moves, the editor's own position is adopted and, while a contact is down or the
    /// offset moves, the driver's frame is written to the editor. Returns whether another
    /// frame is needed.
    fn step(&mut self, view: &mut ShellView, now: Duration) -> Result<bool, WinError> {
        let Some(editor_y) = view.active_tab().map(|tab| tab.editor.scroll_y()) else {
            return Ok(false);
        };
        let layout = scroll_layout(view);
        let mut clamped = false;
        if !self.busy() && layout != self.layout {
            clamped = self.driver.set_layout(&layout)?;
            self.layout = layout;
        }
        self.follow(editor_y)?;
        if self.busy() || clamped {
            let frame = self.driver.frame(now)?;
            self.more = frame.more;
            self.write(view, frame.offset);
        }
        Ok(self.busy())
    }

    /// A wheel step the editor applied at once, from `before`, is animated by the driver
    /// instead.
    fn wheel(&mut self, wheel: &WheelEvent, before: f32) -> Result<(), WinError> {
        self.follow(before)?;
        self.more |= self.driver.on_wheel(wheel)?;
        Ok(())
    }
}

// ----- the platform ---------------------------------------------------------------------------

/// Everything platform-specific of one window.
pub struct Platform {
    cell: Rc<WindowCell>,
    env: Rc<WindowEnv>,
    caret: RefCell<Option<SystemCaret>>,
    tsf: RefCell<Option<TextServices>>,
    text_host: Rc<EditorTextHost>,
    shadow: RefCell<Option<TsfShadow>>,
    /// The text box the text store was last told about.
    told_text_box: Cell<Option<WidgetId>>,
    /// The widget that had the keyboard in the last turn.
    focused: Cell<Option<WidgetId>>,
    uia: RefCell<Option<UiaBridge>>,
    /// The text of the editor on screen, registered with the bridge.
    text: RefCell<Option<Arc<EditorText>>>,
    uia_active: Cell<bool>,
    actions: Arc<AccessQueue>,
    drops: RefCell<Option<WindowDropTarget>>,
    objects: RefCell<Option<Rc<ObjectProvider>>>,
    attachments: RefCell<Option<Rc<Attachments>>>,
    spelling: RefCell<Option<Spelling>>,
    hwnd: Cell<Option<HWND>>,
    logger: RefCell<Option<Arc<Logger>>>,
    scroll: RefCell<Option<EditorScroll>>,
    /// The clock of the scroll animations.
    started: Instant,
    taskbar: RefCell<Option<WindowTaskbar>>,
    /// The registered message the taskbar sends when it creates the window's button anew.
    button_created: u32,
}

/// The side of the icon of an attachment chip on the monitor of the window, in pixels.
fn icon_side(host: &WindowHost) -> u32 {
    (blocks_media::ATTACHMENT_ICON * host.info().scale()).round() as u32
}

/// The taskbar button of one window, over the real taskbar or a test substitute.
type WindowTaskbar = Taskbar<Box<dyn TaskbarApi>>;

impl std::fmt::Debug for Platform {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Platform")
            .field("window", &self.cell.id)
            .field("tsf", &self.tsf.borrow().is_some())
            .field("uia", &self.uia.borrow().is_some())
            .finish_non_exhaustive()
    }
}

impl Platform {
    /// A platform with nothing attached yet.
    #[must_use]
    pub fn new(cell: Rc<WindowCell>, env: Rc<WindowEnv>) -> Rc<Self> {
        Rc::new(Self {
            text_host: Rc::new(EditorTextHost::new(Rc::clone(&cell), Rc::clone(&env))),
            cell,
            env,
            caret: RefCell::new(None),
            tsf: RefCell::new(None),
            shadow: RefCell::new(None),
            told_text_box: Cell::new(None),
            focused: Cell::new(None),
            uia: RefCell::new(None),
            text: RefCell::new(None),
            uia_active: Cell::new(false),
            actions: Arc::new(AccessQueue {
                items: Mutex::new(Vec::new()),
                wake: Mutex::new(None),
            }),
            drops: RefCell::new(None),
            objects: RefCell::new(None),
            attachments: RefCell::new(None),
            spelling: RefCell::new(None),
            hwnd: Cell::new(None),
            logger: RefCell::new(None),
            scroll: RefCell::new(None),
            started: Instant::now(),
            taskbar: RefCell::new(None),
            button_created: taskbar_button_created_message(),
        })
    }

    /// Connects the pieces to the native window: editor setup (blocks, spelling, objects), the
    /// caret, text services, accessibility and the drop target.
    pub fn attach(&self, host: &WindowHost, logger: &Arc<Logger>) {
        let hwnd = host.hwnd();
        self.hwnd.set(Some(hwnd));
        *self.logger.borrow_mut() = Some(Arc::clone(logger));
        *locked(&self.actions.wake) = Some(WakeHandle::new(hwnd));
        self.attach_editor_setup(icon_side(host), logger);
        match EditorScroll::new(hwnd, &self.cell.view.borrow()) {
            Ok(scroll) => *self.scroll.borrow_mut() = Some(scroll),
            Err(error) => logger.log(
                Level::Warn,
                "scroll",
                &format!("touch and touchpad scrolling unavailable: {error}"),
            ),
        }
        *self.caret.borrow_mut() = Some(SystemCaret::new(hwnd));
        let text_host = Rc::clone(&self.text_host) as Rc<dyn TextStoreHost>;
        match TextServices::new(hwnd, text_host) {
            Ok(services) => *self.tsf.borrow_mut() = Some(services),
            Err(error) => logger.log(
                Level::Warn,
                "tsf",
                &format!("text services unavailable: {error}"),
            ),
        }
        let root = self.cell.view.borrow().root_id();
        *self.uia.borrow_mut() = Some(UiaBridge::new(
            hwnd,
            Arc::clone(&self.actions) as Arc<dyn ActionSink>,
            root,
        ));
        let drops: Rc<dyn DropHandler> = Rc::new(WindowDrops {
            cell: Rc::clone(&self.cell),
            env: Rc::clone(&self.env),
        });
        match WindowDropTarget::register(hwnd, drops) {
            Ok(target) => *self.drops.borrow_mut() = Some(target),
            Err(error) => logger.log(
                Level::Warn,
                "drop",
                &format!("drag and drop unavailable: {error}"),
            ),
        }
    }

    fn attach_editor_setup(&self, icon_side: u32, logger: &Arc<Logger>) {
        let (workers, database, cache_dir) = {
            let core = self.env.controller.core().borrow();
            (
                Rc::clone(&core.workers),
                core.paths.state_db(),
                core.paths.image_cache_dir(),
            )
        };
        let policy = Rc::clone(self.env.controller.remote_images());
        let auto_load = self
            .env
            .controller
            .settings()
            .attachments
            .load_remote_images;
        let remote = RemoteSource {
            http: Arc::clone(&self.env.http),
            database,
            cache_dir,
            logger: Arc::clone(logger),
            doc: Cell::new(None),
            auto_load: Cell::new(auto_load),
            stamp: Cell::new(RemoteStamp {
                doc: None,
                epoch: policy.epoch(),
                auto_load,
            }),
            policy,
        };
        let provider = Rc::new(ObjectProvider {
            window: self.cell.id,
            workers,
            entries: RefCell::new(HashMap::new()),
            clock: Cell::new(0),
            budget: Cell::new(OBJECT_BUDGET),
            crowded: Cell::new(None),
            done: Rc::new(RefCell::new(Vec::new())),
            next_id: Cell::new(1),
            base: RefCell::new(None),
            remote,
        });
        *self.objects.borrow_mut() = Some(Rc::clone(&provider));
        let (spell_on, languages) = {
            let settings = self.env.controller.settings();
            (
                settings.editor.spell_check,
                settings.editor.spell_languages.clone(),
            )
        };
        let spell_check = match SpellFactory::new().and_then(|factory| factory.checker(&languages))
        {
            Ok(checker) => {
                let provider = Rc::new(WindowsSpell(RefCell::new(checker)));
                let check = Rc::new(SpellCheck::new(
                    Rc::clone(&provider) as Rc<dyn SpellProvider>
                ));
                check.set_enabled(spell_on);
                *self.spelling.borrow_mut() = Some(Spelling {
                    provider,
                    check: Rc::clone(&check),
                    languages,
                });
                Some(check)
            }
            Err(error) => {
                logger.log(
                    Level::Warn,
                    "spell",
                    &format!("spell checker unavailable: {error}"),
                );
                None
            }
        };
        let i18n = Rc::clone(self.env.controller.i18n());
        let chips = Attachments::new(Rc::clone(&i18n), Arc::clone(logger), icon_side);
        let attachments = Rc::new(chips);
        *self.attachments.borrow_mut() = Some(Rc::clone(&attachments));
        if let Some(check) = &spell_check {
            self.env.controller.register_spell(check);
        }
        let setup: super::shell_view::EditorSetup = Rc::new(move |editor: &mut EditorView| {
            let registry = editor.registry_mut();
            blocks_text::register_with(registry, blocks_text::BlockStrings::new(&i18n));
            let media = blocks_media::MediaServices {
                strings: blocks_media::MediaStrings::new(Rc::clone(&i18n)),
                attachments: Rc::clone(&attachments) as Rc<dyn AttachmentProvider>,
            };
            blocks_media::register_with(registry, media);
            let table = blocks_table::register_with(
                registry,
                blocks_table::TableStrings::new(Rc::clone(&i18n)),
            );
            if let Some(check) = &spell_check {
                spell::register(registry, Rc::clone(check));
            }
            editor.set_object_provider(Rc::clone(&provider) as Rc<dyn InlineObjectProvider>);
            editor.set_caret_blink(blink_time());
            Some(table)
        });
        self.cell.view.borrow_mut().set_editor_setup(setup);
    }

    /// Applies finished objects, answers accessibility requests, moves the caret and tells the
    /// text store what changed. `repaint`: the view changed since the last call.
    pub fn sync(&self, host: &WindowHost, repaint: bool) {
        self.apply_objects(host);
        self.apply_attachments(host);
        self.apply_spell_languages();
        self.answer_access();
        // The keyboard moves to a box of an overlay in the layout of a frame, which asks for no
        // other frame.
        if self.focus_moved() || repaint {
            self.place_caret();
            if self.uia_active.get() {
                self.publish_access();
            }
            self.follow_text_box();
        }
        self.notify_text_services();
    }

    /// Whether another widget has the keyboard than in the last turn.
    fn focus_moved(&self) -> bool {
        self.cell.view.try_borrow().is_ok_and(|view| {
            let focused = view.focused_widget();
            self.focused.replace(focused) != focused
        })
    }

    /// Tells the host of the text store which text box has the keyboard, if one does.
    fn follow_text_box(&self) {
        let Ok(elsewhere) = self
            .cell
            .view
            .try_borrow()
            .map(|view| view.keyboard_is_elsewhere())
        else {
            return;
        };
        let tree = elsewhere.then(|| self.access_tree()).flatten();
        let found = tree.as_ref().and_then(AccessTree::focused).filter(|node| {
            node.role == Role::Edit && !node.state.disabled && !node.state.read_only
        });
        self.text_host
            .follow_text_box(found.map(|node| (node.id, node.bounds)));
    }

    fn apply_objects(&self, host: &WindowHost) {
        let Some(provider) = self.objects.borrow().clone() else {
            return;
        };
        // Relative paths name other files once "Save as" moved the document to another folder.
        let mut moved = false;
        if let Ok(view) = self.cell.view.try_borrow() {
            let tab = view.active_tab();
            if let Some(tab) = tab {
                let base = tab
                    .entry
                    .path()
                    .and_then(|path| path.parent().map(std::path::Path::to_path_buf));
                moved = *provider.base.borrow() != base;
                *provider.base.borrow_mut() = base;
            }
            provider.remote.doc.set(tab.map(|tab| tab.entry.id()));
        }
        let auto_load = self
            .env
            .controller
            .settings()
            .attachments
            .load_remote_images;
        provider.remote.auto_load.set(auto_load);
        // Another document, a decision of the user or the setting: the remote images are asked
        // for again.
        let stamp = RemoteStamp {
            doc: provider.remote.doc.get(),
            epoch: provider.remote.policy.epoch(),
            auto_load,
        };
        let policy_changed = provider.remote.stamp.replace(stamp) != stamp;
        let finished: Vec<Done> = provider.done.borrow_mut().drain(..).collect();
        if finished.is_empty() && !policy_changed && !moved && !self.left_crowd(&provider) {
            return;
        }
        for item in finished {
            let (key, entry, bytes) = match item {
                Done::Scene(key, Some(scene)) => {
                    let id = SceneId(provider.new_id());
                    let loaded = Loaded {
                        visual: ObjectVisual::Scene(id),
                        size: Size::new(scene.size.width, scene.size.height),
                        baseline: scene.baseline,
                    };
                    let bytes = scene_bytes(&scene.items);
                    host.with_assets(|assets| assets.register_scene(id, Arc::new(scene)));
                    (key, Entry::Ready(loaded), bytes)
                }
                Done::Image(key, Some(bytes)) => {
                    let id = ImageId(provider.new_id());
                    let decoded = host
                        .with_assets(|assets| assets.images.register_encoded(id, &bytes).ok())
                        .flatten();
                    match decoded {
                        Some((width, height)) => {
                            let loaded = Loaded {
                                visual: ObjectVisual::Image(id),
                                size: Size::new(width as f32, height as f32),
                                baseline: None,
                            };
                            // Four bytes per pixel.
                            let bytes = width as usize * height as usize * 4;
                            (key, Entry::Ready(loaded), bytes)
                        }
                        None => (key, Entry::Failed, 0),
                    }
                }
                Done::Scene(key, None) | Done::Image(key, None) => (key, Entry::Failed, 0),
            };
            provider.store(key, entry, bytes);
        }
        self.lay_out_again();
        self.evict_objects(host, &provider);
    }

    /// Shows what became known about the files of the attachment chips. Call it after
    /// [`Platform::apply_objects`], which finds the folder of the document.
    fn apply_attachments(&self, host: &WindowHost) {
        let (attachments, objects) = (self.attachments.borrow(), self.objects.borrow());
        let (Some(attachments), Some(objects)) = (&*attachments, &*objects) else {
            return;
        };
        attachments.set_folder(objects.base.borrow().as_deref());
        let fs = &self.env.controller.docs().env().fs;
        attachments.start(fs, WakeHandle::new(host.hwnd()));
        let side = icon_side(host);
        let changed = host.with_assets(|assets| {
            attachments.take_changes(side, |icon| {
                let id = ImageId(objects.new_id());
                assets
                    .images
                    .register_bgra(id, icon.width, icon.height, icon.bgra)
                    .is_ok()
                    .then_some(id)
            })
        });
        if changed == Some(true) {
            self.lay_out_again();
        }
    }

    /// Whether the editor came to rest in another place than where its objects took more than the
    /// budget, so that some of them may be out of view.
    fn left_crowd(&self, provider: &ObjectProvider) -> bool {
        provider.crowded.get().is_some_and(|place| {
            // Each try lays the editor out: not in every frame of a movement.
            let scroll = self.scroll.borrow();
            let moving = scroll.as_ref().is_some_and(EditorScroll::busy);
            !moving && self.editor_place() != Some(place)
        })
    }

    /// Drops objects that no layout shows once all of them take more than the budget. Call it
    /// after [`Platform::lay_out_again`].
    fn evict_objects(&self, host: &WindowHost, provider: &ObjectProvider) {
        if provider.excess() == 0 {
            provider.crowded.set(None);
            return;
        }
        // Every layout is out of date, so an object is in use only if the layout made here asks
        // for it. The tabs behind ask again when they are shown.
        let since = provider.tick();
        if self.access_tree().is_none() {
            return;
        }
        for visual in provider.evict(since) {
            host.with_assets(|assets| match visual {
                ObjectVisual::Image(id) => assets.images.remove(id),
                ObjectVisual::Scene(id) => assets.remove_scene(id),
            });
        }
        let here = self.editor_place();
        provider.crowded.set(here.filter(|_| provider.excess() > 0));
    }

    /// Has every editor of the window ask for its objects and spelling results again.
    fn lay_out_again(&self) {
        if let Ok(mut view) = self.cell.view.try_borrow_mut() {
            for tab in view.tabs_mut() {
                tab.editor.invalidate_objects();
            }
            view.requests_mut().invalidate_all();
        }
    }

    /// Settings → Editor → spell check languages: a change applies to the open documents.
    fn apply_spell_languages(&self) {
        let mut slot = self.spelling.borrow_mut();
        let settings = self.env.controller.settings();
        let wanted = &settings.editor.spell_languages;
        let Some(spelling) = slot
            .as_mut()
            .filter(|spelling| spelling.languages != *wanted)
        else {
            return;
        };
        spelling.languages.clone_from(wanted);
        // When the system has no checker for them the one in use stays.
        if let Ok(checker) = SpellFactory::new().and_then(|factory| factory.checker(wanted)) {
            *spelling.provider.0.borrow_mut() = checker;
            spelling.check.clear_cache();
            self.lay_out_again();
        }
    }

    fn place_caret(&self) {
        let Ok(view) = self.cell.view.try_borrow() else {
            return;
        };
        let rect = view.active_tab().and_then(|tab| tab.editor.caret_rect());
        let scale = view.layout().scale();
        drop(view);
        if let Some(caret) = self.caret.borrow_mut().as_mut() {
            match rect {
                Some(rect) => {
                    let _ = caret.place(rect, scale);
                }
                None => caret.release(),
            }
        }
    }

    /// Works off what assistive technology asked for. A busy view leaves it queued for the next
    /// turn.
    fn answer_access(&self) {
        let Ok(mut view) = self.cell.view.try_borrow_mut() else {
            return;
        };
        let queued = std::mem::take(&mut *locked(&self.actions.items));
        if queued.is_empty() {
            return;
        }
        let mut shell_actions = Vec::new();
        for request in queued {
            match request {
                AccessRequest::Act(id, action) => {
                    shell_actions.extend(view.perform_access(id, &action, &self.env.text));
                }
                AccessRequest::Select(id, range) => {
                    if let Some(editor) = editor_to_show(&mut view, id, range.end) {
                        let range = in_text(editor, range);
                        editor.go_to(Selection::new(range.start, range.end));
                    }
                }
                AccessRequest::ScrollTo(id, range, top) => {
                    let edge = if top { range.start } else { range.end };
                    if let Some(editor) = editor_to_show(&mut view, id, edge) {
                        editor.scroll_to(range, top);
                    }
                }
                AccessRequest::Rects(id, range, answer) => {
                    let rects = self
                        .laid_out(&view, id)
                        .map(|editor| editor.range_rects(range));
                    // Whoever asked may have stopped waiting.
                    let _ = answer.send(rects.unwrap_or_default());
                }
                AccessRequest::OffsetAt(id, point, answer) => {
                    let offset = self
                        .laid_out(&view, id)
                        .and_then(|editor| editor.offset_at(point));
                    let _ = answer.send(offset);
                }
            }
        }
        drop(view);
        for action in shell_actions {
            self.env
                .controller
                .push(Request::Action(self.cell.id, action));
        }
    }

    /// The editor `id`, if it is the one on screen, with its layout up to date: the text or the
    /// scroll offset may have changed since the last frame.
    fn laid_out<'a>(&self, view: &'a ShellView, id: WidgetId) -> Option<&'a EditorView> {
        let tab = view.active_tab().filter(|tab| tab.editor.id() == id)?;
        // Describing the window lays its editor out.
        let _ = view.access_tree(&self.env.text, "");
        Some(&tab.editor)
    }

    fn access_tree(&self) -> Option<AccessTree> {
        let view = self.cell.view.try_borrow().ok()?;
        Some(view.access_tree(
            &self.env.text,
            &self.env.controller.i18n().text("window-title-app"),
        ))
    }

    fn publish_access(&self) {
        if let Some(tree) = self.access_tree()
            && let Some(bridge) = self.uia.borrow().as_ref()
        {
            // First, so that a client that hears of a change reads the new text.
            self.publish_text(bridge, &self.cell.view.borrow());
            let _ = bridge.update(tree);
        }
    }

    /// Registers the text of the editor on screen with `bridge`, or gives the registered one its
    /// new snapshot, and unregisters an editor that is gone. The snapshot shares the text with
    /// the document.
    fn publish_text(&self, bridge: &UiaBridge, view: &ShellView) {
        let editor = view.active_tab().map(|tab| &tab.editor);
        let mut slot = self.text.borrow_mut();
        if let Some(gone) = slot.take_if(|text| Some(text.editor) != editor.map(EditorView::id)) {
            bridge.remove_text_source(gone.editor);
        }
        let Some(editor) = editor else {
            return;
        };
        let text = editor.document().borrow().buffer().clone();
        let snapshot = Arc::new(TextSnapshot::new(text, editor.visual_lines()));
        match slot.as_ref() {
            Some(text) => *locked(&text.snapshot) = snapshot,
            None => {
                let text = Arc::new(EditorText {
                    editor: editor.id(),
                    snapshot: Mutex::new(snapshot),
                    queue: Arc::clone(&self.actions),
                });
                bridge.set_text_source(editor.id(), Arc::clone(&text) as Arc<dyn TextSource>);
                *slot = Some(text);
            }
        }
    }

    /// Reports edits and selection changes of the active document to the text store, and which
    /// text box has the keyboard while the document does not.
    fn notify_text_services(&self) {
        let tsf = self.tsf.borrow();
        let Some(services) = tsf.as_ref() else {
            return;
        };
        let current = {
            let Ok(view) = self.cell.view.try_borrow() else {
                return;
            };
            let editing = view.active_tab().filter(|_| !view.keyboard_is_elsewhere());
            editing.map(|tab| {
                let document = Rc::clone(tab.entry.document());
                let (version, selection) = {
                    let doc = document.borrow();
                    (doc.version(), doc.primary_selection())
                };
                (tab.key, version, selection, document)
            })
        };
        let text_box = self.text_host.text_box(|input| input.id);
        let other_box = self.told_text_box.replace(text_box) != text_box;
        let Some((tab, version, selection, document)) = current else {
            let had_document = self.shadow.borrow_mut().take().is_some();
            // What was composed is part of the box now: the next composition starts with an
            // empty line again.
            let written = !services.store().is_composing() && self.text_host.forget_text_box_text();
            if had_document || other_box || written {
                services.document_replaced();
            }
            return;
        };
        let mut shadow = self.shadow.borrow_mut();
        match shadow.as_mut() {
            Some(last) if last.tab == tab && last.version == version => {
                if last.selection != selection {
                    last.selection = selection;
                    drop(shadow);
                    services.store().selection_changed();
                }
            }
            Some(last) if last.tab == tab => {
                let text = document.borrow().text();
                let (start, removed, inserted) = diff(&last.text, &text);
                let (removed, inserted) = (removed.to_owned(), inserted.to_owned());
                last.version = version;
                last.selection = selection;
                last.text = text;
                drop(shadow);
                services.store().text_changed(start, &removed, &inserted);
                services.store().selection_changed();
            }
            _ => {
                let text = document.borrow().text();
                *shadow = Some(TsfShadow {
                    tab,
                    version,
                    text,
                    selection,
                });
                drop(shadow);
                // Another document: what the text store cached and what TSF knows of the old
                // text no longer holds.
                services.document_replaced();
            }
        }
    }

    /// The layout changed (resize, DPI): text services and the caret follow.
    pub fn layout_changed(&self) {
        if let Some(services) = self.tsf.borrow().as_ref() {
            services.store().layout_changed();
        }
        self.place_caret();
    }

    /// The window was activated or deactivated: text services take or give up the focus and
    /// DirectManipulation follows. The user may come from the settings of Windows: the caret
    /// blinks at the rate that is set now.
    pub fn activation_changed(&self, active: bool) {
        if active && let Ok(mut view) = self.cell.view.try_borrow_mut() {
            let period = blink_time();
            for tab in view.tabs_mut() {
                tab.editor.set_caret_blink(period);
            }
        }
        if active && let Some(services) = self.tsf.borrow().as_ref() {
            services.set_focus();
        }
        self.with_scroll(|scroll| {
            if active {
                scroll.driver.activate()
            } else {
                scroll.driver.deactivate()
            }
        });
    }

    /// Answers `WM_GETOBJECT` with the UI Automation provider of the window and watches the
    /// messages the platform pieces care about: the start of a touch or touchpad contact, a
    /// system settings change and the taskbar re-creating the window's button. None of them
    /// is consumed (`None`): the window's own handling follows.
    pub fn on_message(&self, msg: u32, wparam: WPARAM, lparam: LPARAM) -> Option<LRESULT> {
        match msg {
            WM_ASK => {
                self.answer_access();
                return Some(LRESULT(1));
            }
            WM_GETOBJECT => {
                if !self.uia_active.replace(true) {
                    self.publish_access();
                }
                return self
                    .uia
                    .borrow()
                    .as_ref()
                    .and_then(|bridge| bridge.handle_get_object(wparam, lparam));
            }
            WM_POINTERDOWN | DM_POINTERHITTEST => self.start_contact(msg, wparam),
            WM_SETTINGCHANGE => {
                self.with_scroll(|scroll| {
                    // Turning animations off finishes a running one: its last offset is
                    // written by the next frame.
                    scroll.more |= scroll.driver.refresh_system_settings();
                    Ok(())
                });
            }
            _ if msg == self.button_created => {
                if let Ok(mut taskbar) = self.taskbar.try_borrow_mut()
                    && let Some(taskbar) = taskbar.as_mut()
                {
                    let _ = taskbar.button_created();
                }
            }
            _ => {}
        }
        None
    }

    /// The window is being destroyed: the accessibility providers are detached and the text
    /// services, the drop target, the scroll driver and the taskbar button are released while the
    /// window still exists. OLE keeps the drop target of a window that is gone for good, and with
    /// it the whole application and its open database.
    pub fn disconnect(&self) {
        // First: the providers can be in use, and nobody shall wait for this window any more.
        self.actions.close();
        if let Some(bridge) = self.uia.borrow().as_ref() {
            if let Some(text) = self.text.take() {
                bridge.remove_text_source(text.editor);
            }
            bridge.disconnect();
        }
        if let Some(attachments) = self.attachments.take() {
            attachments.close();
        }
        drop(self.drops.take());
        if let Ok(mut tsf) = self.tsf.try_borrow_mut() {
            *tsf = None;
        }
        if let Ok(mut scroll) = self.scroll.try_borrow_mut() {
            *scroll = None;
        }
        if let Ok(mut taskbar) = self.taskbar.try_borrow_mut() {
            *taskbar = None;
        }
    }

    // ----- scrolling -----------------------------------------------------------------------

    /// Runs `step` on the scroll driver. A driver that fails is logged and dropped: scrolling
    /// then goes on with the editor's own handling, as when DirectManipulation is missing.
    fn with_scroll<R>(
        &self,
        step: impl FnOnce(&mut EditorScroll) -> Result<R, WinError>,
    ) -> Option<R> {
        let mut slot = self.scroll.try_borrow_mut().ok()?;
        let scroll = slot.as_mut()?;
        match step(scroll) {
            Ok(value) => Some(value),
            Err(error) => {
                *slot = None;
                if let Some(logger) = self.logger.borrow().as_ref() {
                    logger.log(
                        Level::Warn,
                        "scroll",
                        &format!("touch and touchpad scrolling stopped: {error}"),
                    );
                }
                None
            }
        }
    }

    /// The scroll offset of the active editor.
    fn editor_scroll(&self) -> Option<f32> {
        self.editor_place().map(|(offset, _)| offset)
    }

    /// The scroll offset of the active editor and its range, which changes when text is folded
    /// away, deleted or added.
    fn editor_place(&self) -> Option<(f32, Extent)> {
        let view = self.cell.view.try_borrow().ok()?;
        view.active_tab()
            .map(|tab| (tab.editor.scroll_y(), tab.editor.scroll_extent()))
    }

    /// The scroll offset (DIPs) of the window's scroll driver; `None` when DirectManipulation
    /// is not available.
    #[must_use]
    pub fn scroll_offset(&self) -> Option<f64> {
        let scroll = self.scroll.try_borrow().ok()?;
        scroll.as_ref().map(|scroll| scroll.driver.offset())
    }

    /// Whether the client pixel `(x, y)` lies on the editor: a touch contact there scrolls it.
    #[must_use]
    pub fn over_editor(&self, (x, y): (i32, i32)) -> bool {
        let Ok(view) = self.cell.view.try_borrow() else {
            return false;
        };
        let scale = view.layout().scale();
        view.active_tab().is_some()
            && view
                .layout()
                .rects()
                .editor
                .contains(Point::new(x as f32 / scale, y as f32 / scale))
    }

    /// `WM_POINTERDOWN` or `DM_POINTERHITTEST`: a touch or precision-touchpad contact on the
    /// editor goes to DirectManipulation (the pen stays a pointer). A contact that is over
    /// before it can be handed over (a quick tap) is not an error: its pointer events still
    /// reach the editor.
    fn start_contact(&self, msg: u32, wparam: WPARAM) {
        let Some(hwnd) = self.hwnd.get() else {
            return;
        };
        self.route_contact(
            msg,
            wparam,
            pointer_is_pen(wparam),
            pointer_client_position(hwnd, wparam),
        );
    }

    /// [`Platform::start_contact`] once the system was asked about the pointer: whether it is a
    /// pen and where it is (client pixels; `None` for a pointer the system does not know).
    fn route_contact(&self, msg: u32, wparam: WPARAM, pen: bool, position: Option<(i32, i32)>) {
        if pen {
            return;
        }
        let Some(position) = position else {
            return;
        };
        if !self.over_editor(position) {
            return;
        }
        let editor_y = self.editor_scroll();
        let Ok(mut slot) = self.scroll.try_borrow_mut() else {
            return;
        };
        if let Some(scroll) = slot.as_mut() {
            let adopted = editor_y.map_or(Ok(()), |y| scroll.follow(y));
            let _ = adopted.and_then(|()| scroll.driver.on_pointer_message(msg, wparam));
        }
    }

    /// Whether `pointer` is a touch or touchpad move of a contact DirectManipulation is
    /// scrolling with: it must not also select text.
    #[must_use]
    pub fn is_scrolling_contact(&self, pointer: &PointerEvent) -> bool {
        matches!(pointer.kind, PointerEventKind::Move)
            && matches!(
                pointer.pointer_type,
                PointerType::Touch | PointerType::Touchpad
            )
            && self.scroll.try_borrow().is_ok_and(|scroll| {
                scroll
                    .as_ref()
                    .is_some_and(|scroll| scroll.driver.has_contact())
            })
    }

    /// Delivers a wheel event to the view with `deliver` and animates what the editor scrolled:
    /// the editor jumps by a step, which is undone and handed to the scroll driver instead
    /// (system lines per notch, spring for detented wheels, direct for precise ones). Wheel
    /// events that do not change the editor's vertical offset (zoom, horizontal scrolling,
    /// other panels, an editor at its top) are left as they are.
    pub fn wheel(&self, wheel: &WheelEvent, deliver: impl FnOnce()) {
        let before = self.editor_scroll();
        deliver();
        let Some(before) = before else {
            return;
        };
        let Ok(mut view) = self.cell.view.try_borrow_mut() else {
            return;
        };
        let Some(editor) = view.active_editor_mut() else {
            return;
        };
        if (editor.scroll_y() - before).abs() <= SCROLL_EPSILON {
            return;
        }
        editor.set_scroll_y(before);
        drop(view);
        self.with_scroll(|scroll| scroll.wheel(wheel, before));
    }

    /// One turn of scrolling for the pump: the driver and the editor agree on the offset, the
    /// driver's motion (contact, inertia, wheel spring) is applied to the editor and the editor
    /// is invalidated. Returns whether another frame is needed.
    pub fn scroll_frame(&self) -> bool {
        let now = self.started.elapsed();
        let Ok(mut view) = self.cell.view.try_borrow_mut() else {
            // A modal loop holds the view: keep the frames coming while something moves.
            return self
                .scroll
                .try_borrow()
                .is_ok_and(|scroll| scroll.as_ref().is_some_and(EditorScroll::busy));
        };
        self.with_scroll(|scroll| scroll.step(&mut view, now))
            .unwrap_or(false)
    }

    // ----- taskbar -------------------------------------------------------------------------

    /// Shows `progress` on the window's taskbar button. The taskbar object is made on the first
    /// request; it shows the progress again when the taskbar re-creates the button.
    pub fn set_progress(&self, progress: Progress) {
        let Some(hwnd) = self.hwnd.get() else {
            return;
        };
        let Ok(mut taskbar) = self.taskbar.try_borrow_mut() else {
            return;
        };
        if taskbar.is_none() {
            *taskbar = self
                .env
                .taskbar
                .create()
                .ok()
                .map(|api| Taskbar::with_api(hwnd, api));
        }
        if let Some(taskbar) = taskbar.as_mut() {
            let _ = taskbar.set(progress);
        }
    }
}

/// The edit that turns `old` into `new`: the byte offset, the removed and the inserted text
/// (common prefix and suffix are kept, on char boundaries).
fn diff<'a>(old: &'a str, new: &'a str) -> (usize, &'a str, &'a str) {
    let mut start = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(start) || !new.is_char_boundary(start) {
        start -= 1;
    }
    let max_tail = old.len().min(new.len()) - start;
    let mut tail = old
        .bytes()
        .rev()
        .zip(new.bytes().rev())
        .take(max_tail)
        .take_while(|(a, b)| a == b)
        .count();
    while !old.is_char_boundary(old.len() - tail) || !new.is_char_boundary(new.len() - tail) {
        tail -= 1;
    }
    (
        start,
        &old[start..old.len() - tail],
        &new[start..new.len() - tail],
    )
}

#[cfg(test)]
pub(crate) mod tests;
