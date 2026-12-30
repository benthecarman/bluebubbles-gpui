//! One conversation: the header, the transcript and the composer.
//!
//! Clicking the name or picture in the header shows the conversation's
//! details: who is in it, at which addresses, over which service.
//!
//! Photos download as they come into the transcript and are drawn from
//! small decoded copies; other files download when clicked and open in
//! the system's app for them.

use super::message_text::MessageText;
use crate::runtime::Runtime;
use crate::session::{Session, SessionEvent};
use crate::ui::composer::{Composer, ReplyTo};
use crate::ui::media;
use crate::ui::people::{self, Photos};
use crate::ui::time;
use crate::ui::transcript::{
    self, Bubble as Item_, Item, Key, Kind, Link, Media, MediaKind, Quote, Receipt, Transcript,
};
use crate::ui::window_controls::{self, Side};
use bb_core::app_message::{AppKind, AppMessage};
use bb_core::findmy::{self, LocationPin};
use bb_core::{Names, Reaction, Tapback, tapback};
use bb_store::{AttachmentRow, ChatRow, MessageRow};
use bb_ui::theme::{GROUP_GAP, GROUPED_GAP, TAIL};
use bb_ui::{ActiveTheme, Avatar, Bubble, Face, Icon, Tail, icon};
use gpui_kit::component::menu::{ContextMenuExt, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::prelude::FluentBuilder;
use gpui_kit::*;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

/// Messages read from the cache at a time.
const PAGE: usize = 60;
/// Load older messages when the top is this close.
const LOAD_WITHIN: usize = 6;
const SMALL_AVATAR: f32 = 28.;
/// Photos up to this size download as soon as they're in the transcript.
const AUTO_DOWNLOAD_MAX: i64 = 40_000_000;
/// Room above a bubble for its tapback badge.
const BADGE_ROOM: f32 = 16.;

const DETAILS_WIDTH: f32 = 300.;

actions!(conversation, [CloseDetails]);

pub fn init(cx: &mut App) {
    cx.bind_keys([KeyBinding::new("escape", CloseDetails, Some("ChatDetails"))]);
}

/// Decoded photos by attachment GUID; `None` when the file isn't an
/// image we can decode (it shows as a file instead).
type Thumbs = HashMap<String, Option<Arc<RenderImage>>>;

/// Parsed `.loc.vcf` shared location pins by attachment GUID.
type Locations = HashMap<String, Option<LocationPin>>;

pub struct Conversation {
    session: Entity<Session>,
    pub chat_id: i64,
    chat: Option<ChatRow>,
    rows: Vec<MessageRow>,
    limit: usize,
    names: Names,
    photos: Photos,
    transcript: Rc<Transcript>,
    list: ListState,
    composer: Option<Entity<Composer>>,
    reloading: bool,
    reload_again: bool,
    wants_older: bool,
    /// Stop auto-fetching older history after an error until the user scrolls
    /// or the connection recovers.
    history_failed: bool,
    /// Last seen connection/synced state so retries run on recovery, not every
    /// periodic sync tick.
    was_online: bool,
    was_synced: bool,
    /// Read the cache again on the next render (from places without a
    /// window).
    pending_reload: bool,
    associated: HashMap<String, Vec<MessageRow>>,
    originals: HashMap<String, MessageRow>,
    thumbs: Rc<Thumbs>,
    locations: Rc<Locations>,
    decoding: HashSet<String>,
    /// Downloads asked of the engine, so each is asked once.
    requested: HashSet<String>,
    /// Files clicked before they were downloaded; they open on arrival.
    opening: Rc<HashSet<String>>,
    /// Photos copied before they were downloaded; they copy on arrival.
    copying: HashSet<String>,
    /// The details popover under the header is open.
    details: bool,
    details_focus: FocusHandle,
    /// The address last copied from the details, to say so.
    copied: Option<String>,
    /// Cached Find My map screenshots from the bridge, keyed by `(name, screenshot_at_ms)`.
    bridge_shots: HashMap<(String, Option<i64>), Option<Arc<RenderImage>>>,
    loading_bridge_shots: HashSet<(String, Option<i64>)>,
    _subscriptions: Vec<Subscription>,
}

impl Conversation {
    pub fn new(
        session: Entity<Session>,
        chat_id: i64,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let list = ListState::new(0, ListAlignment::Bottom, px(1200.));
        list.set_follow_mode(FollowMode::Tail);
        let weak = cx.entity().downgrade();
        list.set_scroll_handler(move |event, _, cx| {
            if event.visible_range.start < LOAD_WITHIN {
                // Not now: the list is still borrowed while it scrolls.
                let weak = weak.clone();
                cx.defer(move |cx| {
                    let _ = weak.update(cx, |this, cx| this.load_older(cx));
                });
            }
        });
        let subscriptions = vec![cx.subscribe_in(
            &session,
            window,
            move |this, _, event: &SessionEvent, window, cx| match event {
                SessionEvent::Changed(changes) if changes.chats.contains(&this.chat_id) => {
                    this.reload(window, cx)
                }
                SessionEvent::ContactsChanged => {
                    this.photos = Photos::default();
                    this.reload(window, cx);
                }
                SessionEvent::Typing { chat_id } if *chat_id == this.chat_id => this.rebuild(cx),
                SessionEvent::FindMy => {
                    if this.details {
                        this.load_bridge_screenshots(cx);
                    }
                    cx.notify();
                }
                SessionEvent::HistoryFailed { chat_id } if *chat_id == this.chat_id => {
                    this.wants_older = false;
                    this.history_failed = true;
                }
                SessionEvent::Status => {
                    let status = &this.session.read(cx).status;
                    let online = status.connection == bb_core::Connection::Online;
                    let synced = status.synced;
                    let recovered = (online && !this.was_online) || (synced && !this.was_synced);
                    this.was_online = online;
                    this.was_synced = synced;
                    if recovered {
                        this.history_failed = false;
                        // Retry any media downloads that gave up while offline
                        // or during initial sync.
                        this.requested.clear();
                        this.fetch_media(cx);
                        this.ensure_history(cx);
                    }
                }
                _ => {}
            },
        )];
        let initial_status = session.read(cx).status.clone();
        let mut this = Self {
            session,
            chat_id,
            chat: None,
            rows: Vec::new(),
            limit: PAGE,
            names: Names::default(),
            photos: Photos::default(),
            transcript: Rc::new(Transcript {
                items: Vec::new(),
                keys: Vec::new(),
            }),
            list,
            composer: None,
            reloading: false,
            reload_again: false,
            wants_older: false,
            history_failed: false,
            was_online: initial_status.connection == bb_core::Connection::Online,
            was_synced: initial_status.synced,
            pending_reload: false,
            associated: HashMap::new(),
            originals: HashMap::new(),
            thumbs: Rc::default(),
            locations: Rc::default(),
            decoding: HashSet::new(),
            requested: HashSet::new(),
            opening: Rc::default(),
            copying: HashSet::new(),
            details: false,
            details_focus: cx.focus_handle(),
            copied: None,
            bridge_shots: HashMap::new(),
            loading_bridge_shots: HashSet::new(),
            _subscriptions: subscriptions,
        };
        this.reload(window, cx);
        this
    }

    pub fn focus_composer(&self, window: &mut Window, cx: &mut App) {
        if let Some(composer) = &self.composer {
            Composer::focus(composer, window, cx);
        }
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.reloading {
            self.reload_again = true;
            return;
        }
        self.reloading = true;
        let session = self.session.read(cx);
        let store = session.store.clone();
        let region = session.region;
        let chat_id = self.chat_id;
        let limit = self.limit;
        let photos = self.photos.clone();
        let task = cx.background_spawn(async move {
            let chat = store.chat(chat_id)?;
            let rows = store.messages_before(chat_id, None, limit as u32)?;
            let guids: Vec<String> = rows.iter().map(|m| m.guid.clone()).collect();
            let mut associated: HashMap<String, Vec<MessageRow>> = HashMap::new();
            for a in store.associated(&guids)? {
                if let Some(on) = a.associated_guid.clone() {
                    associated.entry(on).or_default().push(a);
                }
            }
            let mut originals = HashMap::new();
            for guid in rows
                .iter()
                .filter_map(|m| m.thread_originator_guid.as_ref())
            {
                if originals.contains_key(guid) {
                    continue;
                }
                let found = match rows.iter().find(|r| &r.guid == guid) {
                    Some(r) => Some(r.clone()),
                    None => store.message_by_guid(guid)?,
                };
                if let Some(original) = found {
                    originals.insert(guid.clone(), original);
                }
            }
            let mut addresses: Vec<String> =
                chat.iter().flat_map(|c| c.participants.clone()).collect();
            addresses.extend(rows.iter().filter_map(|m| m.sender.clone()));
            addresses.extend(rows.iter().filter_map(|m| m.other_address.clone()));
            addresses.extend(originals.values().filter_map(|m| m.sender.clone()));
            let names = Names::load(&store, region, addresses.iter().map(String::as_str))?;
            let photos = photos.load_more(&store, &names, addresses.iter().map(String::as_str));
            Ok::<_, bb_store::StoreError>((chat, rows, associated, originals, names, photos))
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.reloading = false;
                match result {
                    Ok((chat, rows, associated, originals, names, photos)) => {
                        if this.composer.is_none()
                            && let Some(chat) = &chat
                        {
                            let session = this.session.clone();
                            this.composer =
                                Some(cx.new(|cx| Composer::new(session, chat, window, cx)));
                            this.focus_composer(window, cx);
                        }
                        this.chat = chat;
                        this.rows = rows;
                        this.associated = associated;
                        this.originals = originals;
                        this.names = names;
                        this.photos = photos;
                        this.rebuild(cx);
                    }
                    Err(e) => tracing::error!("reading messages: {e}"),
                }
                if std::mem::take(&mut this.reload_again) {
                    this.reload(window, cx);
                }
            });
        })
        .detach();
    }

    fn rebuild(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = &self.chat else {
            return;
        };
        let typing = self.session.read(cx).is_typing(self.chat_id);
        let service = people::chat_service(chat);
        let now = chrono::Local::now();
        let to_local = |ms: i64| time::local(ms);
        let next = transcript::build(
            &self.rows,
            &transcript::Context {
                names: &self.names,
                is_group: chat.is_group(),
                chat_service: &service,
                now,
                to_local: &to_local,
                typing,
                associated: &self.associated,
                originals: &self.originals,
            },
        );
        self.splice(&next.keys);
        self.transcript = Rc::new(next);
        self.wants_older = false;
        self.fetch_media(cx);
        self.ensure_history(cx);
        cx.notify();
    }

    /// Fetches messages from the server when a chat hasn't loaded its first
    /// page yet (e.g. outside the prefetched top chats) or doesn't yet have a
    /// full page locally, so opening a chat never stalls at 1 message.
    fn ensure_history(&mut self, cx: &mut Context<Self>) {
        if self.wants_older || self.reloading || self.history_failed {
            return;
        }
        let Some(chat) = &self.chat else {
            return;
        };
        if chat.history_done {
            return;
        }
        if !chat.history_started || self.rows.len() < self.limit {
            self.wants_older = true;
            self.session.read(cx).engine.load_older(self.chat_id);
        }
    }

    /// Downloads the photos in the transcript, decodes the ones on disk,
    /// and opens files that were clicked before they arrived. The newest,
    /// at the bottom where the transcript opens, go first.
    fn fetch_media(&mut self, cx: &mut Context<Self>) {
        let engine = self.session.read(cx).engine.clone();
        let transcript = self.transcript.clone();
        let mut wanted = Vec::new();
        let mut decode = Vec::new();
        let mut parse_locs = Vec::new();
        let mut copy_paths = Vec::new();
        for item in &transcript.items {
            let Item::Bubble(b) = item else {
                continue;
            };
            let photos = b
                .media
                .iter()
                .filter(|m| matches!(m.kind, MediaKind::Image | MediaKind::Video))
                .map(|m| (&m.attachment, m.kind == MediaKind::Video))
                .chain(
                    b.link
                        .as_ref()
                        .and_then(|l| l.image.as_ref())
                        .map(|a| (a, false)),
                );
            for (a, video) in photos {
                match on_disk(a) {
                    Some(path) => {
                        if !self.thumbs.contains_key(&a.guid)
                            && self.decoding.insert(a.guid.clone())
                        {
                            decode.push((a.guid.clone(), path, video));
                        }
                    }
                    None => {
                        if a.total_bytes.unwrap_or(0) <= AUTO_DOWNLOAD_MAX
                            && self.requested.insert(a.guid.clone())
                        {
                            wanted.push(a.guid.clone());
                        }
                    }
                }
            }
            for m in b.media.iter().filter(|m| m.kind == MediaKind::Location) {
                let a = &m.attachment;
                match on_disk(a) {
                    Some(path) => {
                        if !self.locations.contains_key(&a.guid)
                            && self.decoding.insert(a.guid.clone())
                        {
                            parse_locs.push((a.guid.clone(), path));
                        }
                    }
                    None => {
                        if a.total_bytes.unwrap_or(0) <= AUTO_DOWNLOAD_MAX
                            && self.requested.insert(a.guid.clone())
                        {
                            wanted.push(a.guid.clone());
                        }
                    }
                }
            }
            for m in &b.media {
                if let Some(path) = on_disk(&m.attachment) {
                    if self.opening.contains(&m.attachment.guid) {
                        Rc::make_mut(&mut self.opening).remove(&m.attachment.guid);
                        if m.kind == MediaKind::Location
                            && let Ok(raw) = std::fs::read_to_string(&path)
                            && let Some(pin) = findmy::parse_vlocation(&raw)
                        {
                            cx.open_url(&pin.maps_url());
                        } else {
                            cx.open_with_system(&path);
                        }
                    }
                    if self.copying.remove(&m.attachment.guid) {
                        copy_paths.push(path);
                    }
                }
            }
        }
        engine.download_all(wanted);
        for (guid, path, video) in decode.into_iter().rev() {
            self.decode(guid, path, video, cx);
        }
        for (guid, path) in parse_locs {
            self.parse_location(guid, path, cx);
        }
        for path in copy_paths {
            self.copy_image_file(path, cx);
        }
    }

    fn decode(&mut self, guid: String, path: PathBuf, video: bool, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async move {
            if video {
                media::video_frame(&path)
            } else {
                media::thumbnail(&path)
            }
        });
        cx.spawn(async move |this, cx| {
            let thumb = task.await;
            let _ = this.update(cx, |this, cx| {
                this.decoding.remove(&guid);
                Rc::make_mut(&mut this.thumbs).insert(guid.clone(), thumb);
                // The photo's own aspect may differ from the reserved size.
                if let Some(ix) = this.transcript.items.iter().position(|item| {
                    matches!(item, Item::Bubble(b) if b.media.iter().any(|m| m.attachment.guid == guid)
                        || b.link.as_ref().and_then(|l| l.image.as_ref()).is_some_and(|a| a.guid == guid))
                }) {
                    this.list.remeasure_items(ix..ix + 1);
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn parse_location(&mut self, guid: String, path: PathBuf, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async move {
            std::fs::read_to_string(&path)
                .ok()
                .and_then(|raw| findmy::parse_vlocation(&raw))
        });
        cx.spawn(async move |this, cx| {
            let pin = task.await;
            let _ = this.update(cx, |this, cx| {
                this.decoding.remove(&guid);
                Rc::make_mut(&mut this.locations).insert(guid.clone(), pin);
                if let Some(ix) = this.transcript.items.iter().position(|item| {
                    matches!(item, Item::Bubble(b) if b.media.iter().any(|m| m.attachment.guid == guid))
                }) {
                    this.list.remeasure_items(ix..ix + 1);
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Opens a file in the system's app for it, downloading it first.
    fn open_attachment(&mut self, a: &AttachmentRow, cx: &mut Context<Self>) {
        if let Some(path) = on_disk(a) {
            cx.open_with_system(&path);
            return;
        }
        Rc::make_mut(&mut self.opening).insert(a.guid.clone());
        self.requested.insert(a.guid.clone());
        self.session.read(cx).engine.download(&a.guid);
        cx.notify();
    }

    /// Copies a photo's actual image pixels to the system clipboard,
    /// downloading it first if needed.
    fn copy_image(&mut self, a: &AttachmentRow, cx: &mut Context<Self>) {
        if let Some(path) = on_disk(a) {
            self.copy_image_file(path, cx);
            return;
        }
        self.copying.insert(a.guid.clone());
        self.requested.insert(a.guid.clone());
        self.session.read(cx).engine.download(&a.guid);
        cx.notify();
    }

    fn copy_image_file(&self, path: PathBuf, cx: &mut Context<Self>) {
        let task = cx.background_spawn(async move { crate::clipboard::prepare_image(&path) });
        cx.spawn(async move |_, cx| match task.await {
            Ok(prepared) => {
                cx.update(|cx| crate::clipboard::write_image(prepared, cx));
            }
            Err(e) => tracing::warn!("copying photo to clipboard: {e}"),
        })
        .detach();
    }

    /// Updates the list's rows in place, so older history arriving above
    /// keeps the reading position, and new messages below follow the tail.
    fn splice(&mut self, new: &[Key]) {
        let old = &self.transcript.keys;
        if old.as_slice() == new {
            // Same rows, new content (receipts, edits): measure them again.
            self.list.remeasure();
            return;
        }
        let first_old = old.iter().find(|k| !matches!(k, Key::Separator(_)));
        let anchor = first_old.and_then(|f| new.iter().position(|k| k == f));
        let old_anchor = first_old.and_then(|f| old.iter().position(|k| k == f));
        match (anchor, old_anchor) {
            (Some(at), Some(old_at))
                if at >= old_at
                    && new[at - old_at..]
                        .starts_with(&old[..old.len().min(new.len() - (at - old_at))]) =>
            {
                let prepended = at - old_at;
                self.list.splice(0..0, prepended);
                let kept = old.len().min(new.len() - prepended);
                let tail_start = prepended + kept;
                self.list
                    .splice(tail_start..self.list.item_count(), new.len() - tail_start);
                self.list.remeasure();
            }
            _ => self.list.reset(new.len()),
        }
    }

    fn load_older(&mut self, cx: &mut Context<Self>) {
        if self.wants_older || self.reloading {
            return;
        }
        let Some(chat) = &self.chat else {
            return;
        };
        self.history_failed = false;
        let have_more_locally = self.rows.len() >= self.limit;
        if !have_more_locally && chat.history_done {
            return;
        }
        self.wants_older = true;
        if have_more_locally {
            // The cache has more: read them.
            self.limit += PAGE;
            self.pending_reload = true;
            cx.notify();
        } else {
            self.session.read(cx).engine.load_older(self.chat_id);
        }
    }

    fn toggle_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.details {
            self.close_details(window, cx);
        } else {
            self.details = true;
            self.copied = None;
            self.load_bridge_screenshots(cx);
            self.details_focus.focus(window, cx);
            cx.notify();
        }
    }

    fn load_bridge_screenshots(&mut self, cx: &mut Context<Self>) {
        let Some(chat) = &self.chat else {
            return;
        };
        let session = self.session.read(cx);
        if !session.findmy.bridge_configured {
            return;
        }
        let engine = session.engine.clone();
        let needed: Vec<(String, Option<i64>)> = chat
            .participants
            .iter()
            .filter_map(|addr| {
                let p = session
                    .findmy
                    .bridge_person_for_name(&self.names.full(addr), &self.names.short(addr))?;
                p.has_screenshot
                    .then(|| (p.name.clone(), p.screenshot_at_ms))
            })
            .filter(|k| {
                !self.bridge_shots.contains_key(k) && !self.loading_bridge_shots.contains(k)
            })
            .collect();
        for key in needed {
            self.loading_bridge_shots.insert(key.clone());
            let engine = engine.clone();
            let name = key.0.clone();
            let fetch =
                Runtime::handle(cx).spawn(async move { engine.bridge_screenshot(&name).await });
            cx.spawn(async move |this, cx| {
                let bytes = fetch.await.ok().and_then(|r| r.ok());
                let decoded = match bytes {
                    Some(b) => cx.background_spawn(async move { media::from_bytes(&b) }).await,
                    None => None,
                };
                let _ = this.update(cx, |this, cx| {
                    this.loading_bridge_shots.remove(&key);
                    this.bridge_shots.insert(key, decoded);
                    cx.notify();
                });
            })
            .detach();
        }
    }

    fn close_details(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.details {
            return;
        }
        self.details = false;
        if let Some(composer) = &self.composer {
            Composer::focus(composer, window, cx);
        }
        cx.notify();
    }

    fn copy_address(&mut self, address: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(address.to_owned()));
        self.copied = Some(address.to_owned());
        cx.notify();
    }

    /// The popover under the header, as in Messages' Details: the
    /// conversation's picture and name, then each person in it.
    fn details(&self, chat: &ChatRow, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = *cx.colors();
        let m = cx.theme().metrics();
        let faces = people::chat_faces(chat, &self.names, &self.photos);
        let avatar = if faces.len() > 1 {
            Avatar::group(faces, px(56.)).ring(colors.popover)
        } else {
            Avatar::new(faces.into_iter().next().unwrap_or(Face::Glyph), px(56.))
        };
        let service = people::chat_service(chat);
        let service = if service.eq_ignore_ascii_case("SMS") {
            "Text Message".to_owned()
        } else {
            service
        };
        let subtitle = if chat.is_group() {
            format!("{} people · {service}", chat.participants.len() + 1)
        } else {
            service
        };

        let person = |ix: usize, address: &String| {
            let name = self.names.full(address);
            let shown = self.names.address(address);
            let copied = self.copied.as_deref() == Some(address.as_str());
            let address = address.clone();
            let group: SharedString = format!("person-{ix}").into();
            div()
                .id(("person", ix))
                .group(group.clone())
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(8.))
                .py(px(6.))
                .rounded(px(8.))
                .cursor_pointer()
                .hover(|d| d.bg(colors.sidebar_hover))
                .child(Avatar::new(
                    people::face(&self.names, &self.photos, &address),
                    px(SMALL_AVATAR),
                ))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(div().text_size(m.body()).truncate().child(name.clone()))
                        .when(name != shown, |d| {
                            d.child(
                                div()
                                    .text_size(m.caption())
                                    .text_color(colors.text_secondary)
                                    .truncate()
                                    .child(shown),
                            )
                        }),
                )
                // "Copy" while the pointer is over the row, "Copied" after.
                .child(
                    div()
                        .flex_none()
                        .text_size(m.caption())
                        .text_color(if copied {
                            colors.text_secondary
                        } else {
                            gpui_kit::transparent_black()
                        })
                        .group_hover(group, move |s| s.text_color(colors.text_secondary))
                        .child(if copied { "Copied" } else { "Copy" }),
                )
                .on_click(cx.listener(move |this, _, _, cx| this.copy_address(&address, cx)))
        };

        let session = self.session.read(cx);
        let region = session.region;
        let findmy_state = session.findmy.clone();
        let private_api = session.status.features.private_api;
        let can_refresh_location = private_api || findmy_state.bridge_configured;
        let now = chrono::Local::now();
        struct DetailLoc {
            who: String,
            place: String,
            meta: Option<String>,
            live: bool,
            stale: bool,
            maps_url: Option<String>,
            shot: Option<Arc<RenderImage>>,
        }
        let shared_locations: Vec<DetailLoc> = chat
            .participants
            .iter()
            .filter_map(|addr| {
                if let Some(p) = findmy_state
                    .bridge_person_for_name(&self.names.full(addr), &self.names.short(addr))
                {
                    let place = match (p.label.as_deref(), p.location.as_deref()) {
                        (Some(label), Some(loc)) if !label.eq_ignore_ascii_case(loc) => {
                            format!("{label} · {loc}")
                        }
                        _ => p.place()?.to_owned(),
                    };
                    let meta = if p.lost {
                        Some(match p.age_text.as_deref() {
                            Some(age) => format!("Stale · {age}"),
                            None => "Location stale".to_owned(),
                        })
                    } else if p.is_live() {
                        Some("Live".to_owned())
                    } else if let Some(age) = p.age_text.as_deref() {
                        Some(age.to_owned())
                    } else {
                        p.effective_timestamp_ms()
                            .filter(|&ts| ts > 0)
                            .map(|ts| time::receipt("Updated", &time::local(ts), &now))
                    };
                    let shot = self
                        .bridge_shots
                        .get(&(p.name.clone(), p.screenshot_at_ms))
                        .cloned()
                        .flatten();
                    return Some(DetailLoc {
                        who: self.names.short(addr),
                        place,
                        meta,
                        live: p.is_live(),
                        stale: p.lost,
                        maps_url: p.maps_query().map(findmy::maps_search_url),
                        shot,
                    });
                }
                let friend = findmy_state.friend_for(addr, region)?;
                let coords = friend.lat_lng();
                let place = friend
                    .display_location()
                    .or_else(|| coords.map(|(lat, lng)| format!("{lat:.4}, {lng:.4}")))?;
                let meta = if friend.is_locating_in_progress {
                    Some("Locating…".to_owned())
                } else if friend.is_live() {
                    Some("Live".to_owned())
                } else {
                    friend
                        .last_updated
                        .filter(|&ts| ts > 0)
                        .map(|ts| time::receipt("Updated", &time::local(ts), &now))
                };
                Some(DetailLoc {
                    who: self.names.short(addr),
                    place,
                    meta,
                    live: friend.is_live(),
                    stale: false,
                    maps_url: coords.map(|(lat, lng)| findmy::maps_url(lat, lng)),
                    shot: None,
                })
            })
            .collect();
        let show_location_section = !shared_locations.is_empty();

        let location_row = |ix: usize, loc: DetailLoc| {
            let title = if chat.is_group() {
                format!("{} · {}", loc.who, loc.place)
            } else {
                loc.place
            };
            let url = loc.maps_url.clone();
            let row = div()
                .id(("detail-loc", ix))
                .flex()
                .items_center()
                .gap(px(10.))
                .px(px(8.))
                .py(px(6.))
                .rounded(px(8.))
                .when(url.is_some(), |d| {
                    d.cursor_pointer().hover(|d| d.bg(colors.sidebar_hover))
                })
                .child(
                    div()
                        .size(px(SMALL_AVATAR))
                        .flex_none()
                        .rounded_full()
                        .bg(colors.received)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(Icon::Location, px(15.)).text_color(colors.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .child(div().text_size(m.body()).truncate().child(title))
                        .when_some(loc.meta, |d, meta| {
                            d.child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(4.))
                                    .text_size(m.caption())
                                    .text_color(if loc.stale {
                                        colors.error
                                    } else if loc.live {
                                        colors.sms
                                    } else {
                                        colors.text_secondary
                                    })
                                    .when(loc.live, |d| {
                                        d.child(div().size(px(6.)).rounded_full().bg(colors.sms))
                                    })
                                    .child(meta),
                            )
                        }),
                )
                .when_some(url.clone(), |d, url| {
                    d.child(
                        div()
                            .flex_none()
                            .text_size(m.caption())
                            .text_color(colors.accent)
                            .child("Maps"),
                    )
                    .on_click(move |_, _, cx| cx.open_url(&url))
                });

            div()
                .flex()
                .flex_col()
                .gap(px(6.))
                .child(row)
                .when_some(loc.shot, |d, image| {
                    let click_url = url.clone();
                    d.child(
                        div()
                            .id(("detail-loc-shot", ix))
                            .mx(px(8.))
                            .rounded(px(8.))
                            .overflow_hidden()
                            .border_1()
                            .border_color(colors.separator)
                            .when(click_url.is_some(), |d| d.cursor_pointer())
                            .child(
                                img(image)
                                    .w_full()
                                    .h(px(150.))
                                    .object_fit(ObjectFit::Cover),
                            )
                            .when_some(click_url, |d, url| {
                                d.on_click(move |_, _, cx| cx.open_url(&url))
                            }),
                    )
                })
        };

        let panel = div()
            .id("chat-details")
            .key_context("ChatDetails")
            .track_focus(&self.details_focus)
            .on_action(
                cx.listener(|this, _: &CloseDetails, window, cx| this.close_details(window, cx)),
            )
            .occlude()
            .w(px(DETAILS_WIDTH))
            .max_h(window.viewport_size().height * 0.7)
            .overflow_y_scroll()
            .p(px(12.))
            .rounded(px(12.))
            .bg(colors.popover)
            .border_1()
            .border_color(colors.popover_border)
            .shadow_lg()
            .flex()
            .flex_col()
            .child(
                div()
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(4.))
                    .pt(px(6.))
                    .pb(px(10.))
                    .child(avatar)
                    .child(
                        div()
                            .pt(px(4.))
                            .text_size(m.title())
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_center()
                            .child(self.names.chat_title(chat)),
                    )
                    .child(
                        div()
                            .text_size(m.caption())
                            .text_color(colors.text_secondary)
                            .child(subtitle),
                    ),
            )
            .when(show_location_section, |d| {
                let refreshing = findmy_state.refreshing_friends || findmy_state.refreshing_bridge;
                d.child(div().h(px(1.)).mb(px(6.)).bg(colors.separator))
                    .child(
                        div()
                            .px(px(8.))
                            .pb(px(4.))
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(m.caption())
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(colors.text_secondary)
                                    .child("LOCATION"),
                            )
                            .when(can_refresh_location, |d| {
                                d.child(
                                    div()
                                        .id("details-refresh-location")
                                        .size(px(22.))
                                        .rounded_full()
                                        .flex()
                                        .items_center()
                                        .justify_center()
                                        .when(!refreshing, |d| {
                                            d.cursor_pointer()
                                                .hover(|s| s.bg(colors.sidebar_hover))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    this.session
                                                        .read(cx)
                                                        .engine
                                                        .refresh_findmy_friends();
                                                }))
                                        })
                                        .when(refreshing, |d| d.opacity(0.45))
                                        .child(
                                            icon(Icon::Refresh, px(13.)).text_color(
                                                if refreshing {
                                                    colors.accent
                                                } else {
                                                    colors.text_secondary
                                                },
                                            ),
                                        ),
                                )
                            }),
                    )
                    .children(
                        shared_locations
                            .into_iter()
                            .enumerate()
                            .map(|(ix, loc)| location_row(ix, loc)),
                    )
                    .child(div().h(px(6.)))
            })
            .child(div().h(px(1.)).mb(px(6.)).bg(colors.separator))
            .children(
                chat.participants
                    .iter()
                    .enumerate()
                    .map(|(ix, a)| person(ix, a)),
            );

        // Over the whole window, so a click anywhere else closes it.
        let backdrop = div()
            .id("chat-details-backdrop")
            .occlude()
            .w(window.viewport_size().width)
            .h(window.viewport_size().height)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| this.close_details(window, cx)),
            )
            .on_mouse_down(
                MouseButton::Right,
                cx.listener(|this, _, window, cx| this.close_details(window, cx)),
            );
        div()
            .absolute()
            .top_full()
            .left_0()
            .right_0()
            .flex()
            .justify_center()
            .child(deferred(anchored().position(point(px(0.), px(0.))).child(backdrop)).priority(1))
            .child(
                div().w_0().child(
                    deferred(
                        anchored()
                            .offset(point(px(-DETAILS_WIDTH / 2.), px(6.)))
                            .snap_to_window_with_margin(px(8.))
                            .child(panel),
                    )
                    .priority(2),
                ),
            )
    }

    fn header(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let colors = *cx.colors();
        let m = cx.theme().metrics();
        let (title, faces) = match &self.chat {
            Some(chat) => (
                self.names.chat_title(chat),
                people::chat_faces(chat, &self.names, &self.photos),
            ),
            None => (String::new(), vec![Face::Glyph]),
        };
        let avatar = if faces.len() > 1 {
            Avatar::group(faces, px(30.)).ring(colors.window)
        } else {
            Avatar::new(faces.into_iter().next().unwrap_or(Face::Glyph), px(30.))
        };
        let header_location: Option<String> = self.chat.as_ref().and_then(|chat| {
            if chat.is_group() {
                return None;
            }
            let addr = chat.participants.first()?;
            let session = self.session.read(cx);
            if let Some(p) = session
                .findmy
                .bridge_person_for_name(&self.names.full(addr), &self.names.short(addr))
            {
                let place = p.place()?;
                return Some(match p.age_text.as_deref() {
                    Some(age) if !p.lost => format!("{place} · {age}"),
                    _ => place.to_owned(),
                });
            }
            let friend = session.findmy.friend_for(addr, session.region)?;
            friend.display_location()
        });
        let header_height = if header_location.is_some() {
            px(74.)
        } else {
            px(64.)
        };
        window_controls::title_bar(
            div()
                .id("conversation-title")
                .relative()
                .h(header_height)
                .flex_none()
                .flex()
                .flex_col()
                .items_center()
                .justify_center()
                .gap(px(2.))
                .border_b_1()
                .border_color(colors.separator),
        )
        .child(window_controls::not_title_bar(
            div()
                .id("chat-details-button")
                .flex()
                .flex_col()
                .items_center()
                .gap(px(2.))
                .px(px(8.))
                .rounded(px(8.))
                .cursor_pointer()
                .child(avatar)
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(2.))
                        .text_size(m.caption())
                        .text_color(colors.text)
                        .child(title)
                        .child(icon(Icon::ChevronDown, px(9.)).text_color(colors.text_secondary)),
                )
                .when_some(header_location, |d, loc| {
                    d.child(
                        div()
                            .max_w(px(280.))
                            .truncate()
                            .text_size(px(10.5 * m.scale))
                            .text_color(colors.text_secondary)
                            .child(loc),
                    )
                })
                .on_click(cx.listener(|this, _, window, cx| this.toggle_details(window, cx))),
        ))
        .when_some(self.chat.as_ref().filter(|_| self.details), |d, chat| {
            d.child(self.details(chat, window, cx))
        })
        .children(window_controls::buttons(Side::Right, window, cx).map(|b| {
            div()
                .absolute()
                .top_0()
                .bottom_0()
                .right(px(12.))
                .flex()
                .items_center()
                .child(b)
        }))
    }
}

