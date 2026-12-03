//! Official Trakt.tv media tracker: device-code OAuth, scrobble, history,
//! ratings, and watchlist.

use anyhow::{Result, anyhow};
use async_trait::async_trait;
use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, sync::Arc, time::Duration};
use tracing::warn;
use uuid::Uuid;

use super::{
    AddonCapabilities, AddonKind, AddonMetadata, AddonOption, AddonOptionType,
    AddonPreset, AddonPresetRegistration, MediaKind, ResourceType,
    media_tracker::{
        AuthFlow, DeviceAuthPoll, DeviceAuthStart, MediaTrackerAddon,
        MediaTrackerCapabilities, MediaTrackerCredentials, MediaTrackerCtx,
        MediaTrackerError, MediaTrackerEvent, MediaTrackerEventKind,
        MediaTrackerResult, MediaTrackerTarget, RemoteList, RemoteWatch, SyncDirection,
    },
};
use crate::{
    db,
    sdks::{
        self, ClientError,
        trakt::{
            self, DeviceCodeEndpoint, DeviceTokenEndpoint, DeviceTokenStatus,
            HistoryEpisodesEndpoint, LastActivitiesEndpoint, LikedListsEndpoint,
            ListItemsEndpoint, PlaybackEndpoint, RatedEntry, RatedEpisode, RatedMovie,
            RatedShow, RatingsEndpoint, RatingsItems, RecommendedMoviesEndpoint,
            RecommendedShowsEndpoint, RefreshTokenEndpoint, RevokeEndpoint,
            ScrobbleAction, ScrobbleBody, ScrobbleEndpoint, SyncFavoritesEndpoint,
            SyncHistoryEndpoint, SyncItems, SyncRatingsEndpoint, SyncWatchlistEndpoint,
            TokenResponse, TraktEpisode, TraktItemIds, TraktMovie, TraktShow,
            TraktUserList, UserFavoriteMoviesEndpoint, UserFavoriteShowsEndpoint,
            UserListsEndpoint, UserSettingsEndpoint, WatchedMoviesEndpoint,
            WatchedShowsEndpoint, WatchingEndpoint, WatchlistEndpoint, WatchlistEntry,
            playback_progress_percent, trakt_user_client,
        },
    },
};

pub const DEFAULT_BASE_URL: &str = trakt::DEFAULT_BASE_URL;

/// Reserved `trakt_list` provenance ids for the recommendation
/// pseudo-lists. Real Trakt list ids are positive, so the negatives can
/// never collide with a created or liked list.
pub const RECOMMENDED_MOVIES_LIST_ID: i64 = -1;
pub const RECOMMENDED_SHOWS_LIST_ID: i64 = -2;

/// Upper bound on recommendations imported per kind.
const RECOMMENDED_CAP: usize = 300;

pub struct TraktPreset;

impl AddonPreset for TraktPreset {
    fn id(&self) -> &'static str {
        "trakt"
    }

    fn metadata(&self) -> AddonMetadata {
        AddonMetadata {
            id: "trakt".to_string(),
            display_name: "Trakt".to_string(),
            description: "Scrobble playback to Trakt.tv, import watch history, \
                 and sync ratings and watchlists. Create an API app at \
                 https://trakt.tv/oauth/applications (device code / OOB) and \
                 paste the client id and secret here."
                .to_string(),
            icon: None,
            supported_resources: vec![AddonMetadata::simple_resource(
                ResourceType::Tracking,
            )],
            supported_types: vec![
                MediaKind::Movie,
                MediaKind::Series,
                MediaKind::Episode,
            ],
            supported_resources_user: vec![ResourceType::Tracking],
            supported_types_user: vec![
                MediaKind::Movie,
                MediaKind::Series,
                MediaKind::Episode,
            ],
            options: vec![
                AddonOption {
                    id: "client_id".to_string(),
                    name: "Client ID".to_string(),
                    description: Some(
                        "Trakt API client id from your OAuth application.".to_string(),
                    ),
                    required: true,
                    default: None,
                    kind: AddonOptionType::String,
                },
                AddonOption {
                    id: "client_secret".to_string(),
                    name: "Client Secret".to_string(),
                    description: Some(
                        "Trakt API client secret from your OAuth application."
                            .to_string(),
                    ),
                    required: true,
                    default: None,
                    kind: AddonOptionType::Password,
                },
                AddonOption {
                    id: "base_url".to_string(),
                    name: "API Base URL".to_string(),
                    description: Some(
                        "Override only for tests or a Trakt-compatible proxy."
                            .to_string(),
                    ),
                    required: false,
                    default: Some(serde_json::Value::String(
                        DEFAULT_BASE_URL.to_string(),
                    )),
                    kind: AddonOptionType::Url,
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
        let client_id = cfg
            .get("client_id")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Trakt client_id is required"))?
            .to_string();
        let client_secret = cfg
            .get("client_secret")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| anyhow!("Trakt client_secret is required"))?
            .to_string();
        let base_url = cfg
            .get("base_url")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_BASE_URL)
            .trim_end_matches('/')
            .to_string();
        let addon = Arc::new(TraktAddon {
            client_id,
            client_secret,
            base_url,
        });
        Ok(AddonCapabilities {
            kind: Some(addon.clone()),
            media_tracker: Some(addon),
            ..Default::default()
        })
    }
}

inventory::submit! {
    AddonPresetRegistration(|| Box::new(TraktPreset))
}

