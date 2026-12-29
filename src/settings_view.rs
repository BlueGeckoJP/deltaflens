use deltaflens_core::{
    FolderIcon, IMAGE_CACHE_MIBS, Settings, THUMBNAIL_SIZES, ThemeChoice, VerticalTabs,
};
use gpui::{AnyElement, Context, Entity, SharedString, Window, div, prelude::*, px};

use crate::{
    settings::SettingsStore,
    text_input::{TextInput, TextInputEvent},
    theme::{Theme, theme},
};

/// How much one press of a button changes the size of thumbnails.
const THUMBNAIL_SIZE_STEP: u32 = 32;

/// The settings tab: shows the settings and changes them.
pub struct SettingsView {
    settings: Entity<SettingsStore>,
    open_command: Entity<TextInput>,
}

impl SettingsView {
    pub fn new(
        settings: Entity<SettingsStore>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let command: SharedString = settings.read(cx).settings().open_command.clone().into();
        let open_command = cx.new(|cx| TextInput::new(command, window, cx));
        // Entered, or left by moving elsewhere.
        cx.subscribe(&open_command, |this, _, event, cx| {
            let (TextInputEvent::Submitted(text) | TextInputEvent::Blurred(text)) = event;
            let text = text.trim().to_owned();
            if text.is_empty() {
                return;
            }
            this.settings.update(cx, |settings, cx| {
                settings.update(|s| s.open_command = text, cx);
            });
        })
        .detach();
        cx.observe_in(&settings, window, |this, settings, window, cx| {
            let command = settings.read(cx).settings().open_command.clone();
            this.open_command
                .update(cx, |input, cx| input.set_text(command.into(), window, cx));
            cx.notify();
        })
        .detach();
        Self {
            settings,
            open_command,
        }
    }

    fn change(&self, change: impl FnOnce(&mut Settings), cx: &mut Context<Self>) {
        self.settings
            .update(cx, |settings, cx| settings.update(change, cx));
    }

    /// The size of thumbnails, changed in steps of [`THUMBNAIL_SIZE_STEP`].
    /// Light, dark, or as the system is.
    fn render_theme(
        choice: ThemeChoice,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let option = |id: &'static str, label: &'static str, value: ThemeChoice| {
            button(
                id,
                label,
                true,
                choice == value,
                theme,
                cx.listener(move |this, _, _, cx| this.change(|s| s.theme = value, cx)),
            )
        };
        row(
            "Theme",
            div()
                .flex()
                .gap_2()
                .child(option("theme-system", "System", ThemeChoice::System))
                .child(option("theme-dark", "Dark", ThemeChoice::Dark))
                .child(option("theme-light", "Light", ThemeChoice::Light)),
        )
    }

    /// System icon theme or the built-in drawn folder icon.
    fn render_folder_icon(
        choice: FolderIcon,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let option = |id: &'static str, label: &'static str, value: FolderIcon| {
            button(
                id,
                label,
                true,
                choice == value,
                theme,
                cx.listener(move |this, _, _, cx| this.change(|s| s.folder_icon = value, cx)),
            )
        };
        row(
            "Folder icon",
            div()
                .flex()
                .gap_2()
                .child(option("folder-icon-system", "System", FolderIcon::System))
                .child(option(
                    "folder-icon-builtin",
                    "Built-in",
                    FolderIcon::Builtin,
                )),
        )
    }

    /// Hidden, as a rail, or in full.
    fn render_vertical_tabs(
        mode: VerticalTabs,
        theme: &Theme,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let option = |id: &'static str, label: &'static str, value: VerticalTabs| {
            button(
                id,
                label,
                true,
                mode == value,
                theme,
                cx.listener(move |this, _, _, cx| this.change(|s| s.vertical_tabs = value, cx)),
            )
        };
        row(
            "Vertical tabs",
            div()
                .flex()
                .gap_2()
                .child(option("vertical-tabs-off", "Off", VerticalTabs::Off))
                .child(option("vertical-tabs-rail", "Rail", VerticalTabs::Rail))
                .child(option("vertical-tabs-full", "Full", VerticalTabs::Full)),
        )
    }

