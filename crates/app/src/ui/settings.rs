//! Settings, over the window: keeping the app in the tray, spellcheck,
//! notifications (their sound, and a test), and appearance. Opened with Ctrl+, the sidebar's gear or
//! the tray menu.

use crate::credentials;
use crate::runtime::Runtime;
use crate::shell::{self, Shell};
use crate::sound::Sound;
use bb_api::{FindMyBridgeConfig, parse_server_url};
use bb_ui::{ActiveTheme, Icon, Preference, Theme, icon};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::switch::Switch;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

actions!(settings, [CloseSettings]);

pub enum SettingsEvent {
    Close,
}

#[derive(Clone)]
enum Test {
    Sending,
    Sent(String),
    Failed(String),
}

pub struct Settings {
    focus: FocusHandle,
    test: Option<Test>,
    /// What became of the last custom sound picked.
    sound_note: Option<SharedString>,
    bridge_url: Entity<InputState>,
    bridge_token: Entity<InputState>,
    bridge_note: Option<SharedString>,
    bridge_busy: bool,
}

impl EventEmitter<SettingsEvent> for Settings {}

impl Focusable for Settings {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", CloseSettings, Some("Settings"))]);
}

impl Settings {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let saved_url = cx.global::<Shell>().config.findmy_bridge_url.clone();
        let bridge_url = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("https://mac-mini.tail56f8c.ts.net/findmy")
        });
        if let Some(url) = &saved_url {
            bridge_url.update(cx, |s, cx| s.set_value(url.clone(), window, cx));
        }
        let bridge_token = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Bearer token from bridge.token")
                .masked(true)
        });
        if let Some(url) = saved_url {
            let lookup = Runtime::handle(cx).spawn(async move { credentials::load_bridge(&url).await });
            let token_input = bridge_token.clone();
            cx.spawn_in(window, async move |_, cx| {
                if let Ok(Some(token)) = lookup.await {
                    let _ = token_input.update_in(cx, |s, window, cx| {
                        s.set_value(token, window, cx);
                    });
                }
            })
            .detach();
        }
        Self {
            focus: cx.focus_handle(),
            test: None,
            sound_note: None,
            bridge_url,
            bridge_token,
            bridge_note: None,
            bridge_busy: false,
        }
    }

    fn save_bridge(&mut self, cx: &mut Context<Self>) {
        if self.bridge_busy {
            return;
        }
        let raw_url = self.bridge_url.read(cx).value().trim().to_owned();
        let token = self.bridge_token.read(cx).value().trim().to_owned();
        if raw_url.is_empty() {
            self.clear_bridge(cx);
            return;
        }
        let parsed = match parse_server_url(&raw_url) {
            Ok(url) => url,
            Err(_) => {
                self.bridge_note = Some("Enter a valid http:// or https:// URL.".into());
                cx.notify();
                return;
            }
        };
        if token.is_empty() {
            self.bridge_note = Some("Enter the bearer token from bridge.token on your Mac.".into());
            cx.notify();
            return;
        }
        let accept_invalid_certs = cx.global::<Shell>().config.accept_invalid_certs;
        let canonical = raw_url.trim_end_matches('/').to_owned();
        self.bridge_busy = true;
        self.bridge_note = Some("Saving…".into());
        cx.notify();

        let save = Runtime::handle(cx).spawn({
            let canonical = canonical.clone();
            let token = token.clone();
            async move { credentials::save_bridge(&canonical, &token).await }
        });
        cx.spawn(async move |this, cx| {
            let _ = save.await;
            let _ = this.update(cx, |this, cx| {
                this.bridge_busy = false;
                shell::update_config(cx, |c| c.findmy_bridge_url = Some(canonical.clone()));
                if let Some(session) = shell::session(cx) {
                    let mut cfg = FindMyBridgeConfig::new(parsed, token);
                    cfg.accept_invalid_certs = accept_invalid_certs;
                    session.read(cx).engine.set_findmy_bridge(Some(cfg));
                }
                this.bridge_note = Some("Saved. Fetching locations from Find My Bridge…".into());
                cx.notify();
            });
        })
        .detach();
    }

    fn clear_bridge(&mut self, cx: &mut Context<Self>) {
        shell::update_config(cx, |c| c.findmy_bridge_url = None);
        credentials::clear_bridge_fallback();
        if let Some(session) = shell::session(cx) {
            session.read(cx).engine.set_findmy_bridge(None);
        }
        self.bridge_note = Some("Find My Bridge disconnected.".into());
        cx.notify();
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(SettingsEvent::Close);
    }

    /// Uses `sound` and plays it. Custom asks for a file first.
    fn choose_sound(&mut self, sound: Sound, cx: &mut Context<Self>) {
        if sound != Sound::Custom {
            shell::update_config(cx, |c| c.notification_sound = Some(sound.key().into()));
            sound.preview();
            self.sound_note = None;
            cx.notify();
            return;
        }
        let picked = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Use Sound".into()),
        });
        cx.spawn(async move |this, cx| {
            let path = match picked.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                Ok(Err(e)) => {
                    let note = format!("Couldn't open a file picker: {e}");
                    let _ = this.update(cx, |this, cx| {
                        this.sound_note = Some(note.into());
                        cx.notify();
                    });
                    None
                }
                _ => None,
            };
            let Some(path) = path else {
                return;
            };
            let name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let imported = cx
                .background_executor()
                .spawn(async move { Sound::import(&path) })
                .await;
            let _ = this.update(cx, |this, cx| {
                this.sound_note = Some(match imported {
                    Ok(()) => {
                        shell::update_config(cx, |c| {
                            c.notification_sound = Some(Sound::Custom.key().into())
                        });
                        Sound::Custom.preview();
                        format!("Using {name}.").into()
                    }
                    Err(e) => e.into(),
                });
                cx.notify();
            });
        })
        .detach();
    }

    fn send_test(&mut self, cx: &mut Context<Self>) {
        let Some(session) = shell::session(cx) else {
            self.test = Some(Test::Failed("Sign in first".into()));
            cx.notify();
            return;
        };
        self.test = Some(Test::Sending);
        cx.notify();
        let sent = session.read(cx).test_notification(cx);
        cx.spawn(async move |this, cx| {
            let result = sent.await;
            let _ = this.update(cx, |this, cx| {
                this.test = Some(match result {
                    Ok(server) => Test::Sent(server),
                    Err(e) => Test::Failed(e),
                });
                cx.notify();
            });
        })
        .detach();
    }
}

