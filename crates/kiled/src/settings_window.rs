//! Kiled ▸ Settings…: a separate window that edits `config.toml` one key at a time and
//! records new keys into `keymap.toml` (DESIGN.md §8, §9). Each change is written, then
//! applied by the same reload that runs when the editor window regains focus.

use std::collections::HashMap;

use gpui::{
    AnyElement, AnyWindowHandle, App, Bounds, BoxShadow, ClickEvent, Context, Div, ElementId,
    Entity, FocusHandle, Focusable, Hsla, KeyBinding, KeyUpEvent, Keystroke, MouseButton,
    MouseDownEvent, Pixels, ScrollHandle, SharedString, Stateful, Subscription, TitlebarOptions,
    Window, WindowBounds, WindowOptions, actions, canvas, div, point, prelude::*, px, size,
};

use crate::{
    config,
    keymap::{self, Command, Group},
    settings::Settings,
    text_field::{FieldEvent, TextField},
    theme::{Theme, ThemeName},
    update, workspace,
};

actions!(settings_window, [CloseWindow, FocusNext, FocusPrevious]);

const TITLEBAR: f32 = 40.;

pub fn bindings() -> Vec<KeyBinding> {
    let cx = Some("Settings");
    vec![
        KeyBinding::new("cmd-w", CloseWindow, cx),
        // Space and Enter press the focused control: GPUI clicks a focused element on them.
        KeyBinding::new("tab", FocusNext, cx),
        KeyBinding::new("shift-tab", FocusPrevious, cx),
    ]
}

/// Opens the window, or brings the open one forward.
pub fn open(cx: &mut App) {
    if let Some(open) = cx
        .windows()
        .iter()
        .find_map(AnyWindowHandle::downcast::<SettingsWindow>)
    {
        let _ = open.update(cx, |_, window, _| window.activate_window());
        return;
    }
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(Bounds::centered(
            None,
            size(px(480.), px(720.)),
            cx,
        ))),
        titlebar: Some(TitlebarOptions {
            title: Some("Settings".into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(13.))),
        }),
        is_resizable: false,
        is_minimizable: false,
        ..Default::default()
    };
    let opened = cx.open_window(options, |window, cx| {
        cx.new(|cx| {
            let this = SettingsWindow::new(window, cx);
            window.focus(&this.focus_handle);
            this
        })
    });
    if let Err(err) = opened {
        log::error!("failed to open settings: {err:#}");
    }
}

pub struct SettingsWindow {
    focus_handle: FocusHandle,
    /// What `config.toml` holds, not the live zoom.
    file: Settings,
    font_family: Entity<TextField>,
    /// `keymap.toml` resolved over the defaults: which keys run which command.
    keys: Vec<(String, Command)>,
    /// The command whose next keypress is being recorded.
    recording: Option<Command>,
    /// Swallows the Settings window's keypresses while recording, so `cmd-w` is read and
    /// not acted on.
    recorder: Option<Subscription>,
    /// A key just ended recording: its release must not press the focused control, which
    /// GPUI does on Enter and Space (and would start recording again).
    swallow_key_click: bool,
    /// Last problem reading or writing a file.
    error: Option<SharedString>,
    /// Each control's focus, by element id: Tab and ⇧Tab walk them in the order drawn.
    controls: HashMap<SharedString, FocusHandle>,
    /// The scrolling body, so the control Tab lands on is scrolled into view.
    scroll: ScrollHandle,
    /// Focus just moved by Tab: the next frame scrolls the focused control into view.
    reveal_focus: bool,
    _subscriptions: Vec<Subscription>,
}

