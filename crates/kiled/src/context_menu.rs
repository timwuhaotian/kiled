//! The right-click menu: its rows, its keys and how it is drawn (DESIGN.md §7). The window
//! that shows it ([`MenuOwner`]) decides what it offers and runs what is picked.

use std::path::PathBuf;

use gpui::{
    AnyElement, ClickEvent, Context, EntityId, FocusHandle, KeyBinding, MouseButton,
    MouseMoveEvent, Pixels, Point, Window, actions, anchored, div, prelude::*, px,
};

use crate::theme::Theme;

// In the workspace's namespace, where they were first defined: the names stay the same.
actions!(
    workspace,
    [
        DismissContextMenu,
        SelectNextMenuItem,
        SelectPreviousMenuItem,
        ConfirmMenuItem,
    ]
);

/// The menu's width; rows are 24 px tall with 1 px of padding around the box.
const MENU_WIDTH: f32 = 220.;
const MENU_ROW_HEIGHT: f32 = 24.;

/// The right-click menu's keys; fixed, and live only while it is open: ↑/↓ move the
/// highlight over the enabled rows, Enter runs the highlighted one, Escape closes it.
pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("ContextMenu");
    vec![
        KeyBinding::new("escape", DismissContextMenu, cx),
        KeyBinding::new("down", SelectNextMenuItem, cx),
        KeyBinding::new("up", SelectPreviousMenuItem, cx),
        KeyBinding::new("enter", ConfirmMenuItem, cx),
    ]
}

/// One row of a context menu.
pub enum MenuItem {
    /// An action; a click runs it (when enabled) and closes the menu.
    Action {
        label: &'static str,
        enabled: bool,
        action: MenuAction,
    },
    /// A grey rule between groups.
    Separator,
}

impl MenuItem {
    pub fn action(label: &'static str, enabled: bool, action: MenuAction) -> Self {
        Self::Action {
            label,
            enabled,
            action,
        }
    }
}

/// What a context-menu row does.
#[derive(Clone)]
pub enum MenuAction {
    /// Tab actions; each names the tab the menu was opened on, by id: an index would name
    /// another tab once one closed while the menu was open.
    CloseTab(EntityId),
    CloseOtherTabs(EntityId),
    CloseTabsToRight(EntityId),
    CloseSavedTabs(EntityId),
    CloseAllTabs,
    /// File actions; the path the menu was opened on.
    CopyPath(PathBuf),
    CopyRelativePath(PathBuf),
    RevealInFinder(PathBuf),
    OpenFile(PathBuf),
    NewFileIn(PathBuf),
    NewFolderIn(PathBuf),
    ToggleFolder(PathBuf),
    Rename(PathBuf),
    Trash(PathBuf),
    /// Editor actions, run on the focused editor.
    Cut,
    Copy,
    Paste,
    SelectAll,
}

/// An open right-click menu: where it is, what it offers, and the row the keys or the
/// pointer last picked (an enabled action's index in `items`).
pub struct ContextMenu {
    pub position: Point<Pixels>,
    pub items: Vec<MenuItem>,
    pub highlighted: Option<usize>,
}

impl ContextMenu {
    pub fn new(position: Point<Pixels>, items: Vec<MenuItem>) -> Self {
        Self {
            position,
            items,
            highlighted: None,
        }
    }

    /// The next enabled row after the highlighted one (`forward`) or before it, wrapping
    /// around as a macOS menu does; from none, the first or the last.
    fn step(&self, forward: bool) -> Option<usize> {
        let count = self.items.len();
        let enabled =
            |index: &usize| matches!(self.items[*index], MenuItem::Action { enabled: true, .. });
        let order: Vec<usize> = match (self.highlighted, forward) {
            (None, true) => (0..count).collect(),
            (None, false) => (0..count).rev().collect(),
            (Some(at), true) => (at + 1..count).chain(0..=at).collect(),
            (Some(at), false) => (0..at).rev().chain((at..count).rev()).collect(),
        };
        order.into_iter().find(enabled)
    }

    /// What Enter runs: the highlighted row's action, if it is enabled.
    fn chosen(&self) -> Option<MenuAction> {
        match self.items.get(self.highlighted?)? {
            MenuItem::Action {
                enabled: true,
                action,
                ..
            } => Some(action.clone()),
            _ => None,
        }
    }
}

/// A view that shows a context menu: it keeps the open one, hides it (giving the focus
/// back), and runs what is picked. The keys and the pointer are handled here.
pub trait MenuOwner: Sized + 'static {
    /// The open menu, if any.
    fn context_menu_mut(&mut self) -> Option<&mut ContextMenu>;

    /// Closes the menu and gives the focus back to whatever had it before.
    fn hide_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>);

    fn run_menu_action(&mut self, action: MenuAction, window: &mut Window, cx: &mut Context<Self>);

    /// ↑/↓ in the open menu: the highlight moves to the previous or next enabled row.
    fn step_context_menu(&mut self, forward: bool, cx: &mut Context<Self>) {
        if let Some(menu) = self.context_menu_mut() {
            menu.highlighted = menu.step(forward);
            cx.notify();
        }
    }

    /// The pointer over a row highlights it, so the keys go on from where it is.
    fn highlight_context_menu(&mut self, index: usize, cx: &mut Context<Self>) {
        if let Some(menu) = self.context_menu_mut()
            && menu.highlighted != Some(index)
        {
            menu.highlighted = Some(index);
            cx.notify();
        }
    }

    fn unhighlight_context_menu(&mut self, cx: &mut Context<Self>) {
        if let Some(menu) = self.context_menu_mut()
            && menu.highlighted.take().is_some()
        {
            cx.notify();
        }
    }

    /// Enter in the open menu: runs the highlighted row, as a click on it would.
    fn confirm_context_menu(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(action) = self.context_menu_mut().and_then(|menu| menu.chosen()) else {
            return;
        };
        self.hide_context_menu(window, cx);
        self.run_menu_action(action, window, cx);
    }
}

