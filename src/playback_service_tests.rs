use super::*;
use serde_json::{Value, json};
use tokio::{sync::Notify, task::LocalSet, time::timeout};
use wiremock::matchers::{body_partial_json, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, ResponseTemplate};

const FIRST: &str = "Kr4EQDVETuA";
const SECOND: &str = "lYBUbBu4W08";
const THIRD: &str = "BtprzsSbQZ0";
const FOURTH: &str = "Zi_XLOBDo_Y";
const WAV: &[u8] = include_bytes!("../tests/fixtures/tone-after-one-second.wav");
const DEADLINE: Duration = Duration::from_secs(3);

#[tokio::test]
async fn offline_player_uses_saved_media_and_rejects_network_operations() {
    LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!(
                "paint-player-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let store = Arc::new(
                crate::OfflineMediaStore::open(&dir, WAV.len().try_into().unwrap()).unwrap(),
            );
            store
                .save_bytes("rss-episode", WAV, Some("audio/wav"))
                .unwrap();
            let (output, mut samples) = output();
            let (service, channels, loader) = PlaybackService::configured(Some(store));
            tokio::task::spawn_local(Actor::new(output, loader, channels).run());
            let mut events = service.subscribe_events();
            assert!(matches!(
                service.play_by_id(FIRST).await,
                Err(PlaybackServiceError::OfflineUnavailable)
            ));
            let client = Arc::new(
                Client::new(crate::ClientConfig {
                    base_url: crate::MUSIC_ORIGIN.into(),
                    context: crate::ClientContext {
                        client_version: "1.test".into(),
                        language: "es".into(),
                        region: "PE".into(),
                        visitor_data: None,
                    },
                    timeout: DEADLINE,
                })
                .unwrap(),
            );
            assert!(matches!(
                service.set_autoplay(Some(client.clone())).await,
                Err(PlaybackServiceError::OfflineUnavailable)
            ));
            assert!(matches!(
                service.play_playlist(client, PLAYLIST_ID).await,
                Err(PlaybackServiceError::OfflineUnavailable)
            ));
            service.play_by_id("rss-episode").await.unwrap();
            wait_for_track_start(&mut samples, &mut events, "rss-episode").await;
            service.seek(Duration::from_millis(500)).await.unwrap();
            service.enqueue("rss-episode").await.unwrap();
            wait_for_track_start(&mut samples, &mut events, "rss-episode").await;
            service.stop().await.unwrap();
            std::fs::remove_dir_all(dir).unwrap();
        })
        .await;
}

#[tokio::test]
async fn pending_queue_round_trip_preserves_order_duplicates_and_metadata() {
    LocalSet::new()
        .run_until(async {
            let make_service = || {
                let (output, _) = output();
                let loader: FixtureLoader = Arc::new(|_| Box::pin(std::future::pending()));
                PlaybackService::from_test_output(output, loader)
            };
            let original = make_service();
            let track = fixture_track(FIRST);
            original.enqueue_track(track.clone()).await.unwrap();
            original.enqueue(FIRST).await.unwrap();
            original.enqueue(SECOND).await.unwrap();
            let serialized = serde_json::to_string(&original.export_pending_queue()).unwrap();
            let restored = serde_json::from_str::<PendingPlaybackQueue>(&serialized).unwrap();

            let service = make_service();
            let current = service.play_by_id(THIRD).await.unwrap();
            service.pause().await.unwrap();
            let removed = service.enqueue(FOURTH).await.unwrap();
            service.replace_pending_queue(restored).await.unwrap();

            let snapshot = service.snapshot();
            assert_eq!(snapshot.current, Some(current));
            assert_eq!(snapshot.state, PlaybackServiceState::Paused);
            assert_eq!(
                snapshot
                    .queue
                    .iter()
                    .map(|entry| entry.video_id.as_str())
                    .collect::<Vec<_>>(),
                [FIRST, FIRST, SECOND]
            );
            assert_eq!(snapshot.queue[0].track.as_deref(), Some(&track));
            assert!(snapshot.queue[1].track.is_none());
            assert_ne!(snapshot.queue[0].id, snapshot.queue[1].id);
            assert!(snapshot.queue.iter().all(|entry| entry.id != removed.id));
        })
        .await;
}

#[tokio::test]
async fn invalid_pending_queue_item_leaves_the_previous_queue_intact() {
    LocalSet::new()
        .run_until(async {
            let (output, _) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(std::future::pending()));
            let service = PlaybackService::from_test_output(output, loader);
            let existing = service.enqueue(FIRST).await.unwrap();
            let invalid = PendingPlaybackQueue {
                tracks: vec![
                    PendingPlaybackTrack::Id(SECOND.into()),
                    PendingPlaybackTrack::Catalog(fixture_track("bad")),
                ],
            };

            assert!(matches!(
                service.replace_pending_queue(invalid).await,
                Err(PlaybackServiceError::InvalidId)
            ));
            assert_eq!(service.snapshot().queue, [existing]);
        })
        .await;
}

#[tokio::test]
async fn replacing_pending_queue_preserves_saved_order_when_shuffle_is_enabled() {
    LocalSet::new()
        .run_until(async {
            let (output, _) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(std::future::pending()));
            let service = PlaybackService::from_test_output(output, loader);
            service.set_shuffle(true).await.unwrap();
            let ids: Vec<_> = (0..12).map(|index| format!("{index:011}")).collect();
            let queue = PendingPlaybackQueue {
                tracks: ids.iter().cloned().map(PendingPlaybackTrack::Id).collect(),
            };

            service.replace_pending_queue(queue).await.unwrap();
            let snapshot = service.snapshot();
            assert!(snapshot.shuffle);
            assert_eq!(
                snapshot
                    .queue
                    .iter()
                    .map(|entry| &entry.video_id)
                    .collect::<Vec<_>>(),
                ids.iter().collect::<Vec<_>>()
            );
        })
        .await;
}

#[tokio::test]
async fn volume_updates_the_snapshot_and_rejects_invalid_gain() {
    LocalSet::new()
        .run_until(async {
            let (output, _) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(std::future::pending()));
            let service = PlaybackService::from_test_output(output, loader);
            let mut updates = service.subscribe();

            assert_eq!(updates.borrow_and_update().volume(), 1.0);
            service.set_volume(0.25).await.unwrap();
            assert!(updates.has_changed().unwrap());
            assert_eq!(updates.borrow_and_update().volume(), 0.25);

            for invalid in [-0.5, 1.5, f32::NAN, f32::INFINITY] {
                assert!(service.set_volume(invalid).await.is_err());
                assert_eq!(service.snapshot().volume(), 0.25);
            }
        })
        .await;
}

#[tokio::test]
async fn failed_snapshot_keeps_the_position_for_resume() {
    let (output, _) = output();
    let (service, channels) = PlaybackService::channels();
    let loader: Loader = Arc::new(|_, _, _, _| Box::pin(std::future::pending()));
    let mut actor = Actor::new(output, loader, channels);
    let position = Duration::from_secs(97);
    let entry = PlaybackEntry::new(1, FIRST);
    actor.current = Some(Slot {
        entry: entry.clone(),
        at: position,
        phase: Phase::Loading(
            tokio::spawn(std::future::pending()),
            LoadingCancel::default(),
        ),
        automatic: false,
        revisiting: None,
        authorized: None,
    });

    actor.report_error(Some(entry), "stream incompleto".into());
    actor.current = None;
    actor.publish();

    let snapshot = service.snapshot();
    assert_eq!(snapshot.state, PlaybackServiceState::Failed);
    assert_eq!(snapshot.position, position);
}

fn output() -> (AacQueue, impl Iterator<Item = f32>) {
    let channels = rodio::ChannelCount::MIN;
    let rate = rodio::SampleRate::new(8_000).unwrap();
    let (mixer, samples) = rodio::mixer::mixer(channels, rate);
    (
        AacQueue::with_mixer_for_test(mixer, channels, rate),
        samples,
    )
}

async fn drive_until(samples: &mut impl Iterator<Item = f32>, ready: impl FnMut() -> bool) {
    drive_batches_until(samples, 64, ready).await;
}

async fn drive_batches_until(
    samples: &mut impl Iterator<Item = f32>,
    batch_size: usize,
    mut ready: impl FnMut() -> bool,
) {
    timeout(DEADLINE, async {
        while !ready() {
            samples.by_ref().take(batch_size).for_each(drop);
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    })
    .await
    .expect("playback did not reach the expected state");
}

async fn wait_for_snapshot(
    service: &PlaybackService,
    ready: impl Fn(&PlaybackServiceSnapshot) -> bool,
) {
    let mut updates = service.subscribe();
    timeout(DEADLINE, async {
        while !ready(&updates.borrow_and_update()) {
            updates.changed().await.unwrap();
        }
    })
    .await
    .expect("playback snapshot did not reach the expected state");
}

const PLAYLIST_ID: &str = "PLTestPlayback";

fn radio_tracks(ids: &[&str]) -> Vec<Track> {
    ids.iter().map(|id| fixture_track(id)).collect()
}

pub(super) fn fixture_track(id: &str) -> Track {
    Track {
        video_id: id.into(),
        title: format!("Pista {id}"),
        artists: Vec::new(),
        album_title: None,
        duration_seconds: None,
        thumbnails: Vec::new(),
        suggestion_details: None,
    }
}

#[tokio::test]
async fn played_snapshot_keeps_duplicate_entries_and_their_metadata_in_order() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let tracks = radio_tracks(&[FIRST, FIRST, SECOND]);
            let first = service.play_track(tracks[0].clone()).await.unwrap();
            let duplicate = service.enqueue_track(tracks[1].clone()).await.unwrap();
            let next = service.enqueue_track(tracks[2].clone()).await.unwrap();

            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            assert!(service.snapshot().played.is_empty());
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            wait_for_track_start(&mut samples, &mut events, SECOND).await;
            let snapshot = service.snapshot();
            assert_eq!(
                snapshot.played.as_slice(),
                [first.clone(), duplicate.clone()]
            );
            assert_ne!(first.id, duplicate.id);
            assert_eq!(snapshot.played[1].track.as_deref(), Some(&tracks[1]));

            service.pause().await.unwrap();
            service.previous_entry(next.id).await.unwrap();
            assert_eq!(
                service.snapshot().played.as_slice(),
                std::slice::from_ref(&first)
            );
            assert_eq!(service.snapshot().current.as_ref(), Some(&duplicate));
            service.skip_entry(duplicate.id).await.unwrap();
            assert_eq!(service.snapshot().played, snapshot.played);
            service.stop().await.unwrap();
            assert!(service.snapshot().played.is_empty());
        })
        .await;
}

#[tokio::test]
async fn played_snapshot_excludes_entries_skipped_before_audio_started() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let first = service.play_by_id(FIRST).await.unwrap();
            let unheard = service.enqueue(SECOND).await.unwrap();
            let next = service.enqueue(THIRD).await.unwrap();

            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            service.pause().await.unwrap();
            service.skip_entry(first.id).await.unwrap();
            service.skip_entry(unheard.id).await.unwrap();
            assert_eq!(
                service.snapshot().played.as_slice(),
                std::slice::from_ref(&first)
            );
            service.previous_entry(next.id).await.unwrap();
            assert_eq!(service.snapshot().current.as_ref(), Some(&unheard));
            assert_eq!(
                service.snapshot().played.as_slice(),
                std::slice::from_ref(&first)
            );
        })
        .await;
}