impl Render for Conversation {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if std::mem::take(&mut self.pending_reload) {
            self.reload(window, cx);
        }
        let colors = *cx.colors();
        let transcript = self.transcript.clone();
        let rcx = Rc::new(RenderCx {
            names: self.names.clone(),
            photos: self.photos.clone(),
            session: self.session.downgrade(),
            this: cx.entity().downgrade(),
            thumbs: self.thumbs.clone(),
            locations: self.locations.clone(),
            opening: self.opening.clone(),
            chat_guid: self
                .chat
                .as_ref()
                .map(|c| c.guid.clone())
                .unwrap_or_default(),
            private_api: self.session.read(cx).status.features.private_api,
            composer: self.composer.as_ref().map(|c| c.downgrade()),
        });
        div()
            .id("conversation")
            .size_full()
            .flex()
            .flex_col()
            .bg(colors.window)
            // Files dropped anywhere on the conversation wait in the
            // composer.
            .drag_over::<ExternalPaths>(move |style, _, _, _| style.bg(colors.sidebar_hover))
            .on_drop(cx.listener(|this, paths: &ExternalPaths, window, cx| {
                if let Some(composer) = this.composer.clone() {
                    composer.update(cx, |c, cx| c.stage(paths.paths().to_vec(), cx));
                    Composer::focus(&composer, window, cx);
                }
            }))
            .child(self.header(window, cx))
            .child(
                list(self.list.clone(), move |ix, window, cx| {
                    let Some(item) = transcript.items.get(ix) else {
                        return div().into_any_element();
                    };
                    let last = ix + 1 == transcript.items.len();
                    render_item(item, &rcx, last, window, cx)
                })
                .flex_1()
                .px(px(14.)),
            )
            .children(self.composer.clone())
    }
}

