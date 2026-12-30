use std::{num::NonZeroUsize, time::Duration};

use paint_core::{
    CatalogCacheConfig, CatalogCacheStats, Client, ClientConfig, ClientContext, Error,
};
use serde_json::{Value, json};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn client(server: &MockServer, timeout: Duration) -> Client {
    Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.test".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: Some("synthetic-visitor".into()),
        },
        timeout,
    })
    .unwrap()
}

fn web_config(server: &MockServer) -> ClientConfig {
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
async fn album_details_preserve_the_audio_playlist_id_from_the_play_button() {
    use wiremock::matchers::body_partial_json;
    let server = MockServer::start().await;
    let mut response: Value = serde_json::from_str(include_str!("fixtures/album.json")).unwrap();
    let header = response.pointer_mut("/contents/twoColumnBrowseResultsRenderer/tabs/0/tabRenderer/content/sectionListRenderer/contents/0/musicResponsiveHeaderRenderer").unwrap();
    header["buttons"] = json!([
        {"musicPlayButtonRenderer": {"playNavigationEndpoint": {
            "watchPlaylistEndpoint": {"playlistId": "OLAK5uy_albumAudio"}
        }}}
    ]);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "MPREbTestAlbum"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(1)
        .mount(&server)
        .await;
    let details = client(&server, Duration::from_secs(2))
        .album_details("MPREbTestAlbum")
        .await
        .unwrap();
    assert_eq!(details.album.title, "Álbum de prueba");
    assert_eq!(
        details.audio_playlist_id.as_deref(),
        Some("OLAK5uy_albumAudio")
    );
}

#[tokio::test]
async fn tuned_radio_keeps_the_tuning_when_reading_its_continuation() {
    use paint_core::{RadioDiscovery, RadioMood, RadioTuning, RadioVariety};
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    let radio_payload = |token: &str, id: &str| {
        json!({
            "onResponseReceivedActions": [{"appendContinuationItemsAction": {"continuationItems": [
                {"playlistPanelVideoRenderer": {"videoId": id, "title": {"simpleText": "Recomendación"}}},
                {"continuationItemRenderer": {"continuationEndpoint": {
                    "continuationCommand": {"token": token}
                }}}
            ]}}]
        })
    };
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(body_partial_json(
            json!({"playlistId": "RDATmXiXrZvdemoTrack01"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(radio_payload("radio-more", "demoTrack02")),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(body_partial_json(
            json!({"playlistId": "RDATmXiXrZvdemoTrack01", "continuation": "radio-more"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(radio_payload("radio-next", "demoTrack03")),
        )
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Duration::from_secs(2));
    let radio = client
        .tuned_radio(
            "demoTrack01",
            RadioTuning {
                mood: Some(RadioMood::Chill),
                discovery: Some(RadioDiscovery::Discover),
                variety: Some(RadioVariety::High),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(radio.tracks[0].video_id, "demoTrack02");
    let next = client
        .radio_next(&radio.continuation.unwrap())
        .await
        .unwrap();
    assert_eq!(next.tracks[0].video_id, "demoTrack03");
}

#[tokio::test]
async fn collection_radio_uses_the_collection_id_without_a_fake_video_seed() {
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(body_partial_json(json!({"playlistId": "RDAMPLPLcollection"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "onResponseReceivedActions": [{"appendContinuationItemsAction": {"continuationItems": []}}]
        }))).expect(1).mount(&server).await;
    let client = client(&server, Duration::from_secs(2));
    client.collection_radio("VLPLcollection").await.unwrap();
    let sent = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert!(body.get("videoId").is_none());
}

#[tokio::test]
async fn unavailable_related_tab_does_not_issue_a_browse_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"singleColumnMusicWatchNextResultsRenderer": {"tabbedRenderer": {
                "watchNextTabbedResultsRenderer": {"tabs": [
                    {"tabRenderer": {"unselectable": true, "endpoint": {"browseEndpoint": {
                        "browseId": "MPTRdisabled",
                        "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
                            "pageType": "MUSIC_PAGE_TYPE_TRACK_RELATED"
                        }}
                    }}}}
                ]}
            }}}
        }))).expect(1).mount(&server).await;
    let client = client(&server, Duration::from_secs(2));
    assert!(client.track_related("demoTrack01").await.unwrap().is_none());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn track_related_follows_the_destination_issued_by_the_related_tab() {
    use wiremock::matchers::body_partial_json;
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(body_partial_json(json!({"videoId": "demoTrack01"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"singleColumnMusicWatchNextResultsRenderer": {"tabbedRenderer": {
                "watchNextTabbedResultsRenderer": {"tabs": [
                    {"tabRenderer": {"title": "Letras", "endpoint": {"browseEndpoint": {
                        "browseId": "MPLYTignored"
                    }}}},
                    {"tabRenderer": {"endpoint": {"browseEndpoint": {
                        "browseId": "MPTRopaque", "params": "issued-params",
                        "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
                            "pageType": "MUSIC_PAGE_TYPE_TRACK_RELATED"
                        }}
                    }}}}
                ]}
            }}}
        }))).expect(1).mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "MPTRopaque", "params": "issued-params"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"sectionListRenderer": {"contents": [
                {"musicShelfRenderer": {"title": {"simpleText": "También te puede gustar"}, "contents": []}}
            ]}}
        }))).expect(1).mount(&server).await;

    let client = client(&server, Duration::from_secs(2));
    let related = client.track_related("demoTrack01").await.unwrap().unwrap();
    assert_eq!(
        related.sections[0].title.as_deref(),
        Some("También te puede gustar")
    );
}