    fn render_thumbnail_size(size: u32, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (min, max) = (*THUMBNAIL_SIZES.start(), *THUMBNAIL_SIZES.end());
        let smaller = size.saturating_sub(THUMBNAIL_SIZE_STEP).max(min);
        let larger = (size + THUMBNAIL_SIZE_STEP).min(max);
        row(
            "Thumbnail size",
            stepper(
                "thumbnail-size",
                format!("{size} px"),
                size > min,
                size < max,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.change(|s| s.thumbnail_size = smaller, cx);
                }),
                cx.listener(move |this, _, _, cx| {
                    this.change(|s| s.thumbnail_size = larger, cx);
                }),
            ),
        )
    }

    /// The memory for decoded images, halved or doubled.
    fn render_image_cache(mib: u32, theme: &Theme, cx: &mut Context<Self>) -> impl IntoElement {
        let (min, max) = (*IMAGE_CACHE_MIBS.start(), *IMAGE_CACHE_MIBS.end());
        let smaller = (mib / 2).max(min);
        let larger = mib.saturating_mul(2).min(max);
        row(
            "Memory for images",
            stepper(
                "image-cache",
                format!("{mib} MiB"),
                mib > min,
                mib < max,
                theme,
                cx.listener(move |this, _, _, cx| {
                    this.change(|s| s.image_cache_mib = smaller, cx);
                }),
                cx.listener(move |this, _, _, cx| {
                    this.change(|s| s.image_cache_mib = larger, cx);
                }),
            ),
        )
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let store = self.settings.read(cx);
        let settings = store.settings().clone();
        let errors = store.errors().to_vec();
        let path = Settings::path().map_or_else(
            || "unknown, so settings are not saved".to_owned(),
            |path| path.display().to_string(),
        );

        let thumbnail_size = settings.thumbnail_size;
        let image_cache_mib = settings.image_cache_mib;
        let show_hidden = settings.show_hidden_files;
        let horizontal_tabs = settings.horizontal_tabs;
        let clamp_short_delays = settings.clamp_short_animation_delays;
        let theme = theme(cx);
        div()
            .id("settings")
            .size_full()
            .overflow_y_scroll()
            .p_6()
            .flex()
            .flex_col()
            .gap_4()
            .text_color(theme.text)
            .child(div().text_xl().child("Settings"))
            .child(
                div()
                    .text_sm()
                    .text_color(theme.text_muted)
                    .child(format!("Saved in {path}")),
            )
            .children(errors.into_iter().map(|error| {
                div()
                    .px_3()
                    .py_2()
                    .rounded_sm()
                    .bg(theme.error_background)
                    .text_color(theme.error_text)
                    .child(error)
            }))
            .child(Self::render_theme(settings.theme, &theme, cx))
            .child(Self::render_folder_icon(settings.folder_icon, &theme, cx))
            .child(Self::render_vertical_tabs(
                settings.vertical_tabs,
                &theme,
                cx,
            ))
            .child(row(
                "Horizontal tabs",
                button(
                    "horizontal-tabs",
                    if horizontal_tabs { "On" } else { "Off" },
                    true,
                    false,
                    &theme,
                    cx.listener(move |this, _, _, cx| {
                        this.change(|s| s.horizontal_tabs = !horizontal_tabs, cx);
                    }),
                ),
            ))
            .child(Self::render_thumbnail_size(thumbnail_size, &theme, cx))
            .child(row(
                "Show hidden files",
                button(
                    "show-hidden",
                    if show_hidden { "On" } else { "Off" },
                    true,
                    false,
                    &theme,
                    cx.listener(move |this, _, _, cx| {
                        this.change(|s| s.show_hidden_files = !show_hidden, cx);
                    }),
                ),
            ))
            .child(Self::render_image_cache(image_cache_mib, &theme, cx))
            .child(row(
                "Clamp short animation delays",
                button(
                    "clamp-short-delays",
                    if clamp_short_delays { "On" } else { "Off" },
                    true,
                    false,
                    &theme,
                    cx.listener(move |this, _, _, cx| {
                        this.change(|s| s.clamp_short_animation_delays = !clamp_short_delays, cx);
                    }),
                ),
            ))
            .child(row(
                "Open with (<path> is the file; Enter to apply)",
                div().w(px(320.)).child(self.open_command.clone()),
            ))
    }
}

/// A setting: its name on the left, its control on the right.
fn row(label: &'static str, control: impl IntoElement) -> impl IntoElement {
    div()
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .max_w(px(640.))
        .child(label)
        .child(control)
}

type ClickHandler = Box<dyn Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App)>;

/// A value with buttons that make it smaller and larger.
fn stepper(
    id: &'static str,
    value: String,
    can_decrease: bool,
    can_increase: bool,
    theme: &Theme,
    decrease: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
    increase: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> AnyElement {
    let decrease: ClickHandler = Box::new(decrease);
    let increase: ClickHandler = Box::new(increase);
    div()
        .id(id)
        .flex()
        .items_center()
        .gap_2()
        .child(button(
            SharedString::from(format!("{id}-decrease")),
            "−",
            can_decrease,
            false,
            theme,
            decrease,
        ))
        .child(div().w(px(96.)).flex().justify_center().child(value))
        .child(button(
            SharedString::from(format!("{id}-increase")),
            "+",
            can_increase,
            false,
            theme,
            increase,
        ))
        .into_any_element()
}

/// A button, outlined when `selected`.
fn button(
    id: impl Into<gpui::ElementId>,
    label: &'static str,
    enabled: bool,
    selected: bool,
    theme: &Theme,
    on_click: impl Fn(&gpui::ClickEvent, &mut Window, &mut gpui::App) + 'static,
) -> impl IntoElement {
    let hover = theme.element_hover;
    div()
        .id(id)
        .px_3()
        .py_1()
        .rounded_sm()
        .border_1()
        .border_color(if selected {
            theme.accent
        } else {
            theme.element
        })
        .bg(theme.element)
        .when(enabled, |this| {
            this.hover(move |style| style.bg(hover)).on_click(on_click)
        })
        .when(!enabled, |this| this.text_color(theme.text_disabled))
        .child(label)
}
