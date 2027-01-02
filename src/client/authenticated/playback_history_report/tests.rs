use std::time::{Duration, SystemTime};

use serde_json::json;
use wiremock::matchers::{body_partial_json, header, method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::SessionManager;
use crate::{AuthenticatedClient, AuthenticatedError, Client, ClientConfig, ClientContext, Error};

const VIDEO_ID: &str = "mockTrack01";

fn client_for(server: &MockServer) -> (SessionManager, AuthenticatedClient) {
    let client = Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.test".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: Some("fixture-visitor".into()),
        },
        timeout: Duration::from_secs(2),
    })
    .unwrap();
    let mut sessions = SessionManager::default();
    sessions
        .activate(
            "fixture-account",
            SystemTime::now() + Duration::from_secs(60),
        )
        .unwrap();
    let client = AuthenticatedClient::build(
        &client,
        sessions.lease().unwrap(),
        b"SAPISID=fixture-cookie",
        2,
        Some("fixture-page"),
    )
    .unwrap();
    (sessions, client)
}

async fn mount_player(server: &MockServer, url: &str) {
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/player"))
        .and(header("cookie", "SAPISID=fixture-cookie"))
        .and(body_partial_json(json!({"videoId": VIDEO_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "playabilityStatus": {"status": "OK"},
            "playbackTracking": {"videostatsPlaybackUrl": {"baseUrl": url}}
        })))
        .expect(1)
        .mount(server)
        .await;
}

#[tokio::test]
async fn completed_playback_uses_the_signed_server_issued_stats_request() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    mount_player(&server, "https://s.youtube.com/api/stats/playback?docid=mockTrack01&marker=a%2Bb&ver=old&cpn=old&c=old").await;

    Mock::given(method("GET"))
        .and(path("/api/stats/playback"))
        .and(query_param("docid", VIDEO_ID))
        .and(query_param("marker", "a+b"))
        .and(query_param("ver", "2"))
        .and(query_param("c", "WEB_REMIX"))
        .and(header("cookie", "SAPISID=fixture-cookie"))
        .and(header("origin", "https://music.youtube.com"))
        .and(header("x-goog-authuser", "2"))
        .and(header("x-goog-pageid", "fixture-page"))
        .and(header("x-goog-visitor-id", "fixture-visitor"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    client.record_completed_playback(VIDEO_ID).await.unwrap();

    let requests = server.received_requests().await.unwrap();
    let ping = &requests[1];
    assert!(
        ping.headers["authorization"]
            .to_str()
            .unwrap()
            .starts_with("SAPISIDHASH ")
    );
    let pairs: Vec<_> = ping.url.query_pairs().collect();
    for key in ["c", "cpn", "ver"] {
        assert_eq!(pairs.iter().filter(|(name, _)| name == key).count(), 1);
    }
    let nonce = &pairs.iter().find(|(name, _)| name == "cpn").unwrap().1;
    assert_eq!(nonce.len(), 16);
    assert!(
        nonce
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"-_".contains(&byte))
    );
}

#[tokio::test]
async fn completed_playback_does_not_send_credentials_to_unexpected_tracking_targets() {
    for url in [
        "https://s.youtube.com.attacker.invalid/api/stats/playback?docid=mockTrack01",
        "https://music.youtube.com/api/stats/playback?docid=mockTrack01",
        "http://s.youtube.com/api/stats/playback?docid=mockTrack01",
        "https://s.youtube.com:444/api/stats/playback?docid=mockTrack01",
        "https://user@s.youtube.com/api/stats/playback?docid=mockTrack01",
        "https://s.youtube.com/api/stats/watchtime?docid=mockTrack01",
        "https://s.youtube.com/api/stats/playback?docid=wrongTrack1",
        "https://s.youtube.com/api/stats/playback?docid=mockTrack01&docid=wrongTrack1",
    ] {
        let server = MockServer::start().await;
        let (_sessions, client) = client_for(&server);
        mount_player(&server, url).await;
        assert!(matches!(
            client.record_completed_playback(VIDEO_ID).await,
            Err(AuthenticatedError::Request(Error::Compatibility))
        ));
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }
}

#[tokio::test]
async fn completed_playback_requires_204_and_never_follows_redirects() {
    for status in [200, 302] {
        let server = MockServer::start().await;
        let (_sessions, client) = client_for(&server);
        mount_player(
            &server,
            "https://s.youtube.com/api/stats/playback?docid=mockTrack01",
        )
        .await;
        Mock::given(method("GET"))
            .and(path("/api/stats/playback"))
            .respond_with(
                ResponseTemplate::new(status)
                    .insert_header("location", format!("{}/unexpected", server.uri())),
            )
            .expect(1)
            .mount(&server)
            .await;

        assert!(client.record_completed_playback(VIDEO_ID).await.is_err());
        assert_eq!(server.received_requests().await.unwrap().len(), 2);
    }
}

