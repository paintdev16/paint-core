use paint_core::MusicLink;

#[test]
fn music_links_round_trip_for_catalog_entries() {
    for (url, expected) in [
        (
            "https://music.youtube.com/watch?v=demoTrack01&t=64",
            MusicLink::Track {
                video_id: "demoTrack01".into(),
                start_seconds: Some(64),
            },
        ),
        (
            "https://music.youtube.com/playlist?list=PLexample",
            MusicLink::Playlist {
                playlist_id: "PLexample".into(),
            },
        ),
        (
            "https://music.youtube.com/browse/MPREbTestAlbum",
            MusicLink::Album {
                browse_id: "MPREbTestAlbum".into(),
            },
        ),
        (
            "https://music.youtube.com/browse/OLAK5uy_ExampleAlbum",
            MusicLink::Album {
                browse_id: "OLAK5uy_ExampleAlbum".into(),
            },
        ),
        (
            "https://music.youtube.com/channel/UCExample",
            MusicLink::Artist {
                browse_id: "UCExample".into(),
            },
        ),
    ] {
        assert_eq!(MusicLink::parse(url).unwrap(), expected);
        assert_eq!(expected.to_url().unwrap(), url);
    }
}

#[test]
fn music_links_reject_unsupported_origins_and_ambiguous_parameters() {
    for url in [
        "https://example.com/watch?v=demoTrack01",
        "http://music.youtube.com/watch?v=demoTrack01",
        "https://user@music.youtube.com/watch?v=demoTrack01",
        "https://music.youtube.com/watch?v=demoTrack01&v=demoTrack02",
        "https://music.youtube.com/watch?v=demoTrack01&t=1&t=2",
        "https://music.youtube.com/watch?v=demoTrack01&t=4294967296",
        "https://music.youtube.com/browse/MPREbTestAlbum/extra",
        "https://music.youtube.com/browse/MPR",
    ] {
        assert!(MusicLink::parse(url).is_err(), "{url}");
    }
    assert!(
        MusicLink::Playlist {
            playlist_id: "PLbad&v=malicious".into()
        }
        .to_url()
        .is_err()
    );
}
