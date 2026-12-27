//! The window content: the pane layout, title row with tabs, command row, sidebar, one editor
//! per tab, banners and the status bar, composed from the `ssw-ui` widgets (spec §1, §6, §8).
//!
//! [`ShellView`] knows nothing about Win32: it paints on a [`Canvas`], takes [`Event`]s in
//! window DIPs and reports what the user asked for as [`ShellAction`]s. The controller carries
//! the actions out; `ui::window` feeds the view from the window messages. Tests drive it with a
//! recording canvas and the fixed-advance text engine.

use std::borrow::Cow;
use std::fmt;
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Duration;

use ssw_core::command::CommandId;
use ssw_core::edit::Selection;
use ssw_core::i18n::{Arg, Localizer};
use ssw_core::markdown::ast::BlockKind;
use ssw_core::markdown::definitions::normalize_label;
use ssw_core::ops::format::InlineStyle;
use ssw_core::settings::{Settings, SortBy};
use ssw_core::stats;
use ssw_core::text::TextRange;
use ssw_ui::access::{AccessAction, AccessNode, AccessTree, Role};
use ssw_ui::canvas::Canvas;
use ssw_ui::editor::blocks_table::TableControl;
use ssw_ui::editor::highlight::{Language, detect_language};
use ssw_ui::editor::{DocumentKind, EditorConfig, EditorEvent, EditorStrings, EditorView};
use ssw_ui::geometry::{Point, Rect, Size};
use ssw_ui::input::{
    Cursor, Event, FocusEvent, KeyEvent, Modifiers, PointerButton, PointerEvent, PointerEventKind,
    vk,
};
use ssw_ui::services::{Clock, TimerId};
use ssw_ui::shell::banners::{BannerHost, BannerStrings, HostEvent};
use ssw_ui::shell::inspector::{Inspector, InspectorEvent, InspectorStrings};
use ssw_ui::shell::layout::{Backdrop, ChromeHit, Pane, ShellLayout, ShellMode};
use ssw_ui::shell::sidebar::{
    NodeKey, SidebarEvent, SidebarOptions, SidebarStrings, SidebarView, SortKey, TreeSource,
};
use ssw_ui::shell::statusbar::{
    Eol, StatusBar, StatusEvent, StatusInfo, StatusLanguage, StatusStrings,
};
use ssw_ui::shell::tabs::TabHit;
use ssw_ui::shell::titlebar::{FormatState, TitleBar, TitleEvent, TitleStrings};
use ssw_ui::text::TextLayoutEngine;
use ssw_ui::theme::Theme;
use ssw_ui::widget::{
    AccessCx, EventCx, EventResult, FocusManager, LayoutCx, PaintCx, PointerCapture, Requests,
    Widget, WidgetId,
};
use ssw_ui::widgets::tooltip::Tooltip;
use ssw_ui::widgets::{Control, SharedClipboard};

use super::clipboard::key_command;
use super::folds::TabFolds;
use super::history::HistoryHost;
use super::overlays::{NoShortcuts, OverlayAction, OverlayEnv, OverlayRects, Overlays};
use crate::autosave::Autosave;
use crate::documents::{DocEntry, DocMode, Documents};

/// Something the user did that the window cannot carry out by itself.
#[derive(Debug, Clone, PartialEq)]
pub enum ShellAction {
    /// The title or command row: tabs, menu buttons, toggles, the format pill.
    Title(TitleEvent),
    /// The sidebar tree.
    Sidebar(SidebarEvent),
    /// The sidebar entry with this key was dragged out of the window: the drag goes on as one
    /// that other programs take files from.
    DragOut(NodeKey),
    /// A banner button.
    Banner(HostEvent),
    /// A status bar segment.
    Status(StatusEvent),
    /// The editor of the tab with this key.
    Editor(u64, EditorEvent),
    /// An overlay (Quick Open, folder search, palette, heading menu, toolbar) asks the
    /// controller for something.
    Overlay(OverlayAction),
    /// The inspector panel: headings, tabs, backlinks.
    Inspector(InspectorEvent),
    /// The version history panel: a version was selected, restored or the panel closed.
    History(ssw_ui::shell::history::HistoryEvent),
    /// A right click in the editor that no block turned into its own menu (spell, table,
    /// callout): the plain Cut / Copy / Paste / Select all menu belongs at `at` (window DIPs).
    EditorContext {
        /// The tab whose editor was clicked.
        key: u64,
        /// The pointer position.
        at: Point,
    },
    /// Ctrl+C, Ctrl+X, Ctrl+V or Ctrl+Shift+V pressed while the editor has the focus: the
    /// controller runs the command (rich copy, smart paste; see [`super::clipboard`]) instead
    /// of the editor's plain-text one.
    Clipboard(CommandId),
}

/// Configures every editor the view creates (block renderers, spell checking, object
/// provider): the platform layer sets it once and each new tab's editor passes through it.
/// It returns the [`TableControl`] of the table renderer it registered with the editor, if it
/// registered one: the table commands that need the host (copy as Markdown / CSV / HTML, edit
/// as raw Markdown) run through it.
pub type EditorSetup = Rc<dyn Fn(&mut EditorView) -> Option<TableControl>>;

/// One tab: its document (shared with other tabs), its editor and its workspace root.
#[derive(Debug)]
pub struct TabView {
    /// Unique within the window.
    pub key: u64,
    /// The shared document.
    pub entry: Rc<DocEntry>,
    /// The editor over the document.
    pub editor: EditorView,
    /// The host side of the editor's table renderer (see [`EditorSetup`]).
    pub table: Option<TableControl>,
    /// The workspace root of the tab.
    pub workspace: Option<PathBuf>,
    /// The folded headings (spec §2.8).
    pub folds: TabFolds,
}

impl TabView {
    /// Whether the text cannot be changed here: a read-only file or a help page.
    #[must_use]
    pub fn is_read_only(&self) -> bool {
        self.entry.is_read_only() || self.editor.is_read_only()
    }
}

/// What the view is built from.
pub struct ViewConfig {
    /// Messages of the active locale.
    pub localizer: Rc<Localizer>,
    /// The colors.
    pub theme: Theme,
    /// Window size in DIPs.
    pub size: Size,
    /// `dpi / 96`.
    pub scale: f32,
    /// Times typing groups for undo.
    pub clock: Rc<dyn Clock>,
    /// The clipboard of copy, cut and paste.
    pub clipboard: SharedClipboard,
    /// The user's settings.
    pub settings: Settings,
}

impl fmt::Debug for ViewConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ViewConfig")
            .field("size", &self.size)
            .field("scale", &self.scale)
            .finish_non_exhaustive()
    }
}

/// The widget that receives an event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Target {
    Title,
    Sidebar,
    Banners,
    Editor,
    Inspector,
    Status,
}

/// The word count of the whole document a tab shows, and when it was counted.
#[derive(Debug, Clone, Copy)]
struct WordCount {
    tab: u64,
    version: u64,
    words: usize,
    at: Duration,
}

/// What the status bar was last computed from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct StatusKey {
    tab: u64,
    version: u64,
    anchor: usize,
    head: usize,
    zoom: u32,
    format: (bool, bool, bool),
    /// Encoding, BOM and line endings: the status bar shows them and the user changes them
    /// without touching the text.
    file_format: ssw_io::encoding::TextFormat,
    /// What the status bar shows as the language: a choice or a new detection changes it
    /// without touching the text.
    language: StatusLanguage,
}

/// The composed window content.
pub struct ShellView {
    localizer: Rc<Localizer>,
    theme: Theme,
    layout: ShellLayout,
    root: WidgetId,
    titlebar: TitleBar,
    statusbar: StatusBar,
    banners: BannerHost,
    sidebar: Option<SidebarView>,
    inspector: Inspector,
    /// The sidebar entry whose inline rename box opens at the next layout (it needs the text
    /// engine of the window).
    pending_rename: Option<u64>,
    /// Find, Go to line, Quick Open, folder search and the editor popups.
    overlays: Overlays,
    /// The version history panel over the editor area.
    history: HistoryHost,
    /// A right click the editor ignored; becomes [`ShellAction::EditorContext`].
    editor_context: Option<(u64, Point)>,
    /// A sidebar entry that left the window; becomes [`ShellAction::DragOut`].
    drag_out: Option<NodeKey>,
    tabs: Vec<TabView>,
    active: Option<usize>,
    next_key: u64,
    clock: Rc<dyn Clock>,
    clipboard: SharedClipboard,
    editor_config: EditorConfig,
    editor_strings: EditorStrings,
    editor_setup: Option<EditorSetup>,
    sidebar_options: SidebarOptions,
    sidebar_font_size: f32,
    focus: FocusManager,
    capture: PointerCapture,
    requests: Requests,
    focus_target: Target,
    hover: Option<Target>,
    capture_target: Option<Target>,
    refocus_editor: bool,
    /// The pane whose control takes the keyboard focus once the controls are laid out.
    pane_focus: Option<Target>,
    /// The one tooltip of the window: its target and text follow the control under the pointer.
    tooltip: Tooltip,
    status_key: Option<StatusKey>,
    words: Option<WordCount>,
    /// Brings the word count up to date once typing pauses.
    words_timer: TimerId,
}

