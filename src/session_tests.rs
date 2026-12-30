use std::num::{NonZeroU16, NonZeroU32};
use std::path::Path;
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant, SystemTime};

use rodio::cpal::StreamError;
use rodio::mixer::mixer;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::{SessionError, SessionManager, SessionStatus};
use crate::library::{HistoryEntry, HistoryPageData, PlaybackHistory};
use crate::session::{
    AuthorizedPlaybackError, AuthorizedPreparedPlayback, AuthorizedWav, EqualizerSettings,
    LocalPlaybackError, PlaybackOutput, PlaybackPreferences, PlaybackSession, PlaybackSource,
    PlaybackState, PreparedPlayback, QueueChange, RemoteWav, RemoteWavError, RepeatMode,
    record_output_error,
};
use crate::{
    Client, ClientConfig, ClientContext, PlaybackTarget, Track, TrackVersion, TrackVersionKind,
    TrackVersions,
};

fn fixture(name: &str) -> std::path::PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
        .join(name)
}

fn catalog_track(number: u8) -> Track {
    Track {
        video_id: format!("demoTrack0{number}"),
        title: format!("Canción {number}"),
        artists: vec![],
        album_title: None,
        thumbnails: Vec::new(),
        suggestion_details: None,
        duration_seconds: None,
    }
}

#[tokio::test]
async fn authorized_playback_publishes_history_changes_without_reloading() {
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut authorizations = SessionManager::default();
    authorizations.activate("first", expiry).unwrap();
    let lease = authorizations.lease().unwrap();
    let history = PlaybackHistory::load(lease.clone(), async |_, _| {
        Ok::<_, std::io::Error>(HistoryPageData {
            entries: vec![HistoryEntry {
                track: catalog_track(2),
                played_at: None,
            }],
            continuation: Some("next".into()),
        })
    })
    .await
    .unwrap();
    let mut events = history.subscribe_updates(&authorizations).unwrap();
    use tokio::sync::broadcast::error::TryRecvError;
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    let (mixer, _samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());

    for number in [1, 2, 3, 4, 2] {
        let version = TrackVersion {
            track: catalog_track(number),
            kind: TrackVersionKind::Audio,
        };
        let prepared = AuthorizedPreparedPlayback::resolve(
            PlaybackTarget {
                version: &version,
                position_seconds: None,
            },
            lease.clone(),
            |_, _| RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec()),
        )
        .await
        .unwrap();
        session.play_authorized(&prepared, &authorizations).unwrap();
        assert_eq!(events.try_recv(), Ok(()));
    }
    let entries = history.entries(&authorizations).unwrap();
    assert_eq!(
        entries
            .iter()
            .map(|entry| entry.track.title.as_str())
            .collect::<Vec<_>>(),
        ["Canción 2", "Canción 4", "Canción 3", "Canción 1"]
    );
    assert!(entries[0].played_at.is_some());
    assert!(session.recent_history().is_empty());
    session.seek(Duration::ZERO).unwrap();
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    assert_eq!(history.entries(&authorizations).unwrap(), entries);

    let next = history
        .next_page(async |_, _| {
            Ok::<_, std::io::Error>(HistoryPageData {
                entries: vec![
                    HistoryEntry {
                        track: catalog_track(1),
                        played_at: None,
                    },
                    HistoryEntry {
                        track: catalog_track(5),
                        played_at: None,
                    },
                ],
                continuation: None,
            })
        })
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        next.entries(&authorizations).unwrap()[0].track.title,
        "Canción 5"
    );
    assert_eq!(next.entries(&authorizations).unwrap().len(), 1);
    let provider_play = entries[0].played_at.unwrap() + Duration::from_secs(1);
    let updated_by_provider = PlaybackHistory::load(lease, async |_, _| {
        Ok::<_, std::io::Error>(HistoryPageData {
            entries: vec![
                HistoryEntry {
                    track: catalog_track(5),
                    played_at: Some(provider_play + Duration::from_secs(1)),
                },
                HistoryEntry {
                    track: catalog_track(2),
                    played_at: Some(provider_play),
                },
            ],
            continuation: None,
        })
    })
    .await
    .unwrap();
    let combined = updated_by_provider.entries(&authorizations).unwrap();
    assert_eq!(combined[0].track.title, "Canción 5");
    assert_eq!(combined[1].track.title, "Canción 2");
    assert_eq!(combined[1].played_at, Some(provider_play));
    assert_eq!(combined.len(), 5);
    authorizations.activate("second", expiry).unwrap();
    assert_eq!(
        history.entries(&authorizations),
        Err(SessionError::DifferentSession)
    );
}

#[tokio::test]
async fn catalog_target_starts_from_the_resolved_timestamp() {
    let server = MockServer::start().await;
    let mut panel: serde_json::Value =
        serde_json::from_str(include_str!("../tests/fixtures/track-versions.json")).unwrap();
    let linked_audio = panel
        .pointer_mut(concat!(
            "/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer",
            "/watchNextTabbedResultsRenderer/tabs/0/tabRenderer/content/musicQueueRenderer",
            "/content/playlistPanelRenderer/contents/1/playlistPanelVideoWrapperRenderer/counterpart/0"
        ))
        .unwrap();
    linked_audio["segmentMap"] = serde_json::json!({"segment": [{
        "primaryVideoStartTimeMilliseconds": 0,
        "counterpartVideoStartTimeMilliseconds": 1_000
    }]});
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .and(wiremock::matchers::body_partial_json(
            serde_json::json!({"videoId": "Ob9dl7Sy2Cg"}),
        ))
        .respond_with(ResponseTemplate::new(200).set_body_json(panel))
        .expect(1)
        .mount(&server)
        .await;
    let client = Client::new(ClientConfig {
        base_url: server.uri(),
        context: ClientContext {
            client_version: "1.local".into(),
            language: "es".into(),
            region: "PE".into(),
            visitor_data: None,
        },
        timeout: Duration::from_secs(5),
    })
    .unwrap();
    let versions = client.track_versions("Ob9dl7Sy2Cg").await.unwrap();
    let target = |position| {
        versions
            .resolve_playback(TrackVersionKind::Audio, Some(position))
            .unwrap()
    };
    let (mixer, mut samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let local = fixture("tone-after-one-second.wav");
    let queued = fixture("tone.wav");
    session.enqueue(&queued);
    session
        .play_target(target(0), |id| {
            assert_eq!(id, "BtprzsSbQZ0");
            Some(AuthorizedWav::Local(&local))
        })
        .unwrap();
    assert_eq!(session.current_video_id(), Some("BtprzsSbQZ0"));
    assert_eq!(session.recent_history()[0].track.video_id, "BtprzsSbQZ0");
    assert_eq!(session.position(), Some(Duration::from_secs(1)));
    assert_eq!(session.duration(), Some(Duration::from_millis(1_100)));
    assert!(samples.by_ref().take(32).any(|sample| sample.abs() > 0.1));
    samples.by_ref().take(64).for_each(drop);
    assert!(
        session
            .position()
            .is_some_and(|position| position > Duration::from_secs(1))
    );

    assert!(matches!(
        session.play_target(target(0), |_| None),
        Err(LocalPlaybackError::SourceUnavailable)
    ));
    assert!(matches!(
        session.play_target(target(1), |_| Some(AuthorizedWav::Local(&local))),
        Err(LocalPlaybackError::PositionOutsideSource)
    ));
    assert_eq!(session.current(), Some(local.as_path()));
    assert_eq!(session.state(), PlaybackState::Playing);
    samples.by_ref().take(1_000).for_each(drop);
    assert!(session.update().unwrap());
    assert_eq!(session.current(), Some(queued.as_path()));
    assert_eq!(session.current_video_id(), None);
    assert_eq!(session.recent_history().len(), 1);
}

#[tokio::test]
async fn prepares_an_authorized_source_without_changing_the_session() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/denied.wav"))
        .respond_with(ResponseTemplate::new(403))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/audio.wav"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_bytes!("../tests/fixtures/tone-after-one-second.wav").to_vec(),
            "audio/wav",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let versions = crate::parser::parse_track_versions(
        include_bytes!("../tests/fixtures/track-versions.json"),
        "BtprzsSbQZ0",
    )
    .unwrap();
    let target = || {
        versions
            .resolve_playback(TrackVersionKind::Audio, Some(1))
            .unwrap()
    };
    let local = fixture("tone.wav");
    let (mixer, mut samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    session.enqueue(&local);
    session.enqueue(&local);
    assert!(session.play().unwrap());

    let denied = format!("{}/denied.wav", server.uri());
    assert!(matches!(
        PreparedPlayback::resolve(target(), |_| RemoteWav::fetch(&denied)).await,
        Err(RemoteWavError::HttpStatus(403))
    ));
    assert_eq!(session.current(), Some(local.as_path()));

    let url = format!("{}/audio.wav", server.uri());
    let (prepared, paused) = tokio::join!(
        PreparedPlayback::resolve(target(), |id| async move {
            assert_eq!(id, "BtprzsSbQZ0");
            RemoteWav::fetch(&url).await
        }),
        async { session.pause() }
    );
    assert!(paused);
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(session.current(), Some(local.as_path()));

    session.play_prepared(&prepared.unwrap()).unwrap();
    assert_eq!(session.current_video_id(), Some("BtprzsSbQZ0"));
    assert_eq!(session.current_source(), Some(PlaybackSource::Remote));
    assert_eq!(session.position(), Some(Duration::from_secs(1)));
    assert!(samples.by_ref().take(32).any(|sample| sample.abs() > 0.1));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(local.as_path()));
}

