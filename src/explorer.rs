use std::{
    ops::Range,
    path::{Path, PathBuf},
};

use deltaflens_core::{
    Entry, EntryKind, History, Sort, SortKey, SortOrder, TabContent, list_entries, sort_entries,
};
use gpui::{
    AnyElement, App, Bounds, ClickEvent, Context, Entity, EventEmitter, MouseButton,
    MouseDownEvent, NavigationDirection, ObjectFit, Pixels, Point, Rgba, ScrollStrategy,
    SharedString, Task, UniformListScrollHandle, Window, canvas, container_query, div, img,
    prelude::*, px, size, uniform_list,
};

use crate::{
    file_actions,
    menu::{ContextMenu, Menu},
    settings::SettingsStore,
    theme::{Theme, theme},
    thumbnails::{ThumbnailKey, Thumbnails},
    viewer::paint_play_icon,
    workspace_view::{GoBack, GoForward, GoUp, NewTab, anchor_icon},
};

/// How much wider and taller a grid cell, including its padding and the name
/// of the entry, is than its icon.
const CELL_EXTRA_WIDTH: f32 = 24.;
const CELL_EXTRA_HEIGHT: f32 = 40.;
/// The space between the grid and the edges of the explorer.
const GRID_PADDING: f32 = 8.;
/// How much of the side of an icon the placeholder of a thumbnail takes.
const PLACEHOLDER_SCALE: f32 = 0.75;
/// The diameter of the play button centered over a video thumbnail, as a
/// fraction of the shorter side of the thumbnail, clamped between the smallest
/// and largest sizes.
const VIDEO_BADGE_SCALE: f32 = 0.36;
const VIDEO_BADGE_DIAMETER: (f32, f32) = (22., 44.);

/// The text shown for a folder with nothing to show.
const EMPTY_FOLDER: &str = if cfg!(feature = "video") {
    "No folders, images or videos"
} else {
    "No folders or images"
};

/// A folder, image, or video being dragged from the explorer, to open it in
/// a pane.
pub struct DraggedEntry {
    pub path: PathBuf,
    pub is_folder: bool,
}

impl DraggedEntry {
    /// The tab content that dropping this entry opens.
    #[must_use]
    pub fn tab_content(&self) -> TabContent {
        if self.is_folder {
            TabContent::Explorer {
                dir: self.path.clone(),
            }
        } else {
            TabContent::Viewer {
                path: self.path.clone(),
            }
        }
    }
}

/// The name of the dragged folder, image, or video, following the mouse.
struct DraggedEntryPreview {
    name: SharedString,
}

impl Render for DraggedEntryPreview {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        div()
            .px_3()
            .py_1()
            .rounded_sm()
            .bg(theme.element)
            .text_sm()
            .text_color(theme.text_strong)
            .child(self.name.clone())
    }
}

pub enum ExplorerEvent {
    /// The explorer moved to another folder.
    Navigated(PathBuf),
    /// An image or a video was double-clicked.
    OpenImage(PathBuf),
    /// The mark of the destination of new tabs was clicked.
    DestinationMarkClicked,
}

/// Shows the folders, images and videos of a folder as a grid, like a file
/// manager.
pub struct Explorer {
    history: History,
    sort: Sort,
    /// The entries of the current folder, sorted by `sort`. Empty while the
    /// folder is loading.
    entries: Vec<Entry>,
    error: Option<SharedString>,
    /// Dropping it cancels the load, so that only the latest folder is shown.
    load_task: Option<Task<()>>,
    scroll_handle: UniformListScrollHandle,
    thumbnails: Entity<Thumbnails>,
    settings: Entity<SettingsStore>,
    /// Whether hidden entries are listed, as last read from the settings.
    show_hidden: bool,
    context_menu: Entity<ContextMenu>,
    /// The error of the last action from the context menu.
    notice: Option<SharedString>,
    /// Whether the toolbar shows the mark of the destination of new tabs,
    /// for a pane without a tab bar to show it.
    destination_mark: bool,
}

impl EventEmitter<ExplorerEvent> for Explorer {}