#[tokio::test]
async fn previous_and_next_revisit_the_same_mix_occurrences() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let requests = Arc::new(AtomicU64::new(0));
            let radio: RadioLoader = {
                let requests = requests.clone();
                Arc::new(move |request| {
                    requests.fetch_add(1, Ordering::Relaxed);
                    Box::pin(async move {
                        assert!(matches!(request, RadioRequest::First { seed, mix: None } if seed == FIRST));
                        Ok(RadioBatch {
                            tracks: radio_tracks(&[FIRST, THIRD, FOURTH]),
                            chips: Vec::new(),
                            continuation: None,
                        })
                    })
                })
            };
            service
                .send(Action::SetAutoplay(Some(radio)))
                .await
                .unwrap();
            let first = service.play_by_id(FIRST).await.unwrap();
            let manual = service.enqueue(SECOND).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                first
            );
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                manual
            );
            let third = wait_for_track_start(&mut samples, &mut events, THIRD).await;
            let fourth = wait_for_track_start(&mut samples, &mut events, FOURTH).await;

            assert!(service.snapshot().can_go_previous);
            assert!(matches!(
                service.previous_entry(third.id).await,
                Err(PlaybackServiceError::StaleEntry)
            ));
            service.previous_entry(fourth.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, THIRD).await,
                third
            );
            service.previous_entry(third.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                manual
            );
            assert_eq!(service.snapshot().up_next, [third.clone(), fourth.clone()]);

            service.skip_entry(manual.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, THIRD).await,
                third
            );
            service.skip_entry(third.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FOURTH).await,
                fourth
            );
            assert_eq!(requests.load(Ordering::Relaxed), 1);
        })
        .await;
}

#[tokio::test]
async fn previous_after_the_mix_ends_does_not_request_a_new_seed() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let requests = Arc::new(AtomicU64::new(0));
            let radio: RadioLoader = {
                let requests = requests.clone();
                Arc::new(move |_| {
                    requests.fetch_add(1, Ordering::Relaxed);
                    Box::pin(async {
                        Ok(RadioBatch {
                            tracks: radio_tracks(&[SECOND]),
                            chips: Vec::new(),
                            continuation: None,
                        })
                    })
                })
            };
            service
                .send(Action::SetAutoplay(Some(radio)))
                .await
                .unwrap();
            service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            let second = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            drive_batches_until(&mut samples, 512, || {
                service.snapshot().state == PlaybackServiceState::Idle
            })
            .await;
            assert!(service.snapshot().can_go_previous);
            service.previous().await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                second
            );
            assert_eq!(requests.load(Ordering::Relaxed), 1);
        })
        .await;
}

#[tokio::test]
async fn previous_respects_the_position_of_existing_and_new_play_next_commands() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let first = service.play_by_id(FIRST).await.unwrap();
            let second = service.enqueue(SECOND).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            wait_for_track_start(&mut samples, &mut events, SECOND).await;
            let third = service.play_next(THIRD).await.unwrap();
            service.previous_entry(second.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                first
            );
            assert_eq!(service.snapshot().up_next, [second.clone(), third.clone()]);
            let fourth = service.play_next(FOURTH).await.unwrap();
            assert_eq!(
                service.snapshot().up_next,
                [fourth.clone(), second.clone(), third.clone()]
            );
            let ordinary = service.enqueue("5Jw0qBEXG9c").await.unwrap();
            service
                .move_queued(ordinary.id, Some(fourth.id))
                .await
                .unwrap();
            assert_eq!(service.snapshot().up_next[0], second);
            service.remove_queued(ordinary.id).await.unwrap();
            assert_eq!(service.snapshot().up_next[0], fourth);
            service.skip_entry(first.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FOURTH).await,
                fourth
            );
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                second
            );
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, THIRD).await,
                third
            );
        })
        .await;
}

#[tokio::test]
async fn previous_across_repeat_cycles_preserves_the_repeating_order() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            service.set_repeat_mode(RepeatMode::Queue).await.unwrap();
            let first = service.play_by_id(FIRST).await.unwrap();
            let second = service.enqueue(SECOND).await.unwrap();
            for expected in [&first, &second, &first] {
                assert_eq!(
                    &wait_for_track_start(&mut samples, &mut events, &expected.video_id).await,
                    expected
                );
            }
            service.previous_entry(first.id).await.unwrap();
            for expected in [&second, &first, &second, &first, &second] {
                assert_eq!(
                    &wait_for_track_start(&mut samples, &mut events, &expected.video_id).await,
                    expected
                );
            }
        })
        .await;
}

#[tokio::test]
async fn autoplay_runs_after_a_late_manual_enqueue_and_omits_duplicate_songs() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let radio: RadioLoader = Arc::new(|request| {
                Box::pin(async move {
                    assert!(
                        matches!(request, RadioRequest::First { seed, mix: None } if seed == FIRST)
                    );
                    Ok(RadioBatch {
                        tracks: radio_tracks(&[FIRST, SECOND, SECOND, THIRD]),
                        chips: Vec::new(),
                        continuation: None,
                    })
                })
            });
            service
                .send(Action::SetAutoplay(Some(radio)))
                .await
                .unwrap();

            let first = service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            wait_for_snapshot(&service, |snapshot| snapshot.autoplay_queue.len() == 2).await;
            let manual = service.enqueue(SECOND).await.unwrap();
            assert_eq!(service.snapshot().current, Some(first));
            assert_eq!(service.snapshot().queue, std::slice::from_ref(&manual));
            assert_eq!(service.snapshot().autoplay_queue[0].video_id, THIRD);

            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                manual
            );
            let automatic = wait_for_track_start(&mut samples, &mut events, THIRD).await;
            assert_eq!(automatic.track.as_ref().unwrap().video_id, THIRD);
            assert_eq!(service.snapshot().current, Some(automatic));
            assert!(service.snapshot().autoplay_queue.is_empty());
        })
        .await;
}

#[tokio::test]
async fn disabling_autoplay_discards_a_pending_mix_without_interrupting_playback() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let requested = Arc::new(Notify::new());
            let release = Arc::new(Notify::new());
            let radio: RadioLoader = {
                let requested = requested.clone();
                let release = release.clone();
                Arc::new(move |_| {
                    let requested = requested.clone();
                    let release = release.clone();
                    Box::pin(async move {
                        requested.notify_one();
                        release.notified().await;
                        Ok(RadioBatch {
                            tracks: radio_tracks(&[SECOND]),
                            chips: Vec::new(),
                            continuation: None,
                        })
                    })
                })
            };
            service
                .send(Action::SetAutoplay(Some(radio)))
                .await
                .unwrap();
            let first = service.play_by_id(FIRST).await.unwrap();
            timeout(DEADLINE, requested.notified()).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            service.set_autoplay(None).await.unwrap();
            release.notify_one();

            let snapshot = service.snapshot();
            assert_eq!(snapshot.current, Some(first));
            assert!(!snapshot.autoplay);
            assert!(snapshot.autoplay_queue.is_empty());
            drive_until(&mut samples, || {
                service.snapshot().state == PlaybackServiceState::Idle
            })
            .await;
            assert!(service.snapshot().autoplay_queue.is_empty());
        })
        .await;
}

#[tokio::test]
async fn a_manual_track_preempts_a_recommendation_that_has_not_started() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|id| {
                Box::pin(async move {
                    if id == SECOND {
                        std::future::pending::<()>().await;
                    }
                    Ok(WAV.to_vec())
                })
            });
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let radio: RadioLoader = Arc::new(|_| {
                Box::pin(async {
                    Ok(RadioBatch {
                        tracks: radio_tracks(&[SECOND]),
                        chips: Vec::new(),
                        continuation: None,
                    })
                })
            });
            service
                .send(Action::SetAutoplay(Some(radio)))
                .await
                .unwrap();
            service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            drive_batches_until(&mut samples, 512, || {
                let state = service.snapshot();
                state
                    .current
                    .as_ref()
                    .is_some_and(|entry| entry.video_id == SECOND)
                    && state.state == PlaybackServiceState::Loading
            })
            .await;

            let manual = service.enqueue(THIRD).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, THIRD).await,
                manual
            );
            assert_eq!(service.snapshot().autoplay_queue[0].video_id, SECOND);
        })
        .await;
}

#[tokio::test]
async fn an_autoplay_failure_preserves_the_manual_queue() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let radio: RadioLoader =
                Arc::new(|_| Box::pin(async { Err("mix unavailable".into()) }));
            service
                .send(Action::SetAutoplay(Some(radio)))
                .await
                .unwrap();
            let manual = service.enqueue(SECOND).await.unwrap();
            let first = service.play_by_id(FIRST).await.unwrap();
            timeout(DEADLINE, async {
                loop {
                    if let PlaybackServiceEvent::AutoplayFailed { seed_video_id, .. } =
                        events.recv().await.unwrap()
                    {
                        assert_eq!(seed_video_id, FIRST);
                        break;
                    }
                }
            })
            .await
            .unwrap();
            assert_eq!(service.snapshot().current, Some(first));
            assert_eq!(service.snapshot().queue, std::slice::from_ref(&manual));
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                manual
            );
        })
        .await;
}

#[tokio::test]
async fn autoplay_controls_preserve_the_explicit_repeat_of_a_recommendation() {
    let (output, _) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader = Arc::new(|_, _, _, _| Box::pin(std::future::pending()));
    let mut actor = Actor::new(output, loader, channels);
    let repeated = PlaybackEntry::new(1, FIRST);
    let manual = PlaybackEntry::new(2, SECOND);
    actor.current = Some(Slot {
        entry: repeated.clone(),
        at: Duration::ZERO,
        phase: Phase::Loading(
            tokio::spawn(std::future::pending()),
            LoadingCancel::default(),
        ),
        automatic: true,
        revisiting: None,
        authorized: None,
    });
    actor.repeat_mode = RepeatMode::Track;
    actor.running = true;

    actor.apply(Action::Enqueue(manual.clone())).unwrap();
    actor.apply(Action::SetAutoplay(None)).unwrap();
    actor.start_jobs();
    assert_eq!(actor.current.as_ref().unwrap().entry, repeated);
    assert_eq!(actor.pending.entries().collect::<Vec<_>>(), [&manual]);
    actor.reset();
}

#[tokio::test]
async fn autoplay_loads_more_from_innertube_when_the_queue_runs_low() {
    const FIFTH: &str = "5Jw0qBEXG9c";
    fn row(id: &str) -> Value {
        json!({"playlistPanelVideoRenderer": {
            "videoId": id,
            "title": {"runs": [{"text": format!("Pista {id}")}]},
            "lengthText": {"runs": [{"text": "3:00"}]}
        }})
    }

    LocalSet::new()
        .run_until(async {
            let server = MockServer::start().await;
            let body = json!({
                "videoId": FIRST,
                "playlistId": format!("RDAMVM{FIRST}"),
                "isAudioOnly": true,
                "tunerSettingValue": "AUTOMIX_SETTING_NORMAL"
            });
            let panel = json!({
                "contents": [row(FIRST), row(SECOND), row(THIRD), row(FOURTH)],
                "continuations": [{"nextRadioContinuationData": {"continuation": "mix-more"}}]
            });
            let initial = json!({
                "contents": {"singleColumnMusicWatchNextResultsRenderer": {
                    "tabbedRenderer": {"watchNextTabbedResultsRenderer": {"tabs": [
                        {"tabRenderer": {"content": {"musicQueueRenderer": {
                            "content": {"playlistPanelRenderer": panel}
                        }}}}
                    ]}}
                }}
            });
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/next"))
                .and(query_param_is_missing("continuation"))
                .and(body_partial_json(body.clone()))
                .respond_with(ResponseTemplate::new(200).set_body_json(initial))
                .expect(1)
                .mount(&server)
                .await;
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/next"))
                .and(query_param("ctoken", "mix-more"))
                .and(query_param("continuation", "mix-more"))
                .and(body_partial_json(body))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "continuationContents": {"playlistPanelContinuation": {
                        "contents": [row(SECOND), row(FIFTH)]
                    }}
                })))
                .expect(1)
                .mount(&server)
                .await;

            let client = Arc::new(
                Client::new(crate::ClientConfig {
                    base_url: server.uri(),
                    context: crate::ClientContext {
                        client_version: "1.test".into(),
                        language: "es".into(),
                        region: "PE".into(),
                        visitor_data: None,
                    },
                    timeout: DEADLINE,
                })
                .unwrap(),
            );
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            service.set_autoplay(Some(client.clone())).await.unwrap();
            let first = service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            wait_for_snapshot(&service, |snapshot| snapshot.autoplay_queue.len() == 3).await;
            assert_eq!(client.diagnostics().operations.radio.http.completed, 1);

            let second = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            wait_for_snapshot(&service, |snapshot| {
                snapshot
                    .autoplay_queue
                    .iter()
                    .any(|entry| entry.video_id == FIFTH)
            })
            .await;
            let snapshot = service.snapshot();
            let ids: Vec<_> = snapshot
                .autoplay_queue
                .iter()
                .map(|entry| entry.video_id.as_str())
                .collect();
            assert_eq!(ids, [THIRD, FOURTH, FIFTH]);
            assert_eq!(
                snapshot.autoplay_queue[2]
                    .track
                    .as_ref()
                    .unwrap()
                    .duration_seconds,
                Some(180)
            );
            assert_eq!(client.diagnostics().operations.radio.http.completed, 2);
            service.previous_entry(second.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                first
            );
            service.skip_entry(first.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                second
            );
            assert_eq!(service.snapshot().up_next, snapshot.autoplay_queue);
            server.verify().await;
        })
        .await;
}

