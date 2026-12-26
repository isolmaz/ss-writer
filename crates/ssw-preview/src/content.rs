//! The document of a preview: a read-only [`EditorView`] with its own layout, paint and event
//! passes, independent of any window. The child window drives it with real input and a swap
//! chain; tests and [`PreviewContent::render`] drive it with a WIC bitmap.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use ssw_core::document::Document;
use ssw_render::scene::Scene;
use ssw_ui::canvas::{Canvas, SceneId};
use ssw_ui::editor::blocks_media::MediaEvent;
use ssw_ui::editor::object::InlineObjectProvider;
use ssw_ui::editor::{
    DocumentKind, EditorEvent, EditorView, blocks_media, blocks_table, blocks_text,
};
use ssw_ui::geometry::{Color, Point, Rect, Size};
use ssw_ui::input::{Cursor, Event, FocusEvent, KeyEvent, WheelEvent, vk};
use ssw_ui::scroll_physics::WheelLines;
use ssw_ui::services::{ClipboardContent, Timers};
use ssw_ui::theme::Theme;
use ssw_ui::widget::{
    EventCx, EventResult, FocusManager, LayoutCx, PaintCx, PointerCapture, Requests, Widget,
};
use ssw_ui::widgets::{Control, SharedClipboard};
use ssw_win::canvas::{CanvasAssets, D2dCanvas, ImageStore, TargetResources};
use ssw_win::com::WinError;
use ssw_win::dpi::{scale_for_dpi, size_px_to_dip};
use ssw_win::dwrite::DWriteEngine;
use ssw_win::gfx::{WicTarget, d2d_factory};
use ssw_win::services::clock::QpcClock;
use ssw_win::theme::SystemTheme;
use ssw_win::wic::{DecodedImage, Wic};

use crate::appearance::Visuals;
use crate::fault;
use crate::objects::PreviewObjects;

/// `A` and `C`: the only letter keys the preview answers (select all, copy).
const KEY_A: u16 = 0x41;
const KEY_C: u16 = 0x43;

/// The visible Markdown document of one preview.
pub(crate) struct PreviewContent {
    view: EditorView,
    objects: Rc<PreviewObjects>,
    engine: DWriteEngine,
    clipboard: Option<SharedClipboard>,
    kind: DocumentKind,
    theme: Theme,
    focus: FocusManager,
    capture: PointerCapture,
    requests: Requests,
    /// Client size in DIPs.
    size: Size,
    /// `dpi / 96`.
    scale: f32,
}

impl std::fmt::Debug for PreviewContent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreviewContent")
            .field("size", &self.size)
            .field("scale", &self.scale)
            .field("view", &self.view)
            .finish_non_exhaustive()
    }
}

/// True when `theme` has a dark surface (diagrams are drawn with the matching palette).
fn is_dark(theme: &Theme) -> bool {
    theme.tokens.surface.relative_luminance() < 0.5
}

/// Keys the read-only view answers: navigation, select all and copy. Everything else (Tab,
/// Enter, Escape, typing, Alt combinations) belongs to the host that embeds the preview.
fn is_view_key(key: &KeyEvent) -> bool {
    if key.mods.alt() {
        return false;
    }
    match key.vk {
        vk::LEFT
        | vk::RIGHT
        | vk::UP
        | vk::DOWN
        | vk::HOME
        | vk::END
        | vk::PAGE_UP
        | vk::PAGE_DOWN => true,
        KEY_A | KEY_C | vk::INSERT => key.mods.ctrl(),
        _ => false,
    }
}