impl fmt::Debug for ShellView {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShellView")
            .field("layout", &self.layout)
            .field("tabs", &self.tabs.len())
            .field("active", &self.active)
            .finish_non_exhaustive()
    }
}

/// How much of the first line of a document the language detection reads: more than any shebang
/// or markup declaration needs, and little enough for a minified file that is one huge line.
const DETECT_HEAD_BYTES: usize = 256;

/// The word count of the whole document reads all of it, so while the text keeps changing it is
/// counted at most this often; the status bar shows the previous count meanwhile.
const WORD_COUNT_INTERVAL: Duration = Duration::from_millis(500);

/// The language a plain-text file is coloured as: the one its name, extension, shebang or
/// markup declaration names ([`detect_language`]); none for an untitled document or when
/// nothing identifies one.
fn plain_language_of(entry: &DocEntry) -> Option<Language> {
    let path = entry.path()?;
    let document = entry.document().borrow();
    let buffer = document.buffer();
    let line = buffer.line_range(0);
    let end = line.end.min(line.start + DETECT_HEAD_BYTES);
    let head = buffer.slice(TextRange::new(line.start, end));
    detect_language(&path.to_string_lossy(), &head)
}

/// Makes `editor` present `entry` the way the file type wants (spec §4.1): live Markdown, plain
/// lines (coloured by the language of the file), or a whole Mermaid diagram.
fn present_as(editor: &mut EditorView, entry: &DocEntry) {
    let kind = match entry.mode() {
        DocMode::Markdown => DocumentKind::Markdown,
        DocMode::Plain => DocumentKind::PlainText,
        DocMode::Mermaid => DocumentKind::Mermaid,
    };
    // What the user chose for the document (also "no language") beats what the text says.
    let language = entry
        .language_choice()
        .unwrap_or_else(|| plain_language_of(entry));
    if editor.config().document_kind != kind || editor.config().plain_language != language {
        let mut config = editor.config().clone();
        config.document_kind = kind;
        config.plain_language = language;
        editor.set_config(config);
    }
}

/// The sidebar options the settings describe.
#[must_use]
pub fn sidebar_options(settings: &Settings) -> SidebarOptions {
    let sidebar = &settings.sidebar;
    SidebarOptions {
        sort: match sidebar.sort_by {
            SortBy::Name => SortKey::Name,
            SortBy::DateModified => SortKey::Modified,
            SortBy::DateCreated => SortKey::Created,
            SortBy::Kind => SortKey::Kind,
        },
        descending: sidebar.sort_descending,
        folders_first: sidebar.folders_first,
        show_extensions: sidebar.show_extensions,
        show_hidden: sidebar.show_hidden_items,
        hide_images: sidebar.hide_images,
        hide_non_markdown: sidebar.hide_non_markdown,
        show_modified: sidebar.show_modified_date,
    }
}

impl ShellView {
    /// A view with no tabs and no workspace.
    #[must_use]
    pub fn new(config: ViewConfig) -> Self {
        let ViewConfig {
            localizer,
            theme,
            size,
            scale,
            clock,
            clipboard,
            settings,
        } = config;
        let mut layout = ShellLayout::new(size, scale);
        layout.set_sidebar_visible(false);
        layout.set_status_bar_visible(settings.appearance.show_status_bar);
        let mut titlebar = TitleBar::new(TitleStrings::from_localizer(&localizer));
        titlebar.set_pill_visible(settings.appearance.show_format_pill);
        titlebar.set_panes_open(false, false);
        titlebar.set_format_enabled(false);
        Self {
            theme,
            layout,
            root: WidgetId::allocate(),
            titlebar,
            statusbar: StatusBar::new(StatusStrings::from_localizer(&localizer)),
            banners: BannerHost::new(BannerStrings::from_localizer(&localizer)),
            sidebar: None,
            inspector: Inspector::new(InspectorStrings::from_localizer(&localizer)),
            pending_rename: None,
            overlays: Overlays::new(&localizer, &clipboard, &NoShortcuts),
            history: HistoryHost::new(Rc::clone(&localizer)),
            editor_context: None,
            drag_out: None,
            tabs: Vec::new(),
            active: None,
            next_key: 1,
            clock,
            clipboard,
            editor_config: EditorConfig::from_settings(&settings),
            editor_strings: EditorStrings::new(&localizer),
            editor_setup: None,
            sidebar_options: sidebar_options(&settings),
            sidebar_font_size: settings.appearance.sidebar_font_size,
            focus: FocusManager::new(),
            capture: PointerCapture::new(),
            requests: Requests::new(),
            focus_target: Target::Editor,
            hover: None,
            capture_target: None,
            refocus_editor: false,
            pane_focus: None,
            tooltip: Tooltip::new("", Rect::ZERO),
            status_key: None,
            words: None,
            words_timer: TimerId::allocate(),
            localizer,
        }
    }

    // ----- state ---------------------------------------------------------------------------

    /// The pane geometry.
    #[must_use]
    pub fn layout(&self) -> &ShellLayout {
        &self.layout
    }

    /// The pane geometry, for the pane toggles and the display mode.
    pub fn layout_mut(&mut self) -> &mut ShellLayout {
        &mut self.layout
    }

    /// The colors.
    #[must_use]
    pub fn theme(&self) -> &Theme {
        &self.theme
    }

    /// Switches the colors.
    pub fn set_theme(&mut self, theme: Theme) {
        self.theme = theme;
        self.requests.invalidate_all();
    }

    /// Resizes the view (window DIPs) and changes the DPI scale.
    pub fn resize(&mut self, size: Size, scale: f32) {
        self.layout.set_size(size);
        self.layout.set_scale(scale);
        self.requests.invalidate_all();
    }

    /// The host requests (repaint, timers, cursor) the widgets made since the last call.
    pub fn requests_mut(&mut self) -> &mut Requests {
        &mut self.requests
    }

    /// The title bar (tabs, pill state).
    #[must_use]
    pub fn titlebar(&self) -> &TitleBar {
        &self.titlebar
    }

    /// The banner stack of the active document.
    pub fn banners_mut(&mut self) -> &mut BannerHost {
        &mut self.banners
    }

    /// The sidebar, when a workspace is open.
    #[must_use]
    pub fn sidebar(&self) -> Option<&SidebarView> {
        self.sidebar.as_ref()
    }

    /// The sidebar, when a workspace is open.
    pub fn sidebar_mut(&mut self) -> Option<&mut SidebarView> {
        self.sidebar.as_mut()
    }

    /// The inspector panel.
    #[must_use]
    pub fn inspector(&self) -> &Inspector {
        &self.inspector
    }

    /// The inspector panel, for [`super::inspector`] to feed.
    pub fn inspector_mut(&mut self) -> &mut Inspector {
        &mut self.inspector
    }

    /// Asks for the inline rename box of the sidebar entry `key` (F2, "New file here"): it
    /// opens at the next layout, which has the window's text engine.
    pub fn request_rename(&mut self, key: u64) {
        self.pending_rename = Some(key);
        self.requests.invalidate_all();
    }

    /// Sets the configuration every editor passes through; applies it to the open tabs now.
    pub fn set_editor_setup(&mut self, setup: EditorSetup) {
        for tab in &mut self.tabs {
            tab.table = setup(&mut tab.editor);
        }
        self.editor_setup = Some(setup);
        self.requests.invalidate_all();
    }

    /// The id of the window's root access node.
    #[must_use]
    pub fn root_id(&self) -> WidgetId {
        self.root
    }

    /// The accessibility tree of the window: a window node over what is on screen of the title
    /// bar, the sidebar, the banners, the active editor, the inspector, the history, the
    /// overlays and the status bar.
    #[must_use]
    pub fn access_tree(&self, text: &dyn TextLayoutEngine, title: &str) -> AccessTree {
        let mut tree = AccessTree::new(self.root);
        let theme = self.theme;
        let cx = AccessCx::new(self.root, &theme, self.layout.scale(), text, &self.focus);
        let rects = self.layout.rects();
        let mut children = Vec::new();
        if rects.title_row.is_some() {
            self.titlebar
                .access(&cx.for_widget(self.titlebar.id()), &mut tree);
            children.push(self.titlebar.id());
        }
        // The folder search panel covers the tree while it is shown.
        if let Some(sidebar) = &self.sidebar
            && rects.sidebar.is_some()
            && !self.overlays.folder_search_visible()
        {
            sidebar.access(&cx.for_widget(sidebar.id()), &mut tree);
            children.push(sidebar.id());
        }
        if self.banners.content_height() > 0.0 {
            self.banners
                .access(&cx.for_widget(self.banners.id()), &mut tree);
            children.push(self.banners.id());
        }
        if let Some(tab) = self.active_tab() {
            let id = tab.editor.id();
            tab.editor.access(&cx.for_widget(id), &mut tree);
            // The editor does not know its file: a read-only one takes no text either.
            if let Some(node) = tree.node(id).filter(|_| tab.is_read_only()) {
                let mut node = node.clone();
                node.state.read_only = true;
                tree.insert(node);
            }
            children.push(id);
        }
        if rects.inspector.is_some() {
            self.inspector
                .access(&cx.for_widget(self.inspector.id()), &mut tree);
            children.push(self.inspector.id());
        }
        children.extend(self.history.access(&cx, &mut tree));
        children.extend(self.overlays.shown_access(&cx, &mut tree));
        if rects.status_bar.is_some() {
            self.statusbar
                .access(&cx.for_widget(self.statusbar.id()), &mut tree);
            children.push(self.statusbar.id());
        }
        let size = self.layout.size();
        tree.insert(
            AccessNode::new(
                self.root,
                Role::Window,
                title,
                Rect::new(0.0, 0.0, size.width, size.height),
            )
            .with_children(children),
        );
        tree
    }

