use std::time::{Duration, SystemTime};

use serde_json::{Value, json};
use wiremock::matchers::{body_partial_json, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::{SessionManager, SessionStatus};
use crate::{AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext, Error};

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
        .activate(
            "collaboration-test",
            SystemTime::now() + Duration::from_secs(60),
        )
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

const EDIT_PATH: &str = "/youtubei/v1/browse/edit_playlist";
const INVITE_LINK: &str = "https://music.youtube.com/playlist?list=PLexample&jct=invite-test";

#[tokio::test]
async fn enabling_collaboration_returns_the_server_invitation_without_changing_privacy() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path(EDIT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "STATUS_SUCCEEDED",
            "collaborationInviteLink": INVITE_LINK,
        })))
        .expect(1)
        .mount(&server)
        .await;

    assert_eq!(
        client
            .enable_playlist_collaboration("VLPLexample")
            .await
            .unwrap(),
        INVITE_LINK
    );
    let sent = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(body["playlistId"], "PLexample");
    assert_eq!(
        body["actions"],
        json!([{"action": "ACTION_CREATE_COLLABORATION_INVITE_LINK"}])
    );
}

#[tokio::test]
async fn a_private_playlist_rejection_leaves_privacy_unchanged() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path(EDIT_PATH))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;

    assert!(matches!(
        client.enable_playlist_collaboration("PLexample").await,
        Err(AuthenticatedError::Request(Error::HttpStatus(403)))
    ));
    let sent = server.received_requests().await.unwrap();
    let body: Value = serde_json::from_slice(&sent[0].body).unwrap();
    assert_eq!(
        body["actions"],
        json!([{"action": "ACTION_CREATE_COLLABORATION_INVITE_LINK"}])
    );
}

#[tokio::test]
async fn enabling_collaboration_rejects_an_invitation_for_a_different_playlist() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path(EDIT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "status": "STATUS_SUCCEEDED",
            "collaborationInviteLink": "https://music.youtube.com/playlist?list=PLsomebodyElse&jct=test",
        })))
        .expect(1)
        .mount(&server)
        .await;

    assert!(matches!(
        client.enable_playlist_collaboration("PLexample").await,
        Err(AuthenticatedError::PlaylistMutationRejected)
    ));
}

#[tokio::test]
async fn disabling_collaboration_sends_the_close_contributions_action() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path(EDIT_PATH))
        .and(body_partial_json(json!({
            "playlistId": "PLexample",
            "actions": [{"action": "ACTION_SET_CLOSED_TO_CONTRIBUTIONS", "closedToContributions": true}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})))
        .expect(1)
        .mount(&server)
        .await;

    client
        .disable_playlist_collaboration("PLexample")
        .await
        .unwrap();
}

#[tokio::test]
async fn joining_a_collaborative_playlist_posts_the_link_target_and_token() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path(EDIT_PATH))
        .and(body_partial_json(json!({
            "playlistId": "PLexample",
            "actions": [{"action": "ACTION_JOIN_COLLABORATION", "joinCollaborationToken": "invite+test"}],
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})))
        .expect(1)
        .mount(&server)
        .await;

    client
        .join_collaborative_playlist(
            "https://music.youtube.com/playlist?list=PLexample&si=share-context&jct=invite%2Btest",
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn rejects_bad_collaboration_targets_without_a_request() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    for link in [
        "https://example.com/playlist?list=PLexample&jct=a",
        "https://music.youtube.com/playlist?list=PLexample&jct=",
        "https://music.youtube.com/playlist?list=PLexample&jct=a&jct=b",
        "https://music.youtube.com/playlist?list=PLexample&list=PLdifferent&jct=a",
    ] {
        assert!(client.join_collaborative_playlist(link).await.is_err());
    }
    assert!(client.enable_playlist_collaboration("").await.is_err());
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn an_ambiguous_rejection_when_joining_leaves_the_session_active() {
    let server = MockServer::start().await;
    let (sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path(EDIT_PATH))
        .respond_with(ResponseTemplate::new(401))
        .expect(1)
        .mount(&server)
        .await;

    assert!(matches!(
        client.join_collaborative_playlist(INVITE_LINK).await,
        Err(AuthenticatedError::Request(Error::HttpStatus(401)))
    ));
    assert_eq!(sessions.status(), SessionStatus::Authenticated);
}

#[tokio::test]
async fn an_explicit_sign_out_while_joining_expires_the_session() {
    let server = MockServer::start().await;
    let (sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path(EDIT_PATH))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "error": {"code": 401},
            "responseContext": {"serviceTrackingParams": [
                {"params": [{"key": "logged_in", "value": "0"}]},
            ]},
        })))
        .expect(1)
        .mount(&server)
        .await;

    assert!(matches!(
        client.join_collaborative_playlist(INVITE_LINK).await,
        Err(AuthenticatedError::Rejected)
    ));
    assert_eq!(sessions.status(), SessionStatus::Expired);
}
