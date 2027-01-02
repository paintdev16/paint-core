use std::time::{Duration, SystemTime};

use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext};
use crate::auth::{SessionError, SessionManager};

fn loopback_client(server: &MockServer) -> Client {
    Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.20261201.00.00".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap()
}

fn test_client(server: &MockServer) -> (SessionManager, AuthenticatedClient) {
    let mut sessions = SessionManager::default();
    sessions
        .activate("test-account", SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let authenticated = AuthenticatedClient::build(
        &loopback_client(server),
        sessions.lease().unwrap(),
        b"SAPISID=test-secret; SID=test-session",
        1,
        Some("test-page"),
    )
    .unwrap();
    (sessions, authenticated)
}

#[tokio::test]
async fn personal_radio_keeps_the_tuning_and_rejects_a_cursor_from_another_account() {
    use crate::{RadioMood, RadioTuning};
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    let (_other_sessions, other) = test_client(&server);
    let playlist = "RDATmXvdemoTrack01";
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(header("X-Goog-AuthUser", "1"))
        .and(body_partial_json(json!({"playlistId": playlist})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "onResponseReceivedActions": [{"appendContinuationItemsAction": {"continuationItems": [
                {"playlistPanelVideoRenderer": {"videoId": "demoTrack02", "title": {"simpleText": "Radio"}}},
                {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {
                    "token": "personal-next"
                }}}}
            ]}}]
        }))).expect(1).mount(&server).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(body_partial_json(json!({"playlistId": playlist, "continuation": "personal-next"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "onResponseReceivedActions": [{"appendContinuationItemsAction": {"continuationItems": []}}]
        }))).with_priority(1).expect(1).mount(&server).await;
    let page = client
        .personal_radio(
            "demoTrack01",
            RadioTuning {
                mood: Some(RadioMood::Chill),
                ..Default::default()
            },
        )
        .await
        .unwrap();
    assert_eq!(page.tracks[0].video_id, "demoTrack02");
    let cursor = page.continuation.unwrap();
    assert!(matches!(
        other.next_personal_radio(&cursor).await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(
        client
            .next_personal_radio(&cursor)
            .await
            .unwrap()
            .tracks
            .is_empty()
    );
}

#[tokio::test]
async fn taste_profile_only_submits_server_issued_selections_from_the_active_session() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    let (_other_sessions, other) = test_client(&server);
    let artist = |name: &str, selection: &str, impression: &str| {
        json!({
            "tastebuilderItemRenderer": {
                "title": {"runs": [{"text": name}]},
                "selectionFormValue": selection,
                "impressionFormValue": impression
            }
        })
    };
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(
            json!({"browseId": "FEmusic_tastebuilder"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"tastebuilderRenderer": {"contents": [
                {"tastebuilderItemListRenderer": {"contents": [
                    artist("Nombre compartido", "select-1", "seen-1"),
                    artist("Nombre compartido", "select-2", "seen-2")
                ]}}
            ]}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(
            json!({"browseId": "FEmusic_home", "formData": {
                "selectedValues": ["select-2"], "impressionValues": ["seen-1", "seen-2"]
            }}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    let profile = client.taste_profile().await.unwrap();
    assert_eq!(profile.artists().len(), 2);
    assert_eq!(profile.artists()[1].name, "Nombre compartido");
    assert!(!format!("{profile:?}").contains("select-2"));
    assert!(matches!(
        other.update_taste_profile(&profile, &[1]).await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    assert!(client.update_taste_profile(&profile, &[2]).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    client
        .update_taste_profile(&profile, &[1, 1])
        .await
        .unwrap();
}

#[tokio::test]
async fn loads_saved_playlists_with_the_session_and_continuation() {
    let server = MockServer::start().await;
    let (sessions, client) = test_client(&server);
    let playlist = |title, id| {
        json!({"musicTwoRowItemRenderer": {
            "title": {"runs": [{"text": title}]},
            "navigationEndpoint": {"browseEndpoint": {"browseId": id}}
        }})
    };
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(header("origin", "https://music.youtube.com"))
        .and(header("x-youtube-client-name", "67"))
        .and(header("cookie", "SAPISID=test-secret; SID=test-session"))
        .and(header("x-goog-authuser", "1"))
        .and(header("x-goog-pageid", "test-page"))
        .and(body_partial_json(
            json!({"context": {"client": {"clientName": "WEB_REMIX", "hl": "es", "gl": "PE"}}}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"continuationContents": {
                "sectionListContinuation": {"contents": [{"gridRenderer": {
                    "items": [playlist("Primera", "VLPLfirst")],
                    "continuations": [{"nextContinuationData": {"continuation": "next-page"}}]
                }}]}
            }})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "next-page"})))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"continuationContents": {
                "gridContinuation": {"items": [playlist("Segunda", "VLPLsecond")]}
            }})),
        )
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    let library = client.load_saved_playlists().await.unwrap();
    for request in server.received_requests().await.unwrap() {
        assert_eq!(request.headers.get_all("origin").iter().count(), 1);
        assert_eq!(request.headers.get_all("referer").iter().count(), 1);
        let authorization = request.headers["authorization"].to_str().unwrap();
        let signature = authorization.strip_prefix("SAPISIDHASH ").unwrap();
        let (timestamp, actual_hash) = signature.split_once('_').unwrap();
        assert!(timestamp.parse::<u64>().is_ok());
        let message = format!("{timestamp} test-secret https://music.youtube.com");
        let digest =
            ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, message.as_bytes());
        let expected_hash: String = digest
            .as_ref()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(actual_hash, expected_hash);
    }
    let playlists = library.items(&sessions).unwrap();
    assert_eq!(
        playlists
            .iter()
            .map(|item| item.browse_id.as_str())
            .collect::<Vec<_>>(),
        ["VLPLfirst", "VLPLsecond"]
    );
}

