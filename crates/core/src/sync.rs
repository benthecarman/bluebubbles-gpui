//! First sync, catch-up and reconcile. The server keeps no event log, so
//! after any gap the engine asks for new rows by ROWID and for rows whose
//! receipts or edits changed since the last sync.

use crate::address::{self, Region};
use crate::avatar;
use crate::engine::{EngineError, Internal};
use crate::now_ms;
use bb_api::{Client, Message, MessageQuery, WhereClause};
use bb_store::{Batch, ContactInput, Store, StoreError};
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc::UnboundedSender;

/// The highest server ROWID every earlier row of which we have.
pub(crate) const ROWID_KEY: &str = "sync.rowid";
/// When the last sync started (ms).
pub(crate) const RECONCILE_KEY: &str = "sync.reconciled_at";
pub(crate) const CONTACTS_KEY: &str = "sync.contacts_at";
/// When contact photos last arrived, and when they were last asked for.
pub(crate) const AVATARS_KEY: &str = "sync.avatars_at";
const AVATARS_TRIED_KEY: &str = "sync.avatars_tried_at";
/// After a failed photo download, wait this long before asking again.
const AVATAR_RETRY_MS: i64 = 30 * 60_000;
/// Before photos have ever arrived, retry failed attempts sooner.
const INITIAL_PHOTO_RETRY_MS: i64 = 2 * 60_000;
/// When the Mac was last asked for photos people share through iMessage.
const SHARED_PHOTOS_KEY: &str = "sync.shared_photos_at";
const SHARED_PHOTOS_TRIED_KEY: &str = "sync.shared_photos_tried_at";
/// Ask again for each person's shared photo after this long.
const SHARED_RECHECK_MS: i64 = 7 * 24 * 60 * 60_000;

/// 2001-01-01 in Unix ms: `where` clauses compare Apple-epoch nanoseconds.
const APPLE_EPOCH_MS: i64 = 978_307_200_000;

const CHAT_PAGE: u32 = 200;
const MESSAGE_PAGE: u32 = 500;
/// After a very long gap, stop here; older rows arrive with history.
const CATCH_UP_LIMIT: u32 = 20_000;
/// Receipts can carry the Mac's clock; look this far behind.
const RECONCILE_OVERLAP: i64 = 10 * 60_000;
const PREFETCH_CHATS: usize = 20;
pub(crate) const HISTORY_PAGE: u32 = 50;

pub(crate) struct Sync {
    pub api: Client,
    pub store: Store,
    pub region: Region,
    pub tx: UnboundedSender<Internal>,
    /// Messages created before this don't notify.
    pub notify_since: i64,
    pub macos: Option<(u32, u32)>,
    pub contacts_every: Duration,
    /// Shared photos come from the Private API helper.
    pub private_api: bool,
}

impl Sync {
    pub async fn run(self) -> Result<(), EngineError> {
        let started = now_ms();
        if self.store.get_i64(ROWID_KEY)?.is_none() {
            self.first_sync().await?;
        }
        self.catch_up().await?;
        self.reconcile(started).await?;
        self.store.set_i64(RECONCILE_KEY, started)?;
        if let Err(e) = self.contacts().await {
            tracing::warn!("contacts sync failed: {e}");
        }
        Ok(())
    }

    fn apply(&self, batch: Batch) -> Result<(), EngineError> {
        self.apply_with(batch, self.notify_since)
    }

    /// Applies without notifying: what the first sync finds is old news.
    fn apply_quiet(&self, batch: Batch) -> Result<(), EngineError> {
        self.apply_with(batch, i64::MAX)
    }

    fn apply_with(&self, batch: Batch, notify_since: i64) -> Result<(), EngineError> {
        let changes = self.store.apply(batch)?;
        let _ = self.tx.send(Internal::Applied {
            changes,
            notify_since,
        });
        Ok(())
    }