impl Focusable for SettingsWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsWindow {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let (file, error) = match config::read_settings() {
            Ok(file) => (file, None),
            Err(err) => (cx.global::<Settings>().clone(), Some(err.into())),
        };
        let font_family = cx.new(|cx| {
            TextField::new(&file.font_family, window, cx)
                .committing_on_blur()
                .in_tab_order()
        });
        let subscriptions = vec![
            cx.subscribe_in(&font_family, window, Self::font_family_edited),
            // Keys pressed in another window are that window's: recording stops when
            // Settings is left, so nothing is recorded or held up behind its back.
            cx.observe_window_activation(window, |this, window, cx| {
                if !window.is_window_active() {
                    this.stop_recording(cx);
                }
            }),
        ];
        // The shortcuts in effect, as the last config reload resolved them: what the menus
        // and the picker show too, without reading `keymap.toml` again.
        let keys = config::keymap_table(cx).to_vec();
        Self {
            focus_handle: cx.focus_handle(),
            file,
            font_family,
            keys,
            recording: None,
            recorder: None,
            swallow_key_click: false,
            error,
            controls: HashMap::new(),
            scroll: ScrollHandle::new(),
            reveal_focus: false,
            _subscriptions: subscriptions,
        }
    }

    fn write(&mut self, key: &str, value: &toml::Value, cx: &mut Context<Self>) {
        self.applied(config::write_setting(key, value), cx);
    }

    fn applied(&mut self, written: Result<Settings, String>, cx: &mut Context<Self>) {
        match written {
            Ok(file) => {
                self.file = file;
                self.error = None;
                workspace::reload_config(cx);
            }
            Err(err) => self.error = Some(err.into()),
        }
        cx.notify();
    }

    fn font_family_edited(
        &mut self,
        field: &Entity<TextField>,
        event: &FieldEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let FieldEvent::Confirmed(text) = event else {
            return;
        };
        match text.trim() {
            "" => self.error = Some("Enter a font family name.".into()),
            family => self.write("font_family", &family.into(), cx),
        }
        let shown = self.file.font_family.clone();
        field.update(cx, |field, cx| field.set_text(&shown, cx));
    }

    /// `keymap.toml` resolved over the defaults, read again right after it was rewritten
    /// here: the reload that updates [`config::keymap_table`] comes later.
    fn load_keys(&mut self) {
        match config::read_keymap() {
            Ok(text) => self.keys = keymap::resolve(text.as_deref()).0,
            Err(err) => self.error = Some(err.into()),
        }
    }

    /// Rewrites `keymap.toml` with `edit`, then shows and applies what it now holds.
    fn write_keymap(&mut self, edit: impl FnOnce(&str) -> String, cx: &mut Context<Self>) {
        match config::update_keymap(edit) {
            Ok(()) => {
                self.error = None;
                self.load_keys();
                workspace::reload_config(cx);
            }
            Err(err) => self.error = Some(err.into()),
        }
        cx.notify();
    }

    /// Waits for a keypress and saves it as `command`'s shortcut. Keys are read, not acted
    /// on, so `cmd-w` can be recorded without closing the window. Clicking the row that is
    /// already listening puts it back.
    fn record(&mut self, command: Command, cx: &mut Context<Self>) {
        if self.recording == Some(command) {
            self.stop_recording(cx);
            return;
        }
        self.recording = Some(command);
        self.error = None;
        let settings = cx.entity().downgrade();
        self.recorder = Some(cx.intercept_keystrokes(move |event, window, cx| {
            // The interceptor runs inside this window's own key dispatch, and a window
            // can't be updated again from inside its own; the entity can.
            if window
                .window_handle()
                .downcast::<SettingsWindow>()
                .is_some()
            {
                let keystroke = event.keystroke.clone();
                let taken = settings
                    .update(cx, |this, cx| this.recorded(&keystroke, cx))
                    .unwrap_or_else(|err| {
                        log::error!("recording a key: {err:#}");
                        true
                    });
                // Only here: another window's keys (⌘S in an editor) still do their work.
                if taken {
                    cx.stop_propagation();
                }
            }
        }));
        cx.notify();
    }

    /// Stops listening for a key, if it was; the shortcut stays as it was.
    fn stop_recording(&mut self, cx: &mut Context<Self>) {
        if self.recording.take().is_some() {
            self.recorder = None;
            // A refused key's message only means something while recording.
            self.error = None;
            cx.notify();
        }
    }

    /// A key arrived while recording; false if it is to do its usual work instead.
    fn recorded(&mut self, event: &Keystroke, cx: &mut Context<Self>) -> bool {
        let Some(command) = self.recording else {
            return false;
        };
        // A modifier on its own arrives as a keystroke of its own; the shortcut is the key
        // pressed with it.
        let Some(keys) = keymap::keystroke_of(event) else {
            return true;
        };
        // Tab and ⇧Tab leave the key box, as they leave any control: not shortcuts.
        if keys == "tab" || keys == "shift-tab" {
            self.stop_recording(cx);
            return false;
        }
        if keys == "escape" {
            self.stop_recording(cx);
            self.swallow_key_click = true;
            return true;
        }
        // A letter or symbol on its own (or with only ⇧) is typing, not a shortcut: bound,
        // it would stop that character from being typed. Keep listening for another.
        if typed_alone(event) {
            self.error = Some(
                format!(
                    "{} on its own types a character. Hold ⌘, ⌃ or ⌥ with it, or press Escape to cancel.",
                    keymap::display(&keys)
                )
                .into(),
            );
            cx.notify();
            return true;
        }
        self.recording = None;
        self.recorder = None;
        self.swallow_key_click = true;
        let taken = self
            .keys
            .iter()
            .find(|(bound, other)| bound == &keys && *other != command)
            .map(|(_, other)| *other);
        match taken {
            Some(taken) => {
                self.error = Some(
                    format!(
                        "{} is already assigned to {}. Choose another shortcut.",
                        keymap::display(&keys),
                        taken.title()
                    )
                    .into(),
                );
                cx.notify();
            }
            None => self.write_keymap(|text| keymap::rebind(text, command, &keys), cx),
        }
        true
    }

    /// Before a key's release reaches the focused control: Enter or Space released while
    /// recording, or right after they ended it, was a key being recorded, not a press of
    /// the control, so GPUI's keyboard click is stopped.
    fn key_released(&mut self, window: &mut Window) {
        let recorded = std::mem::take(&mut self.swallow_key_click);
        if recorded || self.recording.is_some() {
            window.prevent_default();
        }
    }

    /// Drops the user's shortcuts for `command`, so its defaults run again.
    fn reset_key(&mut self, command: Command, cx: &mut Context<Self>) {
        self.recording = None;
        self.recorder = None;
        self.write_keymap(|text| keymap::clear_command(text, command), cx);
    }

    fn step_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        let size = (f32::from(self.file.font_size) + delta).clamp(6., 72.);
        self.write("font_size", &f64::from(size).into(), cx);
    }

    fn step_tab_size(&mut self, delta: i64, cx: &mut Context<Self>) {
        let size = (i64::try_from(self.file.tab_size).unwrap_or(4) + delta).clamp(1, 16);
        self.write("tab_size", &size.into(), cx);
    }

    fn step_sidebar_opacity(&mut self, up: bool, cx: &mut Context<Self>) {
        let opacity = step_percent(sidebar_opacity(&self.file), up);
        self.write("sidebar_opacity", &f64::from(opacity).into(), cx);
    }

    fn unset(&mut self, key: &str, cx: &mut Context<Self>) {
        self.applied(config::unset_setting(key), cx);
    }

    /// Opens a config file in an editor tab of the main window, creating it if needed.
    fn edit_file(&mut self, name: &str, cx: &mut Context<Self>) {
        let path = config::file_creating(name);
        match path {
            Ok(path) => workspace::open_in_window(vec![path], cx),
            Err(err) => self.error = Some(err.into()),
        }
        cx.notify();
    }

    /// Tab (`forward`) or ⇧Tab: focus the next or previous control, wrapping around.
    fn move_focus(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if forward {
            window.focus_next();
        } else {
            window.focus_prev();
        }
        self.reveal_focus = true;
        cx.notify();
    }

    /// Makes `element` a control: a Tab stop that Space and Enter press (as GPUI clicks a
    /// focused element on them), ringed while it has focus. A mouse click leaves focus on
    /// the window, so the ring shows only for the keyboard.
    fn control(
        &mut self,
        element: Stateful<Div>,
        id: impl Into<SharedString>,
        c: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let focus = self
            .controls
            .entry(id.into())
            .or_insert_with(|| cx.focus_handle().tab_stop(true))
            .clone();
        let focused = focus.is_focused(window);
        let scroll = self.scroll.clone();
        element
            .track_focus(&focus)
            .when(focused, |element| element.shadow(focus_ring(c)))
            .when(focused && self.reveal_focus, |element| {
                element.child(revealer(scroll))
            })
    }

    /// Moves focus from control `from` to control `to`, if `from` has it: for a control
    /// about to go away.
    fn refocus(&self, from: &str, to: &str, window: &mut Window) {
        let focused = self
            .controls
            .get(from)
            .is_some_and(|focus| focus.is_focused(window));
        if focused && let Some(to) = self.controls.get(to) {
            window.focus(to);
        }
    }
}

