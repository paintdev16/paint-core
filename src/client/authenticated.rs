use std::collections::HashSet;
use std::fmt::Write;
use std::sync::{Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use reqwest::RequestBuilder;
use reqwest::header::{AUTHORIZATION, COOKIE, HeaderMap, HeaderValue};
use ring::digest::{Context, SHA1_FOR_LEGACY_USE_ONLY};
use serde_json::{Value, json};

use super::{Client, MUSIC_ORIGIN, Operation};
use crate::auth::{SessionError, SessionLease};
use crate::library::{
    FavoriteStatus, FavoriteTracks, HistoryPageData, PlaybackHistory, PlaylistAppend,
    PlaylistAppendOutcome, PlaylistDeletion, PlaylistEntries, PlaylistMetadataEdit, PlaylistMove,
    PlaylistPrivacy, PlaylistRemoval, PlaylistSummary, PlaylistTracks, SavedPlaylists,
    TrackPageData,
};
use crate::{
    CatalogSearchPage, Error, HomePage, PlaylistContinuation, PublicPlaylist, PublicPlaylistPage,
    RadioSource, RequestError, SearchCategory, public_playlist_id,
};

mod library_actions;
mod library_collections;
pub use library_collections::{
    LibraryAlbum, LibraryArtist, LibraryCollectionCursor, LibraryCollectionItem,
    LibraryCollectionKind, LibraryCollectionPage, LibraryEpisodeRemoval, LibrarySavedEpisode,
    LibrarySong, LibrarySongAction, LibrarySongActions, LibrarySortMenu, LibrarySortOption,
    UploadedSong,
};
mod personal_radio;
mod playback_history_report;
pub use personal_radio::{PersonalRadioContinuation, PersonalRadioPage};
mod playlist_collaboration;
mod playlist_cover;
mod playlist_import;
mod taste_profile;
mod uploads;

pub use taste_profile::{TasteArtist, TasteProfile};
mod playlist_history;
pub use playlist_history::{PlaylistVoting, SearchHistorySuggestion};

#[derive(Clone, Copy)]
enum UnauthorizedPolicy {
    ExpireSession,
    PreserveSession,
}

// The library grid's playlist filter, sent by the WEB_REMIX client as a continuation.
const SAVED_PLAYLISTS: &str =
    "4qmFsgIrEhdGRW11c2ljX2xpa2VkX3BsYXlsaXN0cxoQZ2dNR0tnUUlBQkFCb0FZQg%3D%3D";
const MAX_PLAYLIST_PAGES: usize = 100;
const MAX_HOME_PAGES: usize = 100;
const COOKIE_SCHEMES: [(&str, &str); 3] = [
    ("SAPISID", "SAPISIDHASH"),
    ("__Secure-1PAPISID", "SAPISID1PHASH"),
    ("__Secure-3PAPISID", "SAPISID3PHASH"),
];

#[derive(Debug, thiserror::Error)]
pub enum AuthenticatedError {
    #[error(transparent)]
    Session(#[from] SessionError),
    #[error(transparent)]
    Request(#[from] Error),
    #[error("la credencial de YouTube Music es inválida")]
    InvalidCredential,
    #[error("el reloj del sistema no permite autenticar la solicitud")]
    Clock,
    #[error("YouTube Music rechazó la sesión")]
    Rejected,
    #[error("la paginación de playlists de YouTube Music no terminó")]
    PlaylistPagination,
    #[error("YouTube Music no confirmó la operación de playlist")]
    PlaylistMutationRejected,
    #[error("YouTube Music rechazó la gestión de música subida")]
    UploadRejected,
}

/// Profile metadata for the active Google account or brand channel returned by
/// `account/account_menu` (`activeAccountHeaderRenderer`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountProfile {
    pub name: Option<String>,
    pub handle: Option<String>,
    pub photo_url: Option<String>,
    pub email: Option<String>,
}

/// A Google account or brand channel returned by `account/accounts_list`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountChannel {
    pub name: String,
    pub handle: Option<String>,
    pub has_channel: bool,
    pub page_id: Option<String>,
    pub photo_url: Option<String>,
}

fn generate_cache_id() -> String {
    let mut bytes = [0u8; 16];
    let rng = ring::rand::SystemRandom::new();
    if ring::rand::SecureRandom::fill(&rng, &mut bytes).is_err() {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let seq = NEXT_CACHE_ID_FALLBACK.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        bytes[..8].copy_from_slice(&nanos.to_le_bytes()[..8]);
        bytes[8..].copy_from_slice(&seq.to_le_bytes());
    }
    let mut hex = String::with_capacity(32);
    for b in bytes {
        write!(hex, "{b:02x}").expect("writing to String cannot fail");
    }
    hex
}

static NEXT_CACHE_ID_FALLBACK: std::sync::atomic::AtomicU64 =
    std::sync::atomic::AtomicU64::new(1);

#[cfg(feature = "native-youtube")]
static NEXT_SESSION_UID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);

/// YouTube Music requests bound to one revocable account activation.
pub struct AuthenticatedClient {
    client: Client,
    session: SessionLease,
    #[cfg(feature = "native-youtube")]
    stream_cache_owner: std::sync::Arc<()>,
    #[cfg(feature = "native-youtube")]
    session_uid: u64,
    #[cfg(feature = "native-youtube")]
    visitor_data: Mutex<Option<String>>,
    #[cfg(feature = "native-youtube")]
    last_cookie_rotation: Mutex<Option<std::time::Instant>>,
    #[cfg(feature = "native-youtube")]
    rotation_in_flight: std::sync::atomic::AtomicBool,
    cookie: Mutex<HeaderValue>,
    cookie_dirty: std::sync::atomic::AtomicBool,
    session_index: HeaderValue,
    page_id: Option<HeaderValue>,
    page_id_raw: Option<String>,
    cache_id: String,
    user_id: Mutex<Option<String>>,
}

impl Client {
    /// Uses cookies supplied by the caller for the same account as `session`.
    /// Pass zero for the default account and omit `page_id` for a personal channel.
    pub fn authenticated(
        &self,
        session: SessionLease,
        cookie: &[u8],
        session_index: u32,
        page_id: Option<&str>,
    ) -> Result<AuthenticatedClient, AuthenticatedError> {
        if !self.remote {
            return Err(
                Error::InvalidConfig("la sesión requiere el origen de YouTube Music").into(),
            );
        }
        AuthenticatedClient::build(self, session, cookie, session_index, page_id)
    }
}

impl AuthenticatedClient {
    #[cfg(test)]
    pub(crate) fn build_for_test(
        client: &Client,
        session: SessionLease,
        cookie: &[u8],
        session_index: u32,
        page_id: Option<&str>,
    ) -> Result<Self, AuthenticatedError> {
        Self::build(client, session, cookie, session_index, page_id)
    }

    pub(super) fn build(
        client: &Client,
        session: SessionLease,
        cookie: &[u8],
        session_index: u32,
        page_id: Option<&str>,
    ) -> Result<Self, AuthenticatedError> {
        session.validate()?;
        let mut cookie =
            HeaderValue::from_bytes(cookie).map_err(|_| AuthenticatedError::InvalidCredential)?;
        let text = cookie
            .to_str()
            .map_err(|_| AuthenticatedError::InvalidCredential)?;
        if !COOKIE_SCHEMES
            .iter()
            .any(|(name, _)| cookie_value(text, name).is_some())
        {
            return Err(AuthenticatedError::InvalidCredential);
        }
        cookie.set_sensitive(true);
        let page_id_raw = page_id.map(str::to_owned);
        let page_id = page_id
            .map(validate_page_id_header)
            .transpose()?;
        Ok(Self {
            client: Client {
                http: client.http.clone(),
                base_url: client.base_url.clone(),
                context: client.context.clone(),
                remote: true,
                catalog_cache: None,
                metrics: Default::default(),
            },
            session,
            #[cfg(feature = "native-youtube")]
            stream_cache_owner: std::sync::Arc::new(()),
            #[cfg(feature = "native-youtube")]
            session_uid: NEXT_SESSION_UID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            #[cfg(feature = "native-youtube")]
            visitor_data: Mutex::new(client.context.visitor_data.clone()),
            #[cfg(feature = "native-youtube")]
            last_cookie_rotation: Mutex::new(None),
            #[cfg(feature = "native-youtube")]
            rotation_in_flight: std::sync::atomic::AtomicBool::new(false),
            cookie: Mutex::new(cookie),
            cookie_dirty: std::sync::atomic::AtomicBool::new(false),
            session_index: HeaderValue::from(session_index),
            page_id,
            page_id_raw,
            cache_id: generate_cache_id(),
            user_id: Mutex::new(None),
        })
    }

    pub(crate) fn cache_id(&self) -> &str {
        &self.cache_id
    }

    pub(crate) fn page_id(&self) -> Option<&str> {
        self.page_id_raw.as_deref()
    }