#[tokio::test]
async fn public_discovery_reads_an_explore_shelf_and_its_continuation() {
    use paint_core::{PublicFeed, SuggestionHit};
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    let row = |id: &str| {
        json!({"musicResponsiveListItemRenderer": {
                "playlistItemData": {"videoId": id},
                "flexColumns": [
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "Canción"}}},
                    {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "Artista"}}}
                ]
        }})
    };
    let shelf = |id: &str| {
        json!({"musicCarouselShelfRenderer": {
            "header": {"musicCarouselShelfBasicHeaderRenderer": {"title": {"simpleText": "Novedades"}}},
            "contents": [row(id)]
        }})
    };
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_explore"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"contents": {
            "singleColumnBrowseResultsRenderer": {"tabs": [
                {"tabRenderer": {"content": {"sectionListRenderer": {
                    "contents": [shelf("demoTrack01")],
                    "continuations": [{"nextContinuationData": {"continuation": "explore-next"}}]
                }}}}
            ]}
        }})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "explore-next"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "onResponseReceivedActions": [{"appendContinuationItemsAction": {
                "continuationItems": [row("demoTrack02")]
            }}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Duration::from_secs(2));
    let first = client.public_feed(PublicFeed::Explore).await.unwrap();
    assert_eq!(first.sections[0].title.as_deref(), Some("Novedades"));
    let next = client
        .next_public_feed_page(&first.continuation.unwrap())
        .await
        .unwrap();
    assert!(
        matches!(&next.sections[0].rows[0].hit, SuggestionHit::Track(t) if t.video_id == "demoTrack02")
    );
    assert!(next.continuation.is_none());
}

#[tokio::test]
async fn opens_a_podcast_show_with_episodes_in_the_secondary_column() {
    use wiremock::matchers::{body_partial_json, query_param, query_param_is_missing};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "MPSPPLexample"})))
        .and(query_param_is_missing("continuation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"twoColumnBrowseResultsRenderer": {
                "tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                    {"musicResponsiveHeaderRenderer": {
                        "title": {"runs": [{"text": "Programa"}]},
                        "straplineTextOne": {"runs": [{"text": "Canal"}]},
                        "description": {"musicDescriptionShelfRenderer": {
                            "description": {"runs": [{"text": "Descripción del programa"}]}
                        }}
                    }}
                ]}}}}],
                "secondaryContents": {"sectionListRenderer": {"contents": [
                    {"musicShelfRenderer": {"contents": [
                        {"musicMultiRowListItemRenderer": {
                            "title": {"runs": [{"text": "Episodio uno",
                                "navigationEndpoint": {"browseEndpoint": {"browseId": "MPEDdemoTrack01"}}
                            }]},
                            "onTap": {"watchEndpoint": {"videoId": "demoTrack01"}}
                        }}
                    ], "continuations": [{"nextContinuationData": {"continuation": "episode-next"}}]}}
                ]}}
            }}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(query_param("continuation", "episode-next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "continuationContents": {"musicShelfContinuation": {"contents": [
                {"musicMultiRowListItemRenderer": {
                    "title": {"simpleText": "Episodio dos"},
                    "onTap": {"watchEndpoint": {"videoId": "demoTrack02"}}
                }}
            ]}}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Duration::from_secs(2));
    let show = client.podcast_show("MPSPPLexample").await.unwrap();
    assert_eq!(show.title, "Programa");
    assert_eq!(show.author.as_deref(), Some("Canal"));
    assert_eq!(
        show.description.as_deref(),
        Some("Descripción del programa")
    );
    assert_eq!(show.episodes[0].video_id, "demoTrack01");
    assert_eq!(show.episodes[0].title, "Episodio uno");
    let next = client
        .next_podcast_episodes(&show.continuation.unwrap())
        .await
        .unwrap();
    assert_eq!(next.episodes[0].video_id, "demoTrack02");
    assert!(next.continuation.is_none());
}

#[tokio::test]
async fn opens_a_podcast_episode_and_keeps_its_show_and_progress() {
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "MPEDdemoTrack01"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "header": {"musicResponsiveHeaderRenderer": {
                "title": {"simpleText": "Un episodio"},
                "straplineTextOne": {"runs": [{"text": "Programa",
                    "navigationEndpoint": {"browseEndpoint": {"browseId": "MPSPPLexample"}}
                }]},
                "subtitle": {"simpleText": "6 de diciembre"},
                "progress": {"musicPlaybackProgressRenderer": {
                    "playbackProgressPercentage": 42,
                    "durationText": {"runs": [{"text": "42%"}, {"text": "12:30"}]}
                }}
            }},
            "contents": {"twoColumnBrowseResultsRenderer": {
                "secondaryContents": {"sectionListRenderer": {"contents": [
                    {"musicDescriptionShelfRenderer": {
                        "description": {"simpleText": "Notas del episodio"}
                    }}
                ]}}
            }}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let details = client(&server, Duration::from_secs(2))
        .podcast_episode("demoTrack01")
        .await
        .unwrap();
    assert_eq!(details.episode.title, "Un episodio");
    assert_eq!(details.episode.duration_seconds, Some(750));
    assert_eq!(details.show_browse_id.as_deref(), Some("MPSPPLexample"));
    assert_eq!(details.show_title.as_deref(), Some("Programa"));
    assert_eq!(details.description.as_deref(), Some("Notas del episodio"));
    assert_eq!(details.playback_progress_percent, Some(42));
}