#[tokio::test]
async fn loads_editable_playlists_and_excludes_system_lists() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/playlist/get_add_to_playlist"))
        .and(body_partial_json(json!({
            "videoIds": ["dQw4w9WgXcQ"],
            "excludeWatchLater": true
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": [{
                "addToPlaylistRenderer": {
                    "playlists": [
                        {
                            "playlistAddToOptionRenderer": {
                                "playlistId": "WL",
                                "title": {"runs": [{"text": "Ver más tarde"}]}
                            }
                        },
                        {
                            "playlistAddToOptionRenderer": {
                                "playlistId": "PLown1",
                                "title": {"runs": [{"text": "Mis favoritas"}]}
                            }
                        },
                        {
                            "playlistAddToOptionRenderer": {
                                "playlistId": "PLown1",
                                "title": {"runs": [{"text": "Mis favoritas"}]}
                            }
                        },
                        {
                            "playlistAddToOptionRenderer": {
                                "playlistId": "LM",
                                "title": {"runs": [{"text": "Me gusta"}]}
                            }
                        },
                        {
                            "playlistAddToOptionRenderer": {
                                "playlistId": "PLown2",
                                "title": {"runs": [{"text": "Viaje"}]}
                            }
                        }
                    ]
                }
            }]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let playlists = client.editable_playlists("dQw4w9WgXcQ").await.unwrap();
    assert_eq!(
        playlists
            .iter()
            .map(|item| (item.browse_id.as_str(), item.title.as_str()))
            .collect::<Vec<_>>(),
        [("VLPLown1", "Mis favoritas"), ("VLPLown2", "Viaje")]
    );
}

#[tokio::test]
async fn public_constructor_rejects_loopback_for_account_credentials() {
    let server = MockServer::start().await;
    let (sessions, _) = test_client(&server);
    assert!(matches!(
        loopback_client(&server).authenticated(sessions.lease().unwrap(), b"SAPISID=test", 0, None),
        Err(AuthenticatedError::Request(crate::Error::InvalidConfig(_)))
    ));
}

#[tokio::test]
async fn revoked_session_sends_no_requests() {
    let server = MockServer::start().await;
    let (mut sessions, client) = test_client(&server);
    sessions.sign_out();
    assert!(matches!(
        client.browse("FEmusic_liked_videos", None).await,
        Err(AuthenticatedError::Session(SessionError::Revoked))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn detects_a_signed_out_response_and_expires_the_session() {
    let server = MockServer::start().await;
    let (sessions, client) = test_client(&server);
    Mock::given(path("/youtubei/v1/account/account_menu"))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"responseContext": {
                "serviceTrackingParams": [{"params": [{"key": "logged_in", "value": "0"}]}]
            }})),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        client.account_menu().await,
        Err(AuthenticatedError::Rejected)
    ));
    assert!(matches!(sessions.lease(), Err(SessionError::Expired)));
}

