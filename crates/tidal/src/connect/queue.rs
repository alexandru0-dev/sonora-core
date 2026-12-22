//! Queue window and cloud queue HTTP client for TIDAL Connect.
//!
//! Mirrors tidal-connect-ng's `QueueItem`, `QueueWindow`, and `QueueWindowLoader`.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::{Context as _, Result, bail};
use music::connect::{QueuedTrack, Repeat};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};

pub(super) const MAX_WINDOW_SIZE: usize = 50;
const PREFETCH_THRESHOLD: usize = 5;
const IMAGE_SIZES: [&str; 3] = ["low", "medium", "high"];

static NEXT_WINDOW_ID: AtomicU32 = AtomicU32::new(1);

/// Navigation outcome from moving within a [`QueueWindow`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum NavReport {
    Ok,
    /// Move succeeded, but the remaining window ahead/behind dropped below `PREFETCH_THRESHOLD`.
    OkPrefetch,
    Begin,
    End,
    Exhausted,
    NotLoaded,
}

/// Image metadata carried inside a TIDAL Connect `mediaInfo` object.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct QueueImage {
    pub url: String,
    pub width: i64,
    pub height: i64,
}

/// One track occurrence in a TIDAL Connect queue window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct QueueItem {
    pub item_id: String,
    pub media_id: String,
    pub src_url: String,
    pub media_type: i64,
    pub title: String,
    pub artists: Vec<String>,
    pub album_title: String,
    pub duration_ms: u64,
    pub images: BTreeMap<String, QueueImage>,
    /// Raw JSON string from `mediaInfo.customData`, when supplied by a casting app.
    pub custom_data: Option<String>,
    /// One-shot "active" (manually queued) item that is removed once played.
    pub active: bool,
}

