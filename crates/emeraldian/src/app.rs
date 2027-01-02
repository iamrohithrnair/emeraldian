//! Application state and the actions that change it.
//!
//! Everything the user or the agent can do is an [`Action`], and every action
//! flows through [`App::dispatch`]. Keys, the command palette, mouse clicks and
//! agent tools all funnel into that one place, which is why a command works
//! identically however it was invoked — and why the agent gets the same
//! capabilities the user has, not a parallel set.

use std::path::PathBuf;
use std::time::Duration;

use ratatui::layout::Rect;

use emeraldian_core::graph::{Graph, GraphOptions, Simulation, Vec2};
use emeraldian_core::index::{NoteId, Unread, VaultIndex};
use emeraldian_core::vault::{ScanOptions, Vault};
use emeraldian_theme::{ActiveTheme, presets};

use crate::agent::Chat;
use crate::config::Config;
use crate::editor::Editor;
use crate::explorer::Explorer;

/// Which top-level surface is showing in the main pane.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum View {
    Notes,
    Graph,
}

/// Whether the open note is being read or edited. Obsidian's `Ctrl+E` toggle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Reading,
    Editing,
}

/// Which pane takes keyboard input.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    Explorer,
    Note,
    Sidebar,
    Chat,
    Graph,
}

/// The right sidebar's active tab.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidePanel {
    Outline,
    Backlinks,
    Tags,
}

impl SidePanel {
    #[must_use]
    pub fn title(self) -> &'static str {
        match self {
            Self::Outline => "Outline",
            Self::Backlinks => "Backlinks",
            Self::Tags => "Tags",
        }
    }

    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Outline => Self::Backlinks,
            Self::Backlinks => Self::Tags,
            Self::Tags => Self::Outline,
        }
    }
}

/// An open note.
pub struct Tab {
    pub note: NoteId,
    pub mode: Mode,
    /// Scroll offset in reading mode.
    pub scroll: usize,
    /// Columns scrolled off the left in reading mode.
    ///
    /// Prose is wrapped to the pane and never needs this, but a table, a code
    /// block or a long link can be wider than the window, and squeezing them to
    /// fit makes them unreadable. They are laid out at their natural width and
    /// panned across instead.
    pub hscroll: usize,
    /// Built lazily, the first time the tab is edited.
    pub editor: Option<Editor>,
}

impl Tab {
    #[must_use]
    pub fn is_modified(&self) -> bool {
        self.editor.as_ref().is_some_and(Editor::is_modified)
    }
}

/// A transient message in the status bar.
#[derive(Debug, Clone, Default)]
pub struct Status {
    pub text: String,
    pub is_error: bool,
}

/// The graph view's simulation and viewport.
pub struct GraphView {
    pub simulation: Simulation,
    pub revision: u64,
    /// Node under the cursor.
    pub selected: Option<usize>,
    /// Center of the viewport in graph space.
    pub center: Vec2,
    pub zoom: f32,
    /// When set, the graph shows only this note's neighborhood.
    pub local_root: Option<NoteId>,
    /// World-space extent the view frames at zoom 1.
    ///
    /// Held rather than measured each frame: the layout grows while it settles,
    /// so recomputing the fit from live bounds rescales the whole picture on
    /// every tick and the graph appears to breathe. It is refreshed when the
    /// layout stops moving and whenever the user asks to refit.
    pub span: f32,
    /// Node currently held by the mouse.
    pub dragging: Option<usize>,
    /// Capture the press, since the first drag event can be several cells away.
    pub press: Option<(Vec2, Option<usize>)>,
}

/// Zoom limits. Below the lower bound the graph is a smudge; above the upper
/// one a single node fills the pane.
pub const MIN_ZOOM: f32 = 0.2;
pub const MAX_ZOOM: f32 = 20.0;

/// Padding around the laid-out graph when the view is fitted to it.
const FIT_PADDING: f32 = 1.15;

impl GraphView {
    pub fn selected_note(&self) -> Option<NoteId> {
        match self.simulation.graph.nodes.get(self.selected?)?.kind {
            emeraldian_core::graph::NodeKind::Note(id) => Some(id),
            _ => None,
        }
    }

    /// Frames the whole layout.
    ///
    /// The origin is not where the nodes end up — the layout drifts as it
    /// settles — so resetting the view has to recentre on the graph's actual
    /// bounds rather than on `(0, 0)`.
    pub fn fit(&mut self) {
        let (min_x, min_y, max_x, max_y) = self.simulation.graph.bounds();
        self.center = Vec2::new((min_x + max_x) / 2.0, (min_y + max_y) / 2.0);
        self.zoom = 1.0;
        self.refit_span();
    }

    /// Recomputes the framed extent from the layout's current bounds.
    pub fn refit_span(&mut self) {
        let (min_x, min_y, max_x, max_y) = self.simulation.graph.bounds();
        self.span = (max_x - min_x).max(max_y - min_y).max(1.0) * FIT_PADDING;
    }

    /// Centres on a node and selects it.
    pub fn focus_node(&mut self, index: usize) {
        if let Some(node) = self.simulation.graph.nodes.get(index) {
            self.center = node.pos;
            self.selected = Some(index);
        }
    }

    /// Steps the selection through the graph, centring as it goes so the tour
    /// stays on screen at any zoom level.
    pub fn cycle_selection(&mut self, delta: isize) {
        let count = self.simulation.graph.nodes.len();
        if count == 0 {
            return;
        }
        let next = match self.selected {
            Some(current) => (current as isize + delta).rem_euclid(count as isize) as usize,
            // Starting from the best-connected node makes the first Tab land
            // somewhere worth looking at.
            None => (0..count)
                .max_by_key(|&i| self.simulation.graph.nodes[i].degree)
                .unwrap_or(0),
        };
        self.focus_node(next);
    }

    /// Moves the selection to the nearest node in a direction.
    ///
    /// Nearest *overall* is the wrong answer: pressing right should reach the
    /// note to the right even when a closer one sits just above, or the arrow
    /// keys stop feeling like movement through the picture. Candidates behind
    /// the cursor are rejected outright, and the rest are scored by distance
    /// plus how far off-axis they sit, so alignment beats a small head start.
    pub fn select_in_direction(&mut self, dx: f32, dy: f32) {
        let nodes = &self.simulation.graph.nodes;
        if nodes.is_empty() {
            return;
        }
        let Some(current) = self.selected.and_then(|i| nodes.get(i)).map(|n| n.pos) else {
            // Nothing selected yet, so an arrow key means "start somewhere
            // worth looking at" — the same entry point Tab uses.
            self.cycle_selection(0);
            return;
        };

        let mut best: Option<(usize, f32)> = None;
        for (index, node) in nodes.iter().enumerate() {
            if Some(index) == self.selected {
                continue;
            }
            let ox = node.pos.x - current.x;
            let oy = node.pos.y - current.y;
            if ox * dx + oy * dy <= 0.0 {
                continue;
            }
            let off_axis = (ox * dy - oy * dx).abs();
            let score = ox.hypot(oy) + off_axis * 2.0;
            if best.is_none_or(|(_, b)| score < b) {
                best = Some((index, score));
            }
        }

        if let Some((index, _)) = best {
            self.selected = Some(index);
        }
    }