async fn playlist_client(
    server: &MockServer,
    first_page: &[&str],
    next_page: Option<&[&str]>,
) -> Arc<crate::Client> {
    playlist_client_with_delay(server, first_page, next_page, Duration::from_millis(200)).await
}

async fn playlist_client_with_delay(
    server: &MockServer,
    first_page: &[&str],
    next_page: Option<&[&str]>,
    delay: Duration,
) -> Arc<crate::Client> {
    fn rows(ids: &[&str]) -> Vec<Value> {
        ids.iter()
            .map(|id| {
                json!({"musicResponsiveListItemRenderer": {
                    "playlistItemData": {"videoId": id},
                    "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {
                        "text": {"simpleText": "Pista de prueba"}
                    }}]
                }})
            })
            .collect()
    }

    let continuation = next_page.map_or_else(
        || ResponseTemplate::new(503),
        |ids| {
            ResponseTemplate::new(200).set_body_json(json!({
                "continuationContents": {"musicPlaylistShelfContinuation": {"contents": rows(ids)}}
            }))
        },
    );
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"browseId": format!("VL{PLAYLIST_ID}")})))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "header": {"musicDetailHeaderRenderer": {"title": {"simpleText": "Playlist de prueba"}}},
            "contents": {"sectionListRenderer": {"contents": [{"musicPlaylistShelfRenderer": {
                "contents": rows(first_page),
                "continuations": [{"nextContinuationData": {"continuation": "playlist-next"}}]
            }}]}}
        })))
        .expect(1)
        .mount(server).await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .and(body_partial_json(json!({"continuation": "playlist-next"})))
        .respond_with(continuation.set_delay(delay))
        .expect(1)
        .mount(server)
        .await;

    Arc::new(
        crate::Client::new(crate::ClientConfig {
            base_url: server.uri(),
            context: crate::ClientContext {
                client_version: "1.test".into(),
                language: "es".into(),
                region: "PE".into(),
                visitor_data: None,
            },
            timeout: DEADLINE,
        })
        .unwrap(),
    )
}

async fn wait_for_track_start(
    samples: &mut impl Iterator<Item = f32>,
    events: &mut broadcast::Receiver<PlaybackServiceEvent>,
    expected: &str,
) -> PlaybackEntry {
    let mut entry = None;
    drive_batches_until(samples, 512, || {
        loop {
            match events.try_recv() {
                Ok(PlaybackServiceEvent::Started(started)) => {
                    assert_eq!(started.video_id, expected);
                    entry = Some(started);
                    break true;
                }
                Ok(PlaybackServiceEvent::Finished(_)) => {}
                Ok(event) => panic!("unexpected event: {event:?}"),
                Err(broadcast::error::TryRecvError::Empty) => break false,
                Err(error) => panic!("playback events unavailable: {error}"),
            }
        }
    })
    .await;
    entry.unwrap()
}

#[tokio::test]
async fn the_first_buffered_seek_moves_the_playhead_without_starting_a_decoder_job() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(WAV.to_vec()))
        .expect(1)
        .mount(&server)
        .await;
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let range = RangeSource::new(
        client,
        reqwest::Url::parse(&server.uri()).unwrap(),
        WAV.len(),
    );
    let (output, mut samples) = output();
    let format = output.stream_format();
    let reader = range.reader();
    let guard = reader.guard();
    let prepared = tokio::task::spawn_blocking(move || {
        PreparedStream::decode(reader, WAV.len(), Duration::ZERO, format)
    })
    .await
    .unwrap()
    .unwrap();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader = Arc::new(|_, _, _, _| {
        Box::pin(async { panic!("buffered seek must not load another source") })
    });
    let mut actor = Actor::new(output, loader, channels);
    let entry = seek_test_entry();
    actor.current = Some(
        actor
            .install(
                entry.clone(),
                Duration::ZERO,
                Loaded {
                    audio: Audio::Remote(range),
                    prepared: Prepared::Remote(prepared),
                    reader: Some(guard),
                    codec: Some(AudioCodec::Aac),
                    bitrate_bps: None,
                },
                false,
                None,
            )
            .unwrap(),
    );
    actor.running = true;
    samples.by_ref().take(640).for_each(drop);
    actor.advance();
    actor.publish();
    assert!(actor.channels.snapshots.borrow().position >= Duration::from_millis(80));

    let destination = Duration::from_millis(40);
    actor.apply(Action::Seek(entry.id, destination)).unwrap();
    actor.publish();
    assert!(actor.seek.is_none());
    assert_eq!(actor.channels.snapshots.borrow().position, destination);
    assert_eq!(
        actor.channels.snapshots.borrow().state,
        PlaybackServiceState::Playing
    );
    server.verify().await;
}

#[tokio::test]
async fn a_pending_seek_keeps_the_current_audio_playing() {
    let (output, mut samples) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader =
        Arc::new(|_, _, _, _| Box::pin(async { Ok((Audio::Local(WAV.into()), None, None)) }));
    let mut actor = Actor::new(output, loader, channels);
    let entry = seek_test_entry();
    let start = Duration::from_millis(1020);
    let target = Duration::from_millis(300);
    actor.current = Some(
        actor
            .install(entry.clone(), start, seek_fixture(start), false, None)
            .unwrap(),
    );
    actor.running = true;
    let _ = samples.by_ref().take(64).count();
    actor.advance();
    actor.publish();
    let before = actor.channels.snapshots.borrow().position;

    actor.seek = Some(Slot {
        entry: entry.clone(),
        at: target,
        phase: Phase::Loading(
            tokio::spawn(std::future::pending()),
            LoadingCancel::default(),
        ),
        automatic: false,
        revisiting: None,
        authorized: None,
    });
    actor.update_output_pause();
    let audible = samples.by_ref().take(256).any(|sample| sample != 0.0);
    actor.advance();
    actor.publish();

    let snapshot = actor.channels.snapshots.borrow();
    assert!(
        audible,
        "the current source was silenced while preparing the seek"
    );
    assert_eq!(snapshot.current.as_ref(), Some(&entry));
    assert_eq!(snapshot.state, PlaybackServiceState::Seeking);
    assert!(snapshot.position > before);
}

