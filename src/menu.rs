//! The menus opened by right-clicking. A window shows at most one, over
//! everything else.

use std::{
    cell::{Cell, RefCell},
    rc::Rc,
};

use gpui::{
    Action, Anchor, App, Bounds, ClickEvent, Context, Entity, KeybindingKeystroke, Modifiers,
    MouseDownEvent, OperatingSystem, Pixels, Point, Rgba, SharedString, Window, anchored, canvas,
    deferred, div, point, prelude::*, px,
};

use crate::{
    theme::{Theme, theme},
    window_frame::paint_lines,
};

/// The size of the square that holds a check mark.
const CHECK_SIZE: Pixels = px(12.);
/// A check mark on a 12 × 12 grid.
const CHECK_LINES: &[[(f32, f32); 2]] = &[[(2., 6.5), (5., 9.5)], [(5., 9.5), (10.5, 3.)]];
/// The size of the square that holds a submenu chevron.
const SUBMENU_ARROW_SIZE: Pixels = px(12.);
/// A right-pointing chevron on a 12 × 12 grid.
const SUBMENU_ARROW_LINES: &[[(f32, f32); 2]] = &[[(4.5, 2.5), (8., 6.)], [(8., 6.), (4.5, 9.5)]];

/// What an item does when clicked.
type Handler = Rc<dyn Fn(&mut Window, &mut App)>;

/// The items of a submenu (one level deep).
pub struct Submenu {
    items: Vec<Item>,
}

/// The items of a menu, and where it opens.
pub struct Menu {
    /// In window coordinates.
    position: Point<Pixels>,
    entries: Submenu,
    /// Runs before the action of any item, such as to activate the tab that
    /// was right-clicked.
    before_actions: Option<Handler>,
}

enum Item {
    Entry(Entry),
    Submenu(SubmenuEntry),
    Separator,
}

struct SubmenuEntry {
    label: SharedString,
    enabled: bool,
    items: Vec<Item>,
}

struct Entry {
    label: SharedString,
    /// The key of the action, if it has one.
    shortcut: Option<SharedString>,
    enabled: bool,
    /// `Some` for an item that is on or off, which shows a check mark when
    /// on.
    checked: Option<bool>,
    command: Command,
}

enum Command {
    Run(Handler),
    /// Dispatched to the focused element, as its key does, so that both go
    /// through the same handler.
    Action(Box<dyn Action>),
}

impl Submenu {
    /// An item that runs `handler`, after the menu is closed.
    pub fn item(
        self,
        label: impl Into<SharedString>,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.item_enabled(label, true, handler)
    }

    /// An item that runs `handler`, grayed out and doing nothing unless
    /// `enabled`.
    pub fn item_enabled(
        mut self,
        label: impl Into<SharedString>,
        enabled: bool,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.items.push(Item::Entry(Entry {
            label: label.into(),
            shortcut: None,
            enabled,
            checked: None,
            command: Command::Run(Rc::new(handler)),
        }));
        self
    }

    /// An item that dispatches `action`, showing its key. It is grayed out
    /// and does nothing unless `enabled`.
    pub fn action(
        mut self,
        label: impl Into<SharedString>,
        action: impl Action,
        enabled: bool,
        window: &Window,
    ) -> Self {
        let shortcut = window
            .highest_precedence_binding_for_action(&action)
            .map(|binding| shortcut_text(binding.keystrokes()).into());
        self.items.push(Item::Entry(Entry {
            label: label.into(),
            shortcut,
            enabled,
            checked: None,
            command: Command::Action(Box::new(action)),
        }));
        self
    }

    /// Makes the item added last one that is on or off, with a check mark
    /// when `checked`. The items of a menu with such items leave room for the
    /// mark.
    pub fn checked(mut self, checked: bool) -> Self {
        if let Some(Item::Entry(entry)) = self.items.last_mut() {
            entry.checked = Some(checked);
        }
        self
    }

    /// A line between groups of items.
    pub fn separator(mut self) -> Self {
        self.items.push(Item::Separator);
        self
    }
}

impl FluentBuilder for Submenu {}

impl Menu {
    pub fn new(position: Point<Pixels>) -> Self {
        Self {
            position,
            entries: Submenu { items: Vec::new() },
            before_actions: None,
        }
    }

    /// An item that runs `handler`, after the menu is closed.
    pub fn item(
        mut self,
        label: impl Into<SharedString>,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.entries = self.entries.item(label, handler);
        self
    }

    /// An item that runs `handler`, grayed out and doing nothing unless
    /// `enabled`.
    pub fn item_enabled(
        mut self,
        label: impl Into<SharedString>,
        enabled: bool,
        handler: impl Fn(&mut Window, &mut App) + 'static,
    ) -> Self {
        self.entries = self.entries.item_enabled(label, enabled, handler);
        self
    }

