use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::{LibraryCollectionItem, LibraryCollectionKind};
use crate::auth::{SessionError, SessionManager};
use crate::{AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext};

fn client_for(server: &MockServer) -> (SessionManager, AuthenticatedClient) {
    client_for_account(server, "library-test")
}

fn client_for_account(
    server: &MockServer,
    account_id: &str,
) -> (SessionManager, AuthenticatedClient) {
    let client = Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.20261201.00.00".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let mut sessions = SessionManager::default();
    sessions
        .activate(account_id, SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let client = AuthenticatedClient::build(
        &client,
        sessions.lease().unwrap(),
        b"SAPISID=test-cookie",
        0,
        None,
    )
    .unwrap();
    (sessions, client)
}

fn section_page(section: Value) -> Value {
    json!({"contents": {"singleColumnBrowseResultsRenderer": {"tabs": [
        {"tabRenderer": {"content": {"sectionListRenderer": {"contents": [section]}}}}
    ]}}})
}

fn sort_menu(selected: &str) -> Value {
    json!({"musicSortFilterButtonRenderer": {
        "title": {"runs": [{"text": selected}]},
        "menu": {"musicMultiSelectMenuRenderer": {"options": [
            {"musicMultiSelectMenuItemRenderer": {
                "title": {"simpleText": "A a Z"},
                "selectedCommand": {"commandExecutorCommand": {"commands": [
                    {"musicCheckboxFormItemMutatedCommand": {"formItemEntityKey": "private-choice", "newCheckedState": true}},
                    {"browseSectionListReloadEndpoint": {"continuation": {
                        "reloadContinuationData": {"continuation": "private-sort-token"}
                    }}}
                ]}}
            }},
            {"musicMultiSelectMenuItemRenderer": {
                "title": {"simpleText": "Acción ajena a ordenar"},
                "selectedCommand": {"commandExecutorCommand": {"commands": [
                    {"browseEndpoint": {"browseId": "FEmusic_home"}},
                    {"browseSectionListReloadEndpoint": {"formData": {"selectedValues": ["unsafe"]}, "continuation": {
                        "reloadContinuationData": {"continuation": "discard-this-token"}
                    }}}
                ]}}
            }}
        ]}}
    }})
}

#[tokio::test]
async fn library_sort_reloads_the_first_page_and_follows_only_the_read_command() {
    use wiremock::Request;

    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let mut initial = section_page(json!({"musicShelfRenderer": {"contents": [
        song("demoTrack01", "Zeta", vec![]), song("demoTrack02", "Alfa", vec![])
    ]}}));
    initial["contents"]["singleColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]
        ["sectionListRenderer"]["header"] = sort_menu("Recientes");
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(
            json!({"browseId": "FEmusic_liked_videos"}),
        ))
        .and(|r: &Request| {
            r.body_json::<Value>()
                .is_ok_and(|body| body.get("continuation").is_none())
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(initial))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(|r: &Request| {
            r.body_json::<Value>().is_ok_and(|mut body| {
                body.as_object_mut().unwrap().remove("context");
                body == json!({"browseId": "FEmusic_liked_videos", "continuation": "private-sort-token"})
            })
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"onResponseReceivedActions": [
            {"reloadContinuationItemsCommand": {"continuationItems": [
                sort_menu("A a Z"),
                song("demoTrack02", "Alfa", vec![]),
                song("demoTrack01", "Zeta", vec![]),
                {"continuationItemRenderer": {"continuationEndpoint": {"continuationCommand": {"token": "ordered-next"}}}}
            ]}}
        ]})))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(
            json!({"browseId": "FEmusic_liked_videos", "continuation": "ordered-next"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"onResponseReceivedActions": [
                {"appendContinuationItemsAction": {"continuationItems": [
                    song("demoTrack03", "Zeta dos", vec![])
                ]}}
            ]}),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let initial = client
        .library_collection(LibraryCollectionKind::Songs)
        .await
        .unwrap();
    let menu = initial.sort.as_ref().unwrap();
    assert_eq!(menu.selected_title.as_deref(), Some("Recientes"));
    assert_eq!(menu.options.len(), 1);
    assert_eq!(menu.options[0].title, "A a Z");
    assert!(!format!("{menu:?}").contains("private-sort-token"));
    let ordered = client
        .sort_library_collection(&menu.options[0])
        .await
        .unwrap();
    assert_eq!(
        ordered.sort.as_ref().unwrap().selected_title.as_deref(),
        Some("A a Z")
    );
    assert!(
        matches!(&ordered.items[..], [LibraryCollectionItem::Song(first), LibraryCollectionItem::Song(second)]
        if first.track.title == "Alfa" && second.track.title == "Zeta")
    );
    let next = client
        .next_library_collection(ordered.continuation.as_ref().unwrap())
        .await
        .unwrap();
    assert!(
        matches!(&next.items[..], [LibraryCollectionItem::Song(item)] if item.track.title == "Zeta dos")
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn library_sort_option_rejects_another_active_account_and_a_revoked_activation() {
    let server = MockServer::start().await;
    let (mut original_session, original) = client_for_account(&server, "first-account");
    let (_other_session, other) = client_for_account(&server, "second-account");
    let mut response = section_page(json!({"musicShelfRenderer": {"contents": []}}));
    response["header"] = sort_menu("Recientes");
    mock_initial(&server, "FEmusic_liked_videos", response).await;
    let page = original
        .library_collection(LibraryCollectionKind::Songs)
        .await
        .unwrap();
    let option = &page.sort.as_ref().unwrap().options[0];

    assert!(matches!(
        other.sort_library_collection(option).await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    original_session.sign_out();
    assert!(matches!(
        original.sort_library_collection(option).await,
        Err(AuthenticatedError::Session(SessionError::Revoked))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

fn song(id: &str, title: &str, menu: Vec<Value>) -> Value {
    let column = |text| json!({"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": text}]}}});
    json!({"musicResponsiveListItemRenderer": {
        "playlistItemData": {"videoId": id},
        "flexColumns": [column(title), column("Banda")],
        "menu": {"menuRenderer": {"items": menu}}
    }})
}

fn bookmark(icon: &str, default_token: &str, toggled_token: &str, toggled: bool) -> Value {
    json!({"toggleMenuServiceItemRenderer": {
        "defaultIcon": {"iconType": icon},
        "isToggled": toggled,
        "defaultServiceEndpoint": {"feedbackEndpoint": {"feedbackToken": default_token}},
        "toggledServiceEndpoint": {"feedbackEndpoint": {"feedbackToken": toggled_token}}
    }})
}

async fn mock_initial(server: &MockServer, browse_id: &'static str, response: Value) {
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": browse_id})))
        .and(query_param_is_missing("continuation"))
        .respond_with(ResponseTemplate::new(200).set_body_json(response))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn reads_saved_songs_separately_from_favorites_and_paginates() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    mock_initial(&server, "FEmusic_liked_videos", section_page(json!({"itemSectionRenderer": {
        "contents": [{"musicShelfRenderer": {"contents": [
            song("demoTrack01", "Primera", vec![bookmark("BOOKMARK_BORDER", "add-first", "remove-first", true)])
        ], "continuations": [{"nextContinuationData": {"continuation": "library-next%3D"}}]}}]
    }}))).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(
            json!({"browseId": "FEmusic_liked_videos"}),
        ))
        .and(query_param("ctoken", "library-next="))
        .and(query_param("continuation", "library-next="))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"continuationContents": {
                "musicShelfContinuation": {"contents": [song("demoTrack02", "Segunda", vec![])]}
            }})),
        )
        .expect(1)
        .mount(&server)
        .await;

    let page = client
        .library_collection(LibraryCollectionKind::Songs)
        .await
        .unwrap();
    assert!(
        matches!(&page.items[..], [LibraryCollectionItem::Song(first)]
        if first.track.video_id == "demoTrack01" && first.actions.saved == Some(true)
        && first.actions.remove.is_some())
    );
    let cursor = page.continuation.unwrap();
    assert!(!format!("{cursor:?}").contains("library-next"));
    let next_page = client.next_library_collection(&cursor).await.unwrap();
    assert!(
        matches!(&next_page.items[..], [LibraryCollectionItem::Song(next)] if next.track.title == "Segunda")
    );
    assert!(next_page.continuation.is_none());
}

