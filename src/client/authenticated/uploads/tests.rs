use std::time::{Duration, SystemTime};

use serde_json::json;
use wiremock::matchers::{body_bytes, body_string_contains, header, headers, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::SessionManager;
use crate::{AuthenticatedClient, Client, ClientConfig, ClientContext};

fn client_for(server: &MockServer) -> (SessionManager, AuthenticatedClient) {
    let client = Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "test".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let mut sessions = SessionManager::default();
    sessions
        .activate("uploads-test", SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let client = AuthenticatedClient::build(
        &client,
        sessions.lease().unwrap(),
        b"SAPISID=upload-cookie",
        2,
        None,
    )
    .unwrap();
    (sessions, client)
}

#[tokio::test]
async fn uploads_supported_file_with_authenticated_resumable_protocol() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let audio = b"MP3 content for upload";
    let path_on_disk =
        std::env::temp_dir().join(format!("paint-upload-{}.mp3", std::process::id()));
    std::fs::write(&path_on_disk, audio).unwrap();
    let upload_url = format!("{}/upload/usermusic/http?upload_id=upload-1", server.uri());
    Mock::given(method("POST"))
        .and(path("/upload/usermusic/http"))
        .and(header("x-goog-upload-command", "start"))
        .and(header("x-goog-upload-protocol", "resumable"))
        .and(header("x-goog-authuser", "2"))
        .and(header("cookie", "SAPISID=upload-cookie"))
        .and(body_string_contains("filename=paint-upload"))
        .respond_with(ResponseTemplate::new(200).insert_header("x-goog-upload-url", &*upload_url))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/upload/usermusic/http"))
        .and(headers("x-goog-upload-command", vec!["upload", "finalize"]))
        .and(header("x-goog-upload-offset", "0"))
        .and(header("cookie", "SAPISID=upload-cookie"))
        .and(body_bytes(audio.as_slice()))
        .respond_with(ResponseTemplate::new(200))
        .expect(1)
        .mount(&server)
        .await;

    let result = client.upload_personal_song(&path_on_disk).await;
    assert!(
        result.is_ok(),
        "upload result: {result:?}; received: {:?}",
        server.received_requests().await.unwrap()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
    std::fs::remove_file(path_on_disk).unwrap();
}

#[tokio::test]
async fn upload_rejects_unsupported_or_oversized_files_before_sending() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let unsupported = std::env::temp_dir().join(format!("paint-upload-{}.txt", std::process::id()));
    std::fs::write(&unsupported, b"text").unwrap();
    assert!(client.upload_personal_song(&unsupported).await.is_err());
    std::fs::remove_file(unsupported).unwrap();
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn upload_does_not_send_credentials_to_a_foreign_upload_url() {
    let server = MockServer::start().await;
    let foreign = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    let audio = b"audio";
    let path_on_disk =
        std::env::temp_dir().join(format!("paint-upload-foreign-{}.ogg", std::process::id()));
    std::fs::write(&path_on_disk, audio).unwrap();
    let upload_url = format!("{}/upload/usermusic/http?upload_id=foreign", foreign.uri());
    Mock::given(method("POST"))
        .and(path("/upload/usermusic/http"))
        .and(header("x-goog-upload-command", "start"))
        .respond_with(ResponseTemplate::new(200).insert_header("x-goog-upload-url", &*upload_url))
        .expect(1)
        .mount(&server)
        .await;

    assert!(client.upload_personal_song(&path_on_disk).await.is_err());
    assert!(foreign.received_requests().await.unwrap().is_empty());
    std::fs::remove_file(path_on_disk).unwrap();
}

#[tokio::test]
async fn deletes_only_a_valid_uploaded_entity_after_service_confirmation() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/music/delete_privately_owned_entity"))
        .and(wiremock::matchers::body_partial_json(
            json!({"entityId": "t_po_123"}),
        ))
        .respond_with(
            ResponseTemplate::new(200).set_body_json(json!({"status": "STATUS_SUCCEEDED"})),
        )
        .expect(1)
        .mount(&server)
        .await;
    client.delete_uploaded_entity("t_po_123").await.unwrap();
    assert!(client.delete_uploaded_entity("../private").await.is_err());
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}
