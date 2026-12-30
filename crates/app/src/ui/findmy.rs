//! Find My: people sharing their location with you and your Find My devices
//! and items, as reported by the BlueBubbles Server on your Mac.

use crate::runtime::Runtime;
use crate::session::{Session, SessionEvent};
use crate::ui::media;
use crate::ui::people::{self, Photos};
use crate::ui::time;
use bb_api::{BridgePerson, FindMyDevice, FindMyFriend};
use bb_core::{Names, findmy};
use bb_ui::{ActiveTheme, Avatar, Face, Icon, icon};
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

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
    /// Cached Find My map screenshots keyed by `(person_name, screenshot_at_ms)`.
    shots: HashMap<(String, Option<i64>), Option<Arc<RenderImage>>>,
    loading_shots: HashSet<(String, Option<i64>)>,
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
                    this.load_screenshots(cx);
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
            shots: HashMap::new(),
            loading_shots: HashSet::new(),
            _subscriptions: subscriptions,
        };
        this.load_names(cx);
        this.load_screenshots(cx);
        this
    }

    fn load_screenshots(&mut self, cx: &mut Context<Self>) {
        let session = self.session.read(cx);
        if !session.findmy.bridge_configured {
            return;
        }
        let engine = session.engine.clone();
        let needed: Vec<(String, Option<i64>)> = session
            .findmy
            .bridge_people
            .iter()
            .filter(|p| p.has_screenshot)
            .map(|p| (p.name.clone(), p.screenshot_at_ms))
            .filter(|k| !self.shots.contains_key(k) && !self.loading_shots.contains(k))
            .collect();
        for key in needed {
            self.loading_shots.insert(key.clone());
            let engine = engine.clone();
            let name = key.0.clone();
            let fetch = Runtime::handle(cx).spawn(async move { engine.bridge_screenshot(&name).await });
            cx.spawn(async move |this, cx| {
                let bytes = fetch.await.ok().and_then(|r| r.ok());
                let decoded = match bytes {
                    Some(b) => cx.background_spawn(async move { media::from_bytes(&b) }).await,
                    None => None,
                };
                let _ = this.update(cx, |this, cx| {
                    this.loading_shots.remove(&key);
                    this.shots.insert(key, decoded);
                    cx.notify();
                });
            })
            .detach();
        }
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

    fn bridge_person_row(
        &self,
        ix: usize,
        person: &BridgePerson,
        now: &chrono::DateTime<chrono::Local>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let colors = *cx.colors();
        let m = cx.theme().metrics();
        let place = match (person.label.as_deref(), person.location.as_deref()) {
            (Some(label), Some(loc)) if !label.eq_ignore_ascii_case(loc) => {
                format!("{label} · {loc}")
            }
            _ => person
                .place()
                .map(str::to_owned)
                .unwrap_or_else(|| "No location found".into()),
        };
        let meta = if person.lost {
            match person.age_text.as_deref() {
                Some(age) => Some(format!("Stale · {age}")),
                None => Some("Location unavailable".to_owned()),
            }
        } else if person.is_live() {
            Some("Live".to_owned())
        } else if let Some(age) = person.age_text.as_deref() {
            Some(age.to_owned())
        } else {
            person
                .effective_timestamp_ms()
                .filter(|&ts| ts > 0)
                .map(|ts| time::receipt("Updated", &time::local(ts), now))
        };
        let copy_key = format!("bridge-{ix}");
        let copied = self.copied.as_deref() == Some(copy_key.as_str());
        let copy_val = person
            .location
            .clone()
            .or_else(|| person.display_location.clone());
        let maps_url = person.maps_query().map(findmy::maps_search_url);
        let group: SharedString = format!("findmy-bridge-{ix}").into();
        let shot_key = (person.name.clone(), person.screenshot_at_ms);
        let shot = self.shots.get(&shot_key).cloned().flatten();

        let initials: String = person
            .name
            .split_whitespace()
            .filter_map(|w| w.chars().next())
            .take(2)
            .collect::<String>()
            .to_uppercase();
        let face = if initials.is_empty() {
            Face::Glyph
        } else {
            Face::Initials(initials.into())
        };

        let mut header = div()
            .id(("findmy-bridge", ix))
            .group(group.clone())
            .flex()
            .items_center()
            .gap(px(10.))
            .px(px(10.))
            .py(px(8.))
            .rounded(px(8.))
            .when(maps_url.is_some(), |d| {
                d.cursor_pointer().hover(|s| s.bg(colors.sidebar_hover))
            })
            .child(Avatar::new(face, px(36.)))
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
                                    .child(person.name.clone()),
                            )
                            .when(person.is_live(), |d| {
                                d.child(div().size(px(7.)).rounded_full().bg(colors.sms))
                            }),
                    )
                    .child(
                        div()
                            .text_size(m.small())
                            .text_color(colors.text_secondary)
                            .truncate()
                            .child(place),
                    )
                    .when_some(meta, |d, meta| {
                        d.child(
                            div()
                                .text_size(m.caption())
                                .text_color(if person.lost {
                                    colors.error
                                } else if person.is_live() {
                                    colors.sms
                                } else {
                                    colors.text_tertiary
                                })
                                .child(meta),
                        )
                    }),
            );

        if let Some(copy_val) = copy_val {
            header = header.child(
                div()
                    .id(("copy-bridge", ix))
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

        if let Some(url) = maps_url.clone() {
            header = header
                .child(
                    div()
                        .flex_none()
                        .text_size(m.caption())
                        .text_color(colors.accent)
                        .child("Maps"),
                )
                .on_click(move |_, _, cx| cx.open_url(&url));
        }

        div()
            .flex()
            .flex_col()
            .gap(px(6.))
            .child(header)
            .when_some(shot, |d, image| {
                let click_url = maps_url.clone();
                d.child(
                    div()
                        .id(("findmy-shot", ix))
                        .mx(px(10.))
                        .mb(px(6.))
                        .rounded(px(10.))
                        .overflow_hidden()
                        .border_1()
                        .border_color(colors.separator)
                        .when(click_url.is_some(), |d| d.cursor_pointer())
                        .child(
                            img(image)
                                .w_full()
                                .h(px(220.))
                                .object_fit(ObjectFit::Cover),
                        )
                        .when_some(click_url, |d, url| {
                            d.on_click(move |_, _, cx| cx.open_url(&url))
                        }),
                )
            })
            .into_any_element()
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
        let macos = session.status.features.macos;
        let friends_unsupported_os = macos.is_some_and(|(major, _)| major >= 14);
        let devices_unsupported_os = macos.is_some_and(|(major, _)| major >= 15);
        let now = chrono::Local::now();

        let refreshing = match self.tab {
            Tab::People => state.refreshing_friends || state.refreshing_bridge,
            Tab::Devices => state.refreshing_devices,
        };
        let can_refresh = match self.tab {
            Tab::People => {
                !refreshing
                    && (state.bridge_configured
                        || (private_api && !(friends_unsupported_os && state.friends.is_empty())))
            }
            Tab::Devices => !refreshing && !(devices_unsupported_os && state.devices.is_none()),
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
                if !state.bridge_people.is_empty() || !state.friends.is_empty() {
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(2.))
                        .children(
                            state
                                .bridge_people
                                .iter()
                                .enumerate()
                                .map(|(ix, p)| self.bridge_person_row(ix, p, &now, cx)),
                        )
                        .children(
                            state
                                .friends
                                .iter()
                                .enumerate()
                                .map(|(ix, f)| self.friend_row(ix, f, &now, cx)),
                        )
                        .into_any_element()
                } else if state.bridge_configured {
                    if !state.bridge_loaded && state.refreshing_bridge {
                        empty("Loading locations from Find My Bridge…")
                    } else if let Some(err) = &state.bridge_error {
                        div()
                            .py(px(24.))
                            .px(px(12.))
                            .text_center()
                            .text_size(m.small())
                            .text_color(colors.error)
                            .child(format!("Couldn't reach Find My Bridge: {err}"))
                            .into_any_element()
                    } else {
                        empty("No sightings logged yet. Click Refresh to poll Find My on your Mac.")
                    }
                } else if friends_unsupported_os {
                    empty(
                        "Live Find My Friends isn't available from BlueBubbles Server on macOS 14 \
                         (Sonoma) and later. Configure Find My Bridge in Settings for live \
                         locations, or use shared location pins in chats.",
                    )
                } else if !private_api {
                    empty("Find My Friends needs the BlueBubbles Server's Private API.")
                } else if !state.friends_loaded && state.refreshing_friends {
                    empty("Loading Find My Friends…")
                } else if let Some(err) = &state.friends_error {
                    div()
                        .py(px(24.))
                        .px(px(12.))
                        .text_center()
                        .text_size(m.small())
                        .text_color(colors.error)
                        .child(format!("Couldn't load Find My Friends: {err}"))
                        .into_any_element()
                } else {
                    empty(
                        "No friends are sharing their location, or Find My hasn't refreshed yet. \
                         Click Refresh to check.",
                    )
                }
            }
            Tab::Devices => {
                if let Some(devices) = &state.devices {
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
                } else if devices_unsupported_os {
                    empty(
                        "Find My Devices aren't available from this Mac. On macOS 15 (Sequoia) \
                         and later, Apple encrypts the local Find My cache files.",
                    )
                } else if !state.devices_loaded && state.refreshing_devices {
                    empty("Loading Find My Devices…")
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
                        "Find My Devices aren't available from this Mac. On macOS 15 (Sequoia) \
                         and later, Apple encrypts the local device cache.",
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
                                            .size(px(24.))
                                            .rounded_full()
                                            .flex()
                                            .items_center()
                                            .justify_center()
                                            .bg(colors.text.opacity(0.08))
                                            .when(can_refresh, |d| {
                                                d.cursor_pointer()
                                                    .hover(|s| s.bg(colors.text.opacity(0.15)))
                                            })
                                            .when(!can_refresh, |d| d.opacity(0.4))
                                            .child(
                                                icon(Icon::Refresh, px(13.5)).text_color(
                                                    if refreshing {
                                                        colors.accent
                                                    } else {
                                                        colors.text_secondary
                                                    },
                                                ),
                                            )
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
