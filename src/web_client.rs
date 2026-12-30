use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use paint_core::{
    CatalogCacheConfig, Client, ClientConfig, ClientDiagnostics, Continuation, Error, SearchPage,
};
use tokio::sync::OnceCell;

#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum VersionSource {
    Cache,
    Homepage,
}

pub(crate) struct CommandClient {
    initial: Client,
    initial_source: Option<VersionSource>,
    refreshed: OnceCell<Result<Client, Arc<Error>>>,
    refresh_attempted: AtomicBool,
}

impl CommandClient {
    pub(crate) fn local(config: ClientConfig) -> Result<Self, Error> {
        Ok(Self {
            initial: Client::new(config)?,
            initial_source: None,
            refreshed: OnceCell::new(),
            refresh_attempted: AtomicBool::new(false),
        })
    }

    pub(crate) async fn live(
        mut config: ClientConfig,
        cached_version: Option<String>,
    ) -> Result<Self, Error> {
        let (initial, source) = if let Some(version) = cached_version {
            config.context.client_version = version;
            (Client::new(config)?, VersionSource::Cache)
        } else {
            (
                Client::with_web_context(config).await?,
                VersionSource::Homepage,
            )
        };
        Ok(Self {
            initial,
            initial_source: Some(source),
            refreshed: OnceCell::new(),
            refresh_attempted: AtomicBool::new(false),
        })
    }

    fn active(&self) -> (&Client, Option<VersionSource>) {
        match self.refreshed.get() {
            Some(Ok(client)) => (client, Some(VersionSource::Homepage)),
            _ => (&self.initial, self.initial_source),
        }
    }

    pub(crate) fn version_source(&self) -> Option<VersionSource> {
        self.active().1
    }

    pub(crate) fn version_to_save(&self) -> Option<&str> {
        let (client, source) = self.active();
        (source == Some(VersionSource::Homepage)).then(|| client.client_version())
    }

    pub(crate) fn refresh_attempted(&self) -> bool {
        self.refresh_attempted.load(Ordering::Relaxed)
    }

    pub(crate) fn diagnostics(&self) -> ClientDiagnostics {
        self.initial.diagnostics()
    }

    pub(crate) fn enable_track_search_cache(&mut self, directory: &Path) {
        let config = CatalogCacheConfig {
            ttl: Duration::from_secs(10 * 60),
            capacity: NonZeroUsize::new(32).unwrap(),
        };
        // Lock contention or a filesystem error leaves the track lookup available.
        let _ = self.initial.configure_persistent_catalog_cache(
            config,
            directory,
            NonZeroUsize::new(512 * 1024).unwrap(),
        );
    }

    async fn request_with_source<T>(
        &self,
        operation: impl AsyncFn(&Client, Option<VersionSource>) -> Result<T, Error>,
    ) -> Result<(T, Option<VersionSource>), Error> {
        let (client, source) = self.active();
        match operation(client, source).await {
            Err(
                Error::ClientVersionRejected | Error::Compatibility | Error::TrackCompatibility,
            ) if source == Some(VersionSource::Cache) => {
                let refreshed = self
                    .refreshed
                    .get_or_init(|| async {
                        self.refresh_attempted.store(true, Ordering::Relaxed);
                        self.initial.refresh_web_context().await.map_err(Arc::new)
                    })
                    .await
                    .as_ref()
                    .map_err(|error| Error::CachedWebContextRefresh(Arc::clone(error)))?;
                let source = Some(VersionSource::Homepage);
                operation(refreshed, source)
                    .await
                    .map(|value| (value, source))
            }
            result => result.map(|value| (value, source)),
        }
    }

    pub(crate) async fn request<T>(
        &self,
        operation: impl AsyncFn(&Client) -> Result<T, Error>,
    ) -> Result<T, Error> {
        self.request_with_source(async |client, _| operation(client).await)
            .await
            .map(|(value, _)| value)
    }

    pub(crate) async fn search_songs(
        &self,
        query: &str,
    ) -> Result<(SearchPage, Option<VersionSource>), Error> {
        self.request_with_source(async |client, _| client.search_songs(query).await)
            .await
    }