    pub fn zoom_by(&mut self, factor: f32) {
        self.zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
    }
}

/// Everything the user can ask the app to do.
///
/// Kept as data rather than closures so the command palette can list them, the
/// key map can name them, and the agent can invoke them by name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    // Navigation
    OpenNote(NoteId),
    FollowLink(String),
    RevealInExplorer,
    Back,
    /// Undoes a `Back`. Vim's `Ctrl+I`, against the note history.
    Forward,
    /// Moves keyboard focus to a named pane. `Ctrl+W h` and friends.
    FocusPane(Focus),

    // Notes
    NewNote,
    InsertWikiLink,
    NewFolder,
    DailyNote,
    Save,
    SaveAll,
    RenameNote,
    DeleteNote,

    // Tabs
    CloseTab,
    NextTab,
    PreviousTab,
    SelectTab(usize),
    MoveTab(isize),

    // Views
    ToggleMode,
    ToggleFocusMode,
    ToggleLeftSidebar,
    ToggleRightSidebar,
    ToggleChat,
    ToggleRibbon,
    ToggleHints,
    /// Steps the explorer through the sort orders and remembers the choice.
    CycleSortOrder,
    /// Switches between emeraldian mode and vim mode, and writes the config.
    ToggleVimMode,
    /// Asks before putting every shortcut back on its default key.
    ResetKeys,
    /// Empties `[keys]` and writes the config. What `ResetKeys` confirms.
    ClearRemappedKeys,
    CycleSidePanel,
    OpenGraph,
    OpenLocalGraph,
    FocusGraphNode(usize),
    OpenNotesView,

    // Modals
    OpenPalette,
    OpenSwitcher,
    OpenSearch,
    /// `Ctrl+F`: the lines of the open note that contain what is typed.
    OpenFind,
    /// Jumps to `text`, found at `column` of `line` in the open note, and
    /// selects it when the note is being edited.
    GotoLine {
        line: usize,
        column: usize,
        text: String,
    },
    /// `Ctrl+Shift+T`, as in a browser.
    ReopenClosedTab,
    OpenThemePicker,
    OpenVaultPicker,
    OpenHelp,
    /// The list of backends the app knows how to reach.
    OpenProviderPicker,
    /// Asks the current provider what models it has, then offers them.
    OpenModelPicker,
    /// Types in an API key for the current provider.
    PromptApiKey,

    // Settings
    SetTheme(String),
    /// Switch backend, taking the endpoint and default model with it.
    SetProvider(String),
    SetModel(String),
    OpenVault(PathBuf),
    ToggleLineNumbers,
    ToggleGraphLabels,
    ToggleGraphUnresolved,
    ToggleGraphTags,
    ToggleGraphAttachments,
    ToggleGraphOrphans,

    // Diagrams
    /// Copies the diagram nearest the top of the reading pane as a picture.
    CopyDiagramAsImage,
    /// Copies it as its box-drawing text.
    CopyDiagramAsText,

    // Vault
    /// Hand the open note to the Obsidian desktop app, via its CLI.
    OpenInObsidian,
    Refresh,
    SaveSettings,
    /// Asks for confirmation first; `ForceQuit` is what actually exits.
    Quit,
    ForceQuit,
}

/// Where each interactive element was drawn, recorded every frame.
///
/// The renderer knows the geometry; the mouse handler needs it. Rather than
/// duplicating the layout arithmetic in two places and letting them drift, the
/// draw pass writes down what it put where and clicks are resolved against
/// that.
#[derive(Debug, Clone, Default)]
pub struct Regions {
    pub update_notice: Option<Rect>,
    /// Ribbon icons and the action each one runs.
    pub ribbon: Vec<(Rect, Action)>,
    /// The explorer's inner area, and the row index its first line shows.
    pub explorer: Option<(Rect, usize)>,
    /// Document tabs, with the index each one selects.
    pub tabs: Vec<(Rect, usize)>,
    /// Each tab's close button, with the index of the tab it closes. Inside
    /// the tab's own region, so it is checked first.
    pub tab_close: Vec<(Rect, usize)>,
    /// The outline/backlinks/tags selector.
    pub side_tabs: Vec<(Rect, SidePanel)>,
    /// The sidebar's list area and the row index its first line shows.
    pub sidebar: Option<(Rect, usize)>,
    /// The editor's text column — gutter and scrollbar excluded — and the row
    /// its first line shows.
    ///
    /// Wrapping means the cursor's position depends on how wide the text was
    /// drawn, so keys that move between rows read this too, not just the mouse.
    pub editor: Option<(Rect, usize)>,
    /// Which rendered row each block of the reading pane started on, as
    /// `(source line, row)`, so the outline can scroll to a heading.
    pub anchors: Vec<(usize, usize)>,
    /// How far the wide blocks on screen in the reading pane can pan
    /// sideways, in columns. Nothing to pan is 0.
    pub pan: usize,
    /// The copy mark at the top right of each diagram in the reading pane,
    /// with the diagram it copies, by its place in the note.
    pub diagram_marks: Vec<(Rect, usize)>,
    /// The diagrams on screen in the reading pane, top first, by their place
    /// in the note: the first is the one `y` copies.
    pub diagrams: Vec<usize>,
    pub main: Option<Rect>,
    pub chat: Option<Rect>,
    /// The graph canvas with its coordinate bounds, for hit-testing nodes.
    pub graph: Option<(Rect, [f64; 2], [f64; 2])>,
    /// The node or label actually drawn in each canvas cell, one-based.
    pub graph_cells: Vec<usize>,
    /// The whole screen, which overlays are sized against.
    pub screen: Option<Rect>,
}

/// Text found in a note, for the reading view to scroll to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Reveal {
    /// The source line it is on.
    pub line: usize,
    pub text: String,
    /// How many times it occurs before this one in the same block. A
    /// paragraph or a code block can show the same words several times, and
    /// it is the one picked that should come into view.
    pub nth: usize,
}

pub struct App {
    pub index: VaultIndex,
    pub config: Config,
    pub theme: ActiveTheme,
    /// Every theme available in the picker, built-ins plus user files.
    pub themes: Vec<emeraldian_theme::Theme>,

    pub explorer: Explorer,
    pub tabs: Vec<Tab>,
    pub active_tab: Option<usize>,
    /// Recently visited notes, newest last — powers `Back`.
    pub history: Vec<NoteId>,
    /// Notes stepped back *from*, newest last — powers `Forward`.
    ///
    /// The browser rule: `Back` fills this, and opening a note any other way
    /// clears it, because once you have gone somewhere new there is no longer a
    /// forward to return to.
    pub forward: Vec<NoteId>,
    /// Notes whose tabs were closed, newest last, by path so that a rename or
    /// a reload in between can't point one at the wrong note.
    pub closed: Vec<String>,
    /// Text the reading view should bring into sight on its next frame. Only
    /// a drawn frame knows which row that is.
    pub reveal: Option<Reveal>,