#[tokio::test]
async fn reads_the_modern_body_cursor_from_an_appended_actions_list() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    mock_initial(
        &server,
        "FEmusic_library_non_music_audio_list",
        section_page(json!({"gridRenderer": {"items": [
            {"continuationItemRenderer": {"continuationEndpoint": {"commandExecutorCommand": {"commands": [
                {"continuationCommand": {"request": "CONTINUATION_REQUEST_TYPE_BROWSE", "token": "podcasts-next"}}
            ]}}}}
        ]}})),
    ).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "podcasts-next"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(
            json!({"onResponseReceivedActions": [
                {"appendContinuationItemsAction": {"continuationItems": [
                    {"musicTwoRowItemRenderer": {
                        "title": {"simpleText": "Segundo programa"},
                        "navigationEndpoint": {"browseEndpoint": {"browseId": "MPSPPLshow"}}
                    }}
                ]}}
            ]}),
        ))
        .expect(1)
        .mount(&server)
        .await;

    let page = client
        .library_collection(LibraryCollectionKind::Podcasts)
        .await
        .unwrap();
    let next = client
        .next_library_collection(&page.continuation.unwrap())
        .await
        .unwrap();
    assert!(
        matches!(&next.items[..], [LibraryCollectionItem::Podcast(item)]
        if item.title == "Segundo programa")
    );
}

