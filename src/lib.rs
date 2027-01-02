use std::fmt;

#[cfg(target_os = "android")]
pub(crate) fn android_diag(msg: &str) {
    use std::ffi::{CString, c_char, c_int};
    #[link(name = "log")]
    unsafe extern "C" {
        fn __android_log_write(prio: c_int, tag: *const c_char, text: *const c_char) -> c_int;
    }
    const ANDROID_LOG_WARN: c_int = 5;
    let Ok(c_msg) = CString::new(msg.replace('\0', " ")) else {
        return;
    };
    unsafe {
        __android_log_write(ANDROID_LOG_WARN, c"PaintCoreDiag".as_ptr(), c_msg.as_ptr());
    }
}

#[cfg(not(target_os = "android"))]
#[inline]
pub(crate) fn android_diag(_msg: &str) {}

#[cfg(feature = "native-youtube")]
pub mod android_sdk;
pub mod audio_cache;
pub mod auth;
mod catalog_cache;
mod client;
#[cfg(feature = "native-youtube")]
mod dash_audio;
pub mod download_manager;
pub mod heatmap;
#[cfg(feature = "native-youtube")]
mod hls_audio;
pub mod home_feed;
#[cfg(feature = "native-youtube")]
mod improve_align;
#[cfg(feature = "native-youtube")]
pub mod jsc;
pub mod library;
mod listening_stats;
pub mod lyrics_cache;
mod music_link;
#[cfg(feature = "native-youtube")]
mod native_range;
#[cfg(feature = "native-youtube")]
pub mod native_source;
#[cfg(feature = "native-youtube")]
pub mod network;
mod offline_media;
#[cfg(feature = "native-youtube")]
mod opus_audio;
mod parser;
#[cfg(feature = "native-youtube")]
pub mod playback_service;
mod playlist_import;
mod podcast_progress;
mod podcast_rss;
pub mod quality;
mod radio_tuning;
#[cfg(feature = "local-playback")]
pub mod session;
#[cfg(all(test, feature = "local-playback"))]
mod session_tests;
pub mod sponsorblock;
mod thumbnails;
#[cfg(feature = "native-youtube")]
mod tv_stream;
pub mod user_sources;
#[cfg(feature = "native-youtube")]
mod web_music_stream;