fn set_appearance(preference: Preference, cx: &mut App) {
    let value = match preference {
        Preference::System => None,
        Preference::Light => Some("light".to_owned()),
        Preference::Dark => Some("dark".to_owned()),
    };
    shell::update_config(cx, |c| c.appearance = value);
    Theme::set_preference(preference, cx);
    cx.refresh_windows();
}

impl Render for Settings {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = *cx.colors();
        let m = cx.theme().metrics();
        let config = cx.global::<Shell>().config.clone();
        let tray = shell::tray_shown(cx);
        let preference = cx.theme().preference;

        let caption = |text: SharedString| {
            div()
                .text_size(m.caption())
                .text_color(colors.text_secondary)
                .child(text)
        };
        let heading = |text: &'static str| {
            div()
                .pt(px(18.))
                .pb(px(6.))
                .text_size(m.caption())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text_secondary)
                .child(text)
        };
        let row = |label: &'static str, control: AnyElement, note: Option<SharedString>| {
            div()
                .flex()
                .flex_col()
                .gap(px(4.))
                .py(px(10.))
                .border_b_1()
                .border_color(colors.separator)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .gap(px(16.))
                        .child(div().text_size(m.body()).child(label))
                        .child(control),
                )
                .children(note.map(caption))
        };

        let keep = Switch::new("keep-running")
            .color(colors.accent)
            .checked(config.keep_running())
            .on_click(|on, _, cx| {
                let on = *on;
                shell::update_config(cx, |c| c.keep_running = Some(on));
                cx.refresh_windows();
            });
        let keep_note: SharedString = if !config.keep_running() {
            "Closing the window quits BlueBubbles, and new messages don't notify until you open \
             it again."
                .into()
        } else if tray {
            "Closing the window leaves BlueBubbles in the top bar, so new messages still notify. \
             Quit from its menu or with Ctrl+Q."
                .into()
        } else {
            "Your desktop isn't showing tray icons, so closing the window quits. On GNOME, turn \
             on the AppIndicator extension (Ubuntu has it on by default)."
                .into()
        };
        let spelling = Switch::new("spell-check")
            .color(colors.accent)
            .checked(config.spell_check())
            .on_click(|on, _, cx| {
                let on = *on;
                shell::update_config(cx, |c| c.spell_check = Some(on));
                cx.refresh_windows();
            });
        let notify = Switch::new("notifications")
            .color(colors.accent)
            .checked(config.notifications())
            .on_click(|on, _, cx| {
                let on = *on;
                shell::update_config(cx, |c| c.notifications = Some(on));
                cx.refresh_windows();
            });

        let test_button = div()
            .id("test-notification")
            .px(px(12.))
            .py(px(5.))
            .rounded(px(7.))
            .bg(colors.field)
            .border_1()
            .border_color(colors.field_border)
            .text_size(m.body())
            .cursor_pointer()
            .hover(|d| d.bg(colors.sidebar_hover))
            .child("Send Test Notification")
            .on_click(cx.listener(|this, _, _, cx| this.send_test(cx)));
        let test_note: Option<SharedString> = match &self.test {
            None => None,
            Some(Test::Sending) => Some("Sending…".into()),
            Some(Test::Sent(server)) => Some(
                format!(
                    "Sent to {server}. If nothing appeared, check that BlueBubbles is allowed in \
                     the desktop's notification settings and that Do Not Disturb is off."
                )
                .into(),
            ),
            Some(Test::Failed(e)) => Some(e.clone().into()),
        };

        // A menu, as Messages' Text Tone list is: too many to show at once.
        let chosen = config.notification_sound();
        let this = cx.entity().downgrade();
        let sounds = Button::new("sound")
            .outline()
            .label(chosen.label().trim_end_matches('…'))
            .dropdown_caret(true)
            .dropdown_menu_with_anchor(Anchor::TopRight, move |mut menu, _, _| {
                for sound in Sound::choices() {
                    let this = this.clone();
                    if sound == Sound::System {
                        menu = menu.separator();
                    }
                    menu = menu.item(
                        PopupMenuItem::new(sound.label())
                            .checked(sound == chosen)
                            .on_click(move |_, _, cx| {
                                let _ = this.update(cx, |this, cx| this.choose_sound(sound, cx));
                                cx.refresh_windows();
                            }),
                    );
                }
                menu
            });

        let segment = |label: &'static str, value: Preference| {
            let selected = preference == value;
            div()
                .id(label)
                .px(px(12.))
                .py(px(4.))
                .rounded(px(6.))
                .text_size(m.body())
                .cursor_pointer()
                .when(selected, |d| {
                    d.bg(colors.window).shadow_sm().text_color(colors.text)
                })
                .when(!selected, |d| d.text_color(colors.text_secondary))
                .child(label)
                .on_click(move |_, _, cx| set_appearance(value, cx))
        };
        let appearance = div()
            .flex()
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(8.))
            .bg(colors.search_field)
            .child(segment("System", Preference::System))
            .child(segment("Light", Preference::Light))
            .child(segment("Dark", Preference::Dark));

        let bridge_status: Option<SharedString> = if let Some(note) = &self.bridge_note {
            Some(note.clone())
        } else if let Some(session) = shell::session(cx) {
            let fm = &session.read(cx).findmy;
            if fm.bridge_configured {
                if let Some(err) = &fm.bridge_error {
                    Some(format!("Bridge error: {err}").into())
                } else if fm.refreshing_bridge && !fm.bridge_loaded {
                    Some("Connecting to Find My Bridge…".into())
                } else if fm.bridge_loaded {
                    let n = fm.bridge_people.len();
                    Some(
                        format!(
                            "Connected ({n} {}).",
                            if n == 1 { "person" } else { "people" }
                        )
                        .into(),
                    )
                } else {
                    None
                }
            } else {
                Some(
                    "Optional sidecar on macOS 14+ (FindMyBridge) for live street/city locations \
                     and map screenshots."
                        .into(),
                )
            }
        } else {
            None
        };

        let bridge_section = div()
            .flex()
            .flex_col()
            .gap(px(8.))
            .py(px(10.))
            .border_b_1()
            .border_color(colors.separator)
            .child(
                div()
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .bg(colors.search_field)
                    .flex()
                    .items_center()
                    .child(
                        div()
                            .flex_1()
                            .child(Input::new(&self.bridge_url).appearance(false).text_size(m.body())),
                    ),
            )
            .child(
                div()
                    .h(px(30.))
                    .px(px(8.))
                    .rounded(px(7.))
                    .bg(colors.search_field)
                    .flex()
                    .items_center()
                    .child(
                        div().flex_1().child(
                            Input::new(&self.bridge_token)
                                .appearance(false)
                                .text_size(m.body()),
                        ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(8.))
                    .child(
                        div()
                            .id("save-bridge")
                            .px(px(12.))
                            .py(px(5.))
                            .rounded(px(7.))
                            .bg(colors.accent)
                            .text_size(m.body())
                            .text_color(gpui_kit::white())
                            .cursor_pointer()
                            .child(if self.bridge_busy { "Saving…" } else { "Save" })
                            .on_click(cx.listener(|this, _, _, cx| this.save_bridge(cx))),
                    )
                    .when(config.findmy_bridge_url.is_some(), |d| {
                        d.child(
                            div()
                                .id("clear-bridge")
                                .px(px(12.))
                                .py(px(5.))
                                .rounded(px(7.))
                                .bg(colors.field)
                                .border_1()
                                .border_color(colors.field_border)
                                .text_size(m.body())
                                .cursor_pointer()
                                .hover(|d| d.bg(colors.sidebar_hover))
                                .child("Disconnect")
                                .on_click(cx.listener(|this, _, _, cx| this.clear_bridge(cx))),
                        )
                    }),
            )
            .children(bridge_status.map(caption));

        let panel = div()
            .id("settings-panel")
            .w(px(500.))
            .max_h(window.viewport_size().height - px(112.))
            .overflow_y_scroll()
            .px(px(24.))
            .pt(px(16.))
            .pb(px(24.))
            .rounded(px(14.))
            .bg(colors.popover)
            .border_1()
            .border_color(colors.popover_border)
            .shadow_lg()
            // Clicks inside don't reach the backdrop, which closes.
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(m.title())
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Settings"),
                    )
                    .child(
                        div()
                            .id("close-settings")
                            .size(px(24.))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .cursor_pointer()
                            .bg(colors.text.opacity(0.08))
                            .hover(|d| d.bg(colors.text.opacity(0.15)))
                            .child(
                                icon(Icon::WindowClose, px(14.)).text_color(colors.text_secondary),
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.close(cx))),
                    ),
            )
            .child(heading("GENERAL"))
            .child(row(
                "Keep running when the window is closed",
                keep.into_any_element(),
                Some(keep_note),
            ))
            .child(row(
                "Check spelling while typing",
                spelling.into_any_element(),
                Some(
                    "Right-click an underlined word for suggestions. Words you add are kept in \
                     ~/.config/bluebubbles-gpui/dictionary.txt."
                        .into(),
                ),
            ))
            .child(heading("NOTIFICATIONS"))
            .child(row(
                "Show notifications for new messages",
                notify.into_any_element(),
                None,
            ))
            .child(row(
                "Sound",
                sounds.into_any_element(),
                self.sound_note.clone(),
            ))
            .child(row(
                "Check notifications",
                test_button.into_any_element(),
                test_note,
            ))
            .child(heading("FIND MY BRIDGE"))
            .child(bridge_section)
            .child(heading("APPEARANCE"))
            .child(row("Theme", appearance.into_any_element(), None).border_b(px(0.)));

        div()
            .id("settings")
            .key_context("Settings")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CloseSettings, _, cx| this.close(cx)))
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            // Hung from the top like a sheet, so it grows downward when a
            // note appears instead of shifting under the pointer.
            .pt(px(72.))
            .bg(gpui_kit::black().opacity(0.25))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close(cx)),
            )
            .child(panel)
    }
}
