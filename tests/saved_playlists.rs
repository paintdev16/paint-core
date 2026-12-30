use std::io;
use std::time::{Duration, SystemTime};

use paint_core::Track;
use paint_core::auth::{SessionError, SessionManager};
use paint_core::library::{
    LibraryError, PlaylistAppend, PlaylistAppendOutcome, PlaylistDeletion, PlaylistPageData,
    PlaylistSummary, SavedPlaylists,
};

fn fixture() -> Vec<PlaylistSummary> {
    vec![PlaylistSummary {
        browse_id: "VLtestPlaylist".into(),
        title: "Playlist de prueba".into(),
    }]
}

fn page(title: &str, cursor: Option<&str>) -> PlaylistPageData {
    PlaylistPageData {
        tracks: vec![Track {
            video_id: "demoTrack01".into(),
            title: title.into(),
            artists: vec![],
            album_title: None,
            thumbnails: Vec::new(),
            suggestion_details: None,
            duration_seconds: None,
        }],
        continuation: cursor.map(str::to_owned),
    }
}

#[tokio::test]
async fn refreshing_an_open_list_updates_it_only_after_a_successful_read() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let mut saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let denied = saved
        .refresh(async |_| {
            Err::<Vec<PlaylistSummary>, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await;
    assert!(matches!(denied, Err(LibraryError::Provider(_))));
    assert_eq!(saved.items(&sessions).unwrap(), fixture());

    saved
        .refresh(async |session| {
            assert_eq!(session.account_id(), "first");
            Ok::<_, io::Error>(vec![PlaylistSummary {
                browse_id: "VLnew".into(),
                title: "Actualizada".into(),
            }])
        })
        .await
        .unwrap();
    assert_eq!(saved.items(&sessions).unwrap()[0].browse_id, "VLnew");

    let revoked = saved
        .refresh(async |_| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(fixture())
        })
        .await;
    assert!(matches!(
        revoked,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(saved.items(&sessions), Err(SessionError::DifferentSession));
}

#[tokio::test]
async fn refreshing_a_playlist_discards_a_response_racing_with_an_edit() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let initial = async |_: &paint_core::auth::SessionLease, _: &str, _: Option<&str>| {
        Ok::<_, io::Error>(page("Antes", Some("old-cursor")))
    };
    let mut viewer = saved.load_tracks("VLtestPlaylist", initial).await.unwrap();
    let mut editor = saved.load_tracks("VLtestPlaylist", initial).await.unwrap();
    let result = viewer
        .refresh(async |_, _, cursor| {
            assert!(cursor.is_none());
            editor
                .append_track("demoTrack02", async |_, id, _| {
                    Ok::<_, io::Error>(PlaylistAppend {
                        browse_id: id.into(),
                        first_page: Some(page("Tras la edición", None)),
                    })
                })
                .await
                .unwrap();
            Ok::<_, io::Error>(page("Respuesta desactualizada", Some("stale-cursor")))
        })
        .await;
    assert!(matches!(result, Err(LibraryError::StalePlaylistPage)));
    assert_eq!(viewer.tracks(&sessions).unwrap()[0].title, "Antes");
    assert_eq!(
        editor.tracks(&sessions).unwrap()[0].title,
        "Tras la edición"
    );
}

#[tokio::test]
async fn deleting_a_playlist_removes_it_from_open_lists_and_invalidates_its_cursor() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let provider = async |_: &paint_core::auth::SessionLease| {
        let mut items = fixture();
        items.push(PlaylistSummary {
            browse_id: "VLkeep".into(),
            title: "Conservar".into(),
        });
        Ok::<_, io::Error>(items)
    };
    let mut saved = SavedPlaylists::load(sessions.lease().unwrap(), provider)
        .await
        .unwrap();
    let another_view = SavedPlaylists::load(sessions.lease().unwrap(), provider)
        .await
        .unwrap();
    let mut old_page = saved
        .load_tracks("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(page("Canción", Some("old-cursor")))
        })
        .await
        .unwrap();

    let denied = saved
        .delete("VLtestPlaylist", async |_, _| {
            Err::<PlaylistDeletion, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await;
    assert!(matches!(denied, Err(LibraryError::Provider(_))));
    let mismatch = saved
        .delete("VLtestPlaylist", async |_, _| {
            Ok::<_, io::Error>(PlaylistDeletion {
                browse_id: "VLkeep".into(),
            })
        })
        .await;
    assert!(matches!(
        mismatch,
        Err(LibraryError::InvalidPlaylistResponse)
    ));
    assert_eq!(saved.items(&sessions).unwrap().len(), 2);

    let pending = old_page
        .next_page(async |_, _, cursor| {
            assert_eq!(cursor, Some("old-cursor"));
            saved
                .delete("VLtestPlaylist", async |session, id| {
                    assert_eq!(session.account_id(), "first");
                    assert_eq!(id, "VLtestPlaylist");
                    Ok::<_, io::Error>(PlaylistDeletion {
                        browse_id: id.into(),
                    })
                })
                .await
                .unwrap();
            Ok::<_, io::Error>(page("Respuesta anterior", None))
        })
        .await;
    assert!(matches!(pending, Err(LibraryError::DeletedPlaylist)));
    for view in [&saved, &another_view] {
        assert_eq!(
            view.items(&sessions).unwrap(),
            vec![PlaylistSummary {
                browse_id: "VLkeep".into(),
                title: "Conservar".into()
            },]
        );
    }
    let stale = old_page
        .next_page(async |_, _, _| -> Result<PlaylistPageData, io::Error> {
            panic!("a deleted playlist must not be paginated");
        })
        .await;
    assert!(matches!(stale, Err(LibraryError::DeletedPlaylist)));
    let deleted_refresh = old_page
        .refresh(async |_, _, _| -> Result<PlaylistPageData, io::Error> {
            panic!("a deleted playlist cannot be refreshed");
        })
        .await;
    assert!(matches!(
        deleted_refresh,
        Err(LibraryError::DeletedPlaylist)
    ));
    let reopen = another_view
        .load_tracks(
            "VLtestPlaylist",
            async |_, _, _| -> Result<PlaylistPageData, io::Error> {
                panic!("a deleted playlist must not be reopened from an older list");
            },
        )
        .await;
    assert!(matches!(reopen, Err(LibraryError::DeletedPlaylist)));
}

#[tokio::test]
async fn playlist_deletion_does_not_affect_a_new_account() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let mut saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let stale = saved
        .delete("VLtestPlaylist", async |_, id| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(PlaylistDeletion {
                browse_id: id.into(),
            })
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    let second = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    assert_eq!(second.items(&sessions).unwrap(), fixture());
}

#[tokio::test]
async fn a_pending_edit_prevents_a_concurrent_delete_of_the_same_playlist() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let provider = async |_: &paint_core::auth::SessionLease| Ok::<_, io::Error>(fixture());
    let mut first = SavedPlaylists::load(sessions.lease().unwrap(), provider)
        .await
        .unwrap();
    let mut second = SavedPlaylists::load(sessions.lease().unwrap(), provider)
        .await
        .unwrap();
    first
        .rename("VLtestPlaylist", "Nuevo", async |_, id, title| {
            let pending = second
                .delete(id, async |_, _| -> Result<PlaylistDeletion, io::Error> {
                    panic!("an overlapping deletion must not reach the provider");
                })
                .await;
            assert!(matches!(
                pending,
                Err(LibraryError::PlaylistUpdateInProgress)
            ));
            Ok::<_, io::Error>(PlaylistSummary {
                browse_id: id.into(),
                title: title.into(),
            })
        })
        .await
        .unwrap();
    assert_eq!(first.items(&sessions).unwrap()[0].title, "Nuevo");
    assert_eq!(second.items(&sessions).unwrap(), fixture());
}

