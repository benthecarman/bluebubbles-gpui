//! Find My friends & devices state, merge rules, and shared location pin
//! (`.loc.vcf`) parsing.

use crate::address::{self, Region};
use bb_api::{BridgePerson, FindMyDevice, FindMyFriend};

/// Cached Find My locations for the current server session.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct FindMyState {
    pub friends: Vec<FindMyFriend>,
    /// `None` when the server hasn't returned device locations (e.g. macOS
    /// Sequoia+, where Apple encrypted the local Find My cache files).
    pub devices: Option<Vec<FindMyDevice>>,
    pub friends_loaded: bool,
    pub devices_loaded: bool,
    pub refreshing_friends: bool,
    pub refreshing_devices: bool,
    pub friends_error: Option<String>,
    pub devices_error: Option<String>,
    /// Optional `FindMyBridge` sidecar (reads `FindMyLogger` on macOS 14+).
    pub bridge_configured: bool,
    pub bridge_people: Vec<BridgePerson>,
    pub bridge_loaded: bool,
    pub refreshing_bridge: bool,
    pub bridge_error: Option<String>,
}

impl FindMyState {
    /// Looks up a person's shared Find My location by phone number or email.
    pub fn friend_for(&self, addr: &str, region: Region) -> Option<&FindMyFriend> {
        let key = friend_key(addr, region)?;
        self.friends
            .iter()
            .find(|f| f.address().and_then(|a| friend_key(a, region)).as_deref() == Some(&key))
    }

    /// Looks up a person from the optional `FindMyBridge` sidecar by their
    /// display name (exact match on full name, else unambiguous first-name
    /// match).
    pub fn bridge_person_for_name(&self, full_name: &str, short_name: &str) -> Option<&BridgePerson> {
        let full = normalize_name(full_name);
        if !full.is_empty()
            && let Some(p) = self
                .bridge_people
                .iter()
                .find(|p| normalize_name(&p.name) == full)
        {
            return Some(p);
        }
        let short = normalize_name(short_name);
        if short.is_empty() {
            return None;
        }
        let matches: Vec<&BridgePerson> = self
            .bridge_people
            .iter()
            .filter(|p| {
                let norm = normalize_name(&p.name);
                norm == short || norm.split_whitespace().next() == Some(short.as_str())
            })
            .collect();
        (matches.len() == 1).then(|| matches[0])
    }

    /// Merges one friend location update using the same precedence as
    /// BlueBubbles Server's `FindMyFriendsCache`: live/shallow beats legacy,
    /// valid coordinates aren't overwritten with `(0, 0)`, and older updates
    /// don't clobber newer ones. Returns whether the state changed.
    pub fn merge_friend(&mut self, incoming: FindMyFriend, region: Region) -> bool {
        let Some(key) = incoming.address().and_then(|a| friend_key(a, region)) else {
            return false;
        };
        let existing_ix = self
            .friends
            .iter()
            .position(|f| f.address().and_then(|a| friend_key(a, region)).as_deref() == Some(&key));
        let Some(ix) = existing_ix else {
            self.friends.push(incoming);
            self.sort_friends();
            return true;
        };
        let current = &self.friends[ix];
        let cur_rank = status_rank(current.status.as_deref());
        let new_rank = status_rank(incoming.status.as_deref());
        if new_rank < cur_rank {
            return false;
        }
        if current.lat_lng().is_some() && incoming.lat_lng().is_none() && new_rank == cur_rank {
            return false;
        }
        let cur_ts = current.last_updated.unwrap_or(0);
        let new_ts = incoming.last_updated.unwrap_or(0);
        if new_rank == cur_rank && new_ts > 0 && cur_ts > 0 && new_ts < cur_ts {
            return false;
        }
        if *current == incoming {
            return false;
        }
        self.friends[ix] = incoming;
        self.sort_friends();
        true
    }

    /// Merges a batch of friend locations. Returns whether anything changed.
    pub fn merge_friends(&mut self, friends: Vec<FindMyFriend>, region: Region) -> bool {
        let mut changed = false;
        for f in friends {
            if self.merge_friend(f, region) {
                changed = true;
            }
        }
        changed
    }