    pub(crate) fn user_id(&self) -> Option<String> {
        self.user_id
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    #[cfg(feature = "native-youtube")]
    pub(crate) fn set_visitor_data(&self, visitor_data: Option<String>) {
        let clean = visitor_data.filter(|v| {
            !v.is_empty() && v.len() <= 4096 && v.bytes().all(|b| b.is_ascii_graphic())
        });
        *self
            .visitor_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = clean;
    }

    #[cfg(feature = "native-youtube")]
    pub(crate) fn visitor_data(&self) -> Option<String> {
        self.visitor_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Returns a handle for the same sign-in acting as another channel (`None`: account's own),
    /// matching `grapedjuice/aeri`'s `Session::on_channel`.
    pub(crate) fn on_channel(&self, page_id: Option<&str>) -> Result<Self, AuthenticatedError> {
        self.session.validate()?;
        let page_id_raw = page_id.map(str::to_owned);
        let page_id_header = page_id.map(validate_page_id_header).transpose()?;
        let cookie = self
            .cookie
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let dirty = self.cookie_dirty.load(std::sync::atomic::Ordering::Acquire);
        let user_id = self.user_id();
        #[cfg(feature = "native-youtube")]
        let visitor_data = self.visitor_data();
        #[cfg(feature = "native-youtube")]
        let last_rotation = *self
            .last_cookie_rotation
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(Self {
            client: Client {
                http: self.client.http.clone(),
                base_url: self.client.base_url.clone(),
                context: self.client.context.clone(),
                remote: true,
                catalog_cache: None,
                metrics: Default::default(),
            },
            session: self.session.clone(),
            #[cfg(feature = "native-youtube")]
            stream_cache_owner: std::sync::Arc::new(()),
            #[cfg(feature = "native-youtube")]
            session_uid: NEXT_SESSION_UID.fetch_add(1, std::sync::atomic::Ordering::Relaxed),
            #[cfg(feature = "native-youtube")]
            visitor_data: Mutex::new(visitor_data),
            #[cfg(feature = "native-youtube")]
            last_cookie_rotation: Mutex::new(last_rotation),
            #[cfg(feature = "native-youtube")]
            rotation_in_flight: std::sync::atomic::AtomicBool::new(false),
            cookie: Mutex::new(cookie),
            cookie_dirty: std::sync::atomic::AtomicBool::new(dirty),
            session_index: self.session_index.clone(),
            page_id: page_id_header,
            page_id_raw,
            cache_id: self.cache_id.clone(),
            user_id: Mutex::new(user_id),
        })
    }

    /// Lists the Google account's own channel and its brand channels via
    /// `account/accounts_list`, called **without** `X-Goog-PageId` so a broken brand
    /// channel can never hide the switcher (matching `grapedjuice/aeri`).
    pub async fn account_channels(
        &self,
    ) -> Result<(Option<String>, Vec<AccountChannel>), AuthenticatedError> {
        let request = self
            .client
            .music_request("/youtubei/v1/account/accounts_list", json!({}), &[]);
        let (body, _) = self
            .send_authenticated_request_with_scope(
                request,
                UnauthorizedPolicy::ExpireSession,
                false,
            )
            .await?;
        let value = self.authenticated_json(&body, UnauthorizedPolicy::ExpireSession)?;
        let (user_id, channels) = parse_account_channels(&value);
        if let Some(ref uid) = user_id {
            *self.user_id.lock().unwrap_or_else(PoisonError::into_inner) = Some(uid.clone());
        }
        Ok((user_id, channels))
    }

    /// Opens a private or public playlist (including personalized mixes such as
    /// `RDTMAK...`, `RDAM...`, `RDCLAK...`, or `VL...`) using this authenticated session.
    ///
    /// For `RD...` mixes, if `browse` returns no tracks or an incompatible payload,
    /// falls back to the authenticated `next` endpoint (watch playlist).
    pub async fn playlist(&self, playlist_id: &str) -> Result<PublicPlaylist, AuthenticatedError> {
        let playlist_id = public_playlist_id(playlist_id.trim()).ok_or(Error::InvalidPlaylistId)?;
        let browse_id = format!("VL{playlist_id}");
        let is_mix = playlist_id.starts_with("RD");

        let browse_result = match self
            .post("/youtubei/v1/browse", json!({ "browseId": browse_id }))
            .await
        {
            Ok(value) => {
                let serialized = value.to_string();
                crate::parser::parse_playlist(serialized.as_bytes(), playlist_id)
                    .map_err(AuthenticatedError::from)
            }
            Err(err) => Err(err),
        };

        match browse_result {
            Ok(playlist) if !playlist.tracks.is_empty() || !is_mix => Ok(playlist),
            Ok(metadata) => {
                let radio = self.mix_via_next(playlist_id).await?;
                Ok(PublicPlaylist {
                    playlist_id: metadata.playlist_id,
                    title: if metadata.title.trim().is_empty() {
                        "Mix".to_owned()
                    } else {
                        metadata.title
                    },
                    author: metadata.author,
                    description: metadata.description,
                    tracks: radio.tracks,
                    thumbnails: metadata.thumbnails,
                    continuation: radio
                        .continuation
                        .map(|cursor| PlaylistContinuation(cursor.token)),
                })
            }
            Err(AuthenticatedError::Rejected) | Err(AuthenticatedError::Session(_)) => {
                browse_result
            }
            Err(err) if is_mix && is_mix_browse_fallback_error(&err) => {
                let radio = self.mix_via_next(playlist_id).await?;
                Ok(PublicPlaylist {
                    playlist_id: playlist_id.to_owned(),
                    title: "Mix".to_owned(),
                    author: None,
                    description: None,
                    tracks: radio.tracks,
                    thumbnails: Vec::new(),
                    continuation: radio
                        .continuation
                        .map(|cursor| PlaylistContinuation(cursor.token)),
                })
            }
            Err(err) => Err(err),
        }
    }

    async fn mix_via_next(
        &self,
        playlist_id: &str,
    ) -> Result<crate::RadioPage, AuthenticatedError> {
        let response = self
            .post("/youtubei/v1/next", json!({ "playlistId": playlist_id }))
            .await?;
        let source = RadioSource {
            video_id: None,
            playlist_id: playlist_id.to_owned(),
            params: None,
        };
        Ok(crate::parser::parse_radio_response(&response, &source)?)
    }

    /// Loads the next page of an authenticated playlist or mix continuation.
    pub async fn next_playlist_page(
        &self,
        cursor: &PlaylistContinuation,
    ) -> Result<PublicPlaylistPage, AuthenticatedError> {
        if cursor.0.trim().is_empty() {
            return Err(Error::InvalidConfig("indica una continuación").into());
        }
        let response = self.continue_browse(&cursor.0).await?;
        let serialized = response.to_string();
        match crate::parser::parse_playlist_page(serialized.as_bytes()) {
            Ok(page) => Ok(page),
            Err(Error::Compatibility) => {
                let next = self
                    .post("/youtubei/v1/next", json!({ "continuation": cursor.0 }))
                    .await?;
                let source = RadioSource {
                    video_id: None,
                    playlist_id: String::new(),
                    params: None,
                };
                let radio = crate::parser::parse_radio_response(&next, &source)?;
                Ok(PublicPlaylistPage {
                    tracks: radio.tracks,
                    continuation: radio.continuation.map(|c| PlaylistContinuation(c.token)),
                })
            }
            Err(err) => Err(err.into()),
        }
    }

    /// Searches the catalog using the signed-in account so results match YouTube Music's ranking.
    pub async fn search_catalog(
        &self,
        query: &str,
        category: SearchCategory,
    ) -> Result<CatalogSearchPage, AuthenticatedError> {
        let query = query.trim();
        if query.is_empty() {
            return Err(Error::EmptyQuery.into());
        }
        let mut input = json!({ "query": query });
        if let Some(params) = super::search_catalog_params(category) {
            input["params"] = json!(params);
        }
        let response = self.post("/youtubei/v1/search", input).await?;
        let serialized = response.to_string();
        Ok(crate::parser::parse_catalog_search(
            serialized.as_bytes(),
            category,
        )?)
    }

    /// Gets the signed-in account menu in YouTube Music's JSON format.
    pub async fn account_menu(&self) -> Result<Value, AuthenticatedError> {
        self.post("/youtubei/v1/account/account_menu", json!({}))
            .await
    }

    /// Reads the active account/channel name, handle, highest-res photo URL, and optional
    /// email from `account/account_menu` (`activeAccountHeaderRenderer`), matching `grapedjuice/aeri`.
    pub async fn account_profile(&self) -> Result<AccountProfile, AuthenticatedError> {
        let menu = self.account_menu().await?;
        Ok(parse_account_profile(&menu).unwrap_or(AccountProfile {
            name: None,
            handle: None,
            photo_url: None,
            email: None,
        }))
    }

    /// Loads the authenticated home, including every continuation page.
    pub async fn home(&self, params: Option<&str>) -> Result<HomePage, AuthenticatedError> {
        let mut first_page = json!({ "browseId": "FEmusic_home" });
        if let Some(params) = params {
            first_page["params"] = json!(params);
        }
        let (mut home, mut continuation) = crate::parser::parse_home_page(
            self.post("/youtubei/v1/browse", first_page)
                .await?
                .to_string()
                .as_bytes(),
        )?;
        let mut seen = HashSet::new();
        while let Some(token) = continuation {
            if seen.len() >= MAX_HOME_PAGES || !seen.insert(token.clone()) {
                return Err(AuthenticatedError::PlaylistPagination);
            }
            let response = self.continue_browse(&token).await?;
            let serialized = response.to_string();
            let (next_page, next) = match crate::parser::parse_home_page(serialized.as_bytes()) {
                Ok(parsed) => parsed,
                // YouTube Music may return an empty tab shell (without `content` or
                // `sectionListContinuation`) when no more home continuations exist.
                Err(Error::Compatibility)
                    if !home.sections.is_empty() || !home.chips.is_empty() =>
                {
                    break;
                }
                Err(err) => return Err(err.into()),
            };
            home.sections.extend(next_page.sections);
            continuation = next;
        }
        Ok(home)
    }

    /// Loads a page of the rich authenticated Home Feed, optionally using filter `params`
    /// or a `continuation` token for progressive loading.
    ///
    /// When loading the initial page (`continuation == None`) and YouTube Music returns
    /// only 1-3 sections with a continuation token available, performs at most one safe
    /// continuation hop (deduplicating sections and ignoring hop errors) so the first
    /// view of "Para ti" is not nearly empty.
    pub async fn home_feed_page(
        &self,
        params: Option<&str>,
        continuation: Option<&str>,
    ) -> Result<crate::HomeFeedPage, AuthenticatedError> {
        const MIN_INITIAL_SECTIONS: usize = 4;
        let is_initial = continuation.is_none_or(|t| t.trim().is_empty());
        let response = if let Some(token) = continuation.filter(|t| !t.trim().is_empty()) {
            self.continue_browse(token).await?
        } else {
            let mut body = json!({ "browseId": "FEmusic_home" });
            if let Some(params) = params.filter(|p| !p.trim().is_empty()) {
                body["params"] = json!(params);
            }
            self.post("/youtubei/v1/browse", body).await?
        };
        let (mut page, _) = crate::parser::parse_rich_home_page(response.to_string().as_bytes())?;

        if is_initial
            && page.sections.len() < MIN_INITIAL_SECTIONS
            && let Some(token) = page.continuation.clone()
        {
            #[cfg(feature = "native-youtube")]
            let next_res = tokio::time::timeout(
                std::time::Duration::from_secs(4),
                self.continue_browse(&token),
            )
            .await
            .ok()
            .and_then(Result::ok);
            #[cfg(not(feature = "native-youtube"))]
            let next_res = self.continue_browse(&token).await.ok();

            if let Some(next_value) = next_res
                && let Ok((next_page, next_token)) =
                    crate::parser::parse_rich_home_page(next_value.to_string().as_bytes())
            {
                let mut seen_ids: HashSet<String> =
                    page.sections.iter().map(|s| s.id.clone()).collect();
                let mut seen_sigs: HashSet<(Option<String>, Option<String>)> = page
                    .sections
                    .iter()
                    .map(|s| {
                        (
                            s.title.clone(),
                            s.items.first().map(|i| i.row.hit.dedup_key().1.to_owned()),
                        )
                    })
                    .collect();
                for section in next_page.sections {
                    let sig = (
                        section.title.clone(),
                        section
                            .items
                            .first()
                            .map(|i| i.row.hit.dedup_key().1.to_owned()),
                    );
                    if seen_ids.insert(section.id.clone()) && seen_sigs.insert(sig) {
                        page.sections.push(section);
                    }
                }
                page.continuation = next_token.filter(|next| next != &token);
            }
        }

        Ok(page)
    }

    /// Loads the full rich authenticated Home Feed including continuations.
    pub async fn home_feed(
        &self,
        params: Option<&str>,
    ) -> Result<crate::HomeFeedPage, AuthenticatedError> {
        let mut first_page = json!({ "browseId": "FEmusic_home" });
        if let Some(params) = params.filter(|p| !p.trim().is_empty()) {
            first_page["params"] = json!(params);
        }
        let (mut home, mut continuation) = crate::parser::parse_rich_home_page(
            self.post("/youtubei/v1/browse", first_page)
                .await?
                .to_string()
                .as_bytes(),
        )?;
        let mut seen = HashSet::new();
        while let Some(token) = continuation {
            if seen.len() >= MAX_HOME_PAGES || !seen.insert(token.clone()) {
                return Err(AuthenticatedError::PlaylistPagination);
            }
            let response = self.continue_browse(&token).await?;
            let (next_page, next) =
                match crate::parser::parse_rich_home_page(response.to_string().as_bytes()) {
                    Ok(parsed) => parsed,
                    Err(Error::Compatibility)
                        if !home.sections.is_empty() || !home.chips.is_empty() =>
                    {
                        break;
                    }
                    Err(err) => return Err(err.into()),
                };
            home.sections.extend(next_page.sections);
            continuation = next;
        }
        home.continuation = None;
        Ok(home)
    }

    /// Opens an account browse page in YouTube Music's JSON format.
    pub async fn browse(
        &self,
        browse_id: &str,
        params: Option<&str>,
    ) -> Result<Value, AuthenticatedError> {
        if browse_id.trim().is_empty() {
            return Err(Error::InvalidConfig("indica un ID de exploración").into());
        }
        let mut input = json!({ "browseId": browse_id });
        if let Some(params) = params {
            input["params"] = json!(params);
        }
        self.post("/youtubei/v1/browse", input).await
    }

    /// Loads the next browse page with its server-provided continuation token.
    pub async fn continue_browse(&self, token: &str) -> Result<Value, AuthenticatedError> {
        if token.trim().is_empty() {
            return Err(Error::InvalidConfig("indica una continuación").into());
        }
        self.post("/youtubei/v1/browse", json!({ "continuation": token }))
            .await
    }

    /// Loads the saved playlist summaries used by `library::SavedPlaylists`.
    pub async fn saved_playlists(&self) -> Result<Vec<PlaylistSummary>, AuthenticatedError> {
        let mut response = self.continue_browse(SAVED_PLAYLISTS).await?;
        let mut seen_tokens = HashSet::from([SAVED_PLAYLISTS.to_owned()]);
        let mut seen_playlists = HashSet::new();
        let mut playlists = Vec::new();
        loop {
            let (items, next) = playlist_grid(&response)?;
            playlists.extend(
                items
                    .iter()
                    .filter_map(playlist_summary)
                    .filter(|item| seen_playlists.insert(item.browse_id.clone())),
            );
            let Some(next) = next else {
                return Ok(playlists);
            };
            if seen_tokens.len() == MAX_PLAYLIST_PAGES || !seen_tokens.insert(next.to_owned()) {
                return Err(AuthenticatedError::PlaylistPagination);
            }
            response = self.continue_browse(next).await?;
        }
    }

    /// Loads only playlists that the active account can add tracks to via YouTube Music's
    /// `get_add_to_playlist` endpoint, excluding system lists (`WL`, `LM`, `LL`, `SE`, `SS`).
    pub async fn editable_playlists(
        &self,
        video_id: &str,
    ) -> Result<Vec<PlaylistSummary>, AuthenticatedError> {
        if !crate::is_youtube_video_id(video_id) {
            return Err(Error::InvalidConfig("el videoId no es válido").into());
        }
        let response = self
            .post(
                "/youtubei/v1/playlist/get_add_to_playlist",
                json!({
                    "videoIds": [video_id],
                    "excludeWatchLater": true,
                }),
            )
            .await?;
        let mut seen = HashSet::new();
        let mut playlists = Vec::new();
        collect_add_to_playlist_options(&response, &mut seen, &mut playlists);
        Ok(playlists)
    }

    /// Creates a private playlist and returns YouTube Music's confirmed playlist ID.
    pub async fn create_playlist(
        &self,
        title: &str,
    ) -> Result<PlaylistSummary, AuthenticatedError> {
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 150 {
            return Err(Error::InvalidConfig("indica un título válido para la playlist").into());
        }
        let response = self
            .post(
                "/youtubei/v1/playlist/create",
                json!({"title": title, "description": "", "privacyStatus": "PRIVATE"}),
            )
            .await?;
        let browse_id = response["playlistId"]
            .as_str()
            .filter(|id| crate::public_playlist_id(id).is_some())
            .ok_or(AuthenticatedError::PlaylistMutationRejected)?;
        Ok(PlaylistSummary {
            browse_id: browse_id.to_owned(),
            title: title.to_owned(),
        })
    }

    /// Renames a playlist and returns the server-confirmed summary.
    pub async fn rename_playlist(
        &self,
        browse_id: &str,
        title: &str,
    ) -> Result<PlaylistSummary, AuthenticatedError> {
        validate_playlist_id(browse_id)?;
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 150 {
            return Err(Error::InvalidConfig("indica un título válido para la playlist").into());
        }
        let response = self
            .post(
                "/youtubei/v1/browse/edit_playlist",
                json!({"playlistId": browse_id, "actions": [
                    {"action": "ACTION_SET_PLAYLIST_NAME", "playlistName": title}
                ]}),
            )
            .await?;
        require_mutation_success(&response)?;
        Ok(PlaylistSummary {
            browse_id: browse_id.to_owned(),
            title: title.to_owned(),
        })
    }

    /// Changes the supplied description and visibility on a playlist owned by the account.
    pub async fn edit_playlist_metadata(
        &self,
        playlist_id: &str,
        edit: PlaylistMetadataEdit<'_>,
    ) -> Result<(), AuthenticatedError> {
        let id = public_playlist_id(playlist_id).ok_or(Error::InvalidPlaylistId)?;
        let mut actions = Vec::new();
        if let Some(description) = edit.description {
            actions.push(json!({
                "action": "ACTION_SET_PLAYLIST_DESCRIPTION",
                "playlistDescription": description,
            }));
        }
        if let Some(privacy) = edit.privacy {
            let privacy = match privacy {
                PlaylistPrivacy::Private => "PRIVATE",
                PlaylistPrivacy::Unlisted => "UNLISTED",
                PlaylistPrivacy::Public => "PUBLIC",
            };
            actions.push(json!({
                "action": "ACTION_SET_PLAYLIST_PRIVACY",
                "playlistPrivacy": privacy,
            }));
        }
        if actions.is_empty() {
            return Err(Error::InvalidConfig("indica qué datos de la playlist cambiar").into());
        }
        let response = self
            .post(
                "/youtubei/v1/browse/edit_playlist",
                json!({"playlistId": id, "actions": actions}),
            )
            .await?;
        if response["status"].as_str() != Some("STATUS_SUCCEEDED") {
            return Err(AuthenticatedError::PlaylistMutationRejected);
        }
        Ok(())
    }

    /// Deletes a playlist only after YouTube Music confirms the exact ID.
    pub async fn delete_playlist(
        &self,
        browse_id: &str,
    ) -> Result<PlaylistDeletion, AuthenticatedError> {
        validate_playlist_id(browse_id)?;
        let response = self
            .post(
                "/youtubei/v1/playlist/delete",
                json!({"playlistId": browse_id}),
            )
            .await?;
        let confirmed = response
            .pointer("/command/commandExecutorCommand/commands")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .find_map(|command| {
                command
                    .pointer("/handlePlaylistDeletionCommand/playlistId")?
                    .as_str()
            });
        if confirmed != Some(browse_id) {
            return Err(AuthenticatedError::PlaylistMutationRejected);
        }
        Ok(PlaylistDeletion {
            browse_id: browse_id.to_owned(),
        })
    }

    /// Adds a song to a playlist using YouTube Music's authenticated edit endpoint.
    pub async fn add_track_to_playlist(
        &self,
        browse_id: &str,
        video_id: &str,
    ) -> Result<(), AuthenticatedError> {
        validate_playlist_id(browse_id)?;
        if !crate::is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        let response = self
            .post(
                "/youtubei/v1/browse/edit_playlist",
                json!({"playlistId": browse_id, "actions": [{
                    "action": "ACTION_ADD_VIDEO", "addedVideoId": video_id,
                    "dedupeOption": "DEDUPE_OPTION_SKIP"
                }]}),
            )
            .await?;
        require_mutation_success(&response)
    }

    /// Removes one playlist occurrence using its opaque `setVideoId`.
    pub async fn remove_playlist_entry(
        &self,
        browse_id: &str,
        video_id: &str,
        entry_id: &str,
    ) -> Result<(), AuthenticatedError> {
        validate_playlist_id(browse_id)?;
        if !crate::is_youtube_video_id(video_id) || entry_id.trim().is_empty() {
            return Err(Error::InvalidConfig("indica una aparición válida de la playlist").into());
        }
        let response = self
            .post(
                "/youtubei/v1/browse/edit_playlist",
                json!({"playlistId": browse_id, "actions": [{
                    "action": "ACTION_REMOVE_VIDEO", "removedVideoId": video_id,
                    "setVideoId": entry_id
                }]}),
            )
            .await?;
        require_mutation_success(&response)
    }

    /// Moves one playlist occurrence before another entry, or to the end.
    pub async fn move_playlist_entry(
        &self,
        browse_id: &str,
        entry_id: &str,
        before_entry_id: Option<&str>,
    ) -> Result<(), AuthenticatedError> {
        validate_playlist_id(browse_id)?;
        if entry_id.trim().is_empty()
            || before_entry_id.is_some_and(|id| id.trim().is_empty() || id == entry_id)
        {
            return Err(Error::InvalidConfig("indica una posición válida para la playlist").into());
        }
        let mut action = json!({"action": "ACTION_MOVE_VIDEO_BEFORE", "setVideoId": entry_id});
        if let Some(before) = before_entry_id {
            action["movedSetVideoIdSuccessor"] = json!(before);
        }
        let response = self
            .post(
                "/youtubei/v1/browse/edit_playlist",
                json!({"playlistId": browse_id, "actions": [action]}),
            )
            .await?;
        require_mutation_success(&response)
    }

    /// Creates a playlist and updates the open saved-playlist view directly.
    pub async fn create_saved_playlist(
        &self,
        playlists: &mut SavedPlaylists,
        title: &str,
    ) -> Result<String, crate::library::LibraryError<AuthenticatedError>> {
        playlists
            .create(title, async |_, title| self.create_playlist(title).await)
            .await
    }

    /// Renames a playlist and updates the open saved-playlist view directly.
    pub async fn rename_saved_playlist(
        &self,
        playlists: &mut SavedPlaylists,
        browse_id: &str,
        title: &str,
    ) -> Result<(), crate::library::LibraryError<AuthenticatedError>> {
        playlists
            .rename(browse_id, title, async |_, browse_id, title| {
                self.rename_playlist(browse_id, title).await
            })
            .await
    }

    /// Deletes a playlist and removes it from the open saved-playlist view.
    pub async fn delete_saved_playlist(
        &self,
        playlists: &mut SavedPlaylists,
        browse_id: &str,
    ) -> Result<(), crate::library::LibraryError<AuthenticatedError>> {
        playlists
            .delete(browse_id, async |_, browse_id| {
                self.delete_playlist(browse_id).await
            })
            .await
    }

    /// Appends a song and invalidates stale pages in the open playlist view.
    pub async fn append_playlist_track(
        &self,
        playlist: &mut PlaylistTracks,
        video_id: &str,
    ) -> Result<PlaylistAppendOutcome, crate::library::LibraryError<AuthenticatedError>> {
        playlist
            .append_track(video_id, async |_, browse_id, video_id| {
                self.add_track_to_playlist(browse_id, video_id).await?;
                Ok(PlaylistAppend {
                    browse_id: browse_id.to_owned(),
                    first_page: None,
                })
            })
            .await
    }

    /// Removes an exact occurrence and invalidates stale pages in the open view.
    pub async fn remove_playlist_entry_from_view(
        &self,
        playlist: &mut PlaylistEntries,
        video_id: &str,
        entry_id: &str,
    ) -> Result<PlaylistAppendOutcome, crate::library::LibraryError<AuthenticatedError>> {
        playlist
            .remove_entry(entry_id, async |_, browse_id, entry_id| {
                self.remove_playlist_entry(browse_id, video_id, entry_id)
                    .await?;
                Ok(PlaylistRemoval {
                    browse_id: browse_id.to_owned(),
                    entry_id: entry_id.to_owned(),
                    first_page: None,
                })
            })
            .await
    }

    /// Moves an exact occurrence and invalidates stale pages in the open view.
    pub async fn move_playlist_entry_in_view(
        &self,
        playlist: &mut PlaylistEntries,
        entry_id: &str,
        before_entry_id: Option<&str>,
    ) -> Result<PlaylistAppendOutcome, crate::library::LibraryError<AuthenticatedError>> {
        playlist
            .move_entry(
                entry_id,
                before_entry_id,
                async |_, browse_id, entry_id, before| {
                    self.move_playlist_entry(browse_id, entry_id, before)
                        .await?;
                    Ok(PlaylistMove {
                        browse_id: browse_id.to_owned(),
                        entry_id: entry_id.to_owned(),
                        before_entry_id: before.map(str::to_owned),
                        first_page: None,
                    })
                },
            )
            .await
    }

    /// Opens the typed library view using this client's own activation.
    pub async fn load_saved_playlists(
        &self,
    ) -> Result<SavedPlaylists, crate::library::LibraryError<AuthenticatedError>> {
        SavedPlaylists::load(self.session.clone(), async |_| self.saved_playlists().await).await
    }

    /// Reads one page of the account's liked songs. Continue using the server cursor.
    pub async fn favorite_tracks_page(
        &self,
        continuation: Option<&str>,
    ) -> Result<TrackPageData, AuthenticatedError> {
        let (tracks, continuation) = if let Some(cursor) = continuation {
            let response = self.continue_browse(cursor).await?;
            let page = crate::parser::parse_playlist_page(response.to_string().as_bytes())?;
            (page.tracks, page.continuation)
        } else {
            let mut response = self.browse("VLLM", None).await?;
            // An empty liked playlist can contain a shelf without a contents field.
            if let Some(shelf) = response
                .pointer_mut("/contents/twoColumnBrowseResultsRenderer/secondaryContents/sectionListRenderer/contents")
                .and_then(Value::as_array_mut)
                .and_then(|sections| sections.iter_mut().find_map(|section| {
                    section.get_mut("musicPlaylistShelfRenderer")
                }))
                .and_then(Value::as_object_mut)
            {
                shelf.entry("contents").or_insert_with(|| json!([]));
            }
            let page = crate::parser::parse_playlist(response.to_string().as_bytes(), "LM")?;
            (page.tracks, page.continuation)
        };
        Ok(TrackPageData {
            tracks,
            continuation: continuation.map(|cursor| cursor.0),
        })
    }

    /// Loads the account's liked songs as a session-bound library view.
    pub async fn load_favorite_tracks(
        &self,
    ) -> Result<FavoriteTracks, crate::library::LibraryError<AuthenticatedError>> {
        FavoriteTracks::load(self.session.clone(), async |_, cursor| {
            self.favorite_tracks_page(cursor).await
        })
        .await
    }

    /// Loads the next liked-songs page while preserving its session binding.
    pub async fn next_favorite_tracks(
        &self,
        page: &FavoriteTracks,
    ) -> Result<Option<FavoriteTracks>, crate::library::LibraryError<AuthenticatedError>> {
        page.next_page(async |session, cursor| {
            if !self.session.matches(session) {
                return Err(SessionError::DifferentSession.into());
            }
            self.favorite_tracks_page(cursor).await
        })
        .await
    }

    /// Reads one page of the account's playback history.
    pub async fn history_page(
        &self,
        continuation: Option<&str>,
    ) -> Result<HistoryPageData, AuthenticatedError> {
        let page = self.history_occurrences_page(continuation).await?;
        Ok(HistoryPageData {
            entries: page
                .occurrences
                .into_iter()
                .map(|occurrence| occurrence.entry)
                .collect(),
            continuation: page.continuation,
        })
    }

    /// Loads playback history as a session-bound library view.
    pub async fn load_playback_history(
        &self,
    ) -> Result<PlaybackHistory, crate::library::LibraryError<AuthenticatedError>> {
        PlaybackHistory::load(self.session.clone(), async |_, cursor| {
            self.history_page(cursor).await
        })
        .await
    }

    /// Loads the next history page while preserving its session binding.
    pub async fn next_playback_history(
        &self,
        page: &PlaybackHistory,
    ) -> Result<Option<PlaybackHistory>, crate::library::LibraryError<AuthenticatedError>> {
        page.next_page(async |session, cursor| {
            if !self.session.matches(session) {
                return Err(SessionError::DifferentSession.into());
            }
            self.history_page(cursor).await
        })
        .await
    }

    /// Sends an absolute like status using this authenticated client's activation.
    /// Use it as the provider for library::set_favorite to update confirmed pages.
    pub async fn write_favorite_status(
        &self,
        video_id: &str,
        status: FavoriteStatus,
    ) -> Result<(), AuthenticatedError> {
        if !crate::is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        let path = match status {
            FavoriteStatus::Saved => "/youtubei/v1/like/like",
            FavoriteStatus::Removed => "/youtubei/v1/like/removelike",
        };
        self.post(path, json!({ "target": { "videoId": video_id } }))
            .await?;
        Ok(())
    }

    /// Reads an explicit rating for one track, when the authenticated watch response supplies it.
    pub async fn track_dislike_status(
        &self,
        video_id: &str,
    ) -> Result<Option<bool>, AuthenticatedError> {
        if !crate::is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        let response = self
            .post(
                "/youtubei/v1/next",
                json!({
                    "videoId": video_id,
                    "enablePersistentPlaylistPanel": true,
                    "isAudioOnly": true,
                }),
            )
            .await?;
        Ok(explicit_dislike_status(&response, video_id, false))
    }

    /// Sends or removes a dislike via the same revocable session as the favorite provider.
    pub async fn write_dislike_status(
        &self,
        video_id: &str,
        disliked: bool,
    ) -> Result<(), AuthenticatedError> {
        if !crate::is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        let path = if disliked {
            "/youtubei/v1/like/dislike"
        } else {
            "/youtubei/v1/like/removelike"
        };
        self.post(path, json!({ "target": { "videoId": video_id } }))
            .await?;
        Ok(())
    }

    /// Returns the latest cookie header so the application can persist rotated cookies.
    pub fn cookie_header(&self) -> Result<Vec<u8>, AuthenticatedError> {
        let cookie = self.cookie.lock().unwrap_or_else(PoisonError::into_inner);
        Ok(cookie.as_bytes().to_vec())
    }

    async fn post(&self, path: &str, input: Value) -> Result<Value, AuthenticatedError> {
        self.post_with_unauthorized_policy(path, input, UnauthorizedPolicy::ExpireSession)
            .await
    }

    async fn post_with_unauthorized_policy(
        &self,
        path: &str,
        input: Value,
        unauthorized_policy: UnauthorizedPolicy,
    ) -> Result<Value, AuthenticatedError> {
        self.post_with_query_and_policy(path, input, &[], unauthorized_policy)
            .await
    }

    async fn post_with_query(
        &self,
        path: &str,
        input: Value,
        query: &[(&str, &str)],
    ) -> Result<Value, AuthenticatedError> {
        self.post_with_query_and_policy(path, input, query, UnauthorizedPolicy::ExpireSession)
            .await
    }

    async fn post_with_query_and_policy(
        &self,
        path: &str,
        input: Value,
        query: &[(&str, &str)],
        unauthorized_policy: UnauthorizedPolicy,
    ) -> Result<Value, AuthenticatedError> {
        let request = self.client.music_request(path, input, query);
        let (body, _) = self
            .send_authenticated_request(request, unauthorized_policy)
            .await?;
        self.authenticated_json(&body, unauthorized_policy)
    }

    fn authenticate_request(
        &self,
        request: RequestBuilder,
    ) -> Result<RequestBuilder, AuthenticatedError> {
        self.authenticate_request_with_scope(request, true)
    }

    fn authenticate_request_with_scope(
        &self,
        request: RequestBuilder,
        include_page_id: bool,
    ) -> Result<RequestBuilder, AuthenticatedError> {
        self.session.validate()?;
        let cookie = self
            .cookie
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let mut request = request
            .header("X-Origin", MUSIC_ORIGIN)
            .header(COOKIE, cookie.clone())
            .header(AUTHORIZATION, self.authorization(&cookie)?)
            .header("X-Goog-AuthUser", self.session_index.clone());
        #[cfg(feature = "native-youtube")]
        if let Some(visitor) = self.visitor_data()
            && let Ok(value) = HeaderValue::from_str(&visitor)
        {
            // Use HeaderMap::insert so we overwrite any X-Goog-Visitor-Id already added by
            // Client::post, playlist_cover, or playback_history_report instead of duplicating it.
            let mut built = request
                .build()
                .map_err(|_| AuthenticatedError::InvalidCredential)?;
            built.headers_mut().insert("x-goog-visitor-id", value);
            request = RequestBuilder::from_parts(self.client.http.clone(), built);
        }
        if include_page_id
            && let Some(page_id) = &self.page_id
        {
            request = request.header("X-Goog-PageId", page_id.clone());
        }
        Ok(request)
    }

    async fn send_authenticated_request(
        &self,
        request: RequestBuilder,
        unauthorized_policy: UnauthorizedPolicy,
    ) -> Result<(Vec<u8>, HeaderMap), AuthenticatedError> {
        self.send_authenticated_request_with_scope(request, unauthorized_policy, true)
            .await
    }

    async fn send_authenticated_request_with_scope(
        &self,
        request: RequestBuilder,
        unauthorized_policy: UnauthorizedPolicy,
        include_page_id: bool,
    ) -> Result<(Vec<u8>, HeaderMap), AuthenticatedError> {
        let request = self.authenticate_request_with_scope(request, include_page_id)?;
        // Use the shared status mappings and response size limit, without a catalog cache.
        let response = self
            .client
            .send_request_with_headers(Operation::Playlist, request)
            .await;
        self.session.validate()?;
        let (body, headers) = match response {
            Ok(response) => response,
            Err(RequestError::HttpStatus(401))
                if matches!(unauthorized_policy, UnauthorizedPolicy::ExpireSession) =>
            {
                self.session.mark_expired();
                return Err(AuthenticatedError::Rejected);
            }
            Err(error) => return Err(Error::from(error).into()),
        };
        let _ = self.rotate_cookies(&headers);
        Ok((body, headers))
    }

    fn authenticated_json(
        &self,
        body: &[u8],
        unauthorized_policy: UnauthorizedPolicy,
    ) -> Result<Value, AuthenticatedError> {
        let value: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
        let error_code = value.pointer("/error/code").and_then(Value::as_u64);
        if logged_out(&value)
            || (matches!(unauthorized_policy, UnauthorizedPolicy::ExpireSession)
                && error_code == Some(401))
        {
            self.session.mark_expired();
            return Err(AuthenticatedError::Rejected);
        }
        if let Some(code) = error_code.and_then(|code| u16::try_from(code).ok()) {
            return Err(Error::HttpStatus(code).into());
        }
        Ok(value)
    }

    /// Signs an InnerTube player request with this client's cookies and session headers.
    #[cfg(feature = "native-youtube")]
    pub(crate) fn stream_cache_scope(
        &self,
    ) -> Result<(std::sync::Weak<()>, SessionLease), SessionError> {
        self.session.validate()?;
        Ok((
            std::sync::Arc::downgrade(&self.stream_cache_owner),
            self.session.clone(),
        ))
    }

    #[cfg(feature = "native-youtube")]
    pub(crate) fn session_uid(&self) -> u64 {
        self.session_uid
    }

    #[cfg(feature = "native-youtube")]
    pub(crate) async fn ensure_visitor_data(&self, http: &reqwest::Client) -> Option<String> {
        if let Some(existing) = self
            .visitor_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
        {
            return Some(existing);
        }
        let cookie = self
            .cookie
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let req = http
            .get(format!("{MUSIC_ORIGIN}/"))
            .header(COOKIE, cookie)
            .timeout(std::time::Duration::from_secs(3));
        let resp = req.send().await.ok()?;
        self.rotate_cookies(resp.headers());
        let html = resp.text().await.ok()?;
        let visitor = crate::native_source::extract_visitor_data(&html)?;
        *self
            .visitor_data
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(visitor.clone());
        Some(visitor)
    }

    /// Calls `https://accounts.youtube.com/RotateCookies` at most once every 10 minutes
    /// (unless `force` is `true`), matching `grapedjuice/aeri`:
    /// - Marks `last_cookie_rotation` only AFTER a completed HTTP response so cancelled
    ///   calls never silence rotation for 10 minutes.
    /// - Marks the session expired and returns `Err(AuthenticatedError::Rejected)` on 401.
    #[cfg(feature = "native-youtube")]
    pub(crate) async fn rotate_cookies_endpoint(
        &self,
        http: &reqwest::Client,
        force: bool,
    ) -> Result<bool, AuthenticatedError> {
        const ACCOUNTS: &str = "https://accounts.youtube.com";
        const ROTATE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(10 * 60);
        const ROTATE_UA: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/140.0.0.0 Safari/537.36";

        struct InFlightGuard<'a>(&'a std::sync::atomic::AtomicBool);
        impl Drop for InFlightGuard<'_> {
            fn drop(&mut self) {
                self.0.store(false, std::sync::atomic::Ordering::Release);
            }
        }

        self.session.validate()?;
        if !force {
            let last = self
                .last_cookie_rotation
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(prev) = *last
                && prev.elapsed() < ROTATE_INTERVAL
            {
                return Ok(false);
            }
        }
        if self
            .rotation_in_flight
            .compare_exchange(
                false,
                true,
                std::sync::atomic::Ordering::AcqRel,
                std::sync::atomic::Ordering::Acquire,
            )
            .is_err()
        {
            return Ok(false);
        }
        let _guard = InFlightGuard(&self.rotation_in_flight);

        let cookie = self
            .cookie
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let resp = http
            .post(format!("{ACCOUNTS}/RotateCookies"))
            .header(reqwest::header::USER_AGENT, ROTATE_UA)
            .header(reqwest::header::ORIGIN, ACCOUNTS)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .header(COOKIE, cookie)
            .body(r#"[000,"-0000000000000000000"]"#)
            .timeout(std::time::Duration::from_secs(15))
            .send()
            .await;
        self.session.validate()?;
        match resp {
            Ok(r) => {
                let status = r.status();
                if status == reqwest::StatusCode::UNAUTHORIZED {
                    self.session.mark_expired();
                    crate::android_diag("RotateCookies status=401 session_revoked=true");
                    return Err(AuthenticatedError::Rejected);
                }
                if status.is_success() {
                    let changed = self.rotate_cookies(r.headers());
                    *self
                        .last_cookie_rotation
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner) = Some(std::time::Instant::now());
                    crate::android_diag(&format!(
                        "RotateCookies status={} changed={changed}",
                        status.as_u16()
                    ));
                    Ok(changed)
                } else {
                    crate::android_diag(&format!(
                        "RotateCookies status={} changed=false",
                        status.as_u16()
                    ));
                    Ok(false)
                }
            }
            Err(_) => {
                crate::android_diag("RotateCookies transport error");
                Ok(false)
            }
        }
    }

    #[cfg(feature = "native-youtube")]
    pub(crate) fn sign_player_request(
        &self,
        mut builder: RequestBuilder,
        origin: &str,
    ) -> Result<RequestBuilder, AuthenticatedError> {
        self.session.validate()?;
        let cookie = self
            .cookie
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let authorization = self.authorization_for_origin(&cookie, origin)?;
        builder = builder
            .header(reqwest::header::ORIGIN, origin)
            .header("X-Origin", origin)
            .header(AUTHORIZATION, authorization)
            .header(COOKIE, cookie)
            .header("X-Goog-AuthUser", self.session_index.clone());
        if let Some(page_id) = &self.page_id {
            builder = builder.header("X-Goog-PageId", page_id.clone());
        }
        Ok(builder)
    }

    fn authorization(&self, cookie: &HeaderValue) -> Result<HeaderValue, AuthenticatedError> {
        self.authorization_for_origin(cookie, MUSIC_ORIGIN)
    }

    fn authorization_for_origin(
        &self,
        cookie: &HeaderValue,
        origin: &str,
    ) -> Result<HeaderValue, AuthenticatedError> {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_err(|_| AuthenticatedError::Clock)?
            .as_secs()
            .to_string();
        let cookie = cookie
            .to_str()
            .map_err(|_| AuthenticatedError::InvalidCredential)?;
        let mut signed = String::new();
        for (name, scheme) in COOKIE_SCHEMES {
            let Some(secret) = cookie_value(cookie, name) else {
                continue;
            };
            let mut digest = Context::new(&SHA1_FOR_LEGACY_USE_ONLY);
            for part in [timestamp.as_str(), " ", secret, " ", origin] {
                digest.update(part.as_bytes());
            }
            if !signed.is_empty() {
                signed.push(' ');
            }
            write!(signed, "{scheme} {timestamp}_").expect("writing to String cannot fail");
            for byte in digest.finish().as_ref() {
                write!(signed, "{byte:02x}").expect("writing to String cannot fail");
            }
        }
        let mut header =
            HeaderValue::from_str(&signed).map_err(|_| AuthenticatedError::InvalidCredential)?;
        header.set_sensitive(true);
        Ok(header)
    }

    pub(crate) fn rotate_cookies(&self, headers: &reqwest::header::HeaderMap) -> bool {
        let now_year = 1970
            + SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs()
                / 31_556_952;
        let mut current = self.cookie.lock().unwrap_or_else(PoisonError::into_inner);
        let mut cookies: Vec<(String, String)> = current
            .to_str()
            .unwrap_or_default()
            .split(';')
            .filter_map(|pair| pair.trim().split_once('='))
            .map(|(name, value)| (name.to_owned(), value.to_owned()))
            .collect();
        let mut changed = false;
        for header in headers.get_all(reqwest::header::SET_COOKIE) {
            let Ok(set_cookie) = header.to_str() else {
                continue;
            };
            let mut parts = set_cookie.split(';');
            let Some((raw_name, raw_value)) =
                parts.next().and_then(|pair| pair.trim().split_once('='))
            else {
                continue;
            };
            let name = raw_name.trim();
            let value = raw_value.trim();
            if name.is_empty() || value.is_empty() {
                continue;
            }
            let mut domain_allowed = false;
            let mut path_allowed = true;
            let mut gone = false;
            for attribute in parts.map(str::trim) {
                if let Some((key, attr_val)) = attribute.split_once('=') {
                    match key.trim().to_ascii_lowercase().as_str() {
                        "domain" => {
                            let domain = attr_val
                                .trim()
                                .trim_start_matches('.')
                                .to_ascii_lowercase();
                            domain_allowed =
                                domain == "youtube.com" || domain.ends_with(".youtube.com");
                        }
                        "path" => path_allowed = attr_val.trim() == "/",
                        "max-age" => {
                            if attr_val.trim().parse::<i64>().is_ok_and(|age| age <= 0) {
                                gone = true;
                            }
                        }
                        "expires" => {
                            if attr_val
                                .split(|c: char| !c.is_ascii_digit())
                                .find(|t| t.len() == 4)
                                .and_then(|y| y.parse::<u64>().ok())
                                .is_some_and(|y| y < now_year)
                            {
                                gone = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            if !domain_allowed || !path_allowed || gone {
                continue;
            }
            match cookies.iter_mut().find(|(existing, _)| existing == name) {
                Some((_, existing_value)) if existing_value == value => {}
                Some((_, existing_value)) => {
                    *existing_value = value.to_owned();
                    changed = true;
                }
                None => {
                    cookies.push((name.to_owned(), value.to_owned()));
                    changed = true;
                }
            }
        }
        if changed {
            let serialized = cookies
                .iter()
                .map(|(name, value)| format!("{name}={value}"))
                .collect::<Vec<_>>()
                .join("; ");
            if let Ok(mut updated) = HeaderValue::from_str(&serialized) {
                updated.set_sensitive(true);
                *current = updated;
                self.cookie_dirty
                    .store(true, std::sync::atomic::Ordering::Release);
            } else {
                return false;
            }
        }
        changed
    }

    /// Returns the latest rotated cookie header string once after Google replaces
    /// session cookies via `Set-Cookie`, so the host app can persist it securely.
    #[cfg(feature = "native-youtube")]
    pub(crate) fn take_rotated_cookie(&self) -> Option<String> {
        self.session.validate().ok()?;
        if !self
            .cookie_dirty
            .swap(false, std::sync::atomic::Ordering::AcqRel)
        {
            return None;
        }
        let guard = self.cookie.lock().unwrap_or_else(PoisonError::into_inner);
        guard.to_str().ok().map(str::to_owned)
    }
}

fn validate_page_id_header(id: &str) -> Result<HeaderValue, AuthenticatedError> {
    if id.is_empty()
        || !id.bytes().all(|byte| {
            byte.is_ascii_digit()
                || byte.is_ascii_alphabetic()
                || matches!(byte, b'-' | b'_')
        })
    {
        return Err(AuthenticatedError::InvalidCredential);
    }
    HeaderValue::from_str(id).map_err(|_| AuthenticatedError::InvalidCredential)
}

fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(map) => map
            .get(key)
            .or_else(|| map.values().find_map(|child| find_key(child, key))),
        Value::Array(arr) => arr.iter().find_map(|child| find_key(child, key)),
        _ => None,
    }
}

fn plain_text(node: &Value) -> Option<String> {
    node["simpleText"]
        .as_str()
        .map(str::to_owned)
        .or_else(|| crate::parser::joined_text(node))
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn highest_res_thumbnail_url(node: &Value) -> Option<String> {
    node["thumbnails"]
        .as_array()?
        .iter()
        .rev()
        .find_map(|thumb| {
            let url = thumb["url"].as_str()?.trim();
            (url.starts_with("https://")
                && !url.bytes().any(|b| b.is_ascii_control() || b.is_ascii_whitespace()))
            .then(|| url.to_owned())
        })
}

/// Extracts `name`, `handle`, `photo_url`, and optional `email` from
/// `activeAccountHeaderRenderer` inside `account/account_menu`.
pub(crate) fn parse_account_profile(v: &Value) -> Option<AccountProfile> {
    let header = find_key(v, "activeAccountHeaderRenderer")?;
    let name = plain_text(&header["accountName"]);
    let handle = plain_text(&header["channelHandle"]);
    let photo_url = highest_res_thumbnail_url(&header["accountPhoto"]);
    let email = plain_text(&header["email"]);
    Some(AccountProfile {
        name,
        handle,
        photo_url,
        email,
    })
}

/// Parses `account/accounts_list` matching `grapedjuice/aeri/src/ytm.rs::parse_channels`,
/// returning `(google_datasync_user_id, channels)` with the account's own channel first.
pub(crate) fn parse_account_channels(v: &Value) -> (Option<String>, Vec<AccountChannel>) {
    fn collect_items<'a>(v: &'a Value, out: &mut Vec<&'a Value>) {
        match v {
            Value::Object(map) => {
                for (k, child) in map {
                    if k == "accountItem" {
                        out.push(child);
                    } else {
                        collect_items(child, out);
                    }
                }
            }
            Value::Array(arr) => {
                for child in arr {
                    collect_items(child, out);
                }
            }
            _ => {}
        }
    }
    let plain = |node: &Value| -> Option<String> {
        node["simpleText"]
            .as_str()
            .map(str::to_owned)
            .or_else(|| crate::parser::joined_text(node))
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty())
    };
    let mut found = Vec::new();
    collect_items(v, &mut found);
    let listed: Vec<(bool, Option<String>, AccountChannel)> = found
        .into_iter()
        .filter_map(|item| {
            let tokens = item
                .pointer("/serviceEndpoint/selectActiveIdentityEndpoint/supportedTokens")
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let datasync = tokens
                .iter()
                .find_map(|t| t.pointer("/datasyncIdToken/datasyncIdToken")?.as_str())
                .and_then(|d| d.split_once("||"));
            let page_id = tokens
                .iter()
                .find_map(|t| t.pointer("/pageIdToken/pageId")?.as_str())
                .map(str::to_owned);
            let login = datasync
                .map(|(a, b)| if b.is_empty() { a } else { b })
                .filter(|id| !id.is_empty())
                .map(str::to_owned);
            let handle = plain(&item["channelHandle"])
                .or_else(|| plain(&item["accountByline"]).filter(|b| b.starts_with('@')));
            let has_channel = item["hasChannel"]
                .as_bool()
                .or_else(|| {
                    tokens
                        .iter()
                        .find_map(|t| t.pointer("/accountStateToken/hasChannel")?.as_bool())
                })
                .unwrap_or(true);
            let channel = AccountChannel {
                name: plain(&item["accountName"])?,
                handle,
                has_channel,
                page_id,
                photo_url: highest_res_thumbnail_url(&item["accountPhoto"]),
            };
            Some((
                item["isSelected"].as_bool().unwrap_or(false),
                login,
                channel,
            ))
        })
        .collect();
    let Some(own) = listed
        .iter()
        .position(|(selected, _, channel)| *selected && channel.page_id.is_none())
    else {
        return (None, Vec::new());
    };
    let user_id = listed[own].1.clone();
    let alone = listed
        .iter()
        .filter(|(_, _, channel)| channel.page_id.is_none())
        .count()
        == 1;
    let mut out = vec![listed[own].2.clone()];
    for (_, login, channel) in listed {
        let theirs = match (&user_id, &login) {
            (Some(own_id), Some(other_id)) => own_id == other_id,
            _ => alone,
        };
        if channel.page_id.is_some()
            && theirs
            && !out.iter().any(|existing| existing.page_id == channel.page_id)
        {
            out.push(channel);
        }
    }
    (user_id, out)
}

fn cookie_value<'a>(cookies: &'a str, name: &str) -> Option<&'a str> {
    cookies
        .split(';')
        .filter_map(|pair| pair.trim().split_once('='))
        .find_map(|(key, value)| (key == name && !value.is_empty()).then_some(value))
}

fn validate_playlist_id(browse_id: &str) -> Result<(), AuthenticatedError> {
    if crate::public_playlist_id(browse_id).is_none() {
        return Err(Error::InvalidPlaylistId.into());
    }
    Ok(())
}

fn require_mutation_success(response: &Value) -> Result<(), AuthenticatedError> {
    if response["status"]
        .as_str()
        .is_some_and(|status| !status.contains("SUCCEEDED"))
    {
        return Err(AuthenticatedError::PlaylistMutationRejected);
    }
    Ok(())
}

fn logged_out(value: &Value) -> bool {
    value["responseContext"]["serviceTrackingParams"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|service| service["params"].as_array().into_iter().flatten())
        .any(|param| param["key"] == "logged_in" && param["value"] == "0")
}

fn playlist_grid(value: &Value) -> Result<(&[Value], Option<&str>), Error> {
    let actions = ["onResponseReceivedActions", "onResponseReceivedCommands"];
    for action in actions
        .into_iter()
        .filter_map(|key| value[key].as_array())
        .flatten()
    {
        if let Some(items) = action["appendContinuationItemsAction"]["continuationItems"].as_array()
        {
            return Ok((items, playlist_token(items)));
        }
    }
    let continuation = &value["continuationContents"];
    let sections = continuation["sectionListContinuation"]["contents"].as_array();
    let grid = continuation.get("gridContinuation").or_else(|| {
        sections?
            .iter()
            .find_map(|section| section.get("gridRenderer"))
    });
    let Some(grid) = grid else {
        return sections
            .map(|_| (&[][..], None))
            .ok_or(Error::PlaylistCompatibility);
    };
    let items = grid["items"]
        .as_array()
        .ok_or(Error::PlaylistCompatibility)?;
    let next = grid["continuations"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|entry| {
            entry
                .pointer("/nextContinuationData/continuation")?
                .as_str()
        })
        .filter(|token| !token.is_empty())
        .or_else(|| playlist_token(items));
    Ok((items, next))
}

fn playlist_token(items: &[Value]) -> Option<&str> {
    items
        .iter()
        .filter_map(|item| {
            item.pointer(
                "/continuationItemRenderer/continuationEndpoint/continuationCommand/token",
            )?
            .as_str()
        })
        .find(|token| !token.is_empty())
}

fn playlist_summary(row: &Value) -> Option<PlaylistSummary> {
    let card = &row["musicTwoRowItemRenderer"];
    let browse_id = card
        .pointer("/navigationEndpoint/browseEndpoint/browseId")
        .or_else(|| card.pointer("/title/runs/0/navigationEndpoint/browseEndpoint/browseId"))?
        .as_str()?;
    public_playlist_id(browse_id)?;
    let title = crate::parser::joined_text(&card["title"])?;
    Some(PlaylistSummary {
        browse_id: browse_id.to_owned(),
        title,
    })
}

fn collect_add_to_playlist_options(
    value: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<PlaylistSummary>,
) {
    match value {
        Value::Object(map) => {
            if let Some(option) = map.get("playlistAddToOptionRenderer")
                && let Some(raw_id) = option["playlistId"].as_str()
                && let Some(clean_id) = public_playlist_id(raw_id)
                && !matches!(clean_id, "WL" | "LM" | "LL" | "SE" | "SS")
                && let Some(title) = crate::parser::joined_text(&option["title"])
                && seen.insert(clean_id.to_owned())
            {
                out.push(PlaylistSummary {
                    browse_id: format!("VL{clean_id}"),
                    title,
                });
            }
            for child in map.values() {
                collect_add_to_playlist_options(child, seen, out);
            }
        }
        Value::Array(items) => {
            for item in items {
                collect_add_to_playlist_options(item, seen, out);
            }
        }
        _ => {}
    }
}

fn explicit_dislike_status(value: &Value, video_id: &str, matched_track: bool) -> Option<bool> {
    fn parse(status: Option<&str>) -> Option<bool> {
        match status {
            Some("DISLIKE") => Some(true),
            Some("LIKE" | "INDIFFERENT") => Some(false),
            _ => None,
        }
    }

    match value {
        Value::Object(fields) => fields.iter().find_map(|(name, child)| match name.as_str() {
            "likeButtonRenderer" => {
                let target = child.pointer("/target/videoId").and_then(Value::as_str);
                if target.map_or(matched_track, |target| target == video_id) {
                    parse(child["likeStatus"].as_str())
                } else {
                    None
                }
            }
            "playlistPanelVideoRenderer" => {
                if child["videoId"].as_str() == Some(video_id) {
                    parse(child["likeStatus"].as_str())
                        .or_else(|| explicit_dislike_status(&child["menu"], video_id, true))
                } else {
                    None
                }
            }
            _ => explicit_dislike_status(child, video_id, matched_track),
        }),
        Value::Array(values) => values
            .iter()
            .find_map(|child| explicit_dislike_status(child, video_id, matched_track)),
        _ => None,
    }
}

