use std::time::{Duration, SystemTime};

use serde_json::json;
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::{SessionError, SessionManager};
use crate::{AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext};

fn client_for(server: &MockServer) -> (SessionManager, AuthenticatedClient) {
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
        .activate("library-test", SystemTime::now() + Duration::from_secs(60))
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

fn history_row(title: &str, actions: &[(&str, &str)]) -> serde_json::Value {
    let actions: Vec<_> = actions
        .iter()
        .map(|(icon, token)| {
            json!({"menuServiceItemRenderer": {
                "icon": {"iconType": icon},
                "serviceEndpoint": {"feedbackEndpoint": {"feedbackToken": token}}
            }})
        })
        .collect();
    json!({"musicResponsiveListItemRenderer": {
        "playlistItemData": {"videoId": "demoVideo01"},
        "flexColumns": [
            {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": [{"text": title}]}}}
        ],
        "menu": {"menuRenderer": {"items": actions}}
    }})
}

async fn mount_history(server: &MockServer, rows: Vec<serde_json::Value>) {
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": "FEmusic_history"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [
                {"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                    {"musicShelfRenderer": {
                        "contents": rows,
                        "continuations": [{"nextContinuationData": {"continuation": "history-next"}}]
                    }}
                ]}}}}
            ]}}
        })))
        .mount(server)
        .await;
}

#[tokio::test]
async fn sets_the_artist_subscription_in_both_directions() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    for action in ["subscribe", "unsubscribe"] {
        Mock::given(method("POST"))
            .and(path(format!("/youtubei/v1/subscription/{action}")))
            .and(body_partial_json(
                json!({"channelIds": ["UCexampleArtist"]}),
            ))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
    }

    client
        .set_artist_followed("UCexampleArtist", true)
        .await
        .unwrap();
    client
        .set_artist_followed("UCexampleArtist", false)
        .await
        .unwrap();
}

#[tokio::test]
async fn saves_and_removes_collections_using_playlist_targets() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    for (action, id) in [("like", "OLAK5uy_example"), ("removelike", "PLexample")] {
        Mock::given(method("POST"))
            .and(path(format!("/youtubei/v1/like/{action}")))
            .and(body_partial_json(json!({"target": {"playlistId": id}})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
            .expect(1)
            .mount(&server)
            .await;
    }

    client
        .set_collection_saved("VLOLAK5uy_example", true)
        .await
        .unwrap();
    client
        .set_collection_saved("PLexample", false)
        .await
        .unwrap();
}

#[tokio::test]
async fn history_removal_requires_the_server_to_process_the_token() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    mount_history(
        &server,
        vec![
            history_row(
                "Recent play",
                &[
                    ("BOOKMARK", "library-token"),
                    ("REMOVE_FROM_HISTORY", "selected-entry"),
                ],
            ),
            history_row("Older play", &[("REMOVE_FROM_HISTORY", "expired-entry")]),
            history_row(
                "Missing removal action",
                &[("BOOKMARK", "second-library-token")],
            ),
        ],
    )
    .await;
    for (token, processed) in [("selected-entry", true), ("expired-entry", false)] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/feedback"))
            .and(body_partial_json(json!({"feedbackTokens": [token]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "feedbackResponses": [{"isProcessed": processed}]
            })))
            .expect(1)
            .mount(&server)
            .await;
    }

    let page = client.history_occurrences_page(None).await.unwrap();
    assert_eq!(page.continuation.as_deref(), Some("history-next"));
    assert_eq!(page.occurrences.len(), 3);
    assert_eq!(page.occurrences[0].entry.track.video_id, "demoVideo01");
    assert_eq!(page.occurrences[1].entry.track.video_id, "demoVideo01");
    assert!(page.occurrences[2].removal_token.is_none());
    let recent = page.occurrences[0].removal_token.as_ref().unwrap();
    let older = page.occurrences[1].removal_token.as_ref().unwrap();
    assert!(!format!("{recent:?}").contains("selected-entry"));
    assert!(client.remove_history_item(recent).await.unwrap());
    assert!(!client.remove_history_item(older).await.unwrap());
}

#[tokio::test]
async fn history_page_accepts_the_browse_shape_without_changing_the_legacy_view() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    mount_history(&server, vec![history_row("Recent play", &[])]).await;

    let page = client.history_page(None).await.unwrap();
    assert_eq!(page.entries[0].track.title, "Recent play");
    assert_eq!(page.continuation.as_deref(), Some("history-next"));
}

#[tokio::test]
async fn history_occurrences_accept_continuation_shelves_and_preserve_removal_actions() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "history-next"})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "continuationContents": {"musicShelfContinuation": {"contents": [
                history_row("An earlier play", &[("REMOVE_FROM_HISTORY", "another-entry")]),
            ]}}
        })))
        .expect(1)
        .mount(&server)
        .await;

    let page = client
        .history_occurrences_page(Some("history-next"))
        .await
        .unwrap();
    assert_eq!(page.occurrences[0].entry.track.title, "An earlier play");
    assert!(page.occurrences[0].removal_token.is_some());
    assert!(page.continuation.is_none());
}

#[tokio::test]
async fn history_removal_token_cannot_be_used_by_another_session() {
    let server = MockServer::start().await;
    let (_sessions, first) = client_for(&server);
    let (_other_sessions, second) = client_for(&server);
    mount_history(
        &server,
        vec![history_row(
            "A play",
            &[("REMOVE_FROM_HISTORY", "foreign-entry")],
        )],
    )
    .await;

    let page = first.history_occurrences_page(None).await.unwrap();
    let token = page.occurrences[0].removal_token.as_ref().unwrap();
    assert!(matches!(
        second.remove_history_item(token).await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].url.path(), "/youtubei/v1/browse");
}

#[tokio::test]
async fn history_and_favorites_continuations_cannot_cross_active_sessions() {
    use crate::library::{
        FavoriteTracks, HistoryPageData, LibraryError, PlaybackHistory, TrackPageData,
    };

    let server = MockServer::start().await;
    let (first, _) = client_for(&server);
    let (_other_sessions, second) = client_for(&server);
    let history = PlaybackHistory::load(first.lease().unwrap(), async |_, _| {
        Ok::<_, AuthenticatedError>(HistoryPageData {
            entries: vec![],
            continuation: Some("private-history".into()),
        })
    })
    .await
    .unwrap();
    let favorites = FavoriteTracks::load(first.lease().unwrap(), async |_, _| {
        Ok::<_, AuthenticatedError>(TrackPageData {
            tracks: vec![],
            continuation: Some("private-favorites".into()),
        })
    })
    .await
    .unwrap();

    assert!(matches!(
        second.next_playback_history(&history).await,
        Err(LibraryError::Provider(AuthenticatedError::Session(
            SessionError::DifferentSession
        )))
    ));
    assert!(matches!(
        second.next_favorite_tracks(&favorites).await,
        Err(LibraryError::Provider(AuthenticatedError::Session(
            SessionError::DifferentSession
        )))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn invalid_library_actions_do_not_send_requests() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);

    assert!(client.set_artist_followed("PLexample", true).await.is_err());
    assert!(
        client
            .set_collection_saved("MPREbWrongId", true)
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn revoked_session_cannot_change_the_library() {
    let server = MockServer::start().await;
    let (mut sessions, client) = client_for(&server);
    sessions.sign_out();

    assert!(matches!(
        client.set_artist_followed("UCexampleArtist", true).await,
        Err(AuthenticatedError::Session(SessionError::Revoked))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}
