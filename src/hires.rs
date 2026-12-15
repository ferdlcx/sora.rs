//! Optional Lossless / Hi-Res FLAC stream source upgrade.
//!
//! YouTube Music (`ytm-rs`) remains the main source for all browsing, search, library,
//! playlists, radio, queue, lyrics, and fallback streaming. When enabled in
//! `Settings › Sound`, playback checks the selected Hi-Res source for an exact track
//! match (title + primary artist + duration within tolerance) and streams 16-bit or
//! 24-bit FLAC; if unavailable or unreachable, playback falls back seamlessly to
//! YouTube Music.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine;

use crate::model::Track;
use crate::stream::{self, Shared};

const API_TIMEOUT: Duration = Duration::from_millis(3500);
const TEST_TIMEOUT: Duration = Duration::from_secs(6);
const COOLDOWN: Duration = Duration::from_secs(120);
const DURATION_TOLERANCE_SECS: u32 = 4;
pub const UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/134.0.0.0 Safari/537.36";

/// Lossless / Hi-Res stream upgrade mode (`Settings › Sound`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HiResMode {
    #[default]
    Off,
    /// 16-bit / 44.1 kHz CD-quality FLAC (`LOSSLESS`).
    Lossless,
    /// Up to 24-bit / 192 kHz Hi-Res FLAC (`HI_RES_LOSSLESS`), falling back to 16-bit FLAC, then YouTube Music.
    HiRes,
}

impl HiResMode {
    pub const ALL: [Self; 3] = [Self::Off, Self::Lossless, Self::HiRes];

    pub fn key(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Lossless => "lossless",
            Self::HiRes => "hires",
        }
    }

    pub fn from_key(key: &str) -> Self {
        Self::ALL.into_iter().find(|m| m.key() == key).unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Off => crate::tr!("ui-off"),
            Self::Lossless => crate::tr!("settings-hires-mode-lossless"),
            Self::HiRes => crate::tr!("settings-hires-mode-hires"),
        }
    }
}

/// Selectable Hi-Res audio source protocol.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum HiResProvider {
    /// MetroTidal / Monochrome / `binimum/hifi-api` compatible REST API (`/search/?s=` + `/track/?id=&quality=`).
    #[default]
    HifiApi,
    /// Qobuz / DAB / Squid compatible REST API (`/api/search` + `/api/stream` or `/api/get-music` + `/api/download-music`).
    QobuzApi,
    /// Local folder of `.flac` files on disk matched by artist + title.
    LocalFolder,
}

impl HiResProvider {
    pub const ALL: [Self; 3] = [Self::HifiApi, Self::QobuzApi, Self::LocalFolder];