#[tokio::test]
async fn library_cursor_cannot_cross_activations() {
    let server = MockServer::start().await;
    let (mut first_session, first) = client_for(&server);
    let (_other_session, other) = client_for(&server);
    mock_initial(&server, "FEmusic_liked_albums", section_page(json!({"gridRenderer": {
        "items": [], "continuations": [{"nextContinuationData": {"continuation": "private-cursor"}}]
    }}))).await;

    let page = first
        .library_collection(LibraryCollectionKind::Albums)
        .await
        .unwrap();
    let cursor = page.continuation.unwrap();
    assert!(matches!(
        other.next_library_collection(&cursor).await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    first_session.sign_out();
    assert!(matches!(
        first.next_library_collection(&cursor).await,
        Err(AuthenticatedError::Session(SessionError::Revoked))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn reads_saved_albums_followed_artists_podcasts_and_episodes_as_distinct_items() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let card = |id: &str, title: &str, menu: Vec<Value>| {
        json!({"musicTwoRowItemRenderer": {
            "title": {"runs": [{"text": title, "navigationEndpoint": {"browseEndpoint": {"browseId": id}}}]},
            "menu": {"menuRenderer": {"items": menu}}
        }})
    };
    let grid = |items| section_page(json!({"gridRenderer": {"items": items}}));
    mock_initial(&server, "FEmusic_liked_albums", grid(vec![card("MPREbExampleAlbum", "Álbum", vec![json!({
        "menuNavigationItemRenderer": {"navigationEndpoint": {"watchPlaylistEndpoint": {"playlistId": "OLAK5uy_album"}}}
    })])])).await;
    mock_initial(&server, "FEmusic_library_corpus_artists", section_page(json!({"musicShelfRenderer": {"contents": [
        {"musicResponsiveListItemRenderer": {
            "navigationEndpoint": {"browseEndpoint": {"browseId": "UCexampleArtist"}},
            "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": "Artista"}]}}}]
        }}
    ]}}))).await;
    mock_initial(
        &server,
        "FEmusic_library_non_music_audio_list",
        grid(vec![
            card("VLRDPN", "Nuevos episodios", vec![]),
            card("MPSPPLshow", "Programa", vec![]),
        ]),
    )
    .await;
    mock_initial(
        &server,
        "VLSE",
        section_page(json!({"musicPlaylistShelfRenderer": {"contents": [
            song("demoTrack03", "Episodio", vec![])
        ]}})),
    )
    .await;

    let albums = client
        .library_collection(LibraryCollectionKind::Albums)
        .await
        .unwrap();
    assert!(
        matches!(&albums.items[..], [LibraryCollectionItem::Album(album)]
        if album.browse_id == "MPREbExampleAlbum" && album.playlist_id.as_deref() == Some("OLAK5uy_album"))
    );
    let artists = client
        .library_collection(LibraryCollectionKind::FollowedArtists)
        .await
        .unwrap();
    assert!(
        matches!(&artists.items[..], [LibraryCollectionItem::Artist(artist)] if artist.channel_id == "UCexampleArtist")
    );
    let podcasts = client
        .library_collection(LibraryCollectionKind::Podcasts)
        .await
        .unwrap();
    assert!(
        matches!(&podcasts.items[..], [LibraryCollectionItem::Podcast(podcast)] if podcast.browse_id == "MPSPPLshow")
    );
    let episodes = client
        .library_collection(LibraryCollectionKind::SavedEpisodes)
        .await
        .unwrap();
    assert!(
        matches!(&episodes.items[..], [LibraryCollectionItem::Episode(episode)]
            if episode.episode.video_id == "demoTrack03" && episode.removal.is_none())
    );
}