#[tokio::test]
async fn authorized_audio_rejects_expired_and_previous_account_sessions() {
    use std::time::SystemTime;

    let versions = crate::parser::parse_track_versions(
        include_bytes!("../tests/fixtures/track-versions.json"),
        "BtprzsSbQZ0",
    )
    .unwrap();
    let target = || {
        versions
            .resolve_playback(TrackVersionKind::Audio, None)
            .unwrap()
    };
    let (mixer, _samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut player = PlaybackSession::with_mixer(mixer, Arc::default());
    let mut sessions = SessionManager::default();
    let future = SystemTime::now() + Duration::from_secs(600);
    sessions.activate("first", future).unwrap();
    let first = sessions.lease().unwrap();
    let prepare =
        |_: &str, _| RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec());
    let prepared = AuthorizedPreparedPlayback::resolve(target(), first.clone(), |id, session| {
        assert_eq!(id, "BtprzsSbQZ0");
        assert_eq!(session.account_id(), "first");
        prepare(id, session)
    })
    .await
    .unwrap();
    player.play_authorized(&prepared, &sessions).unwrap();
    player.stop();

    let mut other = SessionManager::default();
    other.activate("first", future).unwrap();
    assert!(matches!(
        player.play_authorized(&prepared, &other),
        Err(LocalPlaybackError::Session(SessionError::DifferentSession))
    ));

    let switching = &mut sessions;
    let changed = AuthorizedPreparedPlayback::resolve(target(), first, |id, session| async move {
        let wav = prepare(id, session).await?;
        switching.activate("second", future).unwrap();
        Ok::<_, RemoteWavError>(wav)
    })
    .await;
    assert!(matches!(
        changed,
        Err(AuthorizedPlaybackError::Session(SessionError::Revoked))
    ));
    assert!(matches!(
        player.play_authorized(&prepared, &sessions),
        Err(LocalPlaybackError::Session(SessionError::DifferentSession))
    ));
    assert_eq!(player.state(), PlaybackState::Stopped);
    let expiry = SystemTime::now() + Duration::from_secs(1);
    sessions.activate("short-lived", expiry).unwrap();
    let short_lived = sessions.lease().unwrap();
    let expired_while_preparing = AuthorizedPreparedPlayback::resolve(
        target(),
        short_lived.clone(),
        |id, session| async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            prepare(id, session).await
        },
    )
    .await;
    assert!(matches!(
        expired_while_preparing,
        Err(AuthorizedPlaybackError::Session(SessionError::Expired))
    ));
    assert_eq!(sessions.status(), SessionStatus::Expired);
    assert!(matches!(
        AuthorizedPreparedPlayback::resolve(
            target(),
            short_lived,
            |_, _| -> std::future::Ready<Result<RemoteWav, RemoteWavError>> {
                panic!("an expired session must not invoke its provider");
            },
        )
        .await,
        Err(AuthorizedPlaybackError::Session(SessionError::Expired))
    ));
}

#[test]
fn seeks_within_the_current_wave_and_preserves_pause_and_queue() {
    let (mixer, mut samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let local = fixture("tone-after-one-second.wav");
    let queued = fixture("tone.wav");
    assert!(matches!(
        session.seek(Duration::ZERO),
        Err(LocalPlaybackError::NoActiveTrack)
    ));
    session.enqueue(&local);
    session.enqueue(&queued);
    assert!(session.play().unwrap());
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));

    assert!(session.pause());
    session.seek(Duration::from_secs(1)).unwrap();
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(session.position(), Some(Duration::from_secs(1)));
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));
    assert!(session.play().unwrap());
    assert!(samples.by_ref().take(96).any(|sample| sample.abs() > 0.1));

    assert!(matches!(
        session.seek(Duration::from_millis(1_100)),
        Err(LocalPlaybackError::PositionOutsideSource)
    ));
    assert_eq!(session.current(), Some(local.as_path()));
    assert_eq!(session.state(), PlaybackState::Playing);
    session.seek(Duration::from_millis(500)).unwrap();
    assert_eq!(session.position(), Some(Duration::from_millis(500)));
    assert!(samples.by_ref().take(32).all(|sample| sample == 0.0));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(queued.as_path()));
    assert_eq!(session.position(), Some(Duration::ZERO));
    samples.by_ref().take(1_000).for_each(drop);
    assert_eq!(session.state(), PlaybackState::Ended);
    session.seek(Duration::ZERO).unwrap();
    assert_eq!(session.state(), PlaybackState::Paused);
}

#[test]
fn switches_local_versions_in_both_directions_with_the_same_playback_session() {
    let song = TemporarySwitchWav::new(0);
    let video = TemporarySwitchWav::new(2);
    let short = fixture("tone.wav");
    let (mixer, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    session.enqueue(&short);
    session.enqueue(fixture("tone-after-one-second.wav"));
    let queue_ids = session
        .pending_tracks()
        .map(|entry| entry.id)
        .collect::<Vec<_>>();
    let mut queue_events = session.subscribe_queue();

    let song_version = || TrackVersion {
        track: catalog_track(1),
        kind: TrackVersionKind::Audio,
    };
    let video_version = || TrackVersion {
        track: catalog_track(2),
        kind: TrackVersionKind::OfficialVideo,
    };
    let to_video = TrackVersions {
        selected: song_version(),
        counterpart: Some(video_version()),
        counterpart_offset_ms: Some(2_000),
    };
    let to_song = TrackVersions {
        selected: video_version(),
        counterpart: Some(song_version()),
        counterpart_offset_ms: Some(-2_000),
    };
    session
        .play_target(
            PlaybackTarget {
                version: &to_video.selected,
                position_seconds: None,
            },
            |_| Some(AuthorizedWav::Local(&song.0)),
        )
        .unwrap();
    assert!(session.pause());
    session.seek(Duration::from_millis(84_250)).unwrap();
    let before = session.playback_snapshot();
    let history = session.recent_history();

    assert!(matches!(
        session.switch_version(&to_video, |_| None),
        Err(LocalPlaybackError::SourceUnavailable)
    ));
    assert!(matches!(
        session.switch_version(&to_video, |_| Some(AuthorizedWav::Local(&short))),
        Err(LocalPlaybackError::PositionOutsideSource)
    ));
    assert_eq!(session.playback_snapshot(), before);
    assert_eq!(session.recent_history(), history);

    session
        .switch_version(&to_video, |id| {
            assert_eq!(id, "demoTrack02");
            Some(AuthorizedWav::Local(&video.0))
        })
        .unwrap();
    assert_eq!(session.current(), Some(video.0.as_path()));
    assert_eq!(session.current_video_id(), Some("demoTrack02"));
    assert_eq!(session.position(), Some(Duration::from_millis(86_250)));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));

    assert!(session.play().unwrap());
    session
        .switch_version(&to_song, |id| {
            assert_eq!(id, "demoTrack01");
            Some(AuthorizedWav::Local(&song.0))
        })
        .unwrap();
    assert_eq!(session.current(), Some(song.0.as_path()));
    assert_eq!(session.current_video_id(), Some("demoTrack01"));
    assert_eq!(session.position(), Some(Duration::from_millis(84_250)));
    assert_eq!(session.state(), PlaybackState::Playing);
    let playing = session.playback_snapshot();
    assert!(matches!(
        session.switch_version(&to_video, |_| Some(AuthorizedWav::Local(&short))),
        Err(LocalPlaybackError::PositionOutsideSource)
    ));
    assert_eq!(session.playback_snapshot(), playing);
    assert!(samples.by_ref().take(64).any(|sample| sample.abs() > 0.1));
    assert_eq!(
        session
            .pending_tracks()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        queue_ids
    );
    assert_eq!(
        queue_events.try_recv(),
        Err(tokio::sync::broadcast::error::TryRecvError::Empty)
    );
    assert_eq!(session.recent_history(), history);
    assert!(!session.previous().unwrap());
}

#[test]
fn validates_the_active_version_and_alignment_before_requesting_the_source() {
    fn unexpected_resolve(_: &str) -> Option<AuthorizedWav<'static>> {
        panic!("validation must precede source resolution");
    }

    let (mixer, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let mut versions = TrackVersions {
        selected: TrackVersion {
            track: catalog_track(1),
            kind: TrackVersionKind::Audio,
        },
        counterpart: None,
        counterpart_offset_ms: None,
    };
    assert!(matches!(
        session.switch_version(&versions, unexpected_resolve),
        Err(LocalPlaybackError::NoActiveTrack)
    ));

    let song = fixture("tone.wav");
    session
        .play_target(
            PlaybackTarget {
                version: &versions.selected,
                position_seconds: None,
            },
            |_| Some(AuthorizedWav::Local(&song)),
        )
        .unwrap();
    let before = session.playback_snapshot();
    assert!(matches!(
        session.switch_version(&versions, unexpected_resolve),
        Err(LocalPlaybackError::VersionCounterpartUnavailable)
    ));
    versions.counterpart = Some(TrackVersion {
        track: catalog_track(2),
        kind: TrackVersionKind::OfficialVideo,
    });
    assert!(matches!(
        session.switch_version(&versions, unexpected_resolve),
        Err(LocalPlaybackError::VersionAlignmentUnavailable)
    ));
    versions.selected.track = catalog_track(3);
    versions.counterpart_offset_ms = Some(0);
    assert!(matches!(
        session.switch_version(&versions, unexpected_resolve),
        Err(LocalPlaybackError::VersionSourceMismatch)
    ));
    assert_eq!(session.playback_snapshot(), before);
}