pub use catalog_cache::{CatalogCacheConfig, CatalogCacheStats};
pub use client::discovery_catalog::{
    ArtistCatalogLink, ArtistCatalogPage, ArtistCatalogSection, ArtistSectionContinuation,
    ArtistSectionPage,
};
pub use client::{
    AuthenticatedClient, AuthenticatedError, BasicRomanizer, BetterLyricsProvider, Client,
    ClientConfig, ClientContext, ClientDiagnostics, ClientOperations, HttpRequestStats,
    LrclibLyricsProvider, LyricLine, LyricWord, LyricsError, LyricsOffsetStore, LyricsProvider,
    LyricsRomanizer, LyricsTranslator, MUSIC_ORIGIN, NeteaseLyricsProvider, OperationDiagnostics,
    SongLyrics, UnisonLyricsProvider, WordSyncedLine, YtMusicLyricsProvider, lyrics_best_parallel,
    lyrics_with_fallback, netease_lyrics_enabled, retime_lyrics, set_netease_lyrics_enabled,
};
pub use client::{
    LibraryAlbum, LibraryArtist, LibraryCollectionCursor, LibraryCollectionItem,
    LibraryCollectionKind, LibraryCollectionPage, LibraryEpisodeRemoval, LibrarySavedEpisode,
    LibrarySong, LibrarySongAction, LibrarySongActions, LibrarySortMenu, LibrarySortOption,
    UploadedSong,
};
pub use client::{PersonalRadioContinuation, PersonalRadioPage};
pub use client::{PlaylistVoting, SearchHistorySuggestion};
pub use client::{TasteArtist, TasteProfile};
pub use download_manager::{
    DownloadEvent, DownloadItemSnapshot, DownloadManager, DownloadManagerConfig, DownloadRequest,
    DownloadSource, DownloadState,
};
pub use home_feed::{
    ForgottenFavoritesConfig, HomeCompositionMode, HomeFeedCache, HomeFeedCacheConfig,
    HomeFeedCacheKey, HomeFeedChip, HomeFeedItem, HomeFeedPage, HomeFeedRequestToken,
    HomeFeedSection, HomeRotationConfig, HomeSectionKind, HomeSectionNavigation,
    HomeSectionPresentation, HomeSectionProvenance, LocalMixConfig, QuickPicksConfig,
    SpeedDialPoolConfig, TimeOfDayBucket,
};
pub use listening_stats::{ListeningEvent, ListeningStatsStore, ListeningSummary};
pub use music_link::{MusicLink, MusicLinkError};
pub use offline_media::{
    AudioTranscoder, ExportFormat, ExportItem, ExportReport, ExportedItem, FolderLayout,
    OfflineDownloadCandidate, OfflineMediaError, OfflineMediaItem, OfflineMediaStore,
    TrackExportMetadata, resolve_list_folder,
};
pub use playlist_import::{
    ImportedPlaylist, ImportedPlaylistEntry, PlaylistImportError, PlaylistImportReport,
    PlaylistMatch, parse_m3u,
};
pub use podcast_progress::{PodcastEpisodeProgress, PodcastProgressStore};
pub use podcast_rss::{PodcastRssEpisode, PodcastRssFeed};
pub use radio_tuning::{RadioDiscovery, RadioMood, RadioSelection, RadioTuning, RadioVariety};
pub use thumbnails::{
    SquareCrop, cover_candidate_urls, pick_thumbnail, square_crop_px, upgrade_thumbnail_url,
    ytimg_max_url,
};

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Track {
    pub video_id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub album_title: Option<String>,
    pub duration_seconds: Option<u32>,
    /// Available artwork in the order returned by YouTube Music.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub thumbnails: Vec<TrackThumbnail>,
    /// Type and play count supplied by the autocomplete response.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub suggestion_details: Option<TrackSuggestionDetails>,
}

/// Metadata displayed below a suggested track's title.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct TrackSuggestionDetails {
    pub kind: Option<SuggestedTrackKind>,
    /// The localized label from YouTube Music, including its number and unit.
    pub play_count_text: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub enum SuggestedTrackKind {
    Song,
    Video,
}

/// A remote cover image. YouTube Music may omit its dimensions.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[non_exhaustive]
pub struct TrackThumbnail {
    pub url: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
}

/// One localized role and its credited people or organizations.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SongCredit {
    pub role: String,
    pub names: Vec<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct Album {
    pub browse_id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub tracks: Vec<Track>,
    pub thumbnails: Vec<TrackThumbnail>,
}

/// Album metadata with the playlist identifier issued by the play button.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct AlbumDetails {
    pub album: Album,
    /// Suitable for saving the album to the library or starting its radio.
    pub audio_playlist_id: Option<String>,
}

/// An artist page with the tracks and releases included in its first response.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Artist {
    pub browse_id: String,
    pub title: String,
    pub description: Option<String>,
    pub thumbnails: Vec<TrackThumbnail>,
    pub top_tracks: Vec<Track>,
    pub albums: Vec<AlbumSummary>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrackVersionKind {
    Audio,
    OfficialVideo,
    Other,
}

impl TrackVersionKind {
    fn pairs_with(self, other: Self) -> bool {
        use TrackVersionKind::{Audio, OfficialVideo};
        matches!(
            (self, other),
            (Audio, OfficialVideo) | (OfficialVideo, Audio)
        )
    }
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrackVersion {
    pub track: Track,
    pub kind: TrackVersionKind,
}

#[derive(Debug, PartialEq, Eq)]
pub struct TrackVersions {
    pub selected: TrackVersion,
    pub counterpart: Option<TrackVersion>,
    /// Offset from the selected version to the counterpart, in milliseconds.
    pub counterpart_offset_ms: Option<i64>,
}

/// The catalog version to use and its position in seconds, when requested.
#[derive(Debug, PartialEq, Eq)]
pub struct PlaybackTarget<'a> {
    pub version: &'a TrackVersion,
    pub position_seconds: Option<u32>,
}