    pub fn key(self) -> &'static str {
        match self {
            Self::HifiApi => "hifi",
            Self::QobuzApi => "qobuz",
            Self::LocalFolder => "folder",
        }
    }

    pub fn from_key(key: &str) -> Self {
        Self::ALL.into_iter().find(|p| p.key() == key).unwrap_or_default()
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::HifiApi => crate::tr!("settings-hires-provider-hifi"),
            Self::QobuzApi => crate::tr!("settings-hires-provider-qobuz"),
            Self::LocalFolder => crate::tr!("settings-hires-provider-folder"),
        }
    }

    pub fn presets(self) -> &'static [(&'static str, &'static str)] {
        match self {
            Self::HifiApi => &[
                ("Local hifi-api (127.0.0.1:8000)", "http://127.0.0.1:8000"),
                ("Local Octo-Fiesta / Proxy (127.0.0.1:8080)", "http://127.0.0.1:8080"),
                ("Monochrome Mirror (api.monochrome.tf)", "https://api.monochrome.tf"),
                ("Triton Mirror (triton.squid.wtf)", "https://triton.squid.wtf"),
            ],
            Self::QobuzApi => &[
                ("Local Qobuz / DAB API (127.0.0.1:8000)", "http://127.0.0.1:8000"),
                ("DAB Mirror (dab.yeet.su)", "https://dab.yeet.su"),
                ("Squid Qobuz Mirror (qobuz.squid.wtf)", "https://qobuz.squid.wtf"),
            ],
            Self::LocalFolder => &[],
        }
    }

    pub fn default_url(self) -> &'static str {
        match self {
            Self::HifiApi | Self::QobuzApi => "http://127.0.0.1:8000",
            Self::LocalFolder => "",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Config {
    pub mode: HiResMode,
    pub provider: HiResProvider,
    /// Base HTTP(S) URL for `HifiApi` / `QobuzApi`, or folder path for `LocalFolder`.
    pub endpoint: String,
}

impl Config {
    pub fn with_env_overrides(mut self) -> Self {
        if let Ok(m) = std::env::var("YTM_HIRES_MODE") {
            self.mode = HiResMode::from_key(m.trim());
        }
        if let Ok(p) = std::env::var("YTM_HIRES_PROVIDER") {
            self.provider = HiResProvider::from_key(p.trim());
        }
        if let Ok(u) = std::env::var("YTM_HIRES_URL")
            && !u.trim().is_empty()
        {
            self.endpoint = u.trim().to_owned();
            if self.mode == HiResMode::Off {
                self.mode = HiResMode::HiRes;
            }
        }
        self
    }

    pub fn active(&self) -> bool {
        self.mode != HiResMode::Off && !self.endpoint.trim().is_empty()
    }
}

/// Status of a one-click Hi-Res source test in `Settings › Sound`.
#[derive(Clone, Debug)]
pub enum TestState {
    Running,
    Done(Result<String, String>),
}

/// Resolved lossless stream ready for `Backend`.
pub enum ResolvedFlac {
    /// Progressive HTTP range stream (`Media::Feed`) with verified byte length.
    Remote {
        url: String,
        size: u64,
        duration_ms: u64,
    },
    /// Local `.flac` file already loaded into memory.
    Local(Arc<Shared>),
}

#[derive(Default)]
struct Health {
    consecutive_errors: u32,
    cooldown_until: Option<Instant>,
    /// Video IDs known to have no match under the current config.
    misses: HashSet<String>,
    /// Cached `.flac` paths for `LocalFolder`.
    local_index: Option<LocalIndex>,
}

struct LocalIndex {
    folder: PathBuf,
    scanned_at: Instant,
    entries: Vec<LocalEntry>,
}

#[derive(Clone)]
struct LocalEntry {
    path: PathBuf,
    norm_stem: String,
    norm_title: Option<String>,
    norm_artist: Option<String>,
    duration: Option<u32>,
}

/// Shared Hi-Res resolver state owned by `Backend`.
#[derive(Clone, Default)]
pub struct Client {
    cfg: Arc<RwLock<Config>>,
    health: Arc<Mutex<Health>>,
}

impl Client {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set_config(&self, cfg: Config) -> bool {
        let cfg = cfg.with_env_overrides();
        let mut cur = self.cfg.write().unwrap();
        if *cur == cfg {
            return false;
        }
        *cur = cfg;
        drop(cur);
        let mut h = self.health.lock().unwrap();
        h.consecutive_errors = 0;
        h.cooldown_until = None;
        h.misses.clear();
        h.local_index = None;
        true
    }

    pub fn config(&self) -> Config {
        self.cfg.read().unwrap().clone()
    }

    /// Try to resolve a Lossless / Hi-Res FLAC stream for `track`. Returns `None` on miss or
    /// any error so `Backend` falls back immediately to YouTube Music.
    pub async fn resolve(&self, http: &reqwest::Client, video_id: &str, track: &Track) -> Option<ResolvedFlac> {
        let cfg = self.config();
        if !cfg.active() || track.title.trim().is_empty() {
            return None;
        }
        {
            let mut h = self.health.lock().unwrap();
            if h.misses.contains(video_id) {
                return None;
            }
            if let Some(until) = h.cooldown_until {
                if Instant::now() < until {
                    return None;
                }
                h.cooldown_until = None;
                h.consecutive_errors = 0;
            }
        }

        match cfg.provider {
            HiResProvider::LocalFolder => {
                let folder = PathBuf::from(cfg.endpoint.trim());
                let track = track.clone();
                let health = self.health.clone();
                let found = tokio::task::spawn_blocking(move || resolve_local(&health, &folder, &track)).await.ok().flatten();
                if found.is_none() {
                    self.note_miss(video_id);
                }
                found.map(ResolvedFlac::Local)
            }
            HiResProvider::HifiApi | HiResProvider::QobuzApi => {
                let base = trim_base(&cfg.endpoint);
                if !(base.starts_with("http://") || base.starts_with("https://")) {
                    return None;
                }
                let res = match cfg.provider {
                    HiResProvider::HifiApi => resolve_hifi(http, &base, track, cfg.mode).await,
                    HiResProvider::QobuzApi => resolve_qobuz(http, &base, track, cfg.mode).await,
                    HiResProvider::LocalFolder => unreachable!(),
                };
                match res {
                    Ok(Some((flac_url, dur_ms))) => match stream::probe_feed(http, &flac_url, UA).await {
                        Ok((final_url, size)) if size > 1024 => {
                            self.note_ok();
                            let duration_ms = if dur_ms > 0 {
                                dur_ms
                            } else {
                                track.duration.map_or(0, |d| d as u64 * 1000)
                            };
                            log::info!(
                                "hires: matched {video_id} \"{}\" via {:?} ({} bytes FLAC)",
                                track.title,
                                cfg.provider,
                                size
                            );
                            Some(ResolvedFlac::Remote { url: final_url, size, duration_ms })
                        }
                        Ok((_, size)) => {
                            log::warn!("hires: {video_id} FLAC probe too small ({size} bytes); falling back to YouTube Music");
                            None
                        }
                        Err(e) => {
                            log::warn!("hires: {video_id} FLAC range probe failed ({e:#}); falling back to YouTube Music");
                            None
                        }
                    },
                    Ok(None) => {
                        self.note_ok();
                        self.note_miss(video_id);
                        log::debug!("hires: no lossless match for {video_id} \"{}\"", track.title);
                        None
                    }
                    Err(e) => {
                        self.note_endpoint_error(&base, &e);
                        None
                    }
                }
            }
        }
    }

    fn note_ok(&self) {
        let mut h = self.health.lock().unwrap();
        h.consecutive_errors = 0;
        h.cooldown_until = None;
    }

    fn note_miss(&self, video_id: &str) {
        let mut h = self.health.lock().unwrap();
        if h.misses.len() >= 512 {
            h.misses.clear();
        }
        h.misses.insert(video_id.to_owned());
    }

    fn note_endpoint_error(&self, base: &str, err: &anyhow::Error) {
        let mut h = self.health.lock().unwrap();
        h.consecutive_errors = h.consecutive_errors.saturating_add(1);
        if h.consecutive_errors >= 2 {
            h.cooldown_until = Some(Instant::now() + COOLDOWN);
            log::warn!("hires: {base} failed ({err:#}); pausing Hi-Res lookups for {}s and using YouTube Music", COOLDOWN.as_secs());
        } else {
            log::warn!("hires: {base} lookup failed ({err:#}); falling back to YouTube Music");
        }
    }
}

/// One-click diagnostic check for `Settings › Sound`.
pub async fn test_endpoint(http: &reqwest::Client, provider: HiResProvider, endpoint: &str) -> Result<String, String> {
    let endpoint = endpoint.trim();
    if endpoint.is_empty() {
        return Err("empty endpoint".into());
    }
    match provider {
        HiResProvider::LocalFolder => {
            let folder = PathBuf::from(endpoint);
            tokio::task::spawn_blocking(move || {
                if !folder.is_dir() {
                    return Err("folder not found".to_owned());
                }
                let entries = scan_local_folder(&folder);
                Ok(format!("{} FLAC", entries.len()))
            })
            .await
            .map_err(|e| e.to_string())?
        }
        HiResProvider::HifiApi => {
            let base = trim_base(endpoint);
            if !(base.starts_with("http://") || base.starts_with("https://")) {
                return Err("URL must start with http:// or https://".into());
            }
            let url = format!("{base}/search/?s=daft%20punk&limit=1");
            let json = get_json(http, &url, TEST_TIMEOUT).await.map_err(|e| format!("{e:#}"))?;
            let count = hifi_items(&json).map_or(0, <[serde_json::Value]>::len);
            if count == 0 && json.get("data").is_none() && json.get("items").is_none() {
                return Err("unexpected JSON schema".into());
            }
            Ok("HiFi API OK".into())
        }
        HiResProvider::QobuzApi => {
            let base = trim_base(endpoint);
            if !(base.starts_with("http://") || base.starts_with("https://")) {
                return Err("URL must start with http:// or https://".into());
            }
            let dab = format!("{base}/api/search?q=daft%20punk&type=track");
            match get_json(http, &dab, TEST_TIMEOUT).await {
                Ok(j) if j.get("tracks").is_some() || j.get("data").is_some() => Ok("Qobuz / DAB API OK".into()),
                _ => {
                    let squid = format!("{base}/api/get-music?q=daft%20punk&offset=0");
                    let j = get_json(http, &squid, TEST_TIMEOUT).await.map_err(|e| format!("{e:#}"))?;
                    if j.get("data").is_some() || j.get("tracks").is_some() {
                        Ok("Qobuz API OK".into())
                    } else {
                        Err("unexpected JSON schema".into())
                    }
                }
            }
        }
    }
}

fn trim_base(s: &str) -> String {
    s.trim().trim_end_matches('/').to_owned()
}

async fn get_json(http: &reqwest::Client, url: &str, timeout: Duration) -> anyhow::Result<serde_json::Value> {
    let resp = tokio::time::timeout(timeout, http.get(url).header("User-Agent", UA).header("Accept", "application/json").send())
        .await
        .map_err(|_| anyhow::anyhow!("server timed out"))?
        .map_err(reqwest::Error::without_url)?;
    let status = resp.status();
    if !status.is_success() {
        anyhow::bail!("HTTP {status}");
    }
    let bytes = tokio::time::timeout(timeout, resp.bytes())
        .await
        .map_err(|_| anyhow::anyhow!("response body timed out"))?
        .map_err(reqwest::Error::without_url)?;
    let head = std::str::from_utf8(&bytes[..bytes.len().min(96)]).unwrap_or_default().trim_start();
    if head.starts_with("<!") || head.starts_with("<html") || head.starts_with("<HTML") {
        anyhow::bail!("server returned HTML or a bot-protection page instead of JSON");
    }
    serde_json::from_slice(&bytes).map_err(|e| anyhow::anyhow!("invalid JSON: {e}"))
}

// ------------------------------------------------------------------ HiFi API (MetroTidal / Monochrome)

#[derive(Clone, Debug)]
struct Candidate {
    id: String,
    title: String,
    artists: Vec<String>,
    duration: Option<u32>,
    is_hires: bool,
}

fn hifi_items(root: &serde_json::Value) -> Option<&[serde_json::Value]> {
    root.pointer("/data/items")
        .and_then(serde_json::Value::as_array)
        .or_else(|| root.pointer("/data/tracks/items").and_then(serde_json::Value::as_array))
        .or_else(|| root.get("items").and_then(serde_json::Value::as_array))
        .map(Vec::as_slice)
}

async fn resolve_hifi(
    http: &reqwest::Client,
    base: &str,
    track: &Track,
    mode: HiResMode,
) -> anyhow::Result<Option<(String, u64)>> {
    let query = search_query(track);
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    let search_url = format!("{base}/search/?s={encoded}&limit=10");
    let json = get_json(http, &search_url, API_TIMEOUT).await?;
    let Some(items) = hifi_items(&json) else {
        return Ok(None);
    };
    let candidates: Vec<Candidate> = items
        .iter()
        .filter_map(|item| {
            let id = json_id(item.get("id")?)?;
            let title = item.get("title")?.as_str()?.to_owned();
            let version = item.get("version").and_then(serde_json::Value::as_str).unwrap_or_default();
            let full_title = if version.is_empty() || title.to_lowercase().contains(&version.to_lowercase()) {
                title
            } else {
                format!("{title} ({version})")
            };
            let mut artists: Vec<String> = item
                .get("artists")
                .and_then(serde_json::Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|a| a.get("name").and_then(serde_json::Value::as_str).map(str::to_owned))
                .collect();
            if artists.is_empty()
                && let Some(name) = item.pointer("/artist/name").and_then(serde_json::Value::as_str)
            {
                artists.push(name.to_owned());
            }
            let duration = item.get("duration").and_then(serde_json::Value::as_u64).map(|d| d as u32);
            let tags_hires = item
                .pointer("/mediaMetadata/tags")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|tags| tags.iter().any(|t| t.as_str() == Some("HIRES_LOSSLESS")));
            let qual_hires = item.get("audioQuality").and_then(serde_json::Value::as_str) == Some("HI_RES_LOSSLESS");
            Some(Candidate { id, title: full_title, artists, duration, is_hires: tags_hires || qual_hires })
        })
        .collect();

    let Some(best) = pick_best_match(track, &candidates, mode == HiResMode::HiRes) else {
        return Ok(None);
    };
    let dur_ms = best.duration.map_or(0, |d| d as u64 * 1000);
    let qualities: &[&str] = match mode {
        HiResMode::HiRes => &["HI_RES_LOSSLESS", "LOSSLESS"],
        HiResMode::Lossless => &["LOSSLESS"],
        HiResMode::Off => return Ok(None),
    };
    for &q in qualities {
        let track_url = format!("{base}/track/?id={}&quality={q}", best.id);
        match get_json(http, &track_url, API_TIMEOUT).await {
            Ok(resp) => {
                if let Some(stream_url) = extract_hifi_stream_url(&resp) {
                    return Ok(Some((stream_url, dur_ms)));
                }
                log::debug!("hires: track {} quality {q} returned segmented DASH or no direct FLAC URL; trying next quality", best.id);
            }
            Err(e) => log::debug!("hires: track {} quality {q} failed: {e:#}", best.id),
        }
    }
    Ok(None)
}

