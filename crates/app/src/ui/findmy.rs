//! Find My: people sharing their location with you and your Find My devices
//! and items, as reported by the BlueBubbles Server on your Mac.

use crate::session::{Session, SessionEvent};
use crate::ui::people::{self, Photos};
use crate::ui::time;
use bb_api::{FindMyDevice, FindMyFriend};
use bb_core::{Names, findmy};
use bb_ui::{ActiveTheme, Avatar, Icon, icon};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;

actions!(findmy, [CloseFindMy]);

pub enum FindMyEvent {
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Tab {
    People,
    Devices,
}

pub struct FindMy {
    session: Entity<Session>,
    focus: FocusHandle,
    tab: Tab,
    names: Names,
    photos: Photos,
    copied: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl EventEmitter<FindMyEvent> for FindMy {}

impl Focusable for FindMy {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus.clone()
    }
}

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", CloseFindMy, Some("FindMy"))]);
}

impl FindMy {
    pub fn new(session: Entity<Session>, _: &mut Window, cx: &mut Context<Self>) -> Self {
        let subscriptions = vec![cx.subscribe(&session, |this, _, event: &SessionEvent, cx| {
            match event {
                SessionEvent::FindMy => {
                    this.load_names(cx);
                    cx.notify();
                }
                SessionEvent::ContactsChanged => {
                    this.photos = Photos::default();
                    this.load_names(cx);
                }
                SessionEvent::Status => cx.notify(),
                _ => {}
            }
        })];
        session.read(cx).engine.load_findmy();
        let mut this = Self {
            session,
            focus: cx.focus_handle(),
            tab: Tab::People,
            names: Names::default(),
            photos: Photos::default(),
            copied: None,
            _subscriptions: subscriptions,
        };
        this.load_names(cx);
        this
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        cx.emit(FindMyEvent::Close);
    }

    fn load_names(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        let addresses: Vec<String> = session
            .findmy
            .friends
            .iter()
            .filter_map(|f| f.address().map(str::to_owned))
            .collect();
        if addresses.is_empty() {
            return;
        }
        let store = session.store.clone();
        let region = session.region;
        let photos = self.photos.clone();
        let task = cx.background_spawn(async move {
            let names = Names::load(&store, region, addresses.iter().map(String::as_str))?;
            let photos = photos.load_more(&store, &names, addresses.iter().map(String::as_str));
            Ok::<_, bb_store::StoreError>((names, photos))
        });
        cx.spawn(async move |this, cx| {
            if let Ok((names, photos)) = task.await {
                let _ = this.update(cx, |this, cx| {
                    this.names = names;
                    this.photos = photos;
                    cx.notify();
                });
            }
        })
        .detach();
    }

    fn refresh(&mut self, cx: &mut Context<Self>) {
        let engine = &self.session.read(cx).engine;
        match self.tab {
            Tab::People => engine.refresh_findmy_friends(),
            Tab::Devices => engine.refresh_findmy_devices(),
        }
    }