    /// An item that dispatches `action`, showing its key. It is grayed out
    /// and does nothing unless `enabled`.
    pub fn action(
        mut self,
        label: impl Into<SharedString>,
        action: impl Action,
        enabled: bool,
        window: &Window,
    ) -> Self {
        self.entries = self.entries.action(label, action, enabled, window);
        self
    }

    /// A submenu opened by hovering or clicking its row. It is grayed out
    /// and does not open unless `enabled`.
    pub fn submenu(
        mut self,
        label: impl Into<SharedString>,
        enabled: bool,
        build: impl FnOnce(Submenu) -> Submenu,
    ) -> Self {
        let submenu = build(Submenu { items: Vec::new() });
        self.entries.items.push(Item::Submenu(SubmenuEntry {
            label: label.into(),
            enabled,
            items: submenu.items,
        }));
        self
    }

    /// Makes the item added last one that is on or off, with a check mark
    /// when `checked`. The items of a menu with such items leave room for the
    /// mark.
    pub fn checked(mut self, checked: bool) -> Self {
        self.entries = self.entries.checked(checked);
        self
    }

    /// A line between groups of items.
    pub fn separator(mut self) -> Self {
        self.entries = self.entries.separator();
        self
    }

    /// Runs `prepare` before the action of any item.
    pub fn before_actions(mut self, prepare: impl Fn(&mut Window, &mut App) + 'static) -> Self {
        self.before_actions = Some(Rc::new(prepare));
        self
    }
}

impl FluentBuilder for Menu {}

/// The menu open in a window, if any. Opening a menu closes the one open
/// before. It closes by pressing the mouse outside of it, or a key, which the
/// window passes to [`Self::dismiss`].
#[derive(Default)]
pub struct ContextMenu {
    menu: Option<Menu>,
    /// Index of the open submenu item in the root menu, if any.
    open_submenu: Option<usize>,
    /// Window-coordinate bounds of each child in the root menu, recorded at
    /// prepaint.
    row_bounds: Rc<RefCell<Vec<Bounds<Pixels>>>>,
    /// Window-coordinate bounds of the open submenu panel, recorded at
    /// prepaint.
    submenu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
}

impl ContextMenu {
    pub fn show(&mut self, menu: Menu, cx: &mut Context<Self>) {
        self.menu = Some(menu);
        self.open_submenu = None;
        self.row_bounds.borrow_mut().clear();
        self.submenu_bounds.set(None);
        cx.notify();
    }

    /// Closes the menu. Returns whether one was open.
    pub fn dismiss(&mut self, cx: &mut Context<Self>) -> bool {
        let open = self.menu.take().is_some();
        self.open_submenu = None;
        self.row_bounds.borrow_mut().clear();
        self.submenu_bounds.set(None);
        if open {
            cx.notify();
        }
        open
    }

    fn set_open_submenu(&mut self, index: Option<usize>, cx: &mut Context<Self>) {
        if self.open_submenu != index {
            self.open_submenu = index;
            self.submenu_bounds.set(None);
            cx.notify();
        }
    }
}

fn has_check_marks(items: &[Item]) -> bool {
    items
        .iter()
        .any(|item| matches!(item, Item::Entry(entry) if entry.checked.is_some()))
}

fn menu_panel(theme: &Theme) -> gpui::Div {
    div()
        .flex()
        .flex_col()
        .min_w(px(180.))
        .p_1()
        .rounded_md()
        .border_1()
        .border_color(theme.menu_border)
        .bg(theme.menu)
        .text_sm()
        .text_color(theme.text)
        .shadow_md()
        // Keep clicks on the menu from reaching the elements under it.
        .occlude()
}

/// `marks` leaves room for a check mark in front of the label.
fn render_entry(
    index: usize,
    entry: &Entry,
    marks: bool,
    before_actions: Option<&Handler>,
    is_root: bool,
    context_menu: Entity<ContextMenu>,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let (label_color, shortcut_color) = if entry.enabled {
        (theme.text, theme.text_muted)
    } else {
        (theme.text_disabled, theme.text_disabled)
    };
    let handler: Handler = match &entry.command {
        Command::Run(handler) => handler.clone(),
        Command::Action(action) => {
            let action = action.boxed_clone();
            let before = before_actions.cloned();
            Rc::new(move |window, cx| {
                if let Some(before) = &before {
                    before(window, cx);
                }
                window.dispatch_action(action.boxed_clone(), cx);
            })
        }
    };
    let id_prefix = if is_root { "menu-item" } else { "submenu-item" };
    let hover = theme.element_hover;
    let hover_menu = context_menu.clone();
    div()
        .id((id_prefix, index))
        .flex()
        .items_center()
        .justify_between()
        .gap_6()
        .px_3()
        .py_1()
        .rounded_sm()
        .text_color(label_color)
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .when(marks, |this| {
                    this.child(check_mark(entry.checked == Some(true), label_color))
                })
                .child(entry.label.clone()),
        )
        .children(
            entry
                .shortcut
                .clone()
                .map(|shortcut| div().text_color(shortcut_color).child(shortcut)),
        )
        .when(is_root, |this| {
            this.on_hover(move |hovered, _, cx| {
                if *hovered {
                    hover_menu.update(cx, |menu, cx| menu.set_open_submenu(None, cx));
                }
            })
        })
        .when(entry.enabled, |this| {
            this.hover(move |style| style.bg(hover))
                // Not a listener of the menu, so that the handler may update
                // it.
                .on_click(move |_: &ClickEvent, window, cx| {
                    context_menu.update(cx, ContextMenu::dismiss);
                    handler(window, cx);
                })
        })
}

