use std::time::Duration;

use crate::{CatalogCacheStats, Error, RequestError};

/// Aggregate HTTP request outcomes for one client instance.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct HttpRequestStats {
    /// Finished HTTP attempts, including retries and failures.
    pub completed: u64,
    /// Accepted HTTP responses read within the size limit, before catalog parsing.
    pub successful: u64,
    pub timeouts: u64,
    pub rate_limited: u64,
    /// Unsuccessful HTTP statuses other than 429.
    pub http_errors: u64,
    pub transport_errors: u64,
    pub oversized_responses: u64,
    /// Total time spent by completed attempts, including response reads.
    pub total_latency: Duration,
    pub max_latency: Duration,
}

/// A local, serializable report without requests, responses, or client identifiers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct ClientDiagnostics {
    pub schema_version: u32,
    pub sdk_version: &'static str,
    pub http: HttpRequestStats,
    pub operations: ClientOperations,
    pub catalog_cache: Option<CatalogCacheStats>,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct ClientOperations {
    pub web_context: OperationDiagnostics,
    /// Aggregate of searches, suggestions and continuation requests.
    pub search: OperationDiagnostics,
    pub songs: OperationDiagnostics,
    pub videos: OperationDiagnostics,
    pub pagination: OperationDiagnostics,
    pub album_search: OperationDiagnostics,
    pub catalog_search: OperationDiagnostics,
    pub suggestions: OperationDiagnostics,
    pub track_versions: OperationDiagnostics,
    pub album: OperationDiagnostics,
    pub artist: OperationDiagnostics,
    pub playlist: OperationDiagnostics,
    pub radio: OperationDiagnostics,
    #[serde(skip_serializing_if = "OperationDiagnostics::is_empty")]
    pub public_feed: OperationDiagnostics,
    #[serde(skip_serializing_if = "OperationDiagnostics::is_empty")]
    pub credits: OperationDiagnostics,
    #[serde(skip_serializing_if = "OperationDiagnostics::is_empty")]
    pub related_lookup: OperationDiagnostics,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[non_exhaustive]
pub struct OperationDiagnostics {
    pub http: HttpRequestStats,
    pub decode_errors: u64,
    pub incompatible_responses: u64,
}

#[derive(Clone, Copy)]
pub(super) enum Operation {
    WebContext,
    Songs,
    Videos,
    Pagination,
    AlbumSearch,
    CatalogSearch,
    Suggestions,
    Track,
    Album,
    Artist,
    Playlist,
    Radio,
    PublicFeed,
    Credits,
    RelatedLookup,
}

impl Operation {
    pub(super) fn path(self) -> &'static str {
        match self {
            Self::WebContext => "/",
            Self::Songs
            | Self::Videos
            | Self::Pagination
            | Self::AlbumSearch
            | Self::CatalogSearch => "/youtubei/v1/search",
            Self::Track | Self::Radio | Self::RelatedLookup => "/youtubei/v1/next",
            Self::Suggestions => "/youtubei/v1/music/get_search_suggestions",
            Self::Album | Self::Artist | Self::Playlist | Self::PublicFeed | Self::Credits => {
                "/youtubei/v1/browse"
            }
        }
    }

    fn is_search(self) -> bool {
        matches!(
            self,
            Self::Songs
                | Self::Videos
                | Self::Pagination
                | Self::AlbumSearch
                | Self::CatalogSearch
                | Self::Suggestions
        )
    }
}

#[derive(Clone, Copy, Default)]
pub(super) struct Metrics {
    pub http: HttpRequestStats,
    pub operations: ClientOperations,
}

impl Metrics {
    fn operation(&mut self, operation: Operation) -> &mut OperationDiagnostics {
        match operation {
            Operation::WebContext => &mut self.operations.web_context,
            Operation::Songs => &mut self.operations.songs,
            Operation::Videos => &mut self.operations.videos,
            Operation::Pagination => &mut self.operations.pagination,
            Operation::AlbumSearch => &mut self.operations.album_search,
            Operation::CatalogSearch => &mut self.operations.catalog_search,
            Operation::Suggestions => &mut self.operations.suggestions,
            Operation::Track => &mut self.operations.track_versions,
            Operation::Album => &mut self.operations.album,
            Operation::Artist => &mut self.operations.artist,
            Operation::Playlist => &mut self.operations.playlist,
            Operation::Radio => &mut self.operations.radio,
            Operation::PublicFeed => &mut self.operations.public_feed,
            Operation::Credits => &mut self.operations.credits,
            Operation::RelatedLookup => &mut self.operations.related_lookup,
        }
    }

    pub(super) fn record_http<T>(
        &mut self,
        operation: Operation,
        result: &Result<T, RequestError>,
        elapsed: Duration,
    ) {
        self.http.record(result, elapsed);
        self.operation(operation).http.record(result, elapsed);
        if operation.is_search() {
            self.operations.search.http.record(result, elapsed);
        }
    }

    pub(super) fn record_parse_error(&mut self, operation: Operation, error: &Error) {
        self.operation(operation).record_parse_error(error);
        if operation.is_search() {
            self.operations.search.record_parse_error(error);
        }
    }
}

impl OperationDiagnostics {
    fn is_empty(&self) -> bool {
        *self == Self::default()
    }

    fn record_parse_error(&mut self, error: &Error) {
        match error {
            Error::Decode => self.decode_errors += 1,
            Error::Compatibility
            | Error::AlbumCompatibility
            | Error::ArtistCompatibility
            | Error::PlaylistCompatibility
            | Error::RadioCompatibility
            | Error::TrackCompatibility
            | Error::WebContext => {
                self.incompatible_responses += 1;
            }
            _ => {}
        }
    }
}

impl HttpRequestStats {
    pub(super) fn record<T>(&mut self, result: &Result<T, RequestError>, elapsed: Duration) {
        match result {
            Ok(_) => self.successful += 1,
            Err(RequestError::Timeout) => self.timeouts += 1,
            Err(RequestError::RateLimited) => self.rate_limited += 1,
            Err(RequestError::HttpStatus(_) | RequestError::ClientVersionRejected) => {
                self.http_errors += 1;
            }
            Err(RequestError::Transport) => self.transport_errors += 1,
            Err(RequestError::BodyTooLarge) => self.oversized_responses += 1,
            // Catalog parsing happens after the HTTP attempt.
            Err(RequestError::Decode | RequestError::Compatibility) => return,
        }
        self.completed += 1;
        self.total_latency = self.total_latency.saturating_add(elapsed);
        self.max_latency = self.max_latency.max(elapsed);
    }
}