/// What drawing a transcript row needs from the conversation.
struct RenderCx {
    names: Names,
    photos: Photos,
    session: WeakEntity<Session>,
    this: WeakEntity<Conversation>,
    thumbs: Rc<Thumbs>,
    locations: Rc<Locations>,
    opening: Rc<HashSet<String>>,
    chat_guid: String,
    /// Tapbacks and replies can be sent (the server has the Private API).
    private_api: bool,
    composer: Option<WeakEntity<Composer>>,
}

fn on_disk(a: &AttachmentRow) -> Option<PathBuf> {
    a.local_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.exists())
}

fn render_item(
    item: &Item,
    rcx: &RenderCx,
    last: bool,
    _: &mut Window,
    cx: &mut App,
) -> AnyElement {
    let colors = *cx.colors();
    let m = cx.theme().metrics();
    let bottom = if last { px(10.) } else { px(0.) };
    match item {
        Item::Separator { day, time } => div()
            .w_full()
            .pt(px(16.))
            .pb(px(6.))
            .pb(bottom.max(px(6.)))
            .flex()
            .justify_center()
            .gap(px(4.))
            .text_size(m.caption())
            .text_color(colors.text_secondary)
            .child(div().font_weight(FontWeight::SEMIBOLD).child(day.clone()))
            .child(time.clone())
            .into_any_element(),
        Item::Event(text) => div()
            .w_full()
            .py(px(8.))
            .pb(bottom.max(px(8.)))
            .flex()
            .justify_center()
            .text_size(m.caption())
            .text_color(colors.text_secondary)
            .text_center()
            .child(text.clone())
            .into_any_element(),
        Item::Typing { avatar_slot } => div()
            .pt(px(GROUP_GAP))
            .pb(px(10.))
            .flex()
            .items_end()
            .when(*avatar_slot, |d| d.child(div().w(px(SMALL_AVATAR + 6.))))
            .child(typing_bubble(cx))
            .into_any_element(),
        Item::Bubble(b) => bubble(b, rcx, bottom, cx),
    }
}