/// Extracts a direct single-file FLAC URL from a `hifi-api` `/track/` JSON response.
/// Returns `None` when the manifest is multi-segment DASH (`<SegmentTemplate>`), allowing
/// the caller to fall back cleanly from `HI_RES_LOSSLESS` to `LOSSLESS` (`vnd.tidal.bts`).
pub fn extract_hifi_stream_url(resp: &serde_json::Value) -> Option<String> {
    let payload = resp.get("data").unwrap_or(resp);
    if let Some(direct) = payload
        .get("OriginalTrackUrl")
        .or_else(|| payload.get("url"))
        .or_else(|| payload.get("streamUrl"))
        .and_then(serde_json::Value::as_str)
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
    {
        return Some(direct.to_owned());
    }
    if let Some(arr) = resp.as_array()
        && let Some(direct) = arr.iter().find_map(|x| x.get("OriginalTrackUrl").and_then(serde_json::Value::as_str))
        && (direct.starts_with("http://") || direct.starts_with("https://"))
    {
        return Some(direct.to_owned());
    }
    let mime = payload.get("manifestMimeType").and_then(serde_json::Value::as_str).unwrap_or_default();
    let manifest_b64 = payload.get("manifest")?.as_str()?;
    decode_tidal_manifest(mime, manifest_b64)
}