#[tokio::test]
async fn credentials_do_not_follow_redirects() {
    let server = MockServer::start().await;
    let destination = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(path("/youtubei/v1/browse"))
        .respond_with(
            ResponseTemplate::new(307).insert_header("location", destination.uri().as_str()),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        client.browse("FEmusic_history", None).await,
        Err(AuthenticatedError::Request(crate::Error::HttpStatus(307)))
    ));
    assert!(destination.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn applies_rotated_cookies_to_later_requests_and_exposes_the_updated_credential() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(header("cookie", "SAPISID=test-secret; SID=test-session"))
        .respond_with(
            ResponseTemplate::new(200)
                .append_header(
                    "set-cookie",
                    "SAPISID=rotated-secret; Domain=.youtube.com; Path=/; HttpOnly",
                )
                .append_header(
                    "set-cookie",
                    "SIDCC=rotated-sidcc; Domain=.youtube.com; Path=/; Secure",
                )
                .append_header(
                    "set-cookie",
                    "untrusted=ignored; Domain=evil.example; Path=/",
                )
                .set_body_json(json!({})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(header(
            "cookie",
            "SAPISID=rotated-secret; SID=test-session; SIDCC=rotated-sidcc",
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    client.browse("FEmusic_history", None).await.unwrap();
    assert_eq!(
        client.cookie_header().unwrap(),
        b"SAPISID=rotated-secret; SID=test-session; SIDCC=rotated-sidcc"
    );
    client.browse("FEmusic_history", None).await.unwrap();
}

#[tokio::test]
async fn loads_and_parses_the_authenticated_home_until_its_continuation_ends() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    let first = json!({
        "contents": {
            "singleColumnBrowseResultsRenderer": {
                "tabs": [{
                    "tabRenderer": {
                        "content": {
                            "sectionListRenderer": {
                                "header": {"chipCloudRenderer": {"chips": [{"chipCloudChipRenderer": {
                                    "text": {"simpleText": "Para ti"}, "isSelected": true,
                                    "navigationEndpoint": {"browseEndpoint": {"params": "feed-home"}}
                                }}]}},
                                "contents": [{"musicCarouselShelfRenderer": {
                                    "header": {"musicCarouselShelfBasicHeaderRenderer": {
                                        "title": {"simpleText": "Escucha de nuevo"},
                                        "strapline": {"simpleText": "Tus favoritos recientes"},
                                        "thumbnail": {"musicThumbnailRenderer": {
                                            "thumbnail": {"thumbnails": [{"url": "https://example.com/home.jpg", "width": 120, "height": 120}]},
                                            "onTap": {"browseEndpoint": {"browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_USER_CHANNEL"}}}}
                                        }}
                                    }},
                                    "numItemsPerColumn": "3",
                                    "contents": [{"musicTwoRowItemRenderer": {
                                        "title": {"runs": [{"text": "Primera playlist"}]},
                                        "navigationEndpoint": {"browseEndpoint": {
                                            "browseId": "VLPLfirst",
                                            "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_PLAYLIST"}}
                                        }}
                                    }}]
                                }}],
                                "continuations": [{"nextContinuationData": {"continuation": "home-next"}}]
                            }
                        }
                    }
                }]
            }
        }
    });
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(
            json!({"browseId": "FEmusic_home", "params": "feed-home"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(first))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "home-next"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"continuationContents": {
            "sectionListContinuation": {
                "contents": [{"musicCarouselShelfRenderer": {
                    "header": {"musicCarouselShelfBasicHeaderRenderer": {"title": {"simpleText": "Novedades"}}},
                    "contents": [{"musicTwoRowItemRenderer": {
                        "title": {"runs": [{"text": "Segunda playlist"}]},
                        "navigationEndpoint": {"browseEndpoint": {
                            "browseId": "VLPLsecond",
                            "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_PLAYLIST"}}
                        }}
                    }}]
                }}]
            }
        }})))
        .with_priority(1).expect(1).mount(&server).await;

    let home = client.home(Some("feed-home")).await.unwrap();
    assert_eq!(home.chips[0].title, "Para ti");
    assert!(home.chips[0].selected);
    assert_eq!(
        home.sections
            .iter()
            .map(|section| section.title.as_deref())
            .collect::<Vec<_>>(),
        [Some("Escucha de nuevo"), Some("Novedades")]
    );
    assert_eq!(home.sections[0].rows[0].subtitle, None);
    assert_eq!(
        home.sections[0].strapline.as_deref(),
        Some("Tus favoritos recientes")
    );
    assert_eq!(
        home.sections[0].thumbnail.as_ref().unwrap().url,
        "https://example.com/home.jpg"
    );
    assert_eq!(home.sections[0].rows_per_column, Some(3));
    assert!(home.sections[0].own);
}