#[tokio::test]
async fn catalog_search_types_podcast_shows_and_episodes_separately_from_music() {
    use paint_core::{SearchCategory, SuggestionHit};
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    let item = |id: &str, page_type: &str, title: &str| {
        json!({
            "musicResponsiveListItemRenderer": {
                "navigationEndpoint": {"browseEndpoint": {
                    "browseId": id,
                    "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
                        "pageType": page_type
                    }}
                }},
                "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {
                    "text": {"runs": [{"text": title}]}
                }}]
            }
        })
    };
    let section = json!({"contents": {"sectionListRenderer": {"contents": [
        {"musicShelfRenderer": {"contents": [
            item("MPSPPLexample", "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE", "Programa"),
            item("MPEDdemoTrack01", "MUSIC_PAGE_TYPE_PODCAST_EPISODE_DETAIL_PAGE", "Episodio")
        ]}}
    ]}}});
    for filter in [
        "EgWKAQJQAWoMEA4QChADEAQQCRAF",
        "EgWKAQJIAWoMEA4QChADEAQQCRAF",
    ] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .and(body_partial_json(
                json!({"query": "prueba", "params": filter}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(&section))
            .expect(1)
            .mount(&server)
            .await;
    }
    let client = client(&server, Duration::from_secs(2));
    let shows = client
        .search_catalog("prueba", SearchCategory::Podcasts)
        .await
        .unwrap();
    assert!(
        matches!(shows.hits.as_slice(), [SuggestionHit::PodcastShow(show)]
        if show.browse_id == "MPSPPLexample" && show.title == "Programa")
    );
    let episodes = client
        .search_catalog("prueba", SearchCategory::Episodes)
        .await
        .unwrap();
    assert!(
        matches!(episodes.hits.as_slice(), [SuggestionHit::PodcastEpisode(episode)]
        if episode.video_id == "demoTrack01" && episode.title == "Episodio")
    );
}

#[tokio::test]
async fn mood_directory_links_to_a_category_page_using_the_issued_parameters() {
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_moods_and_genres"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"contents": {
            "singleColumnBrowseResultsRenderer": {"tabs": [
                {"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                    {"gridRenderer": {
                        "header": {"gridHeaderRenderer": {"title": {"simpleText": "Géneros"}}},
                        "items": [
                            {"musicNavigationButtonRenderer": {
                                "buttonText": {"simpleText": "Jazz"},
                                "clickCommand": {"browseEndpoint": {"params": "jazz-opaque"}}
                            }},
                            {"musicNavigationButtonRenderer": {"buttonText": {"simpleText": "Incompleto"}}}
                        ]
                    }}
                ]}}}}
            ]}
        }})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_moods_and_genres_category", "params": "jazz-opaque"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"contents": {
            "singleColumnBrowseResultsRenderer": {"tabs": [
                {"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                    {"musicShelfRenderer": {"title": {"simpleText": "Jazz nuevo"}, "contents": []}}
                ]}}}}
            ]}
        }})))
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Duration::from_secs(2));
    let groups = client.moods_and_genres().await.unwrap();
    assert_eq!(groups[0].title, "Géneros");
    assert_eq!(groups[0].categories.len(), 1);
    let jazz = &groups[0].categories[0];
    assert_eq!(jazz.title, "Jazz");
    let page = client.mood_or_genre(jazz).await.unwrap();
    assert_eq!(page.sections[0].title.as_deref(), Some("Jazz nuevo"));
}

#[tokio::test]
async fn song_credits_keep_roles_and_multiple_people_per_role() {
    use paint_core::SearchCategory;
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"sectionListRenderer": {"contents": [
                {"musicShelfRenderer": {"contents": [
                    {"musicResponsiveListItemRenderer": {
                        "playlistItemData": {"videoId": "demoTrack01"},
                        "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {
                            "text": {"simpleText": "Una canción"}
                        }}],
                        "menu": {"menuRenderer": {"items": [{"menuNavigationItemRenderer": {
                            "navigationEndpoint": {"browseEndpoint": {"browseId": "MPTCcreditsOpaque"}}
                        }}]}}
                    }}
                ]}}
            ]}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "MPTCcreditsOpaque"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"contents": {
                "dismissableDialogRenderer": {"sections": [
                    {"dismissableDialogContentSectionRenderer": {
                        "title": {"runs": [{"text": "Composición"}]},
                        "subtitle": {"runs": [{"text": "Ana\nLuis"}]}
                    }}
                ]}
            }})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Duration::from_secs(2));
    let results = client
        .search_catalog("Una canción", SearchCategory::Songs)
        .await
        .unwrap();
    let credits_id = results.sections[0].rows[0]
        .credits_browse_id
        .as_deref()
        .unwrap();
    let credits = client.song_credits(credits_id).await.unwrap();
    assert_eq!(credits.len(), 1);
    assert_eq!(credits[0].role, "Composición");
    assert_eq!(credits[0].names, ["Ana", "Luis"]);
}

#[tokio::test]
async fn song_credits_accept_missing_credits_without_masking_other_http_errors() {
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    for (id, status) in [("demoTrack01", 404), ("demoTrack02", 403)] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/browse"))
            .and(body_partial_json(json!({"browseId": format!("MPTC{id}")})))
            .respond_with(ResponseTemplate::new(status))
            .expect(1)
            .mount(&server)
            .await;
    }
    let client = client(&server, Duration::from_secs(2));
    assert!(
        client
            .song_credits("MPTCdemoTrack01")
            .await
            .unwrap()
            .is_empty()
    );
    assert!(client.song_credits("MPTCdemoTrack02").await.is_err());
}

