use std::num::NonZeroUsize;

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use paint_core::{OfflineDownloadCandidate, OfflineMediaStore};

#[tokio::test]
async fn downloads_media_to_persistent_store_and_reopens_it() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/episode.mp3"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "audio/mpeg")
                .set_body_bytes(b"audio payload".to_vec()),
        )
        .expect(1)
        .mount(&server)
        .await;
    let directory = std::env::temp_dir().join(format!("paint-offline-{}", uuid_suffix()));
    let limit = NonZeroUsize::new(1024).unwrap();

    let store = OfflineMediaStore::open(&directory, limit).unwrap();
    let item = store
        .download("episode-1", &format!("{}/episode.mp3", server.uri()))
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(store.path_for("episode-1").unwrap()).unwrap(),
        b"audio payload"
    );
    drop(store);

    let reopened = OfflineMediaStore::open(&directory, limit).unwrap();
    assert_eq!(reopened.get("episode-1").unwrap(), item);
    assert_eq!(reopened.list().len(), 1);
    reopened.remove("episode-1").unwrap();
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn offline_store_rejects_oversized_download_without_keeping_partial_files() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/large.mp3"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(vec![7; 128]))
        .expect(1)
        .mount(&server)
        .await;
    let directory = std::env::temp_dir().join(format!("paint-offline-large-{}", uuid_suffix()));
    let store = OfflineMediaStore::open(&directory, NonZeroUsize::new(64).unwrap()).unwrap();

    assert!(
        store
            .download("large", &format!("{}/large.mp3", server.uri()))
            .await
            .is_err()
    );
    assert!(store.list().is_empty());
    assert_eq!(std::fs::read_dir(&directory).unwrap().count(), 0);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn offline_store_rejects_unsafe_urls_and_redirects() {
    let server = MockServer::start().await;
    let directory = std::env::temp_dir().join(format!("paint-offline-url-{}", uuid_suffix()));
    let store = OfflineMediaStore::open(&directory, NonZeroUsize::new(128).unwrap()).unwrap();
    for invalid in ["file:///etc/passwd", "https://user@example.com/audio.mp3"] {
        assert!(store.download("invalid", invalid).await.is_err());
    }
    Mock::given(method("GET"))
        .and(path("/redirect"))
        .respond_with(
            ResponseTemplate::new(302).insert_header("location", format!("{}/audio", server.uri())),
        )
        .expect(1)
        .mount(&server)
        .await;
    assert!(
        store
            .download("redirect", &format!("{}/redirect", server.uri()))
            .await
            .is_err()
    );
    assert_eq!(server.received_requests().await.unwrap().len(), 1);
    std::fs::remove_dir_all(directory).unwrap();
}

