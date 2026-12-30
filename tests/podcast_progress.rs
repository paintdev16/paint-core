use std::time::{SystemTime, UNIX_EPOCH};

use paint_core::PodcastProgressStore;

fn store_path(name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!(
        "paint-core-{name}-{}.json",
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ))
}

#[test]
fn podcast_progress_is_persisted_and_resumed_by_episode_id() {
    let path = store_path("podcast-progress");
    let store = PodcastProgressStore::open(&path).unwrap();
    store.record("episode-guid", 95, Some(600)).unwrap();
    drop(store);

    let reopened = PodcastProgressStore::open(&path).unwrap();
    let progress = reopened.get("episode-guid").unwrap();
    assert_eq!(progress.position_seconds, 95);
    assert_eq!(progress.duration_seconds, Some(600));
    assert!(!progress.completed);
    std::fs::remove_file(path).unwrap();
}

#[test]
fn completed_progress_is_marked_and_can_be_removed() {
    let path = store_path("podcast-complete");
    let store = PodcastProgressStore::open(&path).unwrap();
    assert!(
        store
            .record("episode-guid", 600, Some(600))
            .unwrap()
            .completed
    );
    assert!(store.remove("episode-guid").unwrap());
    assert!(store.get("episode-guid").is_none());
    std::fs::remove_file(path).unwrap();
}

#[test]
fn podcast_progress_rejects_invalid_positions_without_persisting_them() {
    let path = store_path("podcast-invalid");
    let store = PodcastProgressStore::open(&path).unwrap();
    assert!(store.record("", 0, None).is_err());
    assert!(store.record("episode-guid", 601, Some(600)).is_err());
    assert!(store.get("episode-guid").is_none());
    assert!(!path.exists());
}