impl TrackVersions {
    /// Returns the linked audio or official videoclip when suitable for switching.
    pub fn linked_counterpart(&self) -> Option<&TrackVersion> {
        self.counterpart.as_ref().filter(|version| {
            self.selected.kind.pairs_with(version.kind)
                && version.track.video_id != self.selected.track.video_id
                && (version.kind != TrackVersionKind::OfficialVideo
                    || !is_lyric_or_audio_upload(&version.track.title))
        })
    }

    /// Resolves a version from the catalog. The requested time is relative to the selected version.
    ///
    /// Switching with a position requires alignment metadata from InnerTube.
    pub fn resolve_playback(
        &self,
        kind: TrackVersionKind,
        position_seconds: Option<u32>,
    ) -> Result<PlaybackTarget<'_>, Error> {
        if position_seconds
            .zip(self.selected.track.duration_seconds)
            .is_some_and(|(position, duration)| position > duration)
        {
            return Err(Error::PlaybackPosition);
        }
        if kind == self.selected.kind {
            return Ok(PlaybackTarget {
                version: &self.selected,
                position_seconds,
            });
        }
        let version = self
            .linked_counterpart()
            .filter(|version| version.kind == kind)
            .ok_or(Error::PlaybackVersionUnavailable)?;
        let position_seconds = position_seconds
            .map(|seconds| {
                self.counterpart_position_seconds(seconds)
                    .ok_or(Error::PlaybackAlignmentUnavailable)
            })
            .transpose()?;
        Ok(PlaybackTarget {
            version,
            position_seconds,
        })
    }

    /// Converts a position in the selected version using InnerTube's first alignment segment.
    pub fn counterpart_position_seconds(&self, selected_seconds: u32) -> Option<u32> {
        let counterpart = self.linked_counterpart()?;
        let offset = self.counterpart_offset_ms?;
        let milliseconds = (i64::from(selected_seconds) * 1_000).checked_add(offset)?;
        let seconds = u32::try_from(milliseconds.max(0) / 1_000).ok()?;
        if counterpart
            .track
            .duration_seconds
            .is_some_and(|duration| seconds > duration)
        {
            return None;
        }
        Some(seconds)
    }
}

fn is_lyric_or_audio_upload(title: &str) -> bool {
    let label = [(" (", ')'), (" [", ']')]
        .into_iter()
        .find_map(|(open, close)| {
            let (_, suffix) = title.trim().rsplit_once(open)?;
            suffix.strip_suffix(close)
        });
    label.is_some_and(|label| {
        let label = label
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .to_lowercase();
        label.contains("lyric")
            || label.contains("letra")
            || matches!(label.as_str(), "official audio" | "audio oficial")
    })
}

pub fn is_youtube_video_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Debug, PartialEq, Eq)]
pub struct AlbumSummary {
    pub browse_id: String,
    pub title: String,
    pub artists: Vec<String>,
    pub thumbnails: Vec<TrackThumbnail>,
}

fn is_album_browse_id(id: &str) -> bool {
    id.strip_prefix("MPRE")
        .or_else(|| id.strip_prefix("OLAK5uy_"))
        .is_some_and(is_catalog_browse_id)
}

fn is_catalog_browse_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

#[derive(Debug, Default)]
pub struct SearchPage {
    pub tracks: Vec<Track>,
    pub continuation: Option<Continuation>,
}

/// Catalog tabs supported by anonymous YouTube Music search.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SearchCategory {
    #[default]
    All,
    Songs,
    Videos,
    Artists,
    Albums,
    CommunityPlaylists,
    FeaturedPlaylists,
    Podcasts,
    Episodes,
}