fn versions_with_one_second_intro() -> TrackVersions {
    TrackVersions {
        selected: TrackVersion {
            track: catalog_track(1),
            kind: TrackVersionKind::Audio,
        },
        counterpart: Some(TrackVersion {
            track: catalog_track(2),
            kind: TrackVersionKind::OfficialVideo,
        }),
        counterpart_offset_ms: Some(1_000),
    }
}

#[tokio::test]
async fn prepared_version_uses_the_playhead_when_switching() {
    let versions = versions_with_one_second_intro();
    let song = fixture("tone.wav");
    let (mixer, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    session.enqueue(&song);
    let queue_ids = session
        .pending_tracks()
        .map(|entry| entry.id)
        .collect::<Vec<_>>();
    session
        .play_target(
            PlaybackTarget {
                version: &versions.selected,
                position_seconds: None,
            },
            |_| Some(AuthorizedWav::Local(&song)),
        )
        .unwrap();
    let request = session.request_version_switch(&versions).unwrap();
    let prepared = request
        .resolve(async |id| {
            assert_eq!(id, "demoTrack02");
            assert!(session.pause());
            session.seek(Duration::from_millis(20)).unwrap();
            RemoteWav::from_bytes(
                include_bytes!("../tests/fixtures/tone-after-one-second.wav").to_vec(),
            )
            .await
        })
        .await
        .unwrap();
    session.seek(Duration::from_millis(45)).unwrap();

    session.switch_prepared_version(&prepared).unwrap();
    assert_eq!(session.current_video_id(), Some("demoTrack02"));
    assert_eq!(session.position(), Some(Duration::from_millis(1_045)));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(
        session
            .pending_tracks()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        queue_ids
    );
    assert!(samples.by_ref().take(32).all(|sample| sample == 0.0));
    assert!(session.play().unwrap());
    assert!(samples.by_ref().take(64).any(|sample| sample.abs() > 0.1));
}

#[tokio::test]
async fn prepared_version_rejects_a_new_selection_of_the_same_catalog_id() {
    let versions = versions_with_one_second_intro();
    let song = fixture("tone.wav");
    let (mixer, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let play_song = |session: &mut PlaybackSession| {
        session
            .play_target(
                PlaybackTarget {
                    version: &versions.selected,
                    position_seconds: None,
                },
                |_| Some(AuthorizedWav::Local(&song)),
            )
            .unwrap();
    };
    play_song(&mut session);
    let prepared = session
        .request_version_switch(&versions)
        .unwrap()
        .resolve(async |_| {
            RemoteWav::from_bytes(
                include_bytes!("../tests/fixtures/tone-after-one-second.wav").to_vec(),
            )
            .await
        })
        .await
        .unwrap();
    play_song(&mut session);
    let before = session.playback_snapshot();

    assert!(matches!(
        session.switch_prepared_version(&prepared),
        Err(LocalPlaybackError::VersionSwitchStale)
    ));
    assert_eq!(session.playback_snapshot(), before);
}

#[tokio::test]
async fn prepared_version_rejects_revocation_during_source_resolution() {
    let versions = versions_with_one_second_intro();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    let mut authorizations = SessionManager::default();
    authorizations.activate("first", expiry).unwrap();
    let song = AuthorizedPreparedPlayback::resolve(
        versions
            .resolve_playback(TrackVersionKind::Audio, None)
            .unwrap(),
        authorizations.lease().unwrap(),
        |_, _| RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec()),
    )
    .await
    .unwrap();
    let (mixer, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    session.play_authorized(&song, &authorizations).unwrap();
    let before = session.playback_snapshot();

    let result = session
        .request_version_switch(&versions)
        .unwrap()
        .resolve(async |_| {
            let wav = RemoteWav::from_bytes(
                include_bytes!("../tests/fixtures/tone-after-one-second.wav").to_vec(),
            )
            .await?;
            authorizations.activate("second", expiry).unwrap();
            Ok::<_, RemoteWavError>(wav)
        })
        .await;
    assert!(matches!(
        result,
        Err(AuthorizedPlaybackError::Session(SessionError::Revoked))
    ));
    assert_eq!(session.playback_snapshot(), before);
}

#[tokio::test]
async fn switching_versions_preserves_the_active_authorization() {
    let panel = include_bytes!("../tests/fixtures/track-versions.json");
    let mut to_video = crate::parser::parse_track_versions(panel, "BtprzsSbQZ0").unwrap();
    to_video.counterpart_offset_ms = Some(0);
    let mut to_song = crate::parser::parse_track_versions(panel, "Ob9dl7Sy2Cg").unwrap();
    to_song.counterpart_offset_ms = Some(0);

    let mut authorizations = SessionManager::default();
    let expiry = SystemTime::now() + Duration::from_secs(600);
    authorizations.activate("first", expiry).unwrap();
    let prepared = AuthorizedPreparedPlayback::resolve(
        to_video
            .resolve_playback(TrackVersionKind::Audio, None)
            .unwrap(),
        authorizations.lease().unwrap(),
        |_, _| RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec()),
    )
    .await
    .unwrap();
    let (mixer, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    session.play_authorized(&prepared, &authorizations).unwrap();

    let video = fixture("tone.wav");
    session
        .switch_version(&to_video, |_| Some(AuthorizedWav::Local(&video)))
        .unwrap();
    assert_eq!(session.current_video_id(), Some("Ob9dl7Sy2Cg"));
    let before = session.playback_snapshot();
    authorizations.activate("second", expiry).unwrap();
    assert!(matches!(
        session.switch_version(&to_song, |_| panic!(
            "a revoked lease must prevent source resolution"
        )),
        Err(LocalPlaybackError::Session(SessionError::Revoked))
    ));
    assert_eq!(session.playback_snapshot(), before);
    assert!(session.recent_history().is_empty());
}

struct TemporarySwitchWav(std::path::PathBuf);

impl TemporarySwitchWav {
    fn new(intro_seconds: u32) -> Self {
        use std::io::{Seek, SeekFrom, Write};

        const SAMPLE_RATE: u32 = 8_000;
        let path = std::env::temp_dir().join(format!(
            "paint-core-switch-{:016x}.wav",
            rand::random::<u64>()
        ));
        let mut file = std::fs::File::create_new(&path).unwrap();
        let temporary = Self(path);
        let data_bytes = (85 + intro_seconds) * SAMPLE_RATE * 2;
        file.write_all(b"RIFF").unwrap();
        file.write_all(&(36 + data_bytes).to_le_bytes()).unwrap();
        file.write_all(b"WAVEfmt \x10\0\0\0\x01\0\x01\0").unwrap();
        file.write_all(&SAMPLE_RATE.to_le_bytes()).unwrap();
        file.write_all(&(SAMPLE_RATE * 2).to_le_bytes()).unwrap();
        file.write_all(b"\x02\0\x10\0data").unwrap();
        file.write_all(&data_bytes.to_le_bytes()).unwrap();
        let cue_bytes = ((84 + intro_seconds) * SAMPLE_RATE + SAMPLE_RATE / 4) * 2;
        file.set_len(u64::from(44 + data_bytes)).unwrap();
        file.seek(SeekFrom::Start(u64::from(44 + cue_bytes)))
            .unwrap();
        let cue = [0x00, 0x30, 0x00, 0xd0].repeat(100);
        file.write_all(&cue).unwrap();
        temporary
    }
}

impl Drop for TemporarySwitchWav {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[test]
fn volume_scales_the_output_and_survives_track_changes() {
    let (mixer, mut samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let tone = fixture("tone.wav");
    session.enqueue(&tone);
    session.enqueue(&tone);
    assert_eq!(session.volume(), 1.0);
    session.set_volume(0.5).unwrap();
    for invalid in [-0.1, 1.1, f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
        assert!(matches!(
            session.set_volume(invalid),
            Err(LocalPlaybackError::InvalidVolume)
        ));
    }
    assert_eq!(session.volume(), 0.5);
    assert!(session.play().unwrap());
    let half_peak = samples.by_ref().take(64).map(f32::abs).fold(0.0, f32::max);
    assert!((0.17..0.20).contains(&half_peak));

    session.set_volume(0.0).unwrap();
    samples.by_ref().take(64).for_each(drop);
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));
    assert_eq!(session.state(), PlaybackState::Playing);
    session.seek(Duration::ZERO).unwrap();
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));

    assert!(session.skip().unwrap());
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));
    session.set_volume(1.0).unwrap();
    samples.by_ref().take(64).for_each(drop);
    let full_peak = samples.by_ref().take(64).map(f32::abs).fold(0.0, f32::max);
    assert!((0.34..0.38).contains(&full_peak));
}

