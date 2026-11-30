//! TorBox stream addon: resolves music tracks to playable HTTP streams by
//! handing the best Torznab magnet match to TorBox (debrid) and returning
//! the CDN download URL of the file that matches the requested track.
//!
//! The search half deliberately mirrors the Torznab addon (same query,
//! category 3000, music filtering and title/artist scoring — the helpers are
//! shared with `super::torznab`); TorBox only replaces the delivery leg:
//! its HTTPS CDN instead of Remux's own P2P torrent engine. Track metadata
//! itself comes from the Deezer addon.
//!
//! TorBox API shapes verified against the official docs (2026-11-30):
//! - https://api-docs.torbox.app/docs/torrents
//! - https://api-docs.torbox.app/operations/create_torrent
//!   (`POST /torrents/createtorrent`, multipart form field `magnet`,
//!   response `data: { hash, torrent_id, auth_id }`)
//! - https://api-docs.torbox.app/operations/get_torrent_list
//!   (`GET /torrents/mylist`, `id` returns one torrent object, otherwise a
//!   list; `files` is null until the download has finished;
//!   `download_finished` is the completion flag)
//! - https://api-docs.torbox.app/operations/request_torrent_download_link
//!   (`GET /torrents/requestdl?token=..&torrent_id=..&file_id=..`,
//!   response `data` is the direct CDN URL string, valid ~3 hours)
//!
//! Every failure path returns an empty stream list: a broken TorBox (or a
//! broken indexer) must never break playback resolution for other addons.

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use serde::Deserialize;
use std::{sync::Arc, time::Duration};
use tracing::{debug, warn};
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonOption, AddonOptionType,
    AddonPreset, AddonPresetRegistration, MediaKind, ResourceType, StreamAddon,
    torznab::{
        MediaSearch, TorznabItem, contains_all_tokens, format_size, infer_audio_format,
        item_matches_title, normalize_for_match, parse_torznab_items, score_item,
        significant_tokens,
    },
};
use crate::{AppContext, api, db};

const TORBOX_API_BASE: &str = "https://api.torbox.app/v1/api";
const MAX_CANDIDATES: usize = 100;
const POLL_INTERVAL: Duration = Duration::from_secs(3);
const AUDIO_EXTENSIONS: [&str; 6] = ["mp3", "flac", "m4a", "ogg", "opus", "wav"];

inventory::submit! {
    AddonPresetRegistration(|| Box::new(TorBoxPreset))
}

pub struct TorBoxPreset;

impl AddonPreset for TorBoxPreset {
    fn id(&self) -> &'static str {
        "torbox"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "torbox".to_string(),
            display_name: "TorBox".to_string(),
            description: "Stream music tracks via TorBox: finds releases on a Torznab indexer, adds the best magnet to your TorBox account, and serves the matching file from TorBox's CDN. Pair with the Deezer addon for track metadata.".to_string(),
            icon: None,
            supported_resources: vec![AddonMetadata::simple_resource(ResourceType::Stream)],
            supported_types: vec![MediaKind::Track],
            supported_resources_user: vec![ResourceType::Stream],
            supported_types_user: vec![MediaKind::Track],
            options: vec![
                AddonOption {
                    id: "torbox_api_key".to_string(),
                    name: "TorBox API key".to_string(),
                    description: Some("Your TorBox API key (Settings → API on torbox.app).".to_string()),
                    required: true,
                    default: None,
                    kind: AddonOptionType::Password,
                },
                AddonOption {
                    id: "torznab_url".to_string(),
                    name: "Torznab API URL".to_string(),
                    description: Some("Torznab API endpoint URL used to find releases (e.g. http://localhost:9117/api/v2.0/indexers/all/results/torznab/api)".to_string()),
                    required: true,
                    default: None,
                    kind: AddonOptionType::Url,
                },
                AddonOption {
                    id: "torznab_api_key".to_string(),
                    name: "Torznab API key".to_string(),
                    description: Some("API key for the Torznab endpoint, when it requires one. Sent as the apikey query parameter.".to_string()),
                    required: false,
                    default: None,
                    kind: AddonOptionType::Password,
                },
                AddonOption {
                    id: "label".to_string(),
                    name: "Display label".to_string(),
                    description: Some("Label shown in stream results to identify this source.".to_string()),
                    required: false,
                    default: Some(serde_json::Value::String("TorBox".to_string())),
                    kind: AddonOptionType::String,
                },
                AddonOption {
                    id: "poll_timeout_seconds".to_string(),
                    name: "Cache wait timeout (seconds)".to_string(),
                    description: Some("How long to wait for TorBox to finish fetching an uncached torrent before giving up on the stream.".to_string()),
                    required: false,
                    default: Some(serde_json::json!(120)),
                    kind: AddonOptionType::Number {
                        min: Some(10),
                        max: Some(600),
                    },
                },
            ],
        }
    }

    fn from_cfg(
        &self,
        _addon_id: Uuid,
        cfg: &serde_json::Value,
        _config: &crate::Config,
    ) -> Result<AddonCapabilities> {
        let torbox_api_key = cfg["torbox_api_key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("torbox: 'torbox_api_key' is required"))?
            .to_string();
        let torznab_url = cfg["torznab_url"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("torbox: 'torznab_url' is required"))?
            .to_string();
        let torznab_api_key = cfg["torznab_api_key"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let label = cfg["label"]
            .as_str()
            .filter(|s| !s.is_empty())
            .unwrap_or("TorBox")
            .to_string();
        let poll_timeout_seconds = cfg["poll_timeout_seconds"]
            .as_u64()
            .unwrap_or(120)
            .clamp(1, 3600);

        let addon = Arc::new(TorBoxStreamAddon {
            torznab_url,
            torznab_api_key,
            torbox_api_key,
            label,
            poll_timeout: Duration::from_secs(poll_timeout_seconds),
            search_client: build_search_client(),
            torbox_client: build_torbox_client(),
        });
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            stream: Some(addon),
            ..Default::default()
        })
    }
}