/// Measures the control it is drawn in, then scrolls the body to show it.
fn revealer(scroll: ScrollHandle) -> impl IntoElement {
    canvas(
        move |bounds, window, _| scroll_into_view(&scroll, bounds, window),
        |_, (), _, _| {},
    )
    .absolute()
    .size_full()
}

/// The focus ring: the accent, just outside the control.
fn focus_ring(c: Colors) -> Vec<BoxShadow> {
    vec![BoxShadow {
        color: c.accent.opacity(0.8),
        offset: point(px(0.), px(0.)),
        blur_radius: px(0.),
        spread_radius: px(2.),
    }]
}

/// Scrolls `scroll`'s view the least that shows all of `bounds`, with a margin.
fn scroll_into_view(scroll: &ScrollHandle, bounds: Bounds<Pixels>, window: &mut Window) {
    let view = scroll.bounds();
    let margin = px(12.);
    let mut offset = scroll.offset();
    if bounds.top() < view.top() + margin {
        offset.y += view.top() + margin - bounds.top();
    } else if bounds.bottom() > view.bottom() - margin {
        offset.y -= bounds.bottom() - (view.bottom() - margin);
    } else {
        return;
    }
    offset.y = offset.y.min(px(0.)).max(-scroll.max_offset().height);
    scroll.set_offset(offset);
    window.refresh();
}

/// A printable key without ⌘, ⌃, ⌥ or fn: `a`, `shift-/`, `space`. F-keys and keys
/// like Return or the arrows aren't printable, so they can be shortcuts on their own.
fn typed_alone(event: &Keystroke) -> bool {
    let modifiers = event.modifiers;
    let held = modifiers.platform || modifiers.control || modifiers.alt || modifiers.function;
    !held && (event.key == "space" || event.key.chars().count() == 1)
}

/// The sidebar opacity in effect: the file's, else the theme's.
fn sidebar_opacity(file: &Settings) -> f32 {
    file.sidebar_opacity
        .unwrap_or_else(|| Theme::named(file.theme).sidebar_bg.a)
}

/// `opacity` moved one 5 % step up or down to a multiple of 5 %, within 0–1.
fn step_percent(opacity: f32, up: bool) -> f32 {
    let percent = (opacity * 100.).round();
    let stepped = if up {
        (percent / 5.).floor() * 5. + 5.
    } else {
        (percent / 5.).ceil() * 5. - 5.
    };
    (stepped / 100.).clamp(0., 1.)
}

/// A theme's card: its background, its accent and a run of its code colors.
fn swatch(name: ThemeName, chosen: bool, c: Colors) -> Stateful<Div> {
    let theme = Theme::named(name);
    let strip =
        [1, 2, 3, 4, 5, 6].map(|index| div().size(px(7.)).rounded_full().bg(theme.ansi[index]));
    div()
        .id(name.key())
        .flex()
        .flex_col()
        .items_center()
        .gap_1()
        .p(px(2.))
        .rounded_md()
        .cursor_pointer()
        .child(
            div()
                .w(px(64.))
                .h(px(44.))
                .p(px(7.))
                .flex()
                .flex_col()
                .justify_between()
                .rounded_md()
                .border_2()
                .border_color(if chosen { c.accent } else { c.divider })
                .bg(theme.editor_bg)
                .child(div().w(px(26.)).h(px(4.)).rounded_full().bg(theme.accent))
                .child(div().flex().gap(px(2.)).children(strip)),
        )
        .child(
            div()
                .text_size(px(11.))
                .text_color(if chosen { c.text } else { c.muted })
                .child(name.label()),
        )
}

