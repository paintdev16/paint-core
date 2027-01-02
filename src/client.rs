mod authenticated;
#[cfg(test)]
mod authenticated_tests;
pub(crate) mod discovery_catalog;
mod lyrics;
mod metrics;

use std::io;
use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use reqwest::header::{ORIGIN, REFERER};
use reqwest::{RequestBuilder, StatusCode, Url};
use serde::Serialize;
use serde_json::Value;

pub use authenticated::{
    AuthenticatedClient, AuthenticatedError, PlaylistVoting, SearchHistorySuggestion,
};
pub use authenticated::{
    LibraryAlbum, LibraryArtist, LibraryCollectionCursor, LibraryCollectionItem,
    LibraryCollectionKind, LibraryCollectionPage, LibraryEpisodeRemoval, LibrarySavedEpisode,
    LibrarySong, LibrarySongAction, LibrarySongActions, LibrarySortMenu, LibrarySortOption,
    UploadedSong,
};
pub use authenticated::{PersonalRadioContinuation, PersonalRadioPage};
pub use authenticated::{TasteArtist, TasteProfile};
pub use lyrics::{
    BasicRomanizer, BetterLyricsProvider, LrclibLyricsProvider, LyricLine, LyricWord, LyricsError,
    LyricsOffsetStore, LyricsProvider, LyricsRomanizer, LyricsTranslator, NeteaseLyricsProvider,
    SongLyrics, UnisonLyricsProvider, WordSyncedLine, YtMusicLyricsProvider, lyrics_best_parallel,
    lyrics_with_fallback, netease_lyrics_enabled, retime_lyrics, set_netease_lyrics_enabled,
};
pub use metrics::{ClientDiagnostics, ClientOperations, HttpRequestStats, OperationDiagnostics};
use metrics::{Metrics, Operation};

use crate::catalog_cache::{CatalogCache, Disk, Lookup};
use crate::parser::{
    parse_album, parse_album_search, parse_artist, parse_audio_tracks, parse_catalog_search,
    parse_home_page, parse_official_music_videos, parse_playlist, parse_playlist_page, parse_radio,
    parse_search_page, parse_search_suggestions, parse_track_versions,
};
use crate::{
    Album, AlbumSummary, Artist, CatalogCacheConfig, CatalogCacheStats, CatalogSearchPage,
    Continuation, Error, PlaylistContinuation, PublicFeed, PublicFeedContinuation, PublicFeedPage,
    PublicPlaylist, PublicPlaylistPage, RadioContinuation, RadioPage, RequestError, SearchCategory,
    SearchPage, SearchSuggestions, SongCredit, Track, TrackVersions, is_album_browse_id,
    is_catalog_browse_id, is_youtube_video_id, public_playlist_id,
};

pub const MUSIC_ORIGIN: &str = "https://music.youtube.com";
const MUSIC_CLIENT: &str = "WEB_REMIX";
const MUSIC_CLIENT_ID: &str = "67";
const MUSIC_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
const SONGS_FILTER: &str = "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D";
const VIDEOS_FILTER: &str = "EgWKAQIQAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D";
const ALBUMS_FILTER: &str = "EgWKAQIYAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D";
const ARTISTS_FILTER: &str = "EgWKAQIgAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D";
const FEATURED_PLAYLISTS_FILTER: &str = "EgeKAQQoADgBahIQAxAEEAkQDhAKEAUQERAQEBU%3D";
const COMMUNITY_PLAYLISTS_FILTER: &str = "EgeKAQQoAEABahIQAxAEEAkQDhAKEAUQERAQEBU%3D";
const MAX_BODY_BYTES: usize = 4 * 1024 * 1024;
const MAX_ERROR_BODY_BYTES: usize = 16 * 1024;

#[derive(Clone)]
pub struct ClientContext {
    pub client_version: String,
    pub language: String,
    pub region: String,
    pub visitor_data: Option<String>,
}

pub struct ClientConfig {
    pub base_url: String,
    pub context: ClientContext,
    pub timeout: Duration,
}

pub struct Client {
    http: reqwest::Client,
    base_url: Url,
    context: ClientContext,
    remote: bool,
    catalog_cache: Option<CatalogCache>,
    metrics: Arc<Mutex<Metrics>>,
}

pub(super) fn search_catalog_params(category: SearchCategory) -> Option<&'static str> {
    match category {
        SearchCategory::All => None,
        SearchCategory::Songs => Some(SONGS_FILTER),
        SearchCategory::Videos => Some(VIDEOS_FILTER),
        SearchCategory::Artists => Some(ARTISTS_FILTER),
        SearchCategory::Albums => Some(ALBUMS_FILTER),
        SearchCategory::CommunityPlaylists => Some(COMMUNITY_PLAYLISTS_FILTER),
        SearchCategory::FeaturedPlaylists => Some(FEATURED_PLAYLISTS_FILTER),
        SearchCategory::Podcasts => Some("EgWKAQJQAWoMEA4QChADEAQQCRAF"),
        SearchCategory::Episodes => Some("EgWKAQJIAWoMEA4QChADEAQQCRAF"),
    }
}

impl Client {
    /// Reads the web configuration and keeps the result in this client.
    /// The detected version replaces `context.client_version`. An explicit visitor ID takes precedence.
    pub async fn with_web_context(config: ClientConfig) -> Result<Self, Error> {
        Self::build(config)?.read_web_context().await
    }