#[test]
fn plays_local_wave_samples_and_advances_the_queue() {
    let (mixer, mut samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let tone = fixture("tone.wav");
    session.enqueue(&tone);
    session.enqueue(&tone);
    assert_eq!(session.state(), PlaybackState::Idle);
    assert!(session.play().unwrap());
    assert_eq!(session.state(), PlaybackState::Playing);
    assert_eq!(session.current(), Some(tone.as_path()));
    assert_eq!(session.duration(), Some(Duration::from_millis(100)));
    assert!(samples.by_ref().take(16).any(|sample| sample.abs() > 0.1));
    samples.by_ref().take(64).for_each(drop);
    assert!(
        session
            .position()
            .is_some_and(|position| !position.is_zero())
    );

    assert!(session.pause());
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(
        samples
            .by_ref()
            .take(64)
            .last()
            .is_some_and(|sample| sample == 0.0)
    );
    assert!(session.play().unwrap());
    assert!(samples.by_ref().take(128).any(|sample| sample.abs() > 0.1));
    samples.by_ref().take(1_000).for_each(drop);
    assert_eq!(session.state(), PlaybackState::Ended);
    assert_eq!(session.position(), session.duration());

    assert!(session.update().unwrap());
    assert_eq!(session.state(), PlaybackState::Playing);
    assert!(samples.by_ref().take(64).any(|sample| sample.abs() > 0.1));
    assert!(!session.skip().unwrap());
    assert_eq!(session.state(), PlaybackState::Stopped);
    assert!(session.current().is_none());
}

#[test]
fn a_failed_queue_entry_leaves_the_current_track_intact() {
    let (mixer, _samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let tone = fixture("tone.wav");
    session.enqueue(&tone);
    session.enqueue(fixture("initial.json"));
    session.enqueue(&tone);

    assert!(session.play().unwrap());
    assert!(session.pause());
    assert!(session.skip().is_err());
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(session.current(), Some(tone.as_path()));
    assert!(session.skip().unwrap());
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(session.play().unwrap());
    assert_eq!(session.state(), PlaybackState::Playing);
    session.stop();
    assert_eq!(session.state(), PlaybackState::Stopped);
}

#[test]
fn a_device_failure_is_visible_and_blocks_further_playback() {
    let (mixer, _samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let fault = Arc::new(OnceLock::new());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::clone(&fault));
    let tone = fixture("tone.wav");
    session.enqueue(&tone);
    session.enqueue(fixture("initial.json"));
    assert!(session.play().unwrap());

    record_output_error(&fault, StreamError::BufferUnderrun);
    assert_eq!(session.state(), PlaybackState::Playing);
    assert!(!session.update().unwrap());

    record_output_error(&fault, StreamError::DeviceNotAvailable);
    record_output_error(&fault, StreamError::StreamInvalidated);
    assert_eq!(session.state(), PlaybackState::Faulted);
    assert_eq!(session.current(), Some(tone.as_path()));
    assert!(matches!(
        session.update(),
        Err(LocalPlaybackError::OutputStream(
            StreamError::DeviceNotAvailable
        ))
    ));
    assert!(matches!(
        session.play(),
        Err(LocalPlaybackError::OutputStream(_))
    ));
    assert!(matches!(
        session.skip(),
        Err(LocalPlaybackError::OutputStream(_))
    ));
    assert!(!session.pause());
    session.stop();
    assert!(session.current().is_none());
    assert_eq!(session.state(), PlaybackState::Faulted);
}

#[test]
fn repeats_the_current_track_and_manual_skip_still_advances() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let second = fixture("tone-after-one-second.wav");
    let version = TrackVersion {
        track: catalog_track(1),
        kind: TrackVersionKind::Audio,
    };
    let target = PlaybackTarget {
        version: &version,
        position_seconds: None,
    };

    assert_eq!(session.repeat_mode(), RepeatMode::Off);
    session.set_repeat_mode(RepeatMode::Track);
    assert!(!session.update().unwrap());
    session.enqueue(&second);
    session
        .play_target(target, |_| Some(AuthorizedWav::Local(&first)))
        .unwrap();
    let history = session.recent_history();

    samples.by_ref().take(1_000).for_each(drop);
    assert_eq!(session.state(), PlaybackState::Ended);
    assert!(session.update().unwrap());
    assert_eq!(session.position(), Some(Duration::ZERO));
    assert_eq!(session.current(), Some(first.as_path()));
    assert_eq!(
        session.current_video_id(),
        Some(version.track.video_id.as_str())
    );
    assert_eq!(session.recent_history(), history);
    assert!(samples.by_ref().take(96).any(|sample| sample.abs() > 0.1));

    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(second.as_path()));
    session.set_repeat_mode(RepeatMode::Off);
    samples.by_ref().take(10_000).for_each(drop);
    assert_eq!(session.state(), PlaybackState::Ended);
    assert!(!session.update().unwrap());
}

#[tokio::test]
async fn repeat_advances_instead_of_reopening_audio_from_a_revoked_session() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut player = PlaybackSession::with_mixer(output, Arc::default());
    let mut sessions = SessionManager::default();
    sessions
        .activate("account", SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let version = TrackVersion {
        track: catalog_track(1),
        kind: TrackVersionKind::Audio,
    };
    let target = PlaybackTarget {
        version: &version,
        position_seconds: None,
    };
    let prepared =
        AuthorizedPreparedPlayback::resolve(target, sessions.lease().unwrap(), |_, _| {
            RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec())
        })
        .await
        .unwrap();

    player.set_repeat_mode(RepeatMode::Track);
    player.play_authorized(&prepared, &sessions).unwrap();
    player.seek(Duration::from_millis(10)).unwrap();
    let next = fixture("tone-after-one-second.wav");
    player.enqueue(&next);
    samples.by_ref().take(1_000).for_each(drop);
    assert_eq!(player.state(), PlaybackState::Ended);
    assert!(player.play().unwrap());
    assert_eq!(
        player.current_video_id(),
        Some(version.track.video_id.as_str())
    );
    sessions.sign_out();
    samples.by_ref().take(1_000).for_each(drop);
    assert!(player.update().unwrap());
    assert_eq!(player.current(), Some(next.as_path()));
}

#[test]
fn repeats_the_queue_in_order_and_skips_failed_entries() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let second = fixture("tone-after-one-second.wav");
    session.set_repeat_mode(RepeatMode::Queue);
    session.enqueue(&first);
    session.enqueue(fixture("initial.json"));
    session.enqueue(&second);
    let first_id = session.pending_tracks().next().unwrap().id;
    assert!(session.play().unwrap());
    samples.by_ref().take(1_000).for_each(drop);
    assert_eq!(session.state(), PlaybackState::Ended);
    assert!(session.update().is_err());
    assert_eq!(session.current(), Some(first.as_path()));

    assert!(session.update().unwrap());
    assert_eq!(session.current(), Some(second.as_path()));
    assert_eq!(session.pending_tracks().next().unwrap().id, first_id);
    assert!(session.pause());
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(first.as_path()));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(session.position(), Some(Duration::ZERO));

    session.set_repeat_mode(RepeatMode::Off);
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(second.as_path()));
    assert!(session.play().unwrap());
    samples.by_ref().take(10_000).for_each(drop);
    assert!(!session.update().unwrap());

    session.set_repeat_mode(RepeatMode::Queue);
    assert!(session.update().unwrap());
    assert_eq!(session.current(), Some(second.as_path()));
    session.stop();
    assert!(!session.play().unwrap());

    let version = TrackVersion {
        track: catalog_track(1),
        kind: TrackVersionKind::Audio,
    };
    let target = PlaybackTarget {
        version: &version,
        position_seconds: None,
    };
    session
        .play_target(target, |_| Some(AuthorizedWav::Local(&first)))
        .unwrap();
    session.enqueue(&second);
    assert!(session.skip().unwrap());
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(second.as_path()));
}

#[tokio::test]
async fn queue_rotation_does_not_admit_more_remote_audio_at_capacity() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let short = RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec())
        .await
        .unwrap();
    let long = RemoteWav::from_bytes(
        include_bytes!("../tests/fixtures/tone-after-one-second.wav").to_vec(),
    )
    .await
    .unwrap();
    let local = fixture("tone.wav");
    session.enqueue_remote(&short).unwrap();
    assert!(session.play().unwrap());
    session.enqueue(&local);
    session.enqueue_remote(&long).unwrap();
    session.enqueue_remote(&long).unwrap();
    session.set_repeat_mode(RepeatMode::Queue);
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(local.as_path()));
    assert!(matches!(
        session.enqueue_remote(&short),
        Err(LocalPlaybackError::RemoteQueueFull)
    ));

    session.set_repeat_mode(RepeatMode::Off);
    for _ in 0..2 {
        assert!(session.skip().unwrap());
        assert_eq!(session.current_source(), Some(PlaybackSource::Remote));
        assert!(session.duration().unwrap() > Duration::from_secs(1));
    }
    assert!(session.skip().unwrap());
    assert_eq!(session.current_source(), Some(PlaybackSource::Remote));
    assert!(session.duration().unwrap() < Duration::from_secs(1));
    assert!(!session.skip().unwrap());
}