/// Theme colors copied out so `cx` stays free for listeners while rendering; the update
/// window draws with the same ones.
#[derive(Clone, Copy)]
pub struct Colors {
    pub bg: Hsla,
    pub card: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub hover: Hsla,
    pub off: Hsla,
    pub accent: Hsla,
    pub divider: Hsla,
    pub error: Hsla,
}

impl Colors {
    pub fn of(theme: &Theme) -> Self {
        Self {
            bg: theme.editor_bg,
            card: theme.hover,
            text: theme.chrome_text,
            muted: theme.muted,
            hover: theme.selected,
            off: theme.selected,
            accent: theme.accent,
            divider: theme.divider,
            error: theme.failure,
        }
    }
}

fn section(title: &'static str, c: Colors, rows: Vec<AnyElement>) -> Div {
    div()
        .flex()
        .flex_col()
        .gap_1()
        .child(
            div()
                .px_1()
                .text_size(px(11.))
                .text_color(c.muted)
                .child(title),
        )
        .child(
            div()
                .flex()
                .flex_col()
                .px_3()
                .rounded_lg()
                .bg(c.card)
                .children(rows),
        )
}

fn row(
    label: &'static str,
    hint: Option<&'static str>,
    c: Colors,
    control: impl IntoElement,
) -> AnyElement {
    div()
        .h(px(44.))
        .flex()
        .items_center()
        .justify_between()
        .gap_4()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .flex()
                .flex_col()
                .child(div().truncate().child(label))
                .children(hint.map(|hint| {
                    div()
                        .truncate()
                        .text_size(px(11.))
                        .text_color(c.muted)
                        .child(hint)
                })),
        )
        .child(div().flex_none().child(control))
        .into_any_element()
}

pub fn button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    c: Colors,
) -> Stateful<Div> {
    inert_button(id, label, c)
        .cursor_pointer()
        .hover(|style| style.bg(c.hover))
}

/// A [`button`] drawn as one that does nothing now.
fn inert_button(
    id: impl Into<ElementId>,
    label: impl Into<SharedString>,
    c: Colors,
) -> Stateful<Div> {
    div()
        .id(id)
        .h(px(24.))
        .min_w(px(24.))
        .px_2()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .border_1()
        .border_color(c.divider)
        .child(label.into())
}

fn stepper(
    this: &mut SettingsWindow,
    id: &'static str,
    value: String,
    c: Colors,
    window: &Window,
    cx: &mut Context<SettingsWindow>,
    step: fn(&mut SettingsWindow, bool, &mut Context<SettingsWindow>),
) -> Div {
    let [less, more] = [false, true].map(|up| {
        let name = format!("{id}-{}", if up { "more" } else { "less" });
        let label = if up { "+" } else { "−" };
        let button = button(ElementId::Name(name.clone().into()), label, c)
            .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| step(this, up, cx)));
        this.control(button, name, c, window, cx)
    });
    div()
        .flex()
        .items_center()
        .gap_1()
        .child(less)
        .child(div().w(px(44.)).flex().justify_center().child(value))
        .child(more)
}

/// A command and its keys. The key box is a button: press it, then press the keys.
fn key_row(
    this: &mut SettingsWindow,
    command: Command,
    c: Colors,
    window: &Window,
    cx: &mut Context<SettingsWindow>,
) -> AnyElement {
    let name = command.key();
    let listening = this.recording == Some(command);
    let keys = keymap::keys_for(&this.keys, command);
    let defaults: Vec<String> = command
        .default_keys()
        .iter()
        .map(|keys| keymap::display(keys))
        .collect();
    let shown: Vec<String> = keys.iter().map(|keys| keymap::display(keys)).collect();
    let changed = shown != defaults;
    let keys_box = div()
        .id(ElementId::Name(format!("keys-{name}").into()))
        .h(px(22.))
        .min_w(px(58.))
        .px_2()
        .flex()
        .items_center()
        .justify_center()
        .rounded_md()
        .border_1()
        .border_color(if listening { c.accent } else { c.divider })
        .cursor_pointer()
        .hover(|style| style.bg(c.hover))
        .text_size(px(12.))
        .text_color(if changed { c.accent } else { c.text })
        .child(match (shown.as_slice(), listening) {
            (_, true) => "Press shortcut…".to_owned(),
            ([], false) => "Not assigned".to_owned(),
            (shown, false) => shown.join(", "),
        })
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| this.record(command, cx)));
    let keys_box = this.control(keys_box, format!("keys-{name}"), c, window, cx);
    let reset = button(ElementId::Name(format!("reset-{name}").into()), "Reset", c)
        .text_size(px(11.))
        .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
            // Reset goes away once the keys are the defaults; focus stays in the row.
            this.refocus(&format!("reset-{name}"), &format!("keys-{name}"), window);
            this.reset_key(command, cx);
        }));
    let reset = this.control(reset, format!("reset-{name}"), c, window, cx);
    div()
        .h(px(32.))
        .flex()
        .items_center()
        .justify_between()
        .gap_3()
        .child(
            div()
                .flex_1()
                .min_w(px(0.))
                .truncate()
                .child(command.title()),
        )
        .child(
            div()
                .flex_none()
                .flex()
                .items_center()
                .gap_2()
                .child(keys_box)
                .child(
                    div()
                        .w(px(48.))
                        .flex()
                        .justify_end()
                        .when(changed, |row| row.child(reset)),
                ),
        )
        .into_any_element()
}