#[tokio::test]
async fn a_seek_ready_after_the_original_audio_ends_keeps_the_same_track() {
    let (output, mut samples) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader =
        Arc::new(|_, _, _, _| Box::pin(async { Ok((Audio::Local(WAV.into()), None, None)) }));
    let mut actor = Actor::new(output, loader, channels);
    let entry = seek_test_entry();
    let target = Duration::from_millis(300);
    actor.current = Some(
        actor
            .install(
                entry.clone(),
                Duration::ZERO,
                seek_fixture(Duration::ZERO),
                false,
                None,
            )
            .unwrap(),
    );
    actor.running = true;
    let following = PlaybackEntry::new(2, SECOND);
    actor.pending.push_back(following.clone());
    let reserved = actor.pending.reserve_next().unwrap();
    actor.staged = Some(
        actor
            .install(
                reserved,
                Duration::ZERO,
                seek_fixture(Duration::ZERO),
                false,
                None,
            )
            .unwrap(),
    );

    let decoder_permits = Arc::clone(&actor.decoder)
        .acquire_many_owned(2)
        .await
        .unwrap();
    actor.apply(Action::Seek(entry.id, target)).unwrap();
    actor.update_output_pause();
    samples.by_ref().take(9_000).for_each(drop);
    assert!(samples.by_ref().take(20_000).all(|sample| sample == 0.0));
    actor.advance();
    assert_eq!(actor.current.as_ref().map(|slot| &slot.entry), Some(&entry));
    assert!(actor.seek.is_some());
    assert!(
        !actor
            .events
            .iter()
            .any(|event| matches!(event, PlaybackServiceEvent::Finished(_)))
    );

    drop(decoder_permits);
    timeout(DEADLINE, async {
        while actor.seek.is_some() {
            actor.complete_seek().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    actor.publish();
    let snapshot = actor.channels.snapshots.borrow();
    assert_eq!(snapshot.current.as_ref(), Some(&entry));
    assert_eq!(snapshot.position, target);
    assert_eq!(snapshot.queue, [following]);
}

#[tokio::test]
async fn failed_seek_keeps_the_current_occurrence_even_after_the_old_audio_ends() {
    let (output, mut samples) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader = Arc::new(|_, _, _, _| Box::pin(std::future::pending()));
    let mut actor = Actor::new(output, loader, channels);
    let entry = seek_test_entry();
    let target = Duration::from_millis(700);
    let origin = Duration::from_millis(100);
    let next = PlaybackEntry::new(2, SECOND);
    actor.running = true;
    actor.pending.push_back(next.clone());
    actor.current = Some(
        actor
            .install(
                entry.clone(),
                Duration::ZERO,
                seek_fixture(Duration::ZERO),
                false,
                None,
            )
            .unwrap(),
    );
    actor.seek_origin = Some(origin);
    actor.seek = Some(Slot {
        entry: entry.clone(),
        at: target,
        phase: Phase::Loading(
            tokio::spawn(async { Err("se interrumpió el rango de audio".into()) }),
            LoadingCancel::default(),
        ),
        automatic: false,
        revisiting: None,
        authorized: None,
    });
    actor.update_output_pause();
    samples.by_ref().take(24_000).for_each(drop);
    actor.advance();
    timeout(DEADLINE, async {
        while actor.seek.is_some() {
            actor.complete_seek().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    actor.start_jobs();
    actor.publish();
    let snapshot = actor.channels.snapshots.borrow();
    assert_eq!(snapshot.current.as_ref(), Some(&entry));
    assert_eq!(snapshot.position, origin);
    assert_eq!(snapshot.queue, [next]);
    assert!(snapshot.played.is_empty());
    assert!(
        actor
            .current
            .as_ref()
            .is_some_and(|slot| matches!(slot.phase, Phase::Loading(_, _)))
    );
}

#[tokio::test]
async fn consecutive_seeks_apply_only_the_last_target() {
    let (output, _) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader =
        Arc::new(|_, _, _, _| Box::pin(async { Ok((Audio::Local(WAV.into()), None, None)) }));
    let mut actor = Actor::new(output, loader, channels);
    let entry = seek_test_entry();
    actor.current = Some(
        actor
            .install(
                entry.clone(),
                Duration::ZERO,
                seek_fixture(Duration::ZERO),
                false,
                None,
            )
            .unwrap(),
    );
    let old_job = tokio::spawn(std::future::pending());
    let previous = old_job.abort_handle();
    actor.seek = Some(Slot {
        entry: entry.clone(),
        at: Duration::from_millis(200),
        phase: Phase::Loading(old_job, LoadingCancel::default()),
        automatic: false,
        revisiting: None,
        authorized: None,
    });

    let target = Duration::from_millis(800);
    actor.apply(Action::Seek(entry.id, target)).unwrap();
    timeout(DEADLINE, async {
        while actor.seek.is_some() || !previous.is_finished() {
            actor.complete_seek().await;
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    actor.publish();

    let snapshot = actor.channels.snapshots.borrow();
    assert_eq!(snapshot.current.as_ref(), Some(&entry));
    assert_eq!(snapshot.position, target);
}

fn seek_test_entry() -> PlaybackEntry {
    PlaybackEntry::new(1, FIRST)
}

fn seek_fixture(at: Duration) -> Loaded {
    Loaded {
        audio: Audio::Local(WAV.into()),
        prepared: Prepared::Local(PreparedAac::decode(WAV.to_vec(), at, None).unwrap()),
        reader: None,
        codec: None,
        bitrate_bps: None,
    }
}

#[tokio::test]
async fn enabling_shuffle_before_the_first_sample_keeps_the_current_source() {
    let (output, mut samples) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader =
        Arc::new(|_, _, _, _| Box::pin(async { Ok((Audio::Local(WAV.into()), None, None)) }));
    let mut actor = Actor::new(output, loader, channels);
    let install = |actor: &Actor, entry| {
        actor
            .install(
                entry,
                Duration::ZERO,
                Loaded {
                    audio: Audio::Local(WAV.into()),
                    prepared: Prepared::Local(
                        PreparedAac::decode(WAV.to_vec(), Duration::ZERO, None).unwrap(),
                    ),
                    reader: None,
                    codec: None,
                    bitrate_bps: None,
                },
                false,
                None,
            )
            .unwrap()
    };
    let current = PlaybackEntry::new(1, FIRST);
    let next = PlaybackEntry::new(2, SECOND);
    actor.current = Some(install(&actor, current.clone()));
    actor.pending.push_back(next);
    let reserved = actor.pending.reserve_next().unwrap();
    actor.staged = Some(install(&actor, reserved));
    actor.running = true;

    actor.apply(Action::SetShuffle(true)).unwrap();
    samples.by_ref().take(64).for_each(drop);
    actor.advance();
    actor.publish();

    let snapshot = actor.channels.snapshots.borrow();
    assert_eq!(snapshot.current, Some(current));
    assert_eq!(snapshot.state, PlaybackServiceState::Playing);
}

#[tokio::test]
async fn shuffle_keeps_the_current_track_and_restores_the_remaining_queue_order() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let player = PlaybackService::from_test_output(output, loader);
            let mut events = player.subscribe_events();
            let first = player.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            let original = vec![
                player.enqueue(SECOND).await.unwrap(),
                player.enqueue(THIRD).await.unwrap(),
                player.enqueue(SECOND).await.unwrap(),
                player.enqueue(FOURTH).await.unwrap(),
            ];

            player.set_shuffle(true).await.unwrap();
            let shuffled = player.snapshot();
            assert!(shuffled.shuffle);
            assert!(!shuffled.shuffle_preparing);
            assert_eq!(shuffled.current.as_ref(), Some(&first));
            assert_eq!(shuffled.state, PlaybackServiceState::Playing);
            let mut occurrences = shuffled.queue.clone();
            occurrences.sort_by_key(|entry| entry.id);
            assert_eq!(occurrences, original);

            let chosen = &shuffled.queue[0];
            player.skip_entry(first.id).await.unwrap();
            let playing = wait_for_track_start(&mut samples, &mut events, &chosen.video_id).await;
            assert_eq!(&playing, chosen);
            player.set_shuffle(false).await.unwrap();
            let restored = player.snapshot();
            let remaining: Vec<_> = original
                .into_iter()
                .filter(|entry| entry.id != chosen.id)
                .collect();
            assert!(!restored.shuffle);
            assert_eq!(restored.current, Some(playing));
            assert_eq!(restored.queue, remaining);
        })
        .await;
}

#[tokio::test]
async fn shuffle_loads_tails_beyond_normal_prefetch_without_preparing_next_audio() {
    LocalSet::new()
        .run_until(async {
            let server = MockServer::start().await;
            let client = playlist_client_with_delay(
                &server,
                &[SECOND; 10],
                Some(&[THIRD, FOURTH]),
                Duration::from_millis(700),
            )
            .await;
            let (output, mut samples) = output();
            let next_audio_loads = Arc::new(AtomicU64::new(0));
            let loader: FixtureLoader = {
                let next_audio_loads = Arc::clone(&next_audio_loads);
                Arc::new(move |id| {
                    if id != FIRST {
                        next_audio_loads.fetch_add(1, Ordering::Relaxed);
                    }
                    Box::pin(async { Ok(WAV.to_vec()) })
                })
            };
            let player = PlaybackService::from_test_output(output, loader);
            let mut events = player.subscribe_events();
            let first = player.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            player.set_shuffle(true).await.unwrap();
            player.enqueue_playlist(client, PLAYLIST_ID).await.unwrap();
            wait_for_snapshot(&player, |snapshot| {
                snapshot.shuffle_preparing && snapshot.queue.len() == 10
            })
            .await;
            assert_eq!(next_audio_loads.load(Ordering::Relaxed), 0);
            let position = player.snapshot().position;
            drive_until(&mut samples, || player.snapshot().position > position).await;
            assert_eq!(player.snapshot().current.as_ref(), Some(&first));

            wait_for_snapshot(&player, |snapshot| {
                !snapshot.shuffle_preparing && snapshot.queue.len() == 12
            })
            .await;
            let shuffled = player.snapshot();
            assert_eq!(shuffled.current.as_ref(), Some(&first));
            let videos: Vec<_> = shuffled
                .queue
                .iter()
                .map(|entry| entry.video_id.as_str())
                .collect();
            assert_eq!(videos.iter().filter(|&&id| id == SECOND).count(), 10);
            assert!(videos.contains(&THIRD) && videos.contains(&FOURTH));
            assert!(shuffled.pending_playlists.is_empty());
            let chosen = &shuffled.queue[0];
            player.skip_entry(first.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, &chosen.video_id).await,
                *chosen
            );
            server.verify().await;
        })
        .await;
}

#[tokio::test]
async fn repeats_one_occurrence_but_skip_still_advances() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let player = PlaybackService::from_test_output(output, loader);
            let mut events = player.subscribe_events();
            let first = player.play_by_id(FIRST).await.unwrap();
            let next = player.enqueue(SECOND).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            player.set_repeat_mode(RepeatMode::Track).await.unwrap();

            let repeated = wait_for_track_start(&mut samples, &mut events, FIRST).await;
            assert_eq!(repeated, first);
            assert_eq!(player.snapshot().repeat_mode, RepeatMode::Track);
            assert_eq!(
                player.snapshot().queue.as_slice(),
                std::slice::from_ref(&next)
            );
            player.skip_entry(repeated.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                next
            );
        })
        .await;
}

#[tokio::test]
async fn repeats_a_playlist_after_all_pages_and_can_disable_the_next_cycle() {
    LocalSet::new()
        .run_until(async {
            let server = MockServer::start().await;
            let client = playlist_client(&server, &[FIRST], Some(&[SECOND, FIRST])).await;
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let player = PlaybackService::from_test_output(output, loader);
            let mut events = player.subscribe_events();
            player.set_repeat_mode(RepeatMode::Queue).await.unwrap();
            player.play_playlist(client, PLAYLIST_ID).await.unwrap();

            let first = wait_for_track_start(&mut samples, &mut events, FIRST).await;
            let second = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            let duplicate = wait_for_track_start(&mut samples, &mut events, FIRST).await;
            assert_ne!(first.id, duplicate.id);
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                first
            );
            player.set_repeat_mode(RepeatMode::Off).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                second
            );
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                duplicate
            );
            drive_batches_until(&mut samples, 512, || {
                player.snapshot().state == PlaybackServiceState::Idle
            })
            .await;
            assert_eq!(player.snapshot().repeat_mode, RepeatMode::Off);
            assert!(player.snapshot().queue.is_empty());
            server.verify().await;
        })
        .await;
}

#[tokio::test]
async fn queue_repeat_waits_when_a_playlist_continuation_is_pending() {
    let (output, _) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader =
        Arc::new(|_, _, _, _| Box::pin(async { Ok((Audio::Local(WAV.into()), None, None)) }));
    let mut actor = Actor::new(output, loader, channels);
    actor.running = true;
    actor.repeat_mode = RepeatMode::Queue;
    actor.played.push(PlaybackEntry::new(1, FIRST));
    actor.pending.push_playlist(
        PLAYLIST_ID.to_owned(),
        Arc::new(|_| Box::pin(std::future::pending())),
    );

    actor.start_jobs();
    actor.publish();

    assert!(actor.current.is_none());
    assert_eq!(actor.played[0].video_id, FIRST);
    assert_eq!(
        actor.channels.snapshots.borrow().state,
        PlaybackServiceState::Loading
    );
}

#[tokio::test]
async fn queued_edits_target_occurrences_and_reject_stale_ids() {
    LocalSet::new()
        .run_until(async {
            let (output, _) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let first = service.enqueue(FIRST).await.unwrap();
            let other = service.enqueue(SECOND).await.unwrap();
            let duplicate = service.enqueue(FIRST).await.unwrap();

            service
                .move_queued(duplicate.id, Some(first.id))
                .await
                .unwrap();
            assert_eq!(
                service.snapshot().queue,
                [duplicate.clone(), first.clone(), other.clone()]
            );
            service.remove_queued(first.id).await.unwrap();
            assert!(matches!(
                service.move_queued(other.id, Some(first.id)).await,
                Err(PlaybackServiceError::QueueEntryUnavailable)
            ));
            assert!(matches!(
                service.remove_queued(first.id).await,
                Err(PlaybackServiceError::QueueEntryUnavailable)
            ));
            service.move_queued(duplicate.id, None).await.unwrap();
            assert_eq!(service.snapshot().queue, [other, duplicate]);
            assert_eq!(service.snapshot().state, PlaybackServiceState::Idle);
        })
        .await;
}

#[tokio::test]
async fn play_next_takes_precedence_over_an_already_prepared_track() {
    let (output, mut samples) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader =
        Arc::new(|_, _, _, _| Box::pin(async { Ok((Audio::Local(WAV.into()), None, None)) }));
    let mut actor = Actor::new(output, loader, channels);
    let entry = |id, video_id: &str| PlaybackEntry::new(id, video_id);
    let install = |actor: &Actor, track| {
        actor
            .install(
                track,
                Duration::ZERO,
                Loaded {
                    audio: Audio::Local(WAV.into()),
                    prepared: Prepared::Local(
                        PreparedAac::decode(WAV.to_vec(), Duration::ZERO, None).unwrap(),
                    ),
                    reader: None,
                    codec: None,
                    bitrate_bps: None,
                },
                false,
                None,
            )
            .unwrap()
    };
    let current = entry(10, FIRST);
    let prepared = entry(11, SECOND);
    let following = entry(12, THIRD);
    let priority = entry(13, FOURTH);
    actor.current = Some(install(&actor, current.clone()));
    actor.pending.push_back(prepared.clone());
    assert_eq!(actor.pending.reserve_next().as_ref(), Some(&prepared));
    actor.staged = Some(install(&actor, prepared.clone()));
    actor.pending.push_back(following.clone());
    actor.running = true;
    samples.by_ref().take(64).for_each(drop);
    actor.publish();
    let initial = actor.channels.snapshots.borrow().clone();

    actor.apply(Action::PlayNext(priority.clone())).unwrap();
    actor.publish();
    let after = actor.channels.snapshots.borrow().clone();
    assert_eq!(after.current, Some(current));
    assert_eq!(after.position, initial.position);
    assert_eq!(after.queue, [priority, prepared, following]);
}