    async fn first_sync(&self) -> Result<(), EngineError> {
        // The cursor comes first, so rows that arrive while the chat list
        // pages in are picked up by the catch-up that follows.
        let mut newest = MessageQuery::new(1);
        newest.sort = "DESC".into();
        newest.with = Vec::new();
        let cursor = self
            .api
            .query_messages(&newest)
            .await?
            .items
            .first()
            .and_then(|m| m.original_rowid)
            .unwrap_or(0);
        let mut offset = 0;
        loop {
            let page = self.api.chats(offset, CHAT_PAGE).await?;
            let n = page.items.len() as u32;
            self.apply_quiet(Batch {
                chats: page.items,
                ..Default::default()
            })?;
            if n < CHAT_PAGE {
                break;
            }
            offset += n;
        }
        self.store.set_i64(ROWID_KEY, cursor)?;
        for chat in self.store.chats(false)?.into_iter().take(PREFETCH_CHATS) {
            match self.api.chat_messages(&chat.guid, None, HISTORY_PAGE).await {
                Ok(messages) => {
                    let done = (messages.len() as u32) < HISTORY_PAGE;
                    self.apply_quiet(history_batch(&chat.guid, messages, done))?;
                }
                Err(e) => {
                    // Don't let one failing chat abort the initial sync,
                    // catch-up, or contact/photo sync.
                    tracing::warn!("prefetching chat {}: {e}", chat.guid);
                }
            }
        }
        Ok(())
    }