#[tokio::test]
async fn disabling_shuffle_keeps_the_order_of_pending_tracks() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let second = fixture("tone-after-one-second.wav");
    let remote = RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec())
        .await
        .unwrap();
    assert!(!session.shuffle_enabled());
    session.enqueue(&first);
    session.enqueue(&second);
    assert!(session.play().unwrap());
    session.enqueue_remote(&remote).unwrap();
    session.enqueue(&first);

    session.set_shuffle(true);
    assert!(session.shuffle_enabled());
    assert_eq!(session.current(), Some(first.as_path()));
    assert!(session.skip().unwrap());
    let selected = session.current().map(Path::to_owned);
    session.set_shuffle(false);
    for expected in [Some(second), None, Some(first)]
        .into_iter()
        .filter(|track| track != &selected)
    {
        assert!(session.skip().unwrap());
        assert_eq!(session.current(), expected.as_deref());
    }
    assert!(!session.skip().unwrap());
}

#[tokio::test]
async fn shuffle_with_queue_repeat_uses_each_pending_track_before_recycling() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let second = fixture("tone-after-one-second.wav");
    let remote = RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec())
        .await
        .unwrap();
    session.enqueue(&first);
    session.enqueue(&second);
    session.enqueue_remote(&remote).unwrap();
    session.set_repeat_mode(RepeatMode::Queue);
    session.set_shuffle(true);
    assert!(session.play().unwrap());
    let mut seen = std::collections::HashSet::new();
    assert!(seen.insert(session.current().map(Path::to_owned)));
    for _ in 0..2 {
        assert!(session.skip().unwrap());
        assert!(seen.insert(session.current().map(Path::to_owned)));
    }
    assert_eq!(
        seen,
        [Some(first), Some(second), None].into_iter().collect()
    );
    let last = session.current().map(Path::to_owned);
    assert!(session.skip().unwrap());
    assert_ne!(session.current(), last.as_deref());
}

#[test]
fn sleep_timer_stops_a_paused_track_without_advancing_the_queue() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let next = fixture("tone-after-one-second.wav");
    session.enqueue(&first);
    session.enqueue(&next);
    session.set_repeat_mode(RepeatMode::Track);
    assert!(session.play().unwrap());
    session.set_sleep_timer(Duration::from_secs(60)).unwrap();
    assert!(session.pause());
    assert!(session.sleep_timer_remaining().unwrap() <= Duration::from_secs(60));
    let now = Instant::now();
    assert!(!session.update_at(now + Duration::from_secs(30)).unwrap());
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(!session.update_at(now + Duration::from_secs(61)).unwrap());
    assert_eq!(session.state(), PlaybackState::Stopped);
    assert_eq!(session.sleep_timer_remaining(), None);
    assert!(session.play().unwrap());
    assert_eq!(session.current(), Some(next.as_path()));

    session.set_sleep_timer(Duration::from_secs(60)).unwrap();
    samples.by_ref().take(10_000).for_each(drop);
    assert_eq!(session.state(), PlaybackState::Ended);
    assert!(
        !session
            .update_at(Instant::now() + Duration::from_secs(61))
            .unwrap()
    );
    assert_eq!(session.state(), PlaybackState::Stopped);
}

#[test]
fn sleep_timer_can_be_replaced_cancelled_or_applied_immediately() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    session.enqueue(fixture("tone.wav"));
    assert!(session.play().unwrap());
    assert!(!session.cancel_sleep_timer());
    session.set_sleep_timer(Duration::from_secs(120)).unwrap();
    assert!(matches!(
        session.set_sleep_timer(Duration::MAX),
        Err(LocalPlaybackError::InvalidSleepDuration)
    ));
    assert!(session.sleep_timer_remaining().is_some());
    session.set_sleep_timer(Duration::from_secs(15)).unwrap();
    assert!(session.sleep_timer_remaining().unwrap() <= Duration::from_secs(15));
    assert!(session.cancel_sleep_timer());
    assert!(
        !session
            .update_at(Instant::now() + Duration::from_secs(121))
            .unwrap()
    );
    assert_eq!(session.state(), PlaybackState::Playing);

    session.set_sleep_timer(Duration::ZERO).unwrap();
    assert_eq!(session.state(), PlaybackState::Stopped);
    assert_eq!(session.sleep_timer_remaining(), None);
    session.set_sleep_timer(Duration::from_secs(15)).unwrap();
    session.stop();
    assert_eq!(session.sleep_timer_remaining(), None);
}

#[test]
fn playback_speed_changes_audio_rate_and_keeps_position_in_source_time() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    session.enqueue(fixture("tone-after-one-second.wav"));
    assert_eq!(session.playback_speed(), 1.0);
    session.set_playback_speed(2.0).unwrap();
    assert!(session.play().unwrap());
    assert!(samples.by_ref().take(3_800).all(|sample| sample == 0.0));
    let position = session.position().unwrap();
    assert!((Duration::from_millis(920)..Duration::from_millis(980)).contains(&position));
    assert!(session.duration().unwrap() > Duration::from_secs(1));
    assert!(samples.by_ref().take(450).any(|sample| sample.abs() > 0.1));
    let position = session.position().unwrap();

    for invalid in [0.49, 2.01, f32::NAN, f32::INFINITY] {
        assert!(matches!(
            session.set_playback_speed(invalid),
            Err(LocalPlaybackError::InvalidPlaybackSpeed)
        ));
    }
    assert_eq!(session.playback_speed(), 2.0);
    assert_eq!(session.position(), Some(position));

    assert!(session.pause());
    session.set_playback_speed(0.5).unwrap();
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(session.position(), Some(position));
    session.seek(Duration::from_millis(950)).unwrap();
    assert_eq!(session.position(), Some(Duration::from_millis(950)));
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));
    assert!(session.play().unwrap());
    assert!(samples.by_ref().take(720).all(|sample| sample == 0.0));
    assert!(samples.by_ref().take(220).any(|sample| sample.abs() > 0.1));
}

#[test]
fn pitch_preserving_speed_keeps_the_tones_frequency_at_twice_the_tempo() {
    let channels = NonZeroU16::MIN;
    let rate = NonZeroU32::new(8_000).unwrap();
    let (original, mut plain_samples) = mixer(channels, rate);
    let (stretched, mut adjusted_samples) = mixer(channels, rate);
    let mut plain = PlaybackSession::with_mixer(original, Arc::default());
    let mut adjusted = PlaybackSession::with_mixer(stretched, Arc::default());
    let path = fixture("tone.wav");
    plain.enqueue(&path);
    adjusted.enqueue(&path);
    assert!(!adjusted.preserves_pitch());
    adjusted.set_preserve_pitch(true).unwrap();
    adjusted.set_playback_speed(2.0).unwrap();
    assert!(plain.play().unwrap());
    assert!(adjusted.play().unwrap());

    let crossings = |audio: Vec<f32>| {
        audio
            .windows(2)
            .filter(|pair| pair[0] <= 0.0 && pair[1] > 0.0)
            .count()
    };
    let base = crossings(plain_samples.by_ref().skip(40).take(280).collect());
    let at_double_speed = crossings(adjusted_samples.by_ref().skip(40).take(280).collect());
    assert!(base > 10);
    assert!(base.abs_diff(at_double_speed) <= 1);
    assert_eq!(adjusted.duration(), plain.duration());
    assert!(adjusted.position().unwrap() > plain.position().unwrap());

    adjusted_samples.by_ref().take(160).for_each(drop);
    plain_samples.by_ref().take(160).for_each(drop);
    assert_eq!(adjusted.state(), PlaybackState::Ended);
    assert_eq!(plain.state(), PlaybackState::Playing);
    adjusted.seek(Duration::from_millis(95)).unwrap();
    assert_eq!(adjusted.position(), Some(Duration::from_millis(95)));
    assert_eq!(adjusted.state(), PlaybackState::Paused);
    adjusted.set_preserve_pitch(false).unwrap();
    assert_eq!(adjusted.position(), Some(Duration::from_millis(95)));
    assert_eq!(adjusted.state(), PlaybackState::Paused);
    assert_eq!(adjusted.playback_speed(), 2.0);
}

#[test]
fn normalization_raises_a_quiet_track_and_preserves_manual_gain_and_source_time() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    session.enqueue(fixture("tone-after-one-second.wav"));
    assert!(!session.normalization_enabled());
    assert!(session.play().unwrap());
    assert_eq!(session.track_loudness_lufs(), None);
    session.seek(Duration::from_secs(1)).unwrap();
    let dry_peak = samples.by_ref().take(128).map(f32::abs).fold(0.0, f32::max);
    assert!(dry_peak > 0.1);

    let position = session.position();
    session.set_normalization(true).unwrap();
    assert!(session.normalization_enabled());
    assert_eq!(session.position(), position);
    let loudness = session.track_loudness_lufs().unwrap();
    assert!(loudness < -14.0);
    samples.by_ref().take(64).for_each(drop);
    let normalized_peak = samples.by_ref().take(128).map(f32::abs).fold(0.0, f32::max);
    assert!(normalized_peak > dry_peak * 1.1);
    assert!(normalized_peak <= 0.9);

    session.set_volume(0.5).unwrap();
    session.seek(Duration::from_secs(1)).unwrap();
    assert_eq!(session.track_loudness_lufs(), Some(loudness));
    let quiet_peak = samples.by_ref().take(128).map(f32::abs).fold(0.0, f32::max);
    assert!((quiet_peak - normalized_peak * 0.5).abs() < 0.02);
    session.set_normalization(false).unwrap();
    samples.by_ref().take(64).for_each(drop);
    let dry_half_peak = samples.by_ref().take(128).map(f32::abs).fold(0.0, f32::max);
    assert!((dry_half_peak - dry_peak * 0.5).abs() < 0.02);
}