impl QueueItem {
    /// Parses a local/WebSocket `mediaInfo` JSON object.
    pub(super) fn from_local(value: &Value) -> Self {
        let meta = &value["metadata"];
        let mut images = BTreeMap::new();
        for size in IMAGE_SIZES {
            let img = &meta["images"][size];
            if let Some(url) = img["url"].as_str().filter(|s| !s.is_empty()) {
                images.insert(
                    size.to_owned(),
                    QueueImage {
                        url: url.to_owned(),
                        width: img["width"].as_i64().unwrap_or(0),
                        height: img["height"].as_i64().unwrap_or(0),
                    },
                );
            }
        }
        Self {
            item_id: str_field(value, "itemId"),
            media_id: str_field(value, "mediaId"),
            src_url: str_field(value, "srcUrl"),
            media_type: value["mediaType"].as_i64().unwrap_or(0),
            title: str_field(meta, "title"),
            artists: str_array(&meta["artists"]),
            album_title: str_field(meta, "albumTitle"),
            duration_ms: meta["duration"].as_u64().unwrap_or(0),
            images,
            custom_data: value["customData"]
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned),
            active: false,
        }
    }

    /// Parses an item from the cloud queue `/window` response.
    pub(super) fn from_cloud(value: &Value) -> Self {
        let info = &value["display_info"];
        let mut images = BTreeMap::new();
        for size in IMAGE_SIZES {
            let img = &info["images"][size];
            if let Some(url) = img["url"].as_str().filter(|s| !s.is_empty()) {
                images.insert(
                    size.to_owned(),
                    QueueImage {
                        url: url.to_owned(),
                        width: img["width"].as_i64().unwrap_or(0),
                        height: img["height"].as_i64().unwrap_or(0),
                    },
                );
            }
        }
        let media_type = match value["type"].as_str() {
            Some("video") => 1,
            _ => 0,
        };
        let active = value["properties"]["active"]
            .as_str()
            .is_some_and(|v| v == "true")
            || value["properties"]["active"].as_bool().unwrap_or(false);
        Self {
            item_id: str_field(value, "id"),
            media_id: str_field(value, "media_id"),
            src_url: str_field(value, "src_url"),
            media_type,
            title: str_field(info, "title"),
            artists: str_array(&info["artists"]),
            album_title: str_field(info, "album_title"),
            duration_ms: info["duration_ms"].as_u64().unwrap_or(0),
            images,
            custom_data: None,
            active,
        }
    }

    /// Serializes this item into the `mediaInfo` format expected by `notifyMediaChanged`.
    /// When `audio_quality` is known (e.g. `"HI_RES_LOSSLESS"`, `"LOSSLESS"`, `"HIGH"`, `"LOW"`),
    /// it is encoded in `customData` so casting TIDAL apps display the active quality badge.
    pub(super) fn to_media_info(&self, audio_quality: Option<&str>) -> Value {
        let mut info = serde_json::Map::new();
        if !self.item_id.is_empty() {
            info.insert("itemId".to_owned(), json!(self.item_id));
        }
        if !self.media_id.is_empty() {
            info.insert("mediaId".to_owned(), json!(self.media_id));
        }
        if !self.src_url.is_empty() {
            info.insert("srcUrl".to_owned(), json!(self.src_url));
        }
        info.insert("mediaType".to_owned(), json!(self.media_type));
        if let Some(quality) = audio_quality {
            let custom = json!({
                "audioMode": "STEREO",
                "audioQuality": quality,
            })
            .to_string();
            info.insert("customData".to_owned(), json!(custom));
        } else if let Some(custom) = self.custom_data.as_deref() {
            info.insert("customData".to_owned(), json!(custom));
        }

        let mut meta = serde_json::Map::new();
        meta.insert("title".to_owned(), json!(self.title));
        if !self.artists.is_empty() {
            meta.insert("artists".to_owned(), json!(self.artists));
        }
        if !self.album_title.is_empty() {
            meta.insert("albumTitle".to_owned(), json!(self.album_title));
        }
        if self.duration_ms != 0 {
            meta.insert("duration".to_owned(), json!(self.duration_ms));
        }
        if !self.images.is_empty() {
            let mut imgs = serde_json::Map::new();
            for (size, image) in &self.images {
                let mut img = serde_json::Map::new();
                img.insert("url".to_owned(), json!(image.url));
                if image.width != 0 {
                    img.insert("width".to_owned(), json!(image.width));
                }
                if image.height != 0 {
                    img.insert("height".to_owned(), json!(image.height));
                }
                imgs.insert(size.clone(), Value::Object(img));
            }
            meta.insert("images".to_owned(), Value::Object(imgs));
        }
        info.insert("metadata".to_owned(), Value::Object(meta));
        Value::Object(info)
    }

    /// Converts this TIDAL Connect item into a Sonora [`QueuedTrack`], preserving `item_id` as
    /// the stable UID.
    pub(super) fn to_queued_track(&self) -> QueuedTrack {
        QueuedTrack {
            id: self.media_id.clone(),
            uid: self.item_id.clone(),
            queued: self.active,
            suggested: false,
            added_by: None,
            recommended: false,
        }
    }
}

/// Sliding window over a TIDAL Connect queue (either cloud-backed or local to the casting app).
#[derive(Clone, Debug)]
pub(super) struct QueueWindow {
    pub id: u32,
    pub queue_id: String,
    pub repeat: Repeat,
    pub shuffled: bool,
    pub max_before: usize,
    pub max_after: usize,
    pub current: QueueItem,
    pub items: Vec<QueueItem>,
    pub before_size: usize,
    pub after_size: usize,
    pub has_begin: bool,
    pub has_end: bool,
    pub loaded: bool,
}

impl QueueWindow {
    pub(super) fn new(
        queue_id: String,
        repeat: Repeat,
        shuffled: bool,
        max_before: usize,
        max_after: usize,
        current: QueueItem,
    ) -> Self {
        Self {
            id: NEXT_WINDOW_ID.fetch_add(1, Ordering::Relaxed),
            queue_id,
            repeat,
            shuffled,
            max_before: max_before.min(MAX_WINDOW_SIZE),
            max_after: max_after.min(MAX_WINDOW_SIZE),
            current,
            items: Vec::new(),
            before_size: 0,
            after_size: 0,
            has_begin: false,
            has_end: false,
            loaded: false,
        }
    }

