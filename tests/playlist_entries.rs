use std::io;
use std::time::{Duration, SystemTime};

use paint_core::Track;
use paint_core::auth::{SessionError, SessionManager};
use paint_core::library::{
    LibraryError, PlaylistEditOutcome, PlaylistEntry, PlaylistEntryPageData, PlaylistMove,
    PlaylistPageData, PlaylistRemoval, PlaylistSummary, SavedPlaylists,
};

fn entry(id: &str) -> PlaylistEntry {
    PlaylistEntry {
        entry_id: id.into(),
        track: Track {
            video_id: "demoTrack01".into(),
            title: "Canción repetida".into(),
            artists: vec![],
            album_title: None,
            thumbnails: Vec::new(),
            suggestion_details: None,
            duration_seconds: None,
        },
    }
}

fn playlist() -> Vec<PlaylistSummary> {
    vec![PlaylistSummary {
        browse_id: "VLtestPlaylist".into(),
        title: "Playlist".into(),
    }]
}

#[tokio::test]
async fn reordering_moves_the_exact_occurrence_before_an_entry_or_to_the_end() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(playlist())
    })
    .await
    .unwrap();
    let mut page = saved
        .load_entries("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(PlaylistEntryPageData {
                entries: vec![entry("item-one"), entry("item-middle"), entry("item-two")],
                continuation: None,
            })
        })
        .await
        .unwrap();
    let invalid = page
        .move_entry(
            "item-two",
            Some("item-two"),
            async |_, _, _, _| -> Result<PlaylistMove, io::Error> {
                panic!("a move cannot use its own entry as a destination");
            },
        )
        .await;
    assert!(matches!(
        invalid,
        Err(LibraryError::InvalidPlaylistDestination)
    ));

    let mismatch = page
        .move_entry("item-two", Some("item-one"), async |_, id, entry_id, _| {
            Ok::<_, io::Error>(PlaylistMove {
                browse_id: id.into(),
                entry_id: entry_id.into(),
                before_entry_id: None,
                first_page: None,
            })
        })
        .await;
    assert!(matches!(
        mismatch,
        Err(LibraryError::InvalidPlaylistResponse)
    ));
    assert_eq!(page.entries(&sessions).unwrap()[0].entry_id, "item-one");

    let outcome = page
        .move_entry(
            "item-two",
            Some("item-one"),
            async |session, id, entry_id, before| {
                assert_eq!(session.account_id(), "first");
                assert_eq!(id, "VLtestPlaylist");
                assert_eq!(entry_id, "item-two");
                assert_eq!(before, Some("item-one"));
                Ok::<_, io::Error>(PlaylistMove {
                    browse_id: id.into(),
                    entry_id: entry_id.into(),
                    before_entry_id: before.map(str::to_owned),
                    first_page: Some(PlaylistEntryPageData {
                        entries: vec![entry("item-two"), entry("item-one"), entry("item-middle")],
                        continuation: None,
                    }),
                })
            },
        )
        .await
        .unwrap();
    assert_eq!(outcome, PlaylistEditOutcome::Updated);
    assert_eq!(
        page.entries(&sessions).unwrap(),
        &[entry("item-two"), entry("item-one"), entry("item-middle")]
    );

    let outcome = page
        .move_entry("item-two", None, async |_, id, entry_id, before| {
            assert!(before.is_none());
            Ok::<_, io::Error>(PlaylistMove {
                browse_id: id.into(),
                entry_id: entry_id.into(),
                before_entry_id: None,
                first_page: Some(PlaylistEntryPageData {
                    entries: vec![entry("item-one"), entry("item-middle"), entry("item-two")],
                    continuation: None,
                }),
            })
        })
        .await
        .unwrap();
    assert_eq!(outcome, PlaylistEditOutcome::Updated);
    assert_eq!(
        page.entries(&sessions).unwrap().last().unwrap().entry_id,
        "item-two"
    );

    let confirmed_with_old_page = page
        .move_entry(
            "item-two",
            Some("item-one"),
            async |_, id, entry_id, before| {
                Ok::<_, io::Error>(PlaylistMove {
                    browse_id: id.into(),
                    entry_id: entry_id.into(),
                    before_entry_id: before.map(str::to_owned),
                    first_page: Some(PlaylistEntryPageData {
                        entries: vec![entry("item-one"), entry("item-middle"), entry("item-two")],
                        continuation: None,
                    }),
                })
            },
        )
        .await
        .unwrap();
    assert_eq!(
        confirmed_with_old_page,
        PlaylistEditOutcome::RefreshRequired
    );
    let stale = page
        .next_page(
            async |_, _, _| -> Result<PlaylistEntryPageData, io::Error> {
                panic!("a stale page must not contact the provider");
            },
        )
        .await;
    assert!(matches!(stale, Err(LibraryError::StalePlaylistPage)));
    let duplicate = page
        .refresh(async |_, _, _| {
            Ok::<_, io::Error>(PlaylistEntryPageData {
                entries: vec![entry("item-one"), entry("item-one")],
                continuation: None,
            })
        })
        .await;
    assert!(matches!(
        duplicate,
        Err(LibraryError::InvalidPlaylistResponse)
    ));
    assert_eq!(page.entries(&sessions).unwrap()[0].entry_id, "item-one");
    page.refresh(async |_, _, cursor| {
        assert!(cursor.is_none());
        Ok::<_, io::Error>(PlaylistEntryPageData {
            entries: vec![entry("item-two"), entry("item-one"), entry("item-middle")],
            continuation: None,
        })
    })
    .await
    .unwrap();
    assert_eq!(page.entries(&sessions).unwrap()[0].entry_id, "item-two");
}