#[tokio::test]
async fn a_playlist_appears_and_can_be_opened_after_provider_confirmation() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let mut saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();

    let empty = saved
        .create("  ", async |_, _| -> Result<PlaylistSummary, io::Error> {
            panic!("an empty title must not reach the provider");
        })
        .await;
    assert!(matches!(empty, Err(LibraryError::InvalidPlaylistTitle)));
    let denied = saved
        .create("Favoritas", async |_, _| {
            Err::<PlaylistSummary, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await;
    assert!(matches!(denied, Err(LibraryError::Provider(_))));
    let malformed = saved
        .create("Favoritas", async |_, _| {
            Ok::<_, io::Error>(PlaylistSummary {
                browse_id: String::new(),
                title: "Favoritas".into(),
            })
        })
        .await;
    assert!(matches!(
        malformed,
        Err(LibraryError::InvalidPlaylistResponse)
    ));
    assert_eq!(saved.items(&sessions).unwrap(), fixture());

    let create = async |session: &paint_core::auth::SessionLease, title: &str| {
        assert_eq!(session.account_id(), "first");
        assert_eq!(title, "Favoritas");
        Ok::<_, io::Error>(PlaylistSummary {
            browse_id: "VLnewPlaylist".into(),
            title: "Favoritas".into(),
        })
    };
    let id = saved.create("  Favoritas  ", create).await.unwrap();
    assert_eq!(id, "VLnewPlaylist");
    assert_eq!(saved.create("Favoritas", create).await.unwrap(), id);
    assert_eq!(saved.items(&sessions).unwrap().len(), 2);
    assert_eq!(saved.items(&sessions).unwrap()[0].title, "Favoritas");
    let created = saved
        .load_tracks(&id, async |_, requested, cursor| {
            assert_eq!(requested, "VLnewPlaylist");
            assert!(cursor.is_none());
            Ok::<_, io::Error>(PlaylistPageData {
                tracks: vec![],
                continuation: None,
            })
        })
        .await
        .unwrap();
    assert!(created.tracks(&sessions).unwrap().is_empty());
}

#[tokio::test]
async fn an_in_flight_creation_cannot_update_a_new_account() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let mut saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let stale = saved
        .create("Nueva", async |_, _| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(PlaylistSummary {
                browse_id: "VLnewPlaylist".into(),
                title: "Nueva".into(),
            })
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(saved.items(&sessions), Err(SessionError::DifferentSession));
}

#[tokio::test]
async fn renaming_updates_only_the_confirmed_playlist_without_reordering() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let mut saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        let mut playlists = fixture();
        playlists.push(PlaylistSummary {
            browse_id: "VLsecond".into(),
            title: "Segunda".into(),
        });
        Ok::<_, io::Error>(playlists)
    })
    .await
    .unwrap();

    let unknown = saved
        .rename(
            "unknown",
            "Nuevo",
            async |_, _, _| -> Result<PlaylistSummary, io::Error> {
                panic!("a playlist outside this list must not reach the provider");
            },
        )
        .await;
    assert!(matches!(unknown, Err(LibraryError::UnknownPlaylist)));
    let denied = saved
        .rename("VLsecond", "Nuevo", async |_, _, _| {
            Err::<PlaylistSummary, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await;
    assert!(matches!(denied, Err(LibraryError::Provider(_))));
    let mismatch = saved
        .rename("VLsecond", "Nuevo", async |_, _, _| {
            Ok::<_, io::Error>(PlaylistSummary {
                browse_id: "VLtestPlaylist".into(),
                title: "Otra".into(),
            })
        })
        .await;
    assert!(matches!(
        mismatch,
        Err(LibraryError::InvalidPlaylistResponse)
    ));
    assert_eq!(saved.items(&sessions).unwrap()[1].title, "Segunda");

    saved
        .rename(
            "VLsecond",
            "  Música nueva  ",
            async |session, id, title| {
                assert_eq!(session.account_id(), "first");
                assert_eq!(id, "VLsecond");
                assert_eq!(title, "Música nueva");
                Ok::<_, io::Error>(PlaylistSummary {
                    browse_id: id.into(),
                    title: "Música Nueva".into(),
                })
            },
        )
        .await
        .unwrap();
    let items = saved.items(&sessions).unwrap();
    assert_eq!(items[0], fixture()[0]);
    assert_eq!(items[1].browse_id, "VLsecond");
    assert_eq!(items[1].title, "Música Nueva");
}

#[tokio::test]
async fn a_rename_in_flight_is_discarded_on_account_change() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let mut saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let stale = saved
        .rename("VLtestPlaylist", "Nuevo", async |_, id, title| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(PlaylistSummary {
                browse_id: id.into(),
                title: title.into(),
            })
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(saved.items(&sessions), Err(SessionError::DifferentSession));
}

#[tokio::test]
async fn adding_a_song_replaces_the_page_and_invalidates_older_cursors() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let initial = async |_: &paint_core::auth::SessionLease, _: &str, _: Option<&str>| {
        Ok::<_, io::Error>(page("Antes", Some("old-cursor")))
    };
    let mut playlist = saved.load_tracks("VLtestPlaylist", initial).await.unwrap();
    let old_view = saved.load_tracks("VLtestPlaylist", initial).await.unwrap();

    let denied = playlist
        .append_track("demoTrack02", async |_, _, _| {
            Err::<PlaylistAppend, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await;
    assert!(matches!(denied, Err(LibraryError::Provider(_))));
    assert_eq!(playlist.tracks(&sessions).unwrap()[0].title, "Antes");

    let stale = old_view
        .next_page(async |_, _, cursor| {
            assert_eq!(cursor, Some("old-cursor"));
            let outcome = playlist
                .append_track("demoTrack02", async |session, id, video_id| {
                    assert_eq!(session.account_id(), "first");
                    assert_eq!(id, "VLtestPlaylist");
                    assert_eq!(video_id, "demoTrack02");
                    Ok::<_, io::Error>(PlaylistAppend {
                        browse_id: id.into(),
                        first_page: Some(page("Página actualizada", Some("fresh-cursor"))),
                    })
                })
                .await
                .unwrap();
            assert_eq!(outcome, PlaylistAppendOutcome::Updated);
            Ok::<_, io::Error>(page("Continuación anterior", None))
        })
        .await;
    assert!(matches!(stale, Err(LibraryError::StalePlaylistPage)));
    assert_eq!(
        playlist.tracks(&sessions).unwrap()[0].title,
        "Página actualizada"
    );
    let stale = old_view
        .next_page(async |_, _, _| -> Result<PlaylistPageData, io::Error> {
            panic!("a stale cursor must not reach the provider");
        })
        .await;
    assert!(matches!(stale, Err(LibraryError::StalePlaylistPage)));
    let next = playlist
        .next_page(async |_, id, cursor| {
            assert_eq!(id, "VLtestPlaylist");
            assert_eq!(cursor, Some("fresh-cursor"));
            Ok::<_, io::Error>(page("Después", None))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(next.tracks(&sessions).unwrap()[0].title, "Después");
}

#[tokio::test]
async fn an_append_in_flight_is_discarded_on_account_change() {
    let mut sessions = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", expiry).unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let mut playlist = saved
        .load_tracks("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(page("Antes", None))
        })
        .await
        .unwrap();
    let stale = playlist
        .append_track("demoTrack02", async |_, id, _| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(PlaylistAppend {
                browse_id: id.into(),
                first_page: Some(page("No debe aplicarse", None)),
            })
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(
        playlist.tracks(&sessions),
        Err(SessionError::DifferentSession)
    );
}

#[tokio::test]
async fn confirmed_append_without_a_new_page_still_invalidates_continuations() {
    let mut sessions = SessionManager::default();
    sessions
        .activate("first", SystemTime::now() + Duration::from_secs(600))
        .unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let mut playlist = saved
        .load_tracks("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(page("Antes", Some("old")))
        })
        .await
        .unwrap();
    let outcome = playlist
        .append_track("demoTrack02", async |_, id, _| {
            Ok::<_, io::Error>(PlaylistAppend {
                browse_id: id.into(),
                first_page: None,
            })
        })
        .await
        .unwrap();
    assert_eq!(outcome, PlaylistAppendOutcome::RefreshRequired);
    let stale = playlist
        .next_page(async |_, _, _| -> Result<PlaylistPageData, io::Error> {
            panic!("the old cursor is no longer valid");
        })
        .await;
    assert!(matches!(stale, Err(LibraryError::StalePlaylistPage)));
    let denied = playlist
        .refresh(async |_, _, _| {
            Err::<PlaylistPageData, _>(io::Error::from(io::ErrorKind::PermissionDenied))
        })
        .await;
    assert!(matches!(denied, Err(LibraryError::Provider(_))));
    assert_eq!(playlist.tracks(&sessions).unwrap()[0].title, "Antes");

    playlist
        .refresh(async |session, id, cursor| {
            assert_eq!(session.account_id(), "first");
            assert_eq!(id, "VLtestPlaylist");
            assert!(cursor.is_none());
            Ok::<_, io::Error>(page("Página sincronizada", Some("fresh")))
        })
        .await
        .unwrap();
    assert_eq!(
        playlist.tracks(&sessions).unwrap()[0].title,
        "Página sincronizada"
    );
    let next = playlist
        .next_page(async |_, _, cursor| {
            assert_eq!(cursor, Some("fresh"));
            Ok::<_, io::Error>(page("Continuación nueva", None))
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        next.tracks(&sessions).unwrap()[0].title,
        "Continuación nueva"
    );
}

#[tokio::test]
async fn playlist_pagination_keeps_its_id_and_opaque_cursor() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();

    let unknown = saved
        .load_tracks(
            "other",
            async |_, _, _| -> Result<PlaylistPageData, io::Error> {
                panic!("the playlist is outside the saved result");
            },
        )
        .await;
    assert!(matches!(unknown, Err(LibraryError::UnknownPlaylist)));
    let provider =
        async |session: &paint_core::auth::SessionLease, id: &str, cursor: Option<&str>| {
            assert_eq!(session.account_id(), "first");
            assert_eq!(id, "VLtestPlaylist");
            Ok::<_, io::Error>(match cursor {
                None => page("Primera canción", Some("cursor+=/")),
                Some("cursor+=/") => page("Segunda canción", None),
                _ => panic!("unexpected cursor"),
            })
        };

    let first = saved.load_tracks("VLtestPlaylist", provider).await.unwrap();
    assert_eq!(first.tracks(&sessions).unwrap()[0].title, "Primera canción");
    let second = first.next_page(provider).await.unwrap().unwrap();
    assert_eq!(
        second.tracks(&sessions).unwrap()[0].title,
        "Segunda canción"
    );
    let end = second
        .next_page(async |_, _, _| -> Result<PlaylistPageData, io::Error> {
            panic!("the last page has no continuation");
        })
        .await
        .unwrap();
    assert!(end.is_none());
}

#[tokio::test]
async fn an_account_change_invalidates_in_flight_and_subsequent_pages() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let saved = SavedPlaylists::load(sessions.lease().unwrap(), async |_| {
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    let first = saved
        .load_tracks("VLtestPlaylist", async |_, _, _| {
            Ok::<_, io::Error>(page("Primera canción", Some("cursor")))
        })
        .await
        .unwrap();

    let in_flight = first
        .next_page(async |_, _, _| {
            tokio::task::yield_now().await;
            sessions.activate("second", expiry).unwrap();
            Ok::<_, io::Error>(page("Segunda canción", None))
        })
        .await;
    assert!(matches!(
        in_flight,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(first.tracks(&sessions), Err(SessionError::DifferentSession));

    let stale = first
        .next_page(async |_, _, _| -> Result<PlaylistPageData, io::Error> {
            panic!("a revoked session must never request another page");
        })
        .await;
    assert!(matches!(
        stale,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
}

#[tokio::test]
async fn saved_playlists_belong_only_to_the_activation_that_loaded_them() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let playlists = SavedPlaylists::load(sessions.lease().unwrap(), async |session| {
        assert_eq!(session.account_id(), "first");
        Ok::<_, io::Error>(fixture())
    })
    .await
    .unwrap();
    assert_eq!(playlists.items(&sessions).unwrap(), fixture());

    let mut separate = SessionManager::default();
    separate.activate("first", expiry).unwrap();
    assert_eq!(
        playlists.items(&separate),
        Err(SessionError::DifferentSession)
    );
    sessions.activate("second", expiry).unwrap();
    assert_eq!(
        playlists.items(&sessions),
        Err(SessionError::DifferentSession)
    );
}

#[tokio::test]
async fn changing_accounts_during_the_query_discards_the_result() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let result = SavedPlaylists::load(sessions.lease().unwrap(), async |session| {
        assert_eq!(session.account_id(), "first");
        tokio::task::yield_now().await;
        sessions.activate("second", expiry).unwrap();
        Ok::<_, io::Error>(fixture())
    })
    .await;
    assert!(matches!(
        result,
        Err(LibraryError::Session(SessionError::Revoked))
    ));
    assert_eq!(sessions.lease().unwrap().account_id(), "second");
}

#[tokio::test]
async fn an_expired_session_does_not_call_the_playlist_provider() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut sessions = SessionManager::default();
    sessions.activate("first", expiry).unwrap();
    let lease = sessions.lease().unwrap();
    assert!(sessions.report_expired(&lease));
    let result = SavedPlaylists::load(
        lease,
        async |_| -> Result<Vec<PlaylistSummary>, io::Error> {
            panic!("the provider must not receive an expired session");
        },
    )
    .await;
    assert!(matches!(
        result,
        Err(LibraryError::Session(SessionError::Expired))
    ));
}
