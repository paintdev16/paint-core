use std::process::{Command, Output};

use serde_json::Value;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const VIDEOS_FILTER: &str = "EgWKAQIQAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D";

#[cfg(feature = "native-youtube")]
#[tokio::test]
async fn native_play_help_describes_preview_and_explicit_live_mode() {
    let output = run(vec!["play".into(), "--help".into()]).await;
    assert!(output.status.success());
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("--live"));
    assert!(stdout.contains("--preview"));

    let output = run(
        ["play", "Kr4EQDVETuA", "--live", "--preview", "--at", "1:00"]
            .into_iter()
            .map(str::to_owned)
            .collect(),
    )
    .await;
    assert!(!output.status.success());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--preview reproduce desde el inicio")
    );
}

#[tokio::test]
async fn track_keeps_only_an_identifiable_official_video() {
    let server = MockServer::start().await;
    let mut panel: Value =
        serde_json::from_str(include_str!("fixtures/track-versions.json")).unwrap();
    let wrapper = &mut panel["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]
        ["watchNextTabbedResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]["musicQueueRenderer"]
        ["content"]["playlistPanelRenderer"]["contents"][0]["playlistPanelVideoWrapperRenderer"];
    wrapper["counterpart"] = serde_json::json!([]);
    wrapper["primaryRenderer"]["playlistPanelVideoRenderer"]["lengthText"] =
        serde_json::json!({"simpleText": "3:20"});
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(panel))
        .expect(2)
        .mount(&server)
        .await;

    let mut page: Value = serde_json::from_str(include_str!("fixtures/initial.json")).unwrap();
    let rows = page["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]
        ["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"]
        .as_array_mut()
        .unwrap();
    let template = rows[1].clone();
    let video = |id: &str, title: &str, artists: &str, media_type: &str| {
        let mut row = template.clone();
        let item = &mut row["musicResponsiveListItemRenderer"];
        item["playlistItemData"]["videoId"] = id.into();
        item["navigationEndpoint"] = serde_json::json!({"watchEndpoint": {
            "videoId": id, "watchEndpointMusicSupportedConfigs": {
                "watchEndpointMusicConfig": {"musicVideoType": media_type}
            }
        }});
        let columns = &mut item["flexColumns"];
        columns[0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["text"] =
            title.into();
        columns[1]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["text"] =
            artists.into();
        row
    };
    *rows = vec![
        video("demoCover01", "Pégate Más", "Lenny", "MUSIC_VIDEO_TYPE_UGC"),
        video(
            "GN4GFqNPwUk",
            "Pégate Más | Live",
            "Lenny",
            "MUSIC_VIDEO_TYPE_OMV",
        ),
        video(
            "Ob9dl7Sy2Cg",
            "Lenny - Pégate Más [4K]",
            "Lenny",
            "MUSIC_VIDEO_TYPE_OMV",
        ),
        video(
            "demoOther01",
            "Pégate Más (Official Video)",
            "Dyland & Lenny",
            "MUSIC_VIDEO_TYPE_OMV",
        ),
    ];
    let mut ambiguous = page.clone();
    ambiguous["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]["sectionListRenderer"]
        ["contents"][0]["musicShelfRenderer"]["contents"][1]["musicResponsiveListItemRenderer"]["flexColumns"]
        [0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["text"] =
        "Pégate Más".into();
    let search = || {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .and(|request: &wiremock::Request| {
                request.body_json::<Value>().is_ok_and(|body| {
                    body["query"] == "Pégate Más Lenny" && body["params"] == VIDEOS_FILTER
                })
            })
    };
    let verified = search()
        .respond_with(ResponseTemplate::new(200).set_body_json(page))
        .expect(1)
        .mount_as_scoped(&server)
        .await;

    let command = vec![
        "track".into(),
        "BtprzsSbQZ0".into(),
        "--at".into(),
        "1:00".into(),
        "--base-url".into(),
        server.uri(),
    ];
    let result = run(command.clone()).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "Canción | Pégate Más | Lenny | https://music.youtube.com/watch?v=BtprzsSbQZ0&t=60",
            "Video candidato | Lenny - Pégate Más [4K] | Lenny | https://music.youtube.com/watch?v=Ob9dl7Sy2Cg&t=60",
        ]
    );
    drop(verified);

    search()
        .respond_with(ResponseTemplate::new(200).set_body_json(ambiguous))
        .expect(1)
        .mount(&server)
        .await;
    let result = run(command).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert_eq!(
        stdout.trim_end(),
        "Canción | Pégate Más | Lenny | https://music.youtube.com/watch?v=BtprzsSbQZ0&t=60"
    );
}

#[tokio::test]
async fn searches_for_audio_when_an_official_video_has_no_linked_version() {
    let server = MockServer::start().await;
    let mut panel: Value =
        serde_json::from_str(include_str!("fixtures/track-versions.json")).unwrap();
    let video = &mut panel["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]
        ["watchNextTabbedResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]["musicQueueRenderer"]
        ["content"]["playlistPanelRenderer"]["contents"][1]["playlistPanelVideoWrapperRenderer"];
    video["counterpart"] = serde_json::json!([]);
    let selected = &mut video["primaryRenderer"]["playlistPanelVideoRenderer"];
    selected["title"] = serde_json::json!({"simpleText": "Pégate Más (Official Video)"});
    selected["lengthText"] = serde_json::json!({"simpleText": "3:30"});
    let album = |title: &str| {
        serde_json::json!({
            "text": title,
            "navigationEndpoint": {"browseEndpoint": {"browseEndpointContextSupportedConfigs":
                {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}}}}
        })
    };
    selected["longBylineText"]["runs"] = serde_json::json!([
        {"text": "Dyland & Lenny"}, {"text": " • "}, album("My World 2")
    ]);
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(panel))
        .expect(1)
        .mount(&server)
        .await;

    let mut songs: Value = serde_json::from_str(include_str!("fixtures/initial.json")).unwrap();
    let rows = songs["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]
        ["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"].as_array_mut().unwrap();
    let template = rows[1].clone();
    let row = |id: &str, title: &str, artist: &str, record: &str, length: &str, kind: &str| {
        let mut row = template.clone();
        let item = &mut row["musicResponsiveListItemRenderer"];
        item["playlistItemData"]["videoId"] = id.into();
        item["navigationEndpoint"] = serde_json::json!({"watchEndpoint": {
            "videoId": id,
            "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig": {"musicVideoType": kind}}
        }});
        item["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["text"] =
            title.into();
        let details = &mut item["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]["text"]
            ["runs"];
        details[0]["text"] = artist.into();
        details[2] = album(record);
        details[4] = serde_json::json!({"text": length});
        row
    };
    *rows = vec![
        row(
            "F4tlsPVrPwU",
            "Pégate Más",
            "Latin Band",
            "Covers",
            "3:20",
            "MUSIC_VIDEO_TYPE_ATV",
        ),
        row(
            "demoLong001",
            "Pégate Más",
            "Dyland & Lenny",
            "My World 2",
            "7:05",
            "MUSIC_VIDEO_TYPE_ATV",
        ),
        row(
            "demoRemix01",
            "Pégate Más (Remix)",
            "Dyland & Lenny",
            "My World 2",
            "3:29",
            "MUSIC_VIDEO_TYPE_ATV",
        ),
        row(
            "K-93EmrKMyA",
            "Pégate Más",
            "Dyland & Lenny",
            "Otro álbum",
            "3:29",
            "MUSIC_VIDEO_TYPE_ATV",
        ),
        row(
            "BtprzsSbQZ0",
            "Pégate Más",
            "Dyland & Lenny",
            "My World 2",
            "3:29",
            "MUSIC_VIDEO_TYPE_ATV",
        ),
        row(
            "Ob9dl7Sy2Cg",
            "Pégate Más",
            "Dyland & Lenny",
            "My World 2",
            "3:30",
            "MUSIC_VIDEO_TYPE_OMV",
        ),
    ];
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request.body_json::<Value>().is_ok_and(|body| {
                body["query"] == "Pégate Más Dyland & Lenny"
                    && body["params"] == "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D"
            })
        })
        .respond_with(ResponseTemplate::new(200).set_body_json(songs))
        .expect(1)
        .mount(&server)
        .await;

    let result = run(vec![
        "track".into(),
        "Ob9dl7Sy2Cg".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert!(stdout.contains("InnerTube no devolvió una versión vinculada."));
    assert!(stdout.contains(
        "Canción candidata | Pégate Más | Dyland & Lenny | https://music.youtube.com/watch?v=BtprzsSbQZ0"
    ));
    assert!(stdout.starts_with("Video | Pégate Más (Official Video) | Dyland & Lenny | https://music.youtube.com/watch?v=Ob9dl7Sy2Cg"));
    assert!(!stdout.contains("Latin Band"));
    assert!(!stdout.contains("demoLong001"));
    assert!(!stdout.contains("demoRemix01"));
    assert!(!stdout.contains("K-93EmrKMyA"));
    assert_eq!(stdout.matches("Ob9dl7Sy2Cg").count(), 1);
}

async fn run(arguments: Vec<String>) -> Output {
    tokio::task::spawn_blocking(move || {
        Command::new(env!("CARGO_BIN_EXE_paint-core"))
            .args(arguments)
            .output()
            .unwrap()
    })
    .await
    .unwrap()
}

#[tokio::test]
async fn track_refuses_to_open_a_missing_or_too_short_version() {
    let server = MockServer::start().await;
    let mut panel: Value =
        serde_json::from_str(include_str!("fixtures/track-versions.json")).unwrap();
    panel["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]["watchNextTabbedResultsRenderer"]
        ["tabs"][0]["tabRenderer"]["content"]["musicQueueRenderer"]["content"]["playlistPanelRenderer"]
        ["contents"][1]["playlistPanelVideoWrapperRenderer"]["counterpart"][0]["counterpartRenderer"]
        ["playlistPanelVideoRenderer"]["lengthText"] = serde_json::json!({"simpleText":"0:50"});
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(panel))
        .expect(2)
        .mount(&server)
        .await;
    for (id, target, error) in [
        (
            "demoSolo001",
            "video",
            "no hay una versión vinculada para abrir",
        ),
        (
            "Ob9dl7Sy2Cg",
            "song",
            "no hay un ajuste de tiempo para abrir la otra versión",
        ),
    ] {
        let output = run(vec![
            "track".into(),
            id.into(),
            "--at".into(),
            "1:00".into(),
            "--open".into(),
            target.into(),
            "--base-url".into(),
            server.uri(),
        ])
        .await;
        assert!(!output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(stderr.contains(error), "{stderr}");
    }
    assert_eq!(server.received_requests().await.unwrap().len(), 2);
}

#[tokio::test]
async fn track_uses_innertube_timing_to_switch_versions() {
    let server = MockServer::start().await;
    let mut panel: Value =
        serde_json::from_str(include_str!("fixtures/track-versions.json")).unwrap();
    let items = &mut panel["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]
        ["watchNextTabbedResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]["musicQueueRenderer"]
        ["content"]["playlistPanelRenderer"]["contents"];
    for (item, counterpart, primary_ms, other_ms) in [(0, 1, "0", "4000"), (1, 0, "4000", "0")] {
        items[item]["playlistPanelVideoWrapperRenderer"]["counterpart"][counterpart]["segmentMap"] = serde_json::json!({"segment":[{
            "primaryVideoStartTimeMilliseconds": primary_ms,
            "counterpartVideoStartTimeMilliseconds": other_ms
        }]});
    }
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(panel))
        .expect(5)
        .mount(&server)
        .await;

    let watch_link =
        "https://music.youtube.com/watch?v=Ob9dl7Sy2Cg&list=RDOb9dl7Sy2Cg&start_radio=1&t=64s";
    for (input, position, song_at, video_at) in [
        ("BtprzsSbQZ0", Some("1:00"), 60, 64),
        ("Ob9dl7Sy2Cg", Some("64"), 60, 64),
        ("Ob9dl7Sy2Cg", Some("0:02"), 0, 2),
        (watch_link, None, 60, 64),
        (watch_link, Some("1:00"), 56, 60),
    ] {
        let mut args = vec![
            "track".into(),
            input.into(),
            "--base-url".into(),
            server.uri(),
        ];
        if let Some(position) = position {
            args.extend(["--at".into(), position.into()]);
        }
        let output = run(args).await;
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let stdout = String::from_utf8(output.stdout).unwrap();
        assert!(
            stdout.contains(&format!(
                "https://music.youtube.com/watch?v=BtprzsSbQZ0&t={song_at}"
            )),
            "{stdout}"
        );
        assert!(
            stdout.contains(&format!(
                "https://music.youtube.com/watch?v=Ob9dl7Sy2Cg&t={video_at}"
            )),
            "{stdout}"
        );
    }
    for request in server.received_requests().await.unwrap().iter().skip(3) {
        assert_eq!(
            request.body_json::<Value>().unwrap()["videoId"],
            "Ob9dl7Sy2Cg"
        );
    }
}

#[tokio::test]
async fn track_without_a_timing_map_keeps_the_same_second_with_a_notice() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_str!("fixtures/track-versions.json"),
            "application/json",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let output = run(vec![
        "track".into(),
        "Ob9dl7Sy2Cg".into(),
        "--at".into(),
        "60".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        stdout.contains("https://music.youtube.com/watch?v=Ob9dl7Sy2Cg&t=60"),
        "{stdout}"
    );
    assert!(
        stdout.contains("https://music.youtube.com/watch?v=BtprzsSbQZ0&t=60"),
        "{stdout}"
    );
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("El desfase entre versiones está sin confirmar."),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
}

#[tokio::test]
async fn shows_only_versions_that_innertube_links_to_the_selected_id() {
    let server = MockServer::start().await;
    let mut panel: Value =
        serde_json::from_str(include_str!("fixtures/track-versions.json")).unwrap();
    panel["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]["watchNextTabbedResultsRenderer"]
        ["tabs"][0]["tabRenderer"]["content"]["musicQueueRenderer"]["content"]["playlistPanelRenderer"]
        ["contents"][2]["playlistPanelVideoRenderer"]["lengthText"] =
        serde_json::json!({"simpleText": "3:20"});
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/next"))
        .respond_with(ResponseTemplate::new(200).set_body_json(panel))
        .expect(3)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request.body_json::<Value>().is_ok_and(|body| {
                body["query"] == "Pégate Más Artista de prueba" && body["params"] == VIDEOS_FILTER
            })
        })
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    for id in ["BtprzsSbQZ0", "Ob9dl7Sy2Cg", "demoSolo001"] {
        let result = run(vec![
            "track".into(),
            id.into(),
            "--base-url".into(),
            server.uri(),
        ])
        .await;
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let stdout = String::from_utf8(result.stdout).unwrap();
        if id == "demoSolo001" {
            assert_eq!(
                stdout.trim_end(),
                "Canción | Pégate Más | Artista de prueba | https://music.youtube.com/watch?v=demoSolo001"
            );
        } else {
            assert_eq!(
                stdout.lines().collect::<Vec<_>>(),
                [
                    "Canción | Pégate Más | Lenny | https://music.youtube.com/watch?v=BtprzsSbQZ0",
                    "Video | Pégate Más | Dyland & Lenny | https://music.youtube.com/watch?v=Ob9dl7Sy2Cg",
                ]
            );
        }
        assert!(!stdout.contains("demoCover01"));
    }

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 4);
    for (request, id) in requests
        .iter()
        .filter(|request| request.url.path() == "/youtubei/v1/next")
        .zip(["BtprzsSbQZ0", "Ob9dl7Sy2Cg", "demoSolo001"])
    {
        let body: Value = request.body_json().unwrap();
        assert_eq!(body["videoId"], id);
        assert_eq!(body["isAudioOnly"], true);
        assert_eq!(body["enablePersistentPlaylistPanel"], true);
        assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
        assert!(!request.headers.contains_key("authorization"));
        assert!(!request.headers.contains_key("cookie"));
    }
}

#[tokio::test]
async fn shows_audio_and_official_videos_without_pairing_different_artists() {
    let server = MockServer::start().await;
    let mut songs: Value = serde_json::from_str(include_str!("fixtures/initial.json")).unwrap();
    let results = &mut songs["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]
        ["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"];
    let original = results[1].clone();
    let row = |id: &str, title: &str, artist: &str, kind: &str| {
        let mut item = original.clone();
        let row = &mut item["musicResponsiveListItemRenderer"];
        row["playlistItemData"]["videoId"] = id.into();
        let columns = &mut row["flexColumns"];
        let title_run =
            &mut columns[0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0];
        title_run["text"] = title.into();
        title_run["navigationEndpoint"] = serde_json::json!({"watchEndpoint": {
            "videoId": id,
            "watchEndpointMusicSupportedConfigs": {"watchEndpointMusicConfig": {"musicVideoType": kind}}
        }});
        columns[1]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["text"] =
            artist.into();
        item
    };
    results.as_array_mut().unwrap().push(row(
        "BtprzsSbQZ0",
        "Pégate Más",
        "Lenny",
        "MUSIC_VIDEO_TYPE_ATV",
    ));
    for id in ["demoAlt0001", "demoAlt0002"] {
        results.as_array_mut().unwrap().push(row(
            id,
            "Tema compartido",
            "Artista de prueba",
            "MUSIC_VIDEO_TYPE_ATV",
        ));
    }
    let mut linked_in_row = row(
        "demoVideo01",
        "Canción de prueba (Official Video)",
        "Artista de prueba",
        "MUSIC_VIDEO_TYPE_OMV",
    );
    let music_row = &mut linked_in_row["musicResponsiveListItemRenderer"];
    music_row["playlistItemData"] = Value::Null;
    let endpoint = &mut music_row["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"]
        ["runs"][0]["navigationEndpoint"];
    music_row["navigationEndpoint"] = std::mem::take(endpoint);
    let mut videos = songs.clone();
    videos["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]["sectionListRenderer"]
        ["contents"][0]["musicShelfRenderer"]["contents"] = Value::Array(vec![
        linked_in_row,
        row(
            "demoCover01",
            "Canción de prueba (Official Video)",
            "Artista de prueba",
            "MUSIC_VIDEO_TYPE_UGC",
        ),
        row(
            "Ob9dl7Sy2Cg",
            "Pégate Más (Official Videoclip)",
            "Dyland & Lenny",
            "MUSIC_VIDEO_TYPE_OMV",
        ),
        row(
            "demoClip003",
            "Tema compartido",
            "Artista de prueba",
            "MUSIC_VIDEO_TYPE_OMV",
        ),
    ]);
    for (body, params) in [
        (songs, "EgWKAQIIAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D"),
        (videos, VIDEOS_FILTER),
    ] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .and(move |request: &wiremock::Request| {
                request
                    .body_json::<Value>()
                    .is_ok_and(|body| body["params"] == params)
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(body))
            .expect(2)
            .mount(&server)
            .await;
    }
    let command = vec![
        "search".into(),
        "Pégate Más".into(),
        "--base-url".into(),
        server.uri(),
    ];
    let result = run(command.clone()).await;
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let stdout = String::from_utf8(result.stdout).unwrap();
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "Página 1",
            "Canción de prueba | Artista de prueba | demoTrack01",
            "Pégate Más | Lenny | BtprzsSbQZ0",
            "Tema compartido | Artista de prueba | demoAlt0001",
            "Tema compartido | Artista de prueba | demoAlt0002",
            "Videoclips oficiales encontrados",
            "Canción de prueba (Official Video) | Artista de prueba | https://music.youtube.com/watch?v=demoVideo01",
            "Pégate Más (Official Videoclip) | Dyland & Lenny | https://music.youtube.com/watch?v=Ob9dl7Sy2Cg",
            "Tema compartido | Artista de prueba | https://music.youtube.com/watch?v=demoClip003",
        ]
    );

    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body.get("continuation").is_some())
        })
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let result = run([command, vec!["--next".into()]].concat()).await;
    assert!(!result.status.success());
    assert!(String::from_utf8_lossy(&result.stderr).contains("HTTP 503"));
    assert_eq!(String::from_utf8(result.stdout).unwrap(), stdout);
}

#[tokio::test]
async fn rejects_the_removed_manual_client_version_flag() {
    let output = run(vec![
        "search".into(),
        " ".into(),
        "--live".into(),
        "--client-version".into(),
        "1.test".into(),
    ])
    .await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("opción desconocida"), "{stderr}");
    assert!(!stderr.contains("--client-version"), "{stderr}");
}

#[tokio::test]
async fn opens_an_album_found_by_search() {
    let server = MockServer::start().await;
    for (route, fixture) in [
        (
            "/youtubei/v1/search",
            include_str!("fixtures/album-search.json"),
        ),
        ("/youtubei/v1/browse", include_str!("fixtures/album.json")),
    ] {
        Mock::given(method("POST"))
            .and(path(route))
            .respond_with(ResponseTemplate::new(200).set_body_raw(fixture, "application/json"))
            .expect(1)
            .mount(&server)
            .await;
    }

    let search = run(vec![
        "search-albums".into(),
        "Álbum de prueba".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(
        search.status.success(),
        "{}",
        String::from_utf8_lossy(&search.stderr)
    );
    let results = String::from_utf8(search.stdout).unwrap();
    let row = results
        .lines()
        .find(|line| line.starts_with("Álbum de prueba | "))
        .unwrap();
    let (label, id) = row.rsplit_once(" | ").unwrap();
    assert_eq!(label, "Álbum de prueba | Artista del álbum");
    assert_eq!(id, "MPREbTestAlbum");
    assert!(!results.contains("Audiolibro"));
    assert!(!results.contains("Álbum sin ID válido"));
    assert!(!results.contains("ignored-first-page-cursor"));

    let detail = run(vec![
        "album".into(),
        id.into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(
        detail.status.success(),
        "{}",
        String::from_utf8_lossy(&detail.stderr)
    );
    let details = String::from_utf8(detail.stdout).unwrap();
    assert!(details.contains("Primera canción | Artista del álbum | demoTrack01"));
    println!("{results}\n{details}");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    let search_body: Value = requests[0].body_json().unwrap();
    let detail_body: Value = requests[1].body_json().unwrap();
    assert_eq!(search_body["query"], "Álbum de prueba");
    assert_eq!(
        search_body["params"],
        "EgWKAQIYAWoQEAMQBBAJEAoQBRAREBAQFQ%3D%3D"
    );
    assert_eq!(detail_body["browseId"], id);
    assert_eq!(search_body["context"], detail_body["context"]);
}

#[tokio::test]
async fn prints_an_empty_album_search_as_success() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;
    let result = run(vec![
        "search-albums".into(),
        "sin coincidencias".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(result.status.success());
    assert!(String::from_utf8_lossy(&result.stdout).contains("Sin álbumes"));
}

#[tokio::test]
async fn prints_album_details_using_the_anonymous_browse_contract() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/album.json"), "application/json"),
        )
        .expect(1)
        .mount(&server)
        .await;

    let output = run(vec![
        "album".into(),
        "MPREbTestAlbum".into(),
        "--base-url".into(),
        server.uri(),
        "--language".into(),
        "es".into(),
        "--region".into(),
        "PE".into(),
    ])
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(stdout.contains("Álbum de prueba"));
    assert!(stdout.contains("Primera canción | Artista del álbum | demoTrack01"));
    assert!(stdout.contains("Segunda canción | Artista invitada | demoTrack02"));
    println!("{stdout}");

    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    let body: Value = requests[0].body_json().unwrap();
    assert_eq!(body["browseId"], "MPREbTestAlbum");
    assert_eq!(body["context"]["client"]["clientName"], "WEB_REMIX");
    assert_eq!(body["context"]["client"]["hl"], "es");
    assert_eq!(body["context"]["client"]["gl"], "PE");
    assert!(body.get("query").is_none());
    assert!(!requests[0].headers.contains_key("authorization"));
    assert!(!requests[0].headers.contains_key("cookie"));
}

#[tokio::test]
async fn rejects_non_album_ids_before_contacting_the_server() {
    let server = MockServer::start().await;
    let output = run(vec![
        "album".into(),
        "VLNotAnAlbum".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("ID de álbum"));
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn rejects_an_incompatible_album_response() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/browse"))
        .respond_with(ResponseTemplate::new(200).set_body_raw(
            include_str!("fixtures/unsupported.json"),
            "application/json",
        ))
        .expect(1)
        .mount(&server)
        .await;
    let output = run(vec![
        "album".into(),
        "MPREbTestAlbum".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("formato de álbum"));
}

#[tokio::test]
async fn prints_results_from_two_pages_and_preserves_accents() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body["params"] == VIDEOS_FILTER)
        })
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let initial: Value = serde_json::from_str(include_str!("fixtures/initial.json")).unwrap();
    let mut second: Value = serde_json::from_str(include_str!("fixtures/next.json")).unwrap();
    let original = initial["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]
        ["content"]["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"][1]
        .clone();
    let mut different_version = original.clone();
    different_version["musicResponsiveListItemRenderer"]["playlistItemData"]["videoId"] =
        "demoTrack03".into();
    let rows = second["onResponseReceivedActions"][0]["appendContinuationItemsAction"]
        ["continuationItems"].as_array_mut().unwrap();
    rows.insert(0, original);
    rows.push(different_version);
    for (fixture, key) in [(initial, "query"), (second, "continuation")] {
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .and(move |request: &wiremock::Request| {
                request
                    .body_json::<Value>()
                    .is_ok_and(|body| body.get(key).is_some() && body["params"] != VIDEOS_FILTER)
            })
            .respond_with(ResponseTemplate::new(200).set_body_json(fixture))
            .expect(1)
            .mount(&server)
            .await;
    }
    let output = run(vec![
        "search".into(),
        "Canción".into(),
        "--next".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8(output.stdout).unwrap();
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("No se pudieron consultar los videoclips")
    );
    assert_eq!(
        stdout.lines().collect::<Vec<_>>(),
        [
            "Página 1",
            "Canción de prueba | Artista de prueba | demoTrack01",
            "Página 2",
            "Segunda canción | Segundo artista | demoTrack02",
            "Canción de prueba | Artista de prueba | demoTrack03",
        ]
    );
    println!("{stdout}");
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 3);
    assert_eq!(
        requests[0].body_json::<Value>().unwrap()["query"],
        "Canción"
    );
}

#[tokio::test]
async fn next_skips_additional_request_when_there_is_no_cursor() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .expect(2)
        .mount(&server)
        .await;
    let output = run(vec![
        "search".into(),
        "test".into(),
        "--next".into(),
        "--base-url".into(),
        server.uri(),
    ])
    .await;
    assert!(output.status.success());
    assert!(String::from_utf8_lossy(&output.stdout).contains("Sin resultados"));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests.iter().all(|request| {
        let body: Value = request.body_json().unwrap();
        body.get("continuation").is_none()
    }));
}

#[tokio::test]
async fn diagnostics_writes_a_sanitized_json_line_without_changing_results() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_raw(include_str!("fixtures/empty.json"), "application/json"),
        )
        .expect(4)
        .mount(&server)
        .await;
    let mut args = vec![
        "search".into(),
        "consulta privada".into(),
        "--base-url".into(),
        server.uri(),
    ];
    let plain = run(args.clone()).await;
    assert!(plain.status.success());
    assert!(plain.stderr.is_empty());
    args.push("--diagnostics".into());
    let output = run(args).await;
    assert!(output.status.success());
    assert_eq!(output.stdout, plain.stdout);
    let stderr = String::from_utf8(output.stderr).unwrap();
    let report: Value = serde_json::from_str(stderr.trim()).unwrap();
    assert_eq!(report["schema_version"], 1);
    assert_eq!(report["operations"]["search"]["http"]["completed"], 2);
    assert_eq!(report["operations"]["songs"]["http"]["completed"], 1);
    assert_eq!(report["operations"]["videos"]["http"]["completed"], 1);
    assert_eq!(report["operations"]["pagination"]["http"]["completed"], 0);
    assert!(report["command_elapsed"]["nanos"].is_u64());
    assert!(!stderr.contains("consulta privada"));
    assert!(!stderr.contains(&server.uri()));
}