    /// Reads a fresh web context, sharing the connection pool and request diagnostics.
    /// Use with a client created from a previously detected version. Any configured visitor ID
    /// takes precedence, and the returned client starts without a catalog cache.
    pub async fn refresh_web_context(&self) -> Result<Self, Error> {
        Self {
            http: self.http.clone(),
            base_url: self.base_url.clone(),
            context: self.context.clone(),
            remote: self.remote,
            catalog_cache: None,
            metrics: Arc::clone(&self.metrics),
        }
        .read_web_context()
        .await
    }

    pub fn client_version(&self) -> &str {
        &self.context.client_version
    }

    async fn read_web_context(mut self) -> Result<Self, Error> {
        let bytes = read_with_timeout_retry(
            || async {
                Ok(self
                    .send_request(Operation::WebContext, self.http.get(self.base_url.clone()))
                    .await?)
            },
            Error::WebContextTimeout,
        )
        .await?;
        let parsed = std::str::from_utf8(&bytes)
            .map_err(|_| Error::WebContext)
            .and_then(web_context);
        let (version, visitor_data) = self.inspect_parse(Operation::WebContext, parsed)?;
        self.context.client_version = version;
        if self.context.visitor_data.is_none() {
            self.context.visitor_data = visitor_data;
        }
        Ok(self)
    }

    pub fn new(config: ClientConfig) -> Result<Self, Error> {
        if config.context.client_version.trim().is_empty() {
            return Err(Error::InvalidConfig("indica la versión del cliente"));
        }
        Self::build(config)
    }

    fn build(config: ClientConfig) -> Result<Self, Error> {
        let (base_url, remote) = validate_base_url(&config.base_url)?;
        if config.context.language.trim().is_empty()
            || config.context.region.trim().is_empty()
            || config.timeout.is_zero()
        {
            return Err(Error::InvalidConfig(
                "indica idioma, región y un tiempo límite positivo",
            ));
        }
        let http = reqwest::Client::builder()
            // Music serves a browser-compatibility page when the User-Agent is absent.
            .user_agent(MUSIC_USER_AGENT)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .no_proxy()
            .timeout(config.timeout)
            .build()
            .map_err(|_| Error::Transport)?;
        Ok(Self {
            http,
            base_url,
            context: config.context,
            remote,
            catalog_cache: None,
            metrics: Arc::default(),
        })
    }

    /// Returns local HTTP counters without request data. Cache hits do not count as HTTP attempts.
    pub fn request_stats(&self) -> HttpRequestStats {
        self.metrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .http
    }

    /// Returns a report with counters and timings suitable for local export.
    pub fn diagnostics(&self) -> ClientDiagnostics {
        let metrics = *self.metrics.lock().unwrap_or_else(PoisonError::into_inner);
        ClientDiagnostics {
            schema_version: 1,
            sdk_version: env!("CARGO_PKG_VERSION"),
            http: metrics.http,
            operations: metrics.operations,
            catalog_cache: self.catalog_cache_stats(),
        }
    }

    /// Configures a fresh in-memory cache for audio and official music video searches.
    /// A zero TTL disables caching.
    pub fn with_catalog_cache(mut self, config: CatalogCacheConfig) -> Self {
        self.catalog_cache = (!config.ttl.is_zero()).then(|| CatalogCache::new(config));
        self
    }

    /// Enables memory and disk caching in a dedicated directory owned by this client.
    /// Open the client after its context is known. With zero TTL, both caches are disabled.
    pub fn with_persistent_catalog_cache(
        mut self,
        config: CatalogCacheConfig,
        directory: impl AsRef<Path>,
        max_bytes: NonZeroUsize,
    ) -> io::Result<Self> {
        self.configure_persistent_catalog_cache(config, directory, max_bytes)?;
        Ok(self)
    }

    /// Enables the persistent catalog cache on an existing client.
    /// If the directory cannot be opened, the client remains usable without caching.
    pub fn configure_persistent_catalog_cache(
        &mut self,
        config: CatalogCacheConfig,
        directory: impl AsRef<Path>,
        max_bytes: NonZeroUsize,
    ) -> io::Result<()> {
        if config.ttl.is_zero() {
            self.catalog_cache = None;
            return Ok(());
        }
        // Release any existing directory lock before reconfiguring this client.
        self.catalog_cache = None;
        let disk = Disk::open(
            directory.as_ref(),
            max_bytes,
            [
                self.base_url.as_str(),
                &self.context.client_version,
                &self.context.language,
                &self.context.region,
            ],
            self.context.visitor_data.as_deref(),
        )?;
        self.catalog_cache = Some(CatalogCache::persistent(
            config,
            disk,
            [SONGS_FILTER, VIDEOS_FILTER],
        )?);
        Ok(())
    }

    /// Returns the cache's activity counters and current occupancy when enabled.
    pub fn catalog_cache_stats(&self) -> Option<CatalogCacheStats> {
        self.catalog_cache.as_ref().and_then(CatalogCache::stats)
    }

    /// Invalidates cached results and returns the number of unexpired entries removed.
    /// Counters are kept. Pending requests can finish without repopulating the cache.
    pub fn clear_catalog_cache(&self) -> usize {
        self.catalog_cache.as_ref().map_or(0, CatalogCache::clear)
    }