    fn copy_text(&mut self, key: String, value: String, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(value));
        self.copied = Some(key);
        cx.notify();
    }

    fn friend_row(
        &self,
        ix: usize,
        friend: &FindMyFriend,
        now: &chrono::DateTime<chrono::Local>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = *cx.colors();
        let m = cx.theme().metrics();
        let addr = friend.address().unwrap_or("Unknown");
        let name = self.names.full(addr);
        let location = friend
            .display_location()
            .unwrap_or_else(|| "No location found".into());
        let coords = friend.lat_lng();
        let meta = if friend.is_locating_in_progress {
            Some("Locating…".to_owned())
        } else if friend.is_live() {
            Some("Live".to_owned())
        } else {
            friend
                .last_updated
                .filter(|&ts| ts > 0)
                .map(|ts| time::receipt("Updated", &time::local(ts), now))
        };
        let copy_key = format!("friend-{ix}");
        let copied = self.copied.as_deref() == Some(copy_key.as_str());
        let copy_val = friend
            .long_address
            .clone()
            .or_else(|| friend.short_address.clone())
            .or_else(|| coords.map(|(lat, lng)| format!("{lat:.6}, {lng:.6}")));
        let group: SharedString = format!("findmy-friend-{ix}").into();

        let mut row = div()
            .id(("findmy-friend", ix))
            .group(group.clone())
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .when(coords.is_some(), |d| {
                d.cursor_pointer().hover(|s| s.bg(colors.sidebar_hover))
            })
            .child(Avatar::new(
                people::face(&self.names, &self.photos, addr),
                px(36.),
            ))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.))
                            .child(
                                div()
                                    .text_size(m.body())
                                    .font_weight(FontWeight::MEDIUM)
                                    .truncate()
                                    .child(name),
                            )
                            .when(friend.is_live(), |d| {
                                d.child(div().size(px(7.)).rounded_full().bg(colors.sms))
                            }),
                    )
                    .child(
                        div()
                            .text_size(m.small())
                            .text_color(colors.text_secondary)
                            .truncate()
                            .child(location),
                    )
                    .when_some(meta, |d, meta| {
                        d.child(
                            div()
                                .text_size(m.caption())
                                .text_color(if friend.is_live() {
                                    colors.sms
                                } else {
                                    colors.text_tertiary
                                })
                                .child(meta),
                        )
                    }),
            );

        if let Some(copy_val) = copy_val {
            row = row.child(
                div()
                    .id(("copy-friend", ix))
                    .flex_none()
                    .px(px(6.))
                    .py(px(3.))
                    .rounded(px(5.))
                    .text_size(m.caption())
                    .text_color(if copied {
                        colors.text_secondary
                    } else {
                        gpui_kit::transparent_black()
                    })
                    .group_hover(group, move |s| s.text_color(colors.text_secondary))
                    .hover(|s| s.bg(colors.field))
                    .cursor_pointer()
                    .child(if copied { "Copied" } else { "Copy" })
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        cx.stop_propagation();
                        this.copy_text(copy_key.clone(), copy_val.clone(), cx);
                    })),
            );
        }

        if let Some((lat, lng)) = coords {
            let url = findmy::maps_url(lat, lng);
            row = row
                .child(
                    div()
                        .flex_none()
                        .text_size(m.caption())
                        .text_color(colors.accent)
                        .child("Maps"),
                )
                .on_click(move |_, _, cx| cx.open_url(&url));
        }

        row.into_any_element()
    }

    fn device_row(
        &self,
        ix: usize,
        device: &FindMyDevice,
        now: &chrono::DateTime<chrono::Local>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = *cx.colors();
        let m = cx.theme().metrics();
        let name = device.display_name().to_owned();
        let location = device
            .display_location()
            .unwrap_or_else(|| "No location found".into());
        let coords = device.lat_lng();
        let emoji = device
            .role
            .as_ref()
            .and_then(|r| r.emoji.clone())
            .filter(|e| !e.trim().is_empty());
        let mut details = Vec::new();
        if let Some(model) = device
            .model_display_name
            .as_deref()
            .or(device.device_display_name.as_deref())
            .filter(|s| !s.trim().is_empty() && *s != name)
        {
            details.push(model.to_owned());
        }
        if let Some(pct) = device.battery_percent() {
            details.push(format!("{pct}%"));
        }
        if let Some(ts) = device
            .effective_location()
            .and_then(|l| l.time_stamp)
            .filter(|&ts| ts > 0)
        {
            details.push(time::receipt("Updated", &time::local(ts), now));
        }
        let meta = (!details.is_empty()).then(|| details.join(" · "));

        let badge = div()
            .size(px(36.))
            .flex_none()
            .rounded_full()
            .bg(colors.received)
            .flex()
            .items_center()
            .justify_center()
            .map(|d| match emoji {
                Some(e) => d.text_size(px(18.)).child(e),
                None => d.child(icon(Icon::Location, px(17.)).text_color(colors.accent)),
            });

        let mut row = div()
            .id(("findmy-device", ix))
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .when(coords.is_some(), |d| {
                d.cursor_pointer().hover(|s| s.bg(colors.sidebar_hover))
            })
            .child(badge)
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(1.))
                    .child(
                        div()
                            .text_size(m.body())
                            .font_weight(FontWeight::MEDIUM)
                            .truncate()
                            .child(name),
                    )
                    .child(
                        div()
                            .text_size(m.small())
                            .text_color(colors.text_secondary)
                            .truncate()
                            .child(location),
                    )
                    .when_some(meta, |d, meta| {
                        d.child(
                            div()
                                .text_size(m.caption())
                                .text_color(colors.text_tertiary)
                                .truncate()
                                .child(meta),
                        )
                    }),
            );

        if let Some((lat, lng)) = coords {
            let url = findmy::maps_url(lat, lng);
            row = row
                .child(
                    div()
                        .flex_none()
                        .text_size(m.caption())
                        .text_color(colors.accent)
                        .child("Maps"),
                )
                .on_click(move |_, _, cx| cx.open_url(&url));
        }

        row.into_any_element()
    }
}

impl Render for FindMy {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = *cx.colors();
        let m = cx.theme().metrics();
        let session = self.session.read(cx);
        let state = session.findmy.clone();
        let private_api = session.status.features.private_api;
        let now = chrono::Local::now();

        let refreshing = match self.tab {
            Tab::People => state.refreshing_friends,
            Tab::Devices => state.refreshing_devices,
        };
        let can_refresh = match self.tab {
            Tab::People => private_api && !refreshing,
            Tab::Devices => !refreshing,
        };