#[tokio::test]
async fn suggestions_fetch_text_and_direct_hits_with_the_anonymous_context() {
    use paint_core::SuggestionHit;

    let server = MockServer::start().await;
    let col = |title: &str| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title}]}}});
    let browse = |id: &str, kind: &str, title: &str| {
        json!({"musicResponsiveListItemRenderer": {
            "flexColumns": [col(title)],
            "thumbnail": {"musicThumbnailRenderer": {"thumbnail": {"thumbnails": [{"url": "https://lh3.googleusercontent.com/cover", "width": 60, "height": 60}]}}},
            "navigationEndpoint": {"browseEndpoint": {"browseId": id,
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": kind}}}}
        }})
    };
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/music/get_search_suggestions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"contents": [
            {"searchSuggestionsSectionRenderer": {"contents": [
                {"searchSuggestionRenderer": {"suggestion": {"runs": [{"text":"Pégate", "bold": true}, {"text":" Más"}]}}},
                {"searchSuggestionRenderer": {"suggestion": {"simpleText":"pégate más"}}},
                {"historySuggestionRenderer": {"suggestion": {"simpleText":"historial privado"}}}
            ]}},
            {"searchSuggestionsSectionRenderer": {"contents": [
                {"unsupportedRenderer": {}},
                {"musicResponsiveListItemRenderer": {"playlistItemData": {"videoId":"BtprzsSbQZ0"}, "flexColumns": [col("Pégate Más"), col("Lenny")]}},
                browse("UCexampleArtist", "MUSIC_PAGE_TYPE_ARTIST", "Lenny"),
                browse("MPREbExample", "MUSIC_PAGE_TYPE_ALBUM", "My World 2")
            ]}}
        ]})))
        .expect(1)
        .mount(&server).await;

    let client = client(&server, Duration::from_secs(2));
    assert!(
        client
            .search_suggestions(" \t")
            .await
            .unwrap()
            .terms
            .is_empty()
    );
    let suggestions = client.search_suggestions(" Pégate ").await.unwrap();
    assert_eq!(suggestions.terms, ["Pégate Más"]);
    assert!(
        matches!(&suggestions.hits[..], [SuggestionHit::Track(track), SuggestionHit::Artist { browse_id: artist, title: artist_title, thumbnails: artist_art }, SuggestionHit::Album { browse_id: album, title: album_title, thumbnails: album_art }]
        if track.video_id == "BtprzsSbQZ0" && track.artists == ["Lenny"]
        && artist == "UCexampleArtist" && artist_title == "Lenny"
        && album == "MPREbExample" && album_title == "My World 2"
        && artist_art[0].width == Some(60) && album_art[0].url.ends_with("/cover"))
    );

    let requests = server.received_requests().await.unwrap();
    let body: Value = requests[0].body_json().unwrap();
    assert_eq!(body["input"], "Pégate");
    assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
    assert_eq!(body["context"]["client"]["hl"], "es");
    assert_eq!(body["context"]["client"]["gl"], "PE");
    assert!(!requests[0].headers.contains_key("authorization"));
    assert_eq!(
        client.diagnostics().operations.suggestions.http.successful,
        1
    );
}