    pub async fn search_songs(&self, query: &str) -> Result<SearchPage, Error> {
        let bytes = self.search(Operation::Songs, query, SONGS_FILTER).await?;
        self.inspect_parse(Operation::Songs, parse_search_page(&bytes))
    }

    /// Searches the catalog in a single request, optionally restricted to a category.
    pub async fn search_catalog(
        &self,
        query: &str,
        category: SearchCategory,
    ) -> Result<CatalogSearchPage, Error> {
        let params = search_catalog_params(category);
        let bytes = self
            .search_with_filter(Operation::CatalogSearch, query, params)
            .await?;
        self.inspect_parse(
            Operation::CatalogSearch,
            parse_catalog_search(&bytes, category),
        )
    }

    /// Loads a catalog continuation using the category that produced it.
    pub async fn next_catalog_page(
        &self,
        category: SearchCategory,
        cursor: &Continuation,
    ) -> Result<CatalogSearchPage, Error> {
        let bytes = self
            .send(
                Operation::Pagination,
                SearchInput::Next {
                    continuation: &cursor.0,
                },
            )
            .await?;
        self.inspect_parse(
            Operation::Pagination,
            parse_catalog_search(&bytes, category),
        )
    }

    /// Returns anonymous YouTube Music completions for the current search prefix.
    /// Blank input returns an empty result without a network request.
    pub async fn search_suggestions(&self, prefix: &str) -> Result<SearchSuggestions, Error> {
        let input = prefix.trim();
        if input.is_empty() {
            return Ok(SearchSuggestions::default());
        }
        let bytes = self
            .send(Operation::Suggestions, SuggestionInput { input })
            .await?;
        self.inspect_parse(Operation::Suggestions, parse_search_suggestions(&bytes))
    }

    /// Returns tracks explicitly marked as audio from the first page of a song search.
    pub async fn search_audio_tracks(&self, query: &str) -> Result<Vec<Track>, Error> {
        self.search_tracks(Operation::Songs, query, SONGS_FILTER, parse_audio_tracks)
            .await
    }

    /// Returns the official music videos from the first page of a video search.
    pub async fn search_official_music_videos(&self, query: &str) -> Result<Vec<Track>, Error> {
        self.search_tracks(
            Operation::Videos,
            query,
            VIDEOS_FILTER,
            parse_official_music_videos,
        )
        .await
    }

    async fn search_tracks(
        &self,
        operation: Operation,
        query: &str,
        filter: &'static str,
        parse: fn(&[u8]) -> Result<Vec<Track>, RequestError>,
    ) -> Result<Vec<Track>, Error> {
        let query = query.trim();
        if query.is_empty() {
            return Err(Error::EmptyQuery);
        }
        let fetch = async || {
            let bytes = self
                .send(
                    operation,
                    SearchInput::Search {
                        query,
                        params: Some(filter),
                    },
                )
                .await?;
            let result = parse(&bytes);
            if let Err(error) = result.as_ref() {
                self.record_parse_error(operation, &Error::from(*error));
            }
            result
        };
        loop {
            match self
                .catalog_cache
                .as_ref()
                .and_then(|cache| cache.lookup(query, filter))
            {
                Some(Lookup::Hit(tracks)) => return Ok(tracks),
                Some(Lookup::Pending(mut receiver)) => {
                    if let Ok(result) = receiver.wait_for(Option::is_some).await
                        && let Some(result) = result.clone()
                    {
                        return result.map_err(Error::from);
                    }
                }
                Some(Lookup::Load(load)) => {
                    let result = fetch().await;
                    load.finish(&result);
                    return result.map_err(Error::from);
                }
                None => return Ok(fetch().await?),
            }
        }
    }