#[tokio::test]
async fn podcast_progress_reports_only_the_requested_interval() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/player"))
        .and(body_partial_json(json!({"videoId": VIDEO_ID})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "videoDetails": {"videoId": VIDEO_ID, "videoType": "MUSIC_VIDEO_TYPE_PODCAST_EPISODE", "lengthSeconds": "600"},
            "playbackTracking": {"videostatsWatchtimeUrl": {"baseUrl": "https://s.youtube.com/api/stats/watchtime?docid=mockTrack01&len=600&ver=old"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/stats/watchtime"))
        .and(query_param("docid", VIDEO_ID))
        .and(query_param("st", "120"))
        .and(query_param("et", "180"))
        .and(query_param("cmt", "180"))
        .and(query_param("len", "600"))
        .and(header("cookie", "SAPISID=fixture-cookie"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;

    client
        .record_podcast_progress(VIDEO_ID, 120, 180)
        .await
        .unwrap();
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn podcast_progress_rejects_invalid_interval_or_non_podcast() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    assert!(
        client
            .record_podcast_progress(VIDEO_ID, 10, 10)
            .await
            .is_err()
    );
    assert!(server.received_requests().await.unwrap().is_empty());
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/player"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "videoDetails": {"videoId": VIDEO_ID, "videoType": "MUSIC_VIDEO_TYPE_UGC", "lengthSeconds": "600"},
            "playbackTracking": {"videostatsWatchtimeUrl": {"baseUrl": "https://s.youtube.com/api/stats/watchtime?docid=mockTrack01"}}
        })))
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        client
            .record_podcast_progress(VIDEO_ID, 0, 10)
            .await
            .is_err()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
}

#[tokio::test]
async fn play_start_and_watchtime_reuse_cpn_and_include_sts() {
    let server = MockServer::start().await;
    let (_sessions, client) = client_for(&server);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/player"))
        .and(body_partial_json(json!({
            "videoId": VIDEO_ID,
            "contentCheckOk": true,
            "racyCheckOk": true,
            "playbackContext": {"contentPlaybackContext": {"signatureTimestamp": 20732}}
        })))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "playabilityStatus": {"status": "OK"},
            "playbackTracking": {
                "videostatsPlaybackUrl": {"baseUrl": "https://s.youtube.com/api/stats/playback?docid=mockTrack01"},
                "videostatsWatchtimeUrl": {"baseUrl": "https://s.youtube.com/api/stats/watchtime?docid=mockTrack01"},
                "videostatsScheduledFlushWalltimeSeconds": [10, 20, 30],
                "videostatsDefaultFlushIntervalSeconds": 40
            }
        })))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/stats/playback"))
        .and(query_param("docid", VIDEO_ID))
        .and(query_param("ver", "2"))
        .and(query_param("c", "WEB_REMIX"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/api/stats/watchtime"))
        .and(query_param("docid", VIDEO_ID))
        .and(query_param("ver", "2"))
        .and(query_param("c", "WEB_REMIX"))
        .respond_with(ResponseTemplate::new(204))
        .expect(2)
        .mount(&server)
        .await;

    let session = client
        .report_play_start(VIDEO_ID, Some(20732))
        .await
        .unwrap();
    assert_eq!(session.flush_at, vec![10, 20, 30]);
    assert_eq!(session.flush_every, 40);

    client
        .report_watchtime(&session, 0.0, 10.0, 10.0, false)
        .await
        .unwrap();
    client
        .report_watchtime(&session, 10.0, 25.5, 25.5, true)
        .await
        .unwrap();

    let requests = server.received_requests().await.unwrap();
    let cpn_of = |idx: usize| -> String {
        requests[idx]
            .url
            .query_pairs()
            .find(|(k, _)| k == "cpn")
            .unwrap()
            .1
            .into_owned()
    };
    assert_eq!(cpn_of(1), cpn_of(2));
    assert_eq!(cpn_of(2), cpn_of(3));
    let playing_state = requests[2]
        .url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1;
    assert_eq!(playing_state, "playing");
    let final_state = requests[3]
        .url
        .query_pairs()
        .find(|(k, _)| k == "state")
        .unwrap()
        .1;
    assert_eq!(final_state, "paused");
    assert!(
        requests[3]
            .url
            .query_pairs()
            .any(|(k, v)| k == "final" && v == "1")
    );
}
