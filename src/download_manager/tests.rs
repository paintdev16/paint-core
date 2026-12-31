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
    let store = Arc::new(OfflineMediaStore::open(&dir, NonZeroUsize::new(max_bytes).unwrap()).unwrap());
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
    let manager = DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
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
        .and(header("range", format!("bytes={split}-").as_str()))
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

    let manager = DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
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
    let manager = DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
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

    let manager = DownloadManager::open(Arc::clone(&store), DownloadManagerConfig::default()).unwrap();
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

    manager.enqueue(DownloadRequest::direct_url("a", &url_a)).unwrap();
    // Duplicate enqueue must not trigger a second download.
    manager.enqueue(DownloadRequest::direct_url("a", &url_a)).unwrap();
    manager.enqueue(DownloadRequest::direct_url("b", &url_b)).unwrap();

    wait_for_state(&manager, "a", DownloadState::Completed).await;
    wait_for_state(&manager, "b", DownloadState::Completed).await;

    assert!(manager.remove("a").unwrap());
    assert!(store.get("a").is_none());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn parses_valid_and_rejects_invalid_content_range() {
    assert_eq!(parse_content_range("bytes 0-99/100").unwrap(), (0, 99, Some(100)));
    assert_eq!(parse_content_range("bytes 50-99/*").unwrap(), (50, 99, None));
    assert!(parse_content_range("bytes 100-50/200").is_err());
    assert!(parse_content_range("items 0-10/20").is_err());
}