    fn is_mix_browse_fallback_error(err: &AuthenticatedError) -> bool {
        matches!(
            err,
            AuthenticatedError::Request(Error::Compatibility)
                | AuthenticatedError::Request(Error::HttpStatus(400 | 404))
        )
    }

    #[cfg(test)]
    mod parity_tests {
        use super::*;
        use crate::auth::SessionManager;
        use crate::{ClientConfig, ClientContext};

        fn test_auth(cookie: &[u8]) -> (Client, SessionManager, AuthenticatedClient) {
            let client = Client::new(ClientConfig {
                base_url: "https://music.youtube.com".into(),
                context: ClientContext {
                    client_version: "1.20260707.12.00".into(),
                    language: "en".into(),
                    region: "US".into(),
                    visitor_data: None,
                },
                timeout: std::time::Duration::from_secs(5),
            })
            .unwrap();
            let mut sessions = SessionManager::default();
            sessions
                .activate(
                    "acct-test",
                    SystemTime::now() + std::time::Duration::from_secs(3600),
                )
                .unwrap();
            let lease = sessions.lease().unwrap();
            let auth = AuthenticatedClient::build_for_test(&client, lease, cookie, 0, None).unwrap();
            (client, sessions, auth)
        }

        #[test]
        fn rotate_cookies_ignores_empty_expired_max_age_and_unchanged_values() {
            let (_c, _s, auth) = test_auth(b"SAPISID=abc; SID=123; SIDCC=old");
            let mut headers = HeaderMap::new();
            headers.append(
                reqwest::header::SET_COOKIE,
                "SIDCC=old; Domain=.youtube.com; Path=/".parse().unwrap(),
            );
            headers.append(
                reqwest::header::SET_COOKIE,
                "EMPTY=; Domain=.youtube.com; Path=/".parse().unwrap(),
            );
            headers.append(
                reqwest::header::SET_COOKIE,
                "DEAD=x; Domain=.youtube.com; Path=/; Max-Age=0".parse().unwrap(),
            );
            headers.append(
                reqwest::header::SET_COOKIE,
                "OLD=y; Domain=.youtube.com; Path=/; Expires=Wed, 01 Jan 2020 00:00:00 GMT"
                    .parse()
                    .unwrap(),
            );
            headers.append(
                reqwest::header::SET_COOKIE,
                "OTHER=z; Domain=.example.com; Path=/".parse().unwrap(),
            );
            assert!(!auth.rotate_cookies(&headers));

            let mut fresh = HeaderMap::new();
            fresh.append(
                reqwest::header::SET_COOKIE,
                "SIDCC=new; Domain=.youtube.com; Path=/; Expires=Wed, 01 Jan 2099 00:00:00 GMT"
                    .parse()
                    .unwrap(),
            );
            assert!(auth.rotate_cookies(&fresh));
            let stored = auth
                .cookie
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .to_str()
                .unwrap()
                .to_owned();
            assert!(stored.contains("SIDCC=new"));
            assert!(!stored.contains("DEAD="));
            assert!(!stored.contains("OLD="));
            assert!(!stored.contains("OTHER="));
            #[cfg(feature = "native-youtube")]
            {
                let rotated = auth.take_rotated_cookie().expect("updated cookie");
                assert!(rotated.contains("SIDCC=new"));
                assert!(auth.take_rotated_cookie().is_none());
            }
        }