impl PreviewContent {
    /// A preview of the `kind` document `text` (Markdown, or a whole Mermaid diagram for
    /// `.mmd`), dressed with `visuals` over the `system` theme.
    pub(crate) fn new(
        text: &str,
        kind: DocumentKind,
        visuals: &Visuals,
        system: &SystemTheme,
        engine: DWriteEngine,
    ) -> Self {
        let document = Rc::new(RefCell::new(Document::new(text)));
        let mut view = EditorView::new(document, Rc::new(QpcClock::new()));
        view.set_read_only(true);
        view.set_caret_blink(None);
        blocks_text::register(view.registry_mut());
        blocks_media::register(view.registry_mut());
        // The table commands belong to an editing menu the preview does not have.
        let _ = blocks_table::register(view.registry_mut());
        let theme = visuals.theme(system);
        let objects = Rc::new(PreviewObjects::new(is_dark(&theme)));
        let provider: Rc<dyn InlineObjectProvider> = objects.clone();
        view.set_object_provider(provider);
        view.set_config(visuals.editor_config(kind));
        Self {
            view,
            objects,
            engine,
            clipboard: None,
            kind,
            theme,
            focus: FocusManager::new(),
            capture: PointerCapture::new(),
            requests: Requests::new(),
            size: Size::new(1.0, 1.0),
            scale: 1.0,
        }
    }

    /// The text engine, shared with the canvas that draws the layouts it makes.
    pub(crate) fn engine(&self) -> &DWriteEngine {
        &self.engine
    }

    /// The clipboard Ctrl+C and the Copy button of code blocks copy to.
    pub(crate) fn set_clipboard(&mut self, clipboard: SharedClipboard) {
        self.view.set_clipboard(Rc::clone(&clipboard));
        self.clipboard = Some(clipboard);
    }

    /// Dresses the preview with new colors and font (the host called `IPreviewHandlerVisuals`
    /// or the system theme changed).
    pub(crate) fn set_visuals(&mut self, visuals: &Visuals, system: &SystemTheme) {
        self.theme = visuals.theme(system);
        self.view.set_config(visuals.editor_config(self.kind));
        let dark = is_dark(&self.theme);
        if dark != self.objects.is_dark() {
            self.objects = Rc::new(PreviewObjects::new(dark));
            let provider: Rc<dyn InlineObjectProvider> = self.objects.clone();
            self.view.set_object_provider(provider);
        }
        self.view.invalidate_objects();
        self.requests.invalidate_all();
    }

    /// The color behind the document.
    pub(crate) fn background(&self) -> Color {
        self.theme.tokens.surface
    }

    /// Sets the client size in pixels and the DPI, and lays the document out for them.
    pub(crate) fn resize(&mut self, size_px: (i32, i32), dpi: u32) {
        self.scale = scale_for_dpi(dpi);
        let size = size_px_to_dip(size_px.0.max(1), size_px.1.max(1), self.scale);
        self.size = size;
        self.requests.invalidate_all();
        self.arrange();
    }

    fn arrange(&mut self) {
        let id = self.view.id();
        self.focus.begin_tab_order();
        {
            let mut cx = LayoutCx::new(
                id,
                &self.theme,
                self.scale,
                &self.engine,
                &mut self.focus,
                &mut self.requests,
            );
            let size = self.view.measure(&mut cx, self.size);
            self.view
                .arrange(&mut cx, Rect::from_origin_size(Point::ZERO, size));
        }
        self.focus.commit_tab_order();
    }

    /// Lays out what is visible and returns the scenes (formulas, diagrams) typeset since the
    /// last call; the host registers them with its canvas before [`PreviewContent::paint`].
    pub(crate) fn layout(&mut self) -> Vec<(SceneId, Arc<Scene>)> {
        self.arrange();
        self.objects.take_fresh()
    }

    /// Draws the document. Call [`PreviewContent::layout`] first.
    pub(crate) fn paint(&self, canvas: &mut dyn Canvas) {
        let cx = PaintCx::new(
            self.view.id(),
            &self.theme,
            self.scale,
            &self.engine,
            &self.focus,
            &self.capture,
            None,
        );
        self.view.paint(&cx, canvas);
    }

    /// True when the last paint met scenes it could not draw yet (typeset during the paint
    /// pass): the host repaints after registering them.
    pub(crate) fn needs_repaint_for_scenes(&self) -> bool {
        self.objects.has_fresh()
    }