    /// Looks up the selected item and its explicit audio/video counterpart.
    pub async fn track_versions(&self, video_id: &str) -> Result<TrackVersions, Error> {
        let video_id = video_id.trim();
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId);
        }
        let bytes = read_with_timeout_retry(
            || async {
                Ok(self
                    .send(
                        Operation::Track,
                        TrackInput {
                            video_id,
                            is_audio_only: true,
                            enable_persistent_playlist_panel: true,
                        },
                    )
                    .await?)
            },
            Error::TrackTimeout,
        )
        .await?;
        self.inspect_parse(Operation::Track, parse_track_versions(&bytes, video_id))
    }

    pub async fn search_albums(&self, query: &str) -> Result<Vec<AlbumSummary>, Error> {
        let bytes = self
            .search(Operation::AlbumSearch, query, ALBUMS_FILTER)
            .await?;
        self.inspect_parse(Operation::AlbumSearch, parse_album_search(&bytes))
    }

    async fn search(
        &self,
        operation: Operation,
        query: &str,
        params: &'static str,
    ) -> Result<Vec<u8>, Error> {
        self.search_with_filter(operation, query, Some(params))
            .await
    }

    async fn search_with_filter(
        &self,
        operation: Operation,
        query: &str,
        params: Option<&'static str>,
    ) -> Result<Vec<u8>, Error> {
        let query = query.trim();
        if query.is_empty() {
            return Err(Error::EmptyQuery);
        }
        Ok(self
            .send(operation, SearchInput::Search { query, params })
            .await?)
    }

    pub async fn next_page(&self, cursor: &Continuation) -> Result<SearchPage, Error> {
        let bytes = self
            .send(
                Operation::Pagination,
                SearchInput::Next {
                    continuation: &cursor.0,
                },
            )
            .await?;
        self.inspect_parse(Operation::Pagination, parse_search_page(&bytes))
    }

    /// Loads a public music feed without signing in.
    pub async fn public_feed(&self, feed: PublicFeed) -> Result<PublicFeedPage, Error> {
        let browse_id = match feed {
            PublicFeed::Home => "FEmusic_home",
            PublicFeed::Explore => "FEmusic_explore",
            PublicFeed::NewReleases => "FEmusic_new_releases",
            PublicFeed::Charts => "FEmusic_charts",
            PublicFeed::Podcasts => "FEmusic_podcasts",
        };
        self.fetch_public_feed(BrowseInput { browse_id }).await
    }

    /// Opens the recommendations tab offered for a track, when available.
    pub async fn track_related(&self, video_id: &str) -> Result<Option<PublicFeedPage>, Error> {
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId);
        }
        let bytes = self
            .send(
                Operation::RelatedLookup,
                TrackInput {
                    video_id,
                    is_audio_only: true,
                    enable_persistent_playlist_panel: true,
                },
            )
            .await?;
        let Some((browse_id, params)) =
            self.inspect_parse(Operation::RelatedLookup, parse_related_destination(&bytes))?
        else {
            return Ok(None);
        };
        let mut input = serde_json::json!({"browseId": browse_id});
        if let Some(params) = params {
            input["params"] = serde_json::json!(params);
        }
        self.fetch_public_feed(input).await.map(Some)
    }

    /// Lists the public moods and genres that can be opened in the catalog.
    pub async fn moods_and_genres(&self) -> Result<Vec<crate::MoodGroup>, Error> {
        let bytes = self
            .send(
                Operation::PublicFeed,
                BrowseInput {
                    browse_id: "FEmusic_moods_and_genres",
                },
            )
            .await?;
        self.inspect_parse(
            Operation::PublicFeed,
            crate::parser::parse_mood_directory(&bytes),
        )
    }

    /// Loads the first catalog page for a mood or genre from the public directory.
    pub async fn mood_or_genre(
        &self,
        category: &crate::MoodCategory,
    ) -> Result<PublicFeedPage, Error> {
        self.fetch_public_feed(serde_json::json!({
            "browseId": "FEmusic_moods_and_genres_category",
            "params": category.params,
        }))
        .await
    }

    /// Continues a public music feed with a cursor returned on a previous page.
    pub async fn next_public_feed_page(
        &self,
        cursor: &PublicFeedContinuation,
    ) -> Result<PublicFeedPage, Error> {
        self.fetch_public_feed(BrowseContinuationInput {
            continuation: &cursor.0,
        })
        .await
    }

    async fn fetch_public_feed(&self, input: impl Serialize) -> Result<PublicFeedPage, Error> {
        let bytes = self.send(Operation::PublicFeed, input).await?;
        let (page, continuation) =
            self.inspect_parse(Operation::PublicFeed, parse_home_page(&bytes))?;
        Ok(PublicFeedPage {
            chips: page.chips,
            sections: page.sections,
            continuation: continuation.map(PublicFeedContinuation),
        })
    }

    pub async fn album(&self, browse_id: &str) -> Result<Album, Error> {
        Ok(self.album_details(browse_id).await?.album)
    }

    /// Opens an album and reads the service-issued audio playlist, when available.
    pub async fn album_details(&self, browse_id: &str) -> Result<crate::AlbumDetails, Error> {
        let browse_id = browse_id.trim();
        if !is_album_browse_id(browse_id) {
            return Err(Error::InvalidAlbumId);
        }
        let bytes = self
            .send(Operation::Album, BrowseInput { browse_id })
            .await?;
        self.inspect_parse(Operation::Album, parse_album(&bytes, browse_id))
    }

    /// Looks up song credits using the server-issued ID on a catalog row.
    pub async fn song_credits(&self, browse_id: &str) -> Result<Vec<SongCredit>, Error> {
        if !is_song_credits_browse_id(browse_id) {
            return Err(Error::InvalidConfig(
                "indica un identificador válido de créditos",
            ));
        }
        let bytes = match self
            .send(Operation::Credits, BrowseInput { browse_id })
            .await
        {
            Err(RequestError::HttpStatus(404)) => return Ok(Vec::new()),
            other => other?,
        };
        self.inspect_parse(
            Operation::Credits,
            crate::parser::parse_song_credits(&bytes),
        )
    }

    /// Opens a public podcast show and loads its first page of episodes.
    pub async fn podcast_show(&self, browse_id: &str) -> Result<crate::PodcastShow, Error> {
        if !browse_id
            .strip_prefix("MPSP")
            .is_some_and(is_catalog_browse_id)
        {
            return Err(Error::InvalidConfig(
                "indica un identificador válido de programa",
            ));
        }
        let bytes = self
            .send(Operation::PublicFeed, BrowseInput { browse_id })
            .await?;
        self.inspect_parse(
            Operation::PublicFeed,
            crate::parser::podcast::parse_show(&bytes, browse_id),
        )
    }

    /// Opens the public details page of a podcast episode by its video ID.
    pub async fn podcast_episode(&self, video_id: &str) -> Result<crate::PodcastEpisode, Error> {
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId);
        }
        let browse_id = format!("MPED{video_id}");
        let bytes = self
            .send(
                Operation::PublicFeed,
                BrowseInput {
                    browse_id: &browse_id,
                },
            )
            .await?;
        self.inspect_parse(
            Operation::PublicFeed,
            crate::parser::podcast::parse_episode(&bytes, video_id),
        )
    }

    /// Loads the next episode page of the podcast that issued the cursor.
    pub async fn next_podcast_episodes(
        &self,
        cursor: &crate::PodcastEpisodesContinuation,
    ) -> Result<crate::PodcastEpisodesPage, Error> {
        let bytes = self
            .send_with_query(
                Operation::PublicFeed,
                BrowseInput {
                    browse_id: &cursor.browse_id,
                },
                &[("ctoken", &cursor.token), ("continuation", &cursor.token)],
            )
            .await?;
        self.inspect_parse(
            Operation::PublicFeed,
            crate::parser::podcast::parse_next(&bytes, &cursor.browse_id),
        )
    }

    /// Fetches and parses a caller-supplied RSS 2.0 podcast feed.
    ///
    /// The feed request is unauthenticated and does not follow redirects.
    pub async fn podcast_rss_feed(&self, feed_url: &str) -> Result<crate::PodcastRssFeed, Error> {
        let url = Url::parse(feed_url)
            .map_err(|_| Error::InvalidConfig("indica una URL válida para el feed RSS"))?;
        if !matches!(url.scheme(), "http" | "https")
            || !url.username().is_empty()
            || url.password().is_some()
            || url.fragment().is_some()
        {
            return Err(Error::InvalidConfig(
                "indica una URL HTTP(S) sin credenciales",
            ));
        }
        let body = self
            .send_request(Operation::PublicFeed, self.http.get(url))
            .await?;
        self.inspect_parse(Operation::PublicFeed, crate::podcast_rss::parse(&body))
    }

    /// Opens the artist page addressed by a catalog result or suggestion.
    pub async fn artist(&self, browse_id: &str) -> Result<Artist, Error> {
        let browse_id = browse_id.trim();
        if !is_catalog_browse_id(browse_id) {
            return Err(Error::InvalidArtistId);
        }
        let bytes = self
            .send(Operation::Artist, BrowseInput { browse_id })
            .await?;
        self.inspect_parse(Operation::Artist, parse_artist(&bytes, browse_id))
    }

    /// Opens a public playlist and loads its first page without signing in.
    /// Accepts the playlist ID returned by search or its prefixed browse ID.
    pub async fn playlist(&self, playlist_id: &str) -> Result<PublicPlaylist, Error> {
        let playlist_id = public_playlist_id(playlist_id.trim()).ok_or(Error::InvalidPlaylistId)?;
        let browse_id = format!("VL{playlist_id}");
        let bytes = self
            .send(
                Operation::Playlist,
                BrowseInput {
                    browse_id: &browse_id,
                },
            )
            .await?;
        self.inspect_parse(Operation::Playlist, parse_playlist(&bytes, playlist_id))
    }

    /// Loads the next page of a public playlist, preserving the list's order.
    pub async fn next_playlist_page(
        &self,
        cursor: &PlaylistContinuation,
    ) -> Result<PublicPlaylistPage, Error> {
        let bytes = self
            .send(
                Operation::Playlist,
                BrowseContinuationInput {
                    continuation: &cursor.0,
                },
            )
            .await?;
        self.inspect_parse(Operation::Playlist, parse_playlist_page(&bytes))
    }

    /// Starts an anonymous YouTube Music mix with this video as its seed.
    pub async fn radio(&self, video_id: &str) -> Result<RadioPage, Error> {
        self.tuned_radio(video_id, crate::RadioTuning::default())
            .await
    }

    /// Starts a song radio with the requested variety, discovery, or filters.
    pub async fn tuned_radio(
        &self,
        video_id: &str,
        tuning: crate::RadioTuning,
    ) -> Result<RadioPage, Error> {
        let source = crate::RadioSource::song(video_id, tuning)?;
        self.radio_page(&source, None).await
    }

    /// Starts a mix for a playlist or an album's audio playlist, as opposed to its browse ID.
    pub async fn collection_radio(&self, playlist_id: &str) -> Result<RadioPage, Error> {
        let id = public_playlist_id(playlist_id.trim())
            .filter(|id| !id.starts_with("MPRE"))
            .ok_or(Error::InvalidPlaylistId)?;
        self.radio_from_playlist(&format!("RDAMPL{id}")).await
    }

    /// Opens a radio playlist ID returned by the service, for example on an artist page.
    pub async fn radio_from_playlist(&self, radio_playlist_id: &str) -> Result<RadioPage, Error> {
        let id = public_playlist_id(radio_playlist_id.trim())
            .filter(|id| id.len() > 4 && id.starts_with("R"))
            .ok_or(Error::InvalidPlaylistId)?;
        let source = crate::RadioSource {
            video_id: None,
            playlist_id: id.to_owned(),
            params: Some("wAEB"),
        };
        self.radio_page(&source, None).await
    }

    /// Fetches the album's audio tracks via the `ANDROID_VR` client (`OLAK5uy_…`
    /// playlists), avoiding music-video substitutions returned by web clients.
    pub async fn album_queue_tracks(&self, playlist_id: &str) -> Result<Vec<Track>, Error> {
        const VERSION: &str = "1.73.21";
        let id = public_playlist_id(playlist_id.trim()).ok_or(Error::InvalidPlaylistId)?;
        let body = serde_json::json!({
            "context": {
                "client": {
                    "clientName": "ANDROID_VR",
                    "clientVersion": VERSION,
                    "deviceMake": "Pico",
                    "deviceModel": "A8110",
                    "osName": "Android",
                    "osVersion": "10",
                    "androidSdkVersion": 29,
                    "hl": "en",
                    "gl": "US"
                }
            },
            "playlistId": id,
            "contentCheckOk": true,
            "racyCheckOk": true
        });
        let resp = self
            .http
            .post("https://youtubei.googleapis.com/youtubei/v1/next?prettyPrint=false")
            .header(
                reqwest::header::USER_AGENT,
                format!("com.google.android.apps.youtube.vr.pico/{VERSION} (Linux; U; Android 10; A8110 Build/QKQ1) gzip"),
            )
            .header("X-YouTube-Client-Name", "28")
            .header("X-YouTube-Client-Version", VERSION)
            .timeout(Duration::from_secs(8))
            .json(&body)
            .send()
            .await
            .map_err(|e| Error::from(transport_error(e)))?;
        if !resp.status().is_success() {
            return Err(Error::HttpStatus(resp.status().as_u16()));
        }
        let payload: serde_json::Value = resp.json().await.map_err(|_| Error::Decode)?;
        Ok(parse_android_vr_album_tracks(&payload))
    }

    /// Loads the next page of the same mix.
    pub async fn radio_next(&self, cursor: &RadioContinuation) -> Result<RadioPage, Error> {
        self.radio_page(&cursor.source, Some(cursor)).await
    }

    fn radio_page(
        &self,
        source: &crate::RadioSource,
        cursor: Option<&RadioContinuation>,
    ) -> impl std::future::Future<Output = Result<RadioPage, Error>> + Send + '_ {
        let source = source.clone();
        let request = {
            let query = radio_query(cursor);
            self.music_request(
                Operation::Radio.path(),
                RadioInput::new(&source, cursor),
                query.as_ref().map_or(&[], |pairs| pairs.as_slice()),
            )
        };
        async move {
            let bytes = self.send_request(Operation::Radio, request).await?;
            self.inspect_parse(Operation::Radio, parse_radio(&bytes, &source))
        }
    }

    fn inspect_parse<T>(&self, operation: Operation, result: Result<T, Error>) -> Result<T, Error> {
        if let Err(error) = &result {
            self.record_parse_error(operation, error);
        }
        result
    }

    fn record_parse_error(&self, operation: Operation, error: &Error) {
        self.metrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_parse_error(operation, error);
    }

    async fn send(
        &self,
        operation: Operation,
        input: impl Serialize,
    ) -> Result<Vec<u8>, RequestError> {
        self.send_with_query(operation, input, &[]).await
    }

    async fn send_with_query(
        &self,
        operation: Operation,
        input: impl Serialize,
        query: &[(&str, &str)],
    ) -> Result<Vec<u8>, RequestError> {
        let request = self.music_request(operation.path(), input, query);
        self.send_request(operation, request).await
    }

    fn music_request(
        &self,
        path: &str,
        input: impl Serialize,
        query: &[(&str, &str)],
    ) -> RequestBuilder {
        let body = MusicRequest {
            context: RequestContext {
                client: RequestClient {
                    client_name: MUSIC_CLIENT,
                    client_version: &self.context.client_version,
                    hl: &self.context.language,
                    gl: &self.context.region,
                    visitor_data: self.context.visitor_data.as_deref(),
                },
            },
            input,
        };

        let mut endpoint = self.base_url.clone();
        endpoint.set_path(path);
        if self.remote {
            endpoint.set_query(Some("prettyPrint=false"));
        }
        if !query.is_empty() {
            endpoint
                .query_pairs_mut()
                .extend_pairs(query.iter().copied());
        }
        let mut request = self.http.post(endpoint);
        if self.remote {
            request = request
                .header(ORIGIN, MUSIC_ORIGIN)
                .header(REFERER, MUSIC_ORIGIN)
                .header("X-YouTube-Client-Name", MUSIC_CLIENT_ID)
                .header("X-YouTube-Client-Version", &self.context.client_version);
            if let Some(visitor_data) = &self.context.visitor_data {
                request = request.header("X-Goog-Visitor-Id", visitor_data);
            }
        }
        request.json(&body)
    }

    async fn send_request(
        &self,
        operation: Operation,
        request: RequestBuilder,
    ) -> Result<Vec<u8>, RequestError> {
        self.send_request_with_headers(operation, request)
            .await
            .map(|(body, _)| body)
    }

    async fn send_request_with_headers(
        &self,
        operation: Operation,
        request: RequestBuilder,
    ) -> Result<(Vec<u8>, reqwest::header::HeaderMap), RequestError> {
        let start = Instant::now();
        let result = match request.send().await {
            Ok(response) => {
                let headers = response.headers().clone();
                read_response(response, operation)
                    .await
                    .map(|body| (body, headers))
            }
            Err(error) => Err(transport_error(error)),
        };
        let elapsed = start.elapsed();
        self.metrics
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .record_http(operation, &result, elapsed);
        result
    }
}