/// Mixed or category-filtered results in the order returned by YouTube Music.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct CatalogSearchPage {
    /// Flat, deduplicated results for consumers that display a single list.
    pub hits: Vec<SuggestionHit>,
    pub continuation: Option<Continuation>,
    /// The featured card provided by YouTube Music, when present.
    pub featured: Option<CatalogFeatured>,
    /// Browseable result sections in response order.
    pub sections: Vec<CatalogSection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CatalogFeatured {
    pub result: CatalogRow,
    pub related: Option<CatalogSection>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CatalogSection {
    pub title: Option<String>,
    pub rows: Vec<CatalogRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CatalogRow {
    pub hit: SuggestionHit,
    /// Localized subtitle, including views or monthly audience when supplied.
    pub subtitle: Option<String>,
    /// An opaque identifier from the row's credits menu, when the server exposes one.
    pub credits_browse_id: Option<String>,
}

/// A filter chip displayed above the authenticated music home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeChip {
    pub title: String,
    pub params: Option<String>,
    pub selected: bool,
}

/// One carousel or list shown on the authenticated music home.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HomeSection {
    pub title: Option<String>,
    pub strapline: Option<String>,
    pub thumbnail: Option<TrackThumbnail>,
    pub own: bool,
    pub rows_per_column: Option<usize>,
    pub rows: Vec<CatalogRow>,
}

/// Authenticated home content with all continuation pages loaded.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HomePage {
    pub chips: Vec<HomeChip>,
    pub sections: Vec<HomeSection>,
}

/// A public page of the YouTube Music catalog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PublicFeed {
    Home,
    Explore,
    NewReleases,
    Charts,
    Podcasts,
}

/// A group of links in YouTube Music's public moods and genres directory.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MoodGroup {
    pub title: String,
    pub categories: Vec<MoodCategory>,
}

/// A mood or genre that can be opened with `Client::mood_or_genre`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct MoodCategory {
    pub title: String,
    params: String,
}

/// One page of a public feed, with its optional continuation.
#[derive(Debug)]
#[non_exhaustive]
pub struct PublicFeedPage {
    pub chips: Vec<HomeChip>,
    pub sections: Vec<HomeSection>,
    pub continuation: Option<PublicFeedContinuation>,
}

pub struct PublicFeedContinuation(String);

impl fmt::Debug for PublicFeedContinuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PublicFeedContinuation([REDACTED])")
    }
}

/// Text completions and direct catalog matches for a search prefix.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SearchSuggestions {
    pub terms: Vec<String>,
    pub hits: Vec<SuggestionHit>,
}

/// An item that can be selected directly from suggestions or catalog search.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SuggestionHit {
    Track(Track),
    Artist {
        browse_id: String,
        title: String,
        thumbnails: Vec<TrackThumbnail>,
    },
    Album {
        browse_id: String,
        title: String,
        thumbnails: Vec<TrackThumbnail>,
    },
    Playlist(PlaylistResult),
    PodcastShow(PodcastShowResult),
    PodcastEpisode(PodcastEpisodeResult),
}

/// A podcast show returned by the public catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PodcastShowResult {
    pub browse_id: String,
    pub title: String,
    pub thumbnails: Vec<TrackThumbnail>,
}

/// A podcast episode returned by the public catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PodcastEpisodeResult {
    pub video_id: String,
    pub title: String,
    pub duration_seconds: Option<u32>,
    pub thumbnails: Vec<TrackThumbnail>,
}

/// Details of one public podcast episode as supplied by YouTube Music.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PodcastEpisode {
    pub episode: PodcastEpisodeResult,
    pub show_browse_id: Option<String>,
    pub show_title: Option<String>,
    pub published_text: Option<String>,
    pub description: Option<String>,
    pub playback_progress_percent: Option<u8>,
}

/// Public podcast details and the first page of episodes.
#[derive(Debug)]
#[non_exhaustive]
pub struct PodcastShow {
    pub browse_id: String,
    pub title: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub thumbnails: Vec<TrackThumbnail>,
    pub episodes: Vec<PodcastEpisodeResult>,
    pub continuation: Option<PodcastEpisodesContinuation>,
}

#[derive(Debug)]
#[non_exhaustive]
pub struct PodcastEpisodesPage {
    pub episodes: Vec<PodcastEpisodeResult>,
    pub continuation: Option<PodcastEpisodesContinuation>,
}

pub struct PodcastEpisodesContinuation {
    browse_id: String,
    token: String,
}

impl fmt::Debug for PodcastEpisodesContinuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PodcastEpisodesContinuation([REDACTED])")
    }
}

/// A playlist returned by the public catalog.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlaylistResult {
    pub playlist_id: String,
    pub title: String,
    pub author: Option<String>,
    pub thumbnails: Vec<TrackThumbnail>,
}