pub struct TraktAddon {
    client_id: String,
    client_secret: String,
    base_url: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTokens {
    access_token: String,
    refresh_token: String,
    #[serde(default)]
    token_type: String,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    expires_in: u64,
}

impl From<TokenResponse> for StoredTokens {
    fn from(token: TokenResponse) -> Self {
        Self {
            access_token: token.access_token,
            refresh_token: token.refresh_token,
            token_type: token.token_type,
            created_at: token.created_at,
            expires_in: token.expires_in,
        }
    }
}

impl StoredTokens {
    fn needs_refresh(&self) -> bool {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let created = if self.created_at == 0 {
            now
        } else {
            self.created_at
        };
        let ttl = if self.expires_in == 0 {
            7 * 24 * 60 * 60
        } else {
            self.expires_in
        };
        now.saturating_add(3600) >= created.saturating_add(ttl)
    }

    fn from_creds(creds: &MediaTrackerCredentials) -> MediaTrackerResult<Self> {
        serde_json::from_value(
            creds
                .expose()
                .clone(),
        )
        .map_err(|e| {
            MediaTrackerError::reauth(format!("invalid stored Trakt credentials: {e}"))
        })
    }

    fn into_creds(self) -> MediaTrackerResult<MediaTrackerCredentials> {
        serde_json::to_value(self)
            .map(MediaTrackerCredentials::new)
            .map_err(|e| MediaTrackerError::permanent(format!("serialize tokens: {e}")))
    }
}

fn all_events() -> Vec<MediaTrackerEventKind> {
    vec![
        MediaTrackerEventKind::PlaybackStart,
        MediaTrackerEventKind::PlaybackProgress,
        MediaTrackerEventKind::PlaybackStop,
        MediaTrackerEventKind::MarkPlayed,
        MediaTrackerEventKind::MarkUnplayed,
        MediaTrackerEventKind::MarkFavorite,
        MediaTrackerEventKind::UnmarkFavorite,
        MediaTrackerEventKind::Rating,
    ]
}

fn playback_events() -> Vec<MediaTrackerEventKind> {
    vec![
        MediaTrackerEventKind::PlaybackStart,
        MediaTrackerEventKind::PlaybackProgress,
        MediaTrackerEventKind::PlaybackStop,
    ]
}

fn default_events() -> Vec<MediaTrackerEventKind> {
    let mut events = playback_events();
    events.push(MediaTrackerEventKind::MarkPlayed);
    events
}

fn map_error(err: ClientError) -> MediaTrackerError {
    match err {
        ClientError::Unauthorized => {
            MediaTrackerError::reauth("Trakt rejected the token")
        }
        ClientError::RateLimited { retry_after_secs } => {
            MediaTrackerError::retry_after(
                "Trakt rate limited",
                Duration::from_secs(retry_after_secs),
            )
        }
        ClientError::Http { status: 409, .. } => {
            // Already scrobbling / already in history.
            MediaTrackerError::retryable("trakt conflict — treated as success")
        }
        ClientError::Http {
            status: 404,
            message,
            ..
        } => MediaTrackerError::permanent(format!(
            "Trakt could not match item: {message}"
        )),
        other => {
            if other
                .to_string()
                .contains("transport")
                || matches!(other, ClientError::Transport(_))
            {
                MediaTrackerError::retryable(other.user_message())
            } else {
                MediaTrackerError::retryable(other.user_message())
            }
        }
    }
}

fn ignore_conflict(result: Result<(), MediaTrackerError>) -> MediaTrackerResult<()> {
    match result {
        Err(MediaTrackerError::Retryable { message, .. })
            if message.contains("conflict") =>
        {
            Ok(())
        }
        other => other,
    }
}

fn ids_of(target: &MediaTrackerTarget) -> TraktItemIds {
    trakt::ids_from_parts(
        target
            .ids
            .imdb
            .as_ref()
            .map(|s| s.to_string()),
        target
            .ids
            .tmdb,
        target
            .ids
            .tvdb,
    )
}

fn movie_of(target: &MediaTrackerTarget) -> TraktMovie {
    TraktMovie {
        title: Some(
            target
                .title
                .clone(),
        ),
        year: target.year,
        ids: ids_of(target),
    }
}

fn show_of(target: &MediaTrackerTarget) -> TraktShow {
    let src = target
        .series
        .as_deref()
        .unwrap_or(target);
    TraktShow {
        title: Some(
            src.title
                .clone(),
        ),
        year: src.year,
        ids: ids_of(src),
    }
}

fn episode_of(target: &MediaTrackerTarget) -> TraktEpisode {
    TraktEpisode {
        season: target.season,
        number: target.episode,
        ids: ids_of(target),
    }
}

fn scrobble_body(
    target: &MediaTrackerTarget,
    progress: f64,
) -> MediaTrackerResult<ScrobbleBody> {
    match target.kind {
        db::MediaKind::Movie => Ok(ScrobbleBody {
            movie: Some(movie_of(target)),
            show: None,
            episode: None,
            progress,
        }),
        db::MediaKind::Episode => Ok(ScrobbleBody {
            movie: None,
            show: Some(show_of(target)),
            episode: Some(episode_of(target)),
            progress,
        }),
        _ => Err(MediaTrackerError::permanent(format!(
            "Trakt does not scrobble {:?}",
            target.kind
        ))),
    }
}

fn sync_items(target: &MediaTrackerTarget) -> MediaTrackerResult<SyncItems> {
    match target.kind {
        db::MediaKind::Movie => Ok(SyncItems {
            movies: vec![movie_of(target)],
            ..Default::default()
        }),
        db::MediaKind::Episode => Ok(SyncItems {
            episodes: vec![episode_of(target)],
            shows: vec![show_of(target)],
            ..Default::default()
        }),
        db::MediaKind::Series => Ok(SyncItems {
            shows: vec![show_of(target)],
            ..Default::default()
        }),
        _ => Err(MediaTrackerError::permanent(format!(
            "Trakt cannot sync {:?}",
            target.kind
        ))),
    }
}

fn favorite_items(target: &MediaTrackerTarget) -> MediaTrackerResult<SyncItems> {
    match target.kind {
        db::MediaKind::Movie => Ok(SyncItems {
            movies: vec![movie_of(target)],
            ..Default::default()
        }),
        db::MediaKind::Episode | db::MediaKind::Series => Ok(SyncItems {
            shows: vec![show_of(target)],
            ..Default::default()
        }),
        _ => Err(MediaTrackerError::permanent(format!(
            "Trakt cannot favorite {:?}",
            target.kind
        ))),
    }
}

fn ratings_items(
    target: &MediaTrackerTarget,
    rating: u8,
) -> MediaTrackerResult<RatingsItems> {
    match target.kind {
        db::MediaKind::Movie => Ok(RatingsItems {
            movies: vec![RatedMovie {
                rating,
                movie: movie_of(target),
            }],
            ..Default::default()
        }),
        db::MediaKind::Episode => Ok(RatingsItems {
            episodes: vec![RatedEpisode {
                rating,
                episode: episode_of(target),
            }],
            ..Default::default()
        }),
        db::MediaKind::Series => Ok(RatingsItems {
            shows: vec![RatedShow {
                rating,
                show: show_of(target),
            }],
            ..Default::default()
        }),
        _ => Err(MediaTrackerError::permanent(format!(
            "Trakt cannot rate {:?}",
            target.kind
        ))),
    }
}

fn parse_watched_at(raw: Option<&str>) -> Option<NaiveDateTime> {
    let raw = raw?;
    chrono::DateTime::parse_from_rfc3339(raw)
        .ok()
        .map(|dt| dt.naive_utc())
        .or_else(|| NaiveDateTime::parse_from_str(raw, "%Y-%m-%dT%H:%M:%S%.fZ").ok())
}

fn ids_to_external(ids: &TraktItemIds) -> db::ExternalIds {
    db::ExternalIds {
        imdb: ids
            .imdb
            .as_ref()
            .and_then(|s| db::NonEmptyString::try_new(s.clone()).ok()),
        tmdb: ids.tmdb,
        tvdb: ids.tvdb,
        ..Default::default()
    }
}

/// Whether two external-id sets name the same movie or show: any shared
/// provider id is identity enough (every state merged here was built from
/// Trakt ids, so the providers line up).
fn same_item(a: &db::ExternalIds, b: &db::ExternalIds) -> bool {
    (a.imdb
        .is_some()
        && a.imdb == b.imdb)
        || (a
            .tmdb
            .is_some()
            && a.tmdb == b.tmdb)
        || (a
            .tvdb
            .is_some()
            && a.tvdb == b.tvdb)
}

/// Merge Trakt favorites into pulled remote states: a favorited item's
/// movie/show-level state (no season/episode — Trakt favorites live on the
/// movie or show, never an episode) gets `favorite: Some(true)`, and a
/// favorite with no state yet gets one appended, the way ratings arrive.
/// Additive only: an item absent from Trakt's favorites is never
/// un-favorited locally. That mirrors the rest of the pull — absence in a
/// ratings or watched response clears nothing either, and the watchlist
/// pull likewise only ever applies what the provider lists.
fn merge_favorites(out: &mut Vec<RemoteWatch>, favorites: &[db::ExternalIds]) {
    for fav in favorites {
        let mut found = false;
        for watch in out.iter_mut() {
            if watch
                .season
                .is_none()
                && watch
                    .episode
                    .is_none()
                && same_item(&watch.ids, fav)
            {
                watch.favorite = Some(true);
                found = true;
            }
        }
        if !found {
            out.push(RemoteWatch {
                ids: fav.clone(),
                season: None,
                episode: None,
                watched: false,
                position_ticks: None,
                progress_percent: None,
                watched_at: None,
                favorite: Some(true),
                rating: None,
            });
        }
    }
}

fn progress_to_ticks(percent: f64, runtime_ticks: Option<i64>) -> Option<i64> {
    let runtime = runtime_ticks.filter(|r| *r > 0)?;
    Some(((percent / 100.0) * runtime as f64).round() as i64)
}

impl TraktAddon {
    fn client(
        &self,
        access_token: Option<&str>,
    ) -> MediaTrackerResult<sdks::RestClient<trakt::TraktAuth>> {
        trakt_user_client(&self.client_id, access_token, &self.base_url)
            .map_err(|e| MediaTrackerError::permanent(e.to_string()))
    }

