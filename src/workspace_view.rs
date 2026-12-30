mod vertical_tabs;

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use deltaflens_core::{
    Axis, Direction, DropZone, Layout, Pane, PaneId, Preset, SeekDirection, Session, Side, Tab,
    TabContent, TabId, VerticalTabs, Workspace, drop_zone, platform,
};
use eyre::{Result, eyre};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, CursorStyle, Div, DragMoveEvent, ElementId,
    Entity, ExternalPaths, FocusHandle, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PathPromptOptions, Pixels, Point, Rgba, SharedString, Stateful, Subscription, Window, actions,
    canvas, div, prelude::*, px, relative,
};

use crate::{
    explorer::{DraggedEntry, Explorer, ExplorerEvent},
    file_actions,
    folder_icon::FolderIcons,
    images::Images,
    menu::{ContextMenu, Menu},
    settings::SettingsStore,
    settings_view::SettingsView,
    theme::{Theme, theme},
    thumbnails::Thumbnails,
    viewer::{Viewer, ViewerEvent},
    window_frame::{self, ROUNDING},
};

actions!(
    deltaflens,
    [
        Open,
        NewTab,
        CloseTab,
        CloneTab,
        ActivateNextTab,
        ActivatePreviousTab,
        ResetView,
        PreviousImage,
        NextImage,
        GoBack,
        GoForward,
        GoUp,
        SplitRight,
        SplitDown,
        FocusPaneLeft,
        FocusPaneRight,
        FocusPaneUp,
        FocusPaneDown,
        SwapPaneLeft,
        SwapPaneRight,
        SwapPaneUp,
        SwapPaneDown,
        LayoutSingle,
        LayoutTwoColumns,
        LayoutThreeColumns,
        LayoutGrid,
        LayoutExplorerAndViewer,
        ReopenClosedTab,
        OpenSettings,
        ToggleDestination,
        ToggleVerticalTabs,
        ToggleHorizontalTabs,
        TogglePlayback,
        DecreasePlaybackSpeed,
        IncreasePlaybackSpeed,
        ResetPlaybackSpeed,
        SeekBackward,
        SeekForward,
        StepFrameForward,
        ToggleMute,
        VolumeUp,
        VolumeDown,
    ]
);

pub const APP_NAME: &str = "deltaflens";

/// The height of a tab bar, which is also the title bar of the window.
const TAB_BAR_HEIGHT: Pixels = px(36.);
/// The width of the empty part of a tab bar kept for moving the window, even
/// when the tabs fill the bar.
const MIN_DRAG_WIDTH: Pixels = px(48.);

/// The width of the anchor at the left end of a tab bar.
const DESTINATION_MARK_WIDTH: Pixels = px(28.);
/// An anchor on a 12 × 12 grid, at the centers of the pixels so that the
/// straight lines stay sharp.
pub(crate) const ANCHOR_LINES: &[[(f32, f32); 2]] = &[
    // The ring.
    [(5.5, 0.5), (7.5, 0.5)],
    [(7.5, 0.5), (7.5, 2.5)],
    [(7.5, 2.5), (5.5, 2.5)],
    [(5.5, 2.5), (5.5, 0.5)],
    // The shank and the stock.
    [(6.5, 2.5), (6.5, 11.5)],
    [(4.5, 4.5), (8.5, 4.5)],
    // The arms.
    [(1.5, 7.5), (1.5, 8.5)],
    [(1.5, 8.5), (3.5, 10.5)],
    [(3.5, 10.5), (6.5, 11.5)],
    [(6.5, 11.5), (9.5, 10.5)],
    [(9.5, 10.5), (11.5, 8.5)],
    [(11.5, 8.5), (11.5, 7.5)],
];

/// The width of the area around a line between panes that can be dragged.
const DIVIDER_HANDLE_WIDTH: Pixels = px(6.);
/// The smallest width and height of a pane when dragging a line between panes.
const MIN_PANE_SIZE: f32 = 120.;

/// A line between two children of a split, being dragged.
struct DraggedDivider {
    /// The indices of the children from the root to the split.
    path: Vec<usize>,
    /// The line is after this child.
    boundary: usize,
}

/// A tab being dragged.
struct DraggedTab {
    tab_id: TabId,
    label: SharedString,
    /// On-disk path and whether it is a directory, for dragging out to another
    /// application.
    external_path: Option<(PathBuf, bool)>,
}

/// What follows the mouse while dragging: the name of a tab, or nothing for a
/// line between panes.
struct DragPreview {
    label: Option<SharedString>,
}

impl Render for DragPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        div().when_some(self.label.clone(), |this, label| {
            this.px_3()
                .py_1()
                .rounded_sm()
                .bg(theme.element)
                .text_sm()
                .text_color(theme.text_strong)
                .child(label)
        })
    }
}

/// The state of a pane that its tab bar shows.
#[derive(Clone, Copy)]
struct TabBarState {
    active: Option<TabId>,
    /// The active tab, if it is marked as the one that keys act on.
    marked: Option<TabId>,
    /// New tabs open in this pane.
    destination: bool,
}

/// How a tab looks.
#[derive(Clone, Copy)]
struct TabLook {
    active: bool,
    /// The active tab of the focused pane, marked when there are other panes.
    marked: bool,
    /// The tab is at the top left corner of a window with rounded corners.
    round_top_left: bool,
}

/// What the tab bar of a pane at the top edge of the window does as part of
/// the title bar, when the app draws the window frame. Its empty part moves
/// the window.
#[derive(Clone, Copy)]
struct TitleBarPart {
    /// The window buttons are at the right end. True for the pane at the top
    /// right corner.
    controls: bool,
    round_top_left: bool,
    round_top_right: bool,
}

/// What the content of a pane shows over it when the pane has no tab bar to
/// show it.
#[derive(Clone, Copy)]
struct PaneMarks {
    /// Keys act on this pane, the focused one of several.
    focused: bool,
    /// New tabs open in this pane.
    destination: bool,
}

/// The UI state of a tab.
enum TabView {
    Viewer(Entity<Viewer>),
    Explorer(Entity<Explorer>),
    Settings(Entity<SettingsView>),
}

impl TabView {
    fn to_element(&self) -> AnyElement {
        match self {
            Self::Viewer(viewer) => viewer.clone().into_any_element(),
            Self::Explorer(explorer) => explorer.clone().into_any_element(),
            Self::Settings(settings) => settings.clone().into_any_element(),
        }
    }
}

/// The content of a window: renders the core [`Workspace`] and keeps the UI
/// state of each tab.
pub struct WorkspaceView {
    workspace: Workspace,
    views: HashMap<TabId, TabView>,
    thumbnails: Entity<Thumbnails>,
    images: Entity<Images>,
    settings: Entity<SettingsStore>,
    focus_handle: FocusHandle,
    /// The window title last set, to avoid setting it on every frame.
    title: String,
    /// The mouse was pressed on the empty part of a tab bar. The window starts
    /// moving when the mouse moves, so that a double click still reaches the
    /// tab bar.
    move_pending: bool,
    context_menu: Entity<ContextMenu>,
    /// Closes the menu when a key is pressed in the window.
    _close_menu_on_key: Subscription,
    /// Where a tab, image, or external drop dragged over a pane would go.
    drop_target: Option<(PaneId, DropZone)>,
    /// Cached result of checking whether the active external drag has any
    /// openable path, to avoid hitting the filesystem on every mouse move.
    external_drop_accepted: Option<(ExternalPaths, bool)>,
    /// The session last saved or tried to, to save it again only when it
    /// changes. `None` until the session is restored, so that the saved one
    /// is not replaced before.
    saved_session: Option<Session>,
    /// How the vertical tabs come back when shown again: as they were last
    /// shown.
    shown_vertical_tabs: VerticalTabs,
    /// The panes whose tabs the vertical tabs hide.
    collapsed_panes: HashSet<PaneId>,
}