#[tokio::test]
async fn reads_private_uploaded_tracks_with_deletion_ids() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let mut track = song("demoTrack04", "Archivo propio", vec![]);
    track["musicResponsiveListItemRenderer"]["menu"]["menuRenderer"]["items"] = json!([{
        "menuNavigationItemRenderer": {"navigationEndpoint": {"confirmDialogEndpoint": {"content": {
            "confirmDialogRenderer": {"confirmButton": {"buttonRenderer": {"command": {
                "musicDeletePrivatelyOwnedEntityCommand": {"entityId": "t_po_123"}
            }}}}
        }}}}
    }]);
    mock_initial(
        &server,
        "FEmusic_library_privately_owned_tracks",
        section_page(json!({"musicShelfRenderer": {"contents": [track]}})),
    )
    .await;

    let page = client
        .library_collection(LibraryCollectionKind::UploadedSongs)
        .await
        .unwrap();
    assert!(
        matches!(&page.items[..], [LibraryCollectionItem::UploadedSong(song)]
        if song.entity_id == "t_po_123" && song.track.video_id == "demoTrack04")
    );
}

#[tokio::test]
async fn podcast_subscription_adds_or_removes_the_library_playlist() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    for (route, playlist_id) in [
        ("/youtubei/v1/like/like", "PLshow123"),
        ("/youtubei/v1/like/removelike", "PLshow123"),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .and(body_partial_json(
                json!({"target": {"playlistId": playlist_id}}),
            ))
            .respond_with(
                ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }
    client
        .set_podcast_subscribed("MPSPPLshow123", true)
        .await
        .unwrap();
    client
        .set_podcast_subscribed("MPSPPLshow123", false)
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn album_song_actions_remain_bound_to_the_song_and_activation() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let (_other_sessions, other) = client_for(&server);
    mock_initial(&server, "MPREbExampleAlbum", json!({
        "contents": {"twoColumnBrowseResultsRenderer": {
            "secondaryContents": {"sectionListRenderer": {"contents": [{"musicShelfRenderer": {"contents": [
                song("demoTrack01", "Primera", vec![bookmark("BOOKMARK_BORDER", "add-first", "remove-first", false)]),
                song("demoTrack02", "Segunda", vec![bookmark("BOOKMARK", "remove-second", "add-second", false)])
            ]}}]}}
        }}
    })).await;
    for (token, processed) in [("add-second", true), ("remove-second", false)] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/feedback"))
            .and(body_partial_json(json!({"feedbackTokens": [token]})))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"feedbackResponses": [{"isProcessed": processed}]})),
            )
            .expect(1)
            .mount(&server)
            .await;
    }

    let actions = client
        .album_song_library_actions("MPREbExampleAlbum", "demoTrack02")
        .await
        .unwrap()
        .unwrap();
    assert_eq!(actions.saved, Some(true));
    let add = actions.add.as_ref().unwrap();
    assert!(!format!("{add:?}").contains("add-second"));
    assert!(matches!(
        other.apply_song_library_action(add).await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    assert!(client.apply_song_library_action(add).await.unwrap());
    assert!(
        !client
            .apply_song_library_action(actions.remove.as_ref().unwrap())
            .await
            .unwrap()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 3);
}

#[tokio::test]
async fn saves_a_podcast_episode_in_saved_episodes_without_duplicates() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse/edit_playlist"))
        .and(body_partial_json(json!({"playlistId": "SE", "actions": [{
            "action": "ACTION_ADD_VIDEO", "addedVideoId": "demoTrack03", "dedupeOption": "DEDUPE_OPTION_SKIP"
        }]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})))
        .expect(1)
        .mount(&server)
        .await;

    client.save_podcast_episode("demoTrack03").await.unwrap();
}