    async fn execute<EP: sdks::Endpoint + Clone>(
        &self,
        access_token: Option<&str>,
        endpoint: EP,
    ) -> MediaTrackerResult<EP::Output> {
        self.client(access_token)?
            .execute(endpoint)
            .await
            .map_err(map_error)
    }

    /// The user's Trakt favorites (movies and shows) as external ids, from
    /// `users/{username}/favorites/...` — the username comes from the same
    /// settings lookup `pull_lists` uses.
    async fn pull_favorite_ids(
        &self,
        token: Option<&str>,
    ) -> MediaTrackerResult<Vec<db::ExternalIds>> {
        let settings = self
            .execute(token, UserSettingsEndpoint)
            .await?;
        let username = settings
            .user
            .username
            .filter(|username| !username.is_empty())
            .ok_or_else(|| {
                MediaTrackerError::permanent(
                    "Trakt user settings did not include a username",
                )
            })?;
        let mut ids = Vec::new();
        for page in 1..=20 {
            let entries = self
                .execute(
                    token,
                    UserFavoriteMoviesEndpoint {
                        username: username.clone(),
                        page,
                        limit: 100,
                    },
                )
                .await?;
            let n = entries.len();
            ids.extend(
                entries
                    .into_iter()
                    .map(|entry| {
                        ids_to_external(
                            &entry
                                .movie
                                .ids,
                        )
                    }),
            );
            if n < 100 {
                break;
            }
        }
        for page in 1..=20 {
            let entries = self
                .execute(
                    token,
                    UserFavoriteShowsEndpoint {
                        username: username.clone(),
                        page,
                        limit: 100,
                    },
                )
                .await?;
            let n = entries.len();
            ids.extend(
                entries
                    .into_iter()
                    .map(|entry| {
                        ids_to_external(
                            &entry
                                .show
                                .ids,
                        )
                    }),
            );
            if n < 100 {
                break;
            }
        }
        Ok(ids)
    }