        #[test]
        fn parses_account_channels_and_switches_channel_keeping_identity() {
            let payload = json!({
                "actions": [{
                    "openPopupAction": {
                        "popup": {
                            "multiPageMenuRenderer": {
                                "sections": [{
                                    "accountSectionListRenderer": {
                                        "contents": [{
                                            "accountItemSectionRenderer": {
                                                "contents": [
                                                    {
                                                        "accountItem": {
                                                            "accountName": {"simpleText": "Personal"},
                                                            "channelHandle": {"simpleText": "@personal"},
                                                            "isSelected": true,
                                                            "serviceEndpoint": {
                                                                "selectActiveIdentityEndpoint": {
                                                                    "supportedTokens": [
                                                                        {"datasyncIdToken": {"datasyncIdToken": "111||"}},
                                                                        {"accountStateToken": {"hasChannel": true}}
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    },
                                                    {
                                                        "accountItem": {
                                                            "accountName": {"simpleText": "Brand"},
                                                            "isSelected": false,
                                                            "serviceEndpoint": {
                                                                "selectActiveIdentityEndpoint": {
                                                                    "supportedTokens": [
                                                                        {"datasyncIdToken": {"datasyncIdToken": "222||111"}},
                                                                        {"pageIdToken": {"pageId": "brand_42"}}
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    },
                                                    {
                                                        "accountItem": {
                                                            "accountName": {"simpleText": "Other Brand"},
                                                            "isSelected": false,
                                                            "serviceEndpoint": {
                                                                "selectActiveIdentityEndpoint": {
                                                                    "supportedTokens": [
                                                                        {"datasyncIdToken": {"datasyncIdToken": "333||999"}},
                                                                        {"pageIdToken": {"pageId": "brand_other"}}
                                                                    ]
                                                                }
                                                            }
                                                        }
                                                    }
                                                ]
                                            }
                                        }]
                                    }
                                }]
                            }
                        }
                    }
                }]
            });
            let (uid, channels) = parse_account_channels(&payload);
            assert_eq!(uid.as_deref(), Some("111"));
            assert_eq!(channels.len(), 2);
            assert_eq!(channels[0].name, "Personal");
            assert_eq!(channels[0].page_id, None);
            assert_eq!(channels[1].name, "Brand");
            assert_eq!(channels[1].page_id.as_deref(), Some("brand_42"));

            let (_c, _s, auth) = test_auth(b"SAPISID=abc; SID=123");
            let brand = auth.on_channel(Some("brand_42")).unwrap();
            assert_eq!(brand.cache_id(), auth.cache_id());
            assert_eq!(brand.page_id(), Some("brand_42"));
            let back = brand.on_channel(None).unwrap();
            assert_eq!(back.page_id(), None);
        }

        #[test]
        fn parses_account_profile_from_account_menu() {
            let menu = json!({
                "actions": [{
                    "openPopupAction": {
                        "popup": {
                            "multiPageMenuRenderer": {
                                "header": {
                                    "activeAccountHeaderRenderer": {
                                        "accountName": {"runs": [{"text": "Ana Pérez"}]},
                                        "channelHandle": {"simpleText": "@anaperez"},
                                        "email": {"simpleText": "ana@example.com"},
                                        "accountPhoto": {
                                            "thumbnails": [
                                                {"url": "https://yt3.ggpht.com/s48.jpg"},
                                                {"url": "https://yt3.ggpht.com/s176.jpg"}
                                            ]
                                        }
                                    }
                                }
                            }
                        }
                    }
                }]
            });
            let profile = parse_account_profile(&menu).expect("profile");
            assert_eq!(profile.name.as_deref(), Some("Ana Pérez"));
            assert_eq!(profile.handle.as_deref(), Some("@anaperez"));
            assert_eq!(profile.email.as_deref(), Some("ana@example.com"));
            assert_eq!(
                profile.photo_url.as_deref(),
                Some("https://yt3.ggpht.com/s176.jpg")
            );
            assert!(parse_account_profile(&json!({})).is_none());
        }
    }