#[test]
fn equalizer_updates_keep_the_current_track_position_and_controls() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let track = fixture("tone-after-one-second.wav");
    session.enqueue(&track);
    assert!(session.play().unwrap());
    session.seek(Duration::from_secs(1)).unwrap();
    assert!(session.pause());
    let settings = EqualizerSettings {
        bass_db: 3.0,
        mid_db: -6.0,
        treble_db: 0.0,
    };
    assert_eq!(session.equalizer(), EqualizerSettings::default());
    session.set_equalizer(settings).unwrap();
    assert_eq!(session.equalizer(), settings);
    let invalid = EqualizerSettings {
        bass_db: f32::NAN,
        ..settings
    };
    assert!(matches!(
        session.set_equalizer(invalid),
        Err(LocalPlaybackError::InvalidEqualizerGain)
    ));
    assert_eq!(session.equalizer(), settings);
    assert_eq!(session.position(), Some(Duration::from_secs(1)));
    assert_eq!(session.current(), Some(track.as_path()));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));
    assert!(session.play().unwrap());
    assert!(samples.take(96).any(|sample| sample.abs() > 0.1));
}

#[test]
fn prefetch_reuses_the_decoded_queue_entry_and_keeps_the_active_track() {
    let rate = NonZeroU32::new(8_000).unwrap();
    let (output, mut samples) = mixer(NonZeroU16::MIN, rate);
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let queued = fixture("prefetched-synthetic.wav");
    session.enqueue(&first);
    assert!(session.play().unwrap());
    session.enqueue(&queued);

    let expected = queued.clone();
    assert!(
        session
            .prefetch_next_with(move |path| {
                assert_eq!(path, expected);
                Ok(rodio::buffer::SamplesBuffer::new(
                    NonZeroU16::MIN,
                    rate,
                    vec![0.25; 800],
                ))
            })
            .unwrap()
    );
    assert!(!session.prefetch_next().unwrap());
    assert_eq!(session.current(), Some(first.as_path()));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(queued.as_path()));
    assert!(samples.by_ref().take(64).any(|sample| sample == 0.25));
    assert!(!session.prefetch_next().unwrap());
}

#[test]
fn prefetch_uses_normal_loading_after_failure_and_skips_shuffle() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let queued = fixture("tone.wav");
    session.enqueue(&queued);
    session.set_shuffle(true);
    assert!(!session.prefetch_next().unwrap());
    session.set_shuffle(false);
    assert!(
        session
            .prefetch_next_with(|_| Err(LocalPlaybackError::SourceUnavailable))
            .unwrap()
    );
    assert!(session.play().unwrap());
    assert_eq!(session.current(), Some(queued.as_path()));
    session.enqueue(&queued);
    assert!(session.prefetch_next().unwrap());
    assert!(session.skip().unwrap());
}

#[test]
fn auto_prefetch_prepares_the_next_track_during_a_playback_update() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let next = fixture("tone-after-one-second.wav");
    session.enqueue(&first);
    session.enqueue(&next);
    assert!(!session.auto_prefetch_enabled());
    assert!(session.play().unwrap());

    session.set_auto_prefetch(true);
    assert!(session.auto_prefetch_enabled());
    assert!(!session.update().unwrap());
    assert!(!session.prefetch_next().unwrap());
    assert_eq!(session.current(), Some(first.as_path()));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(next.as_path()));

    session.enqueue(&first);
    session.set_repeat_mode(RepeatMode::Track);
    assert!(!session.update().unwrap());
    assert!(session.prefetch_next().unwrap());
}

#[test]
fn playback_subscription_tracks_commands_and_reports_audio_progress() {
    use tokio::sync::broadcast::error::TryRecvError;

    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let mut events = session.subscribe_playback();
    assert_eq!(session.playback_snapshot().state, PlaybackState::Idle);
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

    let first = fixture("tone-after-one-second.wav");
    session.enqueue(&first);
    assert!(session.play().unwrap());
    let playing = events.try_recv().unwrap();
    assert_eq!(playing.state, PlaybackState::Playing);
    assert_eq!(playing.local_path.as_deref(), Some(first.as_path()));
    assert_eq!(playing.position, Some(Duration::ZERO));

    samples.by_ref().take(512).for_each(drop);
    assert!(!session.update().unwrap());
    let progress = events.try_recv().unwrap();
    assert!(progress.position > playing.position);
    assert_eq!(progress.duration, playing.duration);
    assert!(session.pause());
    assert_eq!(events.try_recv().unwrap().state, PlaybackState::Paused);
    assert!(!session.update().unwrap());
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));

    session.seek(Duration::from_secs(1)).unwrap();
    assert_eq!(
        events.try_recv().unwrap().position,
        Some(Duration::from_secs(1))
    );
    session.stop();
    let stopped = events.try_recv().unwrap();
    assert_eq!(stopped.state, PlaybackState::Stopped);
    assert_eq!(stopped.local_path, None);
}

#[test]
fn playback_subscription_reports_completion_before_advancing_and_reports_output_faults() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let fault = Arc::new(OnceLock::new());
    let mut session = PlaybackSession::with_mixer(output, fault.clone());
    let first = fixture("tone.wav");
    let next = fixture("tone-after-one-second.wav");
    session.enqueue(&first);
    session.enqueue(&next);
    assert!(session.play().unwrap());
    let mut events = session.subscribe_playback();

    samples.by_ref().take(1_000).for_each(drop);
    assert!(session.update().unwrap());
    let ended = events.try_recv().unwrap();
    assert_eq!(ended.state, PlaybackState::Ended);
    assert_eq!(ended.local_path.as_deref(), Some(first.as_path()));
    let advanced = events.try_recv().unwrap();
    assert_eq!(advanced.state, PlaybackState::Playing);
    assert_eq!(advanced.local_path.as_deref(), Some(next.as_path()));

    record_output_error(&fault, StreamError::DeviceNotAvailable);
    assert!(session.update().is_err());
    assert_eq!(events.try_recv().unwrap().state, PlaybackState::Faulted);
}

#[test]
fn playback_preferences_round_trip_and_apply_without_removing_the_current_track() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone-after-one-second.wav");
    let next = fixture("tone.wav");
    session.enqueue(&first);
    session.enqueue(&next);
    assert!(session.play().unwrap());
    session.seek(Duration::from_millis(500)).unwrap();
    assert!(session.pause());
    assert_eq!(session.preferences(), PlaybackPreferences::default());
    let preferences = PlaybackPreferences {
        volume: 0.4,
        speed: 1.25,
        preserve_pitch: true,
        normalize_loudness: true,
        equalizer: EqualizerSettings {
            bass_db: 3.0,
            mid_db: -2.0,
            treble_db: 1.0,
        },
        repeat_mode: RepeatMode::Queue,
        shuffle: true,
        auto_prefetch: true,
    };
    let json = serde_json::to_vec(&preferences).unwrap();
    session
        .apply_preferences(serde_json::from_slice(&json).unwrap())
        .unwrap();
    assert_eq!(session.preferences(), preferences);
    assert_eq!(session.current(), Some(first.as_path()));
    assert_eq!(session.position(), Some(Duration::from_millis(500)));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(session.track_loudness_lufs().is_some());
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(next.as_path()));
}

#[test]
fn invalid_playback_preferences_leave_the_session_unchanged_and_omitted_fields_default() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let fault = Arc::new(OnceLock::new());
    let mut session = PlaybackSession::with_mixer(output, fault.clone());
    assert!(matches!(
        session.apply_preferences(PlaybackPreferences {
            volume: 0.25,
            equalizer: EqualizerSettings {
                treble_db: 20.0,
                ..EqualizerSettings::default()
            },
            ..PlaybackPreferences::default()
        }),
        Err(LocalPlaybackError::InvalidEqualizerGain)
    ));
    assert_eq!(session.preferences(), PlaybackPreferences::default());

    session
        .apply_preferences(
            serde_json::from_str(r#"{"volume":0.5,"equalizer":{"bass_db":4.0}}"#).unwrap(),
        )
        .unwrap();
    assert_eq!(session.volume(), 0.5);
    assert_eq!(session.playback_speed(), 1.0);
    assert_eq!(session.equalizer().bass_db, 4.0);
    assert_eq!(session.equalizer().mid_db, 0.0);
    assert_eq!(session.repeat_mode(), RepeatMode::Off);

    session.enqueue(fixture("tone.wav"));
    assert!(session.play().unwrap());
    let saved = session.preferences();
    record_output_error(&fault, StreamError::DeviceNotAvailable);
    assert!(matches!(
        session.apply_preferences(PlaybackPreferences {
            speed: 1.5,
            repeat_mode: RepeatMode::Queue,
            ..saved
        }),
        Err(LocalPlaybackError::OutputStream(
            StreamError::DeviceNotAvailable
        ))
    ));
    assert_eq!(session.preferences(), saved);
}

#[test]
fn previous_replays_the_last_track_and_skip_resumes_the_displaced_track() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let first = fixture("tone.wav");
    let second = fixture("tone-after-one-second.wav");
    session.enqueue(&first);
    session.enqueue(&second);
    session.enqueue(&first);
    assert!(!session.previous().unwrap());
    assert!(session.play().unwrap());
    assert!(session.skip().unwrap());
    session.seek(Duration::from_millis(500)).unwrap();
    assert!(session.pause());

    assert!(session.previous().unwrap());
    assert_eq!(session.current(), Some(first.as_path()));
    assert_eq!(session.position(), Some(Duration::ZERO));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(!session.previous().unwrap());
    assert!(!session.prefetch_next().unwrap());

    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(second.as_path()));
    assert_eq!(session.position(), Some(Duration::from_millis(500)));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(first.as_path()));
    assert!(!session.skip().unwrap());
    assert!(!session.previous().unwrap());
}