    pub view: View,
    pub focus: Focus,
    pub side_panel: SidePanel,
    pub side_selected: usize,
    pub graph: Option<GraphView>,

    /// Hit regions from the last frame, for mouse input.
    pub regions: Regions,
    /// The overlay on top of everything, if any.
    pub modal: Option<crate::modal::Modal>,
    pub completion: Option<Box<crate::wikilink::Completion>>,
    pub chat: Chat,
    /// API keys typed in rather than exported. Read once at startup, since it is
    /// only ever written by this app.
    pub auth: crate::auth::Auth,
    /// A model list on its way back from a provider.
    pub lookup: crate::agent::Lookup,
    pub status: Status,
    pub update_notice: Option<String>,
    /// Where a copied diagram goes. Tests put a stand-in here, so copying in
    /// a test never touches the clipboard of the machine it runs on.
    pub clipboard: Box<dyn crate::clipboard::Clipboard>,
    /// Pictures drawn in the reading pane. Starts switched off, and is replaced
    /// once the terminal has been asked what it can draw — a question that has
    /// to be put before the alternate screen is entered.
    pub images: crate::images::Images,
    /// The Excalidraw scene currently on screen, kept parsed between frames.
    pub scenes: crate::ui::drawing::Scenes,
    /// The note last laid out for reading, reused while nothing it depends on
    /// has changed.
    pub reading: crate::ui::note::ReadingCache,
    /// Modal-editing state. Inert unless `config.editor.vim` is on.
    ///
    /// One per app rather than one per tab: only one editor has focus at a
    /// time, and a register shared across tabs is what vim does — yanking in
    /// one note and putting it in another is the whole point.
    pub vim: crate::vim::Vim,
    /// The `[keys]` section, read once at startup.
    pub keymap: crate::keymap::Keymap,
    /// Where `config.toml` and `state.json` are written, when it isn't the
    /// real config directory.
    ///
    /// `None` everywhere but in tests. Toggling vim mode writes the config
    /// immediately, so without a seam every test that presses `F4` would edit
    /// the settings of whoever ran it — the same hazard `OTUI_STATE_FILE`
    /// exists for, expressed as a field because the crate forbids the `unsafe`
    /// that setting an environment variable now needs.
    pub config_dir: Option<PathBuf>,
    /// The terminal can distinguish Ctrl+digits from legacy control bytes.
    pub enhanced_keyboard: bool,
    /// Just the note or assistant on screen, the sidebars hidden: `F8`.
    ///
    /// Kept apart from the `show_*` settings rather than switching them off,
    /// so leaving it puts back exactly what was there, and saving settings
    /// while in it doesn't save an empty layout.
    pub focus_mode: bool,
    /// The notes still being read while the vault is already on screen. See
    /// [`App::open`].
    indexing: Option<Unread>,
    pub quit: bool,
}

impl App {
    /// Builds the app over a vault, every note read before it returns.
    pub fn new(vault: Vault, config: Config) -> Result<Self, std::io::Error> {
        let options = scan_options(&vault, &config);
        let index = VaultIndex::build(vault, options)?;
        Ok(Self::over(index, config))
    }

    /// Builds the app over a vault without waiting for its notes to be read,
    /// so the first frame is on screen as soon as the folders are listed.
    ///
    /// The notes are then read a slice at a time between keystrokes, by
    /// [`poll_index`](Self::poll_index). Until they are all read the explorer
    /// and the switcher list every note, a note that is opened is read there
    /// and then, and backlinks and tags say they are still being worked out.
    pub fn open(vault: Vault, config: Config) -> Result<Self, std::io::Error> {
        let options = scan_options(&vault, &config);
        let (index, unread) = VaultIndex::scan(vault, options)?;
        let mut app = Self::over(index, config);
        app.indexing = Some(unread);
        Ok(app)
    }

    fn over(index: VaultIndex, config: Config) -> Self {
        let mut themes = presets::builtin();
        if let Some(dir) = Config::themes_dir() {
            let (custom, _errors) = presets::load_custom(&dir);
            themes.extend(custom);
        }
        let theme = themes
            .iter()
            .find(|t| t.name == config.theme)
            .cloned()
            .unwrap_or_else(presets::default_theme);

        let chat = Chat::new(&config.agent);
        let mut explorer = Explorer::default();
        explorer.set_sort(config.ui.sort_order());
        let mut app = Self {
            explorer,
            tabs: Vec::new(),
            active_tab: None,
            history: Vec::new(),
            closed: Vec::new(),
            reveal: None,
            forward: Vec::new(),
            view: View::Notes,
            focus: Focus::Explorer,
            side_panel: SidePanel::Outline,
            side_selected: 0,
            graph: None,
            regions: Regions::default(),
            modal: None,
            completion: None,
            chat,
            auth: crate::auth::Auth::load(),
            lookup: crate::agent::Lookup::default(),
            status: Status::default(),
            update_notice: None,
            clipboard: Box::new(crate::clipboard::System),
            images: crate::images::Images::disabled(),
            scenes: crate::ui::drawing::Scenes::default(),
            reading: crate::ui::note::ReadingCache::default(),
            vim: crate::vim::Vim::default(),
            keymap: crate::keymap::Keymap::new(&config.keys),
            config_dir: None,
            enhanced_keyboard: false,
            focus_mode: false,
            indexing: None,
            quit: false,
            theme: ActiveTheme::new(theme),
            themes,
            config,
            index,
        };

        // A vault opens with its folders shut, so the explorer is a short list
        // of top-level groupings rather than every note at once. `main` calls
        // `restore_ui_state` straight after to reopen whatever was left open;
        // constructing an `App` deliberately touches no disk beyond the vault,
        // so tests aren't steered by whatever is in the real config directory.
        app.explorer.collapse_all(&app.index);
        app.explorer.rebuild(&app.index);
        app
    }

    /// Reads another slice of the vault's notes, and takes them all in once
    /// the last is read. Returns whether that happened, so the screen needs
    /// drawing again.
    ///
    /// Reading happens here, on the one thread everything else runs on, so
    /// nothing else can be changing the index meanwhile. What did change
    /// between slices, a note saved or renamed, [`VaultIndex::fill`] allows
    /// for.
    pub fn poll_index(&mut self) -> bool {
        let Some(unread) = self.indexing.as_mut() else {
            return false;
        };
        if !unread.read_some(INDEX_SLICE) {
            return false;
        }
        // Note ids are unchanged: filling only adds to each note.
        self.finish_index();
        true
    }

    /// Reads whatever is left of the vault's notes now, for a caller that
    /// needs the whole index at once.
    pub fn finish_index(&mut self) {
        if let Some(unread) = self.indexing.take() {
            self.index.fill(unread.read());
            self.explorer.rebuild(&self.index);
            if self.graph.is_some() {
                self.refresh_graph();
            }
        }
    }

    /// Whether the notes are still being read, so links, backlinks and tags
    /// aren't all known yet.
    #[must_use]
    pub fn indexing(&self) -> bool {
        self.indexing.is_some()
    }