/// The open menu over a full-window layer: a click outside the menu closes it, and while
/// it is open the layer owns the keys (`focus`), so Escape closes it too.
pub fn render<V: MenuOwner>(
    menu: &ContextMenu,
    focus: &FocusHandle,
    cx: &mut Context<V>,
) -> AnyElement {
    div()
        .id("context-menu-layer")
        .absolute()
        .top_0()
        .left_0()
        .right_0()
        .bottom_0()
        .key_context("ContextMenu")
        .track_focus(focus)
        // Nothing under the menu sees the pointer: not hover, and not the release of
        // the control-click that opened it.
        .occlude()
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, _, window, cx| this.hide_context_menu(window, cx)),
        )
        .on_mouse_down(
            MouseButton::Right,
            cx.listener(|this, _, window, cx| this.hide_context_menu(window, cx)),
        )
        .child(popover(menu, cx))
        .into_any_element()
}

/// Draws the open context menu at its position, above everything else in the window.
fn popover<V: MenuOwner>(menu: &ContextMenu, cx: &mut Context<V>) -> AnyElement {
    let theme = *cx.global::<Theme>();
    let body = div()
        .id("context-menu")
        .debug_selector(|| "context-menu".to_owned())
        .w(px(MENU_WIDTH))
        .p_1()
        .rounded_md()
        .border_1()
        .border_color(theme.divider)
        .bg(theme.popover_bg)
        .shadow_lg()
        .text_size(px(12.5))
        // The pointer leaving takes the highlight with it: Enter then runs nothing it left.
        .on_hover(cx.listener(|this, hovered: &bool, _, cx| {
            if !hovered {
                this.unhighlight_context_menu(cx);
            }
        }))
        // Clicks land on the rows, not on the dismiss layer behind the menu.
        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
        .children(
            menu.items
                .iter()
                .enumerate()
                .map(|(index, item)| match item {
                    MenuItem::Separator => {
                        div().h(px(1.)).my_1().bg(theme.divider).into_any_element()
                    }
                    MenuItem::Action {
                        label,
                        enabled,
                        action,
                    } => {
                        let action = action.clone();
                        let enabled = *enabled;
                        // One highlight for keys and pointer alike: a hover style of its
                        // own would light a second row once ↑/↓ moved away from it.
                        let highlighted = enabled && menu.highlighted == Some(index);
                        div()
                            .id(("context-menu-item", index))
                            .debug_selector(move || format!("context-menu-item-{index}"))
                            .h(px(MENU_ROW_HEIGHT))
                            .px_2()
                            .flex()
                            .items_center()
                            .rounded_sm()
                            .text_color(if enabled {
                                theme.chrome_text
                            } else {
                                theme.muted
                            })
                            .when(highlighted, |row| row.bg(theme.selected))
                            .when(enabled, |row| {
                                row.cursor_pointer().on_mouse_move(cx.listener(
                                    move |this, _: &MouseMoveEvent, _, cx| {
                                        this.highlight_context_menu(index, cx);
                                    },
                                ))
                            })
                            .child(*label)
                            .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                cx.stop_propagation();
                                this.hide_context_menu(window, cx);
                                if enabled {
                                    this.run_menu_action(action.clone(), window, cx);
                                }
                            }))
                            .into_any_element()
                    }
                }),
        );
    anchored()
        .position(menu.position)
        .child(body)
        .into_any_element()
}

#[cfg(test)]
mod tests {
    use gpui::point;

    use super::*;

    fn menu(enabled: &[bool]) -> ContextMenu {
        let items = enabled
            .iter()
            .map(|&enabled| MenuItem::action("Row", enabled, MenuAction::Cut))
            .collect();
        ContextMenu::new(point(px(0.), px(0.)), items)
    }

    #[test]
    fn the_keys_should_step_over_disabled_rows_and_wrap() {
        let mut menu = menu(&[true, false, true]);
        let mut seen = Vec::new();
        for forward in [true, true, true, false] {
            menu.highlighted = menu.step(forward);
            seen.push(menu.highlighted);
        }
        assert_eq!(seen, vec![Some(0), Some(2), Some(0), Some(2)]);
    }

    #[test]
    fn enter_should_run_only_an_enabled_highlighted_row() {
        let mut menu = menu(&[false, true]);
        assert!(menu.chosen().is_none());
        menu.highlighted = Some(0);
        assert!(menu.chosen().is_none());
        menu.highlighted = Some(1);
        assert!(matches!(menu.chosen(), Some(MenuAction::Cut)));
    }
}
