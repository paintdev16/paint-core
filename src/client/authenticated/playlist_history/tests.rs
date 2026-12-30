use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::{SessionError, SessionManager};
use crate::{AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext, Error};

use super::PlaylistVoting;

const EDIT_PATH: &str = "/youtubei/v1/browse/edit_playlist";
const CREATE_PATH: &str = "/youtubei/v1/playlist/create";
const SUGGESTIONS_PATH: &str = "/youtubei/v1/music/get_search_suggestions";
const FEEDBACK_PATH: &str = "/youtubei/v1/feedback";

#[tokio::test]
async fn missing_contents_is_an_empty_history_suggestion_response() {
    let server = MockServer::start().await;
    mock_post(
        &server,
        SUGGESTIONS_PATH,
        json!({"input": "sin coincidencias"}),
        json!({"responseContext": {}}),
    )
    .await;
    let (_sessions, client) = client_for(&server, "test-account");
    assert!(
        client
            .search_history_suggestions("sin coincidencias")
            .await
            .unwrap()
            .is_empty()
    );
}

fn client_for(server: &MockServer, account: &str) -> (SessionManager, AuthenticatedClient) {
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
        .activate(account, SystemTime::now() + Duration::from_secs(60))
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

async fn mock_post(server: &MockServer, route: &str, input: Value, output: Value) {
    Mock::given(method("POST"))
        .and(path(route))
        .and(body_partial_json(input))
        .respond_with(ResponseTemplate::new(200).set_body_json(output))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn append_uses_the_server_bulk_action_and_normalizes_both_ids() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "playlist");
    mock_post(
        &server,
        EDIT_PATH,
        json!({
            "playlistId": "PLdestination",
            "actions": [{"action": "ACTION_ADD_PLAYLIST", "addedFullListId": "PLsource"}],
        }),
        json!({"status": "STATUS_SUCCEEDED"}),
    )
    .await;

    client
        .append_playlist("VLPLdestination", "VLPLsource")
        .await
        .unwrap();
}

#[tokio::test]
async fn append_rejects_copying_to_the_same_playlist_before_sending_a_request() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "playlist");
    assert!(matches!(
        client.append_playlist("VLPLsource", "PLsource").await,
        Err(AuthenticatedError::Request(Error::InvalidConfig(_)))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn copy_creates_a_private_playlist_with_an_explicit_title_in_one_request() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "playlist");
    mock_post(
        &server,
        CREATE_PATH,
        json!({
            "title": "Copia",
            "description": "",
            "sourcePlaylistId": "PLsource",
            "privacyStatus": "PRIVATE",
        }),
        json!({"playlistId": "PLcopy"}),
    )
    .await;

    let copy = client.copy_playlist("VLPLsource", " Copia ").await.unwrap();
    assert_eq!(copy.browse_id, "PLcopy");
    assert_eq!(copy.title, "Copia");
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn copy_does_not_accept_the_existing_source_as_the_new_id() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "playlist");
    mock_post(
        &server,
        CREATE_PATH,
        json!({"sourcePlaylistId": "PLsource"}),
        json!({
            "playlistId": "PLsource"
        }),
    )
    .await;
    assert!(matches!(
        client.copy_playlist("PLsource", "Copia").await,
        Err(AuthenticatedError::PlaylistMutationRejected)
    ));
}

#[tokio::test]
async fn voting_sends_the_permission_number_for_each_mode() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "playlist");
    for (mode, permission) in [
        (PlaylistVoting::Everyone, 1),
        (PlaylistVoting::CollaboratorsOnly, 2),
        (PlaylistVoting::Off, 3),
    ] {
        mock_post(&server, EDIT_PATH, json!({
            "playlistId": "PLsource",
            "actions": [{"action": "ACTION_SET_ALLOW_ITEM_VOTE", "itemVotePermission": permission}],
        }), json!({"status": "STATUS_SUCCEEDED"})).await;
        client
            .set_playlist_voting("VLPLsource", mode)
            .await
            .unwrap();
    }
}

#[tokio::test]
async fn voting_requires_an_explicit_success_confirmation() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "playlist");
    mock_post(
        &server,
        EDIT_PATH,
        json!({"playlistId": "PLsource"}),
        json!({}),
    )
    .await;
    assert!(matches!(
        client
            .set_playlist_voting("PLsource", PlaylistVoting::Off)
            .await,
        Err(AuthenticatedError::PlaylistMutationRejected)
    ));
}

fn history_fixture() -> Value {
    json!({"contents": [{"searchSuggestionsSectionRenderer": {"contents": [
        {"searchSuggestionRenderer": {
            "navigationEndpoint": {"searchEndpoint": {"query": "Public result"}},
            "serviceEndpoint": {"feedbackEndpoint": {"feedbackToken": "public-token"}}
        }},
        {"historySuggestionRenderer": {
            "navigationEndpoint": {"searchEndpoint": {"query": "Saved query"}},
            "serviceEndpoint": {"feedbackEndpoint": {"feedbackToken": "private-token"}}
        }},
        {"historySuggestionRenderer": {
            "suggestion": {"runs": [{"text": "Read"}, {"text": " only"}]}
        }}
    ]}}]})
}

#[tokio::test]
async fn history_filters_public_suggestions_and_removes_only_the_selected_query() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "history");
    mock_post(
        &server,
        SUGGESTIONS_PATH,
        json!({"input": ""}),
        history_fixture(),
    )
    .await;
    mock_post(
        &server,
        FEEDBACK_PATH,
        json!({"feedbackTokens": ["private-token"]}),
        json!({
            "feedbackResponses": [{"isProcessed": true}]
        }),
    )
    .await;
    let history = client.search_history_suggestions("").await.unwrap();
    let queries: Vec<_> = history.iter().map(|item| item.query()).collect();
    assert_eq!(queries, ["Saved query", "Read only"]);
    assert!(history[0].can_remove());
    assert!(!history[1].can_remove());
    assert!(!format!("{:?}", history[0]).contains("private-token"));
    assert!(
        client
            .remove_search_history_suggestion(&history[0])
            .await
            .unwrap()
    );
    assert!(
        !client
            .remove_search_history_suggestion(&history[1])
            .await
            .unwrap()
    );
}

#[tokio::test]
async fn history_suggestion_cannot_be_removed_by_a_different_activation() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "history");
    let (_other_sessions, other_client) = client_for(&server, "another-session");
    mock_post(
        &server,
        SUGGESTIONS_PATH,
        json!({"input": "Saved"}),
        history_fixture(),
    )
    .await;
    let history = client.search_history_suggestions("Saved").await.unwrap();

    assert!(matches!(
        other_client
            .remove_search_history_suggestion(&history[0])
            .await,
        Err(AuthenticatedError::Session(SessionError::DifferentSession))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn removal_reports_an_unprocessed_suggestion_without_treating_http_200_as_success() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server, "history");
    mock_post(
        &server,
        SUGGESTIONS_PATH,
        json!({"input": "Saved"}),
        history_fixture(),
    )
    .await;
    mock_post(
        &server,
        FEEDBACK_PATH,
        json!({"feedbackTokens": ["private-token"]}),
        json!({
            "feedbackResponses": [{"isProcessed": false}]
        }),
    )
    .await;
    let history = client.search_history_suggestions("Saved").await.unwrap();
    assert!(
        !client
            .remove_search_history_suggestion(&history[0])
            .await
            .unwrap()
    );
}