fn bubble(b: &Item_, rcx: &RenderCx, bottom: Pixels, cx: &mut App) -> AnyElement {
    let colors = *cx.colors();
    let m = cx.theme().metrics();
    let from_me = b.row.is_from_me;
    let (fill, fg) = match b.kind {
        Kind::IMessage => (colors.imessage, colors.on_bubble),
        Kind::Sms => (colors.sms, colors.on_bubble),
        Kind::Received => (colors.received, colors.on_received),
    };
    let tail = match (b.tail, from_me) {
        (false, _) => Tail::None,
        (true, true) => Tail::Right,
        (true, false) => Tail::Left,
    };
    let pending = b.row.is_pending();
    let failed = matches!(b.receipt, Some(Receipt::Failed));
    let id = b.row.id;

    let stack = || {
        div()
            .flex()
            .flex_col()
            .gap(px(4.))
            .when(from_me, |d| d.items_end())
            .when(!from_me, |d| d.items_start())
    };
    let mut content = stack();
    for m in &b.media {
        let view = media_view(m, rcx, cx);
        let copy = (m.kind == MediaKind::Image).then(|| CopyTarget::Image(m.attachment.clone()));
        content = content.child(part(view, m.part, &m.reactions, copy, b, rcx, cx));
    }
    let mut body = stack();
    if let Some(link) = &b.link {
        body = body.child(link_card(link, rcx, cx));
    }
    if let Some(app) = &b.app {
        body = body.child(app_card(app, &b.row.guid, cx));
    }
    if let Some(text) = &b.text {
        // Selected text shows through a bubble's own color: white on
        // blue and green, the accent on gray.
        let selection = match b.kind {
            Kind::Received => colors.accent.opacity(0.3),
            Kind::IMessage | Kind::Sms => white().opacity(0.35),
        };
        let words = MessageText::new(("text", id as u64), text.clone().into(), selection);
        if b.jumbo {
            body = body.child(
                div()
                    .text_size(m.jumbo_emoji())
                    .line_height(m.jumbo_emoji() * 1.15)
                    .child(words),
            );
        } else {
            let mut inner = div()
                .px(m.bubble_pad_x())
                .py(m.bubble_pad_y())
                .text_size(m.message_text())
                .line_height(m.message_line())
                .text_color(fg);
            if let Some(subject) = b.row.subject.as_deref().filter(|s| !s.trim().is_empty()) {
                inner = inner.child(
                    div()
                        .font_weight(FontWeight::SEMIBOLD)
                        .child(subject.to_owned()),
                );
            }
            let words = words.links(transcript::links(text), fg);
            body = body.child(Bubble::new(fill, m.bubble_radius(), tail).child(inner.child(words)));
        }
    }

    if b.text.is_some() || b.link.is_some() || b.app.is_some() {
        let copy = b.text.clone().map(CopyTarget::Text);
        content = content.child(part(body, b.part, &b.reactions, copy, b, rcx, cx));
    }

    let column = div()
        .max_w(relative(0.72))
        .flex()
        .flex_col()
        .when(from_me, |d| d.items_end())
        .when(!from_me, |d| d.items_start())
        .when_some(b.sender_name.clone(), |d, name| {
            d.child(
                div()
                    .pl(px(12.))
                    .pb(px(2.))
                    .text_size(m.caption())
                    .text_color(colors.text_secondary)
                    .child(name),
            )
        })
        .when_some(b.quote.as_ref(), |d, quote| {
            d.child(div().pb(px(4.)).child(quote_view(quote, cx)))
        })
        .child(content.when(pending, |d| d.opacity(0.65)))
        .when(
            b.row.date_edited.is_some() && b.row.unsent_parts().is_empty(),
            |d| {
                d.child(
                    div()
                        .px(px(4.))
                        .pt(px(2.))
                        .text_size(m.caption())
                        .text_color(colors.text_secondary)
                        .child("Edited"),
                )
            },
        )
        .when_some(b.receipt.clone(), |d, receipt| {
            d.child(match receipt {
                Receipt::Status(text) => div()
                    .pr(px(4.))
                    .pt(px(2.))
                    .text_size(m.caption())
                    .text_color(colors.text_secondary)
                    .child(text)
                    .into_any_element(),
                Receipt::Failed => div()
                    .pr(px(4.))
                    .pt(px(2.))
                    .flex()
                    .flex_col()
                    .items_end()
                    .text_size(m.caption())
                    .child(div().text_color(colors.error).child("Not Delivered"))
                    .when_some(failure(&b.row), |d, why| {
                        d.child(
                            div()
                                .max_w(px(340.))
                                .text_right()
                                .text_color(colors.text_secondary)
                                .child(why),
                        )
                    })
                    .into_any_element(),
            })
        });

    let avatar = b.avatar_slot.then(|| {
        let face = match (&b.row.sender, b.tail) {
            (Some(sender), true) => Some(people::face(&rcx.names, &rcx.photos, sender)),
            _ => None,
        };
        div()
            .w(px(SMALL_AVATAR))
            .mr(px(6.))
            .flex_none()
            .when_some(face, |d, face| d.child(Avatar::new(face, px(SMALL_AVATAR))))
    });

    let session = rcx.session.clone();
    div()
        .id(("message", id as u64))
        .w_full()
        .pt(px(if b.first { GROUP_GAP } else { GROUPED_GAP }))
        .pb(bottom)
        .flex()
        .items_end()
        .when(from_me, |d| d.justify_end().pr(px(TAIL)))
        .when(!from_me, |d| d.pl(px(TAIL)))
        .children(avatar)
        .child(column)
        .when(failed, |d| {
            d.child(
                div()
                    .id(("retry", id as u64))
                    .tooltip(|window, cx| Tooltip::new("Try Again").build(window, cx))
                    .ml(px(6.))
                    .mb(px(20.))
                    .cursor_pointer()
                    .text_color(colors.error)
                    .child(icon(Icon::Alert, px(20.)).text_color(colors.error))
                    .on_click(move |_, _, cx| {
                        if let Some(session) = session.upgrade() {
                            session.read(cx).engine.retry(id);
                        }
                    }),
            )
        })
        .into_any_element()
}

