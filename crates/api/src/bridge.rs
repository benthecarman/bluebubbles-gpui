//! Client for the optional `FindMyBridge` HTTP sidecar running alongside
//! `FindMyLogger` on macOS 14+ (where BlueBubbles Server's Find My endpoints
//! don't return live friend locations).

use crate::ApiError;
use reqwest::header::{AUTHORIZATION, HeaderValue};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use url::Url;

/// Connection settings for a `FindMyBridge` sidecar (e.g.
/// `https://mac-mini.tail56f8c.ts.net/findmy`).
#[derive(Debug, Clone)]
pub struct FindMyBridgeConfig {
    pub url: Url,
    pub token: String,
    pub accept_invalid_certs: bool,
}

impl FindMyBridgeConfig {
    pub fn new(url: Url, token: impl Into<String>) -> Self {
        Self {
            url,
            token: token.into(),
            accept_invalid_certs: false,
        }
    }
}

/// One person's latest sighting returned by `GET /people` or `POST /refresh`.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct BridgePerson {
    pub name: String,
    /// Raw street/city location from Find My (e.g. `"Main St, Austin"`).
    pub location: Option<String>,
    /// Optional custom label from `place_labels` (e.g. `"Home"` or `"Work"`).
    pub label: Option<String>,
    /// Preferred display string (`label` when set, otherwise `location`).
    pub display_location: Option<String>,
    /// Relative age reported by Find My (e.g. `"Now"`, `"4 minutes ago"`).
    pub age_text: Option<String>,
    pub located_at: Option<String>,
    pub logged_at: Option<String>,
    pub located_at_ms: Option<i64>,
    pub logged_at_ms: Option<i64>,
    pub no_location: bool,
    pub lost: bool,
    pub has_screenshot: bool,
    pub screenshot_at_ms: Option<i64>,
}

impl BridgePerson {
    /// Human-readable place to display (custom label first, then raw location).
    pub fn place(&self) -> Option<&str> {
        self.display_location
            .as_deref()
            .or(self.label.as_deref())
            .or(self.location.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())
    }

    /// Raw street/city address for opening in Maps (avoids searching bare
    /// generic labels like `"Home"` or `"Work"`, which Google Maps resolves to
    /// the viewer's own saved address).
    pub fn maps_query(&self) -> Option<&str> {
        let q = self
            .location
            .as_deref()
            .or(self.display_location.as_deref())
            .map(str::trim)
            .filter(|s| !s.is_empty())?;
        if matches!(
            q.to_ascii_lowercase().as_str(),
            "home" | "work" | "school" | "gym"
        ) {
            return None;
        }
        Some(q)
    }

    /// Whether Find My reported a fresh live fix on the latest poll.
    pub fn is_live(&self) -> bool {
        !self.lost
            && !self.no_location
            && self.age_text.as_deref().is_some_and(|a| {
                matches!(
                    a.trim().to_ascii_lowercase().as_str(),
                    "now" | "just now" | "live"
                )
            })
    }

    /// Best Unix-ms timestamp for when this location was observed.
    pub fn effective_timestamp_ms(&self) -> Option<i64> {
        self.located_at_ms.or(self.logged_at_ms)
    }
}

#[derive(Debug, Deserialize)]
struct PeopleEnvelope {
    #[serde(default)]
    people: Vec<BridgePerson>,
}

/// Async client for `FindMyBridge`. Cheap to clone.
#[derive(Clone)]
pub struct FindMyBridgeClient {
    http: reqwest::Client,
    base: Url,
    auth: HeaderValue,
}