#[tokio::test]
async fn smart_download_sync_keeps_manual_items_and_refreshes_the_selected_set() {
    let server = MockServer::start().await;
    for episode in ["one", "two", "three"] {
        Mock::given(method("GET"))
            .and(path(format!("/{episode}")))
            .respond_with(ResponseTemplate::new(200).set_body_bytes(episode.as_bytes().to_vec()))
            .mount(&server)
            .await;
    }
    let directory = std::env::temp_dir().join(format!("paint-offline-smart-{}", uuid_suffix()));
    let store = OfflineMediaStore::open(&directory, NonZeroUsize::new(1024).unwrap()).unwrap();
    store
        .download("manual", &format!("{}/one", server.uri()))
        .await
        .unwrap();
    let first = [
        candidate(&server, "auto-one"),
        candidate(&server, "auto-two"),
    ];
    store.synchronize_smart_downloads(&first, 2).await.unwrap();

    let refreshed = [
        candidate(&server, "auto-two"),
        candidate(&server, "auto-three"),
    ];
    let synced = store
        .synchronize_smart_downloads(&refreshed, 2)
        .await
        .unwrap();
    assert_eq!(synced.len(), 2);
    assert!(store.get("manual").is_some());
    assert!(store.get("auto-one").is_none());
    assert!(store.get("auto-two").unwrap().automatic);
    assert!(store.get("auto-three").is_some());
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn store_bytes_accepts_an_sdk_resolved_audio_source_for_offline_use() {
    let directory = std::env::temp_dir().join(format!("paint-offline-bytes-{}", uuid_suffix()));
    let store = OfflineMediaStore::open(&directory, NonZeroUsize::new(64).unwrap()).unwrap();
    let item = store
        .save_bytes("track-local", b"aac payload", Some("audio/aac"))
        .unwrap();
    assert_eq!(item.content_type.as_deref(), Some("audio/aac"));
    assert_eq!(
        std::fs::read(store.path_for("track-local").unwrap()).unwrap(),
        b"aac payload"
    );
    std::fs::remove_dir_all(directory).unwrap();
}

#[cfg(feature = "native-youtube")]
#[tokio::test]
async fn youtube_offline_download_rejects_invalid_video_id_before_network() {
    let directory = std::env::temp_dir().join(format!("paint-offline-yt-{}", uuid_suffix()));
    let store = OfflineMediaStore::open(&directory, NonZeroUsize::new(64).unwrap()).unwrap();
    assert!(matches!(
        store.download_youtube_music("bad").await,
        Err(paint_core::OfflineMediaError::InvalidId)
    ));
    std::fs::remove_dir_all(directory).unwrap();
}

#[test]
fn offline_store_rejects_index_paths_that_escape_the_store() {
    let directory = std::env::temp_dir().join(format!("paint-offline-index-{}", uuid_suffix()));
    std::fs::create_dir_all(&directory).unwrap();
    std::fs::write(
        directory.join("index.json"),
        r#"{"episode":{"media_id":"episode","file_name":"..","bytes":1,"content_type":null}}"#,
    )
    .unwrap();
    assert!(OfflineMediaStore::open(&directory, NonZeroUsize::new(128).unwrap()).is_err());
    std::fs::remove_dir_all(directory).unwrap();
}

fn candidate(server: &MockServer, id: &str) -> OfflineDownloadCandidate {
    let path = id.strip_prefix("auto-").unwrap();
    OfflineDownloadCandidate::new(id, format!("{}/{path}", server.uri()))
}

#[test]
fn detects_same_length_damage_after_reopen_and_repairs_truncation() {
    let dir = std::env::temp_dir().join(format!("paint-damage-{}", uuid_suffix()));
    let limit = NonZeroUsize::new(4).unwrap();
    let store = OfflineMediaStore::open(&dir, limit).unwrap();
    let item = store.save_bytes("song", b"abcd", None).unwrap();
    drop(store);
    let path = dir.join(&item.file_name);
    std::fs::write(&path, b"abce").unwrap();
    let store = OfflineMediaStore::open(&dir, limit).unwrap();
    assert!(store.path_for("song").is_none());
    assert!(matches!(
        store.read_verified("song"),
        Err(paint_core::OfflineMediaError::Corrupt)
    ));
    assert!(matches!(
        store.read_verified("unknown"),
        Err(paint_core::OfflineMediaError::NotFound)
    ));
    std::fs::write(dir.join(format!("{}.part", item.file_name)), b"x").unwrap();
    for damage in [b"abce".as_slice(), b"a", b""] {
        std::fs::write(&path, damage).unwrap();
        store.save_bytes("song", b"abcd", None).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), b"abcd");
        assert_eq!(store.read_verified("song").unwrap(), b"abcd");
    }
    std::fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn smart_sync_repairs_corrupt_and_missing_downloads() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/one"))
        .respond_with(ResponseTemplate::new(200).set_body_bytes(b"good".to_vec()))
        .expect(3)
        .mount(&server)
        .await;
    let dir = std::env::temp_dir().join(format!("paint-resync-{}", uuid_suffix()));
    let store = OfflineMediaStore::open(&dir, NonZeroUsize::new(4).unwrap()).unwrap();
    let set = [candidate(&server, "auto-one")];
    store.synchronize_smart_downloads(&set, 1).await.unwrap();
    let path = store.path_for("auto-one").unwrap();
    std::fs::write(&path, b"oops").unwrap();
    store.synchronize_smart_downloads(&set, 1).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"good");
    std::fs::remove_file(&path).unwrap();
    store.synchronize_smart_downloads(&set, 1).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"good");
    std::fs::remove_dir_all(dir).unwrap();
}

fn uuid_suffix() -> String {
    format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    )
}