#[tokio::test]
async fn catalog_search_keeps_category_filters_and_continuations() {
    use paint_core::{SearchCategory, SuggestionHit};
    use wiremock::matchers::body_partial_json;

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(body_partial_json(json!({"query":"prueba"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/initial.json"), "application/json"),
        )
        .expect(2)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(body_partial_json(json!({"continuation":"test+/=token"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/next.json"), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let client = client(&server, Duration::from_secs(2));
    let mixed = client
        .search_catalog(" prueba ", SearchCategory::All)
        .await
        .unwrap();
    assert!(
        matches!(&mixed.hits[..], [SuggestionHit::Track(track)] if track.video_id == "demoTrack01")
    );
    let page = client
        .search_catalog("prueba", SearchCategory::Songs)
        .await
        .unwrap();
    let next = client
        .next_catalog_page(SearchCategory::Songs, &page.continuation.unwrap())
        .await
        .unwrap();
    assert!(
        matches!(&next.hits[..], [SuggestionHit::Track(track)] if track.video_id == "demoTrack02")
    );
    let requests = server.received_requests().await.unwrap();
    let mixed_body: Value = requests[0].body_json().unwrap();
    let category_body: Value = requests[1].body_json().unwrap();
    assert!(mixed_body.get("params").is_none());
    assert_eq!(
        category_body["params"],
        "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D"
    );
}

#[tokio::test]
async fn suggestions_report_an_incompatible_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/music/get_search_suggestions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"contents": {}})))
        .mount(&server)
        .await;
    let client = client(&server, Duration::from_secs(2));
    assert!(matches!(
        client.search_suggestions("daft").await,
        Err(Error::Compatibility)
    ));
    assert_eq!(
        client
            .diagnostics()
            .operations
            .suggestions
            .incompatible_responses,
        1
    );
}

#[tokio::test]
async fn saved_suggestions_keep_youtube_music_rank_with_one_request_per_prefix() {
    // Captured anonymously with WEB_REMIX (es-PE). These are the terms and
    // targets in ytm-rs's text and direct-result sections, in response order.
    let cases = [
        (
            "Pégate",
            include_str!("fixtures/suggestions-pegate.json"),
            &[
                "pegate",
                "pegateme",
                "pegate mas",
                "pégate",
                "pegate ricky martin",
                "pegate pegate",
            ][..],
            &["QAeK3NsIrqQ", "KHt0xXcbpRw", "BtprzsSbQZ0", "NP1WFhmofK0"][..],
        ),
        (
            "daft punk",
            include_str!("fixtures/suggestions-daft.json"),
            &[
                "daft punk",
                "daft punk instant crush",
                "daft punk get lucky",
                "daft punk veridis quo",
                "daft punk one more time",
                "daft punk something about us",
            ],
            &[
                "artist:UCRr1xG_2WIDs18a6cIiCxeA",
                "khnokW3Mw24",
                "4D7u5KF7SP8",
                "qe8Q7mjxjig",
                "wU26xVT_vBU",
            ],
        ),
        (
            "random access memories",
            include_str!("fixtures/suggestions-memories.json"),
            &[
                "random access memories",
                "random access memories full album",
                "daft punk random access memories",
                "random access memories daft punk",
                "random access memories drumless edition",
                "random access memories teaser",
            ],
            &["album:MPREb_K8qWMWVqXGi"],
        ),
        // Capture-derived variants exercise duplicated display phrases and
        // media IDs, a fallback query/ID and a longer ranked hit section.
        (
            "daft punk variantes",
            include_str!("fixtures/suggestions-variants.json"),
            &[
                "daft punk",
                "daft punk discovery",
                "daft punk instant crush",
                "daft punk get lucky",
                "daft punk veridis quo",
                "daft punk one more time",
                "daft punk something about us",
            ],
            &[
                "artist:UCRr1xG_2WIDs18a6cIiCxeA",
                "khnokW3Mw24",
                "album:OLAK5uy_ExampleAlbum",
                "4D7u5KF7SP8",
                "qe8Q7mjxjig",
                "wU26xVT_vBU",
                "QAeK3NsIrqQ",
                "KHt0xXcbpRw",
                "BtprzsSbQZ0",
                "NP1WFhmofK0",
                "album:MPREb_K8qWMWVqXGi",
            ],
        ),
    ];
    let server = MockServer::start().await;
    let catalog = client(&server, Duration::from_secs(2));
    for (prefix, body, terms, hits) in cases {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/music/get_search_suggestions"))
            .and(wiremock::matchers::body_partial_json(
                json!({"input": prefix}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "application/json"))
            .expect(1)
            .mount(&server)
            .await;

        let suggestions = catalog.search_suggestions(prefix).await.unwrap();
        assert_eq!(suggestions.terms, terms, "{prefix}");
        let targets: Vec<_> = suggestions
            .hits
            .iter()
            .map(|hit| match hit {
                paint_core::SuggestionHit::Track(track) => {
                    if track.video_id == "4D7u5KF7SP8" {
                        assert_eq!(
                            track.artists,
                            ["Daft Punk", "Pharrell Williams", "Nile Rodgers"]
                        );
                        assert_eq!(track.album_title.as_deref(), Some("Random Access Memories"));
                    }
                    track.video_id.clone()
                }
                paint_core::SuggestionHit::Artist { browse_id, .. } => {
                    format!("artist:{browse_id}")
                }
                paint_core::SuggestionHit::Album { browse_id, .. } => format!("album:{browse_id}"),
                _ => panic!("unexpected suggestion"),
            })
            .collect();
        assert_eq!(targets, hits, "{prefix}");
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

struct CatalogDirectory(std::path::PathBuf);

impl CatalogDirectory {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};

        static SEQUENCE: AtomicU64 = AtomicU64::new(0);
        let path = std::env::temp_dir().join(format!(
            "paint-core-catalog-{}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            SEQUENCE.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for CatalogDirectory {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn caches_successful_first_pages_per_client_and_search_filter() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("{", "application/json"))
        .with_priority(1)
        .up_to_n_times(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .with_priority(2)
        .mount(&server)
        .await;

    let timeout = Duration::from_secs(2);
    let cache = CatalogCacheConfig {
        ttl: Duration::from_secs(60),
        capacity: NonZeroUsize::new(2).unwrap(),
    };
    let first = client(&server, timeout).with_catalog_cache(cache);
    let second = client(&server, timeout).with_catalog_cache(cache);

    assert!(first.search_audio_tracks("Pégate Más").await.is_err());
    let audio = first.search_audio_tracks("Pégate Más").await.unwrap();
    assert!(audio.is_empty());
    assert_eq!(
        first.search_audio_tracks("  Pégate Más  ").await.unwrap(),
        audio
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);

    first
        .search_official_music_videos("Pégate Más")
        .await
        .unwrap();
    first.search_audio_tracks("Pégate Más").await.unwrap();
    first.search_audio_tracks("Otra canción").await.unwrap();
    first.search_audio_tracks("Pégate Más").await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 4);

    first
        .search_official_music_videos("Pégate Más")
        .await
        .unwrap();
    second.search_audio_tracks("Pégate Más").await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 6);

    assert!(matches!(
        first.search_audio_tracks("  ").await,
        Err(Error::EmptyQuery)
    ));
    let CatalogCacheStats {
        hits,
        misses,
        evictions,
        expirations,
        entries,
        ..
    } = first.catalog_cache_stats().unwrap();
    assert_eq!(
        (hits, misses, evictions, expirations, entries),
        (3, 5, 2, 0, 2)
    );
    assert_eq!(first.clear_catalog_cache(), 2);
    assert_eq!(first.catalog_cache_stats().unwrap().entries, 0);
    assert_eq!(first.catalog_cache_stats().unwrap().hits, 3);
    second.search_audio_tracks("Pégate Más").await.unwrap();
    first.search_audio_tracks("Pégate Más").await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 7);

    let disabled = client(&server, timeout).with_catalog_cache(CatalogCacheConfig {
        ttl: Duration::ZERO,
        capacity: cache.capacity,
    });
    assert_eq!(disabled.catalog_cache_stats(), None);
    assert_eq!(disabled.clear_catalog_cache(), 0);
}

#[tokio::test]
async fn restores_and_clears_the_persistent_catalog_cache() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .expect(2)
        .mount(&server)
        .await;
    let directory = CatalogDirectory::new();
    let config = CatalogCacheConfig {
        ttl: Duration::from_secs(60),
        capacity: NonZeroUsize::new(4).unwrap(),
    };
    let start = || {
        client(&server, Duration::from_secs(2)).with_persistent_catalog_cache(
            config,
            &directory.0,
            NonZeroUsize::new(4096).unwrap(),
        )
    };

    let first = start().unwrap();
    assert!(start().is_err());
    first.search_audio_tracks("Pégate Más").await.unwrap();
    drop(first);
    let restarted = start().unwrap();
    assert_eq!(restarted.catalog_cache_stats().unwrap().entries, 1);
    restarted.search_audio_tracks("Pégate Más").await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert_eq!(restarted.clear_catalog_cache(), 1);
    drop(restarted);

    let cleared = start().unwrap();
    assert_eq!(cleared.catalog_cache_stats().unwrap().entries, 0);
    cleared.search_audio_tracks("Pégate Más").await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn persistent_catalog_cache_bounds_recovery_and_context_isolation() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .expect(2)
        .mount(&server)
        .await;
    let directory = CatalogDirectory::new();
    let file = directory.0.join("catalog.json");
    let config = CatalogCacheConfig {
        ttl: Duration::from_secs(60),
        capacity: NonZeroUsize::new(4).unwrap(),
    };
    let limit = NonZeroUsize::new(384).unwrap();
    let timeout = Duration::from_secs(2);
    let start =
        || client(&server, timeout).with_persistent_catalog_cache(config, &directory.0, limit);

    std::fs::write(&file, b"{").unwrap();
    let recovered = start().unwrap();
    assert_eq!(recovered.catalog_cache_stats().unwrap().entries, 0);
    recovered.search_audio_tracks("Pégate Más").await.unwrap();
    recovered
        .search_audio_tracks(&"x".repeat(500))
        .await
        .unwrap();
    assert_eq!(recovered.catalog_cache_stats().unwrap().entries, 2);
    assert_eq!(
        recovered.catalog_cache_stats().unwrap().persistence_errors,
        0
    );
    drop(recovered);
    let bytes = std::fs::read(&file).unwrap();
    assert!(bytes.len() <= limit.get());
    let mut snapshot: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(snapshot["entries"].as_array().unwrap().len(), 1);
    assert_eq!(snapshot["entries"][0]["query"], "Pégate Más");
    assert!(
        !String::from_utf8(bytes)
            .unwrap()
            .contains("synthetic-visitor")
    );

    let mut different = web_config(&server);
    different.context.client_version = "1.test".into();
    let other = Client::new(different)
        .unwrap()
        .with_persistent_catalog_cache(config, &directory.0, limit)
        .unwrap();
    assert_eq!(other.catalog_cache_stats().unwrap().entries, 0);
    drop(other);
    assert_eq!(start().unwrap().catalog_cache_stats().unwrap().entries, 1);

    snapshot["entries"][0]["saved_at"] = json!({"secs": 10, "nanos": 0});
    std::fs::write(&file, serde_json::to_vec(&snapshot).unwrap()).unwrap();
    assert_eq!(start().unwrap().catalog_cache_stats().unwrap().entries, 0);

    snapshot["version"] = json!(2);
    let future_version = serde_json::to_vec(&snapshot).unwrap();
    std::fs::write(&file, &future_version).unwrap();
    assert!(matches!(start(), Err(error) if error.kind() == std::io::ErrorKind::Unsupported));
    assert_eq!(std::fs::read(&file).unwrap(), future_version);
}

#[tokio::test]
async fn concurrent_catalog_searches_share_the_inner_tube_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw("{", "application/json")
                .set_delay(Duration::from_millis(100)),
        )
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json")
                .set_delay(Duration::from_millis(100)),
        )
        .expect(2)
        .with_priority(2)
        .mount(&server)
        .await;
    let client = client(&server, Duration::from_secs(2)).with_catalog_cache(CatalogCacheConfig {
        ttl: Duration::from_secs(60),
        capacity: NonZeroUsize::new(2).unwrap(),
    });

    let (first, second) = tokio::join!(
        client.search_audio_tracks("Pégate Más"),
        client.search_audio_tracks(" Pégate Más "),
    );
    assert!(matches!(first, Err(Error::Decode)));
    assert!(matches!(second, Err(Error::Decode)));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);

    let (audio, same_audio, video) = tokio::join!(
        client.search_audio_tracks("Pégate Más"),
        client.search_audio_tracks("Pégate Más"),
        client.search_official_music_videos("Pégate Más"),
    );
    assert_eq!(audio.unwrap(), same_audio.unwrap());
    assert!(video.unwrap().is_empty());
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
    assert_eq!(client.catalog_cache_stats().unwrap().entries, 2);
}