pub(crate) fn is_song_credits_browse_id(id: &str) -> bool {
    id.strip_prefix("MPTC").is_some_and(is_catalog_browse_id)
}

fn parse_related_destination(body: &[u8]) -> Result<Option<(String, Option<String>)>, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let tabs = response.pointer("/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs")
        .and_then(Value::as_array).ok_or(Error::Compatibility)?;
    let Some(browse) = tabs.iter().find_map(|tab| {
        let renderer = &tab["tabRenderer"];
        if renderer["unselectable"].as_bool() == Some(true) {
            return None;
        }
        let browse = &renderer["endpoint"]["browseEndpoint"];
        (browse
            .pointer(
                "/browseEndpointContextSupportedConfigs/browseEndpointContextMusicConfig/pageType",
            )
            .and_then(Value::as_str)
            == Some("MUSIC_PAGE_TYPE_TRACK_RELATED"))
        .then_some(browse)
    }) else {
        return Ok(None);
    };
    let id = browse["browseId"]
        .as_str()
        .filter(|id| is_catalog_browse_id(id))
        .ok_or(Error::Compatibility)?;
    Ok(Some((
        id.to_owned(),
        browse["params"].as_str().map(str::to_owned),
    )))
}

async fn read_with_timeout_retry<F>(
    request: impl Fn() -> F,
    final_timeout: Error,
) -> Result<Vec<u8>, Error>
where
    F: std::future::Future<Output = Result<Vec<u8>, Error>> + Send,
{
    match request().await {
        Err(Error::Timeout) => match request().await {
            Err(Error::Timeout) => Err(final_timeout),
            result => result,
        },
        result => result,
    }
}