#[derive(Clone)]
enum CopyTarget {
    Text(String),
    Image(AttachmentRow),
}

/// One part of a message (a photo, a file, or the text) with its tapback
/// badge on its top corner, as Messages draws them, and its right-click
/// menu.
fn part(
    view: impl IntoElement,
    part: i64,
    reactions: &[Reaction],
    copy: Option<CopyTarget>,
    b: &Item_,
    rcx: &RenderCx,
    cx: &App,
) -> AnyElement {
    let content =
        div()
            .id(("part", part as u64))
            .relative()
            .child(view)
            .when(!reactions.is_empty(), |d| {
                // Room for the badge, between the part and whatever is above
                // it.
                d.mt(px(BADGE_ROOM))
                    .child(badge(reactions, b.row.is_from_me, &rcx.names, cx))
            });
    with_menu(content, part, reactions, copy, b, rcx)
}

/// A part's right-click menu: Copy, and where the server has the
/// Private API, the tapbacks and Reply. Without anything to offer, no
/// menu.
fn with_menu(
    content: Stateful<Div>,
    part: i64,
    reactions: &[Reaction],
    copy: Option<CopyTarget>,
    b: &Item_,
    rcx: &RenderCx,
) -> AnyElement {
    // Tapbacks and replies show greyed out without the Private API, which
    // the server needs to send them, so it's clear why they don't work.
    let actionable = !b.row.is_pending() && !b.row.is_failed();
    let can_act = rcx.private_api && actionable;
    let failed = b.row.is_from_me && b.row.is_failed();
    // A message the server never stored can be thrown away.
    let local = b
        .row
        .server_rowid
        .is_none()
        .then(|| b.row.temp_guid.clone())
        .flatten();
    if !actionable && !failed && copy.is_none() {
        return content.into_any_element();
    }
    let id = b.row.id;
    let session = rcx.session.clone();
    let this = rcx.this.clone();
    let composer = rcx.composer.clone();
    let chat_guid = rcx.chat_guid.clone();
    let guid = b.row.guid.clone();
    let mine = tapback::mine(reactions).cloned();
    let reply = ReplyTo {
        guid: guid.clone(),
        part,
        sender: match &b.row.sender {
            _ if b.row.is_from_me => "You".into(),
            Some(s) => rcx.names.short(s),
            None => String::new(),
        },
        text: rcx.names.preview(&b.row),
    };
    content
        .context_menu(move |mut menu, window, cx| {
            // Read now: clicking the menu clears the selection.
            let selected = base::TextSelection::selected_text(window, cx);
            if failed {
                let session_ = session.clone();
                menu = menu.item(PopupMenuItem::new("Try Again").on_click(move |_, _, cx| {
                    if let Some(session) = session_.upgrade() {
                        session.read(cx).engine.retry(id);
                    }
                }));
                if let Some(temp) = local.clone() {
                    let session = session.clone();
                    menu = menu.item(PopupMenuItem::new("Delete").on_click(move |_, _, cx| {
                        if let Some(session) = session.upgrade() {
                            session.read(cx).engine.discard(&temp);
                        }
                    }));
                }
            }
            if actionable {
                if !can_act {
                    menu = menu.item(PopupMenuItem::label(
                        "Tapbacks and replies need the server's Private API",
                    ));
                }
                for t in Tapback::CLASSIC {
                    let on = mine.as_ref() == Some(&t);
                    let (session, chat_guid, guid) =
                        (session.clone(), chat_guid.clone(), guid.clone());
                    let label = format!("{}  {}", glyph_text(&t), tapback_name(&t));
                    menu = menu.item(
                        PopupMenuItem::new(label)
                            .checked(on)
                            .disabled(!can_act)
                            .on_click(move |_, _, cx| {
                                if let Some(session) = session.upgrade() {
                                    // Choosing your own tapback again takes it off.
                                    session.read(cx).engine.react(
                                        &chat_guid,
                                        &guid,
                                        part,
                                        t.clone(),
                                        on,
                                    );
                                }
                            }),
                    );
                }
                let (composer, reply) = (composer.clone(), reply.clone());
                menu =
                    menu.separator()
                        .item(PopupMenuItem::new("Reply").disabled(!can_act).on_click(
                            move |_, window, cx| {
                                if let Some(composer) = composer.as_ref().and_then(|c| c.upgrade())
                                {
                                    Composer::reply(&composer, reply.clone(), window, cx);
                                }
                            },
                        ));
            }
            match copy.clone() {
                Some(CopyTarget::Text(text)) => {
                    if actionable || failed {
                        menu = menu.separator();
                    }
                    // The selected part of this message, or all of it.
                    let selected = selected.trim();
                    let copy = if !selected.is_empty() && text.contains(selected) {
                        selected.to_owned()
                    } else {
                        text.clone()
                    };
                    menu = menu.item(PopupMenuItem::new("Copy").on_click(move |_, _, cx| {
                        cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()));
                    }));
                }
                Some(CopyTarget::Image(attachment)) => {
                    if actionable || failed {
                        menu = menu.separator();
                    }
                    let this = this.clone();
                    menu = menu.item(PopupMenuItem::new("Copy Image").on_click(move |_, _, cx| {
                        let _ = this.update(cx, |this, cx| this.copy_image(&attachment, cx));
                    }));
                }
                None => {}
            }
            menu
        })
        .into_any_element()
}