    /// Writes the settings, wherever this app has been told to keep them.
    pub fn save_config(&self) -> std::io::Result<PathBuf> {
        match &self.config_dir {
            Some(dir) => self.config.save_to(&dir.join("config.toml")),
            None => self.config.save(),
        }
    }

    /// Writes one change into the config file, leaving the rest of it exactly
    /// as it was. With no file yet, the whole config is written instead, so
    /// the first one is the documented file `ensure_exists` would have made.
    pub fn edit_config(
        &self,
        edit: impl FnOnce(&mut toml_edit::DocumentMut),
    ) -> std::io::Result<PathBuf> {
        let path = match &self.config_dir {
            Some(dir) => dir.join("config.toml"),
            None => Config::path().ok_or_else(|| {
                std::io::Error::new(
                    std::io::ErrorKind::NotFound,
                    "no config directory on this platform",
                )
            })?,
        };
        if path.exists() {
            Config::edit_file(&path, edit)
        } else {
            self.config.save_to(&path)
        }
    }

    /// Reads the persistent UI state from wherever this app keeps it.
    pub fn load_state(&self) -> crate::state::State {
        match &self.config_dir {
            Some(dir) => crate::state::State::load_from(&dir.join("state.json")),
            None => crate::state::State::load(),
        }
    }

    /// The counterpart write.
    pub fn store_state(&self, state: &crate::state::State) {
        match &self.config_dir {
            Some(dir) => state.save_to(&dir.join("state.json")),
            None => state.save(),
        }
    }

    /// Reopens the folders left open last time this vault was used.
    ///
    /// A vault with no saved entry keeps the collapsed-by-default state set up
    /// in `new`, which is what a first run should look like.
    pub fn restore_ui_state(&mut self) {
        self.apply_ui_state(&crate::state::State::load());
    }

    /// Writes down how the explorer was left, for the next run.
    pub fn save_ui_state(&self) {
        let mut state = crate::state::State::load();
        self.record_ui_state(&mut state);
        state.save();
    }

    /// The same pair, against a named file rather than the default one, so a
    /// test can exercise the round trip without touching the real config
    /// directory or the process environment.
    #[cfg(test)]
    pub fn restore_ui_state_from(&mut self, path: &std::path::Path) {
        self.apply_ui_state(&crate::state::State::load_from(path));
    }

    #[cfg(test)]
    pub fn save_ui_state_to(&self, path: &std::path::Path) {
        let mut state = crate::state::State::load_from(path);
        self.record_ui_state(&mut state);
        state.save_to(path);
    }

    fn apply_ui_state(&mut self, state: &crate::state::State) {
        let Some(expanded) = state
            .vault(&self.index.vault.path)
            .map(|saved| saved.expanded_folders.clone())
        else {
            return;
        };
        self.explorer.set_expanded(&expanded, &self.index);
    }

    fn record_ui_state(&self, state: &mut crate::state::State) {
        state.set_vault(
            &self.index.vault.path,
            crate::state::VaultState {
                expanded_folders: self.explorer.expanded(&self.index),
            },
        );
    }

    // ---- accessors -------------------------------------------------------

    #[must_use]
    pub fn active(&self) -> Option<&Tab> {
        self.active_tab.and_then(|i| self.tabs.get(i))
    }

    #[must_use]
    pub fn active_mut(&mut self) -> Option<&mut Tab> {
        match self.active_tab {
            Some(index) => self.tabs.get_mut(index),
            None => None,
        }
    }

    #[must_use]
    pub fn active_note(&self) -> Option<NoteId> {
        self.active().map(|t| t.note)
    }

    pub fn main_focus(&self) -> Focus {
        match self.view {
            View::Graph => Focus::Graph,
            View::Notes => Focus::Note,
        }
    }

    /// Whether the open note is being edited rather than read.
    ///
    /// Vim's modes only exist inside the editor, so several places need to ask
    /// this before deciding a key or a label means anything vim-related.
    #[must_use]
    pub fn editing(&self) -> bool {
        self.active().is_some_and(|tab| tab.mode == Mode::Editing)
    }

    #[must_use]
    pub fn note_title(&self, id: NoteId) -> String {
        self.index
            .note(id)
            .map(|n| n.meta.title.clone())
            .unwrap_or_else(|| "(missing)".into())
    }

    pub fn info(&mut self, message: impl Into<String>) {
        self.status = Status {
            text: message.into(),
            is_error: false,
        };
    }

    /// Reports a yank, which is otherwise completely invisible.
    ///
    /// `yy` changes nothing on screen, so without a word in the status bar it
    /// is indistinguishable from a key that did nothing at all.
    pub fn info_yank(&mut self, lines: usize) {
        self.info(if lines == 1 {
            "yanked 1 line".to_string()
        } else {
            format!("yanked {lines} lines")
        });
    }

    pub fn error(&mut self, message: impl Into<String>) {
        self.status = Status {
            text: message.into(),
            is_error: true,
        };
    }

    // ---- tabs ------------------------------------------------------------

    /// Opens a note, reusing an existing tab if it's already open.
    pub fn open_note(&mut self, id: NoteId) {
        let Some(note) = self.index.note(id) else {
            self.error("that note no longer exists");
            return;
        };
        // While the vault is still being read, the note asked for is read now,
        // so its outline and links are there the moment it is.
        if !note.is_read() {
            let _ = self.index.refresh_note(id);
        }

        if let Some(current) = self.active_note()
            && current != id
        {
            self.history.push(current);
            // A long session shouldn't accumulate unbounded history.
            if self.history.len() > 100 {
                self.history.remove(0);
            }
            // Navigating somewhere new ends any forward trail, as it does in a
            // browser. `Back` puts its own entry back afterwards.
            self.forward.clear();
        }

        if let Some(existing) = self.tabs.iter().position(|t| t.note == id) {
            self.active_tab = Some(existing);
        } else {
            self.tabs.push(Tab {
                note: id,
                mode: if self.config.ui.reading_mode {
                    Mode::Reading
                } else {
                    Mode::Editing
                },
                scroll: 0,
                hscroll: 0,
                editor: None,
            });
            self.active_tab = Some(self.tabs.len() - 1);
        }

        self.view = View::Notes;
        // The graph is laid out afresh whenever it opens, so once a note has
        // replaced it there is nothing to keep it for.
        self.graph = None;
        self.focus = Focus::Note;
        self.side_selected = 0;
        // A note opens in Normal mode, never mid-insert: arriving in a fresh
        // note with typing already live is how you edit the wrong file.
        self.vim.reset();
    }

    /// Opens a note by name or vault-relative path, creating it if missing.
    ///
    /// Following a link to a note that doesn't exist yet is how notes get
    /// written in Obsidian, so an unresolved target creates rather than errors.
    pub fn open_or_create(&mut self, target: &str) {
        if let Some(id) = self.index.resolve(target) {
            self.open_note(id);
            return;
        }
        // The heading is the note's name, not its path — `Daily/2026-07-27`
        // should open with `# 2026-07-27`.
        let title = target.rsplit('/').next().unwrap_or(target);
        match self.index.create_note(target, &format!("# {title}\n\n")) {
            Ok(id) => {
                self.explorer.rebuild(&self.index);
                self.open_note(id);
                self.info(format!("created {target}"));
            }
            Err(err) => self.error(format!("could not create {target}: {err}")),
        }
    }