async fn read_response(
    response: reqwest::Response,
    operation: Operation,
) -> Result<Vec<u8>, RequestError> {
    let status = response.status();
    if status == StatusCode::TOO_MANY_REQUESTS {
        return Err(RequestError::RateLimited);
    }
    if !status.is_success() {
        if status == StatusCode::BAD_REQUEST
            && !matches!(operation, Operation::WebContext)
            && let Ok(bytes) = read_body(response, MAX_ERROR_BODY_BYTES).await
            && client_version_rejected(&bytes)
        {
            return Err(RequestError::ClientVersionRejected);
        }
        return Err(RequestError::HttpStatus(status.as_u16()));
    }
    read_body(response, MAX_BODY_BYTES).await
}

fn client_version_rejected(bytes: &[u8]) -> bool {
    fn rejected_reason(error: &Value) -> bool {
        matches!(
            error["reason"].as_str(),
            Some(
                "INVALID_CLIENT_VERSION" | "UNSUPPORTED_CLIENT_VERSION" | "CLIENT_VERSION_OUTDATED"
            )
        )
    }

    let Ok(response) = serde_json::from_slice::<Value>(bytes) else {
        return false;
    };
    let error = &response["error"];
    rejected_reason(error)
        || error["details"]
            .as_array()
            .is_some_and(|details| details.iter().any(rejected_reason))
}