#[tokio::test]
async fn moving_the_prepared_track_reorders_the_queue_without_resetting_current() {
    let (output, mut samples) = output();
    let (_, channels) = PlaybackService::channels();
    let loader: Loader =
        Arc::new(|_, _, _, _| Box::pin(async { Ok((Audio::Local(WAV.into()), None, None)) }));
    let mut actor = Actor::new(output, loader, channels);
    let track = |id, video_id: &str| PlaybackEntry::new(id, video_id);
    let current = track(10, FIRST);
    let staged = track(11, SECOND);
    let next = track(12, THIRD);
    actor.pending.push_back(staged.clone());
    assert_eq!(actor.pending.reserve_next().as_ref(), Some(&staged));
    for (is_current, entry) in [(true, current.clone()), (false, staged.clone())] {
        let slot = actor
            .install(
                entry,
                Duration::ZERO,
                Loaded {
                    audio: Audio::Local(WAV.into()),
                    prepared: Prepared::Local(
                        PreparedAac::decode(WAV.to_vec(), Duration::ZERO, None).unwrap(),
                    ),
                    reader: None,
                    codec: None,
                    bitrate_bps: None,
                },
                false,
                None,
            )
            .unwrap();
        if is_current {
            actor.current = Some(slot);
        } else {
            actor.staged = Some(slot);
        }
    }
    actor.pending.push_back(next.clone());
    actor.running = true;
    samples.by_ref().take(64).for_each(drop);
    actor.publish();
    let position = actor.channels.snapshots.borrow().position;
    assert!(matches!(
        actor.apply(Action::RemoveQueued(current.id)),
        Err(PlaybackServiceError::QueueEntryUnavailable)
    ));

    actor
        .apply(Action::MoveQueued {
            id: staged.id,
            before: None,
        })
        .unwrap();
    actor.publish();
    let state = actor.channels.snapshots.borrow().clone();
    assert_eq!(state.current, Some(current.clone()));
    assert_eq!(state.position, position);
    assert_eq!(state.queue, [next.clone(), staged.clone()]);

    actor.start_jobs();
    assert_eq!(actor.staged_id(), Some(next.id));
    actor.apply(Action::RemoveQueued(next.id)).unwrap();
    actor.publish();
    let state = actor.channels.snapshots.borrow();
    assert_eq!(state.current, Some(current));
    assert_eq!(state.position, position);
    assert_eq!(state.queue, [staged]);
}

#[tokio::test]
async fn priority_playlist_keeps_every_page_ahead_of_the_old_queue() {
    LocalSet::new()
        .run_until(async {
            let server = MockServer::start().await;
            let client = playlist_client(&server, &[THIRD], Some(&[FOURTH])).await;
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            let current = service.play_next(FIRST).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                current
            );
            let old = service.enqueue(SECOND).await.unwrap();
            service
                .play_playlist_next(client, PLAYLIST_ID)
                .await
                .unwrap();
            assert_eq!(service.snapshot().current, Some(current));

            wait_for_track_start(&mut samples, &mut events, THIRD).await;
            wait_for_track_start(&mut samples, &mut events, FOURTH).await;
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                old
            );
            server.verify().await;
        })
        .await;
}

#[tokio::test]
async fn enqueues_all_playlist_pages_in_place_without_interrupting_the_playing_track() {
    LocalSet::new()
        .run_until(async {
            let server = MockServer::start().await;
            let client = playlist_client(&server, &[SECOND], Some(&[SECOND, THIRD])).await;
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            let playing = service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            service.enqueue_playlist(client, PLAYLIST_ID).await.unwrap();
            assert_eq!(service.snapshot().current.as_ref(), Some(&playing));
            assert_eq!(service.snapshot().state, PlaybackServiceState::Playing);
            let tail = service.enqueue(FOURTH).await.unwrap();

            let first_occurrence = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            let repeated_occurrence = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            assert_ne!(first_occurrence.id, repeated_occurrence.id);
            wait_for_track_start(&mut samples, &mut events, THIRD).await;
            assert_eq!(
                service.snapshot().played[1..],
                [first_occurrence.clone(), repeated_occurrence]
            );
            assert_eq!(
                first_occurrence.track.as_ref().unwrap().title,
                "Pista de prueba"
            );
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FOURTH).await,
                tail
            );
            drive_batches_until(&mut samples, 512, || {
                service.snapshot().state == PlaybackServiceState::Idle
            })
            .await;
            assert!(service.snapshot().pending_playlists.is_empty());
            server.verify().await;
        })
        .await;
}

#[tokio::test]
async fn playing_a_playlist_replaces_current_and_queued_tracks() {
    LocalSet::new()
        .run_until(async {
            let server = MockServer::start().await;
            let client = playlist_client(&server, &[SECOND], Some(&[THIRD])).await;
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            let queued = service.enqueue(FOURTH).await.unwrap();

            service.play_playlist(client, PLAYLIST_ID).await.unwrap();
            let first = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            assert!(
                !service
                    .snapshot()
                    .queue
                    .iter()
                    .any(|entry| entry.id == queued.id)
            );
            service.skip_entry(first.id).await.unwrap();
            let last = wait_for_track_start(&mut samples, &mut events, THIRD).await;
            service.skip_entry(last.id).await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.state == PlaybackServiceState::Idle
            })
            .await;
            assert!(service.snapshot().queue.is_empty());
            assert!(service.snapshot().pending_playlists.is_empty());
            server.verify().await;
        })
        .await;
}

#[tokio::test]
async fn a_failed_playlist_page_does_not_discard_buffered_tracks_or_the_rest_of_the_queue() {
    LocalSet::new()
        .run_until(async {
            let server = MockServer::start().await;
            let client = playlist_client(&server, &[FIRST, SECOND], None).await;
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            service.play_playlist(client, PLAYLIST_ID).await.unwrap();
            let tail = service.enqueue(THIRD).await.unwrap();
            let mut playing = None;
            let mut failed = false;
            drive_until(&mut samples, || {
                match events.try_recv() {
                    Ok(PlaybackServiceEvent::Started(entry)) => {
                        assert_eq!(entry.video_id, FIRST);
                        playing = Some(entry);
                    }
                    Ok(PlaybackServiceEvent::PlaylistFailed { playlist_id, .. }) => {
                        assert_eq!(playlist_id, PLAYLIST_ID);
                        failed = true;
                    }
                    Err(broadcast::error::TryRecvError::Empty) => {}
                    event => panic!("unexpected event: {event:?}"),
                }
                playing.is_some() && failed
            })
            .await;
            let playing = playing.unwrap();
            assert_eq!(service.snapshot().current.as_ref(), Some(&playing));

            service.skip_entry(playing.id).await.unwrap();
            let second = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            service.skip_entry(second.id).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, THIRD).await,
                tail
            );
            assert!(service.snapshot().pending_playlists.is_empty());
            server.verify().await;
        })
        .await;
}

#[tokio::test]
async fn ignores_an_obsolete_load_after_playing_a_different_id() {
    fn assert_send_and_sync<T: Send + Sync>() {}
    assert_send_and_sync::<PlaybackService>();

    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let fetching_first = Arc::new(Notify::new());
            let release_first = Arc::new(Notify::new());
            let loader: FixtureLoader = {
                let fetching_first = Arc::clone(&fetching_first);
                let release_first = Arc::clone(&release_first);
                Arc::new(move |video_id| {
                    let fetching_first = Arc::clone(&fetching_first);
                    let release_first = Arc::clone(&release_first);
                    Box::pin(async move {
                        if video_id == FIRST {
                            fetching_first.notify_one();
                            release_first.notified().await;
                            return Err("obsolete load failed".to_owned());
                        }
                        Ok(WAV.to_vec())
                    })
                })
            };
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            service.play_by_id(FIRST).await.unwrap();
            timeout(DEADLINE, fetching_first.notified()).await.unwrap();
            let second = service.play_by_id(SECOND).await.unwrap();
            release_first.notify_one();

            drive_until(&mut samples, || match events.try_recv() {
                Ok(PlaybackServiceEvent::Started(entry)) => {
                    assert_eq!(entry.id, second.id);
                    true
                }
                Ok(PlaybackServiceEvent::Failed { entry, message }) => {
                    panic!("unexpected failure for {entry:?}: {message}");
                }
                Ok(PlaybackServiceEvent::Finished(entry)) => {
                    panic!("unexpected completion for {entry:?}");
                }
                Ok(
                    event @ (PlaybackServiceEvent::PlaylistFailed { .. }
                    | PlaybackServiceEvent::AutoplayFailed { .. }
                    | PlaybackServiceEvent::SeekFailed { .. }
                    | PlaybackServiceEvent::PrefetchFailed { .. }),
                ) => {
                    panic!("unexpected event: {event:?}");
                }
                Err(tokio::sync::broadcast::error::TryRecvError::Empty) => false,
                Err(error) => panic!("playback events unavailable: {error}"),
            })
            .await;

            drive_until(&mut samples, || {
                service.snapshot().position >= Duration::from_millis(100)
            })
            .await;
            assert!(matches!(
                events.try_recv(),
                Err(tokio::sync::broadcast::error::TryRecvError::Empty)
            ));

            let snapshot = service.snapshot();
            assert_eq!(snapshot.current.unwrap().video_id, SECOND);
            assert_eq!(snapshot.state, PlaybackServiceState::Playing);
        })
        .await;
}

#[tokio::test]
async fn pauses_seeks_and_advances_to_the_next_queue_entry() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let second_loads = Arc::new(AtomicU64::new(0));
            let loader: FixtureLoader = {
                let second_loads = Arc::clone(&second_loads);
                Arc::new(move |video_id| {
                    if video_id == SECOND {
                        second_loads.fetch_add(1, Ordering::Relaxed);
                    }
                    Box::pin(async { Ok(WAV.to_vec()) })
                })
            };
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            let first = service.play_by_id(FIRST).await.unwrap();
            let second = service.enqueue(SECOND).await.unwrap();
            let third = service.enqueue(THIRD).await.unwrap();

            drive_until(&mut samples, || {
                second_loads.load(Ordering::Relaxed) > 0
                    && service.snapshot().position >= Duration::from_millis(250)
            })
            .await;
            service.pause().await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.state == PlaybackServiceState::Paused
            })
            .await;

            let position = Duration::from_millis(500);
            service.seek(position).await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.state == PlaybackServiceState::Paused && snapshot.position == position
            })
            .await;
            assert_eq!(
                service
                    .snapshot()
                    .queue
                    .iter()
                    .map(|entry| entry.id)
                    .collect::<Vec<_>>(),
                [second.id, third.id]
            );

            service.resume().await.unwrap();
            let mut lifecycle = Vec::new();
            drive_until(&mut samples, || {
                match events.try_recv() {
                    Ok(
                        event @ (PlaybackServiceEvent::Started(_)
                        | PlaybackServiceEvent::Finished(_)),
                    ) => {
                        lifecycle.push(event);
                    }
                    Ok(PlaybackServiceEvent::Failed { entry, message }) => {
                        panic!("unexpected failure for {entry:?}: {message}");
                    }
                    Ok(
                        event @ (PlaybackServiceEvent::PlaylistFailed { .. }
                        | PlaybackServiceEvent::AutoplayFailed { .. }
                        | PlaybackServiceEvent::SeekFailed { .. }
                        | PlaybackServiceEvent::PrefetchFailed { .. }),
                    ) => {
                        panic!("unexpected event: {event:?}");
                    }
                    Err(tokio::sync::broadcast::error::TryRecvError::Empty) => {}
                    Err(error) => panic!("playback events unavailable: {error}"),
                }
                lifecycle.len() == 3
            })
            .await;
            assert_eq!(
                lifecycle,
                [
                    PlaybackServiceEvent::Started(first.clone()),
                    PlaybackServiceEvent::Finished(first.clone()),
                    PlaybackServiceEvent::Started(second.clone()),
                ]
            );
            assert_eq!(
                second_loads.load(Ordering::Relaxed),
                1,
                "seeking the first track must keep the prefetched second track"
            );

            assert!(matches!(
                service.seek_entry(first.id, position).await,
                Err(PlaybackServiceError::StaleEntry)
            ));
            assert!(matches!(
                service.skip_entry(first.id).await,
                Err(PlaybackServiceError::StaleEntry)
            ));
            assert_eq!(service.snapshot().current.unwrap(), second);

            service.skip_entry(second.id).await.unwrap();
            drive_until(&mut samples, || {
                let snapshot = service.snapshot();
                snapshot.state == PlaybackServiceState::Playing
                    && snapshot.current.is_some_and(|entry| entry.id == third.id)
            })
            .await;
            service.stop().await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.state == PlaybackServiceState::Idle
            })
            .await;
            assert!(service.snapshot().current.is_none());
        })
        .await;
}