    pub fn close_tab(&mut self) {
        if let Some(index) = self.active_tab {
            self.close_tab_at(index);
        }
    }

    /// Closes the tab at `index`, whichever is active: what its close button
    /// does. The active tab stays the one it was, unless it is the one that
    /// closes, when the next one along takes its place, as `close_tab` does.
    pub fn close_tab_at(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        if self.tabs[index].is_modified() && self.config.editor.auto_save {
            self.save_tab(index);
        }
        let closed = self.tabs.remove(index);
        if let Some(note) = self.index.note(closed.note) {
            self.closed.push(note.meta.rel.clone());
            // Enough to undo a run of closes; not a second history.
            if self.closed.len() > 20 {
                self.closed.remove(0);
            }
        }
        self.active_tab = match self.active_tab {
            _ if self.tabs.is_empty() => None,
            Some(active) if active > index => Some(active - 1),
            Some(active) if active == index => Some(index.min(self.tabs.len() - 1)),
            other => other,
        };
        if self.tabs.is_empty() {
            self.focus = Focus::Explorer;
        }
    }

    pub fn cycle_tab(&mut self, delta: isize) {
        if self.tabs.is_empty() {
            return;
        }
        let count = self.tabs.len() as isize;
        let current = self.active_tab.unwrap_or(0) as isize;
        let next = (current + delta).rem_euclid(count);
        self.select_tab(next as usize);
    }

    pub fn select_tab(&mut self, index: usize) {
        if index >= self.tabs.len() {
            return;
        }
        self.active_tab = Some(index);
        self.side_selected = 0;
        self.vim.reset();
    }

    /// The editor for the active tab, created on first use.
    pub fn editor_mut(&mut self) -> Option<&mut Editor> {
        let index = self.active_tab?;
        let note = self.tabs[index].note;
        if self.tabs[index].editor.is_none() {
            let text = self.index.read(note).unwrap_or_default();
            self.tabs[index].editor = Some(Editor::new(
                &text,
                self.config.editor.tab_width,
                self.config.editor.expand_tabs,
            ));
        }
        self.tabs[index].editor.as_mut()
    }

    pub fn save_tab(&mut self, index: usize) {
        let Some(tab) = self.tabs.get(index) else {
            return;
        };
        let note = tab.note;
        let Some(text) = tab.editor.as_ref().map(Editor::text) else {
            return;
        };
        match self.index.write_note(note, &text) {
            Ok(()) => {
                if let Some(editor) = self.tabs[index].editor.as_mut() {
                    editor.mark_saved();
                }
                let title = self.note_title(note);
                self.info(format!("saved {title}"));
                self.explorer.rebuild(&self.index);
            }
            Err(err) => self.error(format!("save failed: {err}")),
        }
    }

    // ---- graph -----------------------------------------------------------

    fn graph_options(&self) -> GraphOptions {
        GraphOptions {
            show_unresolved: self.config.graph.show_unresolved,
            show_tags: self.config.graph.show_tags,
            show_attachments: self.config.graph.show_attachments,
            show_orphans: self.config.graph.show_orphans,
            tag_filter: None,
        }
    }

    /// Opens the graph, optionally restricted to one note's neighborhood.
    pub fn open_graph(&mut self, local_root: Option<NoteId>) {
        let mut options = self.graph_options();
        // Keep an isolated local root even when the global graph hides orphans.
        options.show_orphans |= local_root.is_some();
        let mut graph = Graph::build(&self.index, &options);

        // The local graph is cut down to a graph of its own before anything is
        // laid out, so the neighbourhood settles into the pane it will be shown
        // in. Filtering at draw time instead leaves it laid out for a picture
        // it never gets, and drawn with edges running off to nodes that aren't
        // there.
        if let Some(root) = local_root.and_then(|id| graph.node_of_note(id)) {
            let neighborhood = graph.neighborhood(root, self.config.graph.local_depth);
            graph = graph.subgraph(&neighborhood);
        }

        let mut simulation = Simulation::new(graph);
        // Most of the layout runs before the first frame, so the graph opens
        // readable rather than as an exploding cloud. What's deliberately left
        // is a short tail — about a second of visibly decaying motion — which
        // reads as the graph arranging itself rather than as a jump cut.
        simulation.run(200);

        let selected = local_root.and_then(|id| simulation.graph.node_of_note(id));
        // A local root can sit at the edge of the layout. Fit the bounds
        // initially so even a two-note neighbourhood shows both endpoints.
        let mut view = GraphView {
            revision: self.index.revision(),
            center: Vec2::default(),
            simulation,
            selected,
            zoom: 1.0,
            local_root,
            span: 1.0,
            dragging: None,
            press: None,
        };
        view.fit();

        self.graph = Some(view);
        self.view = View::Graph;
        self.focus = Focus::Graph;
    }

    /// Rebuilds the graph in place, keeping the viewport.
    pub fn refresh_graph(&mut self) {
        if let Some(view) = &self.graph {
            self.rebuild_graph(view.local_root, view.selected_note());
        }
    }

    fn rebuild_graph(&mut self, root: Option<NoteId>, selected: Option<NoteId>) {
        let Some(view) = &self.graph else { return };
        let (center, zoom, focus) = (view.center, view.zoom, self.focus);
        self.open_graph(root);
        self.focus = focus;
        if let Some(view) = self.graph.as_mut() {
            if let Some(i) = selected.and_then(|id| view.simulation.graph.node_of_note(id)) {
                view.selected = Some(i);
            }
            view.center = center;
            view.zoom = zoom;
        }
        // A live picker holds positions in the previous graph.
        crate::actions::update_graph_picker(self);
    }

    // ---- vault -----------------------------------------------------------

    /// Re-reads the whole vault from disk.
    pub fn refresh(&mut self) {
        // Note ids are positional, so anything holding one must be re-resolved
        // against the rebuilt index or it will point at the wrong note.
        let open: Vec<String> = self
            .tabs
            .iter()
            .filter_map(|t| self.index.note(t.note).map(|n| n.meta.rel.clone()))
            .collect();
        let active_rel = self
            .active_note()
            .and_then(|id| self.index.note(id).map(|n| n.meta.rel.clone()));

        let root = self
            .graph
            .as_ref()
            .and_then(|g| g.local_root)
            .and_then(|id| self.index.note(id))
            .map(|n| n.meta.rel.clone());
        let selected = self
            .graph
            .as_ref()
            .and_then(GraphView::selected_note)
            .and_then(|id| self.index.note(id))
            .map(|n| n.meta.rel.clone());
        if let Err(err) = self.index.rebuild() {
            self.error(format!("refresh failed: {err}"));
            return;
        }
        // Everything has just been read, so whatever was still waiting to be
        // read is no longer wanted.
        self.indexing = None;
        // A reload is the one moment the user has said the files on disk have
        // changed, so it is also when an edited picture should be read again.
        self.images.forget();

        self.tabs.retain(|_| true);
        let mut rebuilt = Vec::new();
        for (rel, tab) in open.iter().zip(std::mem::take(&mut self.tabs)) {
            if let Some(id) = self.index.id_of_rel(rel) {
                rebuilt.push(Tab { note: id, ..tab });
            }
        }
        self.tabs = rebuilt;
        self.active_tab = active_rel
            .and_then(|rel| self.index.id_of_rel(&rel))
            .and_then(|id| self.tabs.iter().position(|t| t.note == id))
            .or(if self.tabs.is_empty() { None } else { Some(0) });

        // Ids are positions, and a rebuilt index can put another note at one.
        self.history.clear();
        self.forward.clear();
        self.explorer.rebuild(&self.index);
        self.rebuild_graph(
            root.and_then(|rel| self.index.id_of_rel(&rel)),
            selected.and_then(|rel| self.index.id_of_rel(&rel)),
        );
    }