/// The header and first page of tracks of a public playlist.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublicPlaylist {
    pub playlist_id: String,
    pub title: String,
    pub author: Option<String>,
    pub description: Option<String>,
    pub thumbnails: Vec<TrackThumbnail>,
    pub tracks: Vec<Track>,
    pub continuation: Option<PlaylistContinuation>,
}

#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct PublicPlaylistPage {
    pub tracks: Vec<Track>,
    pub continuation: Option<PlaylistContinuation>,
}

/// Opaque cursor for loading more entries through `Client::next_playlist_page`.
#[derive(Clone, PartialEq, Eq)]
pub struct PlaylistContinuation(String);

impl fmt::Debug for PlaylistContinuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PlaylistContinuation([REDACTED])")
    }
}

/// Alternate mix chip displayed above a YouTube Music radio queue.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct RadioChip {
    pub title: String,
    pub mix: String,
    pub selected: bool,
}

/// A page of the YouTube Music mix seeded by a track.
#[derive(Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct RadioPage {
    pub tracks: Vec<Track>,
    pub chips: Vec<RadioChip>,
    pub continuation: Option<RadioContinuation>,
}

/// Opaque cursor for loading more tracks through `Client::radio_next`.
#[derive(Clone, PartialEq, Eq)]
pub struct RadioContinuation {
    source: RadioSource,
    token: String,
    in_query: bool,
}

impl RadioContinuation {
    pub(crate) fn dedup_key(&self) -> String {
        format!("{}:{}", self.source.playlist_id, self.token)
    }
}

#[derive(Clone, PartialEq, Eq)]
struct RadioSource {
    video_id: Option<String>,
    playlist_id: String,
    params: Option<&'static str>,
}

impl fmt::Debug for RadioContinuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("RadioContinuation([REDACTED])")
    }
}

fn public_playlist_id(id: &str) -> Option<&str> {
    let id = id.strip_prefix("VL").unwrap_or(id);
    is_catalog_browse_id(id).then_some(id)
}

impl SuggestionHit {
    fn dedup_key(&self) -> (u8, &str) {
        match self {
            Self::Track(track) => (0, &track.video_id),
            Self::Artist { browse_id, .. } => (1, browse_id),
            Self::Album { browse_id, .. } => (2, browse_id),
            Self::Playlist(playlist) => (3, &playlist.playlist_id),
            Self::PodcastShow(show) => (4, &show.browse_id),
            Self::PodcastEpisode(episode) => (5, &episode.video_id),
        }
    }
}

pub struct Continuation(String);

