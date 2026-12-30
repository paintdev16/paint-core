use std::time::Duration;

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::{Client, ClientConfig, ClientContext, Error, SuggestionHit};

fn client(server: &MockServer) -> Client {
    Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.test".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap()
}

fn page(sections: Vec<Value>) -> Value {
    json!({"contents":{"singleColumnBrowseResultsRenderer":{"tabs":[
        {"tabRenderer":{"content":{"sectionListRenderer":{"contents":sections}}}}
    ]}}})
}

fn browse_target(id: &str, page_type: &str) -> Value {
    json!({"browseEndpoint":{
        "browseId":id,
        "browseEndpointContextSupportedConfigs":{"browseEndpointContextMusicConfig":{"pageType":page_type}}
    }})
}

fn card(title: &str, navigation: Value) -> Value {
    json!({"musicTwoRowItemRenderer":{
        "title":{"runs":[{"text":title,"navigationEndpoint":navigation}]},
        "navigationEndpoint":navigation
    }})
}

fn release(title: &str, id: &str) -> Value {
    card(title, browse_target(id, "MUSIC_PAGE_TYPE_ALBUM"))
}

fn carousel(title: &str, items: Vec<Value>) -> Value {
    json!({"musicCarouselShelfRenderer":{
        "header":{"musicCarouselShelfBasicHeaderRenderer":{"title":{"runs":[{"text":title}]}}},
        "contents":items
    }})
}

#[tokio::test]
async fn country_charts_send_the_selection_without_changing_the_client_region() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({
            "browseId":"FEmusic_charts",
            "formData":{"selectedValues":["JP"]},
            "context":{"client":{"gl":"PE"}}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(vec![carousel(
            "Éxitos de Japón",
            vec![card(
                "Top",
                browse_target("VLPLJapan", "MUSIC_PAGE_TYPE_PLAYLIST"),
            )],
        )])))
        .expect(1)
        .mount(&server)
        .await;
    let result = client(&server).charts_for_country(" jp ").await.unwrap();
    assert_eq!(result.sections[0].title.as_deref(), Some("Éxitos de Japón"));
    assert!(matches!(&result.sections[0].rows[0].hit,
        SuggestionHit::Playlist(playlist) if playlist.playlist_id == "PLJapan"));
}