async fn read_body(mut response: reqwest::Response, limit: usize) -> Result<Vec<u8>, RequestError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(RequestError::BodyTooLarge);
    }

    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(transport_error)? {
        if chunk.len() > limit - bytes.len() {
            return Err(RequestError::BodyTooLarge);
        }
        bytes.extend_from_slice(&chunk);
    }

    Ok(bytes)
}

fn web_context(html: &str) -> Result<(String, Option<String>), Error> {
    let mut version = None;
    let mut visitor = None;
    for candidate in html.split("ytcfg.set").skip(1) {
        let Some(config) = candidate.trim_start().strip_prefix('(') else {
            continue;
        };
        let Some(Ok(config)) = serde_json::Deserializer::from_str(config)
            .into_iter::<Value>()
            .next()
        else {
            continue;
        };
        version = version.or_else(|| {
            [
                "INNERTUBE_CLIENT_VERSION",
                "INNERTUBE_CONTEXT_CLIENT_VERSION",
            ]
            .into_iter()
            .filter_map(|key| config[key].as_str())
            .find(|value| {
                !value.is_empty()
                    && value.len() <= 128
                    && value.bytes().all(|byte| {
                        byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'_')
                    })
            })
            .map(str::to_owned)
        });
        visitor = visitor.or_else(|| {
            config["VISITOR_DATA"]
                .as_str()
                .filter(|value| {
                    !value.is_empty()
                        && value.len() <= 4096
                        && value.bytes().all(|byte| byte.is_ascii_graphic())
                })
                .map(str::to_owned)
        });
        if version.is_some() && visitor.is_some() {
            break;
        }
    }
    Ok((version.ok_or(Error::WebContext)?, visitor))
}

fn validate_base_url(base_url: &str) -> Result<(Url, bool), Error> {
    let url = Url::parse(base_url).map_err(|_| Error::InvalidConfig("URL base inválida"))?;
    let remote = url.as_str() == "https://music.youtube.com/";
    let loopback = url.scheme() == "http" && matches!(url.host_str(), Some("127.0.0.1" | "[::1]"));
    if (!remote && !loopback)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/"
        || url.query().is_some()
        || url.fragment().is_some()
    {
        return Err(Error::InvalidConfig(
            "usa el origen de Music o un servidor HTTP loopback",
        ));
    }
    Ok((url, remote))
}