fn render_submenu_entry(
    index: usize,
    entry: &SubmenuEntry,
    marks: bool,
    is_open: bool,
    context_menu: Entity<ContextMenu>,
    theme: &Theme,
) -> impl IntoElement + use<> {
    let (label_color, arrow_color) = if entry.enabled {
        (theme.text, theme.text_muted)
    } else {
        (theme.text_disabled, theme.text_disabled)
    };
    let hover = theme.element_hover;
    let hover_menu = context_menu.clone();
    let enabled = entry.enabled;
    div()
        .id(("menu-item", index))
        .flex()
        .items_center()
        .justify_between()
        .gap_6()
        .px_3()
        .py_1()
        .rounded_sm()
        .text_color(label_color)
        .when(is_open && enabled, |this| this.bg(hover))
        .child(
            div()
                .flex()
                .items_center()
                .gap_2()
                .when(marks, |this| this.child(check_mark(false, label_color)))
                .child(entry.label.clone()),
        )
        .child(submenu_arrow(arrow_color))
        .on_hover(move |hovered, _, cx| {
            if *hovered {
                let next = enabled.then_some(index);
                hover_menu.update(cx, |menu, cx| menu.set_open_submenu(next, cx));
            }
        })
        .when(enabled, |this| {
            this.hover(move |style| style.bg(hover))
                .on_click(move |_: &ClickEvent, _, cx| {
                    context_menu.update(cx, |menu, cx| menu.set_open_submenu(Some(index), cx));
                })
        })
}

fn render_items(
    items: &[Item],
    before_actions: Option<&Handler>,
    open_submenu: Option<usize>,
    is_root: bool,
    context_menu: &Entity<ContextMenu>,
    theme: &Theme,
) -> Vec<gpui::AnyElement> {
    let marks = has_check_marks(items);
    items
        .iter()
        .enumerate()
        .map(|(index, item)| match item {
            Item::Entry(entry) => render_entry(
                index,
                entry,
                marks,
                before_actions,
                is_root,
                context_menu.clone(),
                theme,
            )
            .into_any_element(),
            Item::Submenu(entry) => render_submenu_entry(
                index,
                entry,
                marks,
                open_submenu == Some(index),
                context_menu.clone(),
                theme,
            )
            .into_any_element(),
            Item::Separator => div()
                .h(px(1.))
                .my_1()
                .bg(theme.menu_border)
                .into_any_element(),
        })
        .collect()
}

/// The room for a check mark, with the mark when `checked`.
fn check_mark(checked: bool, color: Rgba) -> impl IntoElement {
    div()
        .flex_shrink_0()
        .size(CHECK_SIZE)
        .when(checked, |this| {
            this.child(
                canvas(
                    |_, _, _| {},
                    move |bounds, (), window, _| paint_lines(CHECK_LINES, color, bounds, window),
                )
                .size_full(),
            )
        })
}

fn submenu_arrow(color: Rgba) -> impl IntoElement {
    div().flex_shrink_0().size(SUBMENU_ARROW_SIZE).child(
        canvas(
            |_, _, _| {},
            move |bounds, (), window, _| paint_lines(SUBMENU_ARROW_LINES, color, bounds, window),
        )
        .size_full(),
    )
}

impl Render for ContextMenu {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let Some(menu) = &self.menu else {
            return div().into_any_element();
        };
        let theme = theme(cx);
        let entity = cx.entity();
        let row_bounds = self.row_bounds.clone();
        let root_items = render_items(
            &menu.entries.items,
            menu.before_actions.as_ref(),
            self.open_submenu,
            true,
            &entity,
            &theme,
        );
        let root_deferred = deferred(
            anchored().position(menu.position).snap_to_window().child(
                menu_panel(&theme)
                    .on_children_prepainted(move |bounds, _, _| {
                        *row_bounds.borrow_mut() = bounds;
                    })
                    .on_mouse_down_out(cx.listener(|this, event: &MouseDownEvent, _, cx| {
                        if this
                            .submenu_bounds
                            .get()
                            .is_some_and(|bounds| bounds.contains(&event.position))
                        {
                            return;
                        }
                        this.dismiss(cx);
                    }))
                    .children(root_items),
            ),
        )
        .with_priority(1);