/// Why a message didn't send: the server's reason, or the error code
/// Messages gave it.
fn failure(row: &MessageRow) -> Option<String> {
    row.send_error.clone().or_else(|| {
        (row.error > 0)
            .then(|| format!("Messages on the Mac couldn't send it (error {})", row.error))
    })
}

fn tapback_name(t: &Tapback) -> String {
    match t {
        Tapback::Love => "Love".into(),
        Tapback::Like => "Like".into(),
        Tapback::Dislike => "Dislike".into(),
        Tapback::Laugh => "Laugh".into(),
        Tapback::Emphasize => "Emphasize".into(),
        Tapback::Question => "Question".into(),
        Tapback::Emoji(e) => e.clone(),
    }
}

fn media_view(m: &Media, rcx: &RenderCx, cx: &App) -> AnyElement {
    let a = &m.attachment;
    if m.kind == MediaKind::Location {
        return location_card(a, rcx.locations.get(&a.guid).cloned().flatten(), rcx, cx);
    }
    let thumb = rcx.thumbs.get(&a.guid);
    // A video that can't show a frame (no ffmpeg) is a card instead.
    let visual = matches!(m.kind, MediaKind::Image | MediaKind::Video);
    if visual && !matches!(thumb, Some(None)) {
        let video = m.kind == MediaKind::Video;
        return photo(a, thumb.cloned().flatten(), video, rcx, cx);
    }
    file_card(m, rcx, cx)
}