#[tokio::test]
async fn authorized_sources_enforce_active_session_and_coexist_with_anonymous_playback() {
    use std::time::SystemTime;

    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            let mut sessions = SessionManager::default();
            let future = SystemTime::now() + Duration::from_secs(60);
            sessions.activate("account-a", future).unwrap();
            let lease_a = sessions.lease().unwrap();

            let resolved =
                AuthorizedServiceSource::resolve(FIRST, lease_a.clone(), async |id, _lease| {
                    assert_eq!(id, FIRST);
                    Ok::<_, &'static str>(AuthorizedMedia::from_bytes(WAV.to_vec()))
                })
                .await
                .unwrap();
            let entry = service.play_authorized(resolved, &sessions).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                entry
            );
            assert!(service.snapshot().current_authorized);

            // Anonymous entry can be queued and played alongside an authorized entry.
            let anon = service.enqueue(SECOND).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, SECOND).await,
                anon
            );
            assert!(!service.snapshot().current_authorized);

            // Switching account revokes lease_a.
            sessions.activate("account-b", future).unwrap();
            let stale = AuthorizedServiceSource::new(
                THIRD,
                lease_a.clone(),
                AuthorizedMedia::from_bytes(WAV.to_vec()),
            );
            assert!(matches!(
                stale,
                Err(PlaybackServiceError::Session(SessionError::Revoked))
            ));

            // Returning to the revoked authorized entry fails.
            assert!(matches!(
                service.previous().await,
                Err(PlaybackServiceError::Session(SessionError::Revoked))
            ));

            // A source from account-b cannot be played after signing out.
            let lease_b = sessions.lease().unwrap();
            let src_b = AuthorizedServiceSource::new(
                THIRD,
                lease_b,
                AuthorizedMedia::from_bytes(WAV.to_vec()),
            )
            .unwrap();
            sessions.sign_out();
            assert!(matches!(
                service.play_authorized(src_b, &sessions).await,
                Err(PlaybackServiceError::Session(SessionError::Anonymous))
            ));

            // Anonymous playback still works after sign-out.
            let anon2 = service.play_by_id(FOURTH).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FOURTH).await,
                anon2
            );
            assert!(!service.snapshot().current_authorized);
        })
        .await;
}

#[tokio::test]
async fn authorized_local_file_supports_seek_and_rejects_seek_after_logout() {
    use std::time::SystemTime;

    LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!(
                "paint-auth-file-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let file_path = dir.join("auth-tone.wav");
            std::fs::write(&file_path, WAV).unwrap();

            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(std::future::pending()));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            let mut sessions = SessionManager::default();
            sessions
                .activate("account-file", SystemTime::now() + Duration::from_secs(60))
                .unwrap();
            let lease = sessions.lease().unwrap();
            let source =
                AuthorizedServiceSource::new(FIRST, lease, AuthorizedMedia::from_file(&file_path))
                    .unwrap();
            let entry = service.play_authorized(source, &sessions).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            service.pause().await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.state == PlaybackServiceState::Paused
            })
            .await;
            service
                .seek_entry(entry.id, Duration::from_millis(500))
                .await
                .unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.state == PlaybackServiceState::Paused
                    && snapshot.position == Duration::from_millis(500)
            })
            .await;

            sessions.sign_out();
            assert!(matches!(
                service
                    .seek_entry(entry.id, Duration::from_millis(200))
                    .await,
                Err(PlaybackServiceError::Session(SessionError::Revoked))
            ));

            service.stop().await.unwrap();
            std::fs::remove_dir_all(dir).unwrap();
        })
        .await;
}

#[tokio::test]
async fn audio_settings_work_with_pause_seek_queue_repeat_and_offline_store() {
    LocalSet::new()
        .run_until(async {
            let dir = std::env::temp_dir().join(format!(
                "paint-settings-offline-{}-{:?}",
                std::process::id(),
                std::thread::current().id()
            ));
            let store = Arc::new(
                crate::OfflineMediaStore::open(&dir, WAV.len().try_into().unwrap()).unwrap(),
            );
            store
                .save_bytes("offline-wav", WAV, Some("audio/wav"))
                .unwrap();
            let (output, mut samples) = output();
            let (service, channels, loader) = PlaybackService::configured(Some(store));
            tokio::task::spawn_local(Actor::new(output, loader, channels).run());
            let mut events = service.subscribe_events();

            let eq = EqualizerSettings {
                bass_db: 3.0,
                mid_db: -2.0,
                treble_db: 1.5,
            };
            service.set_equalizer(eq).await.unwrap();
            service.set_playback_speed(1.5).await.unwrap();
            service.set_normalization(true).await.unwrap();
            service.set_repeat_mode(RepeatMode::Queue).await.unwrap();

            assert!(service.set_playback_speed(0.25).await.is_err());
            assert!(
                service
                    .set_equalizer(EqualizerSettings {
                        treble_db: 20.0,
                        ..EqualizerSettings::default()
                    })
                    .await
                    .is_err()
            );

            // Offline rejects play_authorized.
            let mut sessions = SessionManager::default();
            sessions
                .activate(
                    "acc",
                    std::time::SystemTime::now() + Duration::from_secs(60),
                )
                .unwrap();
            let auth_src = AuthorizedServiceSource::new(
                FIRST,
                sessions.lease().unwrap(),
                AuthorizedMedia::from_bytes(WAV.to_vec()),
            )
            .unwrap();
            assert!(matches!(
                service.play_authorized(auth_src, &sessions).await,
                Err(PlaybackServiceError::OfflineUnavailable)
            ));

            service.play_by_id("offline-wav").await.unwrap();
            service.enqueue("offline-wav").await.unwrap();
            wait_for_track_start(&mut samples, &mut events, "offline-wav").await;

            let snapshot = service.snapshot();
            assert_eq!(snapshot.equalizer(), eq);
            assert_eq!(snapshot.playback_speed(), 1.5);
            assert!(snapshot.normalization_enabled());
            assert!(
                snapshot.track_loudness_lufs().is_some(),
                "expected WAV loudness measurement when normalization is enabled"
            );

            service.pause().await.unwrap();
            wait_for_snapshot(&service, |s| s.state == PlaybackServiceState::Paused).await;
            service.seek(Duration::from_millis(500)).await.unwrap();
            wait_for_snapshot(&service, |s| {
                s.state == PlaybackServiceState::Paused && s.position == Duration::from_millis(500)
            })
            .await;

            // Settings persist across track change and repeat.
            service.resume().await.unwrap();
            service.skip().await.unwrap();
            wait_for_track_start(&mut samples, &mut events, "offline-wav").await;
            let after = service.snapshot();
            assert_eq!(after.equalizer(), eq);
            assert_eq!(after.playback_speed(), 1.5);
            assert!(after.normalization_enabled());

            // Sleep timer counts down during pause and stops playback while preserving queue.
            service.pause().await.unwrap();
            service
                .set_sleep_timer(Duration::from_secs(30))
                .await
                .unwrap();
            assert!(service.snapshot().sleep_timer_remaining().is_some());
            service.cancel_sleep_timer().await.unwrap();
            assert!(service.snapshot().sleep_timer_remaining().is_none());

            // Zero delay stops immediately and keeps the pending queue.
            service.enqueue("offline-wav").await.unwrap();
            service.set_sleep_timer(Duration::ZERO).await.unwrap();
            let stopped = service.snapshot();
            assert_eq!(stopped.state, PlaybackServiceState::Idle);
            assert_eq!(stopped.queue.len(), 1);
            assert!(stopped.sleep_timer_remaining().is_none());

            // Short timer expires naturally and keeps queue.
            service.resume().await.unwrap();
            wait_for_track_start(&mut samples, &mut events, "offline-wav").await;
            service.enqueue("offline-wav").await.unwrap();
            service
                .set_sleep_timer(Duration::from_millis(60))
                .await
                .unwrap();
            wait_for_snapshot(&service, |s| s.state == PlaybackServiceState::Idle).await;
            assert!(service.snapshot().sleep_timer_remaining().is_none());
            assert_eq!(service.snapshot().queue.len(), 1);

            std::fs::remove_dir_all(dir).unwrap();
        })
        .await;
}

#[tokio::test]
async fn normalization_leaves_non_wav_aac_at_unity_gain_without_lufs() {
    const M4A: &[u8] = include_bytes!("session/native_audio/seek-silence.m4a");

    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(M4A.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            service.set_normalization(true).await.unwrap();
            service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            let snapshot = service.snapshot();
            assert!(snapshot.normalization_enabled());
            assert_eq!(snapshot.track_loudness_lufs(), None);
            service.stop().await.unwrap();
        })
        .await;
}

#[tokio::test]
async fn authorized_session_provider_passes_quality_and_codec_and_fails_on_revocation() {
    use std::time::SystemTime;

    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            let mut sessions = SessionManager::default();
            sessions
                .activate("user-1", SystemTime::now() + Duration::from_secs(60))
                .unwrap();
            let lease = sessions.lease().unwrap();
            let seen_quality = Arc::new(std::sync::Mutex::new(None));
            let seen_codec = Arc::new(std::sync::Mutex::new(None));
            let q = Arc::clone(&seen_quality);
            let c = Arc::clone(&seen_codec);
            let provider: AuthorizedSourceProvider = Arc::new(move |req| {
                *q.lock().unwrap() = Some(req.quality);
                *c.lock().unwrap() = req.preferred_codec;
                Box::pin(async move { Ok(AuthorizedMedia::from_bytes(WAV.to_vec())) })
            });

            service.set_audio_quality(AudioQuality::Best).await.unwrap();
            service
                .set_preferred_codec(Some(AudioCodec::Opus))
                .await
                .unwrap();
            service
                .set_authorized_session(Some(lease), Some(provider))
                .await
                .unwrap();

            let first = service.play_by_id(FIRST).await.unwrap();
            assert_eq!(
                wait_for_track_start(&mut samples, &mut events, FIRST).await,
                first
            );
            assert!(service.snapshot().current_authorized);
            assert_eq!(*seen_quality.lock().unwrap(), Some(AudioQuality::Best));
            assert_eq!(*seen_codec.lock().unwrap(), Some(AudioCodec::Opus));

            // Queue a second track, then sign out so its preparation rejects the revoked lease.
            let second = service.enqueue(SECOND).await.unwrap();
            sessions.sign_out();
            service.skip_entry(first.id).await.unwrap();
            timeout(DEADLINE, async {
                loop {
                    samples.by_ref().take(64).for_each(drop);
                    match events.try_recv() {
                        Ok(PlaybackServiceEvent::Failed { entry, .. }) => {
                            assert_eq!(entry.as_ref().map(|e| e.id), Some(second.id));
                            break;
                        }
                        Err(broadcast::error::TryRecvError::Empty) => {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                        _ => {}
                    }
                }
            })
            .await
            .unwrap();
        })
        .await;
}