    /// Creates a fresh unloaded window with the same queue settings, centered on `current`.
    pub(super) fn next_window(&self, current: QueueItem) -> Self {
        Self::new(
            self.queue_id.clone(),
            self.repeat,
            self.shuffled,
            self.max_before,
            self.max_after,
            current,
        )
    }

    /// Populates the window items returned by the cloud queue or `respondQueueItems`.
    pub(super) fn store_items(
        &mut self,
        items: Vec<QueueItem>,
        has_begin: bool,
        has_end: bool,
    ) -> bool {
        let idx = items
            .iter()
            .position(|it| it.item_id == self.current.item_id)
            .or_else(|| {
                (!self.current.media_id.is_empty())
                    .then(|| {
                        items
                            .iter()
                            .position(|it| it.media_id == self.current.media_id)
                    })
                    .flatten()
            });
        let Some(mut idx) = idx else {
            return false;
        };
        if self.repeat == Repeat::One && !items.is_empty() {
            idx = (idx + items.len() / 2).min(items.len() - 1);
        }
        self.before_size = idx;
        self.after_size = items.len().saturating_sub(idx + 1);
        self.current = items[idx].clone();
        self.items = items;
        self.has_begin = has_begin;
        self.has_end = has_end;
        self.loaded = true;
        true
    }

    /// Moves to the previous item in the window.
    pub(super) fn previous(&mut self) -> (Option<QueueItem>, NavReport) {
        if !self.loaded {
            return (None, NavReport::NotLoaded);
        }
        if self.before_size == 0 {
            let report = match self.has_begin {
                true => NavReport::Begin,
                false => NavReport::Exhausted,
            };
            return (None, report);
        }
        self.before_size -= 1;
        self.after_size += 1;
        self.current = self.items[self.before_size].clone();
        let report = if self.before_size < PREFETCH_THRESHOLD && !self.has_begin {
            NavReport::OkPrefetch
        } else {
            NavReport::Ok
        };
        (Some(self.current.clone()), report)
    }

    /// Moves to the next item in the window, returning whether an active item was consumed and
    /// needs deletion from the cloud queue.
    pub(super) fn next(&mut self) -> (Option<QueueItem>, NavReport, bool) {
        if !self.loaded {
            return (None, NavReport::NotLoaded, false);
        }
        let drop_current = self.current.active
            && self.repeat != Repeat::One
            && self.before_size < self.items.len();
        if drop_current {
            self.items.remove(self.before_size);
        }
        if self.after_size == 0 {
            let report = match self.has_end {
                true => NavReport::End,
                false => NavReport::Exhausted,
            };
            return (None, report, drop_current);
        }
        if !drop_current {
            self.before_size += 1;
        }
        self.after_size -= 1;
        self.current = self.items[self.before_size].clone();
        let report = if self.after_size < PREFETCH_THRESHOLD && !self.has_end {
            NavReport::OkPrefetch
        } else {
            NavReport::Ok
        };
        (Some(self.current.clone()), report, drop_current)
    }

    /// Jumps to `item_id` within the loaded window, returning whether any skipped active items
    /// need deletion from the cloud queue.
    pub(super) fn select(&mut self, item_id: &str) -> (Option<QueueItem>, NavReport, bool) {
        if !self.loaded {
            return (None, NavReport::NotLoaded, false);
        }
        let Some(idx) = self.items.iter().position(|it| it.item_id == item_id) else {
            return (None, NavReport::Exhausted, false);
        };
        self.before_size = idx;
        self.after_size = self.items.len().saturating_sub(idx + 1);
        self.current = self.items[idx].clone();
        let mut removed = false;
        for i in (0..idx).rev() {
            if self.items[i].active {
                self.items.remove(i);
                self.before_size -= 1;
                removed = true;
            }
        }
        let prefetch = (self.after_size < PREFETCH_THRESHOLD && !self.has_end)
            || (self.before_size < PREFETCH_THRESHOLD && !self.has_begin);
        let report = match prefetch {
            true => NavReport::OkPrefetch,
            false => NavReport::Ok,
        };
        (Some(self.current.clone()), report, removed)
    }