impl Explorer {
    pub fn new(
        dir: PathBuf,
        thumbnails: Entity<Thumbnails>,
        settings: Entity<SettingsStore>,
        context_menu: Entity<ContextMenu>,
        cx: &mut Context<Self>,
    ) -> Self {
        // Redraw when a thumbnail is ready.
        cx.observe(&thumbnails, |_, _, cx| cx.notify()).detach();
        cx.observe(&settings, |this, settings, cx| {
            let show_hidden = settings.read(cx).settings().show_hidden_files;
            if show_hidden != this.show_hidden {
                this.show_hidden = show_hidden;
                this.load(cx);
            }
            cx.notify();
        })
        .detach();
        let show_hidden = settings.read(cx).settings().show_hidden_files;
        let mut this = Self {
            history: History::new(dir),
            sort: Sort::default(),
            entries: Vec::new(),
            error: None,
            load_task: None,
            scroll_handle: UniformListScrollHandle::new(),
            thumbnails,
            settings,
            show_hidden,
            context_menu,
            notice: None,
            destination_mark: false,
        };
        this.load(cx);
        this
    }

    pub fn dir(&self) -> &Path {
        self.history.current()
    }

    pub fn navigate(&mut self, dir: PathBuf, cx: &mut Context<Self>) {
        if dir != self.dir() {
            self.history.navigate(dir);
            self.on_navigated(cx);
        }
    }

    pub fn go_back(&mut self, cx: &mut Context<Self>) {
        if self.history.go_back() {
            self.on_navigated(cx);
        }
    }

    pub fn go_forward(&mut self, cx: &mut Context<Self>) {
        if self.history.go_forward() {
            self.on_navigated(cx);
        }
    }

    pub fn go_up(&mut self, cx: &mut Context<Self>) {
        if self.history.go_up() {
            self.on_navigated(cx);
        }
    }

    fn on_navigated(&mut self, cx: &mut Context<Self>) {
        self.notice = None;
        cx.emit(ExplorerEvent::Navigated(self.dir().to_owned()));
        let dir = self.dir().to_owned();
        self.thumbnails
            .update(cx, |thumbnails, _| thumbnails.keep_requests_in(&dir));
        self.scroll_handle.scroll_to_item(0, ScrollStrategy::Top);
        self.load(cx);
    }