impl WorkspaceView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);
        let settings = cx.new(SettingsStore::new);
        // Show errors in the settings as they come and go, and follow the
        // theme.
        cx.observe_in(&settings, window, |this, settings, window, cx| {
            this.update_theme(window, cx);
            this.remember_vertical_tabs(settings.read(cx).settings().vertical_tabs);
            cx.notify();
        })
        .detach();
        cx.observe_window_appearance(window, Self::update_theme)
            .detach();
        // Keys would reach no action once the focused element is gone, such as
        // a text field in a tab that is no longer shown.
        cx.on_focus_lost(window, |this, window, cx| {
            window.focus(&this.focus_handle, cx);
        })
        .detach();
        let theme = Theme::for_choice(settings.read(cx).settings().theme, window.appearance());
        cx.set_global(theme);
        cx.set_global(FolderIcons::new());
        let context_menu = cx.new(|_| ContextMenu::default());
        let close_menu_on_key = close_menu_on_key(&context_menu, window, cx);
        let thumbnails = cx.new(Thumbnails::new);
        // The vertical tabs show thumbnails as they are made.
        cx.observe(&thumbnails, |this, _, cx| {
            if this.vertical_tabs(cx) != VerticalTabs::Off {
                cx.notify();
            }
        })
        .detach();
        let mut this = Self {
            workspace: Workspace::new(),
            views: HashMap::new(),
            thumbnails,
            images: cx.new(|cx| Images::new(&settings, cx)),
            settings,
            focus_handle,
            title: APP_NAME.to_owned(),
            move_pending: false,
            context_menu,
            _close_menu_on_key: close_menu_on_key,
            drop_target: None,
            external_drop_accepted: None,
            saved_session: None,
            shown_vertical_tabs: VerticalTabs::Rail,
            collapsed_panes: HashSet::new(),
        };
        this.remember_vertical_tabs(this.vertical_tabs(cx));
        this
    }

    /// Restores the layout and the tabs of the last session, leaving out
    /// files and folders that are gone. Returns whether any tab is restored.
    /// A session that cannot be read is left alone, so that it does not keep
    /// the application from starting.
    pub fn restore_session(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let restored = Session::path()
            .map(|path| Session::load(&path))
            .transpose()
            .map(Option::flatten)
            .and_then(|session| {
                session
                    .map(|session| session.restore(tab_exists))
                    .transpose()
            });
        let workspace = match restored {
            Ok(workspace) => workspace,
            Err(error) => {
                tracing::warn!("the last session is not restored: {error:#}");
                None
            }
        };
        let any_tab = workspace.as_ref().is_some_and(|workspace| {
            workspace
                .layout()
                .pane_ids()
                .into_iter()
                .any(|id| workspace.pane(id).is_ok_and(|pane| !pane.tabs().is_empty()))
        });
        if let Some(workspace) = workspace {
            self.workspace = workspace;
            self.views.clear();
            self.sync_views(window, cx);
        }
        self.saved_session = Some(Session::of(&self.workspace));
        any_tab
    }

    /// Saves the session if it changed since it was last saved. The file is
    /// small, so it is written at once, which keeps saves from overlapping.
    /// A save that fails is tried again on the next change.
    fn save_session(&mut self) {
        let Some(saved) = &self.saved_session else {
            return;
        };
        let session = Session::of(&self.workspace);
        if *saved == session {
            return;
        }
        let Some(path) = Session::path() else {
            return;
        };
        if let Err(error) = session.save(&path) {
            tracing::warn!("failed to save the session: {error:#}");
        }
        // Not tried again on every frame, which would repeat the warning.
        self.saved_session = Some(session);
    }

    /// Opens `path` in a new tab: an explorer for a folder, a viewer otherwise.
    pub fn open_path(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        // The explorer moves up and shows the path bar from an absolute path.
        let path = std::path::absolute(&path).unwrap_or(path);
        let content = if path.is_dir() {
            TabContent::Explorer { dir: path }
        } else {
            TabContent::Viewer { path }
        };
        self.open_tab(content, window, cx);
    }

    /// Opens a new tab to the right of the active tab, in the destination if
    /// there is one and in the focused pane otherwise. The focus stays.
    fn open_tab(&mut self, content: TabContent, window: &mut Window, cx: &mut Context<Self>) {
        let pane_id = self.workspace.opening_pane();
        if let Err(error) = self.workspace.open_tab(pane_id, content) {
            tracing::error!("{error:#}");
        }
        self.sync_views(window, cx);
    }

    /// Tells each viewer whether its tab is on screen: the active tab of a
    /// pane. Hidden viewers let go of their images.
    fn update_visibility(&self, cx: &mut Context<Self>) {
        let visible: Vec<TabId> = self
            .workspace
            .layout()
            .pane_ids()
            .into_iter()
            .filter_map(|pane_id| self.workspace.pane(pane_id).ok()?.active_tab().map(Tab::id))
            .collect();
        for (tab_id, view) in &self.views {
            if let TabView::Viewer(viewer) = view {
                let visible = visible.contains(tab_id);
                viewer.update(cx, |viewer, cx| viewer.set_visible(visible, cx));
            }
        }
    }

    /// Creates the views of tabs that have none, and releases the views of
    /// closed tabs, with their decoded images.
    fn sync_views(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mut open = Vec::new();
        for pane_id in self.workspace.layout().pane_ids() {
            let Ok(pane) = self.workspace.pane(pane_id) else {
                continue;
            };
            for tab in pane.tabs() {
                open.push(tab.id());
                if !self.views.contains_key(&tab.id()) {
                    let view = self.create_view(tab.id(), tab.content().clone(), window, cx);
                    self.views.insert(tab.id(), view);
                }
            }
        }
        self.views.retain(|tab_id, _| open.contains(tab_id));
        cx.notify();
    }

    fn create_view(
        &self,
        tab_id: TabId,
        content: TabContent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> TabView {
        match content {
            TabContent::Viewer { path } => {
                let images = self.images.clone();
                let settings = &self.settings;
                let viewer = cx.new(|cx| Viewer::new(path, images, settings, window, cx));
                cx.subscribe_in(&viewer, window, move |this, viewer, event, window, cx| {
                    this.on_viewer_event(tab_id, viewer, event, window, cx);
                })
                .detach();
                TabView::Viewer(viewer)
            }
            TabContent::Settings => {
                let settings = self.settings.clone();
                TabView::Settings(cx.new(|cx| SettingsView::new(settings, window, cx)))
            }
            TabContent::Explorer { dir } => {
                let thumbnails = self.thumbnails.clone();
                let settings = self.settings.clone();
                let context_menu = self.context_menu.clone();
                let explorer =
                    cx.new(|cx| Explorer::new(dir, thumbnails, settings, context_menu, cx));
                cx.subscribe_in(&explorer, window, move |this, _, event, window, cx| {
                    this.on_explorer_event(tab_id, event, window, cx);
                })
                .detach();
                TabView::Explorer(explorer)
            }
        }
    }

    fn on_viewer_event(
        &mut self,
        tab_id: TabId,
        viewer: &Entity<Viewer>,
        event: &ViewerEvent,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ViewerEvent::OpenMenu(position) => {
                let mut menu = viewer.read(cx).menu(*position, viewer, window, cx);
                if let Some(pane_id) = self.workspace.pane_of_tab(tab_id) {
                    menu = self.add_close_multiple_tabs(menu, pane_id, tab_id, cx);
                }
                self.context_menu
                    .update(cx, |context_menu, cx| context_menu.show(menu, cx));
            }
        }
    }

    fn add_close_multiple_tabs(
        &self,
        menu: Menu,
        pane_id: PaneId,
        tab_id: TabId,
        cx: &Context<Self>,
    ) -> Menu {
        let this = cx.entity().downgrade();
        let close_other = {
            let this = this.clone();
            move |_: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| this.close_other_tabs(pane_id, tab_id, cx));
            }
        };
        let close_duplicated = {
            let this = this.clone();
            move |_: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| {
                    this.close_duplicated_tabs(pane_id, tab_id, cx);
                });
            }
        };
        let close_all = move |_: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |this, cx| this.close_all_tabs(pane_id, cx));
        };
        let pane = self.workspace.pane(pane_id).ok();
        let can_close_all = pane.is_some_and(|pane| !pane.tabs().is_empty());
        let can_close_other = pane.is_some_and(|pane| pane.tabs().len() > 1);
        let can_close_duplicated = pane.is_some_and(Pane::has_duplicated_tabs);
        menu.submenu("Close multiple tabs", can_close_all, |menu| {
            menu.item_enabled("Close other tabs", can_close_other, close_other)
                .item_enabled(
                    "Close duplicated tabs",
                    can_close_duplicated,
                    close_duplicated,
                )
                .item_enabled("Close all tabs", can_close_all, close_all)
        })
    }

    fn on_explorer_event(
        &mut self,
        tab_id: TabId,
        event: &ExplorerEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            ExplorerEvent::Navigated(dir) => {
                let content = TabContent::Explorer { dir: dir.clone() };
                if let Err(error) = self.set_tab_content(tab_id, content) {
                    tracing::error!("{error:#}");
                }
                cx.notify();
            }
            ExplorerEvent::OpenImage(path) => {
                // Open next to the explorer, in its pane, unless there is a
                // destination.
                if let Some(pane_id) = self.workspace.pane_of_tab(tab_id) {
                    let _ = self.workspace.focus_pane(pane_id);
                }
                let content = TabContent::Viewer { path: path.clone() };
                self.open_tab(content, window, cx);
            }
            ExplorerEvent::DestinationMarkClicked => {
                if let Some(pane_id) = self.workspace.pane_of_tab(tab_id) {
                    self.toggle_destination_of(pane_id, cx);
                }
            }
        }
    }

    fn set_tab_content(&mut self, tab_id: TabId, content: TabContent) -> Result<()> {
        let pane_id = self
            .workspace
            .pane_of_tab(tab_id)
            .ok_or_else(|| eyre!("tab {tab_id:?} is not open"))?;
        self.workspace
            .pane_mut(pane_id)?
            .set_tab_content(tab_id, content)
    }

    /// Shows `path` in the active tab of the focused pane if it is a viewer, or
    /// in a new tab otherwise.
    fn open_in_active_tab(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        match self.active_tab().map(Tab::id) {
            Some(tab_id) if matches!(self.views.get(&tab_id), Some(TabView::Viewer(_))) => {
                if let Err(error) = self.show_in_viewer(tab_id, path, Direction::Next, cx) {
                    tracing::error!("{error:#}");
                }
            }
            _ => self.open_tab(TabContent::Viewer { path }, window, cx),
        }
    }

    /// Shows `path` in a viewer tab, reached by moving in `direction`.
    fn show_in_viewer(
        &mut self,
        tab_id: TabId,
        path: PathBuf,
        direction: Direction,
        cx: &mut Context<Self>,
    ) -> Result<()> {
        let Some(TabView::Viewer(viewer)) = self.views.get(&tab_id) else {
            return Err(eyre!("tab {tab_id:?} is not a viewer"));
        };
        let viewer = viewer.clone();
        self.set_tab_content(tab_id, TabContent::Viewer { path: path.clone() })?;
        viewer.update(cx, |viewer, cx| viewer.load(path, direction, cx));
        cx.notify();
        Ok(())
    }

    fn active_tab(&self) -> Option<&Tab> {
        self.workspace
            .pane(self.workspace.focused_pane())
            .ok()?
            .active_tab()
    }

    fn active_viewer(&self) -> Option<&Entity<Viewer>> {
        match self.views.get(&self.active_tab()?.id())? {
            TabView::Viewer(viewer) => Some(viewer),
            TabView::Explorer(_) | TabView::Settings(_) => None,
        }
    }

    fn active_explorer(&self) -> Option<&Entity<Explorer>> {
        match self.views.get(&self.active_tab()?.id())? {
            TabView::Explorer(explorer) => Some(explorer),
            TabView::Viewer(_) | TabView::Settings(_) => None,
        }
    }

    /// The folder a new explorer starts in: the one of the active tab, or else
    /// the working directory.
    fn current_dir(&self) -> Option<PathBuf> {
        let from_tab = self.active_tab().and_then(|tab| match tab.content() {
            TabContent::Explorer { dir } => Some(dir.clone()),
            TabContent::Viewer { path } => path.parent().map(Path::to_path_buf),
            TabContent::Settings => None,
        });
        from_tab.or_else(default_dir)
    }

    fn reset_view(&mut self, _: &ResetView, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::reset_view);
        }
    }

    fn toggle_playback(&mut self, _: &TogglePlayback, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::toggle_playback);
        }
    }

    fn decrease_playback_speed(
        &mut self,
        _: &DecreasePlaybackSpeed,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::decrease_speed);
        }
    }

    fn increase_playback_speed(
        &mut self,
        _: &IncreasePlaybackSpeed,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::increase_speed);
        }
    }

    fn reset_playback_speed(
        &mut self,
        _: &ResetPlaybackSpeed,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::reset_speed);
        }
    }

    fn seek_backward(&mut self, _: &SeekBackward, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, |viewer, cx| {
                viewer.seek_video(SeekDirection::Backward, cx);
            });
        }
    }

    fn seek_forward(&mut self, _: &SeekForward, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, |viewer, cx| {
                viewer.seek_video(SeekDirection::Forward, cx);
            });
        }
    }

    fn step_frame_forward(&mut self, _: &StepFrameForward, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::step_frame);
        }
    }

    fn toggle_mute(&mut self, _: &ToggleMute, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::toggle_mute);
        }
    }

    fn volume_up(&mut self, _: &VolumeUp, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::volume_up);
        }
    }

    fn volume_down(&mut self, _: &VolumeDown, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(viewer) = self.active_viewer() {
            viewer.update(cx, Viewer::volume_down);
        }
    }

    fn previous_image(&mut self, _: &PreviousImage, _: &mut Window, cx: &mut Context<Self>) {
        self.move_in_folder(Direction::Previous, cx);
    }

    fn next_image(&mut self, _: &NextImage, _: &mut Window, cx: &mut Context<Self>) {
        self.move_in_folder(Direction::Next, cx);
    }

    /// Shows the previous or next image or video of the folder in the active
    /// tab.
    fn move_in_folder(&mut self, direction: Direction, cx: &mut Context<Self>) {
        let Some(tab_id) = self.active_tab().map(Tab::id) else {
            return;
        };
        let Some(path) = self
            .active_viewer()
            .and_then(|viewer| viewer.read(cx).neighbor(direction))
        else {
            return;
        };
        if let Err(error) = self.show_in_viewer(tab_id, path, direction, cx) {
            tracing::error!("{error:#}");
        }
    }

    fn go_back(&mut self, _: &GoBack, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(explorer) = self.active_explorer() {
            explorer.update(cx, Explorer::go_back);
        }
    }

    fn go_forward(&mut self, _: &GoForward, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(explorer) = self.active_explorer() {
            explorer.update(cx, Explorer::go_forward);
        }
    }

    fn go_up(&mut self, _: &GoUp, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(explorer) = self.active_explorer() {
            explorer.update(cx, Explorer::go_up);
        }
    }

    #[expect(clippy::unused_self, reason = "`cx.listener` takes a method")]
    fn open(&mut self, _: &Open, window: &mut Window, cx: &mut Context<Self>) {
        Self::prompt_for_image(window, cx, Self::open_in_active_tab);
    }

    /// Uses the theme of the settings, which may follow the appearance of
    /// the system.
    fn update_theme(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let choice = self.settings.read(cx).settings().theme;
        let new = Theme::for_choice(choice, window.appearance());
        if cx.try_global::<Theme>() != Some(&new) {
            cx.set_global(new);
            cx.refresh_windows();
        }
    }

    /// Shows the settings tab, opening it if there is none.
    fn open_settings(&mut self, _: &OpenSettings, window: &mut Window, cx: &mut Context<Self>) {
        match self.workspace.find_tab(&TabContent::Settings) {
            Some(tab_id) => {
                if let Err(error) = self.workspace.activate_tab(tab_id) {
                    tracing::error!("{error:#}");
                }
                cx.notify();
            }
            None => self.open_tab(TabContent::Settings, window, cx),
        }
    }

    /// Opens an explorer of the current folder in a new tab.
    fn new_tab(&mut self, _: &NewTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(dir) = self.current_dir() {
            self.open_tab(TabContent::Explorer { dir }, window, cx);
        } else {
            tracing::error!("no folder to open: the working directory is unknown");
        }
    }

    /// Asks for an image with the file dialog and passes it to `open`, unless
    /// the dialog is cancelled.
    fn prompt_for_image(
        window: &mut Window,
        cx: &mut Context<Self>,
        open: impl FnOnce(&mut Self, PathBuf, &mut Window, &mut Context<Self>) + 'static,
    ) {
        let paths = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn_in(window, async move |this, cx| {
            let path = match paths.await {
                Ok(Ok(paths)) => paths.and_then(|paths| paths.into_iter().next()),
                Ok(Err(error)) => {
                    tracing::error!("failed to show the file dialog: {error:#}");
                    None
                }
                // The dialog was dropped without an answer.
                Err(_) => None,
            };
            if let Some(path) = path {
                let _ = this.update_in(cx, |this, window, cx| open(this, path, window, cx));
            }
        })
        .detach();
    }

    fn activate_tab(&mut self, pane_id: PaneId, tab_id: TabId, cx: &mut Context<Self>) {
        let result = self
            .workspace
            .focus_pane(pane_id)
            .and_then(|()| self.workspace.pane_mut(pane_id))
            .and_then(|pane| pane.activate_tab(tab_id));
        if let Err(error) = result {
            tracing::error!("{error:#}");
        }
        cx.notify();
    }

    /// Closes the tab, and its pane if it was the last tab there, then releases
    /// its view with a decoded image if any.
    fn close_tab(&mut self, pane_id: PaneId, tab_id: TabId, cx: &mut Context<Self>) {
        match self.workspace.close_tab(pane_id, tab_id) {
            Ok(()) => {
                self.views.remove(&tab_id);
                cx.notify();
            }
            Err(error) => tracing::error!("{error:#}"),
        }
    }

    fn close_all_tabs(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        let result = self.workspace.close_all_tabs(pane_id);
        self.finish_closing_tabs(result, cx);
    }

    fn close_other_tabs(&mut self, pane_id: PaneId, tab_id: TabId, cx: &mut Context<Self>) {
        let result = self.workspace.close_other_tabs(pane_id, tab_id);
        self.finish_closing_tabs(result, cx);
    }

    fn close_duplicated_tabs(&mut self, pane_id: PaneId, tab_id: TabId, cx: &mut Context<Self>) {
        let result = self.workspace.close_duplicated_tabs(pane_id, tab_id);
        self.finish_closing_tabs(result, cx);
    }

    fn finish_closing_tabs(&mut self, result: Result<Vec<TabId>>, cx: &mut Context<Self>) {
        match result {
            Ok(closed) => {
                for tab_id in closed {
                    self.views.remove(&tab_id);
                }
                cx.notify();
            }
            Err(error) => tracing::error!("{error:#}"),
        }
    }

    /// Opens a copy of the tab right of it, without the zoom of a viewer or
    /// the history of an explorer, as a split does.
    fn clone_tab(&mut self, tab_id: TabId, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self.workspace.clone_tab(tab_id) {
            tracing::error!("{error:#}");
        }
        self.sync_views(window, cx);
    }

    /// Moves a dragged tab to `index` in `pane_id`, from any pane.
    fn move_tab(
        &mut self,
        dragged: &DraggedTab,
        pane_id: PaneId,
        index: usize,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self
            .workspace
            .move_tab(dragged.tab_id, pane_id, Some(index))
        {
            tracing::error!("{error:#}");
        }
        cx.notify();
    }

    /// Opens a dragged folder, image, or video in a new tab at `index` in
    /// `pane_id`.
    fn open_entry_at(
        &mut self,
        dragged: &DraggedEntry,
        pane_id: PaneId,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(error) = self
            .workspace
            .open_tabs_at(pane_id, index, [dragged.tab_content()])
        {
            tracing::error!("{error:#}");
        }
        self.sync_views(window, cx);
    }

    /// Remembers where a tab or image dragged over `pane_id` would go, from the
    /// mouse at `position` and the pane's content at `bounds`. Only allows
    /// edge splits when `can_split` is true.
    fn update_drop_target(
        &mut self,
        pane_id: PaneId,
        bounds: Bounds<Pixels>,
        position: Point<Pixels>,
        can_split: bool,
        cx: &mut Context<Self>,
    ) {
        let target = if bounds.contains(&position) {
            let zone = if can_split {
                let offset = position - bounds.origin;
                drop_zone(
                    f32::from(bounds.size.width),
                    f32::from(bounds.size.height),
                    f32::from(offset.x),
                    f32::from(offset.y),
                )
            } else {
                DropZone::Center
            };
            Some((pane_id, zone))
        } else if self.drop_target.is_some_and(|(id, _)| id == pane_id) {
            None
        } else {
            return;
        };
        if self.drop_target != target {
            self.drop_target = target;
            cx.notify();
        }
    }

    /// Where a drop on `pane_id` goes, as last shown.
    fn take_drop_zone(&mut self, pane_id: PaneId) -> DropZone {
        match self.drop_target.take() {
            Some((id, zone)) if id == pane_id => zone,
            _ => DropZone::Center,
        }
    }

    /// Moves a tab dropped on the content of `pane_id` into it, or into a new
    /// pane split off on the edge it was dropped on.
    fn drop_tab_on_pane(&mut self, dragged: &DraggedTab, pane_id: PaneId, cx: &mut Context<Self>) {
        let result = match self.take_drop_zone(pane_id) {
            DropZone::Center => self.workspace.move_tab(dragged.tab_id, pane_id, None),
            DropZone::Edge(side) => self
                .workspace
                .move_tab_to_split(dragged.tab_id, pane_id, side)
                .map(|_| ()),
        };
        if let Err(error) = result {
            tracing::error!("{error:#}");
        }
        cx.notify();
    }

    /// Opens a folder, image, or video dropped on the content of `pane_id` in
    /// a new tab there, or in a new pane split off on the edge it was dropped
    /// on.
    fn drop_entry_on_pane(
        &mut self,
        dragged: &DraggedEntry,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let content = dragged.tab_content();
        let result = match self.take_drop_zone(pane_id) {
            DropZone::Center => self
                .workspace
                .focus_pane(pane_id)
                .and_then(|()| self.workspace.open_tab(pane_id, content)),
            DropZone::Edge(side) => self.workspace.open_tab_in_split(pane_id, side, content),
        };
        if let Err(error) = result {
            tracing::error!("{error:#}");
        }
        self.sync_views(window, cx);
    }

    fn accepts_external_drop(&mut self, paths: &ExternalPaths) -> bool {
        if let Some((cached, accepted)) = &self.external_drop_accepted
            && cached == paths
        {
            return *accepted;
        }
        let accepted = accepts_external_drop(paths);
        self.external_drop_accepted = Some((paths.clone(), accepted));
        accepted
    }

    /// Opens files and folders dropped from outside the app on the content of
    /// `pane_id`, or in a single new pane split off on the edge they were
    /// dropped on.
    fn drop_external_paths_on_pane(
        &mut self,
        paths: &ExternalPaths,
        pane_id: PaneId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let zone = self.take_drop_zone(pane_id);
        let contents: Vec<TabContent> = paths
            .paths()
            .iter()
            .filter_map(|path| TabContent::from_drop_path(path))
            .collect();
        if contents.is_empty() {
            cx.notify();
            return;
        }
        let result = match zone {
            DropZone::Center => self.workspace.open_tabs(pane_id, contents),
            DropZone::Edge(side) => self.workspace.open_tabs_in_split(pane_id, side, contents),
        };
        if let Err(error) = result {
            tracing::error!("{error:#}");
        }
        self.sync_views(window, cx);
    }

    /// Opens files and folders dropped from outside the app as new tabs
    /// starting at `index` in `pane_id`.
    fn open_external_paths_at(
        &mut self,
        paths: &ExternalPaths,
        pane_id: PaneId,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let contents: Vec<TabContent> = paths
            .paths()
            .iter()
            .filter_map(|path| TabContent::from_drop_path(path))
            .collect();
        if contents.is_empty() {
            return;
        }
        if let Err(error) = self.workspace.open_tabs_at(pane_id, index, contents) {
            tracing::error!("{error:#}");
        }
        self.sync_views(window, cx);
    }

    /// Splits the focused pane, copying its active tab into the new pane.
    fn split(&mut self, axis: Axis, window: &mut Window, cx: &mut Context<Self>) {
        if let Err(error) = self
            .workspace
            .split_pane(self.workspace.focused_pane(), axis)
        {
            tracing::error!("{error:#}");
        }
        self.sync_views(window, cx);
    }

    fn split_right(&mut self, _: &SplitRight, window: &mut Window, cx: &mut Context<Self>) {
        self.split(Axis::Horizontal, window, cx);
    }

    fn split_down(&mut self, _: &SplitDown, window: &mut Window, cx: &mut Context<Self>) {
        self.split(Axis::Vertical, window, cx);
    }

    fn focus_neighbor(&mut self, side: Side, cx: &mut Context<Self>) {
        if self.workspace.focus_neighbor(side) {
            cx.notify();
        }
    }

    fn focus_pane_left(&mut self, _: &FocusPaneLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.focus_neighbor(Side::Left, cx);
    }

    fn focus_pane_right(&mut self, _: &FocusPaneRight, _: &mut Window, cx: &mut Context<Self>) {
        self.focus_neighbor(Side::Right, cx);
    }

    fn focus_pane_up(&mut self, _: &FocusPaneUp, _: &mut Window, cx: &mut Context<Self>) {
        self.focus_neighbor(Side::Up, cx);
    }

    fn focus_pane_down(&mut self, _: &FocusPaneDown, _: &mut Window, cx: &mut Context<Self>) {
        self.focus_neighbor(Side::Down, cx);
    }

    fn swap_with_neighbor(&mut self, side: Side, cx: &mut Context<Self>) {
        if self.workspace.swap_with_neighbor(side) {
            cx.notify();
        }
    }

    fn swap_pane_left(&mut self, _: &SwapPaneLeft, _: &mut Window, cx: &mut Context<Self>) {
        self.swap_with_neighbor(Side::Left, cx);
    }

    fn swap_pane_right(&mut self, _: &SwapPaneRight, _: &mut Window, cx: &mut Context<Self>) {
        self.swap_with_neighbor(Side::Right, cx);
    }

    fn swap_pane_up(&mut self, _: &SwapPaneUp, _: &mut Window, cx: &mut Context<Self>) {
        self.swap_with_neighbor(Side::Up, cx);
    }

    fn swap_pane_down(&mut self, _: &SwapPaneDown, _: &mut Window, cx: &mut Context<Self>) {
        self.swap_with_neighbor(Side::Down, cx);
    }

    fn apply_preset(&mut self, preset: Preset, window: &mut Window, cx: &mut Context<Self>) {
        self.workspace.apply_preset(preset);
        self.sync_views(window, cx);
    }

    fn layout_single(&mut self, _: &LayoutSingle, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_preset(Preset::Single, window, cx);
    }

    fn layout_two_columns(
        &mut self,
        _: &LayoutTwoColumns,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_preset(Preset::TwoColumns, window, cx);
    }

    fn layout_three_columns(
        &mut self,
        _: &LayoutThreeColumns,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_preset(Preset::ThreeColumns, window, cx);
    }

    fn layout_grid(&mut self, _: &LayoutGrid, window: &mut Window, cx: &mut Context<Self>) {
        self.apply_preset(Preset::Grid, window, cx);
    }

    fn layout_explorer_and_viewer(
        &mut self,
        _: &LayoutExplorerAndViewer,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.apply_preset(Preset::ExplorerAndViewer, window, cx);
    }

    fn toggle_destination(
        &mut self,
        _: &ToggleDestination,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.toggle_destination_of(self.workspace.focused_pane(), cx);
    }

    fn toggle_destination_of(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        if let Err(error) = self.workspace.toggle_destination(pane_id) {
            tracing::error!("{error:#}");
        }
        cx.notify();
    }

    /// The menu item that toggles whether the pane is the destination.
    fn destination_label(&self, pane_id: PaneId) -> &'static str {
        if self.workspace.destination() == Some(pane_id) {
            "Turn off destination anchor"
        } else {
            "Turn on destination anchor"
        }
    }

    /// How the vertical tabs are shown now.
    fn vertical_tabs(&self, cx: &App) -> VerticalTabs {
        self.settings.read(cx).settings().vertical_tabs
    }

    /// Keeps `mode` to show the vertical tabs in again, unless it hides them.
    fn remember_vertical_tabs(&mut self, mode: VerticalTabs) {
        if mode != VerticalTabs::Off {
            self.shown_vertical_tabs = mode;
        }
    }

    /// Shows the vertical tabs in `mode`, and saves it in the settings.
    fn set_vertical_tabs(&mut self, mode: VerticalTabs, cx: &mut Context<Self>) {
        self.settings.update(cx, |settings, cx| {
            settings.update(|s| s.vertical_tabs = mode, cx);
        });
    }

    /// Hides the vertical tabs, or shows them as they were last shown.
    fn toggle_vertical_tabs(
        &mut self,
        _: &ToggleVerticalTabs,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let mode = match self.vertical_tabs(cx) {
            VerticalTabs::Off => self.shown_vertical_tabs,
            VerticalTabs::Rail | VerticalTabs::Full => VerticalTabs::Off,
        };
        self.set_vertical_tabs(mode, cx);
    }

    /// Whether each pane has a tab bar.
    fn horizontal_tabs(&self, cx: &App) -> bool {
        self.settings.read(cx).settings().horizontal_tabs
    }

    /// Shows or hides the tab bars, and saves it in the settings.
    fn toggle_horizontal_tabs(
        &mut self,
        _: &ToggleHorizontalTabs,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let shown = self.horizontal_tabs(cx);
        self.settings.update(cx, |settings, cx| {
            settings.update(|s| s.horizontal_tabs = !shown, cx);
        });
    }

    fn focus_pane(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        if self.workspace.focused_pane() != pane_id {
            if let Err(error) = self.workspace.focus_pane(pane_id) {
                tracing::error!("{error:#}");
            }
            cx.notify();
        }
    }

    /// Opens the menu of a tab at `position`. Its actions apply to the tab,
    /// which is activated first.
    fn show_tab_menu(
        &mut self,
        pane_id: PaneId,
        tab_id: TabId,
        position: Point<Pixels>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        let activate = {
            let this = this.clone();
            move |_: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| this.activate_tab(pane_id, tab_id, cx));
            }
        };
        let copy_tab = {
            let this = this.clone();
            move |window: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| this.clone_tab(tab_id, window, cx));
            }
        };
        let close = move |_: &mut Window, cx: &mut App| {
            let _ = this.update(cx, |this, cx| this.close_tab(pane_id, tab_id, cx));
        };
        let pane = self.workspace.pane(pane_id).ok();
        // Only one settings tab is opened.
        let can_clone = pane
            .and_then(|pane| pane.tabs().iter().find(|tab| tab.id() == tab_id))
            .is_some_and(|tab| *tab.content() != TabContent::Settings);
        let layout = self.workspace.layout();
        let has_neighbor = |side| layout.neighbor(pane_id, side).is_some();
        let can_swap = [Side::Left, Side::Right, Side::Up, Side::Down]
            .into_iter()
            .any(has_neighbor);
        let menu = Menu::new(position)
            .before_actions(activate)
            .item_enabled("Clone tab", can_clone, copy_tab)
            .action("Split right", SplitRight, true, window)
            .action("Split down", SplitDown, true, window)
            .separator()
            .submenu("Swap pane", can_swap, |menu| {
                menu.action("Left", SwapPaneLeft, has_neighbor(Side::Left), window)
                    .action("Right", SwapPaneRight, has_neighbor(Side::Right), window)
                    .action("Above", SwapPaneUp, has_neighbor(Side::Up), window)
                    .action("Below", SwapPaneDown, has_neighbor(Side::Down), window)
            })
            .separator()
            .action(
                "Reopen closed tab",
                ReopenClosedTab,
                self.workspace.can_reopen_closed_tab(tab_exists),
                window,
            )
            .action(
                self.destination_label(pane_id),
                ToggleDestination,
                true,
                window,
            )
            .separator()
            .item("Close tab", close);
        let menu = self.add_close_multiple_tabs(menu, pane_id, tab_id, cx);
        self.context_menu
            .update(cx, |context_menu, cx| context_menu.show(menu, cx));
    }

    /// Opens the menu of the operations on the whole application at
    /// `position`, from the empty part of a tab bar.
    fn show_app_menu(&mut self, position: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let window_menu =
            window_frame::client_tiling(window).is_some() && window.window_controls().window_menu;
        let vertical_tabs = self.vertical_tabs(cx);
        let horizontal_tabs = self.horizontal_tabs(cx);
        let this = cx.entity().downgrade();
        let show_vertical_tabs = |mode: VerticalTabs| {
            let this = this.clone();
            move |_: &mut Window, cx: &mut App| {
                let _ = this.update(cx, |this, cx| this.set_vertical_tabs(mode, cx));
            }
        };
        let menu = Menu::new(position)
            .action("Open image…", Open, true, window)
            .action("New tab", NewTab, true, window)
            .action(
                "Reopen closed tab",
                ReopenClosedTab,
                self.workspace.can_reopen_closed_tab(tab_exists),
                window,
            )
            .action(
                self.destination_label(self.workspace.focused_pane()),
                ToggleDestination,
                true,
                window,
            )
            .separator()
            .action("One pane", LayoutSingle, true, window)
            .action("Two columns", LayoutTwoColumns, true, window)
            .action("Three columns", LayoutThreeColumns, true, window)
            .action("Grid", LayoutGrid, true, window)
            .action("Explorer and viewer", LayoutExplorerAndViewer, true, window)
            .separator()
            .action("Horizontal tabs", ToggleHorizontalTabs, true, window)
            .checked(horizontal_tabs)
            .item("No vertical tabs", show_vertical_tabs(VerticalTabs::Off))
            .checked(vertical_tabs == VerticalTabs::Off)
            .item(
                "Vertical tabs as a rail",
                show_vertical_tabs(VerticalTabs::Rail),
            )
            .checked(vertical_tabs == VerticalTabs::Rail)
            .item(
                "Vertical tabs in full",
                show_vertical_tabs(VerticalTabs::Full),
            )
            .checked(vertical_tabs == VerticalTabs::Full)
            .separator()
            .action("Settings", OpenSettings, true, window)
            // The menu of the system, which the window frame drawn by the
            // compositor shows instead.
            .when(window_menu, |menu| {
                menu.separator().item("Window menu", move |window, _| {
                    window.show_window_menu(position);
                })
            });
        self.context_menu
            .update(cx, |context_menu, cx| context_menu.show(menu, cx));
    }

    /// Reopens the most recently closed tab, skipping those whose file or
    /// folder is gone.
    fn reopen_closed_tab(
        &mut self,
        _: &ReopenClosedTab,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.workspace.reopen_closed_tab(tab_exists).is_some() {
            self.sync_views(window, cx);
        }
    }

    fn close_active_tab(&mut self, _: &CloseTab, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab_id) = self.active_tab().map(Tab::id) {
            self.close_tab(self.workspace.focused_pane(), tab_id, cx);
        }
    }

    fn clone_active_tab(&mut self, _: &CloneTab, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab_id) = self
            .active_tab()
            .filter(|tab| *tab.content() != TabContent::Settings)
            .map(Tab::id)
        {
            self.clone_tab(tab_id, window, cx);
        }
    }

    fn activate_next_tab(&mut self, _: &ActivateNextTab, _: &mut Window, cx: &mut Context<Self>) {
        if let Ok(pane) = self.workspace.pane_mut(self.workspace.focused_pane()) {
            pane.activate_next_tab();
            cx.notify();
        }
    }

    fn activate_previous_tab(
        &mut self,
        _: &ActivatePreviousTab,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Ok(pane) = self.workspace.pane_mut(self.workspace.focused_pane()) {
            pane.activate_previous_tab();
            cx.notify();
        }
    }

    /// Shows the file name of the active tab in the window title.
    fn update_title(&mut self, window: &mut Window) {
        let title = match self.active_tab() {
            Some(tab) => format!("{} - {APP_NAME}", tab_name(tab)),
            None => APP_NAME.to_owned(),
        };
        if title != self.title {
            window.set_window_title(&title);
            self.title = title;
        }
    }

    /// The part each pane at the top of the window takes in the title bar, or
    /// nothing when the compositor draws the frame. The vertical tabs take
    /// the top left corner when `vertical_tabs` are shown.
    fn title_bar_parts(
        &self,
        vertical_tabs: bool,
        window: &Window,
    ) -> HashMap<PaneId, TitleBarPart> {
        let Some(tiling) = window_frame::client_tiling(window) else {
            return HashMap::new();
        };
        let layout = self.workspace.layout();
        let top = layout.top_pane_ids();
        let top_left = top.first().copied();
        let top_right = layout.top_right_pane_id();
        top.into_iter()
            .map(|pane_id| {
                let part = TitleBarPart {
                    controls: Some(pane_id) == top_right,
                    round_top_left: Some(pane_id) == top_left
                        && !vertical_tabs
                        && !tiling.top
                        && !tiling.left,
                    round_top_right: Some(pane_id) == top_right && !tiling.top && !tiling.right,
                };
                (pane_id, part)
            })
            .collect()
    }

    /// `path` is the indices of the children from the root to `layout`.
    fn render_layout(
        &self,
        layout: &Layout,
        path: &[usize],
        title_bar: &HashMap<PaneId, TitleBarPart>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match layout {
            Layout::Pane(pane_id) => {
                let part = title_bar.get(pane_id).copied();
                self.render_pane(*pane_id, part, window, cx)
            }
            Layout::Split { axis, children } => {
                let axis = *axis;
                // A line after every child but the last.
                let mut offset = 0.;
                let mut dividers = Vec::new();
                for (boundary, (_, ratio)) in children
                    .iter()
                    .enumerate()
                    .take(children.len().saturating_sub(1))
                {
                    offset += ratio;
                    dividers.push(Self::render_divider(path, boundary, axis, offset, cx));
                }
                let split_path = path.to_vec();
                div()
                    .id(ElementId::Name(format!("split-{path:?}").into()))
                    .size_full()
                    .relative()
                    .flex()
                    .when(axis == Axis::Vertical, Styled::flex_col)
                    .on_drag_move(cx.listener(
                        move |this, event: &DragMoveEvent<DraggedDivider>, _, cx| {
                            let Some(divider) =
                                event.dragged_item().downcast_ref::<DraggedDivider>()
                            else {
                                return;
                            };
                            if divider.path != split_path {
                                return;
                            }
                            let position = event.event.position - event.bounds.origin;
                            let (offset, extent) = match axis {
                                Axis::Horizontal => (position.x, event.bounds.size.width),
                                Axis::Vertical => (position.y, event.bounds.size.height),
                            };
                            let result = this.workspace.move_boundary(
                                &split_path,
                                divider.boundary,
                                f32::from(offset),
                                f32::from(extent),
                                MIN_PANE_SIZE,
                            );
                            if let Err(error) = result {
                                tracing::error!("{error:#}");
                            }
                            cx.notify();
                        },
                    ))
                    .children(children.iter().enumerate().map(|(index, (child, ratio))| {
                        let mut child_path = path.to_vec();
                        child_path.push(index);
                        let cell = div()
                            .overflow_hidden()
                            .border_color(theme(cx).border)
                            .child(self.render_layout(child, &child_path, title_bar, window, cx));
                        // A line on the leading side of every child but the first.
                        let has_divider = index > 0;
                        match axis {
                            Axis::Horizontal => cell
                                .h_full()
                                .w(relative(*ratio))
                                .when(has_divider, Styled::border_l_1),
                            Axis::Vertical => cell
                                .w_full()
                                .h(relative(*ratio))
                                .when(has_divider, Styled::border_t_1),
                        }
                    }))
                    .children(dividers)
                    .into_any_element()
            }
        }
    }

    /// The area around the line after child `boundary` of the split at `path`,
    /// at `offset` (a ratio of the split) from its start. Dragging it resizes
    /// the two children next to it, and double-clicking it gives every child
    /// the same size.
    fn render_divider(
        path: &[usize],
        boundary: usize,
        axis: Axis,
        offset: f32,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let dragged = DraggedDivider {
            path: path.to_vec(),
            boundary,
        };
        let equalize_path = path.to_vec();
        let accent = theme(cx).accent;
        let handle = div()
            .id(ElementId::Name(
                format!("divider-{path:?}-{boundary}").into(),
            ))
            .absolute()
            // Keep presses on the line from also panning a viewer or moving the
            // window under it.
            .occlude()
            .hover(move |style| style.bg(accent))
            .on_drag(dragged, |_, _, _, cx| {
                cx.new(|_| DragPreview { label: None })
            })
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    if let Err(error) = this.workspace.equalize(&equalize_path) {
                        tracing::error!("{error:#}");
                    }
                    cx.notify();
                }
            }));
        // Centered on the line.
        let half = -DIVIDER_HANDLE_WIDTH / 2.;
        match axis {
            Axis::Horizontal => handle
                .top_0()
                .h_full()
                .left(relative(offset))
                .ml(half)
                .w(DIVIDER_HANDLE_WIDTH)
                .cursor(CursorStyle::ResizeLeftRight),
            Axis::Vertical => handle
                .left_0()
                .w_full()
                .top(relative(offset))
                .mt(half)
                .h(DIVIDER_HANDLE_WIDTH)
                .cursor(CursorStyle::ResizeUpDown),
        }
        .into_any_element()
    }

    fn render_pane(
        &self,
        pane_id: PaneId,
        title_bar: Option<TitleBarPart>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Ok(pane) = self.workspace.pane(pane_id) else {
            return div().into_any_element();
        };
        let active = pane.active_tab().map(Tab::id);
        // Only worth marking when there is another pane to tell it from.
        let marked = self.workspace.focused_pane() == pane_id
            && !matches!(self.workspace.layout(), Layout::Pane(_));
        let destination = self.workspace.destination() == Some(pane_id);
        let horizontal_tabs = self.horizontal_tabs(cx);
        let show_tab_bar =
            horizontal_tabs && (!pane.tabs().is_empty() || title_bar.is_some() || destination);
        let view = active.and_then(|tab_id| self.views.get(&tab_id));
        // Without a tab bar, an explorer shows the mark of the destination in
        // its toolbar, as a mark over the pane would hide its buttons.
        let explorer = match view {
            Some(TabView::Explorer(explorer)) => Some(explorer),
            _ => None,
        };
        if let Some(explorer) = explorer {
            let mark = !horizontal_tabs && destination;
            explorer.update(cx, |explorer, _| explorer.set_destination_mark(mark));
        }
        let marks = PaneMarks {
            focused: !horizontal_tabs && marked,
            destination: !horizontal_tabs && destination && explorer.is_none(),
        };
        let content = match view {
            Some(view) => view.to_element(),
            None => div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme(cx).text_placeholder)
                .child("Ctrl+N: open a folder, Ctrl+O: open an image")
                .into_any_element(),
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            // Pressing anywhere in a pane focuses it, so that keys act on it.
            // This comes before the elements in the pane, which may stop the
            // event, such as a text field.
            .capture_any_mouse_down(
                cx.listener(move |this, _: &MouseDownEvent, _, cx| this.focus_pane(pane_id, cx)),
            )
            // Take the keys back from a text field, unless it was pressed.
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, cx| {
                    window.focus(&this.focus_handle, cx);
                }),
            )
            // A pane at the top keeps its tab bar without tabs, to move the
            // window with, and the destination to show its mark.
            .when(show_tab_bar, |this| {
                this.child(Self::render_tab_bar(
                    pane_id,
                    pane.tabs(),
                    TabBarState {
                        active,
                        marked: active.filter(|_| marked),
                        destination,
                    },
                    title_bar,
                    window,
                    cx,
                ))
            })
            .child(self.render_pane_content(pane_id, content, marks, cx))
            .into_any_element()
    }

    /// The content of a pane, which takes tabs, entries, and external files or
    /// folders dropped on it, with `marks` over it.
    fn render_pane_content(
        &self,
        pane_id: PaneId,
        content: AnyElement,
        marks: PaneMarks,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        let zone = self
            .drop_target
            .filter(|(id, _)| *id == pane_id && cx.has_active_drag())
            .map(|(_, zone)| zone);
        div()
            .flex_1()
            .overflow_hidden()
            .relative()
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedTab>, _, cx| {
                    let can_split = this
                        .workspace
                        .can_split_on_drop(pane_id, Some(event.drag(cx).tab_id));
                    this.update_drop_target(
                        pane_id,
                        event.bounds,
                        event.event.position,
                        can_split,
                        cx,
                    );
                }),
            )
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<DraggedEntry>, _, cx| {
                    let can_split = this.workspace.can_split_on_drop(pane_id, None);
                    this.update_drop_target(
                        pane_id,
                        event.bounds,
                        event.event.position,
                        can_split,
                        cx,
                    );
                }),
            )
            .on_drag_move(
                cx.listener(move |this, event: &DragMoveEvent<ExternalPaths>, _, cx| {
                    if this.accepts_external_drop(event.drag(cx)) {
                        let can_split = this.workspace.can_split_on_drop(pane_id, None);
                        this.update_drop_target(
                            pane_id,
                            event.bounds,
                            event.event.position,
                            can_split,
                            cx,
                        );
                    }
                }),
            )
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, _, cx| {
                this.drop_tab_on_pane(dragged, pane_id, cx);
            }))
            .on_drop(
                cx.listener(move |this, dragged: &DraggedEntry, window, cx| {
                    this.drop_entry_on_pane(dragged, pane_id, window, cx);
                }),
            )
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.drop_external_paths_on_pane(paths, pane_id, window, cx);
            }))
            .child(content)
            .when(marks.focused, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .h(px(2.))
                        .bg(theme.accent),
                )
            })
            .when(marks.destination, |this| {
                this.child(Self::render_destination_badge(pane_id, cx))
            })
            .when_some(zone, |this, zone| {
                this.child(render_drop_zone(zone, theme.drop_zone))
            })
    }

    /// The anchor over the top left corner of the destination, when it has
    /// no tab bar. Clicking it stops the pane being the destination.
    fn render_destination_badge(pane_id: PaneId, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        div()
            .id(ElementId::Name(
                format!("destination-badge-{pane_id:?}").into(),
            ))
            .absolute()
            .top(px(6.))
            .left(px(6.))
            .flex()
            .items_center()
            .justify_center()
            .size(px(26.))
            .rounded_sm()
            .border_1()
            .border_color(theme.border)
            .bg(theme.tab_bar)
            .hover(move |style| style.bg(theme.element_hover))
            // Keep presses on it from also panning a viewer under it.
            .occlude()
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.toggle_destination_of(pane_id, cx);
            }))
            .child(anchor_icon(theme.accent))
    }

    /// The title bar over the panes when they have no tab bars: the name and
    /// the folder of the active tab, and the window buttons when the app
    /// draws the window frame. It moves the window as the tab bars do, and
    /// right-clicking it opens the menu of the application.
    fn render_title_strip(
        &self,
        vertical_tabs: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx);
        let tiling = window_frame::client_tiling(window);
        // The vertical tabs take the top left corner when they are shown.
        let round_top_left =
            !vertical_tabs && tiling.is_some_and(|tiling| !tiling.top && !tiling.left);
        let round_top_right = tiling.is_some_and(|tiling| !tiling.top && !tiling.right);
        let (name, folder) = match self.active_tab() {
            Some(tab) => (
                tab_name(tab),
                tab.content().folder().map(platform::display_path),
            ),
            None => (APP_NAME.to_owned(), None),
        };
        let title = div()
            .id("title-strip")
            .flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .items_center()
            .gap_2()
            .pl_3()
            .pr(MIN_DRAG_WIDTH)
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.show_app_menu(event.position, window, cx);
                }),
            )
            // The folder gives way first, then the name, down to half of the
            // title.
            .child(
                div()
                    .flex_shrink_0()
                    .max_w(relative(0.5))
                    .truncate()
                    .text_color(theme.text_strong)
                    .child(name),
            )
            .children(folder.map(|folder| {
                div()
                    .min_w_0()
                    .truncate()
                    .text_color(theme.text_muted)
                    .child(folder)
            }));
        let title = if tiling.is_some() {
            Self::moves_window(title, window, cx)
        } else {
            title
        };
        div()
            .flex()
            .flex_shrink_0()
            .w_full()
            .h(TAB_BAR_HEIGHT)
            .bg(theme.tab_bar)
            .text_sm()
            .when(round_top_left, |this| this.rounded_tl(ROUNDING))
            .when(round_top_right, |this| this.rounded_tr(ROUNDING))
            .child(title)
            .when(tiling.is_some(), |this| {
                this.child(window_frame::window_controls(window, round_top_right, cx))
            })
            .into_any_element()
    }

    /// `marked` is the active tab of the focused pane, when the focus is worth
    /// showing.
    fn render_tab_bar(
        pane_id: PaneId,
        tabs: &[Tab],
        state: TabBarState,
        title_bar: Option<TitleBarPart>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let tab_count = tabs.len();
        let round_top_left = title_bar.is_some_and(|part| part.round_top_left);
        let round_top_right = title_bar.is_some_and(|part| part.round_top_right);
        let tabs = div()
            .id(ElementId::Name(format!("tabs-{pane_id:?}").into()))
            .flex()
            .min_w_0()
            .h_full()
            .overflow_x_scroll()
            .children(tabs.iter().enumerate().map(|(index, tab)| {
                let look = TabLook {
                    active: state.active == Some(tab.id()),
                    marked: state.marked == Some(tab.id()),
                    round_top_left: index == 0 && round_top_left && !state.destination,
                };
                Self::render_tab(pane_id, index, tab, look, cx)
            }));
        div()
            .flex()
            .flex_shrink_0()
            .w_full()
            .h(TAB_BAR_HEIGHT)
            .bg(theme(cx).tab_bar)
            .text_sm()
            .when(round_top_left, |this| this.rounded_tl(ROUNDING))
            .when(round_top_right, |this| this.rounded_tr(ROUNDING))
            .when(state.destination, |this| {
                this.child(Self::render_destination_mark(pane_id, round_top_left, cx))
            })
            .child(tabs)
            .child(Self::render_rest_of_tab_bar(
                pane_id,
                tab_count,
                title_bar.is_some(),
                window,
                cx,
            ))
            .when(title_bar.is_some_and(|part| part.controls), |this| {
                this.child(window_frame::window_controls(window, round_top_right, cx))
            })
    }

    /// The anchor at the left end of the tab bar of the destination, which
    /// stops the pane being the destination when clicked.
    fn render_destination_mark(
        pane_id: PaneId,
        round_top_left: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = theme(cx);
        div()
            .id(ElementId::Name(format!("destination-{pane_id:?}").into()))
            .flex()
            .flex_shrink_0()
            .items_center()
            .justify_center()
            .w(DESTINATION_MARK_WIDTH)
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .when(round_top_left, |this| this.rounded_tl(ROUNDING))
            .hover(move |style| style.bg(theme.element_hover))
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.toggle_destination_of(pane_id, cx);
            }))
            .child(anchor_icon(theme.accent))
    }

    fn render_tab(
        pane_id: PaneId,
        index: usize,
        tab: &Tab,
        look: TabLook,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab_id = tab.id();
        let label = SharedString::from(tab_name(tab));
        let theme = theme(cx);
        let element = div()
            .id(("tab", index))
            .when(look.round_top_left, |this| this.rounded_tl(ROUNDING))
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .max_w(px(240.))
            .h_full()
            .pl_3()
            .pr_1()
            .border_r_1()
            .border_color(theme.border)
            .bg(if look.active {
                theme.background
            } else {
                theme.tab_bar
            })
            .text_color(if look.active {
                theme.text_strong
            } else {
                theme.text_muted
            })
            .relative()
            .when(look.marked, |this| {
                this.child(
                    div()
                        .absolute()
                        .top_0()
                        .left_0()
                        .w_full()
                        .h(px(2.))
                        .bg(theme.accent),
                )
            });
        Self::tab_behavior(element, pane_id, index, tab, label.clone(), cx)
            .child(div().min_w_0().truncate().child(label))
            .child(
                div()
                    .id("close")
                    .flex_shrink_0()
                    .px_1()
                    .rounded_sm()
                    .hover(move |style| style.bg(theme.element_hover))
                    .child("×")
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        cx.stop_propagation();
                        this.close_tab(pane_id, tab_id, cx);
                    })),
            )
            .into_any_element()
    }

    /// Makes `element` act as the tab at `index` of `pane_id`, wherever it is
    /// shown. Clicking it activates the tab, and dragging it moves the tab.
    /// A tab, entry, or external drop dropped on it goes where the tab is, in
    /// any pane. Right-clicking it opens the menu of the tab, and
    /// middle-clicking it closes the tab.
    fn tab_behavior(
        element: Stateful<Div>,
        pane_id: PaneId,
        index: usize,
        tab: &Tab,
        label: SharedString,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let tab_id = tab.id();
        let external_path = tab
            .content()
            .path_and_is_dir()
            .map(|(path, is_dir)| (path.to_path_buf(), is_dir));
        let drop_target = theme(cx).drop_target;
        element
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                this.activate_tab(pane_id, tab_id, cx);
            }))
            // Dragging a tab moves it; dropping it (or an entry or external
            // paths) on a tab puts it where that tab is, in any pane.
            .on_drag(
                DraggedTab {
                    tab_id,
                    label,
                    external_path,
                },
                |dragged, _, _, cx| {
                    cx.new(|_| DragPreview {
                        label: Some(dragged.label.clone()),
                    })
                },
            )
            .external_drag_payload(|dragged: &DraggedTab, _, _| {
                let (path, is_dir) = dragged.external_path.as_ref()?;
                file_actions::external_drag_payload(path, *is_dir)
            })
            .drag_over::<DraggedTab>(move |style, _, _, _| style.bg(drop_target))
            .drag_over::<DraggedEntry>(move |style, _, _, _| style.bg(drop_target))
            .drag_over::<ExternalPaths>(move |style, paths, _, _| {
                if accepts_external_drop(paths) {
                    style.bg(drop_target)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, _, cx| {
                this.move_tab(dragged, pane_id, index, cx);
            }))
            .on_drop(
                cx.listener(move |this, dragged: &DraggedEntry, window, cx| {
                    this.open_entry_at(dragged, pane_id, index, window, cx);
                }),
            )
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.open_external_paths_at(paths, pane_id, index, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(move |this, event: &MouseDownEvent, window, cx| {
                    // Not the menu of the application, which the list of the
                    // vertical tabs opens.
                    cx.stop_propagation();
                    this.show_tab_menu(pane_id, tab_id, event.position, window, cx);
                }),
            )
            .on_mouse_up(
                MouseButton::Middle,
                cx.listener(move |this, _: &MouseUpEvent, _, cx| {
                    this.close_tab(pane_id, tab_id, cx);
                }),
            )
    }

    /// Makes `element` part of the title bar: dragging it moves the window,
    /// and double-clicking it maximizes the window.
    fn moves_window(
        element: Stateful<Div>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let controls = window.window_controls();
        element
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, _, _| this.move_pending = true),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, _| this.move_pending = false),
            )
            .on_mouse_down_out(cx.listener(|this, _: &MouseDownEvent, _, _| {
                this.move_pending = false;
            }))
            .on_mouse_move(cx.listener(|this, _: &MouseMoveEvent, window, _| {
                if this.move_pending {
                    this.move_pending = false;
                    window.start_window_move();
                }
            }))
            .when(controls.maximize, |this| {
                this.on_click(|event, window, _| {
                    if event.click_count() == 2 {
                        window.zoom_window();
                    }
                })
            })
    }

    /// The part of a tab bar right of the tabs. A tab dropped on it moves to
    /// the end, and right-clicking it opens the menu of the application. At
    /// the top of the window, it works as a title bar when `moves_window` is
    /// set.
    fn render_rest_of_tab_bar(
        pane_id: PaneId,
        tab_count: usize,
        moves_window: bool,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = theme(cx);
        let rest = div()
            .id(ElementId::Name(format!("tab-bar-rest-{pane_id:?}").into()))
            .flex_1()
            .h_full()
            .drag_over::<DraggedTab>(move |style, _, _, _| style.bg(theme.drop_target))
            .drag_over::<DraggedEntry>(move |style, _, _, _| style.bg(theme.drop_target))
            .drag_over::<ExternalPaths>(move |style, paths, _, _| {
                if accepts_external_drop(paths) {
                    style.bg(theme.drop_target)
                } else {
                    style
                }
            })
            .on_drop(cx.listener(move |this, dragged: &DraggedTab, _, cx| {
                this.move_tab(dragged, pane_id, tab_count, cx);
            }))
            .on_drop(
                cx.listener(move |this, dragged: &DraggedEntry, window, cx| {
                    this.open_entry_at(dragged, pane_id, tab_count, window, cx);
                }),
            )
            .on_drop(cx.listener(move |this, paths: &ExternalPaths, window, cx| {
                this.open_external_paths_at(paths, pane_id, tab_count, window, cx);
            }))
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, event: &MouseDownEvent, window, cx| {
                    this.show_app_menu(event.position, window, cx);
                }),
            );
        if !moves_window {
            return rest.into_any_element();
        }
        Self::moves_window(rest.flex_shrink_0().min_w(MIN_DRAG_WIDTH), window, cx)
            .into_any_element()
    }
}