    /// Syncs the window cursor to a track played locally in Sonora (matched by UID first, then
    /// by media id). Returns `true` if the cursor moved and whether a prefetch is needed.
    pub(super) fn sync_to(&mut self, uid: &str, media_id: &str) -> (bool, bool, bool) {
        if !self.loaded {
            return (false, false, false);
        }
        if (!uid.is_empty() && self.current.item_id == uid)
            || (uid.is_empty() && self.current.media_id == media_id)
        {
            return (false, false, false);
        }
        let found = if !uid.is_empty() {
            self.items.iter().position(|it| it.item_id == uid)
        } else {
            None
        }
        .or_else(|| {
            // Prefer the immediately following item when advancing naturally.
            let next_idx = self.before_size + 1;
            if next_idx < self.items.len() && self.items[next_idx].media_id == media_id {
                Some(next_idx)
            } else {
                self.items.iter().position(|it| it.media_id == media_id)
            }
        });
        let Some(idx) = found else {
            return (false, false, false);
        };
        let target_item_id = self.items[idx].item_id.clone();
        let (_, report, deleted) = self.select(&target_item_id);
        (true, report == NavReport::OkPrefetch, deleted)
    }

    /// Splits the loaded window into `(previous, current, upcoming)` for Sonora's queue.
    pub(super) fn to_queued_tracks(&self) -> (Vec<QueuedTrack>, QueuedTrack, Vec<QueuedTrack>) {
        if !self.loaded || self.items.is_empty() {
            return (Vec::new(), self.current.to_queued_track(), Vec::new());
        }
        let previous = self.items[..self.before_size]
            .iter()
            .filter(|it| !it.media_id.is_empty())
            .map(QueueItem::to_queued_track)
            .collect();
        let upcoming = self.items[(self.before_size + 1).min(self.items.len())..]
            .iter()
            .filter(|it| !it.media_id.is_empty())
            .map(QueueItem::to_queued_track)
            .collect();
        (previous, self.current.to_queued_track(), upcoming)
    }

    /// Serializes `queueInfo` for `notifyQueueChanged` and `notifyQueueItemsChanged`.
    pub(super) fn to_queue_info(&self) -> Value {
        json!({
            "queueId": self.queue_id,
            "repeatMode": repeat_to_wire(self.repeat),
            "shuffled": self.shuffled,
            "maxBeforeSize": self.max_before,
            "maxAfterSize": self.max_after,
        })
    }
}

/// Cloud queue server credentials and endpoint from `loadCloudQueue` / `updateServerInfo`.
#[derive(Clone, Debug, Default)]
pub(super) struct QueueServerInfo {
    pub server_url: String,
    pub header_auth: String,
    pub oauth_access_token: String,
    pub http_header_fields: Vec<String>,
}

impl QueueServerInfo {
    pub(super) fn from_json(value: &Value) -> Self {
        let auth = &value["authInfo"];
        let oauth = &auth["oauthServerInfo"];
        let params = &oauth["authInfo"]["oauthParameters"];
        Self {
            server_url: str_field(value, "serverUrl"),
            header_auth: str_field(auth, "headerAuth"),
            oauth_access_token: str_field(params, "accessToken"),
            http_header_fields: str_array(&value["httpHeaderFields"]),
        }
    }

    fn headers(&self, json_body: bool) -> HeaderMap {
        let mut map = HeaderMap::new();
        if !self.header_auth.is_empty() {
            if let Ok(val) = HeaderValue::from_str(&self.header_auth) {
                map.insert(AUTHORIZATION, val);
            }
        } else if !self.oauth_access_token.is_empty()
            && let Ok(val) = HeaderValue::from_str(&format!("Bearer {}", self.oauth_access_token))
        {
            map.insert(AUTHORIZATION, val);
        }
        for field in &self.http_header_fields {
            if let Some((name, value)) = field.split_once(':')
                && let (Ok(name), Ok(value)) = (
                    HeaderName::from_bytes(name.trim().as_bytes()),
                    HeaderValue::from_str(value.trim()),
                )
            {
                map.insert(name, value);
            }
        }
        if json_body {
            map.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        }
        map
    }
}