    fn progress(
        &self,
        position_ticks: i64,
        target: &MediaTrackerTarget,
        played: bool,
    ) -> f64 {
        if played {
            100.0
        } else {
            playback_progress_percent(position_ticks, target.runtime_ticks)
        }
    }

    /// All movie/show items of one Trakt list, in list order. Episodes and
    /// people have no playlist home and are dropped.
    async fn fetch_list_items(
        &self,
        access_token: Option<&str>,
        provider_list_id: i64,
    ) -> MediaTrackerResult<Vec<db::ExternalIds>> {
        let mut items = Vec::new();
        let mut page = 1;
        loop {
            let entries = self
                .execute(
                    access_token,
                    ListItemsEndpoint {
                        trakt_id: provider_list_id,
                        page,
                        limit: 100,
                    },
                )
                .await?;
            let short_page = entries.len() < 100;
            items.extend(
                entries
                    .into_iter()
                    .filter_map(|entry| {
                        entry
                            .movie
                            .map(|movie| ids_to_external(&movie.ids))
                            .or_else(|| {
                                entry
                                    .show
                                    .map(|show| ids_to_external(&show.ids))
                            })
                    }),
            );
            if short_page {
                break;
            }
            page += 1;
        }
        Ok(items)
    }

    /// Lists the user liked (other people's lists, mostly). Best-effort per
    /// list: one whose items fail to load (private, deleted) is logged and
    /// skipped rather than failing the whole pull. Ids already emitted by
    /// the caller (the user's own lists) are skipped so a list the user
    /// liked *and* owns is imported once.
    async fn pull_liked_lists(
        &self,
        access_token: Option<&str>,
        seen: &HashSet<i64>,
    ) -> MediaTrackerResult<Vec<RemoteList>> {
        let mut remote_lists = Vec::new();
        let mut page = 1;
        loop {
            let entries = self
                .execute(access_token, LikedListsEndpoint { page, limit: 100 })
                .await?;
            let short_page = entries.len() < 100;
            for entry in entries {
                let Some(list) = entry.list else {
                    continue;
                };
                let Some(provider_list_id) = list
                    .ids
                    .trakt
                else {
                    continue;
                };
                if seen.contains(&provider_list_id) {
                    continue;
                }
                match self
                    .fetch_list_items(access_token, provider_list_id)
                    .await
                {
                    Ok(items) => remote_lists.push(RemoteList {
                        name: list.name,
                        provider_list_id,
                        items,
                    }),
                    Err(error) => {
                        warn!(
                            provider_list_id,
                            %error,
                            "Trakt liked list items failed to load, skipping list"
                        );
                    }
                }
            }
            if short_page {
                break;
            }
            page += 1;
        }
        Ok(remote_lists)
    }

    /// Movie recommendations as a pseudo-list. `None` when the endpoint
    /// errors: recommendations are decoration on the real lists and must
    /// never fail the pull.
    async fn pull_recommended_movies(
        &self,
        access_token: Option<&str>,
    ) -> Option<RemoteList> {
        let mut items = Vec::new();
        let mut page = 1;
        loop {
            let entries = match self
                .execute(access_token, RecommendedMoviesEndpoint { page, limit: 100 })
                .await
            {
                Ok(entries) => entries,
                Err(error) => {
                    warn!(
                        %error,
                        "Trakt movie recommendations pull failed, skipping"
                    );
                    return None;
                }
            };
            let short_page = entries.len() < 100;
            items.extend(
                entries
                    .into_iter()
                    .map(|entry| {
                        ids_to_external(
                            &entry
                                .movie
                                .ids,
                        )
                    }),
            );
            if short_page || items.len() >= RECOMMENDED_CAP {
                break;
            }
            page += 1;
        }
        items.truncate(RECOMMENDED_CAP);
        Some(RemoteList {
            name: "Trakt Recommended Movies".to_string(),
            provider_list_id: RECOMMENDED_MOVIES_LIST_ID,
            items,
        })
    }

    /// Show recommendations as a pseudo-list; see
    /// [`Self::pull_recommended_movies`].
    async fn pull_recommended_shows(
        &self,
        access_token: Option<&str>,
    ) -> Option<RemoteList> {
        let mut items = Vec::new();
        let mut page = 1;
        loop {
            let entries = match self
                .execute(access_token, RecommendedShowsEndpoint { page, limit: 100 })
                .await
            {
                Ok(entries) => entries,
                Err(error) => {
                    warn!(
                        %error,
                        "Trakt show recommendations pull failed, skipping"
                    );
                    return None;
                }
            };
            let short_page = entries.len() < 100;
            items.extend(
                entries
                    .into_iter()
                    .map(|entry| {
                        ids_to_external(
                            &entry
                                .show
                                .ids,
                        )
                    }),
            );
            if short_page || items.len() >= RECOMMENDED_CAP {
                break;
            }
            page += 1;
        }
        items.truncate(RECOMMENDED_CAP);
        Some(RemoteList {
            name: "Trakt Recommended Shows".to_string(),
            provider_list_id: RECOMMENDED_SHOWS_LIST_ID,
            items,
        })
    }
}

#[async_trait]
impl AddonKind for TraktAddon {
    fn id(&self) -> &'static str {
        "trakt"
    }
}