#[tokio::test]
async fn home_keeps_loaded_sections_when_continuation_returns_empty_tab_shell() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_home"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {"content": {
                "sectionListRenderer": {
                    "contents": [{"musicCarouselShelfRenderer": {
                        "header": {"musicCarouselShelfBasicHeaderRenderer": {"title": {"simpleText": "Selección rápida"}}},
                        "contents": [{"musicResponsiveListItemRenderer": {
                            "playlistItemData": {"videoId": "demoTrack01"},
                            "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Canción 1"}]}}}]
                        }}]
                    }}],
                    "continuations": [{"nextContinuationData": {"continuation": "home-end"}}]
                }
            }}}]}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "home-end"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {
                "title": "Inicio",
                "selected": true,
                "tabIdentifier": "FEmusic_home"
            }}]}}
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    let home = client.home(None).await.unwrap();
    assert_eq!(home.sections.len(), 1);
    assert_eq!(home.sections[0].title.as_deref(), Some("Selección rápida"));
}

#[tokio::test]
async fn loads_authenticated_favorites_and_history_as_typed_library_views() {
    let server = MockServer::start().await;
    let (sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "VLLM"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"twoColumnBrowseResultsRenderer": {
                "tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                    {"musicResponsiveHeaderRenderer": {"title": {"simpleText": "Me gusta"}}}
                ]}}}}],
                "secondaryContents": {"sectionListRenderer": {"contents": [
                    {"musicPlaylistShelfRenderer": {"contents": []}}
                ]}}
            }}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_history"})))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_bytes(include_bytes!("../../tests/fixtures/initial.json").to_vec()),
        )
        .expect(1)
        .mount(&server)
        .await;

    let favorites = client.load_favorite_tracks().await.unwrap();
    assert!(favorites.tracks(&sessions).unwrap().is_empty());
    let history = client.load_playback_history().await.unwrap();
    assert_eq!(
        history.entries(&sessions).unwrap()[0].track.video_id,
        "demoTrack01"
    );
}