/// Outcome of a cloud queue HTTP call.
pub(super) enum CloudError {
    /// HTTP 401: the casting app should send `updateServerInfo` with fresh tokens.
    RefreshToken { status: u16, body: String },
    /// Fatal error (400/404/500/parse/network).
    Fatal { status: u16, body: String },
}

/// Fetches a window of items from TIDAL's cloud queue server.
pub(super) async fn fetch_cloud_window(
    http: &reqwest::Client,
    server: &QueueServerInfo,
    window: &QueueWindow,
) -> std::result::Result<(Vec<QueueItem>, bool, bool), CloudError> {
    let url = format!(
        "{}/{}/window",
        server.server_url.trim_end_matches('/'),
        window.queue_id
    );
    let response = http
        .get(&url)
        .query(&[
            ("itemid", window.current.item_id.as_str()),
            ("beforesize", &window.max_before.to_string()),
            ("aftersize", &window.max_after.to_string()),
        ])
        .headers(server.headers(false))
        .send()
        .await
        .map_err(|error| CloudError::Fatal {
            status: 0,
            body: error.to_string(),
        })?;

    let status = response.status().as_u16();
    let body = response.text().await.unwrap_or_default();
    if status == 401 {
        return Err(CloudError::RefreshToken { status, body });
    }
    if status != 200 && status != 204 {
        return Err(CloudError::Fatal { status, body });
    }
    parse_cloud_window(&body).map_err(|error| CloudError::Fatal {
        status,
        body: error.to_string(),
    })
}

/// Updates repeat mode on TIDAL's cloud queue server.
pub(super) async fn put_cloud_repeat(
    http: &reqwest::Client,
    server: &QueueServerInfo,
    queue_id: &str,
    repeat: Repeat,
) -> std::result::Result<(), CloudError> {
    let url = format!(
        "{}/{queue_id}/repeatmode",
        server.server_url.trim_end_matches('/')
    );
    let mode = match repeat {
        Repeat::One => "one",
        Repeat::All => "all",
        Repeat::Off => "off",
    };
    let response = http
        .put(&url)
        .headers(server.headers(true))
        .json(&json!({ "repeat_mode": mode }))
        .send()
        .await
        .map_err(|error| CloudError::Fatal {
            status: 0,
            body: error.to_string(),
        })?;
    check_empty_status(response).await
}

/// Updates shuffle mode on TIDAL's cloud queue server.
pub(super) async fn put_cloud_shuffle(
    http: &reqwest::Client,
    server: &QueueServerInfo,
    queue_id: &str,
    shuffle: bool,
) -> std::result::Result<(), CloudError> {
    let url = format!(
        "{}/{queue_id}/shuffle",
        server.server_url.trim_end_matches('/')
    );
    let response = http
        .put(&url)
        .headers(server.headers(true))
        .json(&json!({ "shuffle": shuffle }))
        .send()
        .await
        .map_err(|error| CloudError::Fatal {
            status: 0,
            body: error.to_string(),
        })?;
    check_empty_status(response).await
}

/// Removes consumed one-shot ("active") items before `item_id` on TIDAL's cloud queue server.
pub(super) async fn delete_cloud_active_before(
    http: &reqwest::Client,
    server: &QueueServerInfo,
    queue_id: &str,
    item_id: &str,
) -> bool {
    let url = format!(
        "{}/{queue_id}/items/before",
        server.server_url.trim_end_matches('/')
    );
    match http
        .delete(&url)
        .query(&[("itemid", item_id), ("onlyactives", "true")])
        .headers(server.headers(true))
        .send()
        .await
    {
        Ok(resp) => resp.status().as_u16() == 200 || resp.status().as_u16() == 204,
        Err(error) => {
            log::warn!("tidal: connect: delete active item failed: {error}");
            false
        }
    }
}

pub(super) fn repeat_from_wire(value: &str) -> Repeat {
    match value {
        "ALL" => Repeat::All,
        "ONE" => Repeat::One,
        _ => Repeat::Off,
    }
}