#[tokio::test]
async fn diagnostics_keeps_the_exit_code_and_reports_a_failed_request() {
    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body["params"] != VIDEOS_FILTER)
        })
        .respond_with(ResponseTemplate::new(503))
        .expect(1)
        .mount(&server)
        .await;
    let output = run(vec![
        "search".into(),
        "consulta privada".into(),
        "--base-url".into(),
        server.uri(),
        "--diagnostics".into(),
    ])
    .await;
    assert!(!output.status.success());
    assert!(output.stdout.is_empty());
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(stderr.contains("HTTP 503"));
    let report: Value = serde_json::from_str(stderr.lines().last().unwrap()).unwrap();
    assert_eq!(report["operations"]["songs"]["http"]["http_errors"], 1);
    assert_eq!(report["operations"]["songs"]["http"]["completed"], 1);
    assert_eq!(report["operations"]["pagination"]["http"]["completed"], 0);
}

#[tokio::test]
async fn pagination_runs_while_the_video_lookup_is_still_pending() {
    use std::{sync::Arc, time::Duration};
    use tokio::sync::Notify;

    let server = MockServer::start().await;
    let song_started = Arc::new(Notify::new());
    let video_started = Arc::new(Notify::new());
    let page_started = Arc::new(Notify::new());
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body["params"] == VIDEOS_FILTER)
        })
        .respond_with({
            let started = video_started.clone();
            move |_: &wiremock::Request| {
                started.notify_one();
                ResponseTemplate::new(200)
                    .set_body_raw(include_str!("fixtures/empty.json"), "application/json")
                    .set_delay(Duration::from_millis(2100))
            }
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body.get("continuation").is_some())
        })
        .respond_with({
            let started = page_started.clone();
            move |_: &wiremock::Request| {
                started.notify_one();
                ResponseTemplate::new(200)
                    .set_body_raw(include_str!("fixtures/next.json"), "application/json")
            }
        })
        .expect(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path("/youtubei/v1/search"))
        .and(|request: &wiremock::Request| {
            request
                .body_json::<Value>()
                .is_ok_and(|body| body.get("query").is_some() && body["params"] != VIDEOS_FILTER)
        })
        .respond_with({
            let started = song_started.clone();
            move |_: &wiremock::Request| {
                started.notify_one();
                ResponseTemplate::new(200)
                    .set_body_raw(include_str!("fixtures/initial.json"), "application/json")
                    .set_delay(Duration::from_millis(1100))
            }
        })
        .expect(1)
        .mount(&server)
        .await;

    let cli = tokio::spawn(run(vec![
        "search".into(),
        "Canción".into(),
        "--base-url".into(),
        server.uri(),
        "--next".into(),
        "--diagnostics".into(),
    ]));
    tokio::time::timeout(Duration::from_secs(5), song_started.notified())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_millis(650), video_started.notified())
        .await
        .expect("videos should not wait for songs");
    tokio::time::timeout(Duration::from_millis(1750), page_started.notified())
        .await
        .expect("pagination should not wait for videos");
    let output = cli.await.unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(String::from_utf8_lossy(&output.stdout).contains("Página 2"));
    let report: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(report["operations"]["pagination"]["http"]["completed"], 1);
}

#[tokio::test]
async fn missing_mode_prints_help_to_stderr() {
    let output = run(vec!["search".into(), "test".into()]).await;
    assert!(!output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("--base-url"));
    assert!(stderr.contains("--live"));
}
