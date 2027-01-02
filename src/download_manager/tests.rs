use std::collections::HashSet;
use std::fs;
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use super::*;

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "paint-dl-{name}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn open_store(name: &str, max_bytes: usize) -> (PathBuf, Arc<OfflineMediaStore>) {
    let dir = temp_dir(name);
    let store =
        Arc::new(OfflineMediaStore::open(&dir, NonZeroUsize::new(max_bytes).unwrap()).unwrap());
    (dir, store)
}

async fn wait_for_state(
    manager: &DownloadManager,
    media_id: &str,
    target: DownloadState,
) -> DownloadItemSnapshot {
    let mut rx = manager.subscribe();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(item) = rx.borrow().iter().find(|i| i.media_id == media_id).cloned()
                && item.state == target
            {
                return item;
            }
            rx.changed().await.unwrap();
        }
    })
    .await
    .expect("timed out waiting for download state")
}

#[tokio::test]
async fn downloads_full_http_200_and_verifies_sha256_integrity() {
    let server = MockServer::start().await;
    let payload: Vec<u8> = (0..16_384).map(|i| (i % 251) as u8).collect();
    Mock::given(method("GET"))
        .and(path("/audio.m4a"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "audio/mp4")
                .set_body_bytes(payload.clone()),
        )
        .expect(1)
        .mount(&server)
        .await;

    let (dir, store) = open_store("full-200", 1024 * 1024);
    let manager =
        DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
    manager
        .enqueue(DownloadRequest::direct_url(
            "track-1",
            format!("{}/audio.m4a", server.uri()),
        ))
        .unwrap();

    let done = wait_for_state(&manager, "track-1", DownloadState::Completed).await;
    assert_eq!(done.downloaded_bytes, payload.len() as u64);
    assert_eq!(done.total_bytes, Some(payload.len() as u64));
    assert_eq!(store.read_verified("track-1").unwrap(), payload);
    assert!(!store.part_path("track-1").exists());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn resumes_from_part_file_using_http_206_range_and_if_range() {
    let server = MockServer::start().await;
    let full: Vec<u8> = (0..10_000).map(|i| (i % 256) as u8).collect();
    let split = 4_000usize;
    let url = format!("{}/resume.m4a", server.uri());
    Mock::given(method("GET"))
        .and(path("/resume.m4a"))
        .and(header(
            "range",
            format!("bytes={split}-{}", full.len() - 1).as_str(),
        ))
        .and(header("if-range", "\"v1\""))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("content-type", "audio/mp4")
                .insert_header(
                    "content-range",
                    format!("bytes {split}-{}/{}", full.len() - 1, full.len()).as_str(),
                )
                .insert_header("etag", "\"v1\"")
                .set_body_bytes(full[split..].to_vec()),
        )
        .expect(1)
        .mount(&server)
        .await;

    let (dir, store) = open_store("resume-206", 1024 * 1024);
    fs::write(store.part_path("track-r"), &full[..split]).unwrap();
    // Persist the paused task so DownloadManager::open retains the .part file on recovery.
    let persisted = serde_json::json!([{
        "media_id": "track-r",
        "title": "Resumable",
        "source": { "kind": "direct_url", "url": url },
        "state": "paused",
        "downloaded_bytes": split,
        "total_bytes": full.len(),
        "content_type": "audio/mp4",
        "etag": "\"v1\"",
        "last_modified": null,
        "attempts": 0,
        "automatic": false,
        "error_kind": null,
        "error_message": null
    }]);
    fs::write(store.root().join("downloads.json"), persisted.to_string()).unwrap();

    let manager =
        DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
    manager.resume("track-r").unwrap();

    let done = wait_for_state(&manager, "track-r", DownloadState::Completed).await;
    assert_eq!(done.downloaded_bytes, full.len() as u64);
    assert_eq!(store.read_verified("track-r").unwrap(), full);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn handles_http_404_as_unavailable_without_retrying() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/missing.m4a"))
        .respond_with(ResponseTemplate::new(404))
        .expect(1)
        .mount(&server)
        .await;

    let (dir, store) = open_store("http-404", 1024 * 1024);
    let manager =
        DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
    manager
        .enqueue(DownloadRequest::direct_url(
            "track-404",
            format!("{}/missing.m4a", server.uri()),
        ))
        .unwrap();

    let failed = wait_for_state(&manager, "track-404", DownloadState::Failed).await;
    assert_eq!(failed.error_kind.as_deref(), Some("unavailable"));
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn recovers_interrupted_downloads_as_paused_and_cleans_orphans() {
    let (dir, store) = open_store("recover", 1024 * 1024);
    let part = store.part_path("interrupted");
    fs::write(&part, b"partial-bytes").unwrap();
    let orphan = store.part_path("orphan-file");
    fs::write(&orphan, b"stale").unwrap();

    let persisted = serde_json::json!([{
        "media_id": "interrupted",
        "title": "Song",
        "source": { "kind": "direct_url", "url": "https://example.com/a.m4a" },
        "state": "downloading",
        "downloaded_bytes": 5,
        "total_bytes": 100,
        "content_type": "audio/mp4",
        "etag": null,
        "last_modified": null,
        "attempts": 0,
        "automatic": false,
        "error_kind": null,
        "error_message": null
    }]);
    fs::write(store.root().join("downloads.json"), persisted.to_string()).unwrap();

    let manager =
        DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
    let snap = manager.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].state, DownloadState::Paused);
    assert_eq!(snap[0].downloaded_bytes, 13);
    assert!(part.exists());
    assert!(!orphan.exists());

    assert!(store.cleanup_orphan_parts(&HashSet::new()).unwrap() == 1);
    assert!(!part.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn prevents_duplicate_enqueue_and_supports_cancel_and_concurrent_downloads() {
    let server = MockServer::start().await;
    let body = vec![42u8; 4096];
    Mock::given(method("GET"))
        .and(path("/a.m4a"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/b.m4a"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(body.clone()))
        .expect(1)
        .mount(&server)
        .await;

    let (dir, store) = open_store("concurrent", 1024 * 1024);
    let manager = DownloadManager::open(
        Arc::clone(&store),
        DownloadManagerConfig {
            max_concurrent: 2,
            ..Default::default()
        },
    )
    .unwrap();
    let url_a = format!("{}/a.m4a", server.uri());
    let url_b = format!("{}/b.m4a", server.uri());

    manager
        .enqueue(DownloadRequest::direct_url("a", &url_a))
        .unwrap();
    // Duplicate enqueue must not trigger a second download.
    manager
        .enqueue(DownloadRequest::direct_url("a", &url_a))
        .unwrap();
    manager
        .enqueue(DownloadRequest::direct_url("b", &url_b))
        .unwrap();

    wait_for_state(&manager, "a", DownloadState::Completed).await;
    wait_for_state(&manager, "b", DownloadState::Completed).await;

    assert!(manager.remove("a").unwrap());
    assert!(store.get("a").is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parses_valid_and_rejects_invalid_content_range() {
    assert_eq!(
        parse_content_range("bytes 0-99/100").unwrap(),
        (0, 99, Some(100))
    );
    assert_eq!(
        parse_content_range("bytes 50-99/*").unwrap(),
        (50, 99, None)
    );
    assert!(parse_content_range("bytes 100-50/200").is_err());
    assert!(parse_content_range("items 0-10/20").is_err());
}

#[tokio::test]
async fn downloads_bounded_parallel_ranges_never_sending_open_ended_range() {
    let server = MockServer::start().await;
    let payload: Vec<u8> = (0..10_000).map(|i| ((i * 7) % 251) as u8).collect();
    let total = payload.len();
    let ranges = [(0usize, 3_999usize), (4_000, 7_999), (8_000, 9_999)];

    for &(start, end) in &ranges {
        Mock::given(method("GET"))
            .and(path("/chunked.m4a"))
            .and(header("range", format!("bytes={start}-{end}").as_str()))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-type", "audio/mp4")
                    .insert_header("etag", "\"chunked-v1\"")
                    .insert_header(
                        "content-range",
                        format!("bytes {start}-{end}/{total}").as_str(),
                    )
                    .set_body_bytes(payload[start..=end].to_vec()),
            )
            .expect(1)
            .mount(&server)
            .await;
    }

    let (dir, store) = open_store("bounded-parallel", 1024 * 1024);
    let manager = DownloadManager::open(
        Arc::clone(&store),
        DownloadManagerConfig {
            range_chunk_bytes: 4_000,
            max_parallel_ranges: 2,
            ..Default::default()
        },
    )
    .unwrap();
    manager
        .enqueue(DownloadRequest::direct_url(
            "chunked-1",
            format!("{}/chunked.m4a", server.uri()),
        ))
        .unwrap();

    let done = wait_for_state(&manager, "chunked-1", DownloadState::Completed).await;
    assert_eq!(done.downloaded_bytes, total as u64);
    assert_eq!(done.total_bytes, Some(total as u64));
    assert_eq!(store.read_verified("chunked-1").unwrap(), payload);

    // Every request must have a bounded Range header (bytes=start-end), never bytes=0-.
    let received = server.received_requests().await.unwrap();
    assert_eq!(received.len(), 3);
    for req in received {
        let range = req.headers.get("range").unwrap().to_str().unwrap();
        let rest = range.strip_prefix("bytes=").unwrap();
        let (s, e) = rest.split_once('-').unwrap();
        assert!(!e.is_empty(), "Range header must be bounded: {range}");
        assert!(s.parse::<u64>().unwrap() <= e.parse::<u64>().unwrap());
    }
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn falls_back_to_sequential_200_ok_truncating_stale_part_file() {
    let server = MockServer::start().await;
    let payload: Vec<u8> = (0..6_000).map(|i| (i % 199) as u8).collect();
    let url = format!("{}/fallback.m4a", server.uri());
    Mock::given(method("GET"))
        .and(path("/fallback.m4a"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "audio/mp4")
                .set_body_bytes(payload.clone()),
        )
        .expect(1)
        .mount(&server)
        .await;

    let (dir, store) = open_store("fallback-200", 1024 * 1024);
    // Write a stale partial file larger than usual with garbage bytes; 200 OK must truncate it.
    fs::write(store.part_path("fb-1"), vec![0xEEu8; 3_500]).unwrap();
    let persisted = serde_json::json!([{
        "media_id": "fb-1",
        "title": "Fallback",
        "source": { "kind": "direct_url", "url": url },
        "state": "paused",
        "downloaded_bytes": 3_500,
        "total_bytes": 6_000,
        "content_type": "audio/mp4",
        "etag": "\"old-etag\"",
        "last_modified": null,
        "attempts": 0,
        "automatic": false,
        "error_kind": null,
        "error_message": null
    }]);
    fs::write(store.root().join("downloads.json"), persisted.to_string()).unwrap();

    let manager =
        DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
    manager.resume("fb-1").unwrap();

    wait_for_state(&manager, "fb-1", DownloadState::Completed).await;
    assert_eq!(store.read_verified("fb-1").unwrap(), payload);
    let _ = fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn pause_resume_and_cancel_preserve_integrity_without_corruption() {
    let server = MockServer::start().await;
    let payload: Vec<u8> = (0..12_000).map(|i| ((i * 13) % 253) as u8).collect();
    let total = payload.len();
    for &(start, end) in &[(0usize, 3_999usize), (4_000, 7_999), (8_000, 11_999)] {
        Mock::given(method("GET"))
            .and(path("/pr.m4a"))
            .and(header("range", format!("bytes={start}-{end}").as_str()))
            .respond_with(
                ResponseTemplate::new(206)
                    .insert_header("content-type", "audio/mp4")
                    .insert_header("etag", "\"pr-v1\"")
                    .insert_header(
                        "content-range",
                        format!("bytes {start}-{end}/{total}").as_str(),
                    )
                    .set_body_bytes(payload[start..=end].to_vec()),
            )
            .mount(&server)
            .await;
    }

    let (dir, store) = open_store("pause-resume-cancel", 1024 * 1024);
    let part = store.part_path("pr-1");
    fs::write(&part, &payload[..4_000]).unwrap();
    let url = format!("{}/pr.m4a", server.uri());
    let persisted = serde_json::json!([{
        "media_id": "pr-1",
        "title": "PR",
        "source": { "kind": "direct_url", "url": url },
        "state": "paused",
        "downloaded_bytes": 4_000,
        "total_bytes": total,
        "content_type": "audio/mp4",
        "etag": "\"pr-v1\"",
        "last_modified": null,
        "attempts": 0,
        "automatic": false,
        "error_kind": null,
        "error_message": null,
        "completed_ranges": [[0, 4000]]
    }]);
    fs::write(store.root().join("downloads.json"), persisted.to_string()).unwrap();

    let manager = DownloadManager::open(
        Arc::clone(&store),
        DownloadManagerConfig {
            range_chunk_bytes: 4_000,
            max_parallel_ranges: 2,
            ..Default::default()
        },
    )
    .unwrap();
    manager.pause("pr-1").unwrap();
    assert_eq!(manager.snapshot()[0].state, DownloadState::Paused);
    manager.resume("pr-1").unwrap();
    wait_for_state(&manager, "pr-1", DownloadState::Completed).await;
    assert_eq!(store.read_verified("pr-1").unwrap(), payload);

    // Enqueue a second task and cancel it, verifying .part cleanup.
    let cancel_part = store.part_path("cancel-1");
    fs::write(&cancel_part, b"partial").unwrap();
    let cancel_url = format!("{}/cancel.m4a", server.uri());
    Mock::given(method("GET"))
        .and(path("/cancel.m4a"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("content-range", "bytes 0-3999/12000")
                .set_delay(Duration::from_secs(2))
                .set_body_bytes(vec![0u8; 4_000]),
        )
        .mount(&server)
        .await;
    manager
        .enqueue(DownloadRequest::direct_url("cancel-1", &cancel_url))
        .unwrap();
    manager.cancel("cancel-1").unwrap();
    assert_eq!(
        manager
            .snapshot()
            .into_iter()
            .find(|i| i.media_id == "cancel-1")
            .unwrap()
            .state,
        DownloadState::Cancelled
    );
    assert!(!cancel_part.exists());
    let _ = fs::remove_dir_all(&dir);
}

#[cfg(feature = "native-youtube")]
#[tokio::test]
async fn refreshes_expired_url_on_403_and_410_mid_download() {
    let server = MockServer::start().await;
    let body = b"0123456789".to_vec();

    Mock::given(method("GET"))
        .and(path("/expired.m4a"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/fresh.m4a"))
        .and(header("range", "bytes=0-9"))
        .respond_with(
            ResponseTemplate::new(206)
                .insert_header("content-range", "bytes 0-9/10")
                .set_body_bytes(body.clone()),
        )
        .expect(2)
        .mount(&server)
        .await;

    let refresh_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_ref = Arc::clone(&refresh_calls);
    let fresh_url = Url::parse(&format!("{}/fresh.m4a", server.uri())).unwrap();
    let refresher: UrlRefresherSlot = Some(Arc::new(move |_| {
        calls_ref.fetch_add(1, Ordering::SeqCst);
        let url = fresh_url.clone();
        Box::pin(async move { Some(url) })
    }));
    let shared_url = Arc::new(tokio::sync::Mutex::new((
        Url::parse(&format!("{}/expired.m4a", server.uri())).unwrap(),
        0u32,
    )));
    let (resp, url_gen) = fetch_with_refresh(
        &Client::new(),
        &shared_url,
        &Arc::new(refresher),
        Some((0, 9)),
        None,
    )
    .await
    .unwrap();
    assert_eq!(resp.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(url_gen, 1);
    assert_eq!(refresh_calls.load(Ordering::SeqCst), 1);
    assert_eq!(resp.bytes().await.unwrap().to_vec(), body);

    // Verify 410 also triggers a refresh.
    Mock::given(method("GET"))
        .and(path("/gone.m4a"))
        .respond_with(ResponseTemplate::new(410))
        .expect(1)
        .mount(&server)
        .await;
    let calls_410 = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_410_ref = Arc::clone(&calls_410);
    let fresh_url_2 = Url::parse(&format!("{}/fresh.m4a", server.uri())).unwrap();
    let refresher_410: UrlRefresherSlot = Some(Arc::new(move |_| {
        calls_410_ref.fetch_add(1, Ordering::SeqCst);
        let url = fresh_url_2.clone();
        Box::pin(async move { Some(url) })
    }));
    let shared_url_410 = Arc::new(tokio::sync::Mutex::new((
        Url::parse(&format!("{}/gone.m4a", server.uri())).unwrap(),
        0u32,
    )));
    let (resp_410, gen_410) = fetch_with_refresh(
        &Client::new(),
        &shared_url_410,
        &Arc::new(refresher_410),
        Some((0, 9)),
        None,
    )
    .await
    .unwrap();
    assert_eq!(resp_410.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(gen_410, 1);
    assert_eq!(calls_410.load(Ordering::SeqCst), 1);
}

#[test]
fn loads_legacy_downloads_json_without_completed_ranges() {
    let (dir, store) = open_store("legacy-json", 1024 * 1024);
    fs::write(store.part_path("legacy-1"), vec![1u8; 512]).unwrap();
    let legacy = serde_json::json!([{
        "media_id": "legacy-1",
        "title": "Legacy",
        "source": { "kind": "direct_url", "url": "https://example.com/legacy.m4a" },
        "state": "paused",
        "downloaded_bytes": 512,
        "total_bytes": 2048,
        "content_type": "audio/mp4",
        "etag": "\"leg-1\"",
        "last_modified": null,
        "attempts": 1,
        "automatic": false,
        "error_kind": null,
        "error_message": null
    }]);
    fs::write(store.root().join("downloads.json"), legacy.to_string()).unwrap();

    let manager =
        DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
    let snap = manager.snapshot();
    assert_eq!(snap.len(), 1);
    assert_eq!(snap[0].state, DownloadState::Paused);
    assert_eq!(snap[0].downloaded_bytes, 512);
    assert_eq!(snap[0].total_bytes, Some(2048));
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn speed_tracker_smooths_spikes_avoids_div_zero_and_resets() {
    let mut tracker = SpeedTracker::new();
    // First valid window initializes EMA directly: 100 KB / 0.5 s = 200_000 B/s.
    let s1 = tracker
        .record_at(100_000, Duration::from_millis(500))
        .unwrap();
    assert_eq!(s1, 200_000);

    // Zero duration must not panic or divide by zero.
    let s_zero = tracker.record_at(50_000, Duration::ZERO).unwrap();
    assert_eq!(s_zero, 200_000);

    // Sudden 10x spike (2_000_000 B/s) is dampened by EMA (alpha = 0.30):
    // 0.30 * 2_000_000 + 0.70 * 200_000 = 740_000 B/s.
    let s2 = tracker
        .record_at(1_000_000, Duration::from_millis(500))
        .unwrap();
    assert_eq!(s2, 740_000);

    // ETA avoids division by zero and returns None when complete or stalled.
    assert_eq!(compute_eta_seconds(Some(1000), 200, 0), None);
    assert_eq!(compute_eta_seconds(Some(1000), 1000, 500), None);
    assert_eq!(compute_eta_seconds(Some(1000), 200, 400), Some(2));

    // Reset clears prior EMA so a resumed download starts fresh.
    tracker.reset();
    let s3 = tracker
        .record_at(50_000, Duration::from_millis(500))
        .unwrap();
    assert_eq!(s3, 100_000);
}

#[test]
fn pending_chunks_and_range_merging_handle_gaps_without_overlaps() {
    let mut ranges = vec![(8_000, 10_000), (0, 2_000), (1_500, 4_000)];
    merge_ranges(&mut ranges);
    assert_eq!(ranges, vec![(0, 4_000), (8_000, 10_000)]);
    assert_eq!(total_covered(&ranges), 6_000);
    assert_eq!(contiguous_prefix(&ranges), 4_000);
    assert_eq!(
        pending_chunks(10_000, &ranges, 3_000),
        vec![(4_000, 6_999), (7_000, 7_999)]
    );
}

#[test]
fn maps_youtube_403_to_http_status_instead_of_auth_required() {
    assert!(matches!(
        map_media_http_error(true, StatusCode::FORBIDDEN),
        OfflineMediaError::HttpStatus(403)
    ));
    assert!(matches!(
        map_media_http_error(true, StatusCode::UNAUTHORIZED),
        OfflineMediaError::AuthRequired(ref msg) if msg == "HTTP 401"
    ));
    assert!(matches!(
        map_media_http_error(false, StatusCode::FORBIDDEN),
        OfflineMediaError::AuthRequired(ref msg) if msg == "HTTP 403"
    ));
}