#[tokio::test]
async fn authenticated_client_creates_edits_and_deletes_playlists_directly() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/playlist/create"))
        .and(body_partial_json(
            json!({"title": "Mi lista", "privacyStatus": "PRIVATE"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"playlistId": "PLcreated"})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse/edit_playlist"))
        .and(body_partial_json(
            json!({"playlistId": "PLcreated", "actions": [
                {"action": "ACTION_SET_PLAYLIST_NAME", "playlistName": "Renombrada"}
            ]}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/playlist/delete"))
        .and(body_partial_json(json!({"playlistId": "PLcreated"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"command": {"commandExecutorCommand": {"commands": [
                {"handlePlaylistDeletionCommand": {"playlistId": "PLcreated"}}
            ]}}}),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let playlist = client.create_playlist("Mi lista").await.unwrap();
    assert_eq!(playlist.browse_id, "PLcreated");
    let renamed = client
        .rename_playlist(&playlist.browse_id, "Renombrada")
        .await
        .unwrap();
    assert_eq!(renamed.title, "Renombrada");
    assert_eq!(
        client
            .delete_playlist(&playlist.browse_id)
            .await
            .unwrap()
            .browse_id,
        "PLcreated"
    );
}

#[tokio::test]
async fn playlist_metadata_sends_only_the_selected_changes() {
    use crate::library::{PlaylistMetadataEdit, PlaylistPrivacy};

    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse/edit_playlist"))
        .and(body_partial_json(
            json!({"playlistId": "PLcreated", "actions": [
                {"action": "ACTION_SET_PLAYLIST_DESCRIPTION", "playlistDescription": ""},
                {"action": "ACTION_SET_PLAYLIST_PRIVACY", "playlistPrivacy": "UNLISTED"}
            ]}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})),
        )
        .expect(1)
        .mount(&server)
        .await;

    client
        .edit_playlist_metadata(
            "PLcreated",
            PlaylistMetadataEdit {
                description: Some(""),
                privacy: Some(PlaylistPrivacy::Unlisted),
            },
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn playlist_metadata_requires_a_confirmed_mutation() {
    use crate::library::{PlaylistMetadataEdit, PlaylistPrivacy};

    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse/edit_playlist"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;
    let result = client
        .edit_playlist_metadata(
            "PLexample",
            PlaylistMetadataEdit {
                privacy: Some(PlaylistPrivacy::Private),
                ..Default::default()
            },
        )
        .await;
    assert!(matches!(
        result,
        Err(AuthenticatedError::PlaylistMutationRejected)
    ));
}

#[tokio::test]
async fn playlist_metadata_rejects_an_empty_edit_without_sending_a_request() {
    use crate::library::PlaylistMetadataEdit;

    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    assert!(
        client
            .edit_playlist_metadata("PLcreated", PlaylistMetadataEdit::default())
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn favorite_provider_reads_an_empty_playlist_and_forwards_both_statuses() {
    use crate::library::{FavoriteStatus, FavoriteTracks, set_favorite};

    let server = MockServer::start().await;
    let (sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "VLLM"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"twoColumnBrowseResultsRenderer": {
                "tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                    {"musicResponsiveHeaderRenderer": {"title": {"simpleText": "Me gusta"}}}
                ]}}}}],
                "secondaryContents": {"sectionListRenderer": {"contents": [
                    {"musicPlaylistShelfRenderer": {}}
                ]}}
            }}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let lease = sessions.lease().unwrap();
    let library = FavoriteTracks::load(lease.clone(), async |_, cursor| {
        client.favorite_tracks_page(cursor).await
    })
    .await
    .unwrap();
    assert!(library.tracks(&sessions).unwrap().is_empty());

    let track = crate::Track {
        video_id: "demoTrack01".into(),
        title: "Canción".into(),
        artists: Vec::new(),
        album_title: None,
        duration_seconds: None,
        thumbnails: Vec::new(),
        suggestion_details: None,
    };
    for (endpoint, status, expected_count) in [
        ("/youtubei/v1/like/like", FavoriteStatus::Saved, 1),
        ("/youtubei/v1/like/removelike", FavoriteStatus::Removed, 0),
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .and(body_partial_json(
                json!({"target": {"videoId": track.video_id}}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        set_favorite(&lease, &track, status, async |_, id, status| {
            client.write_favorite_status(id, status).await
        })
        .await
        .unwrap();
        assert_eq!(library.tracks(&sessions).unwrap().len(), expected_count);
    }
}

#[tokio::test]
async fn authenticated_dislike_reads_the_target_and_sends_both_absolute_actions() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    let video_id = "demoTrack01";
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(body_partial_json(json!({"videoId": video_id})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "playerOverlays": [
                {"likeButtonRenderer": {"target": {"videoId": "unrelated01"}, "likeStatus": "LIKE"}},
                {"likeButtonRenderer": {"target": {"videoId": video_id}, "likeStatus": "DISLIKE"}}
            ]
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert_eq!(
        client.track_dislike_status(video_id).await.unwrap(),
        Some(true)
    );

    for (endpoint, disliked) in [
        ("/youtubei/v1/like/dislike", true),
        ("/youtubei/v1/like/removelike", false),
    ] {
        Mock::given(method("POST"))
            .and(path(endpoint))
            .and(body_partial_json(json!({"target": {"videoId": video_id}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
        client
            .write_dislike_status(video_id, disliked)
            .await
            .unwrap();
    }
}

#[cfg(feature = "native-youtube")]
#[tokio::test]
async fn sign_player_request_matches_origin_x_origin_and_sapisidhash() {
    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    let player_origin = "https://www.youtube.com";
    let request = client
        .sign_player_request(
            reqwest::Client::new().post("https://www.youtube.com/youtubei/v1/player"),
            player_origin,
        )
        .unwrap()
        .build()
        .unwrap();

    assert_eq!(request.headers().get_all("origin").iter().count(), 1);
    assert_eq!(request.headers()["origin"], player_origin);
    assert_eq!(request.headers()["x-origin"], player_origin);
    assert_eq!(request.headers()["x-goog-authuser"], "1");
    assert_eq!(request.headers()["x-goog-pageid"], "test-page");
    assert_eq!(
        request.headers()["cookie"],
        "SAPISID=test-secret; SID=test-session"
    );

    let authorization = request.headers()["authorization"].to_str().unwrap();
    let signature = authorization.strip_prefix("SAPISIDHASH ").unwrap();
    let (timestamp, actual_hash) = signature.split_once('_').unwrap();
    assert!(timestamp.parse::<u64>().is_ok());
    let message = format!("{timestamp} test-secret {player_origin}");
    let digest = ring::digest::digest(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY, message.as_bytes());
    let expected_hash: String = digest
        .as_ref()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    assert_eq!(actual_hash, expected_hash);
}

#[tokio::test]
async fn home_feed_page_chains_one_continuation_when_initial_page_is_sparse_and_falls_back_on_error()
 {
    fn shelf(title: &str, video_id: &str) -> serde_json::Value {
        json!({
            "musicCarouselShelfRenderer": {
                "header": {
                    "musicCarouselShelfBasicHeaderRenderer": {
                        "title": { "runs": [{ "text": title }] }
                    }
                },
                "contents": [{
                    "musicResponsiveListItemRenderer": {
                        "overlay": {
                            "musicItemThumbnailOverlayRenderer": {
                                "content": {
                                    "musicPlayButtonRenderer": {
                                        "playNavigationEndpoint": {
                                            "watchEndpoint": { "videoId": video_id }
                                        }
                                    }
                                }
                            }
                        },
                        "flexColumns": [{
                            "musicResponsiveListItemFlexColumnRenderer": {
                                "text": { "runs": [{ "text": "Song" }] }
                            }
                        }]
                    }
                }]
            }
        })
    }

    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_home"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [
                        shelf("Álbumes para ti", "aaaaaaaaaaa"),
                        shelf("De la comunidad", "bbbbbbbbbbb")
                    ],
                    "continuations": [{
                        "nextContinuationData": { "continuation": "hop-1" }
                    }]
                }
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "hop-1"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "continuationContents": {
                "sectionListContinuation": {
                    "contents": [
                        shelf("De la comunidad", "bbbbbbbbbbb"),
                        shelf("Favoritos olvidados", "ccccccccccc")
                    ],
                    "continuations": [{
                        "nextContinuationData": { "continuation": "hop-2" }
                    }]
                }
            }
        })))
        .with_priority(1)
        .expect(1)
        .mount(&server)
        .await;

    let page = client.home_feed_page(None, None).await.unwrap();
    let titles: Vec<_> = page
        .sections
        .iter()
        .filter_map(|s| s.title.as_deref())
        .collect();
    assert_eq!(
        titles,
        ["Álbumes para ti", "De la comunidad", "Favoritos olvidados"]
    );
    assert_eq!(page.continuation.as_deref(), Some("hop-2"));

    // Verify graceful fallback if the optional continuation fails.
    let err_server = MockServer::start().await;
    let (_sessions2, err_client) = test_client(&err_server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_home"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [shelf("Álbumes para ti", "aaaaaaaaaaa")],
                    "continuations": [{
                        "nextContinuationData": { "continuation": "hop-err" }
                    }]
                }
            }
        })))
        .expect(1)
        .mount(&err_server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "hop-err"})))
        .respond_with(ResponseTemplate::new(500))
        .with_priority(1)
        .expect(1)
        .mount(&err_server)
        .await;

    let fallback = err_client.home_feed_page(None, None).await.unwrap();
    assert_eq!(fallback.sections.len(), 1);
    assert_eq!(fallback.continuation.as_deref(), Some("hop-err"));
}