        let segment = |label: &'static str, tab: Tab| {
            let selected = self.tab == tab;
            div()
                .id(label)
                .flex_1()
                .px(px(12.))
                .py(px(4.))
                .rounded(px(6.))
                .text_size(m.body())
                .text_center()
                .cursor_pointer()
                .when(selected, |d| {
                    d.bg(colors.window).shadow_sm().text_color(colors.text)
                })
                .when(!selected, |d| d.text_color(colors.text_secondary))
                .child(label)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.tab = tab;
                    cx.notify();
                }))
        };

        let tabs = div()
            .flex()
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(8.))
            .bg(colors.search_field)
            .child(segment("People", Tab::People))
            .child(segment("Devices", Tab::Devices));

        let empty = |text: &'static str| {
            div()
                .py(px(28.))
                .px(px(12.))
                .text_center()
                .text_size(m.small())
                .text_color(colors.text_secondary)
                .child(text)
                .into_any_element()
        };

        let body: AnyElement = match self.tab {
            Tab::People => {
                if !private_api {
                    empty("Find My Friends needs the BlueBubbles Server's Private API.")
                } else if !state.friends_loaded && state.refreshing_friends {
                    empty("Loading Find My Friends…")
                } else if state.friends.is_empty() {
                    if let Some(err) = &state.friends_error {
                        div()
                            .py(px(24.))
                            .px(px(12.))
                            .text_center()
                            .text_size(m.small())
                            .text_color(colors.error)
                            .child(format!("Couldn't load Find My Friends: {err}"))
                            .into_any_element()
                    } else {
                        empty("No friends are sharing their location, or Find My hasn't refreshed yet. Click Refresh to check.")
                    }
                } else {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(
                            state
                                .friends
                                .iter()
                                .enumerate()
                                .map(|(ix, f)| self.friend_row(ix, f, &now, cx)),
                        )
                        .into_any_element()
                }
            }
            Tab::Devices => {
                if !state.devices_loaded && state.refreshing_devices {
                    empty("Loading Find My Devices…")
                } else if let Some(devices) = &state.devices {
                    if devices.is_empty() {
                        empty("No Find My devices or items found.")
                    } else {
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.))
                            .children(
                                devices
                                    .iter()
                                    .enumerate()
                                    .map(|(ix, d)| self.device_row(ix, d, &now, cx)),
                            )
                            .into_any_element()
                    }
                } else if let Some(err) = &state.devices_error {
                    div()
                        .py(px(24.))
                        .px(px(12.))
                        .text_center()
                        .text_size(m.small())
                        .text_color(colors.error)
                        .child(format!("Couldn't load Find My Devices: {err}"))
                        .into_any_element()
                } else {
                    empty(
                        "Find My Devices aren't available from this Mac. On macOS Sequoia and \
                         later, Apple encrypts the local device cache; People still works.",
                    )
                }
            }
        };

        let panel = div()
            .id("findmy-panel")
            .w(px(500.))
            .max_h(window.viewport_size().height - px(112.))
            .flex()
            .flex_col()
            .rounded(px(14.))
            .bg(colors.popover)
            .border_1()
            .border_color(colors.popover_border)
            .shadow_lg()
            .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .px(px(20.))
                    .pt(px(16.))
                    .pb(px(12.))
                    .flex()
                    .flex_col()
                    .gap(px(12.))
                    .border_b_1()
                    .border_color(colors.separator)
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(icon(Icon::Location, px(18.)).text_color(colors.accent))
                                    .child(
                                        div()
                                            .text_size(m.title())
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("Find My"),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.))
                                    .child(
                                        div()
                                            .id("refresh-findmy")
                                            .px(px(10.))
                                            .py(px(4.))
                                            .rounded(px(7.))
                                            .bg(colors.field)
                                            .border_1()
                                            .border_color(colors.field_border)
                                            .text_size(m.small())
                                            .when(can_refresh, |d| {
                                                d.cursor_pointer()
                                                    .hover(|s| s.bg(colors.sidebar_hover))
                                            })
                                            .when(!can_refresh, |d| {
                                                d.opacity(0.55).text_color(colors.text_secondary)
                                            })
                                            .child(if refreshing {
                                                "Refreshing…"
                                            } else {
                                                "Refresh"
                                            })
                                            .when(can_refresh, |d| {
                                                d.on_click(cx.listener(|this, _, _, cx| {
                                                    this.refresh(cx)
                                                }))
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("close-findmy")
                                            .size(px(24.))
                                            .rounded_full()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .cursor_pointer()
                                            .bg(colors.text.opacity(0.08))
                                            .hover(|d| d.bg(colors.text.opacity(0.15)))
                                            .child(
                                                icon(Icon::WindowClose, px(14.))
                                                    .text_color(colors.text_secondary),
                                            )
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.close(cx)),
                                            ),
                                    ),
                            ),
                    )
                    .child(tabs),
            )
            .child(
                div()
                    .id("findmy-scroll")
                    .flex_1()
                    .min_h(px(120.))
                    .overflow_y_scroll()
                    .p(px(12.))
                    .child(body),
            );

        div()
            .id("findmy")
            .key_context("FindMy")
            .track_focus(&self.focus)
            .on_action(cx.listener(|this, _: &CloseFindMy, _, cx| this.close(cx)))
            .absolute()
            .inset_0()
            .flex()
            .flex_col()
            .items_center()
            .pt(px(72.))
            .bg(gpui_kit::black().opacity(0.25))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| this.close(cx)),
            )
            .child(panel)
    }
}