impl FindMyBridgeClient {
    pub fn new(config: &FindMyBridgeConfig) -> Result<Self, ApiError> {
        let mut base = config.url.clone();
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        let token = config.token.trim();
        let auth = HeaderValue::from_str(&format!("Bearer {token}"))
            .map_err(|_| ApiError::BadUrl("invalid bridge token".into()))?;
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(10))
            .danger_accept_invalid_certs(config.accept_invalid_certs)
            .build()
            .map_err(ApiError::from_reqwest)?;
        Ok(Self { http, base, auth })
    }

    fn endpoint(&self, path: &str) -> Result<Url, ApiError> {
        self.base
            .join(path.trim_start_matches('/'))
            .map_err(|e| ApiError::BadUrl(e.to_string()))
    }

    /// Reads cached latest sightings from `GET /people`.
    pub async fn people(&self) -> Result<Vec<BridgePerson>, ApiError> {
        let url = self.endpoint("people")?;
        let resp = self
            .http
            .get(url)
            .header(AUTHORIZATION, self.auth.clone())
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(ApiError::from_reqwest)?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ApiError::Unauthorized);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ApiError::NotFound);
        }
        if !status.is_success() {
            return Err(ApiError::Server {
                status: status.as_u16(),
                message: format!("bridge returned HTTP {}", status.as_u16()),
            });
        }
        let env: PeopleEnvelope = resp.json().await.map_err(ApiError::from_reqwest)?;
        Ok(env.people)
    }

    /// Triggers an on-demand FindMyLogger poll via `POST /refresh`.
    pub async fn refresh(&self) -> Result<Vec<BridgePerson>, ApiError> {
        let url = self.endpoint("refresh")?;
        let resp = self
            .http
            .post(url)
            .header(AUTHORIZATION, self.auth.clone())
            .timeout(Duration::from_secs(60))
            .send()
            .await
            .map_err(ApiError::from_reqwest)?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ApiError::Unauthorized);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ApiError::NotFound);
        }
        if !status.is_success() {
            return Err(ApiError::Server {
                status: status.as_u16(),
                message: format!("bridge refresh returned HTTP {}", status.as_u16()),
            });
        }
        let env: PeopleEnvelope = resp.json().await.map_err(ApiError::from_reqwest)?;
        Ok(env.people)
    }

    /// Fetches the latest Find My map screenshot bytes for `name`.
    pub async fn screenshot(&self, name: &str) -> Result<Vec<u8>, ApiError> {
        let mut url = self.endpoint("screenshot")?;
        url.query_pairs_mut().append_pair("name", name);
        let resp = self
            .http
            .get(url)
            .header(AUTHORIZATION, self.auth.clone())
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(ApiError::from_reqwest)?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED {
            return Err(ApiError::Unauthorized);
        }
        if status == reqwest::StatusCode::NOT_FOUND {
            return Err(ApiError::NotFound);
        }
        if !status.is_success() {
            return Err(ApiError::Server {
                status: status.as_u16(),
                message: format!("screenshot returned HTTP {}", status.as_u16()),
            });
        }
        Ok(resp.bytes().await.map_err(ApiError::from_reqwest)?.to_vec())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preserves_subpath_prefix_when_joining_endpoints() {
        let cfg = FindMyBridgeConfig::new(
            Url::parse("https://mac-mini.tail56f8c.ts.net/findmy").unwrap(),
            "test-token",
        );
        let client = FindMyBridgeClient::new(&cfg).unwrap();
        assert_eq!(
            client.endpoint("people").unwrap().as_str(),
            "https://mac-mini.tail56f8c.ts.net/findmy/people"
        );
        assert_eq!(
            client.endpoint("screenshot").unwrap().as_str(),
            "https://mac-mini.tail56f8c.ts.net/findmy/screenshot"
        );
    }

    #[test]
    fn prefers_custom_label_for_display_and_raw_location_for_maps() {
        let p = BridgePerson {
            name: "Jane Doe".into(),
            location: Some("123 Main St, Austin".into()),
            label: Some("Home".into()),
            display_location: Some("Home".into()),
            age_text: Some("Now".into()),
            ..Default::default()
        };
        assert_eq!(p.place(), Some("Home"));
        assert_eq!(p.maps_query(), Some("123 Main St, Austin"));
        assert!(p.is_live());

        let generic_only = BridgePerson {
            name: "Jane Doe".into(),
            location: Some("Home".into()),
            display_location: Some("Home".into()),
            ..Default::default()
        };
        assert_eq!(generic_only.maps_query(), None);
    }
}