pub fn decode_tidal_manifest(mime: &str, manifest_b64: &str) -> Option<String> {
    let clean: String = manifest_b64.chars().filter(|c| !c.is_ascii_whitespace()).collect();
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(&clean)
        .or_else(|_| base64::engine::general_purpose::STANDARD_NO_PAD.decode(&clean))
        .ok()?;
    let text = std::str::from_utf8(&bytes).ok()?.trim();
    if mime.contains("dash+xml") || text.starts_with('<') {
        let doc = roxmltree::Document::parse(text).ok()?;
        // Multi-segment DASH uses <SegmentTemplate> chunks in fragmented MP4 rather than a
        // single range-seekable FLAC file: return None so `resolve_hifi` falls back to
        // `LOSSLESS` (single-file FLAC via `vnd.tidal.bts`), matching MetroTidal.
        if doc.descendants().any(|n| n.has_tag_name("SegmentTemplate")) {
            return None;
        }
        return doc
            .descendants()
            .find(|n| n.has_tag_name("BaseURL"))
            .and_then(|n| n.text())
            .map(str::trim)
            .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            .map(str::to_owned);
    }
    let json: serde_json::Value = serde_json::from_str(text).ok()?;
    json.get("urls")
        .and_then(serde_json::Value::as_array)
        .and_then(|u| u.first())
        .and_then(serde_json::Value::as_str)
        .or_else(|| json.get("url").and_then(serde_json::Value::as_str))
        .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
        .map(str::to_owned)
}