    /// Lists and sorts the current folder in the background.
    fn load(&mut self, cx: &mut Context<Self>) {
        self.entries.clear();
        self.error = None;
        let dir = self.dir().to_owned();
        let sort = self.sort;
        let show_hidden = self.show_hidden;
        self.load_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_spawn(async move {
                    let mut entries = list_entries(&dir, show_hidden)?;
                    sort_entries(&mut entries, sort);
                    eyre::Ok(entries)
                })
                .await;
            // Fails only if the explorer is gone.
            let _ = this.update(cx, |this, cx| {
                this.load_task = None;
                match result {
                    Ok(mut entries) => {
                        // The sort may have changed while loading.
                        if this.sort != sort {
                            sort_entries(&mut entries, this.sort);
                        }
                        this.entries = entries;
                    }
                    Err(error) => this.error = Some(format!("{error:#}").into()),
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn set_sort(&mut self, sort: Sort, cx: &mut Context<Self>) {
        if sort != self.sort {
            self.sort = sort;
            sort_entries(&mut self.entries, sort);
            cx.notify();
        }
    }

    fn open_entry(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.entries.get(index) else {
            return;
        };
        match entry.kind {
            EntryKind::Folder => self.navigate(entry.path.clone(), cx),
            EntryKind::Image | EntryKind::Video => {
                cx.emit(ExplorerEvent::OpenImage(entry.path.clone()));
            }
        }
    }

    /// The size of the square that holds the icon of an entry, in logical
    /// pixels.
    fn icon_size(&self, cx: &App) -> f32 {
        // Thumbnail sizes are small, so f32 holds them exactly.
        #[expect(clippy::cast_precision_loss)]
        let size = self.settings.read(cx).settings().thumbnail_size as f32;
        size
    }

    /// The command that opens entries with another application.
    fn open_command(&self, cx: &App) -> String {
        self.settings.read(cx).settings().open_command.clone()
    }

    /// Opens `path` with the command of the settings, without waiting for it
    /// to exit.
    fn open_externally(&mut self, path: &Path, cx: &mut Context<Self>) {
        let result = file_actions::open_externally(path, &self.open_command(cx));
        self.notice = file_actions::notice(result);
        cx.notify();
    }

    /// Copies the image to the clipboard in the background.
    fn copy_image(path: &Path, cx: &mut Context<Self>) {
        let task = file_actions::copy_image(path, cx);
        cx.spawn(async move |this, cx| {
            let result = task.await;
            // Fails only if the explorer is gone.
            let _ = this.update(cx, |this, cx| {
                this.notice = file_actions::notice(result);
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens the menu of an entry at `position`.
    fn show_entry_menu(
        &self,
        path: &Path,
        kind: EntryKind,
        position: Point<Pixels>,
        cx: &mut Context<Self>,
    ) {
        let this = cx.entity().downgrade();
        let menu = Menu::new(position)
            .item(file_actions::open_with_label(&self.open_command(cx)), {
                let this = this.clone();
                let path = path.to_owned();
                move |_, cx| {
                    let _ = this.update(cx, |this, cx| this.open_externally(&path, cx));
                }
            })
            .when(kind == EntryKind::Image, |menu| {
                let path = path.to_owned();
                menu.item("Copy image", move |_, cx| {
                    let _ = this.update(cx, |_, cx| Self::copy_image(&path, cx));
                })
            })
            .item("Copy path", {
                let path = path.to_owned();
                move |_, cx| file_actions::copy_path(&path, cx)
            });
        self.context_menu
            .update(cx, |context_menu, cx| context_menu.show(menu, cx));
    }

    /// Opens the menu of the folder at `position`, from the part of the grid
    /// without entries. Its actions apply to the active tab of the focused
    /// pane, which pressing the pane made this one.
    fn show_folder_menu(&self, position: Point<Pixels>, window: &Window, cx: &mut Context<Self>) {
        let menu = Menu::new(position)
            .action("Back", GoBack, self.history.can_go_back(), window)
            .action("Forward", GoForward, self.history.can_go_forward(), window)
            .action("Up", GoUp, self.dir().parent().is_some(), window)
            .separator()
            .action("New tab", NewTab, true, window);
        self.context_menu
            .update(cx, |context_menu, cx| context_menu.show(menu, cx));
    }

    /// Shows or hides the mark of the destination in the toolbar. Set before
    /// the explorer is drawn, so it needs no redraw of its own.
    pub fn set_destination_mark(&mut self, shown: bool) {
        self.destination_mark = shown;
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = theme(cx);
        let hover = theme.element;
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .h(px(36.))
            .px_2()
            .bg(theme.toolbar)
            .border_b_1()
            .border_color(theme.border)
            // Clicking the mark stops the pane being the destination.
            .when(self.destination_mark, |this| {
                this.child(
                    div()
                        .id("destination")
                        .flex()
                        .flex_shrink_0()
                        .items_center()
                        .justify_center()
                        .size(px(26.))
                        .rounded_sm()
                        .hover(move |style| style.bg(hover))
                        .on_click(cx.listener(|_, _: &ClickEvent, _, cx| {
                            cx.emit(ExplorerEvent::DestinationMarkClicked);
                        }))
                        .child(anchor_icon(theme.accent)),
                )
                .child(
                    div()
                        .flex_shrink_0()
                        .w(px(1.))
                        .h(px(16.))
                        .mx_1()
                        .bg(theme.border),
                )
            })
            .child(nav_button(
                "back",
                "←",
                self.history.can_go_back(),
                cx.listener(|this, _: &ClickEvent, _, cx| this.go_back(cx)),
                &theme,
            ))
            .child(nav_button(
                "forward",
                "→",
                self.history.can_go_forward(),
                cx.listener(|this, _: &ClickEvent, _, cx| this.go_forward(cx)),
                &theme,
            ))
            .child(nav_button(
                "up",
                "↑",
                self.dir().parent().is_some(),
                cx.listener(|this, _: &ClickEvent, _, cx| this.go_up(cx)),
                &theme,
            ))
            .child(self.render_path_bar(cx))
            .child(self.render_sort_buttons(cx))
    }

    /// Each folder from the root to the current one, as a button that moves
    /// there.
    fn render_path_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let mut ancestors: Vec<&Path> = self.dir().ancestors().collect();
        ancestors.reverse();
        let last = ancestors.len().saturating_sub(1);
        let theme = theme(cx);
        div()
            .id("path-bar")
            .flex()
            .flex_1()
            .min_w_0()
            .items_center()
            .ml_2()
            .overflow_x_scroll()
            .text_sm()
            .children(ancestors.into_iter().enumerate().map(|(index, dir)| {
                let name = dir.file_name().map_or_else(
                    || dir.to_string_lossy().into_owned(),
                    |name| name.to_string_lossy().into_owned(),
                );
                let label = SharedString::from(name);
                let target = dir.to_path_buf();
                let dragged = DraggedEntry {
                    path: target.clone(),
                    is_folder: true,
                };
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .when(index > 0, |this| {
                        this.child(div().px_0p5().text_color(theme.text_disabled).child("›"))
                    })
                    .child(
                        div()
                            .id(("path", index))
                            .px_1p5()
                            .py_0p5()
                            .rounded_sm()
                            .text_color(if index == last {
                                theme.text_strong
                            } else {
                                theme.text_muted
                            })
                            .hover(move |style| style.bg(theme.element))
                            .child(label.clone())
                            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                                this.navigate(target.clone(), cx);
                            }))
                            .on_drag(dragged, move |_, _, _, cx| {
                                let name = label.clone();
                                cx.new(|_| DraggedEntryPreview { name })
                            })
                            .external_drag_payload(|dragged: &DraggedEntry, _, _| {
                                file_actions::external_drag_payload(
                                    &dragged.path,
                                    dragged.is_folder,
                                )
                            }),
                    )
            }))
    }

    /// Chooses the sort key, and toggles the order.
    fn render_sort_buttons(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let sort = self.sort;
        let theme = theme(cx);
        let key_button = |key: SortKey, label: &'static str, cx: &mut Context<Self>| {
            toolbar_button(label, sort.key == key, &theme)
                .id(label)
                .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                    this.set_sort(Sort { key, ..sort }, cx);
                }))
        };
        let (order_label, reversed) = match sort.order {
            SortOrder::Ascending => ("↑ Ascending", SortOrder::Descending),
            SortOrder::Descending => ("↓ Descending", SortOrder::Ascending),
        };
        div()
            .flex()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .ml_2()
            .text_sm()
            .child(key_button(SortKey::Name, "Name", cx))
            .child(key_button(SortKey::Modified, "Modified", cx))
            .child(
                toolbar_button(order_label, false, &theme)
                    .id("order")
                    .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
                        this.set_sort(
                            Sort {
                                order: reversed,
                                ..sort
                            },
                            cx,
                        );
                    })),
            )
    }

    fn render_grid(&self, cx: &mut Context<Self>) -> AnyElement {
        let message = if let Some(error) = &self.error {
            Some(error.clone())
        } else if self.load_task.is_some() {
            None
        } else if self.entries.is_empty() {
            Some(EMPTY_FOLDER.into())
        } else {
            return self.render_entries(cx);
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .p_4()
            .text_color(theme(cx).text_placeholder)
            .children(message)
            .into_any_element()
    }

    /// Lays the entries out in rows that fill the width, and renders only the
    /// visible rows.
    fn render_entries(&self, cx: &mut Context<Self>) -> AnyElement {
        let explorer = cx.entity();
        let count = self.entries.len();
        let scroll_handle = self.scroll_handle.clone();
        let cell_width = self.icon_size(cx) + CELL_EXTRA_WIDTH;
        container_query(move |size, _, _| {
            let columns = column_count(size.width, cell_width);
            uniform_list(
                "entries",
                count.div_ceil(columns),
                move |rows, window, cx| {
                    explorer.update(cx, |this, cx| this.render_rows(rows, columns, window, cx))
                },
            )
            .track_scroll(&scroll_handle)
            .size_full()
            .py(px(GRID_PADDING))
        })
        .into_any_element()
    }

    fn render_rows(
        &self,
        rows: Range<usize>,
        columns: usize,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<impl IntoElement + use<>> {
        let icon_size = self.icon_size(cx);
        let scale_factor = window.scale_factor();
        // Truncation is intended; the value is small and positive.
        #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let thumbnail_size = (icon_size * scale_factor).round() as u32;
        rows.map(|row| {
            let start = row * columns;
            let end = (start + columns).min(self.entries.len());
            div().flex().px(px(GRID_PADDING)).children(
                (start..end).map(|index| {
                    self.render_cell(index, icon_size, scale_factor, thumbnail_size, cx)
                }),
            )
        })
        .collect()
    }

    fn render_cell(
        &self,
        index: usize,
        icon_size: f32,
        scale_factor: f32,
        thumbnail_size: u32,
        cx: &mut Context<Self>,
    ) -> impl IntoElement + use<> {
        let entry = &self.entries[index];
        let name = entry
            .path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let name_for_preview = name.clone();
        let theme = theme(cx);
        let icon = match entry.kind {
            EntryKind::Folder => {
                let choice = self.settings.read(cx).settings().folder_icon;
                match crate::folder_icon::folder_icon_image(choice, icon_size, scale_factor, cx) {
                    Some(image) => img(image)
                        .flex_shrink_0()
                        .size(px(icon_size))
                        .object_fit(ObjectFit::Contain)
                        .into_any_element(),
                    None => folder_icon(icon_size, theme.folder, true).into_any_element(),
                }
            }
            EntryKind::Image => self
                .render_thumbnail(entry, icon_size, thumbnail_size, &theme, cx)
                .0
                .into_any_element(),
            EntryKind::Video => {
                let (thumbnail, shown) =
                    self.render_thumbnail(entry, icon_size, thumbnail_size, &theme, cx);
                div()
                    .relative()
                    .flex_shrink_0()
                    .w(px(shown.0))
                    .h(px(shown.1))
                    .child(thumbnail)
                    .child(video_badge(shown, &theme))
                    .into_any_element()
            }
        };
        div()
            .id(("entry", index))
            .flex()
            .flex_col()
            .flex_shrink_0()
            .items_center()
            .gap_1()
            .w(px(icon_size + CELL_EXTRA_WIDTH))
            .h(px(icon_size + CELL_EXTRA_HEIGHT))
            .p_1()
            .rounded_md()
            .hover(move |style| style.bg(theme.element))
            .child(
                div()
                    .flex()
                    .flex_shrink_0()
                    .items_center()
                    .justify_center()
                    .size(px(icon_size))
                    .child(icon),
            )
            .child(
                div()
                    .w_full()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis_middle()
                    .text_center()
                    .text_sm()
                    .text_color(theme.text)
                    .child(name),
            )
            // A double click opens the entry. A single click does nothing
            // until entries can be selected.
            .on_click(cx.listener(move |this, event: &ClickEvent, _, cx| {
                if event.click_count() == 2 {
                    this.open_entry(index, cx);
                }
            }))
            .on_drag(
                DraggedEntry {
                    path: entry.path.clone(),
                    is_folder: entry.kind == EntryKind::Folder,
                },
                {
                    let name = SharedString::from(name_for_preview);
                    move |_, _, _, cx| {
                        let name = name.clone();
                        cx.new(|_| DraggedEntryPreview { name })
                    }
                },
            )
            .external_drag_payload(|dragged: &DraggedEntry, _, _| {
                file_actions::external_drag_payload(&dragged.path, dragged.is_folder)
            })
            .on_mouse_down(MouseButton::Right, {
                let path = entry.path.clone();
                let kind = entry.kind;
                cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                    // Not the menu of the folder, which the grid opens.
                    cx.stop_propagation();
                    this.show_entry_menu(&path, kind, event.position, cx);
                })
            })
    }

    /// The thumbnail of the image or video of `entry` in an icon of
    /// `icon_size`, or a placeholder until it is ready, with the width and
    /// height it is shown at.
    fn render_thumbnail(
        &self,
        entry: &Entry,
        icon_size: f32,
        thumbnail_size: u32,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> (AnyElement, (f32, f32)) {
        let key = ThumbnailKey {
            path: entry.path.clone(),
            modified: entry.modified,
            size: thumbnail_size,
        };
        let Some(image) = self
            .thumbnails
            .update(cx, |thumbnails, cx| thumbnails.get(&key, cx))
        else {
            let side = icon_size * PLACEHOLDER_SCALE;
            let label = (entry.kind != EntryKind::Video).then_some(entry.path.as_path());
            let placeholder = image_placeholder(label, side, theme).into_any_element();
            return (placeholder, (side, side));
        };
        // As `img` places it.
        let icon = Bounds::new(Point::default(), size(px(icon_size), px(icon_size)));
        let shown = ObjectFit::Contain.get_bounds(icon, image.size(0)).size;
        let thumbnail = img(image)
            .size_full()
            .object_fit(ObjectFit::Contain)
            .into_any_element();
        (thumbnail, (shown.width.into(), shown.height.into()))
    }
}