    /// Routes `event` to the view, copies the code of a pressed Copy button and drops the editor
    /// events a preview has no use for (links are never followed from Explorer).
    pub(crate) fn event(&mut self, event: &Event) -> EventResult {
        if let Event::Key(key) = event
            && !is_view_key(key)
        {
            return EventResult::ignored();
        }
        let id = self.view.id();
        let result = {
            let mut cx = EventCx::new(
                id,
                &self.theme,
                self.scale,
                &self.engine,
                &mut self.focus,
                &mut self.capture,
                &mut self.requests,
            );
            self.view.event(&mut cx, event)
        };
        if result.request_focus {
            self.focus.focus(id);
        }
        for event in self.view.take_events() {
            if let (EditorEvent::Media(MediaEvent::CopyCode { text, .. }), Some(clipboard)) =
                (event, &self.clipboard)
            {
                // A clipboard that refuses leaves the block as it is; the button has no state.
                let _ = clipboard
                    .borrow_mut()
                    .set(ClipboardContent::from_text(text));
            }
        }
        result
    }

    /// Turns the wheel: one notch scrolls what the user set in Windows (`lines`), and with Ctrl
    /// it zooms one step whatever that setting is.
    pub(crate) fn wheel(&mut self, mut wheel: WheelEvent, lines: WheelLines) -> EventResult {
        if !wheel.mods.ctrl() {
            // The view scrolls three lines per notch.
            let line = f64::from(self.view.config().line_px());
            let notch = lines.notch_distance(line, f64::from(self.size.height));
            wheel.delta.y *= (notch / (3.0 * line)) as f32;
        }
        self.event(&Event::Wheel(wheel))
    }

    /// The window gained or lost keyboard focus.
    pub(crate) fn set_focused(&mut self, focused: bool) {
        self.arrange();
        let id = self.view.id();
        if focused {
            self.focus.focus(id);
        } else if self.focus.is_focused(id) {
            self.focus.blur();
        }
        let change = if focused {
            FocusEvent::Gained
        } else {
            FocusEvent::Lost
        };
        let _ = self.event(&Event::Focus(change));
    }

    /// Whether anything asked for a repaint since the last call.
    pub(crate) fn take_repaint(&mut self) -> bool {
        !self.requests.take_invalidation().is_clean()
    }

    /// The cursor the view asked for since the last call.
    pub(crate) fn take_cursor(&mut self) -> Option<Cursor> {
        self.requests.take_cursor()
    }

    /// Hands the timers and animation frames the view asked for to `timers`.
    pub(crate) fn flush_timers(&mut self, timers: &mut dyn Timers) {
        self.requests.flush_timers(timers);
    }

    /// How far the document is scrolled from its top, in DIPs.
    pub(crate) fn scroll_y(&self) -> f32 {
        self.view.scroll_y()
    }

    /// Renders the document into a new `width_px` x `height_px` WIC bitmap at `dpi` with the
    /// software Direct2D target: the same layout, paint and scene passes the window runs.
    ///
    /// # Errors
    /// Fails when WIC, Direct2D or the scene renderer cannot be created or drawing fails.
    pub(crate) fn render(
        &mut self,
        width_px: u32,
        height_px: u32,
        dpi: u32,
    ) -> Result<DecodedImage, WinError> {
        let size_px = (
            i32::try_from(width_px).unwrap_or(i32::MAX),
            i32::try_from(height_px).unwrap_or(i32::MAX),
        );
        self.resize(size_px, dpi);
        let wic = fault::check(Wic::new())?;
        let factory = fault::check(d2d_factory(false))?;
        let target = WicTarget::new(&factory, &wic, width_px, height_px, dpi as f32);
        let target = fault::check(target)?;
        let images = ImageStore::new(wic.clone());
        let assets = CanvasAssets::with_scene_renderer(images, self.engine.clone(), wic);
        let mut assets = fault::check(assets)?;
        // Layout first: it typesets the scenes of everything visible.
        let _ = self.layout();
        for (id, scene) in self.objects.all_scenes() {
            assets.register_scene(id, scene);
        }
        let mut resources = TargetResources::new(factory, 1);
        let painted = target.paint(Some(self.background()), |render_target| {
            let mut canvas = D2dCanvas::new(render_target, &assets, &mut resources);
            self.paint(&mut canvas);
            canvas.finish()
        });
        fault::check(painted)?;
        fault::check(target.pixels())
    }
}

