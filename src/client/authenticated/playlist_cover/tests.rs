use std::time::{Duration, SystemTime};

use serde_json::json;
use wiremock::matchers::{
    body_bytes, body_partial_json, header, headers, method, path, query_param,
};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::{SessionError, SessionManager};
use crate::{AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext, Error};

const UPLOAD: &str = "/playlist_image_upload/playlist_custom_thumbnail";
const EDIT: &str = "/youtubei/v1/browse/edit_playlist";
const JPEG: &[u8] = &[0xff, 0xd8, 0xff, 0xe0, 0, 2, 0xff, 0xd9];

fn client_for(server: &MockServer) -> (SessionManager, AuthenticatedClient) {
    let client = Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.20261201.00.00".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: Some("cover-test-visitor".into()),
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let mut sessions = SessionManager::default();
    sessions
        .activate("cover-test", SystemTime::now() + Duration::from_secs(60))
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

async fn start_upload(server: &MockServer, response: ResponseTemplate) {
    Mock::given(method("POST"))
        .and(path(UPLOAD))
        .and(header("X-Goog-Upload-Command", "start"))
        .and(header("X-Goog-Upload-Protocol", "resumable"))
        .and(header("X-Goog-Upload-Header-Content-Length", "8"))
        .and(header("Content-Length", "0"))
        .and(header("Cookie", "SAPISID=test-cookie"))
        .and(header("X-Goog-Visitor-Id", "cover-test-visitor"))
        .and(header(
            "Referer",
            "https://music.youtube.com/playlist?list=PLexample",
        ))
        .respond_with(response)
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn cover_upload_finalizes_binary_bytes_then_applies_the_confirmed_blob() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let upload = format!("{}{UPLOAD}?upload_id=known", server.uri());
    start_upload(
        &server,
        ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", &*upload),
    )
    .await;
    Mock::given(method("POST"))
        .and(path(UPLOAD))
        .and(query_param("upload_id", "known"))
        .and(headers("X-Goog-Upload-Command", vec!["upload", "finalize"]))
        .and(header("X-Goog-Upload-Offset", "0"))
        .and(header("Cookie", "SAPISID=test-cookie"))
        .and(body_bytes(JPEG))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"encryptedBlobId": "cover-blob"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(EDIT))
        .and(body_partial_json(json!({"playlistId": "PLexample", "actions": [{
            "action": "ACTION_SET_CUSTOM_THUMBNAIL",
            "addedCustomThumbnail": {
                "imageKey": {"type": "PLAYLIST_IMAGE_TYPE_CUSTOM_THUMBNAIL", "name": "studio_square_thumbnail"},
                "playlistScottyEncryptedBlobId": "cover-blob",
            }
        }]})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})))
        .expect(1)
        .mount(&server)
        .await;

    client
        .set_playlist_cover("VLPLexample", JPEG)
        .await
        .unwrap();
    let sent = server.received_requests().await.unwrap();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[2].url.path(), EDIT);
}

#[tokio::test]
async fn upload_does_not_send_credentials_or_bytes_to_another_origin() {
    let server = MockServer::start().await;
    let external = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let upload = format!("{}{UPLOAD}?upload_id=foreign", external.uri());
    start_upload(
        &server,
        ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", &*upload),
    )
    .await;

    assert!(client.set_playlist_cover("PLexample", JPEG).await.is_err());
    assert!(external.received_requests().await.unwrap().is_empty());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn upload_rejects_another_path_on_the_same_origin() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let upload = format!("{}/elsewhere?upload_id=foreign", server.uri());
    start_upload(
        &server,
        ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", &*upload),
    )
    .await;

    assert!(client.set_playlist_cover("PLexample", JPEG).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn upload_does_not_follow_a_redirect() {
    let server = MockServer::start().await;
    let external = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let location = format!("{}{UPLOAD}", external.uri());
    start_upload(
        &server,
        ResponseTemplate::new(307).insert_header("Location", &*location),
    )
    .await;

    assert!(matches!(
        client.set_playlist_cover("PLexample", JPEG).await,
        Err(AuthenticatedError::Request(Error::HttpStatus(307)))
    ));
    assert!(external.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn invalid_format_or_oversized_cover_is_rejected_before_upload() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let mut oversized = vec![0_u8; 5 * 1024 * 1024 + 1];
    oversized[..3].copy_from_slice(&[0xff, 0xd8, 0xff]);
    let end = oversized.len();
    oversized[end - 2..].copy_from_slice(&[0xff, 0xd9]);
    for bad in [
        b"not JPEG".as_slice(),
        &JPEG[..JPEG.len() - 2],
        oversized.as_slice(),
    ] {
        assert!(matches!(
            client.set_playlist_cover("PLexample", bad).await,
            Err(AuthenticatedError::Request(Error::InvalidConfig(_)))
        ));
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn upload_without_confirmed_blob_does_not_apply_a_cover() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let upload = format!("{}{UPLOAD}?upload_id=known", server.uri());
    start_upload(
        &server,
        ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", &*upload),
    )
    .await;
    Mock::given(path(UPLOAD))
        .and(headers("X-Goog-Upload-Command", vec!["upload", "finalize"]))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"encryptedBlobId": " "})))
        .expect(1)
        .mount(&server)
        .await;

    assert!(client.set_playlist_cover("PLexample", JPEG).await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn upload_confirmation_does_not_replace_confirmation_of_the_playlist_edit() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let upload = format!("{}{UPLOAD}?upload_id=known", server.uri());
    start_upload(
        &server,
        ResponseTemplate::new(200).insert_header("X-Goog-Upload-URL", &*upload),
    )
    .await;
    Mock::given(path(UPLOAD))
        .and(headers("X-Goog-Upload-Command", vec!["upload", "finalize"]))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"encryptedBlobId": "cover-blob"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(path(EDIT))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({})))
        .expect(1)
        .mount(&server)
        .await;

    assert!(matches!(
        client.set_playlist_cover("PLexample", JPEG).await,
        Err(AuthenticatedError::PlaylistMutationRejected)
    ));
}

#[tokio::test]
async fn revoked_session_cannot_begin_a_cover_upload() {
    let server = MockServer::start().await;
    let (mut sessions, client) = client_for(&server);
    sessions.sign_out();
    assert!(matches!(
        client.set_playlist_cover("PLexample", JPEG).await,
        Err(AuthenticatedError::Session(SessionError::Revoked))
    ));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn removing_cover_requires_confirmation_of_the_exact_thumbnail_action() {
    for (confirmation, success) in [
        (json!({"status": "STATUS_SUCCEEDED"}), true),
        (json!({}), false),
    ] {
        let server = MockServer::start().await;
        let (_sessions, client) = client_for(&server);
        Mock::given(method("POST"))
            .and(path(EDIT))
            .and(body_partial_json(json!({"playlistId": "PLexample", "actions": [{
                "action": "ACTION_REMOVE_CUSTOM_THUMBNAIL",
                "deletedCustomThumbnail": {"imageKey": {
                    "type": "PLAYLIST_IMAGE_TYPE_CUSTOM_THUMBNAIL", "name": "studio_square_thumbnail"
                }},
            }]})))
            .respond_with(ResponseTemplate::new(200).set_body_json(confirmation))
            .expect(1)
            .mount(&server)
            .await;
        assert_eq!(
            client.remove_playlist_cover("VLPLexample").await.is_ok(),
            success
        );
    }
}