fn toggle(id: &'static str, on: bool, c: Colors) -> Stateful<Div> {
    div()
        .id(id)
        .w(px(34.))
        .h(px(20.))
        .p(px(2.))
        .flex()
        .rounded_full()
        .cursor_pointer()
        .bg(if on { c.accent } else { c.off })
        .when(on, Styled::justify_end)
        .child(div().size(px(16.)).rounded_full().bg(c.text))
}

impl SettingsWindow {
    fn appearance_rows(
        &mut self,
        c: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let chosen = self.file.theme;
        let swatches: Vec<_> = ThemeName::ALL
            .into_iter()
            .map(|name| {
                let swatch = swatch(name, name == chosen, c).on_click(cx.listener(
                    move |this, _: &ClickEvent, _, cx| this.write("theme", &name.key().into(), cx),
                ));
                self.control(swatch, name.key(), c, window, cx)
            })
            .collect();
        let custom = self.file.sidebar_opacity.is_some();
        let percent = (sidebar_opacity(&self.file) * 100.).round();
        // Always there, inert at the theme's opacity: pressed from the keyboard, it keeps
        // focus instead of vanishing with it.
        let reset = if custom {
            button("sidebar-opacity-reset", "Reset", c)
        } else {
            inert_button("sidebar-opacity-reset", "Reset", c).text_color(c.muted)
        }
        .text_size(px(11.))
        .on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            if custom {
                this.unset("sidebar_opacity", cx);
            }
        }));
        let reset = self.control(reset, "sidebar-opacity-reset", c, window, cx);
        let stepper = stepper(
            self,
            "sidebar-opacity",
            format!("{percent}%"),
            c,
            window,
            cx,
            Self::step_sidebar_opacity,
        );
        vec![
            div()
                .py_3()
                .flex()
                .justify_between()
                .children(swatches)
                .into_any_element(),
            row(
                "Sidebar opacity",
                Some("Lower lets the desktop show through"),
                c,
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(reset)
                    .child(stepper),
            ),
        ]
    }

    fn font_rows(&mut self, c: Colors, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let focused = self.font_family.focus_handle(cx).is_focused(window);
        let reveal = focused && self.reveal_focus;
        let scroll = self.scroll.clone();
        let font_size = stepper(
            self,
            "font-size",
            f32::from(self.file.font_size).to_string(),
            c,
            window,
            cx,
            |this, up, cx| this.step_font_size(if up { 1. } else { -1. }, cx),
        );
        vec![
            row(
                "Font family",
                Some("Monospace font recommended"),
                c,
                div()
                    .w(px(180.))
                    .h(px(26.))
                    .px_2()
                    .flex()
                    .items_center()
                    .rounded_md()
                    .border_1()
                    .border_color(if focused { c.accent } else { c.divider })
                    .bg(c.bg)
                    .child(self.font_family.clone())
                    // Tab scrolls it into view as it does the other controls.
                    .when(reveal, |field| field.child(revealer(scroll))),
            ),
            row(
                "Font size",
                Some("⌘= and ⌘- zoom without saving"),
                c,
                font_size,
            ),
        ]
    }

    /// A switch for the boolean setting `key`.
    fn toggle_control(
        &mut self,
        key: &'static str,
        id: &'static str,
        on: bool,
        c: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Stateful<Div> {
        let toggle = toggle(id, on, c).on_click(cx.listener(move |this, _: &ClickEvent, _, cx| {
            this.write(key, &(!on).into(), cx);
        }));
        self.control(toggle, id, c, window, cx)
    }

    fn editor_rows(
        &mut self,
        c: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let tab_size = stepper(
            self,
            "tab-size",
            self.file.tab_size.to_string(),
            c,
            window,
            cx,
            |this, up, cx| this.step_tab_size(if up { 1 } else { -1 }, cx),
        );
        let insert_spaces = self.file.insert_spaces;
        let cursor_blink = self.file.cursor_blink;
        vec![
            row(
                "Tab size",
                Some("Used when file indentation isn't detected"),
                c,
                tab_size,
            ),
            row(
                "Indent with spaces",
                Some("Off indents with tabs"),
                c,
                self.toggle_control(
                    "insert_spaces",
                    "insert-spaces",
                    insert_spaces,
                    c,
                    window,
                    cx,
                ),
            ),
            row(
                "Cursor blink",
                None,
                c,
                self.toggle_control("cursor_blink", "cursor-blink", cursor_blink, c, window, cx),
            ),
        ]
    }

    fn update_rows(
        &mut self,
        c: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<AnyElement> {
        let auto_update = self.file.auto_update;
        // Called, not dispatched, so it doesn't depend on which window is active.
        let check = button("check-for-updates", "Check Now", c).on_click(|_, _, cx| {
            update::check_now(cx);
        });
        vec![
            row(
                "Update automatically",
                Some("Downloads in the background, installs when Kiled quits"),
                c,
                self.toggle_control("auto_update", "auto-update", auto_update, c, window, cx),
            ),
            row(
                concat!("Kiled ", env!("CARGO_PKG_VERSION")),
                None,
                c,
                self.control(check, "check-for-updates", c, window, cx),
            ),
        ]
    }

    /// Every command with the keys it runs on, by group: click a shortcut and press the new
    /// one.
    fn keyboard_sections(
        &mut self,
        c: Colors,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Vec<Div> {
        Group::ALL
            .iter()
            .map(|group| {
                let rows = Command::all()
                    .filter(|command| command.group() == *group)
                    .map(|command| key_row(self, command, c, window, cx))
                    .collect();
                section(group.title(), c, rows)
            })
            .collect()
    }

    fn file_rows(&mut self, c: Colors, window: &Window, cx: &mut Context<Self>) -> Vec<AnyElement> {
        let edit_config = button("edit-config", "Edit", c)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.edit_file("config.toml", cx)));
        let edit_keymap = button("edit-keymap", "Edit", c)
            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.edit_file("keymap.toml", cx)));
        let open_folder = button("open-folder", "Show in Finder", c).on_click(cx.listener(
            |this, _: &ClickEvent, _, cx| {
                if let Err(err) = config::reveal_folder(cx) {
                    this.error = Some(err.into());
                    cx.notify();
                }
            },
        ));
        vec![
            row(
                "config.toml",
                Some("Settings and [servers] overrides"),
                c,
                self.control(edit_config, "edit-config", c, window, cx),
            ),
            row(
                "keymap.toml",
                Some("Key bindings, including two-stroke shortcuts"),
                c,
                self.control(edit_keymap, "edit-keymap", c, window, cx),
            ),
            row(
                "Config folder",
                Some("~/.config/kiled"),
                c,
                self.control(open_folder, "open-folder", c, window, cx),
            ),
        ]
    }
}