    /// Carries out an access action that assistive technology requested on node `id` (an item of
    /// an overlay, the version history, the title bar, the sidebar, the banners, the inspector or
    /// the status bar, or the editor); returns what the widgets asked of the shell. The keyboard
    /// follows a focus the action moved.
    pub fn perform_access(
        &mut self,
        id: WidgetId,
        action: &AccessAction,
        text: &dyn TextLayoutEngine,
    ) -> Vec<ShellAction> {
        let theme = self.theme;
        let scale = self.layout.scale();
        let focused = self.focus.focused();
        let performer = {
            let Self {
                titlebar,
                sidebar,
                banners,
                inspector,
                statusbar,
                overlays,
                history,
                tabs,
                active,
                focus,
                focus_target,
                capture,
                requests,
                ..
            } = self;
            let mut cx = EventCx::new(id, &theme, scale, text, focus, capture, requests);
            if overlays.perform_item(&mut cx, id, action) || history.perform(&mut cx, action) {
                // The overlays and the history take the keys before the panes do.
                *focus_target
            } else if titlebar.perform_item(&mut cx, id, action) {
                Target::Title
            } else if sidebar
                .as_mut()
                .is_some_and(|sidebar| sidebar.perform_item(&mut cx, id, action))
            {
                Target::Sidebar
            } else if banners.perform(&mut cx, action) {
                Target::Banners
            } else if inspector.perform_item(&mut cx, id, action) {
                Target::Inspector
            } else if statusbar.perform_item(&mut cx, id, action) {
                Target::Status
            } else {
                if let Some(tab) = active.and_then(|index| tabs.get_mut(index))
                    && tab.editor.id() == id
                {
                    tab.editor.perform(&mut cx, action);
                }
                Target::Editor
            }
        };
        if self.focus.focused() != focused {
            self.focus_target = performer;
        }
        self.dispatch_focus(text);
        self.collect()
    }

    /// The sidebar view options in force.
    #[must_use]
    pub fn sidebar_options(&self) -> SidebarOptions {
        self.sidebar_options
    }

    /// Replaces the sidebar view options (settings changed).
    pub fn set_sidebar_options(&mut self, options: SidebarOptions) {
        self.sidebar_options = options;
        if let Some(sidebar) = self.sidebar.as_mut() {
            sidebar.set_options(options);
        }
    }

    /// Sets the font size of the sidebar (settings changed); its rows follow.
    pub fn set_sidebar_font_size(&mut self, size: f32) {
        self.sidebar_font_size = size;
        if let Some(sidebar) = self.sidebar.as_mut() {
            sidebar.set_font_size(size);
        }
    }

    /// Shows the workspace of `source` in the sidebar; `None` removes the sidebar content.
    pub fn set_workspace(&mut self, source: Option<Box<dyn TreeSource>>) {
        self.sidebar = source.map(|source| {
            let mut sidebar = SidebarView::new(
                SidebarStrings::from_localizer(&self.localizer),
                source,
                Rc::clone(&self.clipboard),
                self.sidebar_options,
            );
            sidebar.set_font_size(self.sidebar_font_size);
            sidebar
        });
        self.requests.invalidate_all();
    }

    /// The folder of the tree that files dropped at `point` land in. `None` outside the tree
    /// and where the user does not see it: a hidden sidebar, or one that shows the folder search.
    #[must_use]
    pub fn tree_drop_target(&self, point: Point) -> Option<NodeKey> {
        self.layout.rects().sidebar?;
        self.sidebar
            .as_ref()
            .filter(|_| !self.overlays.folder_search_visible())?
            .drop_target_at(point)
    }

    /// Whether `point` is over the text of the active document, not a banner, another pane, the
    /// version history or an overlay that takes the pointer there.
    #[must_use]
    pub fn is_over_text(&self, point: Point) -> bool {
        self.target_at(point) == Some(Target::Editor)
            && !self.history.is_open()
            && !self.overlays.covers_text(point)
    }

    /// Whether the status bar and the sidebar toggle states shown on the title bar match the
    /// layout.
    fn sync_toggles(&mut self) {
        self.titlebar.set_panes_open(
            self.layout.sidebar_visible(),
            self.layout.inspector_visible(),
        );
    }

    /// Shows or hides the sidebar (Ctrl+Shift+E).
    pub fn toggle_sidebar(&mut self) {
        self.layout.toggle_sidebar();
        self.sync_toggles();
        self.requests.invalidate_all();
    }

    /// Shows or hides the inspector (Ctrl+Shift+I).
    pub fn toggle_inspector(&mut self) {
        self.layout.toggle_inspector();
        self.sync_toggles();
        self.requests.invalidate_all();
    }

    /// Shows or hides the B I U pill.
    pub fn toggle_format_pill(&mut self) {
        let visible = self.titlebar.pill_visible();
        self.titlebar.set_pill_visible(!visible);
        self.requests.invalidate_all();
    }

    /// Text dragged out of the editor of tab `source_key` and released at `position` (window
    /// DIPs): dropped on another tab of the row it goes to that tab's caret and, unless `copy`,
    /// leaves `source` (spec §2.4). Returns whether a tab took it; a release anywhere else, on
    /// a tab that shows the same document or on a read-only tab changes nothing.
    pub fn drop_text_on_tab(
        &mut self,
        source_key: u64,
        text: &str,
        source: TextRange,
        copy: bool,
        position: Point,
    ) -> bool {
        let target_key = match self.titlebar.tabs().hit_test(position) {
            Some(TabHit::Tab(key) | TabHit::Close(key)) if key != source_key => key,
            _ => return false,
        };
        let from = self.tabs.iter().position(|tab| tab.key == source_key);
        let to = self.tabs.iter().position(|tab| tab.key == target_key);
        let (Some(from), Some(to)) = (from, to) else {
            return false;
        };
        if Rc::ptr_eq(&self.tabs[from].entry, &self.tabs[to].entry) {
            return false;
        }
        // A target that refuses the text (a read-only Help page) must not cost the source
        // its text.
        if !self.tabs[to].editor.insert_text(text) {
            return false;
        }
        if !copy {
            self.tabs[from].editor.remove_range(source);
        }
        self.requests.invalidate_all();
        true
    }