#[tokio::test]
async fn removes_only_the_requested_saved_episode_occurrence() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let (_other_sessions, other) = client_for(&server);
    let remove_menu = |video_id: &str, occurrence: &str| {
        json!({"menuServiceItemRenderer": {"serviceEndpoint": {"playlistEditEndpoint": {
            "playlistId": "SE",
            "actions": [{"action": "ACTION_REMOVE_VIDEO", "removedVideoId": video_id, "setVideoId": occurrence}]
        }}}})
    };
    mock_initial(&server, "VLSE", section_page(json!({"musicPlaylistShelfRenderer": {"contents": [
        song("demoTrack03", "Primera aparición", vec![remove_menu("demoTrack03", "set-first")]),
        song("demoTrack03", "Segunda aparición", vec![remove_menu("demoTrack03", "set-second")]),
        song("demoTrack04", "No removible", vec![remove_menu("demoTrack01", "wrong-video")])
    ]}}))).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse/edit_playlist"))
        .and(body_partial_json(json!({"playlistId": "SE", "actions": [{
            "action": "ACTION_REMOVE_VIDEO", "removedVideoId": "demoTrack03", "setVideoId": "set-second"
        }]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})))
        .expect(1)
        .mount(&server)
        .await;

    let page = client
        .library_collection(LibraryCollectionKind::SavedEpisodes)
        .await
        .unwrap();
    let [
        LibraryCollectionItem::Episode(first),
        LibraryCollectionItem::Episode(second),
        LibraryCollectionItem::Episode(third),
    ] = &page.items[..]
    else {
        panic!("expected three separate episodes")
    };
    assert!(first.removal.is_some());
    assert!(third.removal.is_none());
    let token = second.removal.as_ref().unwrap();
    assert!(!format!("{token:?}").contains("set-second"));
    assert!(matches!(
        other.remove_saved_podcast_episode(token).await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    client.remove_saved_podcast_episode(token).await.unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn saved_episode_mutations_require_explicit_success() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    mock_initial(&server, "VLSE", section_page(json!({"musicPlaylistShelfRenderer": {"contents": [
        song("demoTrack03", "Episodio", vec![json!({"menuServiceItemRenderer": {"serviceEndpoint": {
            "playlistEditEndpoint": {"actions": [{"action": "ACTION_REMOVE_VIDEO", "removedVideoId": "demoTrack03", "setVideoId": "set-episode"}]}
        }}})])
    ]}}))).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse/edit_playlist"))
        .and(body_partial_json(json!({"playlistId": "SE"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(2)
        .mount(&server)
        .await;

    assert!(matches!(
        client.save_podcast_episode("demoTrack04").await,
        Err(AuthenticatedError::PlaylistMutationRejected)
    ));
    let page = client
        .library_collection(LibraryCollectionKind::SavedEpisodes)
        .await
        .unwrap();
    let LibraryCollectionItem::Episode(episode) = &page.items[0] else {
        panic!("expected an episode")
    };
    assert!(matches!(
        client
            .remove_saved_podcast_episode(episode.removal.as_ref().unwrap())
            .await,
        Err(AuthenticatedError::PlaylistMutationRejected)
    ));
}