impl Render for SettingsWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let c = Colors::of(cx.global::<Theme>());
        let appearance = self.appearance_rows(c, window, cx);
        let font = self.font_rows(c, window, cx);
        let editor = self.editor_rows(c, window, cx);
        let updates = self.update_rows(c, window, cx);
        let keyboard = self.keyboard_sections(c, window, cx);
        let files = self.file_rows(c, window, cx);
        // This frame scrolls the newly focused control into view; later ones leave it be.
        self.reveal_focus = false;
        div()
            .key_context("Settings")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|_, _: &CloseWindow, window, _| window.remove_window()))
            .on_action(cx.listener(|this, _: &FocusNext, window, cx| {
                this.move_focus(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &FocusPrevious, window, cx| {
                this.move_focus(false, window, cx);
            }))
            .capture_key_up(cx.listener(|this, _: &KeyUpEvent, window, _| {
                this.key_released(window);
            }))
            // A click on empty space ends a field edit (blur confirms it).
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &MouseDownEvent, window, _| {
                    window.focus(&this.focus_handle);
                }),
            )
            .size_full()
            .flex()
            .flex_col()
            .bg(c.bg)
            .text_size(px(13.))
            .text_color(c.text)
            .child(
                div()
                    .h(px(TITLEBAR))
                    .flex_none()
                    .flex()
                    .items_center()
                    .justify_center()
                    .text_color(c.muted)
                    .child("Settings"),
            )
            .child(
                div()
                    .id("settings-body")
                    .track_scroll(&self.scroll)
                    .flex_1()
                    .min_h_0()
                    .px_5()
                    .pb_4()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_4()
                    .child(
                        div()
                            .min_h(px(16.))
                            .px_1()
                            .text_size(px(11.))
                            .text_color(c.error)
                            .children(self.error.clone()),
                    )
                    .child(section("THEME", c, appearance))
                    .child(section("FONT", c, font))
                    .child(section("EDITOR", c, editor))
                    .child(section("UPDATES", c, updates))
                    .child(section("FILES", c, files))
                    .child(
                        div()
                            .px_1()
                            .text_size(px(11.))
                            .text_color(c.muted)
                            .child("KEYBOARD — VS Code's keys by default. Click a shortcut, then press a new one; click again to cancel."),
                    )
                    .children(keyboard),
            )
    }
}

#[cfg(test)]
mod tests {
    use gpui::{Modifiers, TestAppContext, VisualTestContext, WindowHandle};

    use super::*;