impl fmt::Debug for Continuation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Continuation([REDACTED])")
    }
}

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("la consulta está vacía")]
    EmptyQuery,
    #[error("no se pudo detectar la versión del cliente en la página de YouTube Music")]
    WebContext,
    #[error("indica un ID de álbum de YouTube Music válido")]
    InvalidAlbumId,
    #[error("indica un ID de artista de YouTube Music válido")]
    InvalidArtistId,
    #[error("indica un ID de playlist de YouTube Music válido")]
    InvalidPlaylistId,
    #[error("indica un ID de video de YouTube de 11 caracteres")]
    InvalidVideoId,
    #[error("la posición indicada supera la duración de la versión seleccionada")]
    PlaybackPosition,
    #[error("no hay una versión vinculada para abrir")]
    PlaybackVersionUnavailable,
    #[error("no hay un ajuste de tiempo para abrir la otra versión desde la posición indicada")]
    PlaybackAlignmentUnavailable,
    #[error("no se pudo abrir YouTube Music en el navegador · {0}")]
    PlaybackOpen(#[source] std::io::Error),
    #[error("configuración inválida: {0}")]
    InvalidConfig(&'static str),
    #[error("falló la conexión con InnerTube")]
    Transport,
    #[error("el servidor rechazó la solicitud (HTTP {0})")]
    HttpStatus(u16),
    #[error("InnerTube rechazó la versión del cliente")]
    ClientVersionRejected,
    #[error("no se pudo actualizar la versión del cliente desde la portada · {0}")]
    CachedWebContextRefresh(#[source] std::sync::Arc<Error>),
    #[error("el servidor limitó las solicitudes (HTTP 429)")]
    RateLimited,
    #[error("se agotó el tiempo de espera")]
    Timeout,
    #[error("se agotó el tiempo de espera al leer la portada de YouTube Music")]
    WebContextTimeout,
    #[error("se agotó el tiempo de espera al consultar la pista seleccionada")]
    TrackTimeout,
    #[error("la respuesta supera el límite de 4 MiB")]
    BodyTooLarge,
    #[error("JSON inválido en la respuesta")]
    Decode,
    #[error("formato de búsqueda de InnerTube incompatible")]
    Compatibility,
    #[error("formato de álbum de InnerTube incompatible")]
    AlbumCompatibility,
    #[error("formato de artista de InnerTube incompatible")]
    ArtistCompatibility,
    #[error("formato de playlist de InnerTube incompatible")]
    PlaylistCompatibility,
    #[error("formato de mix de InnerTube incompatible")]
    RadioCompatibility,
    #[error("InnerTube no devolvió la pista solicitada en un formato reconocido")]
    TrackCompatibility,
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum RequestError {
    Transport,
    HttpStatus(u16),
    ClientVersionRejected,
    RateLimited,
    Timeout,
    BodyTooLarge,
    Decode,
    Compatibility,
}

impl From<RequestError> for Error {
    fn from(error: RequestError) -> Self {
        match error {
            RequestError::Transport => Self::Transport,
            RequestError::HttpStatus(status) => Self::HttpStatus(status),
            RequestError::ClientVersionRejected => Self::ClientVersionRejected,
            RequestError::RateLimited => Self::RateLimited,
            RequestError::Timeout => Self::Timeout,
            RequestError::BodyTooLarge => Self::BodyTooLarge,
            RequestError::Decode => Self::Decode,
            RequestError::Compatibility => Self::Compatibility,
        }
    }
}

#[cfg(test)]
mod playback_tests {
    use super::*;

    #[test]
    fn resolves_only_the_selected_or_synchronized_linked_version() {
        let version = |id: &str, kind| TrackVersion {
            track: Track {
                video_id: id.to_owned(),
                title: "Pégate Más".to_owned(),
                artists: vec![],
                album_title: None,
                thumbnails: Vec::new(),
                suggestion_details: None,
                duration_seconds: Some(200),
            },
            kind,
        };
        let mut versions = TrackVersions {
            selected: version("BtprzsSbQZ0", TrackVersionKind::Audio),
            counterpart: Some(version("Ob9dl7Sy2Cg", TrackVersionKind::OfficialVideo)),
            counterpart_offset_ms: Some(4_000),
        };
        let target = versions
            .resolve_playback(TrackVersionKind::OfficialVideo, Some(60))
            .unwrap();
        assert_eq!(target.version.track.video_id, "Ob9dl7Sy2Cg");
        assert_eq!(target.position_seconds, Some(64));
        assert!(matches!(
            versions.resolve_playback(TrackVersionKind::Audio, Some(201)),
            Err(Error::PlaybackPosition)
        ));
        assert!(matches!(
            versions.resolve_playback(TrackVersionKind::OfficialVideo, Some(200)),
            Err(Error::PlaybackAlignmentUnavailable)
        ));

        versions.counterpart_offset_ms = None;
        assert!(matches!(
            versions.resolve_playback(TrackVersionKind::OfficialVideo, Some(60)),
            Err(Error::PlaybackAlignmentUnavailable)
        ));
        assert!(
            versions
                .resolve_playback(TrackVersionKind::OfficialVideo, None)
                .is_ok()
        );

        versions.counterpart.as_mut().unwrap().track.title = "Pégate Más (Lyric Video)".to_owned();
        assert!(matches!(
            versions.resolve_playback(TrackVersionKind::OfficialVideo, None),
            Err(Error::PlaybackVersionUnavailable)
        ));
        let target = versions
            .resolve_playback(TrackVersionKind::Audio, Some(60))
            .unwrap();
        assert_eq!(target.version.track.video_id, "BtprzsSbQZ0");
        assert_eq!(target.position_seconds, Some(60));
    }
}