    fn sort_friends(&mut self) {
        self.friends.sort_by(|a, b| {
            let a_loc = a.lat_lng().is_some();
            let b_loc = b.lat_lng().is_some();
            b_loc
                .cmp(&a_loc)
                .then_with(|| status_rank(b.status.as_deref()).cmp(&status_rank(a.status.as_deref())))
                .then_with(|| b.last_updated.unwrap_or(0).cmp(&a.last_updated.unwrap_or(0)))
                .then_with(|| a.address().cmp(&b.address()))
        });
    }
}

fn friend_key(addr: &str, region: Region) -> Option<String> {
    let norm = address::normalize(addr, region);
    if !norm.is_empty() {
        return Some(norm);
    }
    let trimmed = addr.trim().to_ascii_lowercase();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn status_rank(status: Option<&str>) -> u8 {
    match status.map(|s| s.to_ascii_lowercase()).as_deref() {
        Some("live") => 3,
        Some("shallow") => 2,
        Some("legacy") => 1,
        _ => 0,
    }
}

fn normalize_name(s: &str) -> String {
    s.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

/// A URL that opens `(lat, lng)` in Maps in the default browser.
pub fn maps_url(lat: f64, lng: f64) -> String {
    format!("https://maps.google.com/?q={lat:.6},{lng:.6}")
}

/// A URL that searches for a street or city address in Maps.
pub fn maps_search_url(query: &str) -> String {
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    format!("https://maps.google.com/?q={encoded}")
}

/// A location pin shared in a message via an Apple `.loc.vcf` vCard attachment.
#[derive(Debug, Clone, PartialEq)]
pub struct LocationPin {
    pub name: Option<String>,
    pub lat: f64,
    pub lng: f64,
}

impl LocationPin {
    pub fn maps_url(&self) -> String {
        maps_url(self.lat, self.lng)
    }
}

/// Parses an Apple `.loc.vcf` vCard (`text/x-vlocation`) into a [`LocationPin`].
pub fn parse_vlocation(content: &str) -> Option<LocationPin> {
    // Unfold RFC 6350 folded lines (CRLF/LF followed by space or tab).
    let mut unfolded = String::with_capacity(content.len());
    for line in content.lines() {
        let line = line.trim_end_matches('\r');
        if let Some(rest) = line.strip_prefix(' ').or_else(|| line.strip_prefix('\t')) {
            unfolded.push_str(rest);
        } else {
            if !unfolded.is_empty() {
                unfolded.push('\n');
            }
            unfolded.push_str(line);
        }
    }

    let mut name: Option<String> = None;
    let mut coords: Option<(f64, f64)> = None;

    for line in unfolded.lines() {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let prop = key
            .split(';')
            .next()
            .unwrap_or("")
            .rsplit('.')
            .next()
            .unwrap_or("")
            .to_ascii_uppercase();
        let value = value.trim();
        if value.is_empty() {
            continue;
        }
        match prop.as_str() {
            "FN" if name.is_none() => {
                let cleaned = value.replace("\\,", ",").replace("\\;", ";");
                let cleaned = cleaned.trim();
                if !cleaned.is_empty() {
                    name = Some(cleaned.to_owned());
                }
            }
            "GEO" if coords.is_none() => {
                let rest = value.strip_prefix("geo:").unwrap_or(value);
                let sep = if rest.contains(';') { ';' } else { ',' };
                if let Some((a, b)) = rest.split_once(sep)
                    && let (Ok(lat), Ok(lng)) = (a.trim().parse::<f64>(), b.trim().parse::<f64>())
                    && lat.is_finite()
                    && lng.is_finite()
                {
                    coords = Some((lat, lng));
                }
            }
            "URL" if coords.is_none() => {
                // Apple Maps URLs look like:
                // https://maps.apple.com/?ll=37.331820,-122.031180&q=...
                let unescaped = value.replace("\\:", ":").replace("\\,", ",");
                if let Ok(url) = url::Url::parse(&unescaped) {
                    for (k, v) in url.query_pairs() {
                        if (k == "ll" || k == "sll")
                            && let Some((a, b)) = v.split_once(',')
                            && let (Ok(lat), Ok(lng)) =
                                (a.trim().parse::<f64>(), b.trim().parse::<f64>())
                            && lat.is_finite()
                            && lng.is_finite()
                        {
                            coords = Some((lat, lng));
                            break;
                        }
                    }
                }
            }
            _ => {}
        }
    }

    let (lat, lng) = coords?;
    if lat == 0.0 && lng == 0.0 {
        return None;
    }
    Some(LocationPin { name, lat, lng })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn friend(handle: &str, coords: Vec<f64>, status: &str, updated: i64) -> FindMyFriend {
        FindMyFriend {
            handle: Some(handle.into()),
            coordinates: coords,
            short_address: Some("Austin, TX".into()),
            status: Some(status.into()),
            last_updated: Some(updated),
            ..Default::default()
        }
    }

    #[test]
    fn merge_respects_status_coords_and_timestamps() {
        let region = Region::new("US");
        let mut state = FindMyState::default();

        // Initial legacy location.
        assert!(state.merge_friend(friend("+15551234567", vec![30.26, -97.74], "legacy", 1000), region));
        assert_eq!(state.friends.len(), 1);

        // Live beats legacy even with normalized phone variants.
        assert!(state.merge_friend(friend("(555) 123-4567", vec![30.27, -97.75], "live", 2000), region));
        assert_eq!(state.friends.len(), 1);
        assert!(state.friend_for("+15551234567", region).unwrap().is_live());

        // Legacy cannot overwrite live.
        assert!(!state.merge_friend(friend("+15551234567", vec![30.0, -97.0], "legacy", 5000), region));
        assert!(state.friend_for("+15551234567", region).unwrap().is_live());

        // (0, 0) cannot overwrite valid coordinates at the same status.
        assert!(!state.merge_friend(friend("+15551234567", vec![0.0, 0.0], "live", 6000), region));
        assert_eq!(
            state.friend_for("+15551234567", region).unwrap().lat_lng(),
            Some((30.27, -97.75))
        );

        // Older timestamp cannot overwrite newer.
        assert!(!state.merge_friend(friend("+15551234567", vec![30.99, -97.99], "live", 1500), region));
        assert_eq!(
            state.friend_for("+15551234567", region).unwrap().lat_lng(),
            Some((30.27, -97.75))
        );
    }

    #[test]
    fn parses_apple_loc_vcf() {
        let vcf = "\
BEGIN:VCARD\r\n\
VERSION:3.0\r\n\
FN:Apple Park\r\n\
item1.URL;type=pref:https://maps.apple.com/?ll=37.334606\\,-122.009102&q=Apple%20Park\r\n\
END:VCARD\r\n";
        let pin = parse_vlocation(vcf).unwrap();
        assert_eq!(pin.name.as_deref(), Some("Apple Park"));
        assert!((pin.lat - 37.334606).abs() < 1e-6);
        assert!((pin.lng + 122.009102).abs() < 1e-6);

        let geo = "BEGIN:VCARD\nFN:Coffee Shop\nGEO:30.2672;-97.7431\nEND:VCARD";
        let pin2 = parse_vlocation(geo).unwrap();
        assert_eq!(pin2.name.as_deref(), Some("Coffee Shop"));
        assert!((pin2.lat - 30.2672).abs() < 1e-6);
    }

    #[test]
    fn matches_bridge_people_by_full_or_unique_first_name() {
        let state = FindMyState {
            bridge_configured: true,
            bridge_people: vec![
                BridgePerson {
                    name: "Jane Doe".into(),
                    location: Some("123 Main St, Austin".into()),
                    ..Default::default()
                },
                BridgePerson {
                    name: "Alex Smith".into(),
                    location: Some("Downtown".into()),
                    ..Default::default()
                },
                BridgePerson {
                    name: "Alex Jones".into(),
                    location: Some("Airport".into()),
                    ..Default::default()
                },
            ],
            ..Default::default()
        };
        assert_eq!(
            state
                .bridge_person_for_name("jane  doe", "Jane")
                .unwrap()
                .name,
            "Jane Doe"
        );
        // Unambiguous first name matches.
        assert_eq!(
            state
                .bridge_person_for_name("Jane Roe", "Jane")
                .unwrap()
                .name,
            "Jane Doe"
        );
        // Ambiguous first name does not guess.
        assert!(state.bridge_person_for_name("Alex Lee", "Alex").is_none());
        assert_eq!(
            maps_search_url("123 Main St, Austin"),
            "https://maps.google.com/?q=123+Main+St%2C+Austin"
        );
    }
}