#[tokio::test]
async fn streaming_eq_10_presets_and_preserve_pitch_apply_without_displacing_track() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            let first = service.play_by_id(FIRST).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;

            service
                .set_equalizer_preset(EqualizerPreset::Rock)
                .await
                .unwrap();
            service.set_preserve_pitch(true).await.unwrap();
            service.set_playback_speed(1.25).await.unwrap();

            let snapshot = service.snapshot();
            assert_eq!(snapshot.current.as_ref(), Some(&first));
            assert_eq!(snapshot.equalizer_preset(), EqualizerPreset::Rock);
            assert_eq!(snapshot.equalizer_10(), EqualizerPreset::Rock.settings());
            assert!(snapshot.preserves_pitch());
            assert_eq!(snapshot.playback_speed(), 1.25);

            // Setting custom 3-band EQ keeps working and switches preset to Custom.
            let eq3 = EqualizerSettings {
                bass_db: 2.0,
                mid_db: -1.0,
                treble_db: 3.0,
            };
            service.set_equalizer(eq3).await.unwrap();
            assert_eq!(service.snapshot().equalizer(), eq3);
            assert_eq!(
                service.snapshot().equalizer_preset(),
                EqualizerPreset::Custom
            );
        })
        .await;
}

#[tokio::test]
async fn transitions_crossfade_ab_repeat_and_smart_shuffle_update_state_cleanly() {
    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            assert!(
                service
                    .set_crossfade(Duration::from_secs(20))
                    .await
                    .is_err()
            );
            service.set_crossfade(Duration::from_secs(3)).await.unwrap();
            service.set_skip_silence(true).await.unwrap();
            assert!(AbRepeat::new(Duration::from_secs(2), Duration::from_secs(1)).is_err());

            let radio: RadioLoader = Arc::new(|_| {
                Box::pin(async {
                    Ok(RadioBatch {
                        tracks: radio_tracks(&[THIRD, FOURTH]),
                        chips: Vec::new(),
                        continuation: None,
                    })
                })
            });
            service
                .send(Action::SetAutoplay(Some(radio)))
                .await
                .unwrap();
            service.set_smart_shuffle(true).await.unwrap();

            let first = service.play_by_id(FIRST).await.unwrap();
            let _manual = service.enqueue(SECOND).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            let ab = AbRepeat::new(Duration::from_millis(100), Duration::from_millis(500)).unwrap();
            service.set_ab_repeat(Some(ab)).await.unwrap();

            let snap = service.snapshot();
            assert_eq!(snap.crossfade, Duration::from_secs(3));
            assert!(snap.skip_silence);
            assert!(snap.smart_shuffle);
            assert_eq!(snap.ab_repeat, Some(ab));

            // Skipping clears A–B repeat.
            service.skip_entry(first.id).await.unwrap();
            assert_eq!(service.snapshot().ab_repeat, None);
            // Smart shuffle alternates manual entries with autoplay recommendations.
            wait_for_snapshot(&service, |s| !s.autoplay_queue.is_empty()).await;
            let second = wait_for_track_start(&mut samples, &mut events, SECOND).await;
            assert_eq!(second.video_id, SECOND);
            let third = wait_for_track_start(&mut samples, &mut events, THIRD).await;
            assert_eq!(third.video_id, THIRD);
        })
        .await;
}

#[tokio::test]
async fn switch_version_preserves_pause_queue_and_reports_alignment_confirmation() {
    use crate::{TrackVersion, TrackVersionKind};

    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(async { Ok(WAV.to_vec()) }));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            let song = TrackVersion {
                track: fixture_track(FIRST),
                kind: TrackVersionKind::Audio,
            };
            let video = TrackVersion {
                track: fixture_track(SECOND),
                kind: TrackVersionKind::OfficialVideo,
            };
            let confirmed = TrackVersions {
                selected: song,
                counterpart: Some(video),
                counterpart_offset_ms: Some(100),
            };

            service.play_by_id(FIRST).await.unwrap();
            let queued = service.enqueue(THIRD).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            service.pause().await.unwrap();
            wait_for_snapshot(&service, |s| s.state == PlaybackServiceState::Paused).await;

            let outcome = service.switch_version(&confirmed).await.unwrap();
            assert_eq!(outcome.video_id, SECOND);
            assert!(outcome.alignment_confirmed);
            assert_eq!(outcome.offset_ms, Some(100));
            assert_eq!(service.snapshot().state, PlaybackServiceState::Paused);
            assert_eq!(service.snapshot().queue, [queued.clone()]);

            // Switch back without alignment metadata: informs alignment_confirmed == false.
            let unconfirmed = TrackVersions {
                selected: TrackVersion {
                    track: fixture_track(SECOND),
                    kind: TrackVersionKind::OfficialVideo,
                },
                counterpart: Some(TrackVersion {
                    track: fixture_track(FIRST),
                    kind: TrackVersionKind::Audio,
                }),
                counterpart_offset_ms: None,
            };
            let back = service.switch_version(&unconfirmed).await.unwrap();
            assert_eq!(back.video_id, FIRST);
            assert!(!back.alignment_confirmed);
            assert_eq!(back.offset_ms, None);
            assert_eq!(service.snapshot().state, PlaybackServiceState::Paused);
            assert_eq!(service.snapshot().queue, [queued]);
        })
        .await;
}

#[tokio::test]
async fn opus_decoder_hook_plays_seeks_and_reports_codec() {
    use std::num::{NonZeroU16, NonZeroU32};
    use std::time::SystemTime;

    struct SyntheticOpusDecoder;
    impl OpusDecoder for SyntheticOpusDecoder {
        fn decode(&self, _bytes: &[u8]) -> Result<DecodedOpus, String> {
            let channels = NonZeroU16::new(1).unwrap();
            let sample_rate = NonZeroU32::new(8_000).unwrap();
            // 1.0 second synthetic tone.
            let samples = (0..8_000)
                .map(|i| 0.25 * (i as f32 * std::f32::consts::TAU * 440.0 / 8_000.0).sin())
                .collect();
            Ok(DecodedOpus {
                samples,
                channels,
                sample_rate,
                duration: Some(Duration::from_secs(1)),
            })
        }
    }

    let mut fake_ogg_opus = vec![0u8; 40];
    fake_ogg_opus[0..4].copy_from_slice(b"OggS");
    fake_ogg_opus[28..36].copy_from_slice(b"OpusHead");

    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = Arc::new(|_| Box::pin(std::future::pending()));
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();

            service
                .set_opus_decoder(Some(Arc::new(SyntheticOpusDecoder)))
                .await
                .unwrap();

            let mut sessions = SessionManager::default();
            sessions
                .activate("opus-user", SystemTime::now() + Duration::from_secs(60))
                .unwrap();
            let src = AuthorizedServiceSource::new(
                FIRST,
                sessions.lease().unwrap(),
                AuthorizedMedia::from_bytes(fake_ogg_opus),
            )
            .unwrap();
            service.play_authorized(src, &sessions).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            assert_eq!(service.snapshot().active_codec, Some(AudioCodec::Opus));

            service.pause().await.unwrap();
            wait_for_snapshot(&service, |s| s.state == PlaybackServiceState::Paused).await;
            service.seek(Duration::from_millis(500)).await.unwrap();
            wait_for_snapshot(&service, |s| {
                s.state == PlaybackServiceState::Paused && s.position == Duration::from_millis(500)
            })
            .await;
            assert_eq!(service.snapshot().active_codec, Some(AudioCodec::Opus));
        })
        .await;
}

#[tokio::test]
async fn remote_playback_tries_the_other_available_codec_before_failing() {
    LocalSet::new()
        .run_until(async {
            let pcm: Vec<_> = (0..48_000)
                .map(|i| 0.2 * (i as f32 * std::f32::consts::TAU * 440.0 / 48_000.0).sin())
                .collect();
            let opus = opus_pure::OpusEncoder::new(48_000, 1, opus_pure::Application::Audio)
                .unwrap()
                .encode_ogg(&pcm, Vec::new())
                .unwrap();
            let server = MockServer::start().await;
            let invalid = b"OggS invalid Opus".as_slice();
            let aac = include_bytes!("session/native_audio/seek-silence.m4a").as_slice();
            for (path_name, audio) in [
                ("/opus", opus.as_slice()),
                ("/broken", invalid),
                ("/aac", aac),
            ] {
                let audio = audio.to_vec();
                Mock::given(method("GET"))
                    .and(path(path_name))
                    .respond_with(move |request: &wiremock::Request| {
                        let range = request.headers[reqwest::header::RANGE]
                            .to_str()
                            .unwrap()
                            .strip_prefix("bytes=")
                            .unwrap();
                        let (start, end) = range.split_once('-').unwrap();
                        let (start, end) = (
                            start.parse::<usize>().unwrap(),
                            end.parse::<usize>().unwrap(),
                        );
                        ResponseTemplate::new(206)
                            .insert_header(
                                "Content-Range",
                                format!("bytes {start}-{end}/{}", audio.len()),
                            )
                            .set_body_bytes(audio[start..=end].to_vec())
                    })
                    .mount(&server)
                    .await;
            }
            let uri = server.uri();
            let opus_len = opus.len();
            let loader: Loader = Arc::new(move |id, _, preferred, allow_opus| {
                let (path, length, codec, bitrate) = if id == FOURTH {
                    let codec = preferred.expect("expected a codec during fallback");
                    ("/broken", invalid.len(), codec, 96_000)
                } else if id == THIRD {
                    if preferred == Some(AudioCodec::Aac) {
                        ("/broken", invalid.len(), AudioCodec::Aac, 128_000)
                    } else {
                        assert!(allow_opus);
                        ("/opus", opus_len, AudioCodec::Opus, 96_000)
                    }
                } else if preferred == Some(AudioCodec::Aac) {
                    ("/aac", aac.len(), AudioCodec::Aac, 128_000)
                } else {
                    assert!(allow_opus);
                    if id == FIRST {
                        ("/opus", opus_len, AudioCodec::Opus, 96_000)
                    } else {
                        ("/broken", invalid.len(), AudioCodec::Opus, 96_000)
                    }
                };
                let url = reqwest::Url::parse(&format!("{uri}{path}")).unwrap();
                Box::pin(async move {
                    let client = reqwest::Client::builder().no_proxy().build().unwrap();
                    Ok((
                        Audio::Remote(RangeSource::new(client, url, length)),
                        Some(codec),
                        Some(bitrate),
                    ))
                })
            });
            let (output, mut samples) = output();
            let (service, channels) = PlaybackService::channels();
            tokio::task::spawn_local(Actor::new(output, loader, channels).run());
            let mut events = service.subscribe_events();
            service
                .set_preferred_codec(Some(AudioCodec::Opus))
                .await
                .unwrap();
            service.play_by_id(FIRST).await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.active_codec == Some(AudioCodec::Opus)
            })
            .await;
            assert_eq!(service.snapshot().active_bitrate_bps, Some(96_000));
            wait_for_track_start(&mut samples, &mut events, FIRST).await;
            service.pause().await.unwrap();
            service.seek(Duration::from_millis(500)).await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.position == Duration::from_millis(500)
            })
            .await;
            assert_eq!(service.snapshot().active_bitrate_bps, Some(96_000));
            service.play_by_id(SECOND).await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.active_codec == Some(AudioCodec::Aac)
            })
            .await;
            assert_eq!(service.snapshot().active_bitrate_bps, Some(128_000));
            wait_for_track_start(&mut samples, &mut events, SECOND).await;

            service
                .set_preferred_codec(Some(AudioCodec::Aac))
                .await
                .unwrap();
            let third = service.play_by_id(THIRD).await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.current.as_ref() == Some(&third)
                    && snapshot.active_codec == Some(AudioCodec::Opus)
            })
            .await;
            assert_eq!(service.snapshot().active_bitrate_bps, Some(96_000));
            wait_for_track_start(&mut samples, &mut events, THIRD).await;

            let fourth = service.play_by_id(FOURTH).await.unwrap();
            let queued = service.enqueue(FIRST).await.unwrap();
            wait_for_snapshot(&service, |snapshot| {
                snapshot.state == PlaybackServiceState::Failed
            })
            .await;
            let snapshot = service.snapshot();
            assert_eq!(snapshot.current.as_ref(), Some(&fourth));
            assert_eq!(snapshot.queue, [queued]);
            let message = timeout(DEADLINE, async {
                loop {
                    if let PlaybackServiceEvent::Failed { entry, message } =
                        events.recv().await.unwrap()
                        && entry.as_ref() == Some(&fourth)
                    {
                        break message;
                    }
                }
            })
            .await
            .unwrap();
            assert!(message.contains("Aac:") && message.contains("Opus:"));
            while let Ok(event) = events.try_recv() {
                if let PlaybackServiceEvent::Failed { entry, .. } = event
                    && entry.as_ref() == Some(&fourth)
                {
                    panic!("the source failure was reported twice");
                }
            }
        })
        .await;
}