// ------------------------------------------------------------------ Qobuz / DAB API

async fn resolve_qobuz(
    http: &reqwest::Client,
    base: &str,
    track: &Track,
    mode: HiResMode,
) -> anyhow::Result<Option<(String, u64)>> {
    let query = search_query(track);
    let encoded: String = url::form_urlencoded::byte_serialize(query.as_bytes()).collect();
    // Try DAB schema (`/api/search`), falling back to Squid Qobuz schema (`/api/get-music`).
    let dab_search = format!("{base}/api/search?q={encoded}&type=track");
    let (json, is_squid) = match get_json(http, &dab_search, API_TIMEOUT).await {
        Ok(j) if j.get("tracks").is_some() || j.pointer("/data/tracks").is_some() => (j, false),
        _ => (get_json(http, &format!("{base}/api/get-music?q={encoded}&offset=0"), API_TIMEOUT).await?, true),
    };
    let items = json
        .get("tracks")
        .and_then(|t| t.as_array().or_else(|| t.get("items").and_then(serde_json::Value::as_array)))
        .or_else(|| json.pointer("/data/tracks/items").and_then(serde_json::Value::as_array))
        .or_else(|| json.pointer("/data/items").and_then(serde_json::Value::as_array));
    let Some(items) = items else {
        return Ok(None);
    };
    let candidates: Vec<Candidate> = items
        .iter()
        .filter_map(|item| {
            let id = json_id(item.get("id")?)?;
            let title = item.get("title")?.as_str()?.to_owned();
            let version = item.get("version").and_then(serde_json::Value::as_str).unwrap_or_default();
            let full_title = if version.is_empty() || title.to_lowercase().contains(&version.to_lowercase()) {
                title
            } else {
                format!("{title} ({version})")
            };
            let mut artists = Vec::new();
            if let Some(a) = item.get("artist").and_then(serde_json::Value::as_str) {
                artists.push(a.to_owned());
            } else if let Some(a) = item.pointer("/performer/name").or_else(|| item.pointer("/artist/name")).and_then(serde_json::Value::as_str) {
                artists.push(a.to_owned());
            }
            let duration = item.get("duration").and_then(serde_json::Value::as_u64).map(|d| d as u32);
            let bits = item
                .get("maximum_bit_depth")
                .or_else(|| item.pointer("/audioQuality/maximumBitDepth"))
                .and_then(serde_json::Value::as_u64)
                .unwrap_or(16);
            let hires = item.get("hires").and_then(serde_json::Value::as_bool).unwrap_or(bits > 16);
            Some(Candidate { id, title: full_title, artists, duration, is_hires: hires })
        })
        .collect();

    let Some(best) = pick_best_match(track, &candidates, mode == HiResMode::HiRes) else {
        return Ok(None);
    };
    let dur_ms = best.duration.map_or(0, |d| d as u64 * 1000);
    // Qobuz format IDs: 27 = 24-bit up to 192 kHz, 7 = 24-bit up to 96 kHz, 6 = 16-bit / 44.1 kHz FLAC.
    let qualities: &[u8] = match mode {
        HiResMode::HiRes => &[27, 6],
        HiResMode::Lossless => &[6],
        HiResMode::Off => return Ok(None),
    };
    for &q in qualities {
        let stream_endpoint = if is_squid {
            format!("{base}/api/download-music?track_id={}&quality={q}", best.id)
        } else {
            format!("{base}/api/stream?trackId={}&quality={q}", best.id)
        };
        if let Ok(resp) = get_json(http, &stream_endpoint, API_TIMEOUT).await {
            let payload = resp.get("data").unwrap_or(&resp);
            if let Some(u) = payload
                .get("url")
                .or_else(|| payload.get("streamUrl"))
                .and_then(serde_json::Value::as_str)
                .filter(|u| u.starts_with("http://") || u.starts_with("https://"))
            {
                return Ok(Some((u.to_owned(), dur_ms)));
            }
        }
    }
    Ok(None)
}

// ------------------------------------------------------------------ Local FLAC Folder

