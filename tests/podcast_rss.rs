use std::time::Duration;

use serde_json::json;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use paint_core::{Client, ClientConfig, ClientContext, Error};

const FEED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<rss version="2.0"><channel>
<title>Rust al día</title><description>Noticias del ecosistema</description>
<itunes:author xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">Ana</itunes:author>
<itunes:image xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" href="https://cdn.example/show.jpg"/>
<item><guid>episode-1</guid><title>Edición &amp; compilación</title>
<description>Una charla &lt;amena&gt;</description><pubDate>Sun, 06 Dec 2026 10:00:00 GMT</pubDate>
<itunes:duration xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd">01:02:03</itunes:duration>
<enclosure url="https://cdn.example/episode.mp3" type="audio/mpeg" length="42"/>
<itunes:image xmlns:itunes="http://www.itunes.com/dtds/podcast-1.0.dtd" href="https://cdn.example/episode.jpg"/>
</item></channel></rss>"#;

fn client(server: &MockServer) -> Client {
    Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "test".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap()
}

#[tokio::test]
async fn rss_client_parses_metadata_episode_audio_and_duration() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/feed.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(FEED))
        .expect(1)
        .mount(&server)
        .await;

    let feed = client(&server)
        .podcast_rss_feed(&format!("{}/feed.xml", server.uri()))
        .await
        .unwrap();

    assert_eq!(feed.title, "Rust al día");
    assert_eq!(feed.author.as_deref(), Some("Ana"));
    assert_eq!(
        feed.image_url.as_deref(),
        Some("https://cdn.example/show.jpg")
    );
    assert_eq!(feed.episodes.len(), 1);
    assert_eq!(feed.episodes[0].title, "Edición & compilación");
    assert_eq!(feed.episodes[0].duration_seconds, Some(3723));
    assert_eq!(
        feed.episodes[0].audio_url,
        "https://cdn.example/episode.mp3"
    );
}

#[tokio::test]
async fn rss_feed_rejects_invalid_url_without_requesting_it() {
    let server = MockServer::start().await;
    let client = client(&server);
    for invalid in [
        "file:///etc/passwd",
        "https://user:password@example.com/feed.xml",
        "not a URL",
    ] {
        assert!(matches!(
            client.podcast_rss_feed(invalid).await,
            Err(Error::InvalidConfig(_))
        ));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn rss_feed_rejects_malformed_documents() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/bad.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"title": "not XML"})))
        .expect(1)
        .mount(&server)
        .await;

    assert!(
        client(&server)
            .podcast_rss_feed(&format!("{}/bad.xml", server.uri()))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn rss_feed_reads_standard_nested_channel_image_url() {
    let server = MockServer::start().await;
    let body = r#"<rss><channel><title>Podcast</title><image><url>https://cdn.example/cover.jpg</url></image></channel></rss>"#;
    Mock::given(method("GET"))
        .and(path("/nested.xml"))
        .respond_with(ResponseTemplate::new(200).set_body_string(body))
        .expect(1)
        .mount(&server)
        .await;
    let feed = client(&server)
        .podcast_rss_feed(&format!("{}/nested.xml", server.uri()))
        .await
        .unwrap();
    assert_eq!(
        feed.image_url.as_deref(),
        Some("https://cdn.example/cover.jpg")
    );
}