#[tokio::test]
async fn playback_service_crossfade_overlaps_two_tracks_in_output_samples() {
    fn constant_wav(value: i16, frames: u32, rate: u32) -> Vec<u8> {
        let data_bytes = frames * 2;
        let mut wav = Vec::with_capacity(44 + data_bytes as usize);
        wav.extend_from_slice(b"RIFF");
        wav.extend_from_slice(&(36 + data_bytes).to_le_bytes());
        wav.extend_from_slice(b"WAVEfmt ");
        wav.extend_from_slice(&16u32.to_le_bytes());
        wav.extend_from_slice(&1u16.to_le_bytes()); // PCM
        wav.extend_from_slice(&1u16.to_le_bytes()); // mono
        wav.extend_from_slice(&rate.to_le_bytes());
        wav.extend_from_slice(&(rate * 2).to_le_bytes());
        wav.extend_from_slice(&2u16.to_le_bytes());
        wav.extend_from_slice(&16u16.to_le_bytes());
        wav.extend_from_slice(b"data");
        wav.extend_from_slice(&data_bytes.to_le_bytes());
        for _ in 0..frames {
            wav.extend_from_slice(&value.to_le_bytes());
        }
        wav
    }

    let wav_a = Arc::new(constant_wav(24_000, 8_000, 8_000)); // ~+0.73, 1000 ms
    let wav_b = Arc::new(constant_wav(-12_000, 8_000, 8_000)); // ~-0.37, 1000 ms

    LocalSet::new()
        .run_until(async {
            let (output, mut samples) = output();
            let loader: FixtureLoader = {
                let wav_a = Arc::clone(&wav_a);
                let wav_b = Arc::clone(&wav_b);
                Arc::new(move |id| {
                    let bytes = if id == FIRST {
                        wav_a.to_vec()
                    } else {
                        wav_b.to_vec()
                    };
                    Box::pin(async move { Ok(bytes) })
                })
            };
            let service = PlaybackService::from_test_output(output, loader);
            let mut events = service.subscribe_events();
            service
                .set_crossfade(Duration::from_millis(200))
                .await
                .unwrap();

            service.play_by_id(FIRST).await.unwrap();
            service.enqueue(SECOND).await.unwrap();
            wait_for_track_start(&mut samples, &mut events, FIRST).await;

            // Pace consumption near real time (64 frames = 8 ms at 8 kHz) so the Actor
            // can prefetch SECOND and trigger the crossfade reliably on slower CI runners.
            let mut captured = Vec::new();
            let mut seen_mixed = false;
            timeout(DEADLINE, async {
                while !seen_mixed {
                    for s in samples.by_ref().take(64) {
                        captured.push(s);
                        if (-0.25..0.55).contains(&s) && s.abs() > 0.01 {
                            seen_mixed = true;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(8)).await;
                }
            })
            .await
            .expect("expected overlapping mixed samples from both tracks during crossfade");
            assert!(seen_mixed);
            assert!(captured.iter().any(|&s| s > 0.6));
        })
        .await;
}

#[tokio::test]
async fn recover_playback_re_resolves_fresh_stream_without_advancing_queue() {
    let (output, _) = output();
    let (_service, channels) = PlaybackService::channels();
    let loader_calls = Arc::new(AtomicU64::new(0));
    let loader_called = Arc::new(Notify::new());
    let loader: Loader = {
        let loader_calls = Arc::clone(&loader_calls);
        let loader_called = Arc::clone(&loader_called);
        Arc::new(move |id, _, _, _| {
            assert_eq!(id, FIRST);
            loader_calls.fetch_add(1, Ordering::Relaxed);
            loader_called.notify_one();
            Box::pin(std::future::pending())
        })
    };
    let mut actor = Actor::new(output, loader, channels);
    let current = PlaybackEntry::new(1, FIRST);
    let queued = PlaybackEntry::new(2, SECOND);
    actor.pending.push_back(queued.clone());
    actor.running = true;

    let remote = RangeSource::with_duration(
        reqwest::Client::new(),
        reqwest::Url::parse("http://127.0.0.1:1/expired").unwrap(),
        4096,
        Some(Duration::from_secs(180)),
    );
    let ticket = QueuedAac::dummy_for_test();
    actor.current = Some(Slot {
        entry: current.clone(),
        at: Duration::from_secs(42),
        phase: Phase::Ready {
            ticket,
            audio: Audio::Remote(remote),
            duration: Some(Duration::from_secs(180)),
            loudness_lufs: LoudnessBits::default(),
            codec: Some(AudioCodec::Aac),
            bitrate_bps: Some(128_000),
            announced: true,
            _reader: None,
        },
        automatic: false,
        revisiting: None,
        authorized: None,
    });

    actor.recover_playback(AacPlaybackError::Incomplete);

    // Must recover the SAME entry (not advance to SECOND and not emit Finished).
    let recovering = actor.current.as_ref().expect("recovery slot created");
    assert_eq!(recovering.entry.id, current.id);
    assert_eq!(recovering.at, Duration::from_secs(42));
    assert!(matches!(recovering.phase, Phase::Loading(_, _)));
    assert_eq!(actor.recovered_entry, Some(current.id));
    assert!(
        actor
            .events
            .iter()
            .all(|e| !matches!(e, PlaybackServiceEvent::Finished(_)))
    );
    timeout(DEADLINE, loader_called.notified()).await.unwrap();
    assert_eq!(loader_calls.load(Ordering::Relaxed), 1);
    assert_eq!(actor.pending.entries().count(), 1);
    actor.reset();
}

#[test]
fn output_watchdog_reopens_after_stall_and_resets_when_ticks_advance() {
    let mut watchdog = OutputWatchdog::default();
    let t0 = Instant::now();

    assert_eq!(watchdog.observe(false, 10, t0), StallStatus::Ok);
    assert_eq!(watchdog.observe(true, 10, t0), StallStatus::Ok);
    assert_eq!(
        watchdog.observe(
            true,
            10,
            t0 + OUTPUT_STALL_TIMEOUT - Duration::from_millis(1)
        ),
        StallStatus::Ok
    );
    assert_eq!(
        watchdog.observe(true, 10, t0 + OUTPUT_STALL_TIMEOUT),
        StallStatus::Reopen
    );

    // Tick advancing clears attempts and stall timer.
    assert_eq!(
        watchdog.observe(
            true,
            11,
            t0 + OUTPUT_STALL_TIMEOUT + Duration::from_millis(50)
        ),
        StallStatus::Ok
    );

    let mut now = t0 + Duration::from_secs(5);
    for expected in [
        StallStatus::Reopen,
        StallStatus::Reopen,
        StallStatus::Reopen,
        StallStatus::Exhausted,
    ] {
        assert_eq!(watchdog.observe(true, 11, now), StallStatus::Ok);
        now += OUTPUT_STALL_TIMEOUT;
        assert_eq!(watchdog.observe(true, 11, now), expected);
    }

    watchdog.clear_attempts();
    assert_eq!(watchdog.observe(true, 11, now), StallStatus::Ok);
    assert_eq!(
        watchdog.observe(true, 11, now + OUTPUT_STALL_TIMEOUT),
        StallStatus::Reopen
    );
}

#[test]
fn callback_ticks_increment_while_playing_and_paused() {
    let channels = std::num::NonZeroU16::new(2).unwrap();
    let rate = std::num::NonZeroU32::new(8_000).unwrap();
    let (mixer, mut samples) = rodio::mixer::mixer(channels, rate);
    let queue = AacQueue::with_mixer_for_test(mixer, channels, rate);
    assert!(!queue.has_device());
    assert_eq!(queue.callback_ticks(), 0);

    let _ = samples.by_ref().take(4).collect::<Vec<_>>();
    let ticks_playing = queue.callback_ticks();
    assert!(ticks_playing >= 2);

    queue.set_paused(true);
    let _ = samples.by_ref().take(4).collect::<Vec<_>>();
    assert!(queue.callback_ticks() > ticks_playing);
}

#[tokio::test]
async fn suspended_slot_keeps_paused_position_supports_seek_and_resumes_cleanly() {
    let channels = std::num::NonZeroU16::new(2).unwrap();
    let rate = std::num::NonZeroU32::new(8_000).unwrap();
    let (mixer, _samples) = rodio::mixer::mixer(channels, rate);
    let output = AacQueue::with_mixer_for_test(mixer, channels, rate);
    let (_, actor_channels) = PlaybackService::channels();
    let rx = actor_channels.snapshots.subscribe();
    let loader_calls = Arc::new(AtomicU64::new(0));
    let loader_called = Arc::new(tokio::sync::Notify::new());
    let loader: Loader = {
        let loader_calls = Arc::clone(&loader_calls);
        let loader_called = Arc::clone(&loader_called);
        Arc::new(move |id, _, _, _| {
            assert_eq!(id, FIRST);
            loader_calls.fetch_add(1, Ordering::Relaxed);
            loader_called.notify_one();
            Box::pin(std::future::pending())
        })
    };
    let mut actor = Actor::new(output, loader, actor_channels);
    let current = PlaybackEntry::new(1, FIRST);
    let remote = RangeSource::with_duration(
        reqwest::Client::new(),
        reqwest::Url::parse("http://127.0.0.1:1/expired").unwrap(),
        4096,
        Some(Duration::from_secs(180)),
    );
    actor.running = true;
    actor.paused = true;
    actor.current = Some(Slot {
        entry: current.clone(),
        at: Duration::from_secs(42),
        phase: Phase::Ready {
            ticket: QueuedAac::dummy_for_test(),
            audio: Audio::Remote(remote),
            duration: Some(Duration::from_secs(180)),
            loudness_lufs: LoudnessBits::default(),
            codec: Some(AudioCodec::Aac),
            bitrate_bps: Some(128_000),
            announced: true,
            _reader: None,
        },
        automatic: false,
        revisiting: None,
        authorized: None,
    });

    actor.suspend_current_slot();
    actor.publish();
    let snap = rx.borrow().clone();
    assert_eq!(snap.state, PlaybackServiceState::Paused);
    assert_eq!(snap.position, Duration::from_secs(42));
    assert_eq!(snap.duration, Some(Duration::from_secs(180)));
    assert_eq!(snap.active_codec, Some(AudioCodec::Aac));
    assert!(matches!(
        actor.current.as_ref().unwrap().phase,
        Phase::Suspended { audio: None, .. }
    ));

    // Seeking while suspended updates the parked position without failing.
    assert!(matches!(
        actor.apply(Action::Seek(current.id, Duration::from_secs(200))),
        Err(PlaybackServiceError::Position)
    ));
    actor
        .apply(Action::Seek(current.id, Duration::from_secs(75)))
        .unwrap();
    actor.publish();
    assert_eq!(rx.borrow().position, Duration::from_secs(75));

    // Resuming reloads the track from the updated position.
    actor.apply(Action::Resume).unwrap();
    let resumed = actor.current.as_ref().unwrap();
    assert_eq!(resumed.at, Duration::from_secs(75));
    assert!(matches!(resumed.phase, Phase::Loading(_, _)));
    assert!(!actor.paused);
    timeout(DEADLINE, loader_called.notified()).await.unwrap();
    assert_eq!(loader_calls.load(Ordering::Relaxed), 1);
    actor.reset();
}