fn resolve_local(health: &Mutex<Health>, folder: &Path, track: &Track) -> Option<Arc<Shared>> {
    if !folder.is_dir() {
        return None;
    }
    let entries = {
        let mut h = health.lock().unwrap();
        let fresh = h
            .local_index
            .as_ref()
            .filter(|idx| idx.folder == folder && idx.scanned_at.elapsed() < Duration::from_secs(60))
            .map(|idx| idx.entries.clone());
        match fresh {
            Some(list) => list,
            None => {
                let list = scan_local_folder(folder);
                h.local_index = Some(LocalIndex { folder: folder.to_path_buf(), scanned_at: Instant::now(), entries: list.clone() });
                list
            }
        }
    };
    let want_title = normalize_text(strip_video_noise(&track.title));
    if want_title.is_empty() {
        return None;
    }
    let want_artist = track.artists.first().map(|a| normalize_text(&a.name)).unwrap_or_default();
    let best = entries.iter().filter_map(|e| {
        if let (Some(td), Some(ed)) = (track.duration, e.duration)
            && td.abs_diff(ed) > DURATION_TOLERANCE_SECS
        {
            return None;
        }
        let mut score = 0i32;
        if let Some(t) = &e.norm_title {
            if *t == want_title {
                score += 100;
            } else if titles_compatible(&want_title, t) {
                score += 65;
            } else {
                return None;
            }
            if !want_artist.is_empty()
                && let Some(a) = &e.norm_artist
            {
                if a.contains(want_artist.as_str()) || want_artist.contains(a.as_str()) {
                    score += 50;
                } else {
                    return None;
                }
            }
        } else if e.norm_stem == want_title
            || (!want_artist.is_empty() && e.norm_stem == format!("{want_artist} {want_title}"))
        {
            score += 95;
        } else if e.norm_stem.contains(&want_title) && (want_artist.is_empty() || e.norm_stem.contains(&want_artist)) {
            if variant_mismatch(&want_title, &e.norm_stem) {
                return None;
            }
            score += 60;
        } else {
            return None;
        }
        Some((score, &e.path))
    }).max_by_key(|(s, _)| *s)?.1;

    let bytes = std::fs::read(best).ok()?;
    let info = stream::parse_flac_streaminfo(&bytes)?;
    let dur_ms = info.duration_ms().unwrap_or_else(|| track.duration.map_or(0, |d| d as u64 * 1000));
    log::info!(
        "hires: playing local FLAC {} ({}-bit / {} Hz)",
        best.display(),
        info.bits_per_sample,
        info.sample_rate
    );
    Some(Shared::from_bytes(bytes, dur_ms, None))
}

fn scan_local_folder(root: &Path) -> Vec<LocalEntry> {
    let mut out = Vec::new();
    collect_flac_files(root, 0, &mut out);
    out
}

fn collect_flac_files(dir: &Path, depth: usize, out: &mut Vec<LocalEntry>) {
    if depth > 3 || out.len() >= 5000 {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else { return };
    for entry in rd.flatten() {
        if out.len() >= 5000 {
            break;
        }
        let path = entry.path();
        if path.is_dir() {
            collect_flac_files(&path, depth + 1, out);
        } else if path.extension().is_some_and(|x| x.eq_ignore_ascii_case("flac")) {
            let stem = path.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
            // Strip leading track numbers like "01 - " or "01. " from filenames.
            let trimmed_stem = stem.trim_start_matches(|c: char| c.is_ascii_digit()).trim_start_matches([' ', '.', '-', '_']);
            let norm_stem = normalize_text(if trimmed_stem.is_empty() { &stem } else { trimmed_stem });
            let (norm_title, norm_artist, duration) = read_local_flac_tags(&path);
            out.push(LocalEntry { path, norm_stem, norm_title, norm_artist, duration });
        }
    }
}

fn read_local_flac_tags(path: &Path) -> (Option<String>, Option<String>, Option<u32>) {
    use lofty::file::{AudioFile, TaggedFileExt};
    use lofty::tag::Accessor;
    let Ok(tagged) = lofty::read_from_path(path) else {
        return (None, None, None);
    };
    let dur = Some(tagged.properties().duration().as_secs() as u32).filter(|&d| d > 0);
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());
    let title = tag.and_then(|t| t.title().map(|s| normalize_text(strip_video_noise(&s)))).filter(|s| !s.is_empty());
    let artist = tag.and_then(|t| t.artist().map(|s| normalize_text(&s))).filter(|s| !s.is_empty());
    (title, artist, dur)
}

// ------------------------------------------------------------------ Smart Track Matching

fn json_id(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::Number(n) => Some(n.to_string()),
        serde_json::Value::String(s) if !s.trim().is_empty() => Some(s.trim().to_owned()),
        _ => None,
    }
}

fn search_query(track: &Track) -> String {
    let title = strip_video_noise(&track.title);
    match track.artists.first() {
        Some(a) if !a.name.trim().is_empty() => format!("{title} {}", clean_artist_name(&a.name)),
        _ => title.to_owned(),
    }
}

