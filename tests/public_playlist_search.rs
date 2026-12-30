use std::time::Duration;

use paint_core::{Client, ClientConfig, ClientContext, SearchCategory, SuggestionHit};
use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

#[tokio::test]
async fn searches_both_playlist_categories_and_opens_a_public_playlist() {
    let server = MockServer::start().await;
    let client = Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.test".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let col = |runs| json!({"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":runs}}});
    let art = json!({"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":"https://lh3.googleusercontent.com/cover"}]}}});
    for (category, params, id, name) in [
        (
            SearchCategory::CommunityPlaylists,
            "EgeKAQQoAEABahIQAxAEEAkQDhAKEAUQERAQEBU%3D",
            "PLtestCommunity",
            "Mi selección",
        ),
        (
            SearchCategory::FeaturedPlaylists,
            "EgeKAQQoADgBahIQAxAEEAkQDhAKEAUQERAQEBU%3D",
            "RDCLAKtest",
            "Éxitos",
        ),
    ] {
        let browse_id = format!("VL{id}");
        let rows = json!([{"musicResponsiveListItemRenderer":{
            "navigationEndpoint":{"browseEndpoint":{"browseId":browse_id,
                "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_PLAYLIST"}}}},
            "thumbnail":art,
            "flexColumns":[col(json!([{"text":name}])), col(json!([
                {"text":"Playlist"},{"text":" • "},{"text":"Autora"},{"text":" • "},{"text":"20 canciones"}
            ]))]
        }}]);
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .and(body_partial_json(json!({"query":"éxitos","params":params})))
            .respond_with(ResponseTemplate::new(200).set_body_json(
                json!({"contents":{"sectionListRenderer":{"contents":[
                    {"musicShelfRenderer":{"contents":rows}}
                ]}}}),
            ))
            .expect(1)
            .mount(&server)
            .await;
        let page = client.search_catalog("éxitos", category).await.unwrap();
        assert!(matches!(&page.hits[..], [SuggestionHit::Playlist(result)]
            if result.playlist_id == id && result.title == name && result.author.as_deref() == Some("Autora")
            && result.thumbnails[0].url.ends_with("/cover")));
    }

    let track = |video_id| {
        json!({"musicResponsiveListItemRenderer":{
            "playlistItemData":{"videoId":video_id}, "flexColumns":[col(json!([{"text":"Canción"}]))]
        }})
    };
    let shelf = json!({"musicPlaylistShelfRenderer":{"contents":[track("demoTrack01"), track("demoTrack01")],
        "continuations":[{"nextContinuationData":{"continuation":"playlist-next"}}]
    }});
    Mock::given(method("POST")).and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId":"VLPLtestCommunity"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "header":{"musicDetailHeaderRenderer":{"title":{"simpleText":"Mi selección"},"thumbnail":art}},
            "contents":{"sectionListRenderer":{"contents":[shelf]}}
        }))).expect(1).mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation":"playlist-next"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"continuationContents":{"musicPlaylistShelfContinuation":{
                "contents":[track("demoTrack02")]
            }}}),
        ))
        .expect(1)
        .mount(&server)
        .await;
    let playlist = client.playlist("VLPLtestCommunity").await.unwrap();
    assert_eq!(playlist.playlist_id, "PLtestCommunity");
    assert_eq!(playlist.title, "Mi selección");
    assert_eq!(
        playlist
            .tracks
            .iter()
            .map(|track| track.video_id.as_str())
            .collect::<Vec<_>>(),
        ["demoTrack01", "demoTrack01"]
    );
    let next = client
        .next_playlist_page(&playlist.continuation.unwrap())
        .await
        .unwrap();
    assert_eq!(next.tracks[0].video_id, "demoTrack02");
    assert!(next.continuation.is_none());
    assert!(matches!(
        client.playlist("../private").await,
        Err(paint_core::Error::InvalidPlaylistId)
    ));
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .all(|request| !request.headers.contains_key("authorization"))
    );
}