    /// Switches to another vault, keeping settings and theme.
    pub fn open_vault(&mut self, path: PathBuf) {
        let vault = Vault::from_path(&path);
        let options = scan_options(&vault, &self.config);
        match VaultIndex::scan(vault, options) {
            Ok((index, unread)) => {
                self.index = index;
                self.indexing = Some(unread);
                self.tabs.clear();
                self.active_tab = None;
                self.history.clear();
                self.forward.clear();
                // Paths, but of the other vault, where they may name other notes.
                self.closed.clear();
                self.graph = None;
                self.view = View::Notes;
                self.focus = Focus::Explorer;
                // Keep the chosen order across a vault switch; it's a
                // preference about the app, not about the vault.
                let sort = self.explorer.sort();
                self.explorer = Explorer::default();
                self.explorer.set_sort(sort);
                self.explorer.rebuild(&self.index);
                let name = self.index.vault.name.clone();
                self.info(format!("opened vault {name}"));
            }
            Err(err) => self.error(format!("could not open vault: {err}")),
        }
    }

    pub fn set_theme(&mut self, name: &str) {
        if let Some(theme) = self.themes.iter().find(|t| t.name == name).cloned() {
            self.theme = ActiveTheme::new(theme);
            self.config.theme = name.to_string();
            self.info(format!("theme: {name}"));
        } else {
            self.error(format!("no theme named {name}"));
        }
    }

    /// Resolve the date on each invocation, even for sessions open past midnight.
    pub fn daily_note_name(&self) -> Result<String, String> {
        self.daily_note_at(jiff::Timestamp::now())
    }

    fn daily_note_at(&self, now: jiff::Timestamp) -> Result<String, String> {
        use jiff::tz::TimeZone;

        let editor = &self.config.editor;
        let zone = editor.daily_timezone.trim();
        let tz = if zone.eq_ignore_ascii_case("local") {
            TimeZone::try_system()
        } else {
            TimeZone::get(zone)
        }
        .map_err(|_| format!("Cannot resolve editor.daily_timezone = {zone:?}. Use local, UTC or an IANA zone such as Asia/Kolkata."))?;
        let date = tz.to_datetime(now).date();
        let name = editor
            .daily_format
            .replace("%Y", &format!("{:04}", date.year()))
            .replace("%m", &format!("{:02}", date.month()))
            .replace("%d", &format!("{:02}", date.day()));
        let folder = editor.daily_folder.trim_matches('/');
        Ok(if folder.is_empty() {
            name
        } else {
            format!("{folder}/{name}")
        })
    }
}

/// How long to spend reading notes before looking for a key again, while a
/// vault is being read. Short enough that typing never feels it.
const INDEX_SLICE: Duration = Duration::from_millis(8);