/// Strips YouTube-specific suffixes like `(Official Audio)`, `[Official Music Video]`, `(Lyrics)`
/// while preserving musical version tags such as `(Remix)`, `(Live)`, `(Acoustic)`.
fn strip_video_noise(title: &str) -> &str {
    let mut s = title.trim();
    const NOISE: &[&str] = &[
        "official audio",
        "official video",
        "official music video",
        "official lyric video",
        "official lyrics video",
        "official visualizer",
        "lyric video",
        "lyrics video",
        "lyrics",
        "audio",
        "visualizer",
        "hd",
        "hq",
        "4k",
        "mv",
    ];
    loop {
        let trimmed = s.trim_end();
        let pair = if trimmed.ends_with(')') {
            trimmed.rfind('(').map(|i| (i, &trimmed[i + 1..trimmed.len() - 1]))
        } else if trimmed.ends_with(']') {
            trimmed.rfind('[').map(|i| (i, &trimmed[i + 1..trimmed.len() - 1]))
        } else {
            None
        };
        let Some((idx, inside)) = pair else { break };
        let norm = inside.trim().to_ascii_lowercase();
        if idx > 0 && NOISE.iter().any(|&n| norm == n) {
            s = trimmed[..idx].trim_end();
        } else {
            break;
        }
    }
    s
}

fn clean_artist_name(name: &str) -> &str {
    name.trim().strip_suffix(" - Topic").unwrap_or(name.trim())
}

fn normalize_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last_space = true;
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
            last_space = false;
        } else if !last_space {
            out.push(' ');
            last_space = true;
        }
    }
    if out.ends_with(' ') {
        out.pop();
    }
    out
}

/// Rejects matches where one side is a special version (`remix`, `live`, `instrumental`,
/// `karaoke`, `sped up`, `slowed`, `acoustic`) and the other is the original studio track.
fn variant_mismatch(want_norm: &str, cand_norm: &str) -> bool {
    const VARIANTS: &[&str] = &[
        "remix",
        "live",
        "instrumental",
        "karaoke",
        "acoustic",
        "sped up",
        "slowed",
        "nightcore",
        "cover",
        "demo",
    ];
    let has_word = |hay: &str, needle: &str| {
        if needle.contains(' ') {
            hay.contains(needle)
        } else {
            hay.split_whitespace().any(|w| w == needle)
        }
    };
    VARIANTS.iter().any(|v| has_word(want_norm, v) != has_word(cand_norm, v))
}

fn titles_compatible(want_norm: &str, cand_norm: &str) -> bool {
    if want_norm.is_empty() || cand_norm.is_empty() || variant_mismatch(want_norm, cand_norm) {
        return false;
    }
    if want_norm == cand_norm {
        return true;
    }
    // Allow remaster / feat tags at the end, e.g. "bohemian rhapsody" vs "bohemian rhapsody remastered 2011".
    cand_norm.starts_with(want_norm) && cand_norm.as_bytes().get(want_norm.len()) == Some(&b' ')
        || want_norm.starts_with(cand_norm) && want_norm.as_bytes().get(cand_norm.len()) == Some(&b' ')
}

fn artists_compatible(track: &Track, cand_artists: &[String]) -> bool {
    if track.artists.is_empty() || cand_artists.is_empty() {
        return true;
    }
    let want: Vec<String> = track
        .artists
        .iter()
        .map(|a| normalize_text(clean_artist_name(&a.name)))
        .filter(|s| !s.is_empty())
        .collect();
    let have: Vec<String> = cand_artists
        .iter()
        .map(|a| normalize_text(clean_artist_name(a)))
        .filter(|s| !s.is_empty())
        .collect();
    if want.is_empty() || have.is_empty() {
        return true;
    }
    want.iter().any(|w| have.iter().any(|h| h == w || h.contains(w.as_str()) || w.contains(h.as_str())))
}

fn pick_best_match<'a>(track: &Track, candidates: &'a [Candidate], prefer_hires: bool) -> Option<&'a Candidate> {
    let want_full = normalize_text(strip_video_noise(&track.title));
    if want_full.is_empty() {
        return None;
    }
    candidates
        .iter()
        .filter_map(|c| {
            let cand_norm = normalize_text(strip_video_noise(&c.title));
            if !titles_compatible(&want_full, &cand_norm) {
                return None;
            }
            if !artists_compatible(track, &c.artists) {
                return None;
            }
            let dur_diff = match (track.duration, c.duration) {
                (Some(a), Some(b)) if a > 0 && b > 0 => {
                    let diff = a.abs_diff(b);
                    if diff > DURATION_TOLERANCE_SECS {
                        return None;
                    }
                    diff as i32
                }
                _ => 2,
            };
            let mut score = 100 - dur_diff * 8;
            if cand_norm == want_full {
                score += 30;
            }
            if prefer_hires && c.is_hires {
                score += 15;
            }
            Some((score, c))
        })
        .max_by_key(|(s, _)| *s)
        .map(|(_, c)| c)
}