impl Render for Explorer {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Back),
                cx.listener(|this, _: &MouseDownEvent, _, cx| this.go_back(cx)),
            )
            .on_mouse_down(
                MouseButton::Navigate(NavigationDirection::Forward),
                cx.listener(|this, _: &MouseDownEvent, _, cx| this.go_forward(cx)),
            )
            .child(self.render_toolbar(cx))
            .when_some(self.notice.clone(), |this, notice| {
                this.child(file_actions::render_notice(notice, cx))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .on_mouse_down(
                        MouseButton::Right,
                        cx.listener(|this, event: &MouseDownEvent, window, cx| {
                            this.show_folder_menu(event.position, window, cx);
                        }),
                    )
                    .child(self.render_grid(cx)),
            )
    }
}

/// How many cells `cell_width` wide fit in a row of `width`, at least one.
fn column_count(width: Pixels, cell_width: f32) -> usize {
    let available = f32::from(width) - 2. * GRID_PADDING;
    // Truncation is intended; the value is small and non-negative.
    #[expect(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    let columns = (available / cell_width).floor().max(1.) as usize;
    columns
}

/// A text button in the toolbar, highlighted when `selected`.
fn toolbar_button(label: &'static str, selected: bool, theme: &Theme) -> gpui::Div {
    let hover = theme.element;
    div()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .bg(if selected {
            theme.element_hover
        } else {
            theme.toolbar
        })
        .text_color(if selected {
            theme.text_strong
        } else {
            theme.text_muted
        })
        .hover(move |style| style.bg(hover))
        .child(label)
}

