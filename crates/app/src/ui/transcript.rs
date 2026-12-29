//! Turns a chat's messages into what the transcript draws: timestamp
//! separators, group events, bubble runs with tails, sender names in
//! groups, the receipt under your latest message, and each bubble's
//! photos and files, link preview, tapbacks and quoted reply.
//!
//! Pure data, so the layout rules are unit tested without a window.

use super::time;
use bb_core::app_message::{self, AppMessage};
use bb_core::rich_link::{self, URL_BALLOON};
use bb_core::{Names, Reaction, tapback};
use bb_store::{AttachmentRow, MessageRow};
use chrono::{DateTime, TimeZone};
use std::collections::HashMap;
use unicode_segmentation::UnicodeSegmentation;

/// A gap this long starts a new timestamp separator.
const SEPARATOR_GAP: i64 = 30 * 60_000;
/// A run of bubbles breaks (and gets its tail) after this long.
const RUN_GAP: i64 = 60_000;
/// Up to this many emoji alone show large without a bubble.
const JUMBO_MAX: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    IMessage,
    Sms,
    Received,
}

/// Stable identity for list diffing.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum Key {
    Separator(i64),
    Event(i64),
    Message(i64),
    Typing,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Receipt {
    /// "Delivered", "Read 9:41 AM", "Sent as Text Message".
    Status(String),
    /// The message didn't go out; clicking retries.
    Failed,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Bubble {
    pub row: MessageRow,
    pub kind: Kind,
    /// Last of its run: draws the tail (and the avatar in groups).
    pub tail: bool,
    /// First of its run: more space above, and the sender's name in
    /// groups.
    pub first: bool,
    pub sender_name: Option<String>,
    /// Group chats leave room for avatars beside incoming bubbles.
    pub avatar_slot: bool,
    /// The text, or `None` when there is none to show.
    pub text: Option<String>,
    /// Only emoji, few enough to draw large without a bubble.
    pub jumbo: bool,
    pub receipt: Option<Receipt>,
    /// Photos, videos, audio and files, in order.
    pub media: Vec<Media>,
    pub link: Option<Link>,
    /// Sent from an iMessage app, such as Apple Cash.
    pub app: Option<AppMessage>,
    /// The part of the message the text, link or app card is, which
    /// tapbacks and replies name.
    pub part: i64,
    /// Standing tapbacks on that part, oldest first.
    pub reactions: Vec<Reaction>,
    /// The message this one replies to.
    pub quote: Option<Quote>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaKind {
    Image,
    Video,
    Audio,
    Location,
    File,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Media {
    pub kind: MediaKind,
    pub attachment: AttachmentRow,
    /// The part of the message it is.
    pub part: i64,
    /// Standing tapbacks on it, oldest first.
    pub reactions: Vec<Reaction>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Link {
    pub url: String,
    pub title: Option<String>,
    /// "example.com".
    pub host: String,
    /// The preview image the sender's device attached.
    pub image: Option<AttachmentRow>,
    /// The sender's device is still fetching the page.
    pub loading: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Quote {
    /// "You", or the sender's short name.
    pub sender: String,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Item {
    Separator { day: String, time: String },
    Event(String),
    Bubble(Box<Bubble>),
    Typing { avatar_slot: bool },
}

pub struct Transcript {
    pub items: Vec<Item>,
    pub keys: Vec<Key>,
}

fn same_sender(a: &MessageRow, b: &MessageRow) -> bool {
    a.is_from_me == b.is_from_me && (a.is_from_me || a.sender == b.sender)
}

fn is_event(m: &MessageRow) -> bool {
    m.item_type != 0 || m.is_unsent()
}

fn kind(m: &MessageRow, chat_service: &str) -> Kind {
    if !m.is_from_me {
        return Kind::Received;
    }
    let service = m.service.as_deref().unwrap_or(chat_service);
    if service.eq_ignore_ascii_case("SMS") || service.eq_ignore_ascii_case("RCS") {
        Kind::Sms
    } else {
        Kind::IMessage
    }
}

/// Text without the object-replacement characters attachments and
/// iMessage apps leave (U+FFFD where the server couldn't decode one).
fn visible_text(m: &MessageRow) -> Option<String> {
    let t: String = m
        .text
        .as_deref()?
        .chars()
        .filter(|&c| c != '\u{fffc}' && c != '\u{fffd}')
        .collect();
    let t = t.trim_matches(|c: char| c.is_whitespace());
    (!t.is_empty()).then(|| t.to_owned())
}

fn is_emoji_grapheme(g: &str) -> bool {
    let Some(first) = g.chars().next() else {
        return false;
    };
    let c = first as u32;
    let pictographic = matches!(c,
        0x1F000..=0x1FAFF | 0x2600..=0x27BF | 0x2300..=0x23FF | 0x2B00..=0x2BFF
        | 0x3030 | 0x303D | 0x3297 | 0x3299 | 0x2190..=0x21FF | 0x2934 | 0x2935);
    let keycap = g.contains('\u{20E3}');
    let presentation =
        g.contains('\u{FE0F}') && (c == 0xA9 || c == 0xAE || c == 0x203C || c == 0x2049);
    pictographic || keycap || presentation
}

/// Whether text is only emoji, and few enough to draw large.
pub fn jumbo(text: &str) -> bool {
    let graphemes: Vec<&str> = text
        .graphemes(true)
        .filter(|g| !g.trim().is_empty())
        .collect();
    !graphemes.is_empty()
        && graphemes.len() <= JUMBO_MAX
        && !text
            .chars()
            .any(|c| c.is_ascii_alphanumeric() && !text.contains('\u{20E3}'))
        && graphemes.iter().all(|g| is_emoji_grapheme(g))
}

pub struct Context<'a, Tz: TimeZone> {
    pub names: &'a Names,
    pub is_group: bool,
    /// `iMessage`, `SMS`, `RCS`; `any` on macOS 26.
    pub chat_service: &'a str,
    pub now: DateTime<Tz>,
    pub to_local: &'a dyn Fn(i64) -> DateTime<Tz>,
    pub typing: bool,
    /// Tapbacks and stickers, by the GUID of the message they're on.
    pub associated: &'a HashMap<String, Vec<MessageRow>>,
    /// Messages replied to, by GUID (they may be outside the page).
    pub originals: &'a HashMap<String, MessageRow>,
}

/// What an attachment is, from its MIME type, else its UTI or name.
pub fn media_kind(a: &AttachmentRow) -> MediaKind {
    let mime = a.mime_type.as_deref().unwrap_or_default();
    let uti = a.uti.as_deref().unwrap_or_default();
    let name = a.transfer_name.as_deref().unwrap_or_default();
    let lower_name = name.to_ascii_lowercase();
    let ext = lower_name
        .rsplit_once('.')
        .map(|(_, e)| e)
        .unwrap_or_default();
    if mime == "text/x-vlocation"
        || uti == "public.vlocation"
        || lower_name.ends_with(".loc.vcf")
    {
        MediaKind::Location
    } else if mime.starts_with("image/")
        || matches!(
            uti,
            "public.jpeg"
                | "public.png"
                | "public.heic"
                | "public.heif"
                | "public.tiff"
                | "com.compuserve.gif"
                | "org.webmproject.webp"
                | "com.microsoft.bmp"
        )
        || matches!(
            ext,
            "jpg" | "jpeg" | "png" | "heic" | "heif" | "gif" | "webp" | "tif" | "tiff" | "bmp"
        )
    {
        MediaKind::Image
    } else if mime.starts_with("video/")
        || matches!(uti, "com.apple.quicktime-movie" | "public.mpeg-4")
        || matches!(ext, "mov" | "mp4" | "m4v")
    {
        MediaKind::Video
    } else if mime.starts_with("audio/")
        || uti == "com.apple.coreaudio-format"
        || matches!(ext, "caf" | "mp3" | "m4a" | "wav" | "aac" | "amr")
    {
        MediaKind::Audio
    } else {
        MediaKind::File
    }
}

/// Data a Messages extension (a link preview, an app) sent along; not
/// something to show as a file.
fn is_plugin_payload(a: &AttachmentRow) -> bool {
    a.transfer_name
        .as_deref()
        .is_some_and(|n| n.contains("pluginPayloadAttachment"))
}

/// The links in a message's text, as byte ranges and the URL each
/// opens: words starting with `http://`, `https://` or `www.`, without
/// the punctuation that ends a sentence.
pub fn links(text: &str) -> Vec<(std::ops::Range<usize>, String)> {
    let mut out = Vec::new();
    let mut start = None;
    for (i, c) in text.char_indices().chain([(text.len(), ' ')]) {
        match (c.is_whitespace(), start) {
            (false, None) => start = Some(i),
            (true, Some(s)) => {
                let word = text[s..i]
                    .trim_end_matches(['.', ',', '!', '?', ')', ']', '\'', '"', '”', ':', ';']);
                let lower = word.to_ascii_lowercase();
                let url = if lower.starts_with("http://") || lower.starts_with("https://") {
                    Some(word.to_owned())
                } else if lower.starts_with("www.") && word.len() > 4 {
                    Some(format!("https://{word}"))
                } else {
                    None
                };
                if let Some(url) = url.filter(|u| u.contains('.')) {
                    out.push((s..s + word.len(), url));
                }
                start = None;
            }
            _ => {}
        }
    }
    out
}

fn looks_like_url(text: &str) -> bool {
    let t = text.trim();
    !t.contains(char::is_whitespace)
        && (t.starts_with("http://") || t.starts_with("https://") || t.contains('.'))
}

fn link(m: &MessageRow, text: Option<&str>) -> Option<Link> {
    if m.balloon_bundle_id.as_deref() != Some(URL_BALLOON) {
        return None;
    }
    let rich = m.payload_data.as_ref().and_then(rich_link::parse);
    let url = rich
        .as_ref()
        .and_then(|r| r.url.clone())
        .or_else(|| text.filter(|t| looks_like_url(t)).map(str::to_owned))?;
    let image = m
        .attachments
        .iter()
        .filter(|a| is_plugin_payload(a))
        .max_by_key(|a| a.total_bytes.unwrap_or(0))
        .cloned();
    let host = rich_link::display_host(&url);
    Some(Link {
        title: rich.as_ref().and_then(|r| r.title.clone()),
        loading: rich.as_ref().is_some_and(|r| r.placeholder),
        image,
        host,
        url,
    })
}

/// The standing tapbacks on each part of a message.
fn reactions_on(
    m: &MessageRow,
    associated: &HashMap<String, Vec<MessageRow>>,
) -> Vec<(i64, Vec<Reaction>)> {
    let Some(on) = associated.get(&m.guid) else {
        return Vec::new();
    };
    let mut parts: Vec<i64> = on.iter().map(|a| a.associated_part.unwrap_or(0)).collect();
    parts.sort_unstable();
    parts.dedup();
    parts
        .into_iter()
        .map(|part| (part, tapback::reactions(on, part)))
        .filter(|(_, r)| !r.is_empty())
        .collect()
}

/// Which part of the message each attachment is, and the text's part:
/// tapbacks and replies name the part they're on. The attributed body
/// numbers its runs; without it, each attachment is a part in order and
/// the text comes after them.
struct Parts {
    attachments: HashMap<String, i64>,
    text: Option<i64>,
}

impl Parts {
    fn of(m: &MessageRow) -> Self {
        let mut parts = Self {
            attachments: HashMap::new(),
            text: None,
        };
        let runs = m
            .attributed_body
            .as_ref()
            .and_then(|b| b.get(0).or(Some(b)))
            .and_then(|b| b.get("runs"))
            .and_then(|r| r.as_array());
        for run in runs.into_iter().flatten() {
            let attributes = &run["attributes"];
            let Some(part) = attributes["__kIMMessagePartAttributeName"].as_i64() else {
                continue;
            };
            match attributes["__kIMFileTransferGUIDAttributeName"].as_str() {
                Some(guid) => {
                    parts.attachments.insert(guid.to_owned(), part);
                }
                None => parts.text = Some(parts.text.map_or(part, |t| t.min(part))),
            }
        }
        parts
    }

    fn attachment(&self, a: &AttachmentRow, index: usize) -> i64 {
        self.attachments
            .get(&a.guid)
            .copied()
            .unwrap_or(index as i64)
    }
}

pub fn build<Tz: TimeZone>(rows: &[MessageRow], cx: &Context<'_, Tz>) -> Transcript
where
    Tz::Offset: std::fmt::Display,
{
    let mut items = Vec::new();
    let mut keys = Vec::new();
    let receipts = Receipts::find(rows, cx);
    let mut prev: Option<&MessageRow> = None;
    for (i, m) in rows.iter().enumerate() {
        let new_section = prev.is_none_or(|p| m.date_created - p.date_created > SEPARATOR_GAP);
        if new_section {
            let (day, time) = time::separator(&(cx.to_local)(m.date_created), &cx.now);
            keys.push(Key::Separator(m.id));
            items.push(Item::Separator { day, time });
        }
        if is_event(m) {
            let text = cx
                .names
                .group_event(m)
                .unwrap_or_else(|| cx.names.preview(m));
            if !text.is_empty() {
                keys.push(Key::Event(m.id));
                items.push(Item::Event(text));
            }
            prev = Some(m);
            continue;
        }
        let continues = !new_section
            && prev.is_some_and(|p| {
                !is_event(p) && same_sender(p, m) && m.date_created - p.date_created <= RUN_GAP
            });
        let next = rows.get(i + 1);
        let next_continues = next.is_some_and(|n| {
            !is_event(n) && same_sender(m, n) && n.date_created - m.date_created <= RUN_GAP
        });
        let mut text = visible_text(m);
        let link = link(m, text.as_deref());
        let app = app_message::parse(m.balloon_bundle_id.as_deref(), m.payload_data.as_ref());
        // An app's message is its card; any text is its placeholder.
        if app.is_some() {
            text = None;
        }
        // The card shows the link; a bare URL needs no bubble as well.
        if link.is_some() && text.as_deref().is_some_and(looks_like_url) {
            text = None;
        }
        let parts = Parts::of(m);
        let mut media: Vec<Media> = m
            .attachments
            .iter()
            .enumerate()
            .filter(|(_, a)| !a.hidden && !is_plugin_payload(a))
            .map(|(i, a)| Media {
                kind: media_kind(a),
                attachment: a.clone(),
                part: parts.attachment(a, i),
                reactions: Vec::new(),
            })
            .collect();
        let part = parts.text.unwrap_or(if media.is_empty() {
            0
        } else {
            m.attachments.len() as i64
        });
        // Parts unsent from a message that still has others.
        let unsent = m.unsent_parts();
        media.retain(|x| !unsent.contains(&x.part));
        if unsent.contains(&part) {
            text = None;
        }
        // Each tapback sits on its part; one on a part not shown here goes
        // on the last thing that is.
        let mut reactions = Vec::new();
        let has_body = text.is_some() || link.is_some() || app.is_some();
        for (on, mut rs) in reactions_on(m, cx.associated) {
            let shown = media.iter().position(|x| x.part == on);
            let on_media = match shown {
                Some(i) if !(has_body && on == part) => Some(i),
                _ if has_body => None,
                _ => media.len().checked_sub(1),
            };
            match on_media {
                Some(i) => media[i].reactions.append(&mut rs),
                None => reactions.append(&mut rs),
            }
        }
        let jumbo = text.as_deref().is_some_and(jumbo) && media.is_empty();
        let quote = m
            .thread_originator_guid
            .as_ref()
            .and_then(|g| cx.originals.get(g))
            .map(|o| Quote {
                sender: match &o.sender {
                    _ if o.is_from_me => "You".into(),
                    Some(s) => cx.names.short(s),
                    None => String::new(),
                },
                text: cx.names.preview(o),
            });
        let receipt = if m.is_from_me && m.is_failed() {
            Some(Receipt::Failed)
        } else {
            receipts.for_message(m, cx)
        };
        // A receipt or a failure ends the run visually, so it keeps its tail.
        let tail = !next_continues || receipt.is_some();
        let sender_name = (cx.is_group && !m.is_from_me && !continues)
            .then(|| m.sender.as_deref().map(|s| cx.names.short(s)))
            .flatten();
        keys.push(Key::Message(m.id));
        items.push(Item::Bubble(Box::new(Bubble {
            kind: kind(m, cx.chat_service),
            tail,
            first: !continues,
            sender_name,
            avatar_slot: cx.is_group && !m.is_from_me,
            text,
            jumbo,
            receipt,
            media,
            link,
            app,
            part,
            reactions,
            quote,
            row: m.clone(),
        })));
        if !unsent.is_empty() {
            keys.push(Key::Event(m.id));
            items.push(Item::Event(match &m.sender {
                _ if m.is_from_me => "You unsent a message".into(),
                Some(s) => format!("{} unsent a message", cx.names.short(s)),
                None => "Someone unsent a message".into(),
            }));
        }
        prev = Some(m);
    }
    if cx.typing {
        keys.push(Key::Typing);
        items.push(Item::Typing {
            avatar_slot: cx.is_group,
        });
    }
    Transcript { items, keys }
}

/// The status under your latest message. Read receipts exist only in
/// iMessage DMs; groups and SMS say Delivered at most.
/// Which of my messages carry a receipt, as in Messages: "Read" under
/// the newest one that was read, and "Delivered" under the newest one
/// delivered after it. A message still on its way shows nothing, and the
/// earlier ones keep theirs until it arrives.
struct Receipts {
    read: Option<i64>,
    delivered: Option<i64>,
    /// The newest of my messages, for "Sent as Text Message".
    newest: Option<i64>,
}

impl Receipts {
    fn find<Tz: TimeZone>(rows: &[MessageRow], cx: &Context<'_, Tz>) -> Self {
        let mine: Vec<&MessageRow> = rows
            .iter()
            .filter(|m| m.is_from_me && !is_event(m) && !m.is_failed())
            .collect();
        let read = mine
            .iter()
            .rev()
            .find(|m| m.date_read.is_some() && shows_read(m, cx))
            .map(|m| m.id);
        let delivered = mine
            .iter()
            .rev()
            .take_while(|m| Some(m.id) != read)
            .find(|m| is_delivered(m))
            .map(|m| m.id);
        Self {
            read,
            delivered,
            newest: mine.last().map(|m| m.id),
        }
    }

    fn for_message<Tz: TimeZone>(&self, m: &MessageRow, cx: &Context<'_, Tz>) -> Option<Receipt>
    where
        Tz::Offset: std::fmt::Display,
    {
        if Some(m.id) == self.read {
            let read = m.date_read?;
            return Some(Receipt::Status(time::receipt(
                "Read",
                &(cx.to_local)(read),
                &cx.now,
            )));
        }
        if Some(m.id) == self.delivered {
            return Some(Receipt::Status("Delivered".into()));
        }
        if Some(m.id) == self.newest && !m.is_pending() && kind(m, cx.chat_service) == Kind::Sms {
            return Some(Receipt::Status("Sent as Text Message".into()));
        }
        None
    }
}

/// Read receipts come only from iMessage, and not in groups.
fn shows_read<Tz: TimeZone>(m: &MessageRow, cx: &Context<'_, Tz>) -> bool {
    !cx.is_group && kind(m, cx.chat_service) == Kind::IMessage
}

/// Some servers set the flag without the date.
fn is_delivered(m: &MessageRow) -> bool {
    !m.is_pending() && (m.date_delivered.is_some() || m.is_delivered)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    const MIN: i64 = 60_000;

    fn msg(id: i64, from: Option<&str>, text: &str, date: i64) -> MessageRow {
        MessageRow {
            id,
            guid: format!("g{id}"),
            sender: from.map(str::to_owned),
            is_from_me: from.is_none(),
            text: Some(text.into()),
            date_created: date,
            service: Some("iMessage".into()),
            ..Default::default()
        }
    }

    fn build_with(rows: &[MessageRow], is_group: bool, typing: bool) -> Transcript {
        build_full(rows, is_group, typing, &HashMap::new(), &HashMap::new())
    }

    fn build_full(
        rows: &[MessageRow],
        is_group: bool,
        typing: bool,
        associated: &HashMap<String, Vec<MessageRow>>,
        originals: &HashMap<String, MessageRow>,
    ) -> Transcript {
        let names = Names::default();
        let to_local = |ms: i64| Utc.timestamp_millis_opt(ms).unwrap();
        let cx = Context {
            names: &names,
            is_group,
            chat_service: "iMessage",
            now: Utc.timestamp_millis_opt(1_800_000_000_000).unwrap(),
            to_local: &to_local,
            typing,
            associated,
            originals,
        };
        build(rows, &cx)
    }

    fn bubbles(t: &Transcript) -> Vec<&Bubble> {
        t.items
            .iter()
            .filter_map(|i| match i {
                Item::Bubble(b) => Some(b.as_ref()),
                _ => None,
            })
            .collect()
    }

    const T0: i64 = 1_799_990_000_000;

    #[test]
    fn runs_tails_and_separators() {
        let rows = vec![
            msg(1, Some("a"), "hi", T0),
            msg(2, Some("a"), "there", T0 + 10_000),
            msg(3, None, "hey", T0 + 20_000),
            msg(4, None, "later", T0 + 5 * MIN),
            msg(5, None, "much later", T0 + 60 * MIN),
        ];
        let t = build_with(&rows, false, false);
        let seps = t
            .items
            .iter()
            .filter(|i| matches!(i, Item::Separator { .. }))
            .count();
        assert_eq!(seps, 2);
        let b = bubbles(&t);
        assert_eq!(
            b.iter().map(|b| (b.first, b.tail)).collect::<Vec<_>>(),
            [
                (true, false),
                (false, true),
                (true, true),
                (true, true),
                (true, true)
            ]
        );
        assert_eq!(b[0].kind, Kind::Received);
        assert_eq!(b[2].kind, Kind::IMessage);
    }

    #[test]
    fn group_names_and_avatars() {
        let rows = vec![
            msg(1, Some("+15550000001"), "one", T0),
            msg(2, Some("+15550000001"), "two", T0 + 1000),
            msg(3, Some("+15550000002"), "three", T0 + 2000),
        ];
        let t = build_with(&rows, true, true);
        let b = bubbles(&t);
        assert!(b[0].sender_name.is_some());
        assert!(b[1].sender_name.is_none());
        assert!(b[2].sender_name.is_some());
        assert!(b.iter().all(|b| b.avatar_slot));
        assert_eq!(t.keys.last(), Some(&Key::Typing));
    }

    #[test]
    fn earlier_receipts_stay_until_the_newest_arrives() {
        let mut a = msg(1, None, "one", T0);
        a.date_delivered = Some(T0 + 1000);
        a.date_read = Some(T0 + 2000);
        let mut b = msg(2, None, "two", T0 + 3000);
        b.date_delivered = Some(T0 + 4000);
        // Sent, but not delivered yet: the receipts above stay.
        let c = msg(3, None, "three", T0 + 5000);
        let t = build_with(&[a, b, c.clone()], false, false);
        let bs = bubbles(&t);
        let Some(Receipt::Status(s)) = &bs[0].receipt else {
            panic!("{:?}", bs[0].receipt)
        };
        assert!(s.starts_with("Read "), "{s}");
        assert_eq!(bs[1].receipt, Some(Receipt::Status("Delivered".into())));
        assert_eq!(bs[2].receipt, None);

        // The flag alone counts as delivered; Delivered moves down.
        let mut c = c;
        c.is_delivered = true;
        let mut a = msg(1, None, "one", T0);
        a.date_read = Some(T0 + 2000);
        let t = build_with(&[a, c], false, false);
        let bs = bubbles(&t);
        assert!(matches!(&bs[0].receipt, Some(Receipt::Status(s)) if s.starts_with("Read ")));
        assert_eq!(bs[1].receipt, Some(Receipt::Status("Delivered".into())));
    }

    #[test]
    fn read_and_delivered_each_sit_under_their_newest() {
        let mut a = msg(1, None, "one", T0);
        a.date_delivered = Some(T0 + 1000);
        a.date_read = Some(T0 + 2000);
        let mut b = msg(2, None, "two", T0 + 3000);
        b.date_delivered = Some(T0 + 4000);
        let t = build_with(&[a.clone(), b.clone()], false, false);
        let bs = bubbles(&t);
        assert!(matches!(&bs[0].receipt, Some(Receipt::Status(s)) if s.starts_with("Read ")));
        assert_eq!(bs[1].receipt, Some(Receipt::Status("Delivered".into())));
        assert!(bs[1].tail);

        // Once the newer one is read, it takes Read and the older is bare.
        b.date_read = Some(T0 + 5000);
        let t = build_with(&[a, b.clone()], false, false);
        let bs = bubbles(&t);
        assert_eq!(bs[0].receipt, None);
        assert!(matches!(&bs[1].receipt, Some(Receipt::Status(s)) if s.starts_with("Read ")));

        // Groups don't show Read.
        let t = build_with(&[b], true, false);
        assert_eq!(
            bubbles(&t)[0].receipt,
            Some(Receipt::Status("Delivered".into()))
        );
    }

    #[test]
    fn failed_sends_say_so() {
        let mut m = msg(1, None, "nope", T0);
        m.send_state = bb_store::SEND_FAILED;
        let t = build_with(&[m], false, false);
        assert_eq!(bubbles(&t)[0].receipt, Some(Receipt::Failed));
    }

    #[test]
    fn jumbo_emoji() {
        assert!(jumbo("😂"));
        assert!(jumbo("❤️🔥"));
        assert!(jumbo("👍🏽"));
        assert!(jumbo("👨‍👩‍👧"));
        assert!(!jumbo("😂😂😂😂"));
        assert!(!jumbo("ok 👍"));
        assert!(!jumbo("1"));
    }

    fn attachment(guid: &str, name: &str, mime: Option<&str>) -> AttachmentRow {
        AttachmentRow {
            guid: guid.into(),
            transfer_name: Some(name.into()),
            mime_type: mime.map(Into::into),
            total_bytes: Some(100),
            ..Default::default()
        }
    }

    #[test]
    fn attachments_become_media_and_plugin_data_is_hidden() {
        let mut m = msg(1, Some("a"), "\u{fffc}\u{fffc}look", T0);
        m.attachments = vec![
            attachment("p", "IMG_1.HEIC", None),
            attachment("v", "clip.mov", Some("video/quicktime")),
            attachment("x", "x.pluginPayloadAttachment", None),
            attachment("f", "notes.pdf", Some("application/pdf")),
        ];
        m.attachments[3].hidden = false;
        let t = build_with(&[m], false, false);
        let b = bubbles(&t)[0];
        assert_eq!(
            b.media.iter().map(|m| m.kind).collect::<Vec<_>>(),
            [MediaKind::Image, MediaKind::Video, MediaKind::File]
        );
        assert_eq!(b.text.as_deref(), Some("look"));
        assert!(!b.jumbo);
    }

    #[test]
    fn tapbacks_sit_on_the_part_they_are_on() {
        let mut m = msg(1, Some("a"), "\u{fffc}nice", T0);
        m.attachments = vec![attachment("p", "IMG_1.HEIC", None)];
        let tapback = |id, part, kind: &str| {
            let mut t = msg(id, None, "", T0 + 1000);
            t.associated_guid = Some(format!("p:{part}/{}", m.guid));
            t.associated_type = Some(kind.into());
            t.associated_part = Some(part);
            t
        };
        let on = |m: &MessageRow, tapbacks: Vec<MessageRow>| {
            let associated = HashMap::from([(m.guid.clone(), tapbacks)]);
            let t = build_full(
                std::slice::from_ref(m),
                false,
                false,
                &associated,
                &HashMap::new(),
            );
            let b = bubbles(&t)[0].clone();
            (
                b.media[0].part,
                b.media[0].reactions.len(),
                b.part,
                b.reactions.len(),
            )
        };
        // Without an attributed body, the photo is part 0 and the text 1.
        assert_eq!(on(&m, vec![tapback(2, 0, "love")]), (0, 1, 1, 0));
        assert_eq!(on(&m, vec![tapback(2, 1, "like")]), (0, 0, 1, 1));
        // The attributed body numbers them otherwise.
        m.attributed_body = Some(serde_json::json!([{
            "string": "nice\u{fffc}",
            "runs": [
                {"range": [0, 4], "attributes": {"__kIMMessagePartAttributeName": 0}},
                {"range": [4, 1], "attributes": {
                    "__kIMMessagePartAttributeName": 1,
                    "__kIMFileTransferGUIDAttributeName": "p"
                }}
            ]
        }]));
        assert_eq!(on(&m, vec![tapback(2, 0, "love")]), (1, 0, 0, 1));
        assert_eq!(on(&m, vec![tapback(2, 1, "love")]), (1, 1, 0, 0));
        // A part that isn't shown goes on the text.
        assert_eq!(on(&m, vec![tapback(2, 5, "love")]), (1, 0, 0, 1));
    }

    #[test]
    fn an_unsent_message_is_a_note_and_loses_its_receipt() {
        let mut a = msg(1, None, "Staying over for a bit?", T0);
        a.date_delivered = Some(T0 + 500);
        a.date_read = Some(T0 + 600);
        // As Messages records an unsend: edited, its part listed as
        // retracted, no parts left, and no date_retracted. The old text
        // can linger in the cache.
        let mut b = msg(2, None, "Turned off location?", T0 + 1000);
        b.date_delivered = Some(T0 + 1500);
        b.date_read = Some(T0 + 2000);
        b.date_edited = Some(T0 + 3000);
        b.part_count = Some(0);
        b.summary_info = Some(serde_json::json!([{ "retractedParts": [0] }]));
        let t = build_with(&[a, b.clone()], false, false);
        let bs = bubbles(&t);
        assert_eq!(bs.len(), 1);
        assert!(matches!(&bs[0].receipt, Some(Receipt::Status(s)) if s.starts_with("Read ")));
        assert!(
            t.items
                .contains(&Item::Event("You unsent a message".into()))
        );
        // Apple's own key for the parts is `rp`.
        b.summary_info = Some(serde_json::json!([{ "rp": [0] }]));
        assert!(b.is_unsent());
        // An edit alone isn't an unsend.
        b.summary_info = None;
        assert!(!b.is_unsent());
    }

    #[test]
    fn a_partly_unsent_message_keeps_the_rest() {
        let mut m = msg(1, Some("a"), "\u{fffc}look", T0);
        m.attachments = vec![attachment("p", "IMG_1.HEIC", None)];
        m.date_edited = Some(T0 + 1000);
        m.part_count = Some(1);
        m.summary_info = Some(serde_json::json!([{ "retractedParts": [0] }]));
        let t = build_with(&[m], false, false);
        let b = bubbles(&t)[0];
        assert!(b.media.is_empty());
        assert_eq!(b.text.as_deref(), Some("look"));
        assert!(t.items.contains(&Item::Event("a unsent a message".into())));
    }

    #[test]
    fn an_app_message_is_a_card_without_its_placeholder() {
        let mut m = msg(1, None, "\u{fffd}", T0);
        m.balloon_bundle_id = Some(
            "com.apple.messages.MSMessageExtensionBalloonPlugin:0000000000:\
             com.apple.PassbookUIService.PeerPaymentMessagesExtension"
                .into(),
        );
        let t = build_with(&[m], false, false);
        let b = bubbles(&t)[0];
        assert_eq!(b.text, None);
        assert_eq!(b.app.as_ref().map(|a| a.app.as_str()), Some("Apple Cash"));
        // A stray replacement character alone isn't text either.
        let t = build_with(&[msg(2, Some("a"), "\u{fffd}", T0)], false, false);
        assert_eq!(bubbles(&t).first().and_then(|b| b.text.clone()), None);
    }

    #[test]
    fn a_url_balloon_is_a_card_without_its_bare_url() {
        let mut m = msg(1, Some("a"), "https://example.com/trailer", T0);
        m.balloon_bundle_id = Some(URL_BALLOON.into());
        m.attachments = vec![
            attachment("icon", "a.pluginPayloadAttachment", None),
            AttachmentRow {
                total_bytes: Some(5000),
                ..attachment("image", "b.pluginPayloadAttachment", None)
            },
        ];
        let t = build_with(&[m], false, false);
        let b = bubbles(&t)[0];
        let link = b.link.as_ref().unwrap();
        assert_eq!(link.host, "example.com");
        assert_eq!(link.image.as_ref().unwrap().guid, "image");
        assert_eq!(b.text, None);
        assert!(b.media.is_empty());
    }

    #[test]
    fn tapbacks_and_quotes_attach_to_their_message() {
        let original = msg(1, Some("a"), "dinner at 8?", T0);
        let mut reply = msg(2, None, "works for me", T0 + 1000);
        reply.thread_originator_guid = Some(original.guid.clone());
        let mut love = msg(3, Some("a"), "Loved “works for me”", T0 + 2000);
        love.associated_guid = Some(reply.guid.clone());
        love.associated_type = Some("love".into());
        let associated = HashMap::from([(reply.guid.clone(), vec![love])]);
        let originals = HashMap::from([(original.guid.clone(), original.clone())]);
        let t = build_full(&[original, reply], false, false, &associated, &originals);
        let b = bubbles(&t);
        assert!(b[0].reactions.is_empty());
        assert_eq!(b[1].reactions.len(), 1);
        assert_eq!(b[1].reactions[0].tapback, bb_core::Tapback::Love);
        let quote = b[1].quote.as_ref().unwrap();
        assert_eq!(quote.text, "dinner at 8?");
    }

    #[test]
    fn finds_links_in_text() {
        let text = "See https://example.com/a?b=1. Or www.example.org, not e.g. this";
        let found = links(text);
        assert_eq!(found.len(), 2);
        assert_eq!(&text[found[0].0.clone()], "https://example.com/a?b=1");
        assert_eq!(found[1].1, "https://www.example.org");
        assert!(links("no links here").is_empty());
        assert!(links("https://").is_empty());
    }
}