/// A shared location pin (`.loc.vcf`): opens the coordinates in Maps when
/// clicked.
fn location_card(
    a: &AttachmentRow,
    pin: Option<LocationPin>,
    rcx: &RenderCx,
    cx: &App,
) -> AnyElement {
    let colors = *cx.colors();
    let metrics = cx.theme().metrics();
    let (title, detail, url) = match pin {
        Some(pin) => {
            let coords = format!("{:.4}, {:.4}", pin.lat, pin.lng);
            let title = pin.name.clone().unwrap_or_else(|| "Shared Location".into());
            let detail = format!("{coords} · Open in Maps");
            (title, detail, Some(pin.maps_url()))
        }
        None => (
            "Shared Location".to_owned(),
            if rcx.opening.contains(&a.guid) {
                "Loading…".to_owned()
            } else {
                "Open in Maps".to_owned()
            },
            None,
        ),
    };
    let this = rcx.this.clone();
    let attachment = a.clone();
    div()
        .id(SharedString::from(format!("loc-{}", a.guid)))
        .w(px(240.))
        .px(px(12.))
        .py(px(10.))
        .rounded(metrics.bubble_radius())
        .bg(colors.received)
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .size(px(32.))
                .flex_none()
                .rounded_full()
                .bg(colors.window)
                .flex()
                .items_center()
                .justify_center()
                .child(icon(Icon::Location, px(16.)).text_color(colors.accent)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .truncate()
                        .text_size(metrics.message_text())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.on_received)
                        .child(title),
                )
                .child(
                    div()
                        .truncate()
                        .text_size(metrics.caption())
                        .text_color(colors.text_secondary)
                        .child(detail),
                ),
        )
        .on_click(move |_, _, cx| {
            if let Some(url) = &url {
                cx.open_url(url);
            } else {
                let _ = this.update(cx, |this, cx| this.open_attachment(&attachment, cx));
            }
        })
        .into_any_element()
}

/// A photo at its own aspect ratio, or a grey box of that size while it
/// downloads. A video is its first frame with a play button. Clicking
/// opens the full file.
fn photo(
    a: &AttachmentRow,
    thumb: Option<Arc<RenderImage>>,
    video: bool,
    rcx: &RenderCx,
    cx: &App,
) -> AnyElement {
    let colors = *cx.colors();
    let radius = cx.theme().metrics().bubble_radius();
    let (w, h) = match &thumb {
        Some(t) => {
            let size = t.size(0);
            media::display_size(Some(size.width.0 as i64), Some(size.height.0 as i64))
        }
        None => media::display_size(a.width, a.height),
    };
    let this = rcx.this.clone();
    let attachment = a.clone();
    div()
        .id(SharedString::from(format!("photo-{}", a.guid)))
        .w(px(w))
        .h(px(h))
        .rounded(radius)
        .bg(colors.received)
        .cursor_pointer()
        .flex()
        .items_center()
        .justify_center()
        .map(|d| match thumb {
            Some(t) => d.child(
                img(t)
                    .w(px(w))
                    .h(px(h))
                    .rounded(radius)
                    .object_fit(ObjectFit::Cover),
            ),
            None if video => d,
            None => d.child(icon(Icon::Photo, px(28.)).text_color(colors.text_tertiary)),
        })
        .when(video, |d| {
            d.relative().child(
                div()
                    .absolute()
                    .inset_0()
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(
                        div()
                            .size(px(48.))
                            .rounded_full()
                            .bg(gpui_kit::black().opacity(0.45))
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(icon(Icon::Play, px(22.)).text_color(gpui_kit::white())),
                    ),
            )
        })
        .on_click(move |_, _, cx| {
            let _ = this.update(cx, |this, cx| this.open_attachment(&attachment, cx));
        })
        .into_any_element()
}

/// Audio, other files, and videos without a frame: a card that downloads the file when
/// clicked and opens it in the system's app (no player runs in here).
fn file_card(m: &Media, rcx: &RenderCx, cx: &App) -> AnyElement {
    let colors = *cx.colors();
    let metrics = cx.theme().metrics();
    let a = &m.attachment;
    let (glyph, title) = match m.kind {
        MediaKind::Video => (Icon::Play, "Video".to_owned()),
        MediaKind::Audio => (Icon::Waveform, "Audio Message".to_owned()),
        MediaKind::Image => (Icon::Photo, "Photo".to_owned()),
        MediaKind::Location => (Icon::Location, "Shared Location".to_owned()),
        MediaKind::File => (
            Icon::Document,
            a.transfer_name.clone().unwrap_or_else(|| "File".into()),
        ),
    };
    let detail = if rcx.opening.contains(&a.guid) {
        "Downloading…".to_owned()
    } else {
        let size = a.total_bytes.filter(|b| *b > 0).map(media::file_size);
        let name = (m.kind != MediaKind::File)
            .then(|| a.transfer_name.clone())
            .flatten();
        [name, size]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
            .join(" · ")
    };
    let this = rcx.this.clone();
    let attachment = a.clone();
    div()
        .id(SharedString::from(format!("file-{}", a.guid)))
        .w(px(240.))
        .px(px(12.))
        .py(px(10.))
        .rounded(metrics.bubble_radius())
        .bg(colors.received)
        .cursor_pointer()
        .flex()
        .items_center()
        .gap(px(10.))
        .child(
            div()
                .size(px(32.))
                .flex_none()
                .rounded_full()
                .bg(colors.window)
                .flex()
                .items_center()
                .justify_center()
                .child(icon(glyph, px(16.)).text_color(colors.accent)),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .child(
                    div()
                        .truncate()
                        .text_size(metrics.message_text())
                        .font_weight(FontWeight::MEDIUM)
                        .text_color(colors.on_received)
                        .child(title),
                )
                .when(!detail.is_empty(), |d| {
                    d.child(
                        div()
                            .truncate()
                            .text_size(metrics.caption())
                            .text_color(colors.text_secondary)
                            .child(detail),
                    )
                }),
        )
        .on_click(move |_, _, cx| {
            let _ = this.update(cx, |this, cx| this.open_attachment(&attachment, cx));
        })
        .into_any_element()
}

/// A link preview: the sender's picture of the page, then its title and
/// site. Nothing is fetched from the site itself.
fn link_card(link: &Link, rcx: &RenderCx, cx: &App) -> AnyElement {
    let colors = *cx.colors();
    let metrics = cx.theme().metrics();
    let radius = metrics.bubble_radius();
    let width = media::MAX_W;
    let thumb = link
        .image
        .as_ref()
        .and_then(|a| rcx.thumbs.get(&a.guid).cloned().flatten());
    let title = match (&link.title, link.loading) {
        (Some(t), _) => t.clone(),
        (None, true) => "Loading preview…".into(),
        (None, false) => link.host.clone(),
    };
    let has_image = thumb.is_some();
    let url = link.url.clone();
    div()
        .id(SharedString::from(format!("link-{}", link.url)))
        .w(px(width))
        .flex()
        .flex_col()
        .cursor_pointer()
        .when_some(thumb, |d, t| {
            let size = t.size(0);
            let aspect = size.height.0 as f32 / size.width.0.max(1) as f32;
            let h = (width * aspect).clamp(80., 200.);
            d.child(
                img(t)
                    .w(px(width))
                    .h(px(h))
                    .rounded_t(radius)
                    .object_fit(ObjectFit::Cover),
            )
        })
        .child(
            div()
                .w_full()
                .px(px(12.))
                .py(px(9.))
                .bg(colors.received)
                .rounded_b(radius)
                .when(!has_image, |d| d.rounded_t(radius))
                .flex()
                .flex_col()
                .gap(px(1.))
                .child(
                    div()
                        .text_size(metrics.message_text())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.on_received)
                        .line_clamp(2)
                        .child(title),
                )
                .child(
                    div()
                        .text_size(metrics.caption())
                        .text_color(colors.text_secondary)
                        .truncate()
                        .child(link.host.clone()),
                ),
        )
        .on_click(move |_, _, cx| cx.open_url(&url))
        .into_any_element()
}