    pub(crate) async fn next_page(
        &self,
        query: &str,
        cursor: &Continuation,
        cursor_source: Option<VersionSource>,
    ) -> Result<Option<SearchPage>, Error> {
        self.request_with_source(async |client, source| {
            if source == cursor_source {
                return client.next_page(cursor).await.map(Some);
            }

            // Continuations belong to the client context that issued them.
            let first = client.search_songs(query).await?;
            match first.continuation {
                Some(cursor) => client.next_page(&cursor).await.map(Some),
                None => Ok(None),
            }
        })
        .await
        .map(|(value, _)| value)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use paint_core::{ClientConfig, ClientContext, Error};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{CommandClient, VersionSource};

    const HOMEPAGE: &str = r#"<script>ytcfg.set({"INNERTUBE_CLIENT_VERSION":"fresh.1","VISITOR_DATA":"ephemeral-visitor"});</script>"#;

    fn config(server: &MockServer) -> ClientConfig {
        ClientConfig {
            base_url: server.uri(),
            context: ClientContext {
                client_version: String::new(),
                language: "es".into(),
                region: "PE".into(),
                visitor_data: None,
            },
            timeout: Duration::from_secs(2),
        }
    }

    #[tokio::test]
    async fn reuses_a_track_search_across_live_clients() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                include_str!("../tests/fixtures/empty.json"),
                "application/json",
            ))
            .expect(1)
            .mount(&server)
            .await;
        let directory = std::env::temp_dir().join(format!(
            "paint-core-track-cache-{}-{}",
            std::process::id(),
            std::time::SystemTime::UNIX_EPOCH
                .elapsed()
                .unwrap()
                .as_nanos(),
        ));
        for (expected_http, expected_hits) in [(1, 0), (0, 1)] {
            let mut client = CommandClient::live(config(&server), Some("cached.1".into()))
                .await
                .unwrap();
            client.enable_track_search_cache(&directory);
            client
                .request(async |client| client.search_official_music_videos("track").await)
                .await
                .unwrap();
            let report = client.diagnostics();
            assert_eq!(report.operations.videos.http.completed, expected_http);
            assert_eq!(report.catalog_cache.unwrap().hits, expected_hits);
        }
        std::fs::remove_dir_all(directory).unwrap();
    }

    #[tokio::test]
    async fn concurrent_rejections_share_one_refresh_and_retry_once() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(HOMEPAGE)
                    .set_delay(Duration::from_millis(100)),
            )
            .expect(1)
            .mount(&server)
            .await;
        for (version, response) in [
            (
                "cached.1",
                ResponseTemplate::new(400).set_body_json(
                    serde_json::json!({"error":{"details":[{"reason":"INVALID_CLIENT_VERSION"}]}}),
                ),
            ),
            (
                "fresh.1",
                ResponseTemplate::new(200).set_body_raw(
                    include_str!("../tests/fixtures/empty.json"),
                    "application/json",
                ),
            ),
        ] {
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/search"))
                .and(move |request: &wiremock::Request| {
                    let body: serde_json::Value = request.body_json().unwrap();
                    body["context"]["client"]["clientVersion"] == version
                        && if version == "cached.1" {
                            body["context"]["client"].get("visitorData").is_none()
                        } else {
                            body["context"]["client"]["visitorData"] == "ephemeral-visitor"
                        }
                })
                .respond_with(response)
                .expect(2)
                .mount(&server)
                .await;
        }
        let client = CommandClient::live(config(&server), Some("cached.1".into()))
            .await
            .unwrap();
        assert_eq!(client.version_source(), Some(VersionSource::Cache));
        let (songs, videos) = tokio::join!(
            client.request(async |client| client.search_songs("private query").await),
            client
                .request(async |client| client.search_official_music_videos("private query").await),
        );
        songs.unwrap();
        videos.unwrap();
        assert_eq!(client.version_source(), Some(VersionSource::Homepage));
        assert!(client.refresh_attempted());
        assert_eq!(client.version_to_save(), Some("fresh.1"));
        assert_eq!(client.diagnostics().http.completed, 5);
    }

    #[tokio::test]
    async fn rate_limiting_does_not_refresh_a_cached_version() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(500))
            .expect(0)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .respond_with(ResponseTemplate::new(429))
            .expect(1)
            .mount(&server)
            .await;
        let client = CommandClient::live(config(&server), Some("cached.1".into()))
            .await
            .unwrap();
        assert!(matches!(
            client
                .request(async |client| client.search_songs("test").await)
                .await,
            Err(Error::RateLimited)
        ));
        assert_eq!(client.version_source(), Some(VersionSource::Cache));
        assert!(!client.refresh_attempted());
        assert_eq!(client.version_to_save(), None);
    }

    #[tokio::test]
    async fn stops_after_retry_if_the_fresh_response_is_also_incompatible() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(HOMEPAGE))
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(
                include_str!("../tests/fixtures/unsupported.json"),
                "application/json",
            ))
            .expect(2)
            .mount(&server)
            .await;
        let client = CommandClient::live(config(&server), Some("cached.1".into()))
            .await
            .unwrap();
        assert!(matches!(
            client.search_songs("test").await,
            Err(Error::Compatibility)
        ));
        assert_eq!(
            client.diagnostics().operations.songs.incompatible_responses,
            2
        );
        assert_eq!(
            client.diagnostics().operations.web_context.http.completed,
            1
        );
    }

    #[tokio::test]
    async fn refresh_rebuilds_a_continuation_with_the_new_context() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_string(HOMEPAGE))
            .expect(1)
            .mount(&server)
            .await;
        let initial = include_str!("../tests/fixtures/initial.json");
        for (version, cursor) in [("cached.1", "test+/=token"), ("fresh.1", "fresh-cursor")] {
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/search"))
                .and(move |request: &wiremock::Request| {
                    let body: serde_json::Value = request.body_json().unwrap();
                    body["context"]["client"]["clientVersion"] == version && body["query"] == "test"
                })
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_body_raw(initial.replace("test+/=token", cursor), "application/json"),
                )
                .expect(1)
                .mount(&server)
                .await;
            let response = if version == "cached.1" {
                ResponseTemplate::new(200).set_body_json(serde_json::json!({}))
            } else {
                ResponseTemplate::new(200).set_body_raw(
                    include_str!("../tests/fixtures/next.json"),
                    "application/json",
                )
            };
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/search"))
                .and(move |request: &wiremock::Request| {
                    let body: serde_json::Value = request.body_json().unwrap();
                    body["context"]["client"]["clientVersion"] == version
                        && body["continuation"] == cursor
                })
                .respond_with(response)
                .expect(1)
                .mount(&server)
                .await;
        }
        let client = CommandClient::live(config(&server), Some("cached.1".into()))
            .await
            .unwrap();
        let (first, source) = client.search_songs("test").await.unwrap();
        let second = client
            .next_page("test", &first.continuation.unwrap(), source)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(second.tracks[0].video_id, "demoTrack02");
        assert_eq!(client.version_source(), Some(VersionSource::Homepage));
    }
}