#[tokio::test]
async fn removes_only_the_selected_occurrence_of_a_repeated_song() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(playlist())
    })
    .await
    .unwrap();
    let old_tracks = saved
        .load_tracks("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(PlaylistPageData {
                tracks: vec![entry("item-one").track, entry("item-two").track],
                continuation: Some("old-tracks-cursor".into()),
            })
        })
        .await
        .unwrap();
    let mut page = saved
        .load_entries("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(PlaylistEntryPageData {
                entries: vec![entry("item-one"), entry("item-two")],
                continuation: Some("old-cursor".into()),
            })
        })
        .await
        .unwrap();
    assert_eq!(
        page.entries(&sessions).unwrap(),
        &[entry("item-one"), entry("item-two")]
    );

    let missing = page
        .remove_entry(
            "demoTrack01",
            async |_, _, _| -> Result<PlaylistRemoval, io::Error> {
                panic!("a video ID must not be submitted as an occurrence");
            },
        )
        .await;
    assert!(matches!(missing, Err(LibraryError::UnknownPlaylistEntry)));
    let wrong = page
        .remove_entry("item-two", async |_, id, _| {
            Ok::<_, io::Error>(PlaylistRemoval {
                browse_id: id.into(),
                entry_id: "item-one".into(),
                first_page: None,
            })
        })
        .await;
    assert!(matches!(wrong, Err(LibraryError::InvalidPlaylistResponse)));
    assert_eq!(page.entries(&sessions).unwrap().len(), 2);

    let outcome = page
        .remove_entry("item-two", async |session, id, entry_id| {
            assert_eq!(session.account_id(), "first");
            assert_eq!(id, "VLtestPlaylist");
            assert_eq!(entry_id, "item-two");
            Ok::<_, io::Error>(PlaylistRemoval {
                browse_id: id.into(),
                entry_id: entry_id.into(),
                first_page: Some(PlaylistEntryPageData {
                    entries: vec![entry("item-one")],
                    continuation: None,
                }),
            })
        })
        .await
        .unwrap();
    assert_eq!(outcome, PlaylistEditOutcome::Updated);
    assert_eq!(page.entries(&sessions).unwrap(), &[entry("item-one")]);
    let stale = old_tracks
        .next_page(async |_, _, _| -> Result<PlaylistPageData, io::Error> {
            panic!("removing an entry must invalidate older track views too");
        })
        .await;
    assert!(matches!(stale, Err(LibraryError::StalePlaylistPage)));
    assert!(
        page.next_page(
            async |_, _, _| -> Result<PlaylistEntryPageData, io::Error> {
                panic!("the refreshed page has no successor");
            }
        )
        .await
        .unwrap()
        .is_none()
    );
}

#[tokio::test]
async fn an_account_change_discards_a_pending_playlist_removal() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(playlist())
    })
    .await
    .unwrap();
    let mut page = saved
        .load_entries("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(PlaylistEntryPageData {
                entries: vec![entry("item-one")],
                continuation: None,
            })
        })
        .await
        .unwrap();
    let stale = page
        .remove_entry("item-one", async |_, id, entry_id| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(PlaylistRemoval {
                browse_id: id.into(),
                entry_id: entry_id.into(),
                first_page: None,
            })
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(page.entries(&sessions), Err(SessionError::DifferentSession));
}