fn transport_error(error: reqwest::Error) -> RequestError {
    if error.is_timeout() {
        RequestError::Timeout
    } else {
        RequestError::Transport
    }
}

#[derive(Serialize)]
struct MusicRequest<'a, T> {
    context: RequestContext<'a>,
    #[serde(flatten)]
    input: T,
}

#[derive(Serialize)]
struct RequestContext<'a> {
    client: RequestClient<'a>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RequestClient<'a> {
    client_name: &'static str,
    client_version: &'a str,
    hl: &'a str,
    gl: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    visitor_data: Option<&'a str>,
}

#[derive(Serialize)]
#[serde(untagged)]
enum SearchInput<'a> {
    Search {
        query: &'a str,
        #[serde(skip_serializing_if = "Option::is_none")]
        params: Option<&'static str>,
    },
    Next {
        continuation: &'a str,
    },
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct BrowseInput<'a> {
    browse_id: &'a str,
}

#[derive(Serialize)]
struct BrowseContinuationInput<'a> {
    continuation: &'a str,
}

#[derive(Serialize)]
struct SuggestionInput<'a> {
    input: &'a str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct TrackInput<'a> {
    video_id: &'a str,
    is_audio_only: bool,
    enable_persistent_playlist_panel: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct RadioInput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    video_id: Option<&'a str>,
    playlist_id: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    params: Option<&'static str>,
    is_audio_only: bool,
    enable_persistent_playlist_panel: bool,
    tuner_setting_value: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    continuation: Option<&'a str>,
}

impl<'a> RadioInput<'a> {
    fn new(source: &'a crate::RadioSource, cursor: Option<&'a RadioContinuation>) -> Self {
        Self {
            video_id: source.video_id.as_deref(),
            playlist_id: &source.playlist_id,
            params: source.params,
            is_audio_only: true,
            enable_persistent_playlist_panel: true,
            tuner_setting_value: "AUTOMIX_SETTING_NORMAL",
            continuation: cursor
                .filter(|cursor| !cursor.in_query)
                .map(|cursor| cursor.token.as_str()),
        }
    }
}

fn radio_query(cursor: Option<&RadioContinuation>) -> Option<[(&str, &str); 2]> {
    cursor.filter(|cursor| cursor.in_query).map(|cursor| {
        [
            ("ctoken", cursor.token.as_str()),
            ("continuation", cursor.token.as_str()),
        ]
    })
}

fn parse_android_vr_album_tracks(value: &Value) -> Vec<Track> {
    fn collect_panels<'a>(node: &'a Value, out: &mut Vec<&'a Value>) {
        match node {
            Value::Object(map) => {
                if let Some(panel) = map.get("playlistPanelVideoRenderer") {
                    out.push(panel);
                }
                for child in map.values() {
                    collect_panels(child, out);
                }
            }
            Value::Array(arr) => {
                for item in arr {
                    collect_panels(item, out);
                }
            }
            _ => {}
        }
    }
    let mut panels = Vec::new();
    collect_panels(value, &mut panels);
    let mut tracks = Vec::new();
    for panel in panels {
        let Some(video_id) = panel["videoId"]
            .as_str()
            .filter(|id| is_youtube_video_id(id))
        else {
            continue;
        };
        let title = panel["title"]["runs"]
            .as_array()
            .and_then(|runs| runs.first())
            .and_then(|r| r["text"].as_str())
            .or_else(|| panel["title"]["simpleText"].as_str())
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or_default()
            .to_owned();
        if title.is_empty() {
            continue;
        }
        let artists = panel["longBylineText"]["runs"]
            .as_array()
            .or_else(|| panel["shortBylineText"]["runs"].as_array())
            .map(|runs| {
                runs.iter()
                    .filter_map(|r| r["text"].as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty() && *s != "•" && *s != ",")
                    .take(1)
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let duration_seconds = panel["lengthText"]["runs"]
            .as_array()
            .and_then(|runs| runs.first())
            .and_then(|r| r["text"].as_str())
            .or_else(|| panel["lengthText"]["simpleText"].as_str())
            .and_then(parse_mm_ss_seconds);
        let thumbnails = panel["thumbnail"]["thumbnails"]
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|t| {
                        let url = t["url"].as_str()?.to_owned();
                        Some(crate::TrackThumbnail {
                            url,
                            width: t["width"].as_u64().and_then(|v| u32::try_from(v).ok()),
                            height: t["height"].as_u64().and_then(|v| u32::try_from(v).ok()),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        tracks.push(Track {
            video_id: video_id.to_owned(),
            title,
            artists,
            album_title: None,
            duration_seconds,
            thumbnails,
            suggestion_details: None,
        });
    }
    tracks
}

fn parse_mm_ss_seconds(text: &str) -> Option<u32> {
    let mut total = 0_u32;
    for part in text.trim().split(':') {
        let n: u32 = part.parse().ok()?;
        total = total.checked_mul(60)?.checked_add(n)?;
    }
    (total > 0).then_some(total)
}
