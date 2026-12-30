use std::io;
use std::time::{Duration, SystemTime};

use paint_core::Track;
use paint_core::auth::{SessionError, SessionManager};
use paint_core::library::{HistoryEntry, HistoryPageData, LibraryError, PlaybackHistory};

fn play(number: u8, played_at: Option<SystemTime>) -> HistoryEntry {
    HistoryEntry {
        track: Track {
            video_id: format!("demoTrack0{number}"),
            title: format!("Canción {number}"),
            artists: vec![],
            album_title: None,
            thumbnails: Vec::new(),
            suggestion_details: None,
            duration_seconds: None,
        },
        played_at,
    }
}

#[tokio::test]
async fn history_displays_each_track_once_in_order_of_its_latest_play() {
    let mut sessions = SessionManager::default();
    let now = SystemTime::now();
    sessions
        .activate("first", now + Duration::from_secs(600))
        .unwrap();
    let before_replay = PlaybackHistory::load(sessions.lease().unwrap(), async |_, _| {
        Ok::<_, io::Error>(HistoryPageData {
            entries: vec![play(4, None), play(3, None), play(2, None), play(1, None)],
            continuation: None,
        })
    })
    .await
    .unwrap();
    assert_eq!(
        before_replay.entries(&sessions).unwrap(),
        &[play(4, None), play(3, None), play(2, None), play(1, None)]
    );
    let older_play = now - Duration::from_secs(60);
    let first = PlaybackHistory::load(sessions.lease().unwrap(), async |session, cursor| {
        assert_eq!(session.account_id(), "first");
        assert!(cursor.is_none());
        Ok::<_, io::Error>(HistoryPageData {
            entries: vec![
                play(2, Some(now)),
                play(4, None),
                play(3, None),
                play(2, Some(older_play)),
            ],
            continuation: Some("history+/=".into()),
        })
    })
    .await
    .unwrap();
    assert_eq!(
        first.entries(&sessions).unwrap(),
        &[play(2, Some(now)), play(4, None), play(3, None)]
    );

    let second = first
        .next_page(async |session, cursor| {
            assert_eq!(session.account_id(), "first");
            assert_eq!(cursor, Some("history+/="));
            Ok::<_, io::Error>(HistoryPageData {
                entries: vec![play(2, Some(older_play)), play(1, None)],
                continuation: None,
            })
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(second.entries(&sessions).unwrap(), &[play(1, None)]);
    assert!(
        second
            .next_page(async |_, _| -> Result<HistoryPageData, io::Error> {
                panic!("the history has no continuation")
            })
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn changing_accounts_invalidates_the_old_history_and_in_flight_page() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let first = PlaybackHistory::load(sessions.lease().unwrap(), async |_, _| {
        Ok::<_, io::Error>(HistoryPageData {
            entries: vec![play(1, None)],
            continuation: Some("next".into()),
        })
    })
    .await
    .unwrap();
    let pending = first
        .next_page(async |_, _| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(HistoryPageData {
                entries: vec![play(1, None)],
                continuation: None,
            })
        })
        .await;
    assert!(matches!(
        pending,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(
        first.entries(&sessions),
        Err(SessionError::DifferentSession)
    );
    let stale = first
        .next_page(async |_, _| -> Result<HistoryPageData, io::Error> {
            panic!("a revoked activation must never request more history");
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
}