pub struct TorBoxStreamAddon {
    torznab_url: String,
    torznab_api_key: Option<String>,
    torbox_api_key: String,
    label: String,
    poll_timeout: Duration,
    search_client: reqwest::Client,
    torbox_client: reqwest::Client,
}

#[async_trait]
impl AddonKind for TorBoxStreamAddon {
    fn id(&self) -> &'static str {
        "torbox"
    }
}

#[async_trait]
impl StreamAddon for TorBoxStreamAddon {
    fn supports(&self, media: &db::Media) -> bool {
        matches!(media.kind, db::MediaKind::Track)
    }

    async fn get_streams(
        &self,
        media: &db::Media,
        _ctx: &AppContext,
        _id_prefixes: Option<&[String]>,
    ) -> Result<Vec<crate::stream::StreamInfo>> {
        if !matches!(media.kind, db::MediaKind::Track) {
            return Ok(vec![]);
        }
        match self
            .resolve_track(media)
            .await
        {
            Ok(streams) => Ok(streams),
            Err(e) => {
                warn!(title = %media.title, error = %format!("{e:#}"), "torbox stream resolution failed");
                Ok(vec![])
            }
        }
    }
}

impl TorBoxStreamAddon {
    async fn resolve_track(
        &self,
        media: &db::Media,
    ) -> Result<Vec<crate::stream::StreamInfo>> {
        // Same search construction, filtering and ranking as the Torznab
        // addon's track resolution; only the best candidate is handed to
        // TorBox (each add draws on the account's uncached-add budget).
        let artist = media
            .artist_name()
            .map(str::to_string);

        let search = MediaSearch {
            title: media
                .title
                .clone(),
            extra: artist.clone(),
            title_tokens: significant_tokens(&media.title),
            extra_tokens: artist
                .as_deref()
                .map(significant_tokens)
                .unwrap_or_default(),
        };

        let query = media.track_search_query();

        debug!(query, title = %media.title, "torbox track stream lookup");

        let mut items = self
            .fetch_items(&query, "3000")
            .await?;
        items.retain(|item| {
            item.is_music()
                && item
                    .url()
                    .is_some()
        });
        if items
            .iter()
            .any(|item| item_matches_title(item, &search))
        {
            items.retain(|item| item_matches_title(item, &search));
        }
        items.sort_by(|a, b| {
            score_item(b, &search)
                .cmp(&score_item(a, &search))
                .then_with(|| {
                    b.seeders
                        .cmp(&a.seeders)
                })
                .then_with(|| {
                    b.peers
                        .cmp(&a.peers)
                })
                .then_with(|| {
                    a.size
                        .unwrap_or(i64::MAX)
                        .cmp(
                            &b.size
                                .unwrap_or(i64::MAX),
                        )
                })
        });

        let Some(best) = items
            .into_iter()
            .next()
        else {
            debug!(title = %media.title, "torbox: no torznab candidates for track");
            return Ok(vec![]);
        };
        let magnet = best
            .url()
            .context("best torznab item has no magnet url")?;
        let info_hash = magnet_info_hash(&magnet)
            .context("best torznab item's magnet has no btih hash")?;

        let stream = self
            .resolve_via_torbox(&magnet, &info_hash, media, &best)
            .await?;
        Ok(stream
            .into_iter()
            .collect())
    }