pub(super) fn repeat_to_wire(mode: Repeat) -> &'static str {
    match mode {
        Repeat::All => "ALL",
        Repeat::One => "ONE",
        Repeat::Off => "OFF",
    }
}

async fn check_empty_status(response: reqwest::Response) -> std::result::Result<(), CloudError> {
    let status = response.status().as_u16();
    if status == 200 || status == 204 {
        return Ok(());
    }
    let body = response.text().await.unwrap_or_default();
    if status == 401 {
        return Err(CloudError::RefreshToken { status, body });
    }
    Err(CloudError::Fatal { status, body })
}

fn parse_cloud_window(body: &str) -> Result<(Vec<QueueItem>, bool, bool)> {
    let value: Value =
        serde_json::from_str(body).context("cannot parse cloud queue window json")?;
    let Some(arr) = value["items"].as_array() else {
        bail!("cloud queue window response has no items array");
    };
    let has_begin = value["includes_head"].as_bool().unwrap_or(false);
    let has_end = value["includes_tail"].as_bool().unwrap_or(false);
    let items = arr.iter().map(QueueItem::from_cloud).collect();
    Ok((items, has_begin, has_end))
}

fn str_field(value: &Value, key: &str) -> String {
    value[key].as_str().unwrap_or_default().to_owned()
}

fn str_array(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|arr| {
            arr.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(id: &str, media: &str, active: bool) -> QueueItem {
        QueueItem {
            item_id: id.to_owned(),
            media_id: media.to_owned(),
            title: format!("Track {media}"),
            active,
            ..Default::default()
        }
    }

    #[test]
    fn window_navigation_and_active_deletion() {
        let mut w = QueueWindow::new(
            "q1".to_owned(),
            Repeat::Off,
            false,
            10,
            10,
            item("i2", "20", true),
        );
        assert!(w.store_items(
            vec![
                item("i1", "10", false),
                item("i2", "20", true),
                item("i3", "30", false),
            ],
            true,
            true,
        ));
        assert_eq!(w.before_size, 1);
        assert_eq!(w.after_size, 1);

        // Moving next from an active item drops it and asks for cloud deletion.
        let (next, report, deleted) = w.next();
        assert_eq!(next.unwrap().item_id, "i3");
        assert_eq!(report, NavReport::Ok);
        assert!(deleted);
        assert_eq!(w.items.len(), 2);
        assert_eq!(w.before_size, 1);
        assert_eq!(w.after_size, 0);

        // At the end with has_end=true reports End.
        let (none, report, _) = w.next();
        assert!(none.is_none());
        assert_eq!(report, NavReport::End);

        // Previous returns to i1.
        let (prev, report) = w.previous();
        assert_eq!(prev.unwrap().item_id, "i1");
        assert_eq!(report, NavReport::Ok);
    }

    #[test]
    fn cloud_item_roundtrips_to_media_info() {
        let raw = json!({
            "id": "uuid-1",
            "media_id": "123456",
            "type": "track",
            "display_info": {
                "title": "Song",
                "artists": ["Artist A"],
                "album_title": "Album B",
                "duration_ms": 215000,
                "images": { "high": { "url": "https://img/1.jpg", "width": 640, "height": 640 } }
            },
            "properties": { "active": "true" }
        });
        let parsed = QueueItem::from_cloud(&raw);
        assert_eq!(parsed.item_id, "uuid-1");
        assert_eq!(parsed.media_id, "123456");
        assert!(parsed.active);
        let wire = parsed.to_media_info(Some("HI_RES_LOSSLESS"));
        assert_eq!(wire["itemId"], "uuid-1");
        assert_eq!(wire["mediaId"], "123456");
        assert_eq!(wire["metadata"]["title"], "Song");
        assert_eq!(wire["metadata"]["duration"], 215000);
        let custom: Value =
            serde_json::from_str(wire["customData"].as_str().unwrap()).expect("valid json");
        assert_eq!(custom["audioMode"], "STEREO");
        assert_eq!(custom["audioQuality"], "HI_RES_LOSSLESS");
    }
}