        let submenu_deferred = self
            .open_submenu
            .and_then(|index| {
                let target = self.row_bounds.borrow().get(index).copied()?;
                let Item::Submenu(sub) = menu.entries.items.get(index)? else {
                    return None;
                };
                sub.enabled.then_some((target, &sub.items))
            })
            .map(|(target, items)| {
                let submenu_bounds = self.submenu_bounds.clone();
                let sub_items = render_items(
                    items,
                    menu.before_actions.as_ref(),
                    None,
                    false,
                    &entity,
                    &theme,
                );
                let panel = div()
                    .on_children_prepainted(move |bounds, _, _| {
                        submenu_bounds.set(bounds.first().copied());
                    })
                    .child(menu_panel(&theme).children(sub_items));
                deferred(
                    anchored()
                        .attach(target, Anchor::TopRight)
                        .anchor(Anchor::TopLeft)
                        .offset(point(px(4.), px(-5.)))
                        .snap_to_window()
                        .child(panel),
                )
                .with_priority(2)
            });

        if submenu_deferred.is_none() {
            self.submenu_bounds.set(None);
        }

        div()
            .child(root_deferred)
            .children(submenu_deferred)
            .into_any_element()
    }
}

/// How a key binding is shown in a menu, such as "Ctrl+K →".
fn shortcut_text(keystrokes: &[KeybindingKeystroke]) -> String {
    keystrokes
        .iter()
        .map(|keystroke| {
            // No key of the application uses the other modifiers, whose names
            // depend on the system, so gpui names them.
            let modifiers = keystroke.modifiers();
            if modifiers.platform || modifiers.function {
                keystroke.display(host_os()).to_string()
            } else {
                keystroke_text(*modifiers, keystroke.key())
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn keystroke_text(modifiers: Modifiers, key: &str) -> String {
    let mut text = String::new();
    for (pressed, name) in [
        (modifiers.control, "Ctrl"),
        (modifiers.alt, "Alt"),
        (modifiers.shift, "Shift"),
    ] {
        if pressed {
            text.push_str(name);
            text.push('+');
        }
    }
    match key {
        "left" => text.push('←'),
        "right" => text.push('→'),
        "up" => text.push('↑'),
        "down" => text.push('↓'),
        "escape" => text.push_str("Esc"),
        _ => {
            let mut chars = key.chars();
            if let Some(first) = chars.next() {
                text.extend(first.to_uppercase());
                text.push_str(chars.as_str());
            }
        }
    }
    text
}

const fn host_os() -> OperatingSystem {
    if cfg!(target_os = "macos") {
        OperatingSystem::Mac
    } else if cfg!(target_os = "windows") {
        OperatingSystem::Windows
    } else if cfg!(target_os = "freebsd") {
        OperatingSystem::FreeBsd
    } else {
        OperatingSystem::Linux
    }
}

#[cfg(test)]
mod tests {
    use gpui::Keystroke;

    use super::*;

    fn shortcut(source: &str) -> String {
        let keystrokes: Vec<_> = source
            .split(' ')
            .map(|keystroke| {
                KeybindingKeystroke::from_keystroke(
                    Keystroke::parse_with_os(keystroke, host_os()).unwrap(),
                )
            })
            .collect();
        shortcut_text(&keystrokes)
    }

    #[test]
    fn letters_are_upper_case_after_the_modifiers() {
        assert_eq!(shortcut("ctrl-shift-t"), "Ctrl+Shift+T");
    }

    #[test]
    fn arrows_are_shown_as_arrows() {
        assert_eq!(shortcut("ctrl-alt-shift-left"), "Ctrl+Alt+Shift+←");
        assert_eq!(shortcut("right"), "→");
    }

    #[test]
    fn keys_pressed_one_after_another_are_separated_by_spaces() {
        assert_eq!(shortcut("ctrl-k down"), "Ctrl+K ↓");
        assert_eq!(shortcut("ctrl-k 1"), "Ctrl+K 1");
    }

    #[test]
    fn punctuation_and_named_keys() {
        assert_eq!(shortcut("ctrl-,"), "Ctrl+,");
        assert_eq!(shortcut("ctrl-tab"), "Ctrl+Tab");
        assert_eq!(shortcut("escape"), "Esc");
        assert_eq!(shortcut("space"), "Space");
    }
}