    async fn resolve_via_torbox(
        &self,
        magnet: &str,
        info_hash: &str,
        media: &db::Media,
        item: &TorznabItem,
    ) -> Result<Option<crate::stream::StreamInfo>> {
        let created_id = self
            .torbox_create_torrent(magnet)
            .await?;
        let Some(torrent) = self
            .poll_until_ready(created_id, info_hash)
            .await?
        else {
            debug!(
                title = %media.title,
                timeout_s = self.poll_timeout.as_secs(),
                "torbox: torrent never became ready"
            );
            return Ok(None);
        };

        let files = torrent
            .files
            .as_deref()
            .unwrap_or(&[]);
        let title_tokens = significant_tokens(&media.title);
        let Some(file) = pick_track_file(files, &title_tokens, media.idx) else {
            debug!(
                title = %media.title,
                torrent = torrent.name.as_deref().unwrap_or(""),
                files = files.len(),
                "torbox: no file in torrent confidently matches track"
            );
            return Ok(None);
        };

        let url = self
            .torbox_request_dl(torrent.id, file.id)
            .await?;

        let fmt = infer_audio_format(&file.display_name());
        let mut name = format!("{} - {}", self.label, item.title);
        if let Some(f) = fmt {
            name.push_str(&format!(" - {}", f.label()));
        }
        if let Some(s) = file.size {
            name.push_str(&format!(" - {}", format_size(s)));
        }

        Ok(Some(crate::stream::StreamInfo {
            descriptor: crate::stream::StreamDescriptor::Http {
                url,
                request_headers: Default::default(),
                response_headers: Default::default(),
            },
            filename: Some(file.display_name()),
            name: Some(name),
            size: file.size,
            service_id: Some("torbox".to_string()),
            service_cached: Some(torrent.cached),
            torrent_info_hash: Some(info_hash.to_string()),
            probe_data: Some(api::MediaSourceInfo {
                media_streams: vec![api::MediaStream {
                    index: 0,
                    type_: api::MediaStreamType::Audio,
                    codec: fmt.map(|f| {
                        f.codec()
                            .to_string()
                    }),
                    is_default: true,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            ..Default::default()
        }))
    }

    async fn fetch_items(&self, query: &str, cat: &str) -> Result<Vec<TorznabItem>> {
        let search_url = torznab_search_url(
            &self.torznab_url,
            query,
            cat,
            self.torznab_api_key
                .as_deref(),
        );

        let resp = self
            .search_client
            .get(&search_url)
            .send()
            .await?;
        if !resp
            .status()
            .is_success()
        {
            let status = resp.status();
            let body = resp
                .text()
                .await
                .unwrap_or_default();
            bail!("torznab HTTP {} - {}", status, body);
        }

        let body = resp
            .text()
            .await?;
        parse_torznab_items(body.as_bytes())
    }

    /// Adds the magnet to the TorBox account. Returns the torrent id when
    /// TorBox reports one. A magnet that is already in the account can come
    /// back without an id (or as an error, depending on account state), so
    /// callers fall back to finding the torrent by hash while polling.
    async fn torbox_create_torrent(&self, magnet: &str) -> Result<Option<i64>> {
        let form = reqwest::multipart::Form::new().text("magnet", magnet.to_string());
        let resp = self
            .torbox_client
            .post(format!("{TORBOX_API_BASE}/torrents/createtorrent"))
            .bearer_auth(&self.torbox_api_key)
            .multipart(form)
            .send()
            .await?;
        let status = resp.status();
        if status == reqwest::StatusCode::UNAUTHORIZED
            || status == reqwest::StatusCode::FORBIDDEN
        {
            bail!("torbox createtorrent rejected the API key (HTTP {status})");
        }
        let env: TbEnvelope<TbCreateData> = resp
            .json()
            .await
            .context("torbox createtorrent returned an unreadable response")?;
        if !env.success {
            debug!(
                detail = detail_string(env.detail),
                "torbox createtorrent did not add the magnet; will look it up by hash"
            );
            return Ok(None);
        }
        Ok(env
            .data
            .and_then(|d| d.torrent_id))
    }

    async fn torbox_get_torrent(
        &self,
        id: Option<i64>,
        info_hash: &str,
    ) -> Result<Option<TbTorrent>> {
        match id {
            Some(id) => {
                let mut url =
                    url::Url::parse(&format!("{TORBOX_API_BASE}/torrents/mylist"))?;
                {
                    let mut q = url.query_pairs_mut();
                    q.append_pair("id", &id.to_string());
                    q.append_pair("bypass_cache", "true");
                }
                let env: TbEnvelope<TbTorrent> = self
                    .torbox_client
                    .get(url)
                    .bearer_auth(&self.torbox_api_key)
                    .send()
                    .await?
                    .json()
                    .await?;
                Ok(env.data)
            }
            None => {
                // bypass_cache: the plain list can be up to 600s stale,
                // which would hide a just-added torrent for the whole poll.
                let mut url =
                    url::Url::parse(&format!("{TORBOX_API_BASE}/torrents/mylist"))?;
                url.query_pairs_mut()
                    .append_pair("bypass_cache", "true");
                let env: TbEnvelope<Vec<TbTorrent>> = self
                    .torbox_client
                    .get(url)
                    .bearer_auth(&self.torbox_api_key)
                    .send()
                    .await?
                    .json()
                    .await?;
                Ok(env
                    .data
                    .unwrap_or_default()
                    .into_iter()
                    .find(|t| {
                        t.hash
                            .as_deref()
                            .is_some_and(|h| h.eq_ignore_ascii_case(info_hash))
                    }))
            }
        }
    }

    /// Polls until the torrent has its file list (cached torrents are ready
    /// immediately) or the configured timeout elapses.
    async fn poll_until_ready(
        &self,
        created_id: Option<i64>,
        info_hash: &str,
    ) -> Result<Option<TbTorrent>> {
        let deadline = tokio::time::Instant::now() + self.poll_timeout;
        let mut id = created_id;
        loop {
            match self
                .torbox_get_torrent(id, info_hash)
                .await
            {
                Ok(Some(torrent)) => {
                    if id.is_none() {
                        id = Some(torrent.id);
                    }
                    if torrent.is_ready() {
                        return Ok(Some(torrent));
                    }
                }
                Ok(None) => {}
                Err(e) => {
                    debug!(error = %format!("{e:#}"), "torbox poll request failed");
                }
            }
            if tokio::time::Instant::now() >= deadline {
                return Ok(None);
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Requests the direct CDN URL for one file. The API key travels in the
    /// `token` query parameter of this endpoint, so errors are mapped to
    /// static messages: a raw reqwest error would embed the full URL (and
    /// with it the key) in logs.
    async fn torbox_request_dl(&self, torrent_id: i64, file_id: i64) -> Result<String> {
        let mut url = url::Url::parse(&format!("{TORBOX_API_BASE}/torrents/requestdl"))
            .map_err(|_| anyhow!("torbox requestdl url invalid"))?;
        {
            let mut q = url.query_pairs_mut();
            q.append_pair("token", &self.torbox_api_key);
            q.append_pair("torrent_id", &torrent_id.to_string());
            q.append_pair("file_id", &file_id.to_string());
        }
        let env: TbEnvelope<String> = self
            .torbox_client
            .get(url)
            .send()
            .await
            .map_err(|_| anyhow!("torbox requestdl request failed"))?
            .json()
            .await
            .map_err(|_| anyhow!("torbox requestdl returned an unreadable response"))?;
        if !env.success {
            bail!("torbox requestdl failed: {}", detail_string(env.detail));
        }
        env.data
            .filter(|u| !u.is_empty())
            .context("torbox requestdl returned no download url")
    }
}

// ---------------------------------------------------------------------------
// TorBox API types (only the fields this addon reads; everything optional
// that TorBox may omit or null out)
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct TbEnvelope<T> {
    #[serde(default)]
    success: bool,
    #[serde(default)]
    detail: Option<serde_json::Value>,
    data: Option<T>,
}

#[derive(Debug, Deserialize)]
struct TbCreateData {
    torrent_id: Option<i64>,
    #[allow(dead_code)]
    // parsed for completeness; the magnet's own hash is authoritative
    hash: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct TbTorrent {
    id: i64,
    #[serde(default)]
    hash: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    cached: bool,
    #[serde(default)]
    download_finished: bool,
    #[serde(default)]
    download_state: Option<String>,
    #[serde(default)]
    files: Option<Vec<TbFile>>,
}

impl TbTorrent {
    /// Ready when the download has finished and the file list is present
    /// (TorBox leaves `files` null until then). Cached torrents report
    /// state "cached" and finish immediately.
    fn is_ready(&self) -> bool {
        let has_files = self
            .files
            .as_ref()
            .is_some_and(|f| !f.is_empty());
        has_files
            && (self.download_finished
                || self
                    .download_state
                    .as_deref()
                    == Some("cached"))
    }
}

#[derive(Debug, Clone, Deserialize)]
struct TbFile {
    id: i64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    short_name: Option<String>,
    #[serde(default)]
    size: Option<i64>,
}

impl TbFile {
    /// Base file name: `short_name` when TorBox provides it, otherwise the
    /// last path segment of `name` (which is the full in-torrent path).
    fn display_name(&self) -> String {
        self.short_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                self.name
                    .rsplit('/')
                    .next()
                    .unwrap_or(&self.name)
                    .to_string()
            })
    }

    fn is_audio(&self) -> bool {
        let name = self
            .display_name()
            .to_ascii_lowercase();
        AUDIO_EXTENSIONS
            .iter()
            .any(|ext| name.ends_with(&format!(".{ext}")))
    }
}

fn detail_string(detail: Option<serde_json::Value>) -> String {
    match detail {
        Some(serde_json::Value::String(s)) => s,
        Some(v) => v.to_string(),
        None => "no detail".to_string(),
    }
}

// ---------------------------------------------------------------------------
// File picking
// ---------------------------------------------------------------------------

/// Picks the file in a (usually album-sized) torrent that is the requested
/// track. A torrent with exactly one audio file matches trivially; with
/// several, a file is only picked when it confidently matches — its name
/// contains every significant title token, or its leading track number
/// equals the track's number — and nothing confident means no stream
/// rather than a guessed (wrong) song.
fn pick_track_file<'a>(
    files: &'a [TbFile],
    title_tokens: &[String],
    track_number: Option<i64>,
) -> Option<&'a TbFile> {
    let audio: Vec<&TbFile> = files
        .iter()
        .filter(|f| f.is_audio())
        .collect();
    match audio.len() {
        0 => None,
        1 => Some(audio[0]),
        _ => {
            let mut best: Option<(&TbFile, i64)> = None;
            for file in audio {
                let Some(score) = score_file_match(file, title_tokens, track_number)
                else {
                    continue;
                };
                let better = match best {
                    None => true,
                    Some((best_file, best_score)) => {
                        score > best_score
                            || (score == best_score
                                && file
                                    .size
                                    .unwrap_or(0)
                                    > best_file
                                        .size
                                        .unwrap_or(0))
                    }
                };
                if better {
                    best = Some((file, score));
                }
            }
            best.map(|(file, _)| file)
        }
    }
}

/// Confidence score for one candidate file, or `None` when the file is not
/// a confident match for the track at all.
fn score_file_match(
    file: &TbFile,
    title_tokens: &[String],
    track_number: Option<i64>,
) -> Option<i64> {
    let base = file.display_name();
    let stem = base
        .rsplit_once('.')
        .map(|(s, _)| s)
        .unwrap_or(&base);
    let norm = normalize_for_match(stem);

    let title_hit = contains_all_tokens(&norm, title_tokens);
    let file_number = leading_track_number(stem);
    let number_hit = matches!(
        (track_number, file_number),
        (Some(want), Some(got)) if want == got
    );
    if !title_hit && !number_hit {
        return None;
    }

    let mut score = 0i64;
    if title_hit {
        score += 1000;
    }
    if number_hit {
        score += 250;
    }
    if let (Some(want), Some(got)) = (track_number, file_number) {
        if want != got {
            score -= 250;
        }
    }
    Some(score)
}

/// Leading track number of a file stem: "01 - Song" → 1, "03. Song" → 3,
/// "1-02 Song" (disc-track) → 2. A lone number followed by a bare word
/// ("7 Years") is part of the title, not a track number — the number must
/// be punctuated ("01 - ", "03. ", "07_") or in disc-track form. Files
/// named "01 Song" lose the number match but still match by title.
fn leading_track_number(stem: &str) -> Option<i64> {
    let mut groups: Vec<String> = Vec::new();
    let mut current = String::new();
    let mut chars = stem
        .trim_start()
        .chars()
        .peekable();
    while let Some(&c) = chars.peek() {
        if c.is_ascii_digit() {
            current.push(c);
            chars.next();
        } else if c == '-' && !current.is_empty() {
            groups.push(std::mem::take(&mut current));
            chars.next();
        } else {
            break;
        }
    }
    if !current.is_empty() {
        groups.push(current);
    }
    let last = groups.last()?;
    if groups.len() >= 2 {
        // Disc-track form ("1-02 ...") is always structural.
        return last
            .parse()
            .ok();
    }
    let rest: String = chars.collect();
    match rest
        .trim_start()
        .chars()
        .next()
    {
        None | Some('-' | '.' | '_' | ')') => last
            .parse()
            .ok(),
        Some(_) => None,
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

fn torznab_search_url(
    base: &str,
    query: &str,
    cat: &str,
    api_key: Option<&str>,
) -> String {
    let mut url = format!(
        "{}?t=search&q={}&cat={}&limit={}",
        base,
        urlencoding::encode(query),
        cat,
        MAX_CANDIDATES
    );
    if let Some(key) = api_key {
        url.push_str(&format!("&apikey={}", urlencoding::encode(key)));
    }
    url
}

fn magnet_info_hash(magnet: &str) -> Option<String> {
    let parsed = url::Url::parse(magnet).ok()?;
    parsed
        .query_pairs()
        .find(|(k, _)| k == "xt")
        .and_then(|(_, v)| {
            v.strip_prefix("urn:btih:")
                .map(|h| h.to_ascii_lowercase())
        })
}

fn build_search_client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent("remux-server/1.0")
        .timeout(Duration::from_secs(15))
        .build()
        .expect("failed to build HTTP client")
}

fn build_torbox_client() -> reqwest::Client {
    // TorBox sits behind Cloudflare, which rejects non-browser user agents
    // with a 403 before the API ever sees the request.
    reqwest::Client::builder()
        .user_agent(
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) \
             AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0 Safari/537.36",
        )
        .timeout(Duration::from_secs(30))
        .build()
        .expect("failed to build HTTP client")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tb_file(id: i64, path: &str, size: i64) -> TbFile {
        TbFile {
            id,
            name: path.to_string(),
            short_name: path
                .rsplit('/')
                .next()
                .map(str::to_string),
            size: Some(size),
        }
    }

    fn album_files() -> Vec<TbFile> {
        vec![
            tb_file(1, "Test Artist - Test Album/cover.jpg", 50_000),
            tb_file(2, "Test Artist - Test Album/01 - First Song.mp3", 8_000_000),
            tb_file(
                3,
                "Test Artist - Test Album/02 - Second Song.mp3",
                9_000_000,
            ),
            tb_file(
                4,
                "Test Artist - Test Album/03 - Third Song.flac",
                28_000_000,
            ),
            tb_file(5, "Test Artist - Test Album/notes.nfo", 2_000),
        ]
    }

    #[test]
    fn picks_matching_track_from_album_torrent() {
        let files = album_files();
        let tokens = significant_tokens("Third Song");
        let picked = pick_track_file(&files, &tokens, Some(3)).unwrap();
        assert_eq!(picked.id, 4);
        // Title alone (no track number known) must find it too.
        let picked = pick_track_file(&files, &tokens, None).unwrap();
        assert_eq!(picked.id, 4);
    }

    #[test]
    fn track_number_breaks_title_ties() {
        let files = vec![
            tb_file(1, "Album/01 - Third Song.mp3", 8_000_000),
            tb_file(2, "Album/03 - Third Song.mp3", 8_000_000),
        ];
        let tokens = significant_tokens("Third Song");
        let picked = pick_track_file(&files, &tokens, Some(3)).unwrap();
        assert_eq!(picked.id, 2);
    }

    #[test]
    fn track_number_alone_can_match() {
        let files = album_files();
        let tokens = significant_tokens("Untitled Hidden Track");
        let picked = pick_track_file(&files, &tokens, Some(2)).unwrap();
        assert_eq!(picked.id, 3);
    }

    #[test]
    fn no_confident_match_returns_none() {
        let files = album_files();
        let tokens = significant_tokens("Missing Song");
        assert!(pick_track_file(&files, &tokens, Some(9)).is_none());
        assert!(pick_track_file(&files, &tokens, None).is_none());
    }

    #[test]
    fn single_audio_file_matches_trivially() {
        let files = vec![
            tb_file(1, "Some Release/cover.jpg", 50_000),
            tb_file(2, "Some Release/random-name.mp3", 8_000_000),
            tb_file(3, "Some Release/readme.txt", 1_000),
        ];
        let tokens = significant_tokens("Completely Different Title");
        let picked = pick_track_file(&files, &tokens, Some(7)).unwrap();
        assert_eq!(picked.id, 2);
    }

    #[test]
    fn no_audio_files_returns_none() {
        let files = vec![
            tb_file(1, "Release/cover.jpg", 50_000),
            tb_file(2, "Release/booklet.pdf", 90_000),
        ];
        let tokens = significant_tokens("Any Song");
        assert!(pick_track_file(&files, &tokens, Some(1)).is_none());
    }

    #[test]
    fn leading_track_numbers() {
        assert_eq!(leading_track_number("01 - First Song"), Some(1));
        assert_eq!(leading_track_number("03. Third Song"), Some(3));
        assert_eq!(leading_track_number("1-02 Second Song"), Some(2));
        assert_eq!(leading_track_number("07_Seventh Song"), Some(7));
        assert_eq!(leading_track_number("First Song"), None);
        assert_eq!(leading_track_number("7 Years"), None);
    }

    #[test]
    fn search_url_building() {
        assert_eq!(
            torznab_search_url(
                "http://localhost:9117/api",
                "Test Artist Third Song",
                "3000",
                None
            ),
            "http://localhost:9117/api?t=search&q=Test%20Artist%20Third%20Song&cat=3000&limit=100"
        );
        assert_eq!(
            torznab_search_url(
                "http://localhost:9117/api",
                "Test Artist Third Song",
                "3000",
                Some("sekrit")
            ),
            "http://localhost:9117/api?t=search&q=Test%20Artist%20Third%20Song&cat=3000&limit=100&apikey=sekrit"
        );
    }

    #[test]
    fn magnet_hash_extraction() {
        assert_eq!(
            magnet_info_hash(
                "magnet:?xt=urn:btih:ABCDEF0123456789ABCDEF0123456789ABCDEF01&dn=Test"
            )
            .as_deref(),
            Some("abcdef0123456789abcdef0123456789abcdef01")
        );
        assert_eq!(magnet_info_hash("magnet:?dn=NoHash"), None);
        assert_eq!(magnet_info_hash("https://example.com/file.torrent"), None);
    }

    #[test]
    fn torrent_readiness_and_envelope_shapes() {
        let ready: TbTorrent = serde_json::from_str(
            r#"{
                "id": 42,
                "hash": "abcdef",
                "name": "Test Album",
                "cached": true,
                "download_finished": true,
                "download_state": "cached",
                "files": [
                    {"id": 7, "name": "Test Album/01 - First Song.mp3",
                     "short_name": "01 - First Song.mp3", "size": 8000000}
                ]
            }"#,
        )
        .unwrap();
        assert!(ready.is_ready());
        assert_eq!(
            ready
                .files
                .as_ref()
                .unwrap()[0]
                .display_name(),
            "01 - First Song.mp3"
        );
        assert!(
            ready
                .files
                .as_ref()
                .unwrap()[0]
                .is_audio()
        );

        // files stays null until the download has finished.
        let pending: TbTorrent = serde_json::from_str(
            r#"{
                "id": 43,
                "hash": "012345",
                "name": "Test Album",
                "cached": false,
                "download_finished": false,
                "download_state": "downloading",
                "files": null
            }"#,
        )
        .unwrap();
        assert!(!pending.is_ready());

        let created: TbEnvelope<TbCreateData> = serde_json::from_str(
            r#"{"success": true, "detail": "Torrent added", "data": {"hash": "abcdef", "torrent_id": 42, "auth_id": "x"}}"#,
        )
        .unwrap();
        assert!(created.success);
        assert_eq!(
            created
                .data
                .unwrap()
                .torrent_id,
            Some(42)
        );

        let link: TbEnvelope<String> = serde_json::from_str(
            r#"{"success": true, "detail": "", "data": "https://cdn.example.com/file.mp3"}"#,
        )
        .unwrap();
        assert_eq!(
            link.data
                .as_deref(),
            Some("https://cdn.example.com/file.mp3")
        );
    }
}