#[tokio::test]
async fn request_stats_count_http_outcomes_and_exclude_catalog_cache_hits() {
    let server = MockServer::start().await;
    for (priority, status, body) in [(1, 429, ""), (2, 403, ""), (3, 200, "{"), (4, 200, "{}")] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .respond_with(ResponseTemplate::new(status).set_body_raw(body, "application/json"))
            .with_priority(priority)
            .up_to_n_times(1)
            .mount(&server)
            .await;
    }
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .expect(1)
        .with_priority(5)
        .mount(&server)
        .await;
    let client = client(&server, Duration::from_secs(2)).with_catalog_cache(CatalogCacheConfig {
        ttl: Duration::from_secs(60),
        capacity: NonZeroUsize::MIN,
    });
    assert_eq!(client.request_stats().completed, 0);
    assert!(matches!(
        client.search_audio_tracks(" ").await,
        Err(Error::EmptyQuery)
    ));
    assert!(matches!(
        client.search_audio_tracks("consulta privada").await,
        Err(Error::RateLimited)
    ));
    assert!(matches!(
        client.search_audio_tracks("consulta privada").await,
        Err(Error::HttpStatus(403))
    ));
    assert!(matches!(
        client.search_audio_tracks("consulta privada").await,
        Err(Error::Decode)
    ));
    assert!(matches!(
        client.search_audio_tracks("consulta privada").await,
        Err(Error::Compatibility)
    ));
    client
        .search_audio_tracks("consulta privada")
        .await
        .unwrap();
    client
        .search_audio_tracks("consulta privada")
        .await
        .unwrap();

    let stats = client.request_stats();
    assert_eq!(
        (
            stats.completed,
            stats.successful,
            stats.rate_limited,
            stats.http_errors
        ),
        (5, 3, 1, 1)
    );
    assert!(stats.total_latency >= stats.max_latency);
    let summary = format!("{stats:?}");
    assert!(!summary.contains("consulta privada"));
    assert!(!summary.contains("synthetic-visitor"));

    let report = client.diagnostics();
    assert_eq!(report.schema_version, 1);
    assert_eq!(report.http, stats);
    assert_eq!(report.operations.search.http, stats);
    assert_eq!(report.operations.search.decode_errors, 1);
    assert_eq!(report.operations.search.incompatible_responses, 1);
    assert_eq!(report.catalog_cache.unwrap().hits, 1);
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("consulta privada"));
    assert!(!json.contains("synthetic-visitor"));
    assert!(!json.contains(&server.uri()));
}