#[async_trait]
impl MediaTrackerAddon for TraktAddon {
    fn capabilities(&self) -> MediaTrackerCapabilities {
        MediaTrackerCapabilities {
            auth_flow: AuthFlow::OAuthDeviceCode,
            connect_fields: Vec::new(),
            supported_events: all_events(),
            // History import stays GET-only: the pull applies watched
            // state through the DB layer and never emits mark events, so
            // an import cannot echo back and rewrite Trakt (the
            // 2026-09-15 overwrite). Mark events only originate from
            // client actions, so MarkPlayed is safe to push. MarkUnplayed
            // stays unforwarded: a client unmark must not delete Trakt
            // history.
            default_event_filter: default_events(),
            history_import: true,
            progress_import: true,
            watch_state_sync: SyncDirection::Both,
            favorites: SyncDirection::Both,
            ratings: SyncDirection::Both,
            watchlist: SyncDirection::Both,
            lists_import: true,
        }
    }

    async fn begin_device_auth(
        &self,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<DeviceAuthStart> {
        let code = self
            .execute(
                None,
                DeviceCodeEndpoint {
                    client_id: self
                        .client_id
                        .clone(),
                },
            )
            .await?;
        Ok(DeviceAuthStart {
            verification_url: code.verification_url,
            user_code: code.user_code,
            poll_token: code.device_code,
            interval: Duration::from_secs(
                code.interval
                    .max(1),
            ),
            expires_in: Duration::from_secs(
                code.expires_in
                    .max(1),
            ),
        })
    }

    async fn poll_device_auth(
        &self,
        poll_token: &str,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<DeviceAuthPoll> {
        let endpoint = DeviceTokenEndpoint {
            code: poll_token.to_string(),
            client_id: self
                .client_id
                .clone(),
            client_secret: self
                .client_secret
                .clone(),
        };
        match self
            .client(None)?
            .execute(endpoint)
            .await
        {
            Ok(token) => {
                let creds = StoredTokens::from(token).into_creds()?;
                Ok(DeviceAuthPoll::Approved(creds))
            }
            Err(err) => match trakt::device_token_status_from_error(&err) {
                Some(DeviceTokenStatus::Pending | DeviceTokenStatus::SlowDown) => {
                    Ok(DeviceAuthPoll::Pending)
                }
                Some(DeviceTokenStatus::Denied | DeviceTokenStatus::Expired) => {
                    Ok(DeviceAuthPoll::Denied)
                }
                Some(DeviceTokenStatus::Approved(_)) => unreachable!(),
                None => {
                    if matches!(err, ClientError::Http { status: 400, .. }) {
                        Ok(DeviceAuthPoll::Pending)
                    } else {
                        Err(map_error(err))
                    }
                }
            },
        }
    }

    async fn refresh(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<MediaTrackerCredentials> {
        let stored = StoredTokens::from_creds(creds)?;
        let token = self
            .execute(
                None,
                RefreshTokenEndpoint {
                    refresh_token: stored.refresh_token,
                    client_id: self
                        .client_id
                        .clone(),
                    client_secret: self
                        .client_secret
                        .clone(),
                },
            )
            .await?;
        StoredTokens::from(token).into_creds()
    }

    async fn verify(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        let stored = StoredTokens::from_creds(creds)?;
        self.execute(Some(&stored.access_token), UserSettingsEndpoint)
            .await?;
        Ok(())
    }

    async fn disconnect(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        let stored = StoredTokens::from_creds(creds)?;
        match self
            .execute(
                Some(&stored.access_token),
                RevokeEndpoint {
                    token: stored
                        .access_token
                        .clone(),
                    client_id: self
                        .client_id
                        .clone(),
                    client_secret: self
                        .client_secret
                        .clone(),
                },
            )
            .await
        {
            Ok(())
            | Err(MediaTrackerError::Permanent {
                reauth_required: true,
                ..
            }) => Ok(()),
            other => other,
        }
    }

    async fn on_event(
        &self,
        event: &MediaTrackerEvent,
        target: &MediaTrackerTarget,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        if !target.is_matchable() {
            return Ok(());
        }
        let stored = StoredTokens::from_creds(creds)?;
        let token = Some(
            stored
                .access_token
                .as_str(),
        );
        match event {
            MediaTrackerEvent::PlaybackStart { position_ticks } => {
                let progress = self.progress(*position_ticks, target, false);
                ignore_conflict(
                    self.execute(
                        token,
                        ScrobbleEndpoint {
                            action: ScrobbleAction::Start,
                            body: scrobble_body(target, progress)?,
                        },
                    )
                    .await
                    .map(|_| ()),
                )
            }
            MediaTrackerEvent::PlaybackProgress {
                position_ticks,
                is_paused,
            } => {
                let progress = self.progress(*position_ticks, target, false);
                let action = if *is_paused {
                    ScrobbleAction::Pause
                } else {
                    ScrobbleAction::Start
                };
                ignore_conflict(
                    self.execute(
                        token,
                        ScrobbleEndpoint {
                            action,
                            body: scrobble_body(target, progress)?,
                        },
                    )
                    .await
                    .map(|_| ()),
                )
            }
            MediaTrackerEvent::PlaybackStop {
                position_ticks,
                played,
            } => {
                let progress = self.progress(*position_ticks, target, *played);
                ignore_conflict(
                    self.execute(
                        token,
                        ScrobbleEndpoint {
                            action: ScrobbleAction::Stop,
                            body: scrobble_body(target, progress)?,
                        },
                    )
                    .await
                    .map(|_| ()),
                )
            }
            MediaTrackerEvent::MarkPlayed => ignore_conflict(
                self.execute(
                    token,
                    SyncHistoryEndpoint {
                        remove: false,
                        items: sync_items(target)?,
                    },
                )
                .await
                .map(|_| ()),
            ),
            MediaTrackerEvent::MarkUnplayed => ignore_conflict(
                self.execute(
                    token,
                    SyncHistoryEndpoint {
                        remove: true,
                        items: sync_items(target)?,
                    },
                )
                .await
                .map(|_| ()),
            ),
            MediaTrackerEvent::MarkFavorite => ignore_conflict(
                self.execute(
                    token,
                    SyncFavoritesEndpoint {
                        remove: false,
                        items: favorite_items(target)?,
                    },
                )
                .await
                .map(|_| ()),
            ),
            MediaTrackerEvent::UnmarkFavorite => ignore_conflict(
                self.execute(
                    token,
                    SyncFavoritesEndpoint {
                        remove: true,
                        items: favorite_items(target)?,
                    },
                )
                .await
                .map(|_| ()),
            ),
            MediaTrackerEvent::Rating { rating: None } => ignore_conflict(
                self.execute(
                    token,
                    SyncRatingsEndpoint {
                        remove: true,
                        items: ratings_items(target, 1)?,
                    },
                )
                .await
                .map(|_| ()),
            ),
            MediaTrackerEvent::Rating {
                rating: Some(rating),
            } => {
                let scaled = rating
                    .clamp(1.0, 10.0)
                    .round() as u8;
                ignore_conflict(
                    self.execute(
                        token,
                        SyncRatingsEndpoint {
                            remove: false,
                            items: ratings_items(target, scaled)?,
                        },
                    )
                    .await
                    .map(|_| ()),
                )
            }
        }
    }

    async fn import_history(
        &self,
        creds: &MediaTrackerCredentials,
        ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Vec<RemoteWatch>> {
        self.pull_changes(None, creds, ctx)
            .await
    }

    async fn remote_activity_at(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Option<NaiveDateTime>> {
        let stored = StoredTokens::from_creds(creds)?;
        let acts = self
            .execute(Some(&stored.access_token), LastActivitiesEndpoint)
            .await?;
        Ok(parse_watched_at(
            acts.all
                .as_deref(),
        ))
    }

    async fn pull_changes(
        &self,
        _since: Option<NaiveDateTime>,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Vec<RemoteWatch>> {
        let stored = StoredTokens::from_creds(creds)?;
        let token = Some(
            stored
                .access_token
                .as_str(),
        );
        let mut out = Vec::new();

        let movies = self
            .execute(
                token,
                WatchedMoviesEndpoint {
                    page: 1,
                    limit: 100,
                },
            )
            .await?;
        for item in movies {
            out.push(RemoteWatch {
                ids: ids_to_external(
                    &item
                        .movie
                        .ids,
                ),
                season: None,
                episode: None,
                watched: item.plays > 0,
                position_ticks: None,
                progress_percent: None,
                watched_at: parse_watched_at(
                    item.last_watched_at
                        .as_deref(),
                ),
                favorite: None,
                rating: None,
            });
        }

        let shows = self
            .execute(
                token,
                WatchedShowsEndpoint {
                    page: 1,
                    limit: 100,
                },
            )
            .await?;
        for show in shows {
            for season in show.seasons {
                for ep in season.episodes {
                    out.push(RemoteWatch {
                        ids: ids_to_external(
                            &show
                                .show
                                .ids,
                        ),
                        season: Some(season.number),
                        episode: Some(ep.number),
                        watched: true,
                        position_ticks: None,
                        progress_percent: None,
                        watched_at: parse_watched_at(
                            ep.last_watched_at
                                .as_deref(),
                        ),
                        favorite: None,
                        rating: None,
                    });
                }
            }
        }
        // Current Trakt /sync/watched/shows omits season/episode lists.
        // History is what actually names the last watched episode.
        for page in 1..=20 {
            let history = self
                .execute(token, HistoryEpisodesEndpoint { page, limit: 100 })
                .await?;
            if history.is_empty() {
                break;
            }
            let n = history.len();
            for item in history {
                let Some(show) = item.show else { continue };
                let Some(episode) = item.episode else {
                    continue;
                };
                let (Some(season), Some(number)) = (episode.season, episode.number)
                else {
                    continue;
                };
                out.push(RemoteWatch {
                    ids: ids_to_external(&show.ids),
                    season: Some(season),
                    episode: Some(number),
                    watched: true,
                    position_ticks: None,
                    progress_percent: None,
                    watched_at: parse_watched_at(
                        item.watched_at
                            .as_deref(),
                    ),
                    favorite: None,
                    rating: None,
                });
            }
            if n < 100 {
                break;
            }
        }

        let ratings: Vec<RatedEntry> = self
            .execute(
                token,
                RatingsEndpoint {
                    page: 1,
                    limit: 100,
                },
            )
            .await?;
        for rated in ratings {
            let (ids, season, episode) = match rated
                .kind
                .as_str()
            {
                "movie" => {
                    let Some(movie) = rated.movie else { continue };
                    (ids_to_external(&movie.ids), None, None)
                }
                "show" => {
                    let Some(show) = rated.show else { continue };
                    (ids_to_external(&show.ids), None, None)
                }
                "episode" => {
                    let Some(episode) = rated.episode else {
                        continue;
                    };
                    (
                        ids_to_external(&episode.ids),
                        episode.season,
                        episode.number,
                    )
                }
                _ => continue,
            };
            out.push(RemoteWatch {
                ids,
                season,
                episode,
                watched: false,
                position_ticks: None,
                progress_percent: None,
                watched_at: None,
                favorite: None,
                rating: Some(rated.rating as f32),
            });
        }

        let playback = self
            .execute(token, PlaybackEndpoint)
            .await?;
        for entry in playback {
            let (ids, season, episode) = match entry
                .kind
                .as_str()
            {
                "movie" => {
                    let Some(movie) = entry.movie else { continue };
                    (ids_to_external(&movie.ids), None, None)
                }
                "episode" => {
                    let episode = entry
                        .episode
                        .unwrap_or_default();
                    let ids = entry
                        .show
                        .as_ref()
                        .map(|s| ids_to_external(&s.ids))
                        .unwrap_or_else(|| ids_to_external(&episode.ids));
                    (ids, episode.season, episode.number)
                }
                _ => continue,
            };
            out.push(RemoteWatch {
                ids,
                season,
                episode,
                watched: false,
                position_ticks: None,
                progress_percent: Some(entry.progress),
                watched_at: None,
                favorite: None,
                rating: None,
            });
        }

        if let Ok(Some(watching)) = self
            .execute(token, WatchingEndpoint)
            .await
        {
            let (ids, season, episode) = match watching
                .kind
                .as_str()
            {
                "movie" => watching
                    .movie
                    .map(|movie| (ids_to_external(&movie.ids), None, None))
                    .unwrap_or_else(|| (db::ExternalIds::default(), None, None)),
                "episode" => {
                    let episode = watching
                        .episode
                        .unwrap_or_default();
                    let ids = watching
                        .show
                        .as_ref()
                        .map(|s| ids_to_external(&s.ids))
                        .unwrap_or_else(|| ids_to_external(&episode.ids));
                    (ids, episode.season, episode.number)
                }
                _ => (db::ExternalIds::default(), None, None),
            };
            if ids
                .imdb
                .is_some()
                || ids
                    .tmdb
                    .is_some()
                || ids
                    .tvdb
                    .is_some()
            {
                out.push(RemoteWatch {
                    ids,
                    season,
                    episode,
                    watched: false,
                    position_ticks: None,
                    progress_percent: watching
                        .progress
                        .or(Some(1.0)),
                    watched_at: None,
                    favorite: None,
                    rating: None,
                });
            }
        }

        // Favorites pull (the inbound half of favorites: Both). Best-effort
        // like the watching fetch above: a favorites hiccup must not fail
        // the watched-state import.
        match self
            .pull_favorite_ids(token)
            .await
        {
            Ok(favorites) => merge_favorites(&mut out, &favorites),
            Err(error) => {
                warn!(%error, "Trakt favorites pull failed, skipping");
            }
        }

        Ok(out)
    }

    async fn pull_watchlist(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Vec<db::ExternalIds>> {
        let stored = StoredTokens::from_creds(creds)?;
        let entries: Vec<WatchlistEntry> = self
            .execute(
                Some(&stored.access_token),
                WatchlistEndpoint {
                    page: 1,
                    limit: 100,
                },
            )
            .await?;
        Ok(entries
            .into_iter()
            .filter_map(|entry| {
                entry
                    .movie
                    .map(|m| ids_to_external(&m.ids))
                    .or_else(|| {
                        entry
                            .show
                            .map(|s| ids_to_external(&s.ids))
                    })
            })
            .collect())
    }

    async fn pull_lists(
        &self,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<Vec<RemoteList>> {
        let stored = StoredTokens::from_creds(creds)?;
        let token = Some(
            stored
                .access_token
                .as_str(),
        );
        let settings = self
            .execute(token, UserSettingsEndpoint)
            .await?;
        let username = settings
            .user
            .username
            .filter(|username| !username.is_empty())
            .ok_or_else(|| {
                MediaTrackerError::permanent(
                    "Trakt user settings did not include a username",
                )
            })?;
        let lists: Vec<TraktUserList> = self
            .execute(token, UserListsEndpoint { username })
            .await?;

        let mut seen = HashSet::new();
        let mut remote_lists = Vec::new();
        for list in lists {
            let Some(provider_list_id) = list
                .ids
                .trakt
            else {
                continue;
            };
            let items = self
                .fetch_list_items(token, provider_list_id)
                .await?;
            seen.insert(provider_list_id);
            remote_lists.push(RemoteList {
                name: list.name,
                provider_list_id,
                items,
            });
        }

        // Liked lists ride along best-effort: a broken likes feed must not
        // take the user's own lists down with it.
        match self
            .pull_liked_lists(token, &seen)
            .await
        {
            Ok(liked) => remote_lists.extend(liked),
            Err(error) => {
                warn!(%error, "Trakt liked lists pull failed, skipping");
            }
        }

        if let Some(list) = self
            .pull_recommended_movies(token)
            .await
        {
            remote_lists.push(list);
        }
        if let Some(list) = self
            .pull_recommended_shows(token)
            .await
        {
            remote_lists.push(list);
        }
        Ok(remote_lists)
    }

    async fn push_watchlist(
        &self,
        target: &MediaTrackerTarget,
        add: bool,
        creds: &MediaTrackerCredentials,
        _ctx: &MediaTrackerCtx,
    ) -> MediaTrackerResult<()> {
        let stored = StoredTokens::from_creds(creds)?;
        ignore_conflict(
            self.execute(
                Some(&stored.access_token),
                SyncWatchlistEndpoint {
                    remove: !add,
                    items: sync_items(target)?,
                },
            )
            .await
            .map(|_| ()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addons::AddonPreset;

    fn cfg() -> serde_json::Value {
        serde_json::json!({
            "client_id": "id",
            "client_secret": "secret",
            "base_url": "https://example.test"
        })
    }

    #[test]
    fn preset_requires_client_credentials() {
        let err = TraktPreset.from_cfg(
            Uuid::nil(),
            &serde_json::json!({}),
            &crate::Config {
                ..Default::default()
            },
        );
        assert!(err.is_err());
    }

    #[test]
    fn preset_wires_media_tracker_capability() {
        let caps = TraktPreset
            .from_cfg(
                Uuid::nil(),
                &cfg(),
                &crate::Config {
                    ..Default::default()
                },
            )
            .unwrap();
        let tracker = caps
            .media_tracker
            .expect("trakt must expose media_tracker");
        let declared = tracker.capabilities();
        assert_eq!(declared.auth_flow, AuthFlow::OAuthDeviceCode);
        assert!(declared.history_import);
        assert!(declared.supports(MediaTrackerEventKind::PlaybackStop));
        assert_eq!(declared.watchlist, SyncDirection::Both);
        assert_eq!(declared.favorites, SyncDirection::Both);
        assert!(declared.lists_import);
        assert_eq!(declared.watch_state_sync, SyncDirection::Both);
        assert!(
            declared
                .default_event_filter
                .contains(&MediaTrackerEventKind::MarkPlayed)
        );
        assert!(
            !declared
                .default_event_filter
                .contains(&MediaTrackerEventKind::MarkUnplayed)
        );
    }

    #[test]
    fn scrobble_body_for_episode_uses_series_ids() {
        let series = MediaTrackerTarget {
            kind: db::MediaKind::Series,
            title: "The Wire".into(),
            year: Some(2002),
            ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new("tt0306414").ok(),
                tmdb: Some(1438),
                ..Default::default()
            },
            series: None,
            season: None,
            episode: None,
            runtime_ticks: None,
        };
        let episode = MediaTrackerTarget {
            kind: db::MediaKind::Episode,
            title: "The Target".into(),
            year: None,
            ids: db::ExternalIds::default(),
            series: Some(Box::new(series)),
            season: Some(1),
            episode: Some(1),
            runtime_ticks: Some(10_000_0000),
        };
        let body = scrobble_body(&episode, 10.0).unwrap();
        assert_eq!(
            body.show
                .unwrap()
                .ids
                .imdb
                .as_deref(),
            Some("tt0306414")
        );
        assert_eq!(
            body.episode
                .unwrap()
                .season,
            Some(1)
        );
        assert!(
            body.movie
                .is_none()
        );
    }

    fn watch(imdb: &str, season: Option<i64>, episode: Option<i64>) -> RemoteWatch {
        RemoteWatch {
            ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(imdb).ok(),
                ..Default::default()
            },
            season,
            episode,
            watched: false,
            position_ticks: None,
            progress_percent: None,
            watched_at: None,
            favorite: None,
            rating: None,
        }
    }

    fn fav_ids(imdb: &str) -> db::ExternalIds {
        db::ExternalIds {
            imdb: db::NonEmptyString::try_new(imdb).ok(),
            ..Default::default()
        }
    }

    #[test]
    fn favorites_merge_marks_the_existing_movie_state() {
        let mut out = vec![watch("tt1160419", None, None)];
        merge_favorites(&mut out, &[fav_ids("tt1160419")]);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].favorite, Some(true));
    }

    #[test]
    fn favorites_merge_appends_a_state_for_an_unseen_favorite() {
        let mut out = vec![watch("tt1160419", None, None)];
        merge_favorites(&mut out, &[fav_ids("tt0306414")]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[0].favorite, None);
        assert_eq!(out[1].favorite, Some(true));
        assert!(!out[1].watched);
    }

    #[test]
    fn favorites_merge_skips_episode_states_and_never_clears() {
        // The show's only pulled state is episode-level: the favorite must
        // land on an appended show-level state, not on the episode.
        let mut out = vec![watch("tt0306414", Some(1), Some(1))];
        let mut already = watch("tt0903747", None, None);
        already.favorite = Some(true);
        out.push(already);
        merge_favorites(&mut out, &[fav_ids("tt0306414")]);
        assert_eq!(out[0].favorite, None);
        // Not in Trakt's list: a local favorite is left alone (additive only).
        assert_eq!(out[1].favorite, Some(true));
        let appended = out
            .iter()
            .find(|w| {
                w.season
                    .is_none()
                    && w.ids
                        .imdb
                        .as_ref()
                        .map(|s| s.as_str())
                        == Some("tt0306414")
            })
            .expect("show-level favorite state appended");
        assert_eq!(appended.favorite, Some(true));
    }

    #[test]
    fn stored_tokens_round_trip_through_secret() {
        let token = TokenResponse {
            access_token: "at".into(),
            token_type: "bearer".into(),
            expires_in: 60,
            refresh_token: "rt".into(),
            scope: "public".into(),
            created_at: 1,
        };
        let creds = StoredTokens::from(token)
            .into_creds()
            .unwrap();
        let stored = StoredTokens::from_creds(&creds).unwrap();
        assert_eq!(stored.access_token, "at");
        assert_eq!(stored.refresh_token, "rt");
    }
}