/// The part of a pane that a drop in `zone` would take: all of it, or the half
/// on that side.
/// The anchor that marks the destination of new tabs, drawn in `color`.
pub(crate) fn anchor_icon(color: Rgba) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, (), window, _| window_frame::paint_lines(ANCHOR_LINES, color, bounds, window),
    )
    .flex_shrink_0()
    .size(px(12.))
}

/// The part of a pane that a dragged tab or image would take, shown over it
/// in `color`.
fn render_drop_zone(zone: DropZone, color: Rgba) -> impl IntoElement {
    let overlay = div().absolute().bg(color);
    match zone {
        DropZone::Center => overlay.inset_0(),
        DropZone::Edge(Side::Left) => overlay.top_0().left_0().h_full().w_1_2(),
        DropZone::Edge(Side::Right) => overlay.top_0().right_0().h_full().w_1_2(),
        DropZone::Edge(Side::Up) => overlay.top_0().left_0().w_full().h_1_2(),
        DropZone::Edge(Side::Down) => overlay.bottom_0().left_0().w_full().h_1_2(),
    }
}

/// Whether the file or folder a tab shows is still there.
fn tab_exists(content: &TabContent) -> bool {
    match content {
        TabContent::Viewer { path } => path.is_file(),
        TabContent::Explorer { dir } => dir.is_dir(),
        TabContent::Settings => true,
    }
}