/// How to scan a vault.
///
/// A folder Obsidian has never opened is most often a code project opened to
/// read one of its notes, so its dependency and build folders, and what its
/// `.gitignore` leaves out, are left out here too. A real vault is scanned
/// exactly as Obsidian scans it.
fn scan_options(vault: &Vault, config: &Config) -> ScanOptions {
    ScanOptions {
        include_hidden: config.ui.show_hidden,
        skip_project_folders: !vault.is_initialized(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use emeraldian_core::test_support::TempVault;

    fn app(vault: &TempVault) -> App {
        App::new(vault.vault(), Config::default()).expect("build app")
    }

    fn sample() -> TempVault {
        let vault = TempVault::new("app");
        vault.write("A.md", "# A\n\nlinks to [[B]]\n");
        vault.write("B.md", "# B\n");
        vault.write("Folder/C.md", "# C\n");
        vault
    }

    #[test]
    fn a_vault_is_shown_before_its_notes_are_read() {
        let vault = sample();
        let mut app = App::open(vault.vault(), Config::default()).expect("open app");
        assert!(app.indexing());
        assert_eq!(app.index.len(), 3, "every note is listed straight away");

        // The note asked for is read as it opens, outline and links and all.
        let a = app.index.id_of_rel("A.md").unwrap();
        let b = app.index.id_of_rel("B.md").unwrap();
        app.open_note(a);
        assert_eq!(app.index.note(a).unwrap().headings[0].text, "A");
        assert_eq!(app.index.note(a).unwrap().outgoing(), vec![b]);
        assert!(!app.index.note(b).unwrap().is_read());

        while app.indexing() {
            app.poll_index();
        }
        assert!(app.index.notes().iter().all(|n| n.is_read()));
        assert_eq!(app.index.backlinks(b).len(), 1);
        assert_eq!(app.active_note(), Some(a), "the open note stays open");
    }

    #[test]
    fn the_assistant_waits_for_the_whole_vault() {
        let vault = sample();
        let mut app = App::open(vault.vault(), Config::default()).expect("open app");
        app.finish_index();
        assert!(!app.indexing());
        let b = app.index.id_of_rel("B.md").unwrap();
        assert_eq!(app.index.backlinks(b).len(), 1);
    }

    #[test]
    fn a_folder_that_is_not_a_vault_leaves_out_dependencies() {
        let vault = sample();
        vault.write("node_modules/pkg/README.md", "# pkg\n");
        vault.write(".gitignore", "Folder/\n");
        let folder = app(&vault);
        let rels: Vec<_> = folder
            .index
            .notes()
            .iter()
            .map(|n| n.meta.rel.as_str())
            .collect();
        assert_eq!(rels, vec!["A.md", "B.md"]);

        // Once Obsidian has opened it, it is a vault, and shows everything.
        vault.write(".obsidian/app.json", "{}");
        assert_eq!(app(&vault).index.len(), 4);
    }

    #[test]
    fn the_open_folders_survive_a_restart() {
        // The seam between the explorer and the file on disk: everything either
        // side of it is covered, but nothing proved the two ends met.
        let vault = sample();
        let state_file = vault.vault().path.join("state.json");

        let mut first = app(&vault);
        assert!(first.explorer.expanded(&first.index).is_empty());

        // Open a folder, then quit.
        let folder = first
            .explorer
            .rows()
            .iter()
            .position(|row| row.name().trim() == "Folder")
            .expect("Folder is listed");
        first.explorer.selected = folder;
        first.explorer.toggle(&first.index);
        assert_eq!(first.explorer.expanded(&first.index), vec!["Folder"]);
        first.save_ui_state_to(&state_file);

        // Start again: `new` collapses everything, `restore_ui_state` reopens
        // what was left open.
        let mut second = app(&vault);
        assert!(
            second.explorer.expanded(&second.index).is_empty(),
            "a fresh App is collapsed until the saved state is applied"
        );
        second.restore_ui_state_from(&state_file);
        assert_eq!(
            second.explorer.expanded(&second.index),
            vec!["Folder"],
            "the folder left open was not reopened"
        );
    }

    #[test]
    fn a_vault_opens_with_its_folders_closed() {
        // The explorer used to list every note in the vault at once, which
        // buries the top-level structure the folders exist to express.
        let vault = sample();
        let app = app(&vault);

        assert!(
            app.explorer.expanded(&app.index).is_empty(),
            "nothing is open on a first run"
        );
        let rows: Vec<String> = app
            .explorer
            .rows()
            .iter()
            .map(|row| row.name().trim().to_string())
            .collect();
        assert!(rows.iter().any(|n| n == "Folder"), "{rows:?}");
        assert!(
            !rows.iter().any(|n| n == "C"),
            "a note inside a folder stays hidden until it is opened: {rows:?}"
        );
    }

    #[test]
    fn the_local_graph_holds_only_the_neighborhood() {
        let vault = TempVault::new("local-graph");
        vault.write("Hub.md", "[[Near]]\n");
        vault.write("Near.md", "[[Far]]\n");
        vault.write("Far.md", "end\n");
        vault.write("Unrelated.md", "nothing\n");
        let mut app = app(&vault);

        let hub = app.index.id_of_rel("Hub.md").unwrap();
        app.open_graph(Some(hub));

        let graph = app.graph.as_ref().expect("graph");
        let labels: Vec<&str> = graph
            .simulation
            .graph
            .nodes
            .iter()
            .map(|n| n.label.as_str())
            .collect();
        assert_eq!(
            labels,
            vec!["Hub", "Near"],
            "depth 1 from Hub, and nothing else in the vault"
        );
        assert_eq!(
            graph.selected,
            Some(0),
            "the note the graph was opened for is selected"
        );
    }

    #[test]
    fn the_local_graph_is_framed_on_its_own_extent() {
        // The bug this guards: fitting the view to the whole vault's bounds
        // while drawing only a neighbourhood, which leaves the local graph a
        // speck in the corner of an empty pane.
        let vault = TempVault::new("local-frame");
        let mut wide = String::new();
        for i in 0..40 {
            wide.push_str(&format!("[[N{i}]]\n"));
            vault.write(&format!("N{i}.md"), "spread out\n");
        }
        vault.write("Wide.md", &wide);
        vault.write("Pair.md", "[[Mate]]\n");
        vault.write("Mate.md", "back\n");
        let mut app = app(&vault);

        app.open_graph(None);
        let whole = app.graph.as_ref().expect("graph").span;

        let pair = app.index.id_of_rel("Pair.md").unwrap();
        app.open_graph(Some(pair));
        let local = app.graph.as_ref().expect("graph").span;

        assert!(
            local < whole,
            "two linked notes must frame tighter than a 40-spoke vault: {local} vs {whole}"
        );
    }

    #[test]
    fn framing_holds_still_while_the_layout_settles() {
        let vault = sample();
        let mut app = app(&vault);
        app.open_graph(None);

        let graph = app.graph.as_mut().expect("graph");
        let before = graph.span;
        graph.simulation.reheat();
        graph.simulation.step();
        assert_eq!(
            graph.span, before,
            "a step must not rescale the view, or the graph appears to breathe"
        );
    }

    #[test]
    fn arrows_walk_to_the_node_they_point_at() {
        let vault = sample();
        let mut app = app(&vault);
        app.open_graph(None);
        let graph = app.graph.as_mut().expect("graph");

        // A closer node off to the side must lose to an aligned one further
        // away, or arrow keys stop tracking the direction pressed.
        graph.simulation.drag(0, Vec2::new(0.0, 0.0));
        graph.simulation.drag(1, Vec2::new(40.0, 0.0));
        graph.simulation.drag(2, Vec2::new(4.0, 30.0));
        graph.selected = Some(0);

        graph.select_in_direction(1.0, 0.0);
        assert_eq!(
            graph.selected,
            Some(1),
            "right reaches the node to the right"
        );

        graph.selected = Some(0);
        graph.select_in_direction(0.0, 1.0);
        assert_eq!(graph.selected, Some(2), "up reaches the node above");

        // Nothing lies left of the origin node, so the selection stays put
        // rather than wrapping to the far side of the graph.
        graph.selected = Some(0);
        graph.select_in_direction(-1.0, 0.0);
        assert_eq!(graph.selected, Some(0));
    }

    #[test]
    fn an_arrow_with_nothing_selected_starts_at_a_hub() {
        let vault = sample();
        let mut app = app(&vault);
        app.open_graph(None);
        let graph = app.graph.as_mut().expect("graph");
        graph.selected = None;

        graph.select_in_direction(1.0, 0.0);
        assert!(
            graph.selected.is_some(),
            "an arrow key always lands somewhere"
        );
    }

    #[test]
    fn opening_a_note_creates_one_tab_and_reuses_it() {
        let vault = sample();
        let mut app = app(&vault);
        let a = app.index.id_of_rel("A.md").unwrap();

        app.open_note(a);
        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_note(), Some(a));
        assert_eq!(app.focus, Focus::Note);

        app.open_note(a);
        assert_eq!(app.tabs.len(), 1, "reopening focuses the existing tab");
    }

    #[test]
    fn following_a_link_to_a_missing_note_creates_it() {
        let vault = sample();
        let mut app = app(&vault);

        app.open_or_create("Brand New");
        assert!(vault.exists("Brand New.md"));
        assert_eq!(
            app.note_title(app.active_note().unwrap()),
            "Brand New",
            "the new note is opened, not just created"
        );
    }

    #[test]
    fn a_note_created_in_a_folder_gets_a_bare_heading() {
        let vault = sample();
        let mut app = app(&vault);

        app.open_or_create("Daily/2026-07-27");
        assert_eq!(
            vault.read("Daily/2026-07-27.md"),
            "# 2026-07-27\n\n",
            "the heading is the note name, not its path"
        );
    }

    #[test]
    fn following_a_link_to_an_existing_note_opens_it() {
        let vault = sample();
        let mut app = app(&vault);
        let b = app.index.id_of_rel("B.md").unwrap();

        app.open_or_create("B");
        assert_eq!(app.active_note(), Some(b));
        assert_eq!(app.tabs.len(), 1, "nothing was created");
    }

    #[test]
    fn editing_and_saving_writes_through_to_disk() {
        let vault = sample();
        let mut app = app(&vault);
        let b = app.index.id_of_rel("B.md").unwrap();
        app.open_note(b);

        let editor = app.editor_mut().expect("editor");
        editor.move_document_end(false);
        editor.insert_str("appended");
        assert!(app.active().unwrap().is_modified());

        app.save_tab(app.active_tab.unwrap());
        assert!(vault.read("B.md").contains("appended"));
        assert!(!app.active().unwrap().is_modified());
    }

    #[test]
    fn saving_reindexes_new_links() {
        let vault = sample();
        let mut app = app(&vault);
        let b = app.index.id_of_rel("B.md").unwrap();
        let a = app.index.id_of_rel("A.md").unwrap();
        app.open_note(b);

        app.editor_mut().unwrap().insert_str("[[A]]\n");
        app.save_tab(app.active_tab.unwrap());

        assert!(
            app.index.backlinks(a).iter().any(|bl| bl.source == b),
            "the new link must be in the index immediately"
        );
    }

    #[test]
    fn closing_a_tab_selects_a_neighbor() {
        let vault = sample();
        let mut app = app(&vault);
        let a = app.index.id_of_rel("A.md").unwrap();
        let b = app.index.id_of_rel("B.md").unwrap();

        app.open_note(a);
        app.open_note(b);
        app.close_tab();

        assert_eq!(app.tabs.len(), 1);
        assert_eq!(app.active_note(), Some(a));
    }

    #[test]
    fn closing_the_last_tab_returns_focus_to_the_explorer() {
        let vault = sample();
        let mut app = app(&vault);
        let a = app.index.id_of_rel("A.md").unwrap();

        app.open_note(a);
        app.close_tab();

        assert!(app.tabs.is_empty());
        assert_eq!(app.active_tab, None);
        assert_eq!(app.focus, Focus::Explorer);
    }

    #[test]
    fn tab_cycling_wraps_in_both_directions() {
        let vault = sample();
        let mut app = app(&vault);
        for rel in ["A.md", "B.md", "Folder/C.md"] {
            let id = app.index.id_of_rel(rel).unwrap();
            app.open_note(id);
        }

        app.cycle_tab(1);
        assert_eq!(app.active_tab, Some(0), "wraps past the end");
        app.cycle_tab(-1);
        assert_eq!(app.active_tab, Some(2), "wraps past the start");
    }

    #[test]
    fn refresh_keeps_open_tabs_pointing_at_the_right_notes() {
        let vault = sample();
        let mut app = app(&vault);
        let c = app.index.id_of_rel("Folder/C.md").unwrap();
        app.open_note(c);

        // Adding a note earlier in sort order shifts every id.
        vault.write("AAA.md", "first\n");
        app.refresh();

        let title = app.note_title(app.active_note().expect("still open"));
        assert_eq!(title, "C", "the tab must follow the note, not the id");
    }

    #[test]
    fn refresh_drops_tabs_for_deleted_notes() {
        let vault = sample();
        let mut app = app(&vault);
        let b = app.index.id_of_rel("B.md").unwrap();
        app.open_note(b);

        std::fs::remove_file(vault.path().join("B.md")).expect("delete");
        app.refresh();

        assert!(app.tabs.is_empty(), "a tab for a deleted note is closed");
    }

    #[test]
    fn opening_the_graph_places_the_focused_note() {
        let vault = sample();
        let mut app = app(&vault);
        let a = app.index.id_of_rel("A.md").unwrap();

        app.open_graph(Some(a));
        let graph = app.graph.as_ref().expect("graph built");

        assert_eq!(app.view, View::Graph);
        assert!(
            graph.selected.is_some(),
            "the note is selected in the graph"
        );
        assert!(graph.simulation.is_settled(), "opens already laid out");
    }

    #[test]
    fn theme_switching_updates_the_palette_and_config() {
        let vault = sample();
        let mut app = app(&vault);

        app.set_theme("nord");
        assert_eq!(app.theme.name(), "nord");
        assert_eq!(app.config.theme, "nord");

        app.set_theme("not-a-theme");
        assert_eq!(
            app.theme.name(),
            "nord",
            "a bad name leaves the theme alone"
        );
        assert!(app.status.is_error);
    }

    #[test]
    fn history_records_where_you_came_from() {
        let vault = sample();
        let mut app = app(&vault);
        let a = app.index.id_of_rel("A.md").unwrap();
        let b = app.index.id_of_rel("B.md").unwrap();

        app.open_note(a);
        app.open_note(b);
        assert_eq!(app.history, vec![a]);

        app.open_note(b);
        assert_eq!(app.history, vec![a], "reopening the same note adds nothing");
    }

    #[test]
    fn daily_note_name_uses_the_configured_folder_and_format() {
        let vault = sample();
        let app = app(&vault);
        assert_eq!(app.config.editor.daily_timezone, "local");
        let name = app.daily_note_name().unwrap();

        assert!(name.starts_with("Daily/"));
        // `Daily/YYYY-MM-DD`
        assert_eq!(name.len(), "Daily/".len() + 10, "got {name}");
    }

    #[test]
    fn civil_dates_match_known_values() {
        let vault = sample();
        let mut app = app(&vault);
        app.config.editor.daily_timezone = "UTC".into();
        app.config.editor.daily_folder.clear();
        for day in ["1970-01-01", "2024-01-01", "2024-02-29"] {
            let now = format!("{day}T00:00:00Z").parse().unwrap();
            assert_eq!(app.daily_note_at(now).unwrap(), day);
        }
    }

    #[test]
    fn kolkata_midnight_changes_the_month_subfolder_and_date_together() {
        let vault = sample();
        let mut app = app(&vault);
        app.config.editor.daily_timezone = "Asia/Kolkata".into();
        app.config.editor.daily_folder = "/Daily notes/".into();
        app.config.editor.daily_format = "%Y%m/%Y-%m-%d".into();
        for (utc, expected) in [
            ("2026-12-31T18:29:59Z", "Daily notes/202612/2026-12-31"),
            ("2026-12-31T18:30:00Z", "Daily notes/202701/2027-01-01"),
            ("2028-02-28T18:30:00Z", "Daily notes/202802/2028-02-29"),
        ] {
            assert_eq!(app.daily_note_at(utc.parse().unwrap()).unwrap(), expected);
        }
    }

    #[test]
    fn named_zone_tracks_daylight_saving() {
        let vault = sample();
        let mut app = app(&vault);
        app.config.editor.daily_timezone = "America/New_York".into();
        for (utc, expected) in [
            ("2027-01-02T04:30:00Z", "Daily/2027-01-01"),
            ("2027-07-02T04:30:00Z", "Daily/2027-07-02"),
        ] {
            assert_eq!(app.daily_note_at(utc.parse().unwrap()).unwrap(), expected);
        }
    }

    #[test]
    fn bad_timezone_reports_an_error_without_writing_a_note() {
        let vault = sample();
        let mut app = app(&vault);
        app.config.editor.daily_timezone = "Mars/Unknown".into();
        crate::actions::dispatch(&mut app, Action::DailyNote);
        assert!(app.status.is_error);
        assert!(app.status.text.contains("daily_timezone"));
        assert!(!app.index.vault.path.join("Daily").exists());
    }
}