#[tokio::test]
async fn country_charts_reject_non_ascii_alpha_two_selections_before_http() {
    let server = MockServer::start().await;
    let client = client(&server);
    for country in ["", "USA", "E1", "ÉP", "JP,PE"] {
        assert!(matches!(
            client.charts_for_country(country).await,
            Err(Error::InvalidConfig(_))
        ));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn artist_catalog_retains_separate_localized_sections_and_follows_the_release_link() {
    let server = MockServer::start().await;
    let mut singles = carousel("Sencillos", vec![release("Single", "MPREbSingle")]);
    singles["musicCarouselShelfRenderer"]["header"]["musicCarouselShelfBasicHeaderRenderer"]["moreContentButton"] = json!({"buttonRenderer":{"navigationEndpoint":{"browseEndpoint":{
        "browseId":"UCExample","params":"opaque-single%3D"
    }}}});
    let mut artist = page(vec![
        carousel("Álbumes", vec![release("Album", "MPREbAlbum")]),
        singles,
        carousel(
            "Videoclips",
            vec![card(
                "Clip",
                json!({"watchEndpoint":{"videoId":"aaaaaaaaaaa",
                    "watchEndpointMusicSupportedConfigs":{"watchEndpointMusicConfig":{"musicVideoType":"MUSIC_VIDEO_TYPE_OMV"}}
                }}),
            )],
        ),
        carousel(
            "También te puede gustar",
            vec![card(
                "Related",
                browse_target("UCRelated", "MUSIC_PAGE_TYPE_ARTIST"),
            )],
        ),
    ]);
    artist["header"] = json!({"musicImmersiveHeaderRenderer":{
        "title":{"simpleText":"Artista"},
        "subscriptionButton":{"subscribeButtonRenderer":{"channelId":"UCAuthorOfficial"}},
        "startRadioButton":{"buttonRenderer":{"navigationEndpoint":{"watchPlaylistEndpoint":{"playlistId":"RDEMArtistSeed"}}}}
    }});
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId":"UCExample"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(artist))
        .with_priority(10)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(
            json!({"browseId":"UCExample","params":"opaque-single%3D"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(page(vec![json!({"gridRenderer":{
                "items":[release("Single", "MPREbSingle")],
                "continuations":[{"nextContinuationData":{"continuation":"second="}}]
            }})])),
        )
        .with_priority(5)
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(query_param("continuation", "second="))
        .and(query_param("ctoken", "second="))
        .and(body_partial_json(
            json!({"browseId":"UCExample","params":"opaque-single%3D"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"continuationContents":{
                "gridContinuation":{"items":[release("B-side", "MPREbBside")]}
            }})),
        )
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let artist = client.artist_catalog("UCExample").await.unwrap();
    assert_eq!(artist.artist.title, "Artista");
    assert_eq!(
        artist.subscription_channel_id.as_deref(),
        Some("UCAuthorOfficial")
    );
    assert_eq!(artist.radio_playlist_id.as_deref(), Some("RDEMArtistSeed"));
    assert_eq!(
        artist
            .sections
            .iter()
            .map(|section| section.title.as_deref())
            .collect::<Vec<_>>(),
        [
            Some("Álbumes"),
            Some("Sencillos"),
            Some("Videoclips"),
            Some("También te puede gustar")
        ]
    );
    assert!(matches!(&artist.sections[2].rows[0].hit,
        SuggestionHit::Track(track) if track.video_id == "aaaaaaaaaaa"));
    assert!(matches!(&artist.sections[3].rows[0].hit,
        SuggestionHit::Artist { browse_id, .. } if browse_id == "UCRelated"));
    let link = artist.sections[1].browse_link.as_ref().unwrap();
    let first = client.artist_catalog_section(link).await.unwrap();
    assert!(matches!(&first.rows[0].hit,
        SuggestionHit::Album { browse_id, .. } if browse_id == "MPREbSingle"));
    let next = client
        .next_artist_catalog_section(first.continuation.as_ref().unwrap())
        .await
        .unwrap();
    assert!(matches!(&next.rows[0].hit,
        SuggestionHit::Album { browse_id, .. } if browse_id == "MPREbBside"));
    assert!(next.continuation.is_none());
}

#[tokio::test]
async fn artist_section_sends_modern_continuations_in_the_json_body() {
    use super::ArtistCatalogLink;
    use wiremock::matchers::query_param_is_missing;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(query_param_is_missing("continuation"))
        .and(body_partial_json(json!({"browseId":"UCExample","params":"opaque-discography"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(page(vec![json!({"gridRenderer":{
            "items":[
                release("Album", "MPREbAlbum"),
                {"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"modern="}}}}
            ]
        }})])))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(query_param_is_missing("continuation"))
        .and(query_param_is_missing("ctoken"))
        .and(body_partial_json(json!({"continuation":"modern="})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "onResponseReceivedActions":[{"appendContinuationItemsAction":{"continuationItems":[
                release("Second album", "MPREbSecondAlbum")
            ]}}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server);
    let link = ArtistCatalogLink {
        browse_id: "UCExample".into(),
        params: Some("opaque-discography".into()),
    };
    let initial = client.artist_catalog_section(&link).await.unwrap();
    let next = client
        .next_artist_catalog_section(initial.continuation.as_ref().unwrap())
        .await
        .unwrap();
    assert!(matches!(&next.rows[0].hit,
        SuggestionHit::Album { browse_id, .. } if browse_id == "MPREbSecondAlbum"));
    assert!(next.continuation.is_none());
}

#[test]
fn artist_section_retains_root_legacy_continuation_on_the_selected_tab() {
    use super::ArtistCatalogLink;
    use crate::parser::discovery_catalog::parse_artist_section_page;

    let mut response = page(vec![json!({"gridRenderer": {
        "items":[release("Release", "MPREbRelease")]
    }})]);
    let tabs = response["contents"]["singleColumnBrowseResultsRenderer"]["tabs"]
        .as_array_mut()
        .unwrap();
    tabs[0]["tabRenderer"]["selected"] = json!(true);
    tabs[0]["tabRenderer"]["content"]["sectionListRenderer"]["continuations"] = json!([
        {"nextContinuationData":{"continuation":"active-root="}}
    ]);
    tabs.insert(
        0,
        json!({"tabRenderer":{"content":{"sectionListRenderer":{
            "contents": [],
            "continuations":[{"nextContinuationData":{"continuation":"inactive-root="}}]
        }}}}),
    );
    let link = ArtistCatalogLink {
        browse_id: "UCExample".into(),
        params: None,
    };

    let section =
        parse_artist_section_page(&serde_json::to_vec(&response).unwrap(), &link).unwrap();
    assert_eq!(section.rows.len(), 1);
    assert_eq!(section.continuation.unwrap().token, "active-root=");
}

#[test]
fn artist_section_retains_a_modern_command_after_the_root_shelves() {
    use super::{ArtistCatalogLink, ArtistCursorTransport};
    use crate::parser::discovery_catalog::parse_artist_section_page;

    let response = page(vec![
        json!({"gridRenderer":{"items":[release("Album", "MPREbAlbum")]}}),
        json!({"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{"token":"root-modern="}}}}),
    ]);
    let link = ArtistCatalogLink {
        browse_id: "UCExample".into(),
        params: None,
    };
    let section =
        parse_artist_section_page(&serde_json::to_vec(&response).unwrap(), &link).unwrap();
    let continuation = section.continuation.unwrap();
    assert_eq!(continuation.token, "root-modern=");
    assert!(matches!(
        continuation.transport,
        ArtistCursorTransport::Json
    ));
}