/// The label of a tab: the file or folder name of what it shows.
fn tab_name(tab: &Tab) -> String {
    let path = match tab.content() {
        TabContent::Viewer { path } => path,
        TabContent::Explorer { dir } => dir,
        TabContent::Settings => return "Settings".to_owned(),
    };
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

pub(super) fn accepts_external_drop(paths: &ExternalPaths) -> bool {
    paths
        .paths()
        .iter()
        .any(|path| TabContent::accepts_drop_path(path))
}

impl Render for WorkspaceView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.update_title(window);
        self.update_visibility(cx);
        self.save_session();
        // A drag that ended outside every pane leaves nothing to show.
        if !cx.has_active_drag() {
            self.drop_target = None;
            self.external_drop_accepted = None;
        }
        let vertical_tabs = self.vertical_tabs(cx);
        let vertical_shown = vertical_tabs != VerticalTabs::Off;
        // Without tab bars, a title bar over the panes takes their part.
        let horizontal_tabs = self.horizontal_tabs(cx);
        let title_bar = if horizontal_tabs {
            self.title_bar_parts(vertical_shown, window)
        } else {
            HashMap::new()
        };
        let title_strip =
            (!horizontal_tabs).then(|| self.render_title_strip(vertical_shown, window, cx));
        let vertical_tabs =
            vertical_shown.then(|| self.render_vertical_tabs(vertical_tabs, window, cx));
        let content = div()
            .size_full()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::open))
            .on_action(cx.listener(Self::new_tab))
            .on_action(cx.listener(Self::toggle_destination))
            .on_action(cx.listener(Self::close_active_tab))
            .on_action(cx.listener(Self::clone_active_tab))
            .on_action(cx.listener(Self::activate_next_tab))
            .on_action(cx.listener(Self::activate_previous_tab))
            .on_action(cx.listener(Self::reset_view))
            .on_action(cx.listener(Self::toggle_playback))
            .on_action(cx.listener(Self::decrease_playback_speed))
            .on_action(cx.listener(Self::increase_playback_speed))
            .on_action(cx.listener(Self::reset_playback_speed))
            .on_action(cx.listener(Self::seek_backward))
            .on_action(cx.listener(Self::seek_forward))
            .on_action(cx.listener(Self::step_frame_forward))
            .on_action(cx.listener(Self::toggle_mute))
            .on_action(cx.listener(Self::volume_up))
            .on_action(cx.listener(Self::volume_down))
            .on_action(cx.listener(Self::previous_image))
            .on_action(cx.listener(Self::next_image))
            .on_action(cx.listener(Self::go_back))
            .on_action(cx.listener(Self::go_forward))
            .on_action(cx.listener(Self::go_up))
            .on_action(cx.listener(Self::split_right))
            .on_action(cx.listener(Self::split_down))
            .on_action(cx.listener(Self::focus_pane_left))
            .on_action(cx.listener(Self::focus_pane_right))
            .on_action(cx.listener(Self::focus_pane_up))
            .on_action(cx.listener(Self::focus_pane_down))
            .on_action(cx.listener(Self::swap_pane_left))
            .on_action(cx.listener(Self::swap_pane_right))
            .on_action(cx.listener(Self::swap_pane_up))
            .on_action(cx.listener(Self::swap_pane_down))
            .on_action(cx.listener(Self::layout_single))
            .on_action(cx.listener(Self::layout_two_columns))
            .on_action(cx.listener(Self::layout_three_columns))
            .on_action(cx.listener(Self::layout_grid))
            .on_action(cx.listener(Self::layout_explorer_and_viewer))
            .on_action(cx.listener(Self::reopen_closed_tab))
            .on_action(cx.listener(Self::open_settings))
            .on_action(cx.listener(Self::toggle_vertical_tabs))
            .on_action(cx.listener(Self::toggle_horizontal_tabs))
            .flex()
            .flex_col()
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .children(vertical_tabs)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .children(title_strip)
                            .child(div().flex_1().min_h_0().child(self.render_layout(
                                self.workspace.layout(),
                                &[],
                                &title_bar,
                                window,
                                cx,
                            ))),
                    ),
            )
            .children(self.render_settings_errors(cx))
            .child(self.context_menu.clone());
        window_frame::window_frame(content, window, cx)
    }
}