    async fn catch_up(&self) -> Result<(), EngineError> {
        let cursor = self.store.get_i64(ROWID_KEY)?.unwrap_or(0);
        let mut newest = cursor;
        let mut offset = 0;
        // Pages sort by date, not ROWID, so the cursor only moves once
        // every page is in; offsets keep the window fixed meanwhile.
        loop {
            let mut query = MessageQuery::new(MESSAGE_PAGE);
            query.r#where.push(WhereClause {
                statement: "message.ROWID > :rowid".into(),
                args: json!({ "rowid": cursor }),
            });
            query.offset = offset;
            let page = self.api.query_messages(&query).await?;
            let n = page.items.len() as u32;
            newest = page
                .items
                .iter()
                .filter_map(|m| m.original_rowid)
                .fold(newest, i64::max);
            self.apply(Batch {
                messages: page.items.into_iter().map(|m| (None, m)).collect(),
                ..Default::default()
            })?;
            offset += n;
            if n < MESSAGE_PAGE || offset >= CATCH_UP_LIMIT {
                break;
            }
        }
        self.store.set_i64(ROWID_KEY, newest)?;
        Ok(())
    }

    async fn reconcile(&self, started: i64) -> Result<(), EngineError> {
        let since = self.store.get_i64(RECONCILE_KEY)?.unwrap_or(started) - RECONCILE_OVERLAP;
        let apple_ns = (since - APPLE_EPOCH_MS).max(0) * 1_000_000;
        let mut columns = vec!["date_delivered", "date_read"];
        // Edits and unsends exist from macOS 13.
        if self.macos.is_some_and(|v| v >= (13, 0)) {
            columns.extend(["date_edited", "date_retracted"]);
        }
        let statement = format!(
            "({})",
            columns
                .iter()
                .map(|c| format!("message.{c} >= :since"))
                .collect::<Vec<_>>()
                .join(" OR ")
        );
        let mut offset = 0;
        loop {
            let mut query = MessageQuery::new(MESSAGE_PAGE);
            query.r#where.push(WhereClause {
                statement: statement.clone(),
                args: json!({ "since": apple_ns }),
            });
            query.offset = offset;
            let page = self.api.query_messages(&query).await?;
            let n = page.items.len() as u32;
            // Catch-up brings in new rows; here only changes to rows that
            // keep history unbroken (an old receipt or edit is not one).
            let mut fit = Vec::new();
            for m in page.items {
                if fits_history(&self.store, &m)? {
                    fit.push((None, m));
                }
            }
            self.apply(Batch {
                messages: fit,
                ..Default::default()
            })?;
            offset += n;
            if n < MESSAGE_PAGE || offset >= CATCH_UP_LIMIT {
                break;
            }
        }
        Ok(())
    }

    async fn contacts(&self) -> Result<(), EngineError> {
        let every = self.contacts_every.as_millis() as i64;
        let now = now_ms();
        if now - self.store.get_i64(CONTACTS_KEY)?.unwrap_or(0) >= every {
            // Names first and without photos: that response is small, so
            // names show at once even when the photos take minutes.
            let contacts = self.api.contacts(false).await?;
            let inputs: Vec<ContactInput> = contacts
                .iter()
                .enumerate()
                .map(|(i, c)| ContactInput {
                    id: contact_id(c, i),
                    display_name: c.display_name.clone(),
                    first_name: c.first_name.clone(),
                    last_name: c.last_name.clone(),
                    nickname: c.nickname.clone(),
                    addresses: self.addresses(c),
                    avatar: None,
                })
                .collect();
            self.store.replace_contacts(&inputs)?;
            self.store.set_i64(CONTACTS_KEY, now)?;
            let _ = self.tx.send(Internal::ContactsChanged);
        }
        let avatars_at = self.store.get_i64(AVATARS_KEY)?;
        let avatar_retry = if avatars_at.is_some() {
            AVATAR_RETRY_MS
        } else {
            INITIAL_PHOTO_RETRY_MS
        };
        let due = now - avatars_at.unwrap_or(0) >= every
            && now - self.store.get_i64(AVATARS_TRIED_KEY)?.unwrap_or(0) >= avatar_retry;
        let shared_at = self.store.get_i64(SHARED_PHOTOS_KEY)?;
        let shared_retry = if shared_at.is_some() {
            AVATAR_RETRY_MS
        } else {
            INITIAL_PHOTO_RETRY_MS
        };
        let shared_due = self.private_api
            && now - shared_at.unwrap_or(0) >= every
            && now - self.store.get_i64(SHARED_PHOTOS_TRIED_KEY)?.unwrap_or(0) >= shared_retry;
        if due {
            self.store.set_i64(AVATARS_TRIED_KEY, now)?;
        }
        if shared_due {
            self.store.set_i64(SHARED_PHOTOS_TRIED_KEY, now)?;
        }
        if !due && !shared_due {
            return Ok(());
        }
        let (api, store, tx, region) = (
            self.api.clone(),
            self.store.clone(),
            self.tx.clone(),
            self.region,
        );
        tokio::spawn(async move {
            let mut changed = 0;
            if due {
                match avatars(&api, &store).await {
                    Ok(n) => {
                        let _ = store.set_i64(AVATARS_KEY, now_ms());
                        changed += n;
                    }
                    Err(e) => tracing::warn!("contact photos: {e}"),
                }
            }
            // After the contact photos, which come first, so only people
            // without one are asked about.
            if shared_due {
                match shared_photos(&api, &store, region).await {
                    Ok(n) => {
                        let _ = store.set_i64(SHARED_PHOTOS_KEY, now_ms());
                        changed += n;
                    }
                    Err(e) => tracing::warn!("shared photos: {e}"),
                }
            }
            if changed > 0 {
                let _ = tx.send(Internal::ContactsChanged);
            }
        });
        Ok(())
    }

    fn addresses(&self, c: &bb_api::Contact) -> Vec<String> {
        let mut addresses: Vec<String> = c
            .phone_numbers
            .iter()
            .chain(&c.emails)
            .map(|a| address::normalize(&a.address, self.region))
            .filter(|a| !a.is_empty())
            .collect();
        addresses.sort();
        addresses.dedup();
        addresses
    }
}

/// The server's id for a contact; its position for the few without one,
/// which is the same in both contact responses.
fn contact_id(c: &bb_api::Contact, index: usize) -> String {
    c.id.clone().unwrap_or_else(|| format!("contact-{index}"))
}

/// Downloads every contact's photo and stores a small copy. Returns how
/// many photos changed.
async fn avatars(api: &Client, store: &Store) -> Result<usize, EngineError> {
    let contacts = api.contacts(true).await?;
    let store = store.clone();
    tokio::task::spawn_blocking(move || {
        let mut unreadable: std::collections::BTreeMap<String, usize> = Default::default();
        let photos: Vec<(String, Option<Vec<u8>>)> = contacts
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let bytes = c.avatar.as_deref().and_then(decode_base64);
                let photo = bytes.and_then(|b| match avatar::shrink(&b) {
                    Ok(small) => Some(small),
                    Err(e) => {
                        *unreadable.entry(format!("{e:?}")).or_default() += 1;
                        None
                    }
                });
                (contact_id(c, i), photo)
            })
            .collect();
        let found = photos.iter().filter(|(_, p)| p.is_some()).count();
        tracing::info!("contact photos: {found} of {} contacts", photos.len());
        if !unreadable.is_empty() {
            tracing::warn!("contact photos the app can't read: {unreadable:?}");
        }
        Ok(store.set_contact_avatars(&photos)?)
    })
    .await
    .unwrap_or_else(|e| {
        tracing::warn!("contact photos: {e}");
        Ok(0)
    })
}