#[tokio::test]
async fn retries_a_timeout_once_when_reading_music_home_and_track() {
    let server = MockServer::start().await;
    for (verb, route, body, content_type) in [
        (
            "GET",
            "/",
            r#"<script>ytcfg.set({"INNERTUBE_CLIENT_VERSION":"1.test"});</script>"#,
            "text/html",
        ),
        (
            "POST",
            "/youtubei/v1/next",
            include_str!("fixtures/track-versions.json"),
            "application/json",
        ),
    ] {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(700)))
            .with_priority(1)
            .up_to_n_times(1)
            .expect(1)
            .mount(&server)
            .await;
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, content_type))
            .with_priority(2)
            .expect(1)
            .mount(&server)
            .await;
    }

    let mut config = web_config(&server);
    config.timeout = Duration::from_millis(200);
    let client = Client::with_web_context(config).await.unwrap();
    let result = client.track_versions("BtprzsSbQZ0").await.unwrap();
    assert_eq!(result.selected.track.video_id, "BtprzsSbQZ0");
    let stats = client.request_stats();
    assert_eq!(
        (stats.completed, stats.successful, stats.timeouts),
        (4, 2, 2)
    );
    let report = client.diagnostics();
    assert_eq!(report.operations.web_context.http.completed, 2);
    assert_eq!(report.operations.web_context.http.timeouts, 1);
    assert_eq!(report.operations.track_versions.http.completed, 2);
    assert_eq!(report.operations.track_versions.http.timeouts, 1);
    assert_eq!(report.operations.search.http.completed, 0);
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn identifies_the_stage_and_stops_after_two_timeouts() {
    let server = MockServer::start().await;
    for (verb, route) in [("GET", "/"), ("POST", "/youtubei/v1/next")] {
        Mock::given(method(verb))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_millis(700)))
            .expect(2)
            .mount(&server)
            .await;
    }
    let timeout = Duration::from_millis(200);
    let mut config = web_config(&server);
    config.timeout = timeout;
    let bootstrap_error = Client::with_web_context(config).await.err().unwrap();
    assert!(
        bootstrap_error
            .to_string()
            .contains("portada de YouTube Music")
    );
    let track_error = client(&server, timeout)
        .track_versions("BtprzsSbQZ0")
        .await
        .unwrap_err();
    assert!(
        track_error
            .to_string()
            .contains("consultar la pista seleccionada")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 4);
}

#[tokio::test]
async fn track_lookup_does_not_retry_an_http_rate_limit() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(429))
        .expect(1)
        .mount(&server)
        .await;
    let result = client(&server, Duration::from_secs(2))
        .track_versions("BtprzsSbQZ0")
        .await;
    assert!(matches!(result, Err(Error::RateLimited)));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn discovers_music_web_context_once_for_search_and_continuation() {
    let server = MockServer::start().await;
    let desktop_user_agent = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";
    let desktop_browser = move |request: &wiremock::Request| {
        request
            .headers
            .get("user-agent")
            .and_then(|value| value.to_str().ok())
            == Some(desktop_user_agent)
    };
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            "<html><title>Tu navegador está obsoleto; actualízalo</title></html>",
            "text/html",
        ))
        .with_priority(10)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/"))
        .and(desktop_browser)
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<script>ytcfg.set({"VISITOR_DATA": "visit\u006fr-test"});
            ytcfg.set ({"INNERTUBE_CONTEXT_CLIENT_VERSION": "1.99.3"});</script>"#,
            "text/html",
        ))
        .expect(1)
        .mount(&server)
        .await;
    for (fixture, key) in [
        (include_str!("fixtures/initial.json"), "query"),
        (include_str!("fixtures/next.json"), "continuation"),
    ] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .and(desktop_browser)
            .and(move |request: &wiremock::Request| {
                request
                    .body_json::<Value>()
                    .is_ok_and(|body| body.get(key).is_some())
            })
            .respond_with(ResponseTemplate::new(200).set_body_raw(fixture, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
    }
    let client = Client::with_web_context(web_config(&server)).await.unwrap();
    let first = client.search_songs("canción").await.unwrap();
    let next = client
        .next_page(&first.continuation.unwrap())
        .await
        .unwrap();
    assert_eq!(next.tracks[0].video_id, "demoTrack02");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert!(requests[0].url.query().is_none());
    for request in &requests[1..] {
        let body: Value = request.body_json().unwrap();
        let context = &body["context"]["client"];
        assert_eq!(context["clientVersion"], "1.99.3");
        assert_eq!(context["visitorData"], "visitor-test");
        assert_eq!(context["hl"], "es");
        assert_eq!(context["gl"], "PE");
    }
    for request in requests {
        assert!(!request.headers.contains_key("cookie"));
        assert!(!request.headers.contains_key("authorization"));
    }
}