#[tokio::test]
async fn previous_does_not_replay_audio_from_a_revoked_account() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let mut account = SessionManager::default();
    account
        .activate("account", SystemTime::now() + Duration::from_secs(60))
        .unwrap();
    let first = TrackVersion {
        track: catalog_track(1),
        kind: TrackVersionKind::Audio,
    };
    let target = PlaybackTarget {
        version: &first,
        position_seconds: None,
    };
    let prepared = AuthorizedPreparedPlayback::resolve(target, account.lease().unwrap(), |_, _| {
        RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec())
    })
    .await
    .unwrap();
    session.play_authorized(&prepared, &account).unwrap();
    let next = fixture("tone-after-one-second.wav");
    session.enqueue(&next);
    assert!(session.skip().unwrap());
    account.sign_out();

    assert!(matches!(
        session.previous(),
        Err(LocalPlaybackError::Session(SessionError::Revoked))
    ));
    assert_eq!(session.current(), Some(next.as_path()));
    assert_eq!(session.state(), PlaybackState::Playing);
}

#[test]
fn revisiting_a_catalog_track_moves_it_to_the_top_of_history() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let path = fixture("tone.wav");
    for number in [1, 2] {
        let version = TrackVersion {
            track: catalog_track(number),
            kind: TrackVersionKind::Audio,
        };
        let target = PlaybackTarget {
            version: &version,
            position_seconds: None,
        };
        session
            .play_target(target, |_| Some(AuthorizedWav::Local(&path)))
            .unwrap();
    }
    assert!(session.previous().unwrap());
    let history = session.recent_history();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].track.video_id, "demoTrack01");
    assert_eq!(history[1].track.video_id, "demoTrack02");
}

#[test]
fn removing_one_queue_occurrence_preserves_the_other_duplicate_and_the_active_track() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let active = fixture("tone-after-one-second.wav");
    let repeated = fixture("tone.wav");
    session.enqueue(&active);
    assert!(session.play().unwrap());
    session.enqueue(&repeated);
    session.enqueue(&repeated);
    let entries: Vec<_> = session.pending_tracks().collect();
    let first = entries[0].id;
    let second = entries[1].id;
    assert_ne!(first, second);
    assert!(
        entries
            .iter()
            .all(|entry| entry.source == PlaybackSource::Local(&repeated))
    );
    assert!(session.remove_queued(first));
    assert!(!session.remove_queued(first));
    assert_eq!(session.pending_tracks().next().unwrap().id, second);
    assert_eq!(session.current(), Some(active.as_path()));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(repeated.as_path()));
    assert!(!session.skip().unwrap());
}

#[test]
fn removing_a_preloaded_entry_does_not_play_it_or_start_a_second_prefetch() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let kept = fixture("tone.wav");
    session.enqueue(fixture("pending-synthetic.wav"));
    session.enqueue(&kept);
    let (finish, permission) = std::sync::mpsc::channel();
    assert!(
        session
            .prefetch_next_with(move |_| {
                let _ = permission.recv();
                Err(LocalPlaybackError::SourceUnavailable)
            })
            .unwrap()
    );
    let removed = session.pending_tracks().next().unwrap().id;
    assert!(session.remove_queued(removed));
    assert!(!session.prefetch_next().unwrap());
    assert!(session.play().unwrap());
    assert_eq!(session.current(), Some(kept.as_path()));
    finish.send(()).unwrap();
}

#[tokio::test]
async fn removing_a_remote_entry_frees_capacity_and_keeps_other_ids() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let wav = RemoteWav::from_bytes(include_bytes!("../tests/fixtures/tone.wav").to_vec())
        .await
        .unwrap();
    session.enqueue_remote(&wav).unwrap();
    session.enqueue_remote(&wav).unwrap();
    let ids: Vec<_> = session.pending_tracks().map(|entry| entry.id).collect();
    assert!(session.remove_queued(ids[1]));
    session.enqueue_remote(&wav).unwrap();
    assert_eq!(session.pending_tracks().next().unwrap().id, ids[0]);
    assert!(matches!(
        session.enqueue_remote(&wav),
        Err(LocalPlaybackError::RemoteQueueFull)
    ));
}

#[test]
fn moving_queued_entries_preserves_their_ids_and_handles_stale_targets() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let short = fixture("tone.wav");
    let long = fixture("tone-after-one-second.wav");
    session.enqueue(&short);
    session.enqueue(&long);
    session.enqueue(&short);
    session.enqueue(fixture("stale-queue-target.wav"));
    let ids: Vec<_> = session.pending_tracks().map(|entry| entry.id).collect();
    assert!(session.remove_queued(ids[3]));
    assert!(!session.move_queued_before(ids[2], Some(ids[3])));
    assert!(session.move_queued_before(ids[2], Some(ids[0])));
    assert!(session.move_queued_before(ids[0], None));
    assert!(session.move_queued_before(ids[1], Some(ids[1])));
    assert_eq!(
        session
            .pending_tracks()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [ids[2], ids[1], ids[0]]
    );
    assert!(session.play().unwrap());
    assert!(!session.move_queued_before(ids[2], None));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(long.as_path()));
}

#[test]
fn moving_the_prefetched_head_defers_more_background_work() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    session.enqueue(fixture("pending-synthetic.wav"));
    let next = fixture("tone.wav");
    session.enqueue(&next);
    let first_id = session.pending_tracks().next().unwrap().id;
    let (finish, permission) = std::sync::mpsc::channel();
    assert!(
        session
            .prefetch_next_with(move |_| {
                let _ = permission.recv();
                Err(LocalPlaybackError::SourceUnavailable)
            })
            .unwrap()
    );
    assert!(session.move_queued_before(first_id, None));
    assert!(!session.prefetch_next().unwrap());
    assert!(session.play().unwrap());
    assert_eq!(session.current(), Some(next.as_path()));
    assert_eq!(session.pending_tracks().next().unwrap().id, first_id);
    finish.send(()).unwrap();
}

#[test]
fn play_queued_selects_the_requested_occurrence_and_resumes_from_pause() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let short = fixture("tone.wav");
    let long = fixture("tone-after-one-second.wav");
    session.enqueue(&long);
    session.enqueue(&short);
    session.enqueue(&long);
    session.enqueue(&short);
    let ids: Vec<_> = session.pending_tracks().map(|entry| entry.id).collect();
    assert!(session.play().unwrap());
    assert!(session.pause());
    let mut events = session.subscribe_playback();
    assert!(session.play_queued(ids[3]).unwrap());
    assert_eq!(session.state(), PlaybackState::Playing);
    assert_eq!(session.current(), Some(short.as_path()));
    assert_eq!(session.current_queue_entry_id(), Some(ids[3]));
    assert_eq!(events.try_recv().unwrap().queue_entry_id, Some(ids[3]));
    assert_eq!(
        session
            .pending_tracks()
            .map(|entry| entry.id)
            .collect::<Vec<_>>(),
        [ids[1], ids[2]]
    );
    assert!(!session.play_queued(ids[3]).unwrap());
    assert!(session.skip().unwrap());
    assert_eq!(session.current_queue_entry_id(), Some(ids[1]));
}

#[test]
fn play_queued_handles_a_failed_selection_and_preserves_queue_repeat() {
    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let short = fixture("tone.wav");
    let long = fixture("tone-after-one-second.wav");
    session.set_repeat_mode(RepeatMode::Queue);
    session.enqueue(&short);
    session.enqueue(fixture("initial.json"));
    session.enqueue(&long);
    let ids: Vec<_> = session.pending_tracks().map(|entry| entry.id).collect();
    assert!(session.play().unwrap());
    assert!(session.play_queued(ids[1]).is_err());
    assert_eq!(session.current_queue_entry_id(), Some(ids[0]));
    assert!(!session.play_queued(ids[1]).unwrap());

    assert!(session.play_queued(ids[2]).unwrap());
    assert_eq!(session.current_queue_entry_id(), Some(ids[2]));
    assert_eq!(session.pending_tracks().next().unwrap().id, ids[0]);
}