    /// The gutter chevron of tab `key`: folds or unfolds the heading block starting at
    /// `heading_start` (spec §2.8).
    pub fn toggle_fold(&mut self, key: u64, heading_start: usize) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.key == key) {
            tab.folds.toggle(&mut tab.editor, heading_start);
            self.requests.invalidate_all();
        }
    }

    /// Unfolds the sections of tab `key` that hide `range` (a search match, spec §7).
    pub fn unfold_containing(&mut self, key: u64, range: TextRange) {
        if let Some(tab) = self.tabs.iter_mut().find(|tab| tab.key == key)
            && tab.folds.unfold_containing(&mut tab.editor, range)
        {
            self.requests.invalidate_all();
        }
    }

    /// View → Fold all / Unfold all on the active tab (spec §2.8). False without a Markdown
    /// tab.
    pub fn fold_all(&mut self, fold: bool) -> bool {
        let Some(tab) = self
            .active_tab_mut()
            .filter(|tab| tab.editor.config().document_kind == DocumentKind::Markdown)
        else {
            return false;
        };
        if fold {
            tab.folds.fold_all(&mut tab.editor);
        } else {
            tab.folds.unfold_all(&mut tab.editor);
        }
        self.requests.invalidate_all();
        true
    }

    /// A click on `[^label]` in tab `key` (spec §3): the caret goes to the text of the
    /// footnote definition. A reference without a definition stays where it is.
    pub fn jump_to_footnote(&mut self, key: u64, label: &str) {
        let Some(tab) = self.tabs.iter_mut().find(|tab| tab.key == key) else {
            return;
        };
        // Labels match the way the parser matches them: case-folded, whitespace collapsed.
        let wanted = normalize_label(label);
        let target = {
            let document = tab.entry.document().borrow();
            document
                .ast()
                .iter_blocks()
                .find(|block| {
                    matches!(&block.kind, BlockKind::FootnoteDefinition { label: own } if normalize_label(own) == wanted)
                })
                .map(|block| {
                    let after_prefix = block.markers.first().map_or(block.range.start, |m| m.end);
                    let text = document.buffer().slice(TextRange::new(after_prefix, block.range.end));
                    after_prefix + (text.len() - text.trim_start().len())
                })
        };
        if let Some(at) = target {
            tab.editor.go_to(Selection::caret(at));
            self.requests.invalidate_all();
        }
    }

    /// View → Word wrap (spec §4.1): wraps long lines at the window edge or lets them run on
    /// and scroll sideways, for the active tab. Only a tab that shows plain text has the
    /// choice: `false` (and nothing changes) for a Markdown or Mermaid tab, a plain file shown
    /// as Markdown and a window without tabs. The choice belongs to the tab, like the other
    /// ways of presenting it, and starts wrapped.
    pub fn toggle_word_wrap(&mut self) -> bool {
        let Some(editor) = self
            .active_tab_mut()
            .map(|tab| &mut tab.editor)
            .filter(|editor| editor.config().document_kind == DocumentKind::PlainText)
        else {
            return false;
        };
        let mut config = editor.config().clone();
        config.wrap = !config.wrap;
        editor.set_config(config);
        self.requests.invalidate_all();
        true
    }

    /// View → Render as Markdown (spec §4.1): shows the active plain-text file as live
    /// Markdown, or back as plain lines. The document is the same, so every tab that shows it
    /// follows; the file is saved exactly as before. `false` (and nothing changes) for a
    /// document that is not a plain-text file and without a tab.
    pub fn toggle_render_as_markdown(&mut self) -> bool {
        let Some(entry) = self.active_tab().map(|tab| Rc::clone(&tab.entry)) else {
            return false;
        };
        if !entry.set_render_as_markdown(!entry.render_as_markdown()) {
            return false;
        }
        for tab in self
            .tabs
            .iter_mut()
            .filter(|tab| Rc::ptr_eq(&tab.entry, &entry))
        {
            present_as(&mut tab.editor, &entry);
        }
        // The word count of the status bar follows the document's kind.
        self.words = None;
        self.status_key = None;
        self.requests.invalidate_all();
        true
    }

    /// Changes the display mode (normal, editor-only, full screen, Zen).
    pub fn set_mode(&mut self, mode: ShellMode) {
        self.layout.set_mode(mode);
        self.sync_toggles();
        self.requests.invalidate_all();
    }

    // ----- tabs ----------------------------------------------------------------------------

    /// Appends a tab showing `entry` and makes it the active one. Returns its key.
    pub fn add_tab(&mut self, entry: Rc<DocEntry>, workspace: Option<PathBuf>) -> u64 {
        self.push_tab(entry, workspace, None)
    }

    /// Appends `moved`, a tab taken out of another window ([`ShellView::close_tab`]), and makes
    /// it the active one. Unlike [`ShellView::add_tab`] the tab keeps the folds and the scroll
    /// position it has now, not the ones the file was opened with, and what belongs to the tab
    /// rather than to its document: read-only, word wrap, typewriter and focus mode. Returns its
    /// key.
    pub fn add_moved_tab(&mut self, moved: TabView) -> u64 {
        let old = moved.editor;
        let carried = Some((moved.folds, old.scroll_y()));
        let key = self.push_tab(moved.entry, moved.workspace, carried);
        // `push_tab` put the new tab last.
        let last = self.tabs.len() - 1;
        let editor = &mut self.tabs[last].editor;
        let mut config = editor.config().clone();
        config.wrap = old.config().wrap;
        editor.set_config(config);
        editor.set_read_only(old.is_read_only());
        editor.set_typewriter(old.typewriter());
        editor.set_focus_mode(old.focus_mode());
        key
    }

    /// The position a tab dropped at `point` takes in the tab row; `None` when `point` is not on
    /// the row or the row is hidden.
    #[must_use]
    pub fn tab_drop_index(&self, point: Point) -> Option<usize> {
        self.layout.rects().title_row?;
        self.titlebar.tabs().drop_index_at(point)
    }

    /// Like [`ShellView::add_moved_tab`], but the tab takes position `index`, one that
    /// [`ShellView::tab_drop_index`] gave.
    pub fn insert_moved_tab(&mut self, moved: TabView, index: usize) -> u64 {
        let key = self.add_moved_tab(moved);
        self.titlebar.tabs_mut().move_to(key, index);
        self.reorder_tab(self.tabs.len() - 1, index);
        key
    }

    /// Appends a tab showing `entry` with the folds and scroll position `carried` from the
    /// tab it replaces, or else the ones the file was left with (spec §6).
    fn push_tab(
        &mut self,
        entry: Rc<DocEntry>,
        workspace: Option<PathBuf>,
        carried: Option<(TabFolds, f32)>,
    ) -> u64 {
        let key = self.next_key;
        self.next_key += 1;
        match entry.path() {
            Some(path) => {
                self.titlebar
                    .tabs_mut()
                    .add_file(key, &path.to_string_lossy());
            }
            None => {
                let title = entry.title(&self.localizer);
                self.titlebar.tabs_mut().add_untitled(key, &title);
            }
        }
        let mut editor = EditorView::new(Rc::clone(entry.document()), Rc::clone(&self.clock));
        editor.set_config(self.editor_config.clone());
        present_as(&mut editor, &entry);
        editor.set_strings(self.editor_strings.clone());
        editor.set_clipboard(Rc::clone(&self.clipboard));
        let table = self
            .editor_setup
            .as_ref()
            .and_then(|setup| setup(&mut editor));
        let (mut folds, scroll) = match carried {
            Some((folds, scroll)) => (folds, Some(scroll)),
            None => {
                let remembered = entry.remembered_view();
                let folds = remembered.as_ref().map_or_else(TabFolds::default, |view| {
                    TabFolds::from_offsets(&entry.document().borrow(), &view.folds)
                });
                (folds, remembered.map(|view| view.scroll_delta))
            }
        };
        if let Some(scroll) = scroll {
            editor.set_scroll_y(scroll);
        }
        folds.attach(&mut editor);
        self.tabs.push(TabView {
            key,
            entry,
            editor,
            table,
            workspace,
            folds,
        });
        self.activate_tab(key);
        key
    }

    /// Opens `entry` as the result of "open a file": an active tab that is a pristine untitled
    /// document (see [`DocEntry::is_pristine_untitled`]) is replaced and its document released,
    /// every other tab stays. Returns the key of the new tab.
    pub fn open_tab(
        &mut self,
        entry: Rc<DocEntry>,
        workspace: Option<PathBuf>,
        docs: &Documents,
    ) -> u64 {
        let unused = self
            .active_tab()
            .filter(|tab| tab.entry.is_pristine_untitled())
            .map(|tab| tab.key);
        if let Some(removed) = unused.and_then(|key| self.close_tab(key)) {
            docs.release(&removed.entry);
        }
        self.add_tab(entry, workspace)
    }

    /// Makes the tab with `key` active. Returns whether it exists.
    pub fn activate_tab(&mut self, key: u64) -> bool {
        let Some(index) = self.tabs.iter().position(|tab| tab.key == key) else {
            return false;
        };
        self.active = Some(index);
        let doc = Rc::clone(self.tabs[index].entry.document());
        self.overlays.set_document(&doc);
        self.titlebar.tabs_mut().set_active_key(key);
        self.banners.clear();
        self.focus_target = Target::Editor;
        self.refocus_editor = true;
        self.status_key = None;
        self.requests.invalidate_all();
        true
    }

    /// Removes the tab with `key`. When it was the active one the neighbour becomes active;
    /// otherwise the active tab stays. Returns the removed tab.
    pub fn close_tab(&mut self, key: u64) -> Option<TabView> {
        let index = self.tabs.iter().position(|tab| tab.key == key)?;
        let active_key = self.active_tab().map(|tab| tab.key);
        let removed = self.tabs.remove(index);
        self.titlebar.tabs_mut().remove(key);
        if let Some(active) = active_key.filter(|&active| active != key) {
            self.active = self.tabs.iter().position(|tab| tab.key == active);
            self.titlebar.tabs_mut().set_active_key(active);
            self.requests.invalidate_all();
            return Some(removed);
        }
        self.banners.clear();
        self.status_key = None;
        if self.tabs.is_empty() {
            self.active = None;
            self.statusbar.clear();
        } else {
            let next = index.min(self.tabs.len() - 1);
            self.active = Some(next);
            let doc = Rc::clone(self.tabs[next].entry.document());
            self.overlays.set_document(&doc);
            let next_key = self.tabs[next].key;
            self.titlebar.tabs_mut().set_active_key(next_key);
            self.refocus_editor = true;
        }
        self.requests.invalidate_all();
        Some(removed)
    }

    /// Moves the tab `from` to `to` (a drag reorder already applied to the strip).
    pub fn reorder_tab(&mut self, from: usize, to: usize) {
        if from < self.tabs.len() && to < self.tabs.len() {
            let active_key = self.active_tab().map(|tab| tab.key);
            let tab = self.tabs.remove(from);
            self.tabs.insert(to, tab);
            self.active = active_key.and_then(|key| self.tabs.iter().position(|t| t.key == key));
        }
    }

    /// The tabs, left to right.
    #[must_use]
    pub fn tabs(&self) -> &[TabView] {
        &self.tabs
    }

    /// The tabs, left to right.
    pub fn tabs_mut(&mut self) -> &mut [TabView] {
        &mut self.tabs
    }

    /// The tab with `key`.
    #[must_use]
    pub fn tab(&self, key: u64) -> Option<&TabView> {
        self.tabs.iter().find(|tab| tab.key == key)
    }

    /// The active tab.
    #[must_use]
    pub fn active_tab(&self) -> Option<&TabView> {
        self.active.and_then(|index| self.tabs.get(index))
    }

    /// The active tab.
    pub fn active_tab_mut(&mut self) -> Option<&mut TabView> {
        self.active.and_then(|index| self.tabs.get_mut(index))
    }

    /// The active tab's editor.
    pub fn active_editor_mut(&mut self) -> Option<&mut EditorView> {
        self.active_tab_mut().map(|tab| &mut tab.editor)
    }

    /// Runs a table command that needs the host (copy as Markdown / CSV / HTML on the
    /// clipboard, edit as raw Markdown) on the table around the caret of the active editor.
    /// False for other commands, with no table at the caret, without an editor that has a
    /// table renderer, and when the clipboard refused.
    pub fn run_table_command(&mut self, command: CommandId) -> bool {
        let clipboard = Rc::clone(&self.clipboard);
        let Some(tab) = self.active.and_then(|index| self.tabs.get_mut(index)) else {
            return false;
        };
        tab.table
            .as_ref()
            .is_some_and(|table| table.execute(&mut tab.editor, &clipboard, command))
    }

    /// Refreshes the tab titles and dirty dots, the way each editor presents its document (a
    /// Save as can change the file type) and the folds of documents that changed. A document
    /// with unsaved changes has a dot unless `autosave` is on and writes it.
    pub fn sync_tabs(&mut self, autosave: bool) {
        for tab in &mut self.tabs {
            present_as(&mut tab.editor, &tab.entry);
            tab.folds.sync(&mut tab.editor);
            let tabs = self.titlebar.tabs_mut();
            if let Some(path) = tab.entry.path() {
                let path = path.to_string_lossy();
                if tabs.path_of(tab.key) != Some(&*path) {
                    tabs.set_path(tab.key, &path);
                }
            }
            let autosaved = autosave && Autosave::autosavable(&tab.entry);
            tabs.set_dirty(tab.key, tab.entry.is_dirty() && !autosaved);
        }
    }

    /// Applies new editor settings (fonts, spacing, zoom) to every editor.
    pub fn set_editor_config(&mut self, config: EditorConfig) {
        for tab in &mut self.tabs {
            // How a document is presented (Markdown, plain text, Mermaid; wrapping; the
            // language it is coloured as) belongs to the tab, not to the settings.
            let mut own = config.clone();
            own.document_kind = tab.editor.config().document_kind;
            own.wrap = tab.editor.config().wrap;
            own.plain_language = tab.editor.config().plain_language;
            tab.editor.set_config(own);
        }
        self.editor_config = config;
        self.requests.invalidate_all();
    }

    /// Sets the app-wide zoom on every editor.
    pub fn set_zoom_percent(&mut self, percent: u32) {
        for tab in &mut self.tabs {
            tab.editor.set_zoom_percent(percent);
        }
        self.editor_config.zoom_percent = percent;
        self.status_key = None;
        self.requests.invalidate_all();
    }

    // ----- panes and focus -----------------------------------------------------------------

    /// F6: moves the keyboard focus to the next (or previous) pane and returns it. The title
    /// bar owns the focus of the title row and of the command row, so they are one stop: from
    /// the title bar F6 goes on to the pane below the command row (stepping onto the command
    /// row would leave the focus where it is, forever), and Shift+F6 lands on the title row.
    pub fn next_pane(&mut self, forward: bool) -> Pane {
        let current = self.focused_pane();
        let pane = match self.layout.next_pane(Some(current), forward) {
            Pane::CommandRow if forward => self.layout.next_pane(Some(Pane::CommandRow), true),
            Pane::CommandRow => Pane::TitleRow,
            pane => pane,
        };
        // No pane stands for the banners, so they never get the focus from here.
        self.focus_target = match pane {
            Pane::TitleRow | Pane::CommandRow => Target::Title,
            Pane::Sidebar => Target::Sidebar,
            Pane::Editor => Target::Editor,
            Pane::Inspector => Target::Inspector,
            Pane::StatusBar => Target::Status,
        };
        // The controls of a pane are known to the next layout, which has the text engine.
        self.refocus_editor = self.focus_target == Target::Editor;
        self.pane_focus = Some(self.focus_target);
        self.requests.invalidate_all();
        pane
    }

    /// The controls of the pane `target` the keyboard can reach, in tab order, with their roles.
    /// None for the editor, which is one control.
    fn pane_stops(&self, target: Target, text: &dyn TextLayoutEngine) -> Vec<(WidgetId, Role)> {
        let control: Option<&dyn Control> = match target {
            Target::Title => Some(&self.titlebar as &dyn Control),
            Target::Sidebar if self.overlays.folder_search_visible() => {
                Some(self.overlays.folder_search() as &dyn Control)
            }
            Target::Sidebar => self.sidebar.as_ref().map(|sidebar| sidebar as &dyn Control),
            Target::Inspector => Some(&self.inspector as &dyn Control),
            Target::Status => Some(&self.statusbar as &dyn Control),
            Target::Banners | Target::Editor => None,
        };
        let theme = self.theme;
        let cx = AccessCx::new(self.root, &theme, self.layout.scale(), text, &self.focus);
        let mut tree = AccessTree::new(self.root);
        if let Some(control) = control {
            control.access(&cx.for_widget(control.id()), &mut tree);
        }
        self.focus
            .tab_order()
            .iter()
            .filter_map(|&id| tree.node(id).map(|node| (id, node.role)))
            .collect()
    }

    /// Gives the keyboard focus to the pane F6 or a click asked for, unless something else (a
    /// tab that opened) took the keyboard since: to its tab strip or tree, else to its first
    /// control. An open rename box is where the keyboard belongs in the sidebar.
    fn settle_pane_focus(&mut self, text: &dyn TextLayoutEngine) {
        let renaming = self
            .sidebar
            .as_ref()
            .is_some_and(|sidebar| sidebar.renaming().is_some());
        let wanted = self.pane_focus.take().filter(|&target| {
            target == self.focus_target && !(renaming && target == Target::Sidebar)
        });
        let stops = wanted.map_or_else(Vec::new, |target| self.pane_stops(target, text));
        let main = stops
            .iter()
            .find(|(_, role)| matches!(role, Role::Tab | Role::Tree))
            .or(stops.first());
        if let Some(&(id, _)) = main {
            self.focus.focus(id);
        }
    }

    /// Tab and Shift+Tab move between the controls of the pane that has the keyboard. In the
    /// editor they are text.
    fn step_in_pane(&mut self, event: &Event, text: &dyn TextLayoutEngine) {
        let step_forward = match event {
            Event::Key(key)
                if key.is_down
                    && key.vk == vk::TAB
                    && matches!(key.mods, Modifiers::NONE | Modifiers::SHIFT) =>
            {
                !key.mods.shift()
            }
            _ => return,
        };
        let stops = self.pane_stops(self.focus_target, text);
        let focused = self.focus.focused();
        let current = stops.iter().position(|&(id, _)| Some(id) == focused);
        if let Some(index) = current {
            let step = if step_forward { 1 } else { stops.len() - 1 };
            self.focus.focus(stops[(index + step) % stops.len()].0);
            self.requests.invalidate_all();
        }
    }

    /// Whether another control than the active editor has the keyboard (Quick Open, the find bar,
    /// the sidebar): what is typed or composed then is not for the document.
    #[must_use]
    pub fn keyboard_is_elsewhere(&self) -> bool {
        let editor = self.active_tab().map(|tab| tab.editor.id());
        self.focus.focused().is_some() && self.focus.focused() != editor
    }

    /// Whether a text box has the keyboard (the find bar, Quick Open, a rename).
    #[must_use]
    pub fn text_box_has_keyboard(&self) -> bool {
        self.focus.in_text_box()
    }

    /// Presses `key` in the text box that has the keyboard and returns what the user asked for;
    /// `None` when none has it.
    pub fn text_box_key(
        &mut self,
        key: KeyEvent,
        text: &dyn TextLayoutEngine,
    ) -> Option<Vec<ShellAction>> {
        // A panel that opened since the last layout takes the keyboard now, a closed one gives it
        // back.
        self.arrange(text);
        self.text_box_has_keyboard()
            .then(|| self.event(&Event::Key(key), text))
    }

    /// The widget that has the keyboard.
    #[must_use]
    pub fn focused_widget(&self) -> Option<WidgetId> {
        self.focus.focused()
    }

    /// The pane that has the keyboard focus.
    #[must_use]
    pub fn focused_pane(&self) -> Pane {
        match self.focus_target {
            Target::Title => Pane::TitleRow,
            Target::Sidebar => Pane::Sidebar,
            Target::Banners | Target::Editor => Pane::Editor,
            Target::Inspector => Pane::Inspector,
            Target::Status => Pane::StatusBar,
        }
    }

    /// The `WM_NCHITTEST` answer for `point`: the layout's chrome regions refined by the title
    /// bar (tabs and buttons are client).
    #[must_use]
    pub fn chrome_hit(&self, point: Point) -> ChromeHit {
        if self.layout.mode().shows_chrome() {
            self.titlebar.chrome_hit(&self.layout, point)
        } else {
            self.layout.chrome_hit(point)
        }
    }

    // ----- layout and paint ----------------------------------------------------------------

    /// The find bar offers to replace only where the text of the active tab can be changed: not
    /// under the version history.
    fn sync_find_bar(&mut self) {
        let read_only =
            self.history.is_open() || self.active_tab().is_none_or(TabView::is_read_only);
        self.overlays.find_mut().set_read_only(read_only);
    }

    fn arrange(&mut self, text: &dyn TextLayoutEngine) {
        let _layout = ssw_win::perf::stage(ssw_win::perf::Stage::Layout);
        self.sync_find_bar();
        let rects = self.layout.rects();
        let theme = self.theme;
        let scale = self.layout.scale();
        self.focus.begin_tab_order();
        {
            let mut cx = LayoutCx::new(
                self.root,
                &theme,
                scale,
                text,
                &mut self.focus,
                &mut self.requests,
            );
            if let (Some(title), Some(command)) = (rects.title_row, rects.command_row) {
                self.titlebar
                    .set_caption_width(rects.caption_buttons.map_or(0.0, |area| area.width));
                let bar = Rect::new(title.x, title.y, title.width, title.height + command.height);
                let id = self.titlebar.id();
                self.titlebar.arrange(&mut cx.for_widget(id), bar);
            }
            if let (Some(rect), Some(sidebar)) = (rects.sidebar, self.sidebar.as_mut()) {
                let id = sidebar.id();
                sidebar.arrange(&mut cx.for_widget(id), rect);
            }
            if let Some(rect) = rects.inspector {
                let id = self.inspector.id();
                self.inspector.arrange(&mut cx.for_widget(id), rect);
            }
            let mut editor_rect = rects.editor;
            let banner_height = self.banners.content_height().min(editor_rect.height);
            if banner_height > 0.0 {
                let id = self.banners.id();
                self.banners.arrange(
                    &mut cx.for_widget(id),
                    Rect::new(
                        editor_rect.x,
                        editor_rect.y,
                        editor_rect.width,
                        banner_height,
                    ),
                );
                editor_rect = Rect::new(
                    editor_rect.x,
                    editor_rect.y + banner_height,
                    editor_rect.width,
                    editor_rect.height - banner_height,
                );
            }
            if let Some(tab) = self.active.and_then(|index| self.tabs.get_mut(index)) {
                let id = tab.editor.id();
                let _editor = ssw_win::perf::stage(ssw_win::perf::Stage::EditorLayout);
                tab.editor.arrange(&mut cx.for_widget(id), editor_rect);
            }
            self.history.arrange(&mut cx, editor_rect);
            let size = self.layout.size();
            self.overlays.arrange(
                &mut cx,
                &OverlayRects {
                    window: Rect::new(0.0, 0.0, size.width, size.height),
                    editor: editor_rect,
                    sidebar: rects.sidebar,
                },
            );
            if let Some(rect) = rects.status_bar {
                let id = self.statusbar.id();
                self.statusbar.arrange(&mut cx.for_widget(id), rect);
            }
        }
        self.focus.commit_tab_order();
        let mut wanted = self.overlays.take_focus_requests();
        wanted.extend(self.history.take_focus_request());
        if !wanted.is_empty() {
            // A panel that just opened takes the keyboard. A pending return to the editor (a
            // tab opened or activated since the last layout) is older than that request.
            self.refocus_editor = false;
        }
        for id in wanted {
            self.focus.focus(id);
        }
        if self.history.take_refocus() {
            self.refocus_editor = true;
            self.focus_target = Target::Editor;
        }
        if self.overlays.take_refocus() && self.focus.focused().is_none() {
            self.refocus_editor = true;
            self.focus_target = Target::Editor;
        }
        // The version history lies over the editor: while one of its controls has the keyboard,
        // that pane has it.
        if self.pane_focus.is_none()
            && let Some(id) = self.focus.focused()
            && self.history.owns(id)
        {
            self.focus_target = Target::Editor;
        }
        // A pane that was hidden while it had the keyboard gives it back to the editor.
        let hidden = match self.focus_target {
            Target::Title => rects.title_row.is_none(),
            Target::Sidebar => rects.sidebar.is_none(),
            Target::Inspector => rects.inspector.is_none(),
            Target::Status => rects.status_bar.is_none(),
            Target::Banners | Target::Editor => false,
        };
        if hidden {
            self.refocus_editor = true;
            self.focus_target = Target::Editor;
        }
        // The keyboard that would be in the covered editor belongs to the history.
        let covered = self.history.is_open()
            && self.focus_target == Target::Editor
            && !self.keyboard_is_elsewhere();
        if std::mem::take(&mut self.refocus_editor) || covered {
            let editor = self.active_tab().map(|tab| tab.editor.id());
            if let Some(id) = self.history.focus_id().or(editor) {
                self.focus.focus(id);
            }
        }
        self.settle_pane_focus(text);
        if let Some(key) = self.pending_rename.take()
            && let Some(sidebar) = self.sidebar.as_mut()
        {
            let id = sidebar.id();
            let mut cx = EventCx::new(
                id,
                &theme,
                scale,
                text,
                &mut self.focus,
                &mut self.capture,
                &mut self.requests,
            );
            if sidebar.begin_rename(&mut cx, key) {
                self.focus_target = Target::Sidebar;
            }
        }
    }

    /// Lays the view out and paints it. `mica` is false when the backdrop is not transparent
    /// (transparency off): the panes then get their solid theme colors.
    pub fn paint(&mut self, canvas: &mut dyn Canvas, text: &dyn TextLayoutEngine, mica: bool) {
        self.arrange(text);
        self.refresh_status();
        if let Some(tab) = self.active.and_then(|index| self.tabs.get_mut(index)) {
            self.overlays.sync_highlights(&mut tab.editor);
        }
        let tokens = self.theme.tokens;
        for surface in self.layout.surfaces() {
            match surface.backdrop {
                Backdrop::Solid => {
                    canvas.fill_rounded_rect(surface.rect, surface.radii, tokens.surface);
                }
                Backdrop::Mica if !mica => {
                    let color = match surface.pane {
                        Pane::Sidebar | Pane::Inspector => tokens.sidebar_bg,
                        _ => tokens.window_bg,
                    };
                    canvas.fill_rect(surface.rect, color);
                }
                Backdrop::Mica => {}
            }
        }
        let rects = self.layout.rects();
        let theme = self.theme;
        let cx = PaintCx::new(
            self.root,
            &theme,
            self.layout.scale(),
            text,
            &self.focus,
            &self.capture,
            None,
        );
        if rects.title_row.is_some() {
            self.titlebar
                .paint(&cx.for_widget(self.titlebar.id()), canvas);
        }
        if let (Some(_), Some(sidebar)) = (rects.sidebar, self.sidebar.as_ref()) {
            sidebar.paint(&cx.for_widget(sidebar.id()), canvas);
        }
        if rects.inspector.is_some() {
            self.inspector
                .paint(&cx.for_widget(self.inspector.id()), canvas);
        }
        if let Some(tab) = self.active_tab() {
            canvas.push_clip_rect(rects.editor);
            {
                let _editor = ssw_win::perf::stage(ssw_win::perf::Stage::EditorPaint);
                tab.editor.paint(&cx.for_widget(tab.editor.id()), canvas);
            }
            canvas.pop_clip();
        }
        self.history.paint(&cx, canvas);
        if self.banners.content_height() > 0.0 {
            self.banners
                .paint(&cx.for_widget(self.banners.id()), canvas);
        }
        if rects.status_bar.is_some() {
            self.statusbar
                .paint(&cx.for_widget(self.statusbar.id()), canvas);
        }
        self.overlays.paint(&cx, canvas, rects.sidebar);
        self.tooltip
            .paint(&cx.for_widget(self.tooltip.id()), canvas);
    }

    // ----- input ---------------------------------------------------------------------------

    fn target_at(&self, point: Point) -> Option<Target> {
        let rects = self.layout.rects();
        if rects.title_row.is_some_and(|rect| rect.contains(point))
            || rects.command_row.is_some_and(|rect| rect.contains(point))
        {
            Some(Target::Title)
        } else if rects.sidebar.is_some_and(|rect| rect.contains(point)) {
            Some(Target::Sidebar)
        } else if rects.inspector.is_some_and(|rect| rect.contains(point)) {
            Some(Target::Inspector)
        } else if rects.status_bar.is_some_and(|rect| rect.contains(point)) {
            Some(Target::Status)
        } else if rects.editor.contains(point) {
            if self.banners.content_height() > 0.0 && self.banners.bounds().contains(point) {
                Some(Target::Banners)
            } else {
                Some(Target::Editor)
            }
        } else {
            None
        }
    }

    fn deliver(
        &mut self,
        target: Target,
        event: &Event,
        text: &dyn TextLayoutEngine,
    ) -> EventResult {
        let theme = self.theme;
        let scale = self.layout.scale();
        let Self {
            titlebar,
            sidebar,
            inspector,
            banners,
            statusbar,
            tabs,
            active,
            focus,
            capture,
            requests,
            ..
        } = self;
        let mut shared = Shared {
            theme: &theme,
            scale,
            text,
            focus,
            capture,
            requests,
        };
        match target {
            Target::Title => run(titlebar, event, &mut shared),
            Target::Sidebar => match sidebar.as_mut() {
                Some(sidebar) => run(sidebar, event, &mut shared),
                None => EventResult::ignored(),
            },
            Target::Banners => run(banners, event, &mut shared),
            Target::Inspector => run(inspector, event, &mut shared),
            Target::Status => run(statusbar, event, &mut shared),
            Target::Editor => match active.and_then(|index| tabs.get_mut(index)) {
                Some(tab) => run(&mut tab.editor, event, &mut shared),
                None => EventResult::ignored(),
            },
        }
    }

    /// Tells the editor when it gained or lost the keyboard focus, and the sidebar when its rename
    /// box lost it, which ends the rename (the other widgets keep their focus visuals from the
    /// focus manager).
    fn dispatch_focus(&mut self, text: &dyn TextLayoutEngine) {
        let editor = self.active_tab().map(|tab| tab.editor.id());
        let rename_box = self.sidebar.as_ref().and_then(SidebarView::rename_box);
        for change in self.focus.take_changes() {
            if change.lost.is_some() && change.lost == editor {
                self.deliver(Target::Editor, &Event::Focus(FocusEvent::Lost), text);
            }
            if change.lost.is_some() && change.lost == rename_box {
                self.deliver(Target::Sidebar, &Event::Focus(FocusEvent::Lost), text);
            }
            if change.gained.is_some() && change.gained == editor {
                self.deliver(Target::Editor, &Event::Focus(FocusEvent::Gained), text);
            }
        }
    }

    fn pointer(&mut self, pointer: PointerEvent, event: &Event, text: &dyn TextLayoutEngine) {
        let position = pointer.position;
        if self.layout.dragging().is_some() {
            match pointer.kind {
                PointerEventKind::Move => {
                    if self.layout.drag_to(position.x) {
                        self.requests.invalidate_all();
                    }
                }
                PointerEventKind::Up => self.layout.end_drag(),
                PointerEventKind::Cancel if self.layout.cancel_drag() => {
                    self.requests.invalidate_all();
                }
                _ => {}
            }
            self.requests.set_cursor(Cursor::SizeWE);
            return;
        }
        let size = self.layout.size();
        if self.capture_target == Some(Target::Sidebar)
            && pointer.kind == PointerEventKind::Move
            && !Rect::new(0.0, 0.0, size.width, size.height).contains(position)
            && let Some(source) = self.sidebar.as_mut().and_then(SidebarView::take_drag)
        {
            self.capture.force_release();
            self.capture_target = None;
            self.drag_out = Some(source);
            self.requests.invalidate_all();
            return;
        }
        if pointer.kind == PointerEventKind::Down
            && pointer.button == Some(PointerButton::Left)
            && let Some(splitter) = self.layout.splitter_at(position)
        {
            self.layout.begin_drag(splitter);
            self.requests.set_cursor(Cursor::SizeWE);
            return;
        }
        if let Some(cursor) = self.layout.cursor_at(position) {
            self.requests.set_cursor(cursor);
        }
        let target = self.capture_target.or_else(|| self.target_at(position));
        if self.capture_target.is_none() && self.hover != target {
            if let Some(old) = self.hover {
                let leave =
                    Event::Pointer(PointerEvent::mouse(PointerEventKind::Leave, None, position));
                self.deliver(old, &leave, text);
            }
            self.hover = target;
        }
        let Some(target) = target else {
            return;
        };
        // The title bar, the banners and the status bar are rows of buttons: a click on one
        // leaves the keyboard where it is (F6 takes it there).
        if pointer.kind == PointerEventKind::Down
            && matches!(target, Target::Sidebar | Target::Editor | Target::Inspector)
        {
            self.focus_target = target;
        }
        let result = self.deliver(target, event, text);
        if result.request_focus && matches!(target, Target::Sidebar | Target::Inspector) {
            self.pane_focus = Some(target);
            self.settle_pane_focus(text);
        }
        if target == Target::Editor
            && !result.handled
            && pointer.kind == PointerEventKind::Down
            && pointer.button == Some(PointerButton::Right)
            && let Some(tab) = self.active_tab()
        {
            self.editor_context = Some((tab.key, position));
        }
        self.capture_target = self.capture.owner().is_some().then_some(target);
    }

    /// Delivers `event` and returns what the user asked for.
    pub fn event(&mut self, event: &Event, text: &dyn TextLayoutEngine) -> Vec<ShellAction> {
        self.arrange(text);
        // The surface under the pointer asks for its own shape below; without this reset the
        // last request (the editor's I-beam) would stay over the title bar, tabs, the sidebar,
        // buttons and dialogs.
        if let Event::Pointer(pointer) = event
            && pointer.kind != PointerEventKind::Leave
        {
            self.requests.set_cursor(Cursor::Arrow);
        }
        // The overlays and the version history are not told, but a key held in one of them must
        // not act when it is released after the keyboard came back.
        if matches!(event, Event::Focus(FocusEvent::Lost)) {
            self.focus.start_span();
        }
        let taken = self.deliver_overlays(event, text) || self.deliver_history(event, text);
        self.track_tooltip(event, taken, text);
        if taken {
            self.dispatch_focus(text);
            let actions = self.collect();
            self.refresh_status();
            return actions;
        }
        // Copy, cut and paste belong to the controller (rich copy, smart paste), not to the
        // editor's plain-text versions.
        let clipboard = match event {
            Event::Key(key) if self.focus_target == Target::Editor => key_command(key),
            _ => None,
        };
        match event {
            Event::Pointer(pointer) => self.pointer(*pointer, event, text),
            Event::Wheel(wheel) => {
                if let Some(target) = self.target_at(wheel.position) {
                    self.deliver(target, event, text);
                }
            }
            Event::Key(_) if clipboard.is_some() => {}
            Event::Key(_) | Event::Text(_) | Event::Ime(_) | Event::Focus(_) => {
                if !self.deliver(self.focus_target, event, text).handled {
                    self.step_in_pane(event, text);
                }
            }
            Event::Timer(_) | Event::AnimationFrame(_) => {
                for target in [
                    Target::Title,
                    Target::Sidebar,
                    Target::Banners,
                    Target::Editor,
                    Target::Inspector,
                    Target::Status,
                ] {
                    self.deliver(target, event, text);
                }
            }
        }
        self.dispatch_focus(text);
        let mut actions = self.collect();
        actions.extend(clipboard.map(ShellAction::Clipboard));
        self.flush_overlays(text);
        self.refresh_status();
        actions
    }

    /// What the tooltip shows for `point`: the name of the icon-only control there, or the text of
    /// the footnote whose reference is there. Controls in a hidden pane are not asked, and
    /// nothing shows through an overlay that covers the window. With `taken` a panel over the
    /// editor has the pointer.
    fn tooltip_at(&self, point: Point, taken: bool) -> Option<(Rect, Cow<'_, str>)> {
        if self.overlays.covers_tooltips() {
            return None;
        }
        let rects = self.layout.rects();
        self.overlays
            .tooltip_at(point)
            .or_else(|| {
                rects
                    .title_row
                    .and_then(|_| self.titlebar.tooltip_at(point))
            })
            .or_else(|| {
                let sidebar = self.sidebar.as_ref()?;
                rects.sidebar?;
                sidebar.tooltip_at(point)
            })
            .or_else(|| {
                rects
                    .status_bar
                    .and_then(|_| self.statusbar.tooltip_at(point))
            })
            .map(|(rect, name)| (rect, Cow::Borrowed(name)))
            .or_else(|| {
                // A drag that passes over a reference is no hover.
                let hovers = !taken
                    && self.capture_target.is_none()
                    && self.target_at(point) == Some(Target::Editor);
                let tab = self.active_tab().filter(|_| hovers)?;
                let (rect, note) = tab.editor.footnote_at(point)?;
                Some((rect, Cow::Owned(note)))
            })
    }

    /// Points the window's tooltip at what is under the pointer and lets it watch `event`:
    /// the tooltip itself times the delay and hides on a press, a key, the wheel or when the
    /// pointer leaves. `taken` as for [`ShellView::tooltip_at`].
    fn track_tooltip(&mut self, event: &Event, taken: bool, text: &dyn TextLayoutEngine) {
        if let Event::Pointer(pointer) = event {
            let (rect, label) = self
                .tooltip_at(pointer.position, taken)
                .unwrap_or((Rect::ZERO, Cow::Borrowed("")));
            if rect != self.tooltip.target() || label != self.tooltip.text() {
                let label = label.into_owned();
                let leave = Event::Pointer(PointerEvent::mouse(
                    PointerEventKind::Leave,
                    None,
                    pointer.position,
                ));
                self.deliver_tooltip(&leave, text);
                let size = self.layout.size();
                self.tooltip.set_target(rect);
                self.tooltip.set_text(label);
                self.tooltip
                    .set_area(Rect::new(0.0, 0.0, size.width, size.height));
            }
        }
        self.deliver_tooltip(event, text);
    }

    fn deliver_tooltip(&mut self, event: &Event, text: &dyn TextLayoutEngine) {
        let theme = self.theme;
        let scale = self.layout.scale();
        let Self {
            tooltip,
            focus,
            capture,
            requests,
            ..
        } = self;
        let mut shared = Shared {
            theme: &theme,
            scale,
            text,
            focus,
            capture,
            requests,
        };
        run(tooltip, event, &mut shared);
    }

    /// The window's tooltip.
    #[must_use]
    pub fn tooltip(&self) -> &Tooltip {
        &self.tooltip
    }

    /// Offers `event` to the overlays. True when one took it (timer and animation ticks are
    /// also the business of the other widgets).
    fn deliver_overlays(&mut self, event: &Event, text: &dyn TextLayoutEngine) -> bool {
        if matches!(event, Event::Focus(_)) {
            return false;
        }
        let theme = self.theme;
        let scale = self.layout.scale();
        let Self {
            overlays,
            focus,
            capture,
            requests,
            ..
        } = self;
        let mut env = OverlayEnv {
            theme: &theme,
            scale,
            text,
            focus,
            capture,
            requests,
        };
        let result = overlays.event(event, &mut env);
        result.handled && !matches!(event, Event::Timer(_) | Event::AnimationFrame(_))
    }

    /// Offers `event` to the version history panel (it ignores everything while closed). True
    /// when it took it (timer and animation ticks are also the business of the other widgets).
    fn deliver_history(&mut self, event: &Event, text: &dyn TextLayoutEngine) -> bool {
        let theme = self.theme;
        let scale = self.layout.scale();
        let Self {
            history,
            focus,
            capture,
            requests,
            ..
        } = self;
        let mut env = OverlayEnv {
            theme: &theme,
            scale,
            text,
            focus,
            capture,
            requests,
        };
        let result = history.event(event, &mut env);
        result.handled && !matches!(event, Event::Timer(_) | Event::AnimationFrame(_))
    }

    /// Opens what the editor asked the overlays for (they need the window's text engine).
    fn flush_overlays(&mut self, text: &dyn TextLayoutEngine) {
        let theme = self.theme;
        let scale = self.layout.scale();
        let Self {
            overlays,
            focus,
            capture,
            requests,
            ..
        } = self;
        let mut env = OverlayEnv {
            theme: &theme,
            scale,
            text,
            focus,
            capture,
            requests,
        };
        overlays.flush(&mut env);
    }

    /// The overlays of this window.
    #[must_use]
    pub fn overlays(&self) -> &Overlays {
        &self.overlays
    }

    /// The overlays of this window (the commands that open them).
    pub fn overlays_mut(&mut self) -> &mut Overlays {
        &mut self.overlays
    }

    /// Opens the find bar, with the replace row when `replace` and the document can be changed.
    pub fn open_find(&mut self, replace: bool) {
        self.sync_find_bar();
        self.overlays.open_find(replace);
    }

    /// The version history panel of this window.
    #[must_use]
    pub fn history(&self) -> &HistoryHost {
        &self.history
    }

    /// The version history panel of this window (opened and closed by the controller).
    pub fn history_mut(&mut self) -> &mut HistoryHost {
        &mut self.history
    }

    /// Ctrl+K: opens the link popup for the link at the caret of the active editor.
    pub fn open_link_popup(&mut self) {
        if let Some(tab) = self.active.and_then(|index| self.tabs.get(index)) {
            self.overlays.open_link(&tab.editor);
            self.requests.invalidate_all();
        }
    }

    /// Applies what the overlays decided to the active editor and returns what the controller
    /// must do (open a file, run a command, search a folder).
    pub fn pump_overlays(&mut self) -> Vec<OverlayAction> {
        let editor = self
            .active
            .and_then(|index| self.tabs.get_mut(index))
            .map(|tab| &mut tab.editor);
        self.overlays.pump(editor)
    }

    /// Drains the widgets' events.
    fn collect(&mut self) -> Vec<ShellAction> {
        let mut actions: Vec<ShellAction> = self
            .titlebar
            .take_events()
            .into_iter()
            .map(ShellAction::Title)
            .collect();
        if let Some(sidebar) = self.sidebar.as_mut() {
            actions.extend(sidebar.take_events().into_iter().map(ShellAction::Sidebar));
        }
        actions.extend(self.drag_out.take().map(ShellAction::DragOut));
        actions.extend(
            self.inspector
                .take_events()
                .into_iter()
                .map(ShellAction::Inspector),
        );
        actions.extend(
            self.banners
                .take_events()
                .into_iter()
                .map(ShellAction::Banner),
        );
        actions.extend(
            self.statusbar
                .take_events()
                .into_iter()
                .map(ShellAction::Status),
        );
        for (index, tab) in self.tabs.iter_mut().enumerate() {
            let key = tab.key;
            let active = self.active == Some(index);
            for event in tab.editor.take_events() {
                // Events that open an overlay (selection toolbar, heading menu) stay here.
                let event = if active {
                    self.overlays.editor_event(event, &tab.editor)
                } else {
                    Some(event)
                };
                actions.extend(event.map(|event| ShellAction::Editor(key, event)));
            }
            // Another tab (or an undo) may have changed the document under the folds.
            tab.folds.sync(&mut tab.editor);
        }
        actions.extend(self.pump_overlays().into_iter().map(ShellAction::Overlay));
        actions.extend(
            self.history
                .take_events()
                .into_iter()
                .map(ShellAction::History),
        );
        if let Some((key, at)) = self.editor_context.take() {
            actions.push(ShellAction::EditorContext { key, at });
        }
        actions
    }

    // ----- status --------------------------------------------------------------------------

    /// Recomputes the status bar and the format pill when the document, the caret or the zoom
    /// changed.
    pub fn refresh_status(&mut self) {
        let Some(tab) = self.active.and_then(|index| self.tabs.get(index)) else {
            self.titlebar.set_format_enabled(false);
            return;
        };
        let bold = tab.editor.style_active(InlineStyle::Bold);
        let italic = tab.editor.style_active(InlineStyle::Italic);
        let underline = tab.editor.style_active(InlineStyle::Underline);
        let document = tab.entry.document().borrow();
        let selection = document.primary_selection();
        let format = tab.entry.format();
        let language = StatusLanguage::of(
            tab.entry.mode() == DocMode::Plain,
            tab.editor.config().plain_language,
        );
        let key = StatusKey {
            tab: tab.key,
            version: document.version(),
            anchor: selection.anchor,
            head: selection.head,
            zoom: tab.editor.zoom_percent(),
            format: (bold, italic, underline),
            file_format: format,
            language,
        };
        self.titlebar.set_format_state(FormatState {
            bold,
            italic,
            underline,
        });
        // Formatting writes Markdown: a plain-text or diagram document refuses it (spec §4.1),
        // and so does text under the version history.
        self.titlebar.set_format_enabled(
            tab.editor.config().document_kind == DocumentKind::Markdown && !self.history.is_open(),
        );
        let now = self.clock.now();
        let counted = self.words.filter(|count| count.tab == key.tab);
        let recount = counted.is_none_or(|count| {
            count.version != key.version && now >= count.at + WORD_COUNT_INTERVAL
        });
        if self.status_key == Some(key) && !recount {
            return;
        }
        self.status_key = Some(key);
        let buffer = document.buffer();
        let line = buffer.line_of(selection.head);
        let line_start = buffer.line_range(line).start;
        let column = buffer
            .slice(TextRange::new(
                line_start.min(selection.head),
                selection.head,
            ))
            .chars()
            .count();
        let markdown = tab.entry.mode() != DocMode::Plain;
        let words = match counted {
            Some(count) if !recount => {
                if count.version != key.version {
                    let wait = count.at + WORD_COUNT_INTERVAL - now;
                    self.requests.set_timer(self.words_timer, wait, false);
                }
                count.words
            }
            _ => {
                let source = document.text();
                let words = if markdown {
                    stats::compute(&source, document.ast()).words
                } else {
                    stats::compute_plain(&source).words
                };
                // A recount the timer started has no other repaint behind it.
                if counted.is_some_and(|count| count.words != words) {
                    self.requests.invalidate(self.statusbar.bounds());
                }
                self.words = Some(WordCount {
                    tab: tab.key,
                    version: key.version,
                    words,
                    at: now,
                });
                words
            }
        };
        let selected_words = (!selection.range().is_empty()).then(|| {
            let source = document.text();
            if markdown {
                stats::for_range(&source, document.ast(), selection.range()).words
            } else {
                stats::for_range_plain(&source, selection.range()).words
            }
        });
        let encoding = if format.bom {
            self.localizer.format(
                "window-encoding-bom",
                &[("name", Arg::Str(format.encoding.name()))],
            )
        } else {
            format.encoding.name().to_owned()
        };
        let info = StatusInfo {
            line: line + 1,
            column: column + 1,
            words,
            selected_words,
            zoom_percent: tab.editor.zoom_percent(),
            encoding,
            eol: match format.line_ending {
                ssw_io::encoding::LineEnding::Lf => Eol::Lf,
                ssw_io::encoding::LineEnding::Crlf => Eol::CrLf,
                ssw_io::encoding::LineEnding::Cr => Eol::Cr,
            },
            language,
        };
        self.statusbar.set_info(&info, &self.localizer);
    }

    /// The status bar (segment texts).
    #[must_use]
    pub fn statusbar(&self) -> &StatusBar {
        &self.statusbar
    }
}

/// The state every widget of one event delivery shares.
struct Shared<'a> {
    theme: &'a Theme,
    scale: f32,
    text: &'a dyn TextLayoutEngine,
    focus: &'a mut FocusManager,
    capture: &'a mut PointerCapture,
    requests: &'a mut Requests,
}

/// Runs `widget.event` with a fresh context; a focus request is granted.
fn run<W: Control>(widget: &mut W, event: &Event, shared: &mut Shared<'_>) -> EventResult {
    let id = widget.id();
    let result = {
        let mut cx = EventCx::new(
            id,
            shared.theme,
            shared.scale,
            shared.text,
            shared.focus,
            shared.capture,
            shared.requests,
        );
        widget.event(&mut cx, event)
    };
    if result.request_focus {
        shared.focus.focus(id);
    }
    result
}