#[cfg(test)]
mod tests {
    use ssw_core::edit::Selection;
    use ssw_ui::input::{
        Modifiers, PointerButton, PointerEvent, PointerEventKind, PointerType, TextInput,
    };
    use ssw_ui::services::{Clipboard, MemoryClipboard};
    use ssw_ui::theme::DEFAULT_ACCENT;
    use ssw_win::com::ComGuard;

    use super::*;

    const TEXT: &str = "alpha beta\n\ngamma\n";

    fn system() -> SystemTheme {
        SystemTheme {
            theme: Theme::light(DEFAULT_ACCENT),
            dark: false,
            high_contrast: false,
            transparency_effects: true,
            client_animations: true,
            accent: DEFAULT_ACCENT,
        }
    }

    fn com() -> ComGuard {
        ComGuard::apartment_threaded().unwrap()
    }

    fn content(text: &str, kind: DocumentKind) -> PreviewContent {
        let engine = DWriteEngine::new().unwrap();
        let mut content = PreviewContent::new(text, kind, &Visuals::default(), &system(), engine);
        content.resize((400, 200), 96);
        content
    }

    fn key(vk: u16, mods: Modifiers) -> Event {
        Event::Key(KeyEvent::press(vk, mods))
    }

    fn document_text(content: &PreviewContent) -> String {
        content.view.document().borrow().text()
    }

    fn wheel(notches: f32) -> Event {
        Event::Wheel(WheelEvent {
            delta: Point::new(0.0, notches),
            precise: false,
            position: Point::new(50.0, 50.0),
            mods: Modifiers::NONE,
        })
    }

    #[test]
    fn only_navigation_select_all_and_copy_belong_to_the_view() {
        let press = |vk: u16, mods| is_view_key(&KeyEvent::press(vk, mods));
        for vk in [
            vk::LEFT,
            vk::RIGHT,
            vk::UP,
            vk::DOWN,
            vk::HOME,
            vk::END,
            vk::PAGE_UP,
            vk::PAGE_DOWN,
        ] {
            assert!(press(vk, Modifiers::NONE), "{vk:#x}");
            assert!(press(vk, Modifiers::SHIFT), "{vk:#x} extends the selection");
            assert!(!press(vk, Modifiers::ALT), "{vk:#x} with Alt is the host's");
        }
        assert!(press(KEY_A, Modifiers::CTRL) && press(KEY_C, Modifiers::CTRL));
        assert!(press(vk::INSERT, Modifiers::CTRL));
        assert!(!press(KEY_A, Modifiers::NONE) && !press(KEY_C, Modifiers::NONE));
        assert!(
            !press(vk::INSERT, Modifiers::SHIFT),
            "Shift+Insert would paste"
        );
        for vk in [
            vk::TAB,
            vk::RETURN,
            vk::ESCAPE,
            vk::BACK,
            vk::DELETE,
            vk::SPACE,
        ] {
            assert!(!press(vk, Modifiers::NONE), "{vk:#x}");
        }
    }

    #[test]
    fn the_view_is_read_only_but_selects_and_navigates_when_focused() {
        let _com = com();
        let mut c = content(TEXT, DocumentKind::Markdown);
        c.set_focused(true);
        assert!(c.event(&key(KEY_A, Modifiers::CTRL)).handled);
        let selection: Selection = c.view.selection();
        assert_eq!(selection.end() - selection.start(), TEXT.len());
        assert!(c.event(&key(vk::DOWN, Modifiers::NONE)).handled);
        let typed = c.event(&Event::Text(TextInput("x".to_owned())));
        assert!(!typed.handled || document_text(&c) == TEXT);
        assert_eq!(document_text(&c), TEXT, "typing changes nothing");
        assert!(
            !c.event(&key(vk::TAB, Modifiers::NONE)).handled,
            "Tab goes to the host"
        );
        assert!(!c.event(&key(vk::DELETE, Modifiers::NONE)).handled);
        assert_eq!(document_text(&c), TEXT);
    }

    #[test]
    fn keys_wait_for_the_focus() {
        let _com = com();
        let mut c = content(TEXT, DocumentKind::Markdown);
        assert!(
            !c.event(&key(vk::DOWN, Modifiers::NONE)).handled,
            "not focused yet"
        );
        c.set_focused(true);
        assert!(c.event(&key(vk::DOWN, Modifiers::NONE)).handled);
        c.set_focused(false);
        assert!(
            !c.event(&key(vk::DOWN, Modifiers::NONE)).handled,
            "focus lost"
        );
    }