/// Asks the Mac for the photo each person without a contact photo shares
/// through iMessage's Name and Photo Sharing, one at a time. Returns how
/// many photos changed.
async fn shared_photos(api: &Client, store: &Store, region: Region) -> Result<usize, EngineError> {
    let checked = store.shared_photos_checked()?;
    let everyone = store.participant_addresses()?;
    let names = crate::Names::load(store, region, everyone.iter().map(String::as_str))?;
    let now = now_ms();
    let mut seen = std::collections::HashSet::new();
    let (mut asked, mut found, mut changed) = (0, 0, 0);
    for raw in &everyone {
        let key = address::normalize(raw, region);
        if key.is_empty() || !seen.insert(key.clone()) {
            continue;
        }
        if names.contact(raw).is_some_and(|c| c.has_avatar)
            || checked
                .get(&key)
                .is_some_and(|at| now - at < SHARED_RECHECK_MS)
        {
            continue;
        }
        let card = match api.shared_card(raw).await {
            Ok(card) => card,
            // The helper is gone or refuses; try again next time.
            Err(e) if asked == 0 => return Err(e.into()),
            Err(e) => {
                tracing::warn!("shared photos: stopped after {asked}: {e}");
                break;
            }
        };
        asked += 1;
        let photo = match card.avatar.as_deref().and_then(decode_base64) {
            Some(bytes) => tokio::task::spawn_blocking(move || avatar::shrink(&bytes).ok())
                .await
                .ok()
                .flatten(),
            None => None,
        };
        found += usize::from(photo.is_some());
        if store.set_shared_photo(&key, photo.as_deref(), now)? {
            changed += 1;
        }
    }
    if asked > 0 {
        tracing::info!("shared photos: {found} of {asked} people share one");
    }
    Ok(changed)
}

/// See [`Store::fits_history`]; a message with no chat can't be placed.
pub(crate) fn fits_history(store: &Store, m: &Message) -> Result<bool, StoreError> {
    match m.chats.first() {
        Some(chat) => store.fits_history(&m.guid, &chat.guid, m.date_created.unwrap_or(0)),
        None => Ok(false),
    }
}

pub(crate) fn history_batch(chat_guid: &str, messages: Vec<Message>, done: bool) -> Batch {
    Batch {
        messages: messages
            .into_iter()
            .map(|m| (Some(chat_guid.to_owned()), m))
            .collect(),
        history_started: vec![chat_guid.to_owned()],
        history_done: if done {
            vec![chat_guid.to_owned()]
        } else {
            Vec::new()
        },
        ..Default::default()
    }
}

/// Standard base64, ignoring whitespace and a `data:` URL prefix.
fn decode_base64(s: &str) -> Option<Vec<u8>> {
    let s = s.split_once("base64,").map_or(s, |(_, rest)| rest);
    let mut out = Vec::with_capacity(s.len() * 3 / 4);
    let mut acc = 0u32;
    let mut bits = 0;
    for c in s.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a' + 26,
            b'0'..=b'9' => c - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            c if c.is_ascii_whitespace() => continue,
            _ => return None,
        };
        acc = (acc << 6) | u32::from(v);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((acc >> bits) as u8);
        }
    }
    (!out.is_empty()).then_some(out)
}

#[cfg(test)]
mod tests {
    #[test]
    fn base64() {
        assert_eq!(super::decode_base64("aGVsbG8=").unwrap(), b"hello");
        assert_eq!(
            super::decode_base64("data:image/png;base64,aGk=").unwrap(),
            b"hi"
        );
        assert_eq!(super::decode_base64("!!"), None);
    }
}