    fn settings_window(cx: &mut TestAppContext) -> WindowHandle<SettingsWindow> {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_global(Settings::default());
            cx.bind_keys(bindings());
            crate::register_app_actions(cx);
            cx.dispatch_action(&crate::OpenSettings);
        });
        cx.run_until_parked();
        cx.windows()
            .iter()
            .find_map(AnyWindowHandle::downcast::<SettingsWindow>)
            .expect("the Settings window")
    }

    #[test]
    fn opacity_steps_should_land_on_multiples_of_5_percent_within_0_to_1() {
        let steps = [
            (0.72, true),
            (0.72, false),
            (0.7, false),
            (0.98, true),
            (0.02, false),
        ]
        .map(|(opacity, up)| (step_percent(opacity, up) * 100.).round());
        assert_eq!(steps, [75., 70., 65., 100., 0.]);
    }

    #[gpui::test]
    fn a_modifier_on_its_own_should_not_end_recording(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let modifier = Keystroke {
            key: "shift".into(),
            key_char: None,
            modifiers: Modifiers::default(),
        };
        settings
            .update(cx, |this, _, cx| {
                this.record(Command::ToggleSidebar, cx);
                this.recorded(&modifier, cx);
                assert_eq!(this.recording, Some(Command::ToggleSidebar));
            })
            .unwrap();
        settings
            .update(cx, |this, _, cx| this.stop_recording(cx))
            .unwrap();
    }

    #[gpui::test]
    fn recording_should_refuse_bare_a(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, cx| {
                this.keys = keymap::resolve(None).0;
                this.record(Command::ToggleSidebar, cx);
            })
            .unwrap();
        cx.simulate_keystrokes(settings.into(), "a shift-a space");
        settings
            .update(cx, |this, _, cx| {
                assert_eq!(this.recording, Some(Command::ToggleSidebar));
                assert!(this.error.is_some());
                this.stop_recording(cx);
            })
            .unwrap();
    }

    #[test]
    fn f_keys_and_modified_letters_should_be_recordable() {
        let recordable = ["f5", "cmd-a", "alt-a", "ctrl-space", "enter", "up"]
            .map(|keys| !typed_alone(&Keystroke::parse(keys).unwrap()));
        assert_eq!(recordable, [true; 6]);
    }

    #[gpui::test]
    fn escape_should_cancel_recording(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, cx| this.record(Command::ToggleSidebar, cx))
            .unwrap();
        cx.simulate_keystrokes(settings.into(), "escape");
        settings
            .update(cx, |this, _, _| {
                assert_eq!((this.recording, this.error.clone()), (None, None));
            })
            .unwrap();
    }

    #[gpui::test]
    fn escape_should_clear_a_refused_keys_message(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, cx| this.record(Command::ToggleSidebar, cx))
            .unwrap();
        cx.simulate_keystrokes(settings.into(), "a escape");
        settings
            .update(cx, |this, _, _| {
                assert_eq!((this.recording, this.error.clone()), (None, None));
            })
            .unwrap();
    }

    #[gpui::test]
    fn leaving_settings_should_cancel_recording(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        settings
            .update(cx, |this, _, cx| this.record(Command::ToggleSidebar, cx))
            .unwrap();
        VisualTestContext::from_window(settings.into(), cx).deactivate_window();
        settings
            .update(cx, |this, _, _| {
                assert_eq!((this.recording, this.recorder.is_none()), (None, true));
            })
            .unwrap();
    }

    /// Counts the keys that reach it.
    struct Probe {
        focus_handle: FocusHandle,
        keys: usize,
    }

    impl Render for Probe {
        fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            div()
                .track_focus(&self.focus_handle)
                .on_key_down(cx.listener(|this, _: &gpui::KeyDownEvent, _, _| this.keys += 1))
        }
    }

    #[gpui::test]
    fn another_windows_keys_should_still_dispatch_while_recording(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let other = cx.add_window(|window, cx| {
            let focus_handle = cx.focus_handle();
            window.focus(&focus_handle);
            Probe {
                focus_handle,
                keys: 0,
            }
        });
        cx.run_until_parked();
        settings
            .update(cx, |this, _, cx| this.record(Command::ToggleSidebar, cx))
            .unwrap();
        cx.simulate_keystrokes(other.into(), "cmd-s");
        assert_eq!(other.update(cx, |probe, _, _| probe.keys).unwrap(), 1);
        settings
            .update(cx, |this, _, cx| {
                assert_eq!(this.recording, Some(Command::ToggleSidebar));
                this.stop_recording(cx);
            })
            .unwrap();
    }

    #[gpui::test]
    fn recording_should_take_the_next_keystroke_through_real_dispatch(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, cx| {
                this.keys = keymap::resolve(None).0;
                this.record(Command::ToggleSidebar, cx);
            })
            .unwrap();
        // `cmd-s` is Save's, so recording refuses it instead of writing `keymap.toml`.
        cx.simulate_keystrokes(settings.into(), "cmd-s");
        settings
            .update(cx, |this, _, _| {
                assert_eq!(this.recording, None);
                assert_eq!(
                    this.error.clone(),
                    Some("⌘S is already assigned to Save. Choose another shortcut.".into())
                );
            })
            .unwrap();
    }

    /// Presses Tab until `id`'s control has focus; false if it never does.
    fn tab_to(settings: WindowHandle<SettingsWindow>, id: &str, cx: &mut TestAppContext) -> bool {
        for _ in 0..400 {
            cx.simulate_keystrokes(settings.into(), "tab");
            let there = settings
                .update(cx, |this, window, _| {
                    this.controls
                        .get(id)
                        .is_some_and(|focus| focus.is_focused(window))
                })
                .unwrap();
            if there {
                return true;
            }
        }
        false
    }

    #[gpui::test]
    fn tab_and_shift_tab_should_move_through_the_controls(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let field_focused = |settings: WindowHandle<SettingsWindow>, cx: &mut TestAppContext| {
            settings
                .update(cx, |this, window, cx| {
                    this.font_family.focus_handle(cx).is_focused(window)
                })
                .unwrap()
        };
        let mut presses = 0;
        while !field_focused(settings, cx) && presses < 50 {
            cx.simulate_keystrokes(settings.into(), "tab");
            presses += 1;
        }
        assert!(
            field_focused(settings, cx),
            "Tab never reached the font field"
        );
        // Past the field, and back.
        cx.simulate_keystrokes(settings.into(), "tab");
        assert!(!field_focused(settings, cx));
        cx.simulate_keystrokes(settings.into(), "shift-tab");
        assert!(field_focused(settings, cx));
    }

    #[gpui::test]
    fn enter_on_a_focused_shortcut_should_record_and_scroll_it_into_view(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let Some(command) = Command::all().last() else {
            return;
        };
        let id = format!("keys-{}", command.key());
        assert!(tab_to(settings, &id, cx), "Tab never reached {id}");
        let scrolled = settings
            .update(cx, |this, _, _| this.scroll.offset().y)
            .unwrap();
        assert!(scrolled < px(0.), "the last shortcut is below the fold");
        // GPUI clicks a focused element when Enter is released.
        let mut visual = VisualTestContext::from_window(settings.into(), cx);
        visual.simulate_event(gpui::KeyUpEvent {
            keystroke: Keystroke::parse("enter").unwrap(),
        });
        settings
            .update(cx, |this, _, cx| {
                assert_eq!(this.recording, Some(command));
                this.stop_recording(cx);
            })
            .unwrap();
    }

    /// Releases `key`, as GPUI then clicks the focused control on Enter and Space.
    fn release(settings: WindowHandle<SettingsWindow>, key: &str, cx: &mut TestAppContext) {
        VisualTestContext::from_window(settings.into(), cx).simulate_event(gpui::KeyUpEvent {
            keystroke: Keystroke::parse(key).unwrap(),
        });
    }

    /// The first shortcut's key box focused from the keyboard, with `keys` as the bindings.
    fn focus_first_key_box(
        settings: WindowHandle<SettingsWindow>,
        keys: Vec<(String, Command)>,
        cx: &mut TestAppContext,
    ) -> Command {
        let command = Command::all().next().expect("a command");
        settings.update(cx, |this, _, _| this.keys = keys).unwrap();
        let id = format!("keys-{}", command.key());
        assert!(tab_to(settings, &id, cx), "Tab never reached {id}");
        command
    }

    #[gpui::test]
    fn enter_ending_recording_should_not_start_it_again_on_release(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let other = Command::all().last().expect("a command");
        let command = focus_first_key_box(settings, vec![("enter".into(), other)], cx);
        release(settings, "enter", cx);
        assert_eq!(
            settings.update(cx, |this, _, _| this.recording).unwrap(),
            Some(command)
        );
        // Enter is the shortcut pressed (refused: it is taken); its release isn't a click.
        cx.simulate_keystrokes(settings.into(), "enter");
        release(settings, "enter", cx);
        settings
            .update(cx, |this, _, _| {
                assert_eq!(this.recording, None);
                assert!(this.error.is_some());
            })
            .unwrap();
        // The next Enter presses the box again.
        release(settings, "enter", cx);
        settings
            .update(cx, |this, _, cx| {
                assert_eq!(this.recording, Some(command));
                this.stop_recording(cx);
            })
            .unwrap();
    }

    #[gpui::test]
    fn space_while_recording_should_not_cancel_it_on_release(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let command = focus_first_key_box(settings, keymap::resolve(None).0, cx);
        release(settings, "space", cx);
        cx.simulate_keystrokes(settings.into(), "space");
        release(settings, "space", cx);
        settings
            .update(cx, |this, _, cx| {
                assert_eq!(this.recording, Some(command));
                assert!(this.error.is_some(), "Space alone is refused");
                this.stop_recording(cx);
            })
            .unwrap();
    }

    #[gpui::test]
    fn tab_while_recording_should_stop_it_and_move_on(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        let other = Command::all().last().expect("a command");
        // Bound elsewhere, so recording Tab would be refused rather than written.
        let keys = vec![("tab".into(), other), ("shift-tab".into(), other)];
        let command = focus_first_key_box(settings, keys, cx);
        let id = format!("keys-{}", command.key());
        let key_box_focused = |settings: WindowHandle<SettingsWindow>, cx: &mut TestAppContext| {
            settings
                .update(cx, |this, window, _| {
                    this.controls[id.as_str()].is_focused(window)
                })
                .unwrap()
        };
        for key in ["tab", "shift-tab"] {
            settings
                .update(cx, |this, _, cx| this.record(command, cx))
                .unwrap();
            cx.simulate_keystrokes(settings.into(), key);
            settings
                .update(cx, |this, _, _| {
                    assert_eq!((this.recording, this.error.clone()), (None, None));
                })
                .unwrap();
            // Tab went past the box; ⇧Tab came back to it.
            assert_eq!(key_box_focused(settings, cx), key == "shift-tab");
        }
    }

    #[gpui::test]
    fn the_sidebar_opacity_reset_should_stay_in_the_tab_order(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        settings
            .update(cx, |this, _, cx| {
                this.file.sidebar_opacity = None;
                cx.notify();
            })
            .unwrap();
        // At the theme's opacity it does nothing, but it is there to keep focus once pressed.
        assert!(tab_to(settings, "sidebar-opacity-reset", cx));
    }

    #[gpui::test]
    fn tab_to_the_font_field_should_scroll_it_into_view(cx: &mut TestAppContext) {
        let settings = settings_window(cx);
        assert!(tab_to(settings, "sidebar-opacity-more", cx));
        settings
            .update(cx, |this, _, _| {
                let bottom = -this.scroll.max_offset().height;
                this.scroll.set_offset(point(px(0.), bottom));
            })
            .unwrap();
        cx.simulate_keystrokes(settings.into(), "tab");
        let (focused, offset, bottom) = settings
            .update(cx, |this, window, cx| {
                (
                    this.font_family.focus_handle(cx).is_focused(window),
                    this.scroll.offset().y,
                    -this.scroll.max_offset().height,
                )
            })
            .unwrap();
        assert!(focused);
        assert!(offset > bottom, "the font field was left off-screen");
    }

    #[gpui::test]
    fn open_settings_should_open_one_window_and_reuse_it(cx: &mut TestAppContext) {
        cx.update(|cx| {
            cx.set_global(Theme::default());
            cx.set_global(Settings::default());
            crate::register_app_actions(cx);
            cx.dispatch_action(&crate::OpenSettings);
            cx.dispatch_action(&crate::OpenSettings);
        });
        cx.run_until_parked();
        let open = cx
            .windows()
            .iter()
            .filter_map(AnyWindowHandle::downcast::<SettingsWindow>)
            .count();
        assert_eq!(open, 1);
    }
}