/// A message from an iMessage app. Apple Cash is a black card with the
/// amount, as on the iPhone; Find My location shares open the starting
/// pin in Maps; other apps show their name and caption.
fn app_card(app: &AppMessage, guid: &str, cx: &App) -> AnyElement {
    let colors = *cx.colors();
    let metrics = cx.theme().metrics();
    let radius = metrics.bubble_radius();
    let card = div()
        .w(px(220.))
        .px(px(14.))
        .py(px(11.))
        .rounded(radius)
        .flex()
        .flex_col()
        .gap(px(2.));
    match &app.kind {
        AppKind::LocationShare {
            label,
            duration,
            coords,
        } => {
            let url = coords.map(|(lat, lng)| findmy::maps_url(lat, lng));
            let detail = match (duration.as_deref(), coords) {
                (Some(d), Some(_)) => format!("{d} · Initial pin"),
                (Some(d), None) => d.to_owned(),
                (None, Some((lat, lng))) => format!("{lat:.4}, {lng:.4}"),
                (None, None) => app.app.clone(),
            };
            div()
                .id(SharedString::from(format!("app-loc-{guid}")))
                .w(px(250.))
                .px(px(12.))
                .py(px(10.))
                .rounded(radius)
                .bg(colors.received)
                .when(url.is_some(), |d| d.cursor_pointer())
                .flex()
                .items_center()
                .gap(px(10.))
                .child(
                    div()
                        .size(px(32.))
                        .flex_none()
                        .rounded_full()
                        .bg(colors.window)
                        .flex()
                        .items_center()
                        .justify_center()
                        .child(icon(Icon::Location, px(16.)).text_color(colors.accent)),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .flex()
                        .flex_col()
                        .gap(px(1.))
                        .child(
                            div()
                                .truncate()
                                .text_size(metrics.message_text())
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(colors.on_received)
                                .child(label.clone()),
                        )
                        .child(
                            div()
                                .truncate()
                                .text_size(metrics.caption())
                                .text_color(colors.text_secondary)
                                .child(detail),
                        )
                        .when(url.is_some(), |d| {
                            d.child(
                                div()
                                    .text_size(metrics.caption())
                                    .text_color(colors.accent)
                                    .child("Open initial location in Maps"),
                            )
                        }),
                )
                .when_some(url, |d, url| d.on_click(move |_, _, cx| cx.open_url(&url)))
                .into_any_element()
        }
        AppKind::Payment { amount, label } => {
            let white = gpui_kit::white();
            let (big, small) = match (amount, label) {
                (Some(a), l) => (a.clone(), l.clone()),
                (None, Some(l)) => (l.clone(), None),
                (None, None) => ("Payment".to_owned(), None),
            };
            // The edge keeps a black card distinct in dark mode.
            card.bg(gpui_kit::black())
                .border_1()
                .border_color(white.opacity(0.12))
                .child(
                    div()
                        .text_size(metrics.caption())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(white.opacity(0.75))
                        .child(app.app.clone()),
                )
                .child(
                    div()
                        .text_size(px(28.))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(white)
                        .child(big),
                )
                .children(small.map(|s| {
                    div()
                        .text_size(metrics.caption())
                        .text_color(white.opacity(0.75))
                        .child(s)
                }))
                .into_any_element()
        }
        AppKind::Other { caption, detail } => {
            // The caption over the app's name, or the name over what it
            // says it sent.
            let (title, below) = match caption {
                Some(c) => (
                    c.clone(),
                    Some(match detail {
                        Some(d) => format!("{} · {d}", app.app),
                        None => app.app.clone(),
                    }),
                ),
                None => (app.app.clone(), detail.clone()),
            };
            card.bg(colors.received)
                .child(
                    div()
                        .text_size(metrics.message_text())
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(colors.on_received)
                        .line_clamp(2)
                        .child(title),
                )
                .children(below.map(|b| {
                    div()
                        .text_size(metrics.caption())
                        .text_color(colors.text_secondary)
                        .line_clamp(2)
                        .child(b)
                }))
                .into_any_element()
        }
    }
}

/// The message replied to, small and faded above the reply.
fn quote_view(quote: &Quote, cx: &App) -> AnyElement {
    let colors = *cx.colors();
    let metrics = cx.theme().metrics();
    div()
        .max_w(px(media::MAX_W))
        .px(px(10.))
        .py(px(5.))
        .rounded(px(14.))
        .border_1()
        .border_color(colors.separator)
        .flex()
        .flex_col()
        .child(
            div()
                .text_size(metrics.caption())
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(colors.text_secondary)
                .child(quote.sender.clone()),
        )
        .child(
            div()
                .text_size(metrics.small())
                .text_color(colors.text_secondary)
                .line_clamp(2)
                .child(quote.text.clone()),
        )
        .into_any_element()
}

/// The tapbacks on a message, as Messages draws them: a small bubble on
/// the bubble's top corner, blue when one of them is yours. Hovering
/// lists who reacted.
fn badge(reactions: &[Reaction], from_me: bool, names: &Names, cx: &App) -> AnyElement {
    let colors = *cx.colors();
    let mine = reactions.iter().any(|r| r.from_me);
    let (bg, fg) = if mine {
        (colors.imessage, colors.on_bubble)
    } else {
        (colors.received, colors.text_secondary)
    };
    // Newest first, each kind once, at most three.
    let mut kinds: Vec<&Tapback> = Vec::new();
    for r in reactions.iter().rev() {
        if !kinds.contains(&&r.tapback) && kinds.len() < 3 {
            kinds.push(&r.tapback);
        }
    }
    let who = reactions
        .iter()
        .map(|r| {
            let name = match &r.sender {
                _ if r.from_me => "You".to_owned(),
                Some(s) => names.short(s),
                None => String::new(),
            };
            format!("{} {name}", glyph_text(&r.tapback))
        })
        .collect::<Vec<_>>()
        .join("\n");
    let count = reactions.len();
    div()
        .id("tapbacks")
        .absolute()
        .top(px(-BADGE_ROOM - 4.))
        .when(from_me, |d| d.left(px(-12.)))
        .when(!from_me, |d| d.right(px(-12.)))
        .h(px(30.))
        .min_w(px(30.))
        .px(px(7.))
        .rounded_full()
        .bg(bg)
        .border_2()
        .border_color(colors.window)
        .flex()
        .items_center()
        .justify_center()
        .gap(px(3.))
        .children(kinds.into_iter().map(|t| tapback_glyph(t, fg)))
        .when(count > 3, |d| {
            d.child(
                div()
                    .text_size(px(10.))
                    .text_color(fg)
                    .child(count.to_string()),
            )
        })
        .tooltip(move |window, cx| Tooltip::new(who.clone()).build(window, cx))
        .into_any_element()
}

fn glyph_text(t: &Tapback) -> String {
    match t {
        Tapback::Love => "❤️".into(),
        Tapback::Like => "👍".into(),
        Tapback::Dislike => "👎".into(),
        Tapback::Laugh => "😂".into(),
        Tapback::Emphasize => "‼️".into(),
        Tapback::Question => "❓".into(),
        Tapback::Emoji(e) => e.clone(),
    }
}

fn tapback_glyph(t: &Tapback, fg: Hsla) -> AnyElement {
    let text = |s: &'static str, size: f32| {
        div()
            .text_size(px(size))
            .font_weight(FontWeight::BOLD)
            .text_color(fg)
            .child(s)
            .into_any_element()
    };
    match t {
        Tapback::Love => icon(Icon::Heart, px(15.)).text_color(fg).into_any_element(),
        Tapback::Like => icon(Icon::ThumbsUp, px(15.))
            .text_color(fg)
            .into_any_element(),
        Tapback::Dislike => icon(Icon::ThumbsDown, px(15.))
            .text_color(fg)
            .into_any_element(),
        Tapback::Laugh => text("HA HA", 9.),
        Tapback::Emphasize => text("!!", 14.),
        Tapback::Question => text("?", 15.),
        Tapback::Emoji(e) => div().text_size(px(15.)).child(e.clone()).into_any_element(),
    }
}

/// The received bubble with three pulsing dots.
fn typing_bubble(cx: &App) -> impl IntoElement {
    let colors = *cx.colors();
    let m = cx.theme().metrics();
    let dot = |i: usize| {
        div()
            .size(px(8.))
            .rounded_full()
            .bg(colors.text_secondary)
            .with_animation(
                ("typing-dot", i),
                Animation::new(Duration::from_millis(1200)).repeat(),
                move |d, t| {
                    // Each dot brightens in turn.
                    let phase = (t - i as f32 * 0.18).rem_euclid(1.0);
                    let lift = (phase * std::f32::consts::TAU).sin().max(0.0);
                    d.opacity(0.35 + 0.65 * lift)
                },
            )
    };
    div().pl(px(TAIL)).child(
        Bubble::new(colors.received, m.bubble_radius(), Tail::Left).child(
            div()
                .h(m.message_line() + m.bubble_pad_y() * 2.)
                .px(px(14.))
                .flex()
                .items_center()
                .gap(px(4.))
                .child(dot(0))
                .child(dot(1))
                .child(dot(2)),
        ),
    )
}