#[tokio::test]
async fn missing_web_version_stops_before_search() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            r#"<script>ytcfg.set({"VISITOR_DATA":"example"});</script>"#,
            "text/html",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let result = Client::with_web_context(web_config(&server)).await;
    assert!(matches!(result, Err(Error::WebContext)));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn sends_search_and_opaque_continuation_in_the_same_context() {
    let server = MockServer::start().await;
    for (fixture, key) in [
        (include_str!("fixtures/initial.json"), "query"),
        (include_str!("fixtures/next.json"), "continuation"),
    ] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .and(move |request: &wiremock::Request| {
                request
                    .body_json::<Value>()
                    .is_ok_and(|body| body.get(key).is_some())
            })
            .respond_with(ResponseTemplate::new(200).set_body_raw(fixture, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
    }

    let client = client(&server, Duration::from_secs(2));
    let first = client.search_songs(" Canción ").await.unwrap();
    let second = client
        .next_page(&first.continuation.unwrap())
        .await
        .unwrap();
    assert_eq!(first.tracks[0].video_id, "demoTrack01");
    assert_eq!(second.tracks[0].video_id, "demoTrack02");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let initial: Value = requests[0].body_json().unwrap();
    let next: Value = requests[1].body_json().unwrap();
    assert_eq!(initial["query"], "Canción");
    assert_eq!(
        initial["params"],
        "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D"
    );
    assert_eq!(next["continuation"], "test+/=token");
    assert!(next.get("query").is_none());
    assert_eq!(initial["context"], next["context"]);
    assert_eq!(
        initial["context"]["client"],
        json!({
            "clientName": "WEB_REMIX",
            "clientVersion": "1.test",
            "hl": "es",
            "gl": "PE",
            "visitorData": "synthetic-visitor",
        })
    );
    for request in requests {
        assert!(!request.headers.contains_key("authorization"));
        assert!(!request.headers.contains_key("cookie"));
        assert!(!request.headers.contains_key("x-goog-api-key"));
        assert!(!request.url.query_pairs().any(|(key, _)| key == "key"));
    }
}

#[tokio::test]
async fn rejects_blank_query_before_sending_a_request() {
    let server = MockServer::start().await;
    let client = client(&server, Duration::from_secs(2));
    assert!(matches!(
        client.search_songs(" \t").await,
        Err(Error::EmptyQuery)
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn distinguishes_forbidden_rate_limit_and_timeout_without_retrying() {
    for (status, delay) in [
        (403, Duration::ZERO),
        (429, Duration::ZERO),
        (200, Duration::from_millis(500)),
    ] {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(status).set_delay(delay))
            .expect(1)
            .mount(&server)
            .await;
        let timeout = if delay.is_zero() {
            Duration::from_secs(2)
        } else {
            Duration::from_millis(150)
        };
        let error = client(&server, timeout)
            .search_songs("test")
            .await
            .unwrap_err();
        match status {
            403 => assert!(matches!(error, Error::HttpStatus(403))),
            429 => assert!(matches!(error, Error::RateLimited)),
            _ => assert!(matches!(error, Error::Timeout)),
        }
    }
}

#[tokio::test]
async fn rejects_oversized_body_with_no_content_length() {
    use std::io::{BufRead, BufReader, ErrorKind, Write};
    use std::net::TcpListener;
    use std::time::Instant;

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let peer = std::thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut connection = loop {
            match listener.accept() {
                Ok((connection, _)) => break connection,
                Err(error)
                    if error.kind() == ErrorKind::WouldBlock && Instant::now() < deadline =>
                {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("connection not accepted: {error}"),
            }
        };
        connection.set_nonblocking(false).unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        connection
            .set_write_timeout(Some(Duration::from_secs(2)))
            .unwrap();
        let mut reader = BufReader::new(&mut connection);
        let mut line = String::new();
        while reader.read_line(&mut line).unwrap() != 0 {
            if line == "\r\n" {
                break;
            }
            line.clear();
        }
        drop(reader);
        connection
            .write_all(
                b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n",
            )
            .unwrap();
        let block = vec![b'x'; 64 * 1024];
        for _ in 0..65 {
            if connection.write_all(b"10000\r\n").is_err()
                || connection.write_all(&block).is_err()
                || connection.write_all(b"\r\n").is_err()
            {
                return;
            }
        }
        let _ = connection.write_all(b"0\r\n\r\n");
    });

    let client = Client::new(ClientConfig {
        base_url,
        context: ClientContext {
            client_version: "1.test".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let result = client.search_songs("test").await;
    peer.join().unwrap();
    assert!(matches!(result, Err(Error::BodyTooLarge)));
    assert_eq!(client.request_stats().oversized_responses, 1);
}