    #[test]
    fn losing_a_focus_the_view_never_had_changes_nothing() {
        let _com = com();
        let mut c = content(TEXT, DocumentKind::Markdown);
        c.set_focused(false);
        assert!(
            !c.event(&key(vk::DOWN, Modifiers::NONE)).handled,
            "still not focused"
        );
        c.set_focused(true);
        assert!(c.event(&key(vk::DOWN, Modifiers::NONE)).handled);
    }

    #[test]
    fn the_wheel_scrolls_and_asks_for_one_repaint() {
        let _com = com();
        let text: String = (0..60).map(|i| format!("Paragraph {i}\n\n")).collect();
        let mut c = content(&text, DocumentKind::Markdown);
        let _ = c.take_repaint();
        assert_eq!(c.scroll_y(), 0.0);
        assert!(c.event(&wheel(-1.0)).handled);
        assert!(c.scroll_y() > 0.0);
        assert!(c.take_repaint(), "a scrolled view repaints");
        assert!(!c.take_repaint(), "once");
        assert!(c.event(&wheel(5.0)).handled);
        assert_eq!(c.scroll_y(), 0.0, "never above the top");
    }

    fn wheel_notch(mods: Modifiers) -> WheelEvent {
        WheelEvent {
            delta: Point::new(0.0, -1.0),
            precise: false,
            position: Point::new(50.0, 50.0),
            mods,
        }
    }

    #[test]
    fn a_wheel_notch_scrolls_the_lines_or_the_page_the_user_set() {
        let _com = com();
        let text: String = (0..200).map(|i| format!("Paragraph {i}\n\n")).collect();
        let scrolled = |lines| {
            let mut c = content(&text, DocumentKind::Markdown);
            assert!(c.wheel(wheel_notch(Modifiers::NONE), lines).handled);
            (c.scroll_y(), c.view.config().line_px())
        };
        for count in [1, 3, 6] {
            let (offset, line) = scrolled(WheelLines::Lines(count));
            assert!(
                (offset - count as f32 * line).abs() < 0.01,
                "{count} lines of {line}: {offset}"
            );
        }
        // The pane is 200 DIPs tall: a page notch must not jump over text nobody has seen.
        let (page, line) = scrolled(WheelLines::Page);
        assert!((100.0..=200.0 - line).contains(&page), "{page}");
    }

    #[test]
    fn ctrl_and_the_wheel_zoom_one_step_per_notch_whatever_the_scroll_setting_is() {
        let _com = com();
        let zoomed = |lines| {
            let mut c = content(TEXT, DocumentKind::Markdown);
            assert!(c.wheel(wheel_notch(Modifiers::CTRL), lines).handled);
            c.view.zoom_percent()
        };
        let one_step = zoomed(WheelLines::DEFAULT);
        assert!(one_step < 100, "a notch down zooms out: {one_step}");
        for lines in [WheelLines::Lines(1), WheelLines::Lines(9), WheelLines::Page] {
            assert_eq!(zoomed(lines), one_step, "{lines:?}");
        }
    }

    #[test]
    fn the_copy_button_of_a_code_block_copies_the_code() {
        let _com = com();
        let mut c = content(
            "intro\n\n```rust\nlet x = 1;\n```\n",
            DocumentKind::Markdown,
        );
        let clipboard = Rc::new(RefCell::new(MemoryClipboard::default()));
        c.set_clipboard(clipboard.clone());
        let mouse = |kind, position| {
            Event::Pointer(PointerEvent {
                kind,
                button: (kind != PointerEventKind::Move).then_some(PointerButton::Left),
                position,
                pointer_type: PointerType::Mouse,
                click_count: u8::from(kind == PointerEventKind::Down),
                mods: Modifiers::NONE,
            })
        };
        // The button is where the pointer becomes a hand. It exists on the block that was
        // painted under the pointer.
        let button = (0..200)
            .step_by(4)
            .find_map(|y| {
                let y = y as f32;
                c.event(&mouse(PointerEventKind::Move, Point::new(200.0, y)));
                c.render(400, 200, 96).unwrap();
                (200..400)
                    .step_by(8)
                    .map(|x| Point::new(x as f32, y))
                    .find(|&point| {
                        c.event(&mouse(PointerEventKind::Move, point));
                        c.take_cursor() == Some(Cursor::Hand)
                    })
            })
            .expect("the code block has a Copy button");
        assert_eq!(clipboard.borrow().text().unwrap(), None);
        c.event(&mouse(PointerEventKind::Down, button));
        c.event(&mouse(PointerEventKind::Up, button));
        assert_eq!(
            clipboard.borrow().text().unwrap().as_deref(),
            Some("let x = 1;\n")
        );
    }