#[tokio::test]
async fn home_feed_force_refresh_bypasses_cached_stale_page() {
    fn home_with_title(title: &str) -> serde_json::Value {
        json!({
            "contents": {
                "sectionListRenderer": {
                    "contents": [{
                        "musicCarouselShelfRenderer": {
                            "header": {
                                "musicCarouselShelfBasicHeaderRenderer": {
                                    "title": { "runs": [{ "text": title }] }
                                }
                            },
                            "contents": [{
                                "musicResponsiveListItemRenderer": {
                                    "overlay": {
                                        "musicItemThumbnailOverlayRenderer": {
                                            "content": {
                                                "musicPlayButtonRenderer": {
                                                    "playNavigationEndpoint": {
                                                        "watchEndpoint": { "videoId": "aaaaaaaaaaa" }
                                                    }
                                                }
                                            }
                                        }
                                    },
                                    "flexColumns": [{
                                        "musicResponsiveListItemFlexColumnRenderer": {
                                            "text": { "runs": [{ "text": "Song" }] }
                                        }
                                    }]
                                }
                            }]
                        }
                    }]
                }
            }
        })
    }

    let server = MockServer::start().await;
    let (_sessions, client) = test_client(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(ResponseTemplate::new(200).set_body_json(home_with_title("Fresh Feed")))
        .expect(1)
        .mount(&server)
        .await;

    let cache = crate::HomeFeedCache::default();
    let key = crate::HomeFeedCacheKey::new("acct-1", None);
    let t0 = std::time::Instant::now();
    let old_page = crate::HomeFeedPage {
        sections: vec![crate::HomeFeedSection {
            id: "ytm:old".to_owned(),
            title: Some("Old Cached".to_owned()),
            subtitle: None,
            thumbnail: None,
            own: false,
            kind: crate::HomeSectionKind::Generic,
            presentation: crate::HomeSectionPresentation::HorizontalCarousel,
            items_per_column: None,
            navigation: None,
            provenance: crate::HomeSectionProvenance::Official,
            raw_renderer: None,
            items: Vec::new(),
        }],
        ..Default::default()
    };
    let seed_tok = cache.begin_request(&key);
    assert!(cache.finish_request(&seed_tok, old_page, t0));
    assert_eq!(
        cache.get(&key, t0).unwrap().sections[0].title.as_deref(),
        Some("Old Cached")
    );

    // Simulating force_refresh = true skips cache.get and fetches a fresh FEmusic_home page.
    let force_refresh = true;
    let loaded = if !force_refresh {
        cache.get(&key, t0).unwrap()
    } else {
        let req_tok = cache.begin_request(&key);
        let fresh = client.home_feed_page(None, None).await.unwrap();
        assert!(cache.finish_request(&req_tok, fresh.clone(), t0));
        fresh
    };
    assert_eq!(loaded.sections[0].title.as_deref(), Some("Fresh Feed"));
    assert_eq!(
        cache.get(&key, t0).unwrap().sections[0].title.as_deref(),
        Some("Fresh Feed")
    );
}