impl WorkspaceView {
    /// A bar at the bottom that tells about mistakes in the settings file,
    /// until they are fixed.
    fn render_settings_errors(&self, cx: &mut Context<Self>) -> Option<impl IntoElement> {
        let errors = self.settings.read(cx).errors();
        let first = errors.first()?;
        let more = match errors.len() {
            1 => String::new(),
            count => format!(" ({} more)", count - 1),
        };
        Some(
            div()
                .flex_shrink_0()
                .px_3()
                .py_1()
                .text_sm()
                .bg(theme(cx).error_background)
                .text_color(theme(cx).error_text)
                .child(format!(
                    "Settings: {first}{more} Ctrl+, shows the settings."
                )),
        )
    }
}

/// Closes the menu of `window` when a key other than a modifier is pressed
/// there, before the key reaches an action. Otherwise the key could move to
/// another image or folder, and leave a menu that acts on the one before.
/// Escape only closes the menu; other keys do what they do as well.
fn close_menu_on_key(
    context_menu: &Entity<ContextMenu>,
    window: &Window,
    cx: &mut gpui::App,
) -> Subscription {
    let context_menu = context_menu.downgrade();
    let window_handle = window.window_handle();
    cx.intercept_keystrokes(move |event, window, cx| {
        let key = event.keystroke.key.as_str();
        // A modifier pressed and released alone comes as a keystroke too.
        let modifier_only = matches!(key, "shift" | "control" | "alt" | "platform" | "function");
        if window.window_handle() != window_handle || modifier_only {
            return;
        }
        let closed = context_menu
            .update(cx, ContextMenu::dismiss)
            .unwrap_or_default();
        if closed && key == "escape" {
            cx.stop_propagation();
        }
    })
}

/// The working directory, or else the home directory.
pub fn default_dir() -> Option<PathBuf> {
    std::env::current_dir().ok().or_else(std::env::home_dir)
}