/// Formats `(bits_per_sample, sample_rate_hz)` for UI badges:
/// `("HI-RES", "FLAC · 24-bit / 96 kHz")` or `("LOSSLESS", "FLAC · 16-bit / 44.1 kHz")`.
pub fn badge_text(bits: u8, rate: u32) -> (&'static str, String) {
    let hires = bits > 16 || rate > 48_000;
    let short = if hires { "HI-RES" } else { "LOSSLESS" };
    let khz = if rate.is_multiple_of(1000) {
        format!("{}", rate / 1000)
    } else {
        format!("{:.1}", rate as f64 / 1000.0)
    };
    (short, format!("FLAC \u{00b7} {bits}-bit / {khz} kHz"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Link;

    fn ytm_track(title: &str, artist: &str, duration: Option<u32>) -> Track {
        Track {
            id: "yt123".into(),
            title: title.into(),
            artists: vec![Link { name: artist.into(), id: None }],
            duration,
            ..Default::default()
        }
    }

    #[test]
    fn tidal_bts_and_dash_manifests_decode_cleanly() {
        let bts_json = r#"{"mimeType":"audio/flac","codecs":"flac","urls":["https://sp-pr-cf.audio.tidal.com/mediatracks/abc.flac?token=1"]}"#;
        let bts_b64 = base64::engine::general_purpose::STANDARD.encode(bts_json);
        let resp = serde_json::json!({
            "version": "2.0",
            "data": {
                "manifestMimeType": "application/vnd.tidal.bts",
                "manifest": bts_b64,
            }
        });
        assert_eq!(
            extract_hifi_stream_url(&resp).as_deref(),
            Some("https://sp-pr-cf.audio.tidal.com/mediatracks/abc.flac?token=1")
        );

        // Single-file SegmentBase MPD returns its BaseURL.
        let single_mpd = r#"<?xml version="1.0"?><MPD><Period><AdaptationSet><Representation codecs="flac"><BaseURL>https://cdn.example.com/hires24.flac</BaseURL><SegmentBase indexRange="0-512"/></Representation></AdaptationSet></Period></MPD>"#;
        let single_b64 = base64::engine::general_purpose::STANDARD.encode(single_mpd);
        assert_eq!(
            decode_tidal_manifest("application/dash+xml", &single_b64).as_deref(),
            Some("https://cdn.example.com/hires24.flac")
        );

        // Multi-segment SegmentTemplate MPD returns None so Hi-Res falls back to single-file LOSSLESS FLAC.
        let seg_mpd = r#"<?xml version="1.0"?><MPD><Period><AdaptationSet><Representation codecs="flac"><SegmentTemplate initialization="init.mp4" media="seg_$Number$.m4s"/></Representation></AdaptationSet></Period></MPD>"#;
        let seg_b64 = base64::engine::general_purpose::STANDARD.encode(seg_mpd);
        assert_eq!(decode_tidal_manifest("application/dash+xml", &seg_b64), None);
    }

    #[test]
    fn track_matching_strips_youtube_noise_and_rejects_wrong_versions_or_durations() {
        let wanted = ytm_track("Get Lucky (Official Audio)", "Daft Punk - Topic", Some(248));
        let candidates = vec![
            Candidate {
                id: "1".into(),
                title: "Get Lucky (Live)".into(),
                artists: vec!["Daft Punk".into()],
                duration: Some(248),
                is_hires: true,
            },
            Candidate {
                id: "2".into(),
                title: "Get Lucky".into(),
                artists: vec!["Daft Punk".into(), "Pharrell Williams".into()],
                duration: Some(369), // Album version vs Radio Edit (mismatch > 4s!)
                is_hires: true,
            },
            Candidate {
                id: "3".into(),
                title: "Get Lucky".into(),
                artists: vec!["Daft Punk".into()],
                duration: Some(249),
                is_hires: false,
            },
            Candidate {
                id: "4".into(),
                title: "Get Lucky (Remastered)".into(),
                artists: vec!["Daft Punk".into()],
                duration: Some(248),
                is_hires: true,
            },
        ];
        let picked = pick_best_match(&wanted, &candidates, true).unwrap();
        // Candidate 1 rejected (Live mismatch), Candidate 2 rejected (369s vs 248s);
        // Candidate 3 exact title match (130 - 8 = 122) vs Candidate 4 Hi-Res remaster (100 + 15 = 115) -> exact title wins,
        // and if title is equal, Hi-Res wins!
        assert_eq!(picked.id, "3");

        let exact_hires = vec![
            Candidate {
                id: "10".into(),
                title: "Instant Crush".into(),
                artists: vec!["Daft Punk".into()],
                duration: Some(337),
                is_hires: false,
            },
            Candidate {
                id: "11".into(),
                title: "Instant Crush".into(),
                artists: vec!["Daft Punk".into()],
                duration: Some(337),
                is_hires: true,
            },
        ];
        let picked_hr = pick_best_match(&ytm_track("Instant Crush [Official Video]", "Daft Punk", Some(337)), &exact_hires, true).unwrap();
        assert_eq!(picked_hr.id, "11");
    }

    #[test]
    fn badge_formats_cd_lossless_and_24bit_hires() {
        assert_eq!(badge_text(16, 44_100), ("LOSSLESS", "FLAC \u{00b7} 16-bit / 44.1 kHz".into()));
        assert_eq!(badge_text(24, 96_000), ("HI-RES", "FLAC \u{00b7} 24-bit / 96 kHz".into()));
        assert_eq!(badge_text(24, 192_000), ("HI-RES", "FLAC \u{00b7} 24-bit / 192 kHz".into()));
    }
}