    #[test]
    fn formulas_are_typeset_during_layout_and_handed_out_once() {
        let _com = com();
        let mut c = content("Inline $x^2 + y^2$ math\n", DocumentKind::Markdown);
        let scenes = c.layout();
        assert!(!scenes.is_empty(), "the formula became a scene");
        assert!(c.layout().is_empty(), "scenes are handed out once");
        assert!(!c.needs_repaint_for_scenes());
    }

    #[test]
    fn a_mermaid_document_becomes_a_diagram_scene() {
        let _com = com();
        let mut c = content("graph TD\n  A[Start] --> B[End]\n", DocumentKind::Mermaid);
        assert!(!c.layout().is_empty(), "the diagram was rendered");
    }

    #[test]
    fn rendering_draws_text_on_the_themes_surface_at_any_dpi() {
        let _com = com();
        let mut c = content("# Title\n\nSome text $x^2$ here.\n", DocumentKind::Markdown);
        let image = c.render(300, 200, 96).unwrap();
        assert_eq!((image.width, image.height), (300, 200));
        assert_eq!(
            image.pixel(2, 2),
            Some([255, 255, 255, 255]),
            "the light surface"
        );
        let dark = |x: u32, y: u32| image.pixel(x, y).is_some_and(|p| p[0] < 100 && p[1] < 100);
        assert!((0..200).any(|y| (0..300).any(|x| dark(x, y))), "text ink");
        let sharp = c.render(600, 400, 192).unwrap();
        assert_eq!((sharp.width, sharp.height), (600, 400));
        assert_ne!(sharp.bgra.len(), image.bgra.len());
        // Rendering did not disturb the layout of the window: it is back at 400 x 200 DIPs.
        assert_eq!(c.size, Size::new(600.0 / 2.0, 400.0 / 2.0));
    }

    #[test]
    fn new_visuals_recolor_the_surface_and_switch_the_diagram_palette() {
        let _com = com();
        let mut c = content("text\n", DocumentKind::Markdown);
        let _ = c.take_repaint();
        assert!(!c.objects.is_dark());
        let mut visuals = Visuals::default();
        visuals.set_background(0x0010_1010);
        visuals.set_text(0x00F0_F0F0);
        c.set_visuals(&visuals, &system());
        assert_eq!(c.background(), visuals.background.unwrap());
        assert!(c.objects.is_dark());
        assert!(c.take_repaint());
        let image = c.render(100, 60, 96).unwrap();
        let corner = image.pixel(2, 2).unwrap();
        assert!(
            corner[..3].iter().all(|&channel| channel.abs_diff(16) <= 3),
            "{corner:?}"
        );
    }

    #[test]
    fn the_debug_form_reports_the_size_and_scale_of_the_laid_out_view() {
        let _com = com();
        let mut c = content("x\n", DocumentKind::Markdown);
        c.resize((400, 200), 192);
        let shown = format!("{c:?}");
        assert!(shown.starts_with("PreviewContent {"), "{shown}");
        assert!(shown.contains("scale: 2.0"), "{shown}");
        assert!(
            shown.contains(&format!("size: {:?}", Size::new(200.0, 100.0))),
            "{shown}"
        );
        assert!(shown.contains("view: "), "{shown}");
    }

    #[test]
    fn the_engine_is_shared_with_the_canvas() {
        let _com = com();
        let c = content("x\n", DocumentKind::Markdown);
        assert!(c.engine().bundled_font_count() >= 1);
    }
}