#[test]
fn exports_verified_collection_with_lyrics_cover_manifest_and_transcoder_hook() {
    use paint_core::{
        AudioTranscoder, ExportFormat, ExportItem, LyricLine, OfflineMediaError, SongLyrics,
        TrackExportMetadata,
    };

    const WAV: &[u8] = include_bytes!("fixtures/tone.wav");
    struct StubEncoder;
    impl AudioTranscoder for StubEncoder {
        fn transcode(
            &self,
            input: &[u8],
            format: ExportFormat,
            _metadata: &TrackExportMetadata,
        ) -> Result<Vec<u8>, OfflineMediaError> {
            let mut out = format!("{format:?}:").into_bytes();
            out.extend_from_slice(&input[..input.len().min(8)]);
            Ok(out)
        }
    }

    let suffix = uuid_suffix();
    let store_dir = std::env::temp_dir().join(format!("paint-exp-store-{suffix}"));
    let out_dir = std::env::temp_dir().join(format!("paint-exp-out-{suffix}"));
    let store =
        OfflineMediaStore::open(&store_dir, NonZeroUsize::new(WAV.len() * 2).unwrap()).unwrap();
    store.save_bytes("track-1", WAV, Some("audio/wav")).unwrap();

    let items = [ExportItem {
        media_id: "track-1".into(),
        metadata: TrackExportMetadata {
            title: "Mi: Canción?".into(),
            artists: vec!["Artista".into()],
            album: Some("Álbum".into()),
            track_number: Some(1),
            cover_art: Some(vec![0xFF, 0xD8, 0xFF, 0xE0]),
            cover_mime: Some("image/jpeg".into()),
            lyrics: Some(SongLyrics {
                source: None,
                plain_text: Some("Hola".into()),
                lines: vec![LyricLine {
                    start_ms: 1_250,
                    text: "Hola".into(),
                }],
                word_synced_lines: Vec::new(),
                romanized_lines: Vec::new(),
                translated_lines: Vec::new(),
                translation_language: None,
            }),
        },
    }];

    // Export as WAV (native, no transcoder required) with embedded LIST/INFO tags.
    let report = store
        .export_collection(&out_dir, "Mi Playlist", &items, ExportFormat::Wav, None)
        .unwrap();
    assert_eq!(report.items.len(), 1);
    assert!(report.manifest_path.exists());
    assert!(report.items[0].audio_path.exists());
    let exported_wav = std::fs::read(&report.items[0].audio_path).unwrap();
    assert!(exported_wav.len() > WAV.len());
    assert!(exported_wav.windows(4).any(|w| w == b"INFO"));
    assert!(exported_wav.windows(4).any(|w| w == b"INAM"));
    let lrc_path = report.items[0].lyrics_path.as_ref().unwrap();
    assert_eq!(
        std::fs::read_to_string(lrc_path).unwrap(),
        "[00:01.25]Hola\n"
    );
    assert!(report.items[0].cover_path.as_ref().unwrap().exists());

    #[cfg(feature = "local-playback")]
    {
        let mut opus_items = items.clone();
        // A cover this size makes the OpusTags packet span multiple Ogg pages.
        opus_items[0].metadata.cover_art = Some(vec![0xA5; 100_000]);
        let opus = store
            .export_collection(&out_dir, "Opus", &opus_items, ExportFormat::Opus, None)
            .unwrap();
        let bytes = std::fs::read(&opus.items[0].audio_path).unwrap();
        let mut reader = opus_pure::OggOpusReader::new_strict(bytes.as_slice()).unwrap();
        assert_eq!(reader.tags().get("TITLE"), Some("Mi: Canción?"));
        assert_eq!(reader.tags().get("LYRICS"), Some("[00:01.25]Hola\n"));
        assert!(reader.tags().get("METADATA_BLOCK_PICTURE").unwrap().len() > 100_000);
        let mut decoder = reader.head().decoder(48_000).unwrap();
        let channels = usize::from(reader.head().channel_count);
        let mut buffer = vec![0.0; opus_pure::MAX_PACKET_SAMPLES * channels];
        let mut has_audio = false;
        for packet in reader.packets() {
            let packet = packet.unwrap();
            let frames = decoder
                .decode(&packet.data, opus_pure::MAX_PACKET_SAMPLES, &mut buffer)
                .unwrap();
            has_audio |= buffer[..frames * channels].iter().any(|s| s.abs() > 0.001);
        }
        assert!(has_audio);

        let mp3 = store
            .export_collection(&out_dir, "Mp3", &items, ExportFormat::Mp3, None)
            .unwrap();
        let bytes = std::fs::read(&mp3.items[0].audio_path).unwrap();
        assert_eq!(&bytes[..3], b"ID3");
        let mut decoder = rodio::Decoder::try_from(std::io::Cursor::new(bytes)).unwrap();
        assert!(decoder.any(|sample| sample.abs() > 0.001));
    }

    // With a transcoder hook, MP3 receives embedded ID3v2.3 tags, cover art and lyrics.
    let mp3_report = store
        .export_collection(
            &out_dir,
            "Mp3",
            &items,
            ExportFormat::Mp3,
            Some(&StubEncoder),
        )
        .unwrap();
    let exported_mp3 = std::fs::read(&mp3_report.items[0].audio_path).unwrap();
    assert_eq!(&exported_mp3[0..3], b"ID3");
    assert!(exported_mp3.windows(4).any(|w| w == b"TIT2"));
    assert!(exported_mp3.windows(4).any(|w| w == b"APIC"));
    assert!(exported_mp3.windows(4).any(|w| w == b"USLT"));

    // With a transcoder hook, Opus and MP3 export cleanly.
    let opus_report = store
        .export_collection(
            &out_dir,
            "Opus",
            &items,
            ExportFormat::Opus,
            Some(&StubEncoder),
        )
        .unwrap();
    assert_eq!(
        std::fs::read(&opus_report.items[0].audio_path).unwrap(),
        [b"Opus:".as_slice(), &WAV[..8]].concat()
    );

    // Corrupting the offline file must block export.
    let stored_path = store.path_for("track-1").unwrap();
    std::fs::write(&stored_path, b"corrupted").unwrap();
    assert!(matches!(
        store.export_collection(&out_dir, "Bad", &items, ExportFormat::Wav, None),
        Err(OfflineMediaError::Corrupt)
    ));

    std::fs::remove_dir_all(store_dir).unwrap();
    std::fs::remove_dir_all(out_dir).unwrap();
}
