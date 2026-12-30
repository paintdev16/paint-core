use std::io;
use std::time::{Duration, SystemTime};

use paint_core::Track;
use paint_core::auth::{SessionError, SessionManager};
use paint_core::library::{
    FavoriteStatus, FavoriteTracks, LibraryError, TrackPageData, set_favorite,
};

fn page(title: &str, continuation: Option<&str>) -> TrackPageData {
    TrackPageData {
        tracks: vec![Track {
            video_id: "demoTrack01".into(),
            title: title.into(),
            artists: vec![],
            album_title: None,
            thumbnails: Vec::new(),
            suggestion_details: None,
            duration_seconds: None,
        }],
        continuation: continuation.map(str::to_owned),
    }
}

#[tokio::test]
async fn confirmed_changes_update_open_favorite_pages_without_reloading() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let lease = sessions.lease().unwrap();
    let first = FavoriteTracks::load(lease.clone(), async |_, _| {
        Ok::<_, io::Error>(page("Favorita", Some("next")))
    })
    .await
    .unwrap();
    let track = first.tracks(&sessions).unwrap()[0].clone();

    let rejected = set_favorite(
        &lease,
        &track,
        FavoriteStatus::Removed,
        async |session, id, status| {
            assert_eq!(session.account_id(), "first");
            assert_eq!(id, "demoTrack01");
            assert_eq!(status, FavoriteStatus::Removed);
            assert_eq!(
                first.tracks(&sessions).unwrap(),
                std::slice::from_ref(&track)
            );
            Err::<(), _>(io::Error::from(io::ErrorKind::PermissionDenied))
        },
    )
    .await;
    assert!(matches!(rejected, Err(LibraryError::Provider(_))));
    assert_eq!(
        first.tracks(&sessions).unwrap(),
        std::slice::from_ref(&track)
    );

    set_favorite(&lease, &track, FavoriteStatus::Removed, async |_, _, _| {
        Ok::<_, io::Error>(())
    })
    .await
    .unwrap();
    assert!(first.tracks(&sessions).unwrap().is_empty());
    let next = first
        .next_page(async |_, _| Ok::<_, io::Error>(page("Respuesta anterior", None)))
        .await
        .unwrap()
        .unwrap();
    assert!(next.tracks(&sessions).unwrap().is_empty());

    set_favorite(
        &lease,
        &track,
        FavoriteStatus::Saved,
        async |_, _, status| {
            assert_eq!(status, FavoriteStatus::Saved);
            Ok::<_, io::Error>(())
        },
    )
    .await
    .unwrap();
    assert_eq!(first.tracks(&sessions).unwrap(), &[track]);
    assert!(next.tracks(&sessions).unwrap().is_empty());
    let refreshed = FavoriteTracks::load(lease.clone(), async |_, _| {
        Ok::<_, io::Error>(TrackPageData {
            tracks: vec![],
            continuation: None,
        })
    })
    .await
    .unwrap();
    assert!(refreshed.tracks(&sessions).unwrap().is_empty());
}

#[tokio::test]
async fn an_in_flight_favorite_change_cannot_update_another_account() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let lease = sessions.lease().unwrap();
    let track = page("Favorita", None).tracks.pop().unwrap();
    let result = set_favorite(&lease, &track, FavoriteStatus::Saved, async |_, _, _| {
        tokio::task::yield_now().await;
        sessions.activate("second", expiry).unwrap();
        Ok::<_, io::Error>(())
    })
    .await;
    assert!(matches!(
        result,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    let second = FavoriteTracks::load(sessions.lease().unwrap(), async |_, _| {
        Ok::<_, io::Error>(TrackPageData {
            tracks: vec![],
            continuation: None,
        })
    })
    .await
    .unwrap();
    assert!(second.tracks(&sessions).unwrap().is_empty());
}

#[tokio::test]
async fn a_cancelled_change_releases_its_slot_without_applying_changes() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let lease = sessions.lease().unwrap();
    let track = page("Favorita", None).tracks.pop().unwrap();
    let empty = FavoriteTracks::load(lease.clone(), async |_, _| {
        Ok::<_, io::Error>(TrackPageData {
            tracks: vec![],
            continuation: None,
        })
    })
    .await
    .unwrap();
    tokio::select! {
        biased;
        _ = set_favorite(&lease, &track, FavoriteStatus::Saved, async |_, _, _| {
            std::future::pending::<Result<(), io::Error>>().await
        }) => panic!("the provider is intentionally pending"),
        busy = set_favorite(&lease, &track, FavoriteStatus::Saved, async |_, _, _| -> Result<(), io::Error> {
            panic!("an overlapping change must not call the provider");
        }) => assert!(matches!(busy, Err(LibraryError::FavoriteUpdateInProgress))),
    }
    assert!(empty.tracks(&sessions).unwrap().is_empty());
    set_favorite(&lease, &track, FavoriteStatus::Saved, async |_, _, _| {
        Ok::<_, io::Error>(())
    })
    .await
    .unwrap();
    assert_eq!(empty.tracks(&sessions).unwrap(), &[track]);
}

#[tokio::test]
async fn favorites_follow_the_opaque_cursor_and_end_without_an_extra_request() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let first = FavoriteTracks::load(sessions.lease().unwrap(), async |session, continuation| {
        assert_eq!(session.account_id(), "first");
        assert_eq!(continuation, None);
        Ok::<_, io::Error>(page("Primera favorita", Some("opaque+/=")))
    })
    .await
    .unwrap();
    assert_eq!(
        first.tracks(&sessions).unwrap()[0].title,
        "Primera favorita"
    );
    let second = first
        .next_page(async |session, continuation| {
            assert_eq!(session.account_id(), "first");
            assert_eq!(continuation, Some("opaque+/="));
            Ok::<_, io::Error>(page("Segunda favorita", None))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        second.tracks(&sessions).unwrap()[0].title,
        "Segunda favorita"
    );
    let end = second
        .next_page(async |_, _| -> Result<TrackPageData, io::Error> {
            panic!("there is no continuation");
        })
        .await
        .unwrap();
    assert!(end.is_none());
}

#[tokio::test]
async fn changing_accounts_discards_an_in_flight_favorites_page() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let first = FavoriteTracks::load(sessions.lease().unwrap(), async |_, _| {
        Ok::<_, io::Error>(page("Favorita", Some("next")))
    })
    .await
    .unwrap();
    let pending = first
        .next_page(async |_, _| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(page("Favorita de la cuenta anterior", None))
        })
        .await;
    assert!(matches!(
        pending,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(first.tracks(&sessions), Err(SessionError::DifferentSession));
    let stale = first
        .next_page(async |_, _| -> Result<TrackPageData, io::Error> {
            panic!("a revoked activation cannot request another favorites page");
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
}