fn nav_button(
    id: &'static str,
    label: &'static str,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut gpui::App) + 'static,
    theme: &Theme,
) -> impl IntoElement {
    let hover = theme.element;
    div()
        .id(id)
        .flex()
        .flex_shrink_0()
        .items_center()
        .justify_center()
        .size(px(26.))
        .rounded_sm()
        .text_color(if enabled {
            theme.text
        } else {
            theme.text_disabled
        })
        .when(enabled, |this| {
            this.hover(move |style| style.bg(hover)).on_click(on_click)
        })
        .child(label)
}

/// A folder drawn with plain shapes in `color`, so that no icon font is
/// needed, for an icon of `size`. Its corners are rounded when `rounded`,
/// which suits only large icons.
pub(crate) fn folder_icon(size: f32, color: Rgba, rounded: bool) -> impl IntoElement {
    // Drawn for 128 pixels.
    let scale = size / 128.;
    div()
        .flex()
        .flex_col()
        .w(px(104. * scale))
        .child(
            div()
                .w(px(40. * scale))
                .h(px(10. * scale))
                .when(rounded, Styled::rounded_t_md)
                .bg(color),
        )
        .child(
            div()
                .w_full()
                .h(px(74. * scale))
                .when(rounded, |this| this.rounded_md().rounded_tl_none())
                .bg(color),
        )
}