#[test]
fn queue_subscription_reports_edits_and_does_not_emit_for_no_ops() {
    use tokio::sync::broadcast::error::TryRecvError;

    let (output, _samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    let mut events = session.subscribe_queue();
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    session.enqueue(fixture("tone.wav"));
    session.enqueue(fixture("tone-after-one-second.wav"));
    let ids: Vec<_> = session.pending_tracks().map(|entry| entry.id).collect();
    assert_eq!(events.try_recv(), Ok(QueueChange::Added(ids[0])));
    assert_eq!(events.try_recv(), Ok(QueueChange::Added(ids[1])));

    assert!(session.move_queued_before(ids[1], Some(ids[0])));
    assert_eq!(
        events.try_recv(),
        Ok(QueueChange::Moved {
            id: ids[1],
            before: Some(ids[0])
        })
    );
    assert!(session.move_queued_before(ids[1], Some(ids[0])));
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
    assert!(session.remove_queued(ids[0]));
    assert_eq!(events.try_recv(), Ok(QueueChange::Removed(ids[0])));
    assert!(!session.remove_queued(ids[0]));
    assert_eq!(events.try_recv(), Err(TryRecvError::Empty));
}

#[test]
fn queue_subscription_reports_failed_loads_and_rotation() {
    let (output, mut samples) = mixer(NonZeroU16::MIN, NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(output, Arc::default());
    session.enqueue(fixture("tone.wav"));
    session.enqueue(fixture("initial.json"));
    session.enqueue(fixture("tone-after-one-second.wav"));
    session.set_repeat_mode(RepeatMode::Queue);
    let ids: Vec<_> = session.pending_tracks().map(|entry| entry.id).collect();
    let mut events = session.subscribe_queue();

    assert!(session.play().unwrap());
    assert_eq!(events.try_recv(), Ok(QueueChange::Taken(ids[0])));
    samples.by_ref().take(1_000).for_each(drop);
    assert!(session.update().is_err());
    assert_eq!(events.try_recv(), Ok(QueueChange::Taken(ids[1])));
    assert!(session.update().unwrap());
    assert_eq!(events.try_recv(), Ok(QueueChange::Taken(ids[2])));
    assert_eq!(events.try_recv(), Ok(QueueChange::Added(ids[0])));
    assert_eq!(session.pending_tracks().next().unwrap().id, ids[0]);
}

#[test]
fn switching_a_healthy_output_preserves_pause_position_and_queue() {
    let rate = NonZeroU32::new(8_000).unwrap();
    let (original, mut old_samples) = mixer(NonZeroU16::MIN, rate);
    let mut session = PlaybackSession::with_mixer(original, Arc::default());
    let first = fixture("tone-after-one-second.wav");
    let next = fixture("tone.wav");
    session.enqueue(&first);
    session.enqueue(&next);
    assert!(session.play().unwrap());
    session.seek(Duration::from_secs(1)).unwrap();
    assert!(session.pause());

    assert!(matches!(
        session.select_output_device(Some("")),
        Err(LocalPlaybackError::OutputDeviceUnavailable)
    ));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(session.position(), Some(Duration::from_secs(1)));
    let failure = session.replace_output(|| {
        Err(LocalPlaybackError::OutputStream(
            StreamError::DeviceNotAvailable,
        ))
    });
    assert!(failure.is_err());
    assert_eq!(session.state(), PlaybackState::Paused);

    let (replacement, mut samples) = mixer(NonZeroU16::MIN, rate);
    session
        .replace_output(|| Ok(PlaybackOutput::with_mixer(replacement, Arc::default())))
        .unwrap();
    assert_eq!(session.current(), Some(first.as_path()));
    assert_eq!(session.position(), Some(Duration::from_secs(1)));
    assert_eq!(session.state(), PlaybackState::Paused);
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));
    assert!(session.play().unwrap());
    assert!(samples.by_ref().take(96).any(|sample| sample.abs() > 0.1));
    assert!(old_samples.by_ref().take(96).all(|sample| sample == 0.0));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(next.as_path()));
}

#[test]
fn recovering_the_output_preserves_the_catalog_track_position_and_queue() {
    let channels = NonZeroU16::MIN;
    let rate = NonZeroU32::new(8_000).unwrap();
    let (original, mut old_samples) = mixer(channels, rate);
    let fault = Arc::new(OnceLock::new());
    let mut session = PlaybackSession::with_mixer(original, fault.clone());
    let local = fixture("tone-after-one-second.wav");
    let queued = fixture("tone.wav");
    let version = TrackVersion {
        track: catalog_track(1),
        kind: TrackVersionKind::Audio,
    };
    let target = PlaybackTarget {
        version: &version,
        position_seconds: Some(1),
    };
    session.enqueue(&queued);
    session.set_volume(0.5).unwrap();
    session.set_playback_speed(2.0).unwrap();
    session
        .play_target(target, |_| Some(AuthorizedWav::Local(&local)))
        .unwrap();
    let history = session.recent_history();
    assert_eq!(history.len(), 1);
    assert!(session.pause());
    record_output_error(&fault, StreamError::DeviceNotAvailable);

    let failed = session.recover_output(|| {
        Err(LocalPlaybackError::OutputStream(
            StreamError::StreamInvalidated,
        ))
    });
    assert!(matches!(
        failed,
        Err(LocalPlaybackError::OutputStream(
            StreamError::StreamInvalidated
        ))
    ));
    assert_eq!(session.state(), PlaybackState::Faulted);
    assert_eq!(session.position(), Some(Duration::from_secs(1)));

    let (replacement, mut samples) = mixer(channels, rate);
    assert!(
        session
            .recover_output(|| Ok(PlaybackOutput::with_mixer(replacement, Arc::default())))
            .unwrap()
    );
    assert_eq!(session.state(), PlaybackState::Paused);
    assert_eq!(
        session.current_video_id(),
        Some(version.track.video_id.as_str())
    );
    assert_eq!(session.position(), Some(Duration::from_secs(1)));
    assert_eq!(session.volume(), 0.5);
    assert_eq!(session.playback_speed(), 2.0);
    assert_eq!(session.recent_history(), history);
    assert!(!session.recover_default_output().unwrap());
    assert!(samples.by_ref().take(64).all(|sample| sample == 0.0));
    assert!(session.play().unwrap());
    let peak = samples.by_ref().take(96).map(f32::abs).fold(0.0, f32::max);
    assert!((0.17..0.20).contains(&peak));
    assert!(old_samples.by_ref().take(64).all(|sample| sample == 0.0));
    assert!(session.skip().unwrap());
    assert_eq!(session.current(), Some(queued.as_path()));
}

#[test]
fn recovering_the_output_after_a_track_ends_preserves_queue_advancement() {
    let channels = NonZeroU16::MIN;
    let rate = NonZeroU32::new(8_000).unwrap();
    let (original, mut samples) = mixer(channels, rate);
    let fault = Arc::new(OnceLock::new());
    let mut session = PlaybackSession::with_mixer(original, fault.clone());
    let first = fixture("tone.wav");
    let second = fixture("tone-after-one-second.wav");
    session.enqueue(&first);
    session.enqueue(&second);
    assert!(session.play().unwrap());
    samples.by_ref().take(1_000).for_each(drop);
    assert_eq!(session.state(), PlaybackState::Ended);
    record_output_error(&fault, StreamError::StreamInvalidated);

    let (replacement, _samples) = mixer(channels, rate);
    assert!(
        session
            .recover_output(|| Ok(PlaybackOutput::with_mixer(replacement, Arc::default())))
            .unwrap()
    );
    assert_eq!(session.state(), PlaybackState::Ended);
    assert_eq!(session.current(), Some(first.as_path()));
    assert!(session.update().unwrap());
    assert_eq!(session.state(), PlaybackState::Playing);
    assert_eq!(session.current(), Some(second.as_path()));
}

#[tokio::test]
async fn remote_wav_plays_in_the_same_queue_as_a_local_file() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/tone.wav"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_bytes!("../tests/fixtures/tone.wav").to_vec(),
            "audio/wav",
        ))
        .expect(1)
        .mount(&server)
        .await;

    let remote = RemoteWav::fetch(&format!("{}/tone.wav", server.uri()))
        .await
        .unwrap();
    let (mixer, mut samples) = mixer(NonZeroU16::new(1).unwrap(), NonZeroU32::new(8_000).unwrap());
    let mut session = PlaybackSession::with_mixer(mixer, Arc::default());
    let tone = fixture("tone.wav");
    session.enqueue(&tone);
    session.enqueue_remote(&remote).unwrap();
    session.enqueue_remote(&remote).unwrap();
    assert!(matches!(
        session.enqueue_remote(&remote),
        Err(LocalPlaybackError::RemoteQueueFull)
    ));
    assert!(session.play().unwrap());
    assert_eq!(session.current_source(), Some(PlaybackSource::Local(&tone)));
    samples.by_ref().take(1_000).for_each(drop);
    assert!(session.update().unwrap());
    assert_eq!(session.current_source(), Some(PlaybackSource::Remote));
    session.enqueue_remote(&remote).unwrap();
    assert_eq!(session.duration(), Some(Duration::from_millis(100)));
    assert!(samples.by_ref().take(32).any(|sample| sample.abs() > 0.1));
}

#[tokio::test]
async fn remote_wav_rejects_redirects_and_invalid_audio() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/redirect"))
        .respond_with(ResponseTemplate::new(302).insert_header("Location", "/ignored"))
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/invalid"))
        .respond_with(ResponseTemplate::new(200).set_body_raw("not a WAV", "audio/wav"))
        .expect(1)
        .mount(&server)
        .await;

    assert!(matches!(
        RemoteWav::fetch(&format!("{}/redirect", server.uri())).await,
        Err(RemoteWavError::HttpStatus(302))
    ));
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    assert!(matches!(
        RemoteWav::fetch(&format!("{}/invalid", server.uri())).await,
        Err(RemoteWavError::InvalidWav)
    ));
    for url in [
        "http://example.com/tone.wav",
        "https://user:pass@example.com/tone.wav",
    ] {
        assert!(matches!(
            RemoteWav::fetch(url).await,
            Err(RemoteWavError::InvalidUrl)
        ));
    }
}