/// Stands in for the thumbnail until it is ready, or if the file cannot be
/// decoded: a frame of `size`, showing the extension of `path` when given.
fn image_placeholder(path: Option<&Path>, size: f32, theme: &Theme) -> impl IntoElement {
    let extension = path.map(|path| {
        path.extension()
            .unwrap_or_default()
            .to_string_lossy()
            .to_uppercase()
    });
    div()
        .flex()
        .items_center()
        .justify_center()
        .size(px(size))
        .rounded_md()
        .border_1()
        .border_color(theme.placeholder_border)
        .bg(theme.placeholder)
        .text_xs()
        .text_color(theme.text_muted)
        .children(extension)
}

/// Marks the thumbnail of a video, or its placeholder, of `shown` size: a
/// frosted play circle centered over the thumbnail.
fn video_badge(shown: (f32, f32), theme: &Theme) -> impl IntoElement {
    let (min, max) = VIDEO_BADGE_DIAMETER;
    // Even pixel sizes keep the circle, border, and centered icon crisp.
    let diameter = ((shown.0.min(shown.1) * VIDEO_BADGE_SCALE).clamp(min, max) / 2.).round() * 2.;
    let play_size = ((diameter * 0.46) / 2.).round() * 2.;
    let icon_color = theme.video_badge_icon;
    div()
        .absolute()
        .inset_0()
        .flex()
        .items_center()
        .justify_center()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size(px(diameter))
                .rounded_full()
                .bg(theme.video_badge)
                .border_1()
                .border_color(theme.video_badge_border)
                .shadow_md()
                .child(
                    canvas(
                        |_, _, _| {},
                        move |bounds, (), window, _| {
                            paint_play_icon(false, icon_color, bounds, window);
                        },
                    )
                    .flex_shrink_0()
                    .size(px(play_size)),
                ),
        )
}
