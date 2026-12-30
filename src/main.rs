use std::collections::HashSet;
use std::env;
use std::process::ExitCode;
use std::time::{Duration, Instant};

use paint_core::{
    ClientConfig, ClientContext, ClientDiagnostics, Error, MUSIC_ORIGIN, SearchPage, Track,
    TrackVersion, TrackVersionKind, TrackVersions,
};

#[cfg(feature = "native-youtube")]
mod native_cli;
mod playback;
mod version_matching;
mod web_client;
mod web_version_cache;
use playback::{
    AlignmentNote, fallback_position, parse_position_seconds, parse_track_input, playback_url,
    watch_url,
};
use web_client::{CommandClient, VersionSource};

const USAGE: &str = r#"Uso
  paint-core search "consulta" --base-url <http://127.0.0.1:PUERTO>
  paint-core search "consulta" --live
  paint-core track <ID-o-enlace-de-YouTube-Music> --live
  paint-core play <ID-o-enlace-de-YouTube-Music> [<ID-o-enlace> ...] --live [--preview] [--at <tiempo>]
  paint-core track <ID-o-enlace-de-YouTube-Music> --base-url <http://127.0.0.1:PUERTO>
  paint-core search-albums "consulta" --base-url <http://127.0.0.1:PUERTO>
  paint-core album <ID-de-álbum> --base-url <http://127.0.0.1:PUERTO>

Opciones
  --next             Solicita una página adicional de canciones.
  --at <tiempo>      Posición de track, en segundos o m:ss. Tiene prioridad sobre t del enlace.
  --open <versión>   Abre song o video en YouTube Music.
  --language <valor> Idioma de la respuesta. Valor inicial es.
  --region <valor>   Región de la respuesta. Valor inicial PE.
  --diagnostics     Escribe el informe local en una línea JSON por stderr.
"#;

#[tokio::main(flavor = "current_thread")]
async fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    match args.next().as_deref() {
        Some("--help" | "-h") | None => {
            print!("{USAGE}");
            ExitCode::SUCCESS
        }
        Some("search") => run_command(Operation::Search, args).await,
        Some("track") => run_command(Operation::Track, args).await,
        #[cfg(feature = "native-youtube")]
        Some("play") => native_cli::run(args).await,
        #[cfg(not(feature = "native-youtube"))]
        Some("play") => usage_error("play requiere compilar con --features native-youtube"),
        Some("search-albums") => run_command(Operation::SearchAlbums, args).await,
        Some("album") => run_command(Operation::Album, args).await,
        Some(_) => usage_error("comando desconocido"),
    }
}

async fn run_command(operation: Operation, args: impl Iterator<Item = String>) -> ExitCode {
    let started = Instant::now();
    let (command, config) = match Command::parse(operation, args) {
        Ok(parsed) => parsed,
        Err(message) => return usage_error(message),
    };
    let version_cache = command.live.then(web_version_cache::default_path).flatten();
    let cached_version = version_cache.as_deref().and_then(web_version_cache::load);
    let mut client = match command.connect(config, cached_version).await {
        Ok(client) => client,
        Err(error) => return command_error(error),
    };
    if operation == Operation::Track
        && let Some(directory) = version_cache.as_deref().and_then(std::path::Path::parent)
    {
        client.enable_track_search_cache(&directory.join("track-catalog"));
    }
    let exit = match command.run(&client).await {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => command_error(error),
    };
    if let Some(path) = version_cache
        && let Some(version) = client.version_to_save()
    {
        let _ = web_version_cache::save(&path, version);
    }
    if command.diagnostics {
        let report = CommandDiagnostics {
            command_elapsed: started.elapsed(),
            web_context_source: client.version_source(),
            web_context_refresh_attempted: client.refresh_attempted(),
            client: client.diagnostics(),
        };
        match serde_json::to_string(&report) {
            Ok(report) => eprintln!("{report}"),
            Err(_) => eprintln!("No se pudo generar el informe de diagnóstico"),
        }
    }
    exit
}

#[derive(serde::Serialize)]
struct CommandDiagnostics {
    command_elapsed: Duration,
    web_context_source: Option<VersionSource>,
    web_context_refresh_attempted: bool,
    #[serde(flatten)]
    client: ClientDiagnostics,
}

fn command_error(error: Error) -> ExitCode {
    eprintln!("Error · {error}");
    ExitCode::FAILURE
}

fn usage_error(message: &str) -> ExitCode {
    eprintln!("Error · {message}\n\n{USAGE}");
    ExitCode::FAILURE
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operation {
    Search,
    Track,
    SearchAlbums,
    Album,
}

struct Command {
    operation: Operation,
    input: String,
    next: bool,
    position_seconds: Option<u32>,
    open_version: Option<TrackVersionKind>,
    live: bool,
    diagnostics: bool,
}

impl Command {
    fn parse(
        operation: Operation,
        mut args: impl Iterator<Item = String>,
    ) -> Result<(Self, ClientConfig), &'static str> {
        let input =
            args.next()
                .filter(|value| !value.starts_with("--"))
                .ok_or(match operation {
                    Operation::Search | Operation::SearchAlbums => {
                        "indica una consulta antes de las opciones"
                    }
                    Operation::Album => "indica un ID de álbum antes de las opciones",
                    Operation::Track => {
                        "indica un ID o enlace de YouTube Music antes de las opciones"
                    }
                })?;

        let mut next = false;
        let mut position_seconds = None;
        let mut open_version = None;
        let mut live = false;
        let mut diagnostics = false;
        let mut base_url = None;
        let mut language = "es".to_owned();
        let mut region = "PE".to_owned();
        let supports_live = matches!(operation, Operation::Search | Operation::Track);

        while let Some(option) = args.next() {
            match option.as_str() {
                "--next" if operation == Operation::Search => next = true,
                "--at" if operation == Operation::Track => {
                    position_seconds = Some(
                        parse_position_seconds(&option_value(&mut args)?)
                            .ok_or("indica la posición en segundos o m:ss")?,
                    );
                }
                "--open" if operation == Operation::Track => {
                    open_version = Some(match option_value(&mut args)?.as_str() {
                        "song" => TrackVersionKind::Audio,
                        "video" => TrackVersionKind::OfficialVideo,
                        _ => return Err("indica song o video para --open"),
                    });
                }
                "--live" if supports_live => live = true,
                "--live" => return Err("los comandos de álbum requieren --base-url local"),
                "--base-url" => base_url = Some(option_value(&mut args)?),
                "--language" => language = option_value(&mut args)?,
                "--region" => region = option_value(&mut args)?,
                "--diagnostics" => diagnostics = true,
                _ => return Err("opción desconocida"),
            }
        }

        let base_url = match (live, base_url) {
            (true, None) => MUSIC_ORIGIN.to_owned(),
            (false, Some(url)) if url.starts_with("http://") => url,
            (false, Some(_)) => return Err("--base-url requiere HTTP loopback"),
            (true, Some(_)) => return Err("--live y --base-url son mutuamente excluyentes"),
            (false, None) if !supports_live => {
                return Err("indica --base-url local");
            }
            (false, None) => return Err("indica --base-url o --live"),
        };
        let client_version = if live {
            String::new()
        } else {
            "1.local".to_owned()
        };

        let (input, position_seconds) = if operation == Operation::Track {
            parse_track_input(&input, position_seconds)?
        } else {
            (input, position_seconds)
        };

        Ok((
            Self {
                operation,
                input,
                next,
                position_seconds,
                open_version,
                live,
                diagnostics,
            },
            ClientConfig {
                base_url,
                context: ClientContext {
                    client_version,
                    language,
                    region,
                    visitor_data: if live {
                        env::var("INNERTUBE_VISITOR_DATA")
                            .ok()
                            .filter(|value| !value.is_empty())
                    } else {
                        None
                    },
                },
                timeout: Duration::from_secs(10),
            },
        ))
    }

    async fn connect(
        &self,
        config: ClientConfig,
        cached_version: Option<String>,
    ) -> Result<CommandClient, Error> {
        if self.live {
            if self.input.trim().is_empty() {
                return Err(Error::EmptyQuery);
            }
            CommandClient::live(config, cached_version).await
        } else {
            CommandClient::local(config)
        }
    }

    async fn run(&self, client: &CommandClient) -> Result<(), Error> {
        match self.operation {
            Operation::Search => {
                let pages = async {
                    let mut seen = HashSet::new();
                    let (first, source) = client.search_songs(&self.input).await?;
                    print_page(1, &first, &mut seen);
                    let continuation = if self.next
                        && let Some(cursor) = &first.continuation
                    {
                        client
                            .next_page(&self.input, cursor, source)
                            .await
                            .map(|page| {
                                if let Some(page) = page {
                                    print_page(2, &page, &mut seen);
                                }
                            })
                    } else {
                        Ok(())
                    };
                    // Keep printing video results if only the optional continuation fails.
                    Ok::<_, Error>(continuation)
                };
                let videos = async {
                    Ok::<_, Error>(
                        client
                            .request(async |client| {
                                client.search_official_music_videos(&self.input).await
                            })
                            .await,
                    )
                };
                let (continuation, videos) = tokio::try_join!(pages, videos)?;
                let videos = match videos {
                    Ok(videos) => videos,
                    Err(error) => {
                        eprintln!("No se pudieron consultar los videoclips · {error}");
                        Vec::new()
                    }
                };
                if !videos.is_empty() {
                    println!("Videoclips oficiales encontrados");
                    for video in videos {
                        print_catalog_row(
                            &video.title,
                            &video.artists,
                            &watch_url(&video.video_id, None),
                        );
                    }
                }
                continuation?;
            }
            Operation::Track => {
                let versions = client
                    .request(async |client| client.track_versions(&self.input).await)
                    .await?;
                if let Some(kind) = self.open_version {
                    let (url, note) =
                        track_playback_url(client, &versions, kind, self.position_seconds).await?;
                    println!("{url}");
                    if let Some(note) = note {
                        eprintln!("{}", note.message());
                    }
                    return open::that(&url).map_err(Error::PlaybackOpen);
                }
                let target =
                    versions.resolve_playback(versions.selected.kind, self.position_seconds)?;
                if let Some(counterpart) = versions.linked_counterpart() {
                    let timing = self.position_seconds.and_then(|seconds| {
                        if versions.counterpart_offset_ms.is_some() {
                            versions
                                .counterpart_position_seconds(seconds)
                                .map(|seconds| (seconds, None))
                        } else {
                            fallback_position(&versions.selected, &counterpart.track, seconds)
                                .map(|(seconds, note)| (seconds, Some(note)))
                        }
                    });
                    let selected = (target.version, target.position_seconds);
                    let other = (counterpart, timing.map(|(seconds, _)| seconds));
                    let (song, video) = if versions.selected.kind == TrackVersionKind::Audio {
                        (selected, other)
                    } else {
                        (other, selected)
                    };
                    print_track_version(song.0, song.1);
                    print_track_version(video.0, video.1);
                    if self.position_seconds.is_some() && timing.is_none() {
                        println!("No hay un ajuste de tiempo aplicable para la otra versión.");
                    } else if let Some((_, Some(note))) = timing {
                        eprintln!("{}", note.message());
                    }
                } else {
                    print_track_version(target.version, target.position_seconds);
                    if versions.selected.kind != TrackVersionKind::Audio {
                        println!("InnerTube no devolvió una versión vinculada.");
                    }
                    match find_version_candidate(client, &versions.selected).await {
                        Ok(Some(candidate)) => {
                            let timing = self.position_seconds.and_then(|seconds| {
                                fallback_position(&versions.selected, &candidate, seconds)
                            });
                            print_version_candidate(
                                &versions.selected,
                                &candidate,
                                timing.map(|(seconds, _)| seconds),
                            );
                            if let Some((_, note)) = timing {
                                eprintln!("{}", note.message());
                            }
                        }
                        Ok(None) => {}
                        Err(error) => eprintln!("No se pudo buscar la otra versión · {error}"),
                    }
                }
            }
            Operation::SearchAlbums => {
                let albums = client
                    .request(async |client| client.search_albums(&self.input).await)
                    .await?;
                if albums.is_empty() {
                    println!("Sin álbumes");
                }
                for album in albums {
                    print_catalog_row(&album.title, &album.artists, &album.browse_id);
                }
            }
            Operation::Album => {
                let album = client
                    .request(async |client| client.album(&self.input).await)
                    .await?;
                println!(
                    "{} | {}",
                    console_text(&album.title),
                    console_text(&album.browse_id)
                );
                println!("{}", console_text(&artist_label(&album.artists)));
                print_tracks(&album.tracks, "Sin canciones");
            }
        }
        Ok(())
    }
}

fn option_value(args: &mut impl Iterator<Item = String>) -> Result<String, &'static str> {
    args.next()
        .filter(|value| !value.trim().is_empty() && !value.starts_with("--"))
        .ok_or("falta el valor de una opción")
}

fn print_page(number: usize, page: &SearchPage, seen: &mut HashSet<String>) {
    println!("Página {number}");
    let tracks = page
        .tracks
        .iter()
        .filter(|track| seen.insert(track.video_id.clone()));
    let message = if page.tracks.is_empty() {
        "Sin resultados"
    } else {
        "Sin resultados nuevos"
    };
    print_tracks(tracks, message);
}

fn print_track_version(version: &TrackVersion, seconds: Option<u32>) {
    let label = match version.kind {
        TrackVersionKind::Audio => "Canción",
        TrackVersionKind::OfficialVideo => "Video",
        TrackVersionKind::Other => "Pista",
    };
    let track = &version.track;
    print!("{label} | ");
    print_catalog_row(
        &track.title,
        &track.artists,
        &watch_url(&track.video_id, seconds),
    );
}

async fn find_version_candidate(
    client: &CommandClient,
    selected: &TrackVersion,
) -> Result<Option<Track>, Error> {
    let Some(query) = version_matching::search_query(selected) else {
        return Ok(None);
    };
    let tracks = client
        .request(async |client| match selected.kind {
            TrackVersionKind::OfficialVideo => client.search_audio_tracks(&query).await,
            TrackVersionKind::Audio => client.search_official_music_videos(&query).await,
            TrackVersionKind::Other => Ok(Vec::new()),
        })
        .await?;
    Ok(version_matching::select_candidate(selected, &tracks).cloned())
}

async fn track_playback_url(
    client: &CommandClient,
    versions: &TrackVersions,
    kind: TrackVersionKind,
    position_seconds: Option<u32>,
) -> Result<(String, Option<AlignmentNote>), Error> {
    let fallback_link = |track: &Track| {
        let timing = position_seconds
            .map(|seconds| {
                fallback_position(&versions.selected, track, seconds)
                    .ok_or(Error::PlaybackAlignmentUnavailable)
            })
            .transpose()?;
        Ok((
            watch_url(&track.video_id, timing.map(|(seconds, _)| seconds)),
            timing.map(|(_, note)| note),
        ))
    };
    match playback_url(versions, kind, position_seconds) {
        Ok(url) => Ok((url, None)),
        Err(Error::PlaybackAlignmentUnavailable) if versions.counterpart_offset_ms.is_none() => {
            let counterpart = versions
                .linked_counterpart()
                .ok_or(Error::PlaybackVersionUnavailable)?;
            fallback_link(&counterpart.track)
        }
        Err(Error::PlaybackVersionUnavailable) => {
            let candidate = find_version_candidate(client, &versions.selected)
                .await?
                .ok_or(Error::PlaybackVersionUnavailable)?;
            fallback_link(&candidate)
        }
        Err(error) => Err(error),
    }
}

fn print_version_candidate(selected: &TrackVersion, track: &Track, position: Option<u32>) {
    let label = if selected.kind == TrackVersionKind::Audio {
        "Video candidato"
    } else {
        "Canción candidata"
    };
    print!("{label} | ");
    print_catalog_row(
        &track.title,
        &track.artists,
        &watch_url(&track.video_id, position),
    );
}

fn print_tracks<'a>(tracks: impl IntoIterator<Item = &'a Track>, empty_message: &str) {
    let mut tracks = tracks.into_iter().peekable();
    if tracks.peek().is_none() {
        println!("{empty_message}");
    }
    for track in tracks {
        print_catalog_row(&track.title, &track.artists, &track.video_id);
    }
}

fn print_catalog_row(title: &str, artists: &[String], id: &str) {
    println!(
        "{} | {} | {}",
        console_text(title),
        console_text(&artist_label(artists)),
        console_text(id)
    );
}

fn artist_label(artists: &[String]) -> String {
    if artists.is_empty() {
        "Artista sin identificar".to_owned()
    } else {
        artists.join(", ")
    }
}

fn console_text(input: &str) -> String {
    input
        .chars()
        .filter(|character| !character.is_control())
        .collect()
}

#[cfg(test)]
mod track_open_tests {
    use super::*;
    use serde_json::{Value, json};
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn opens_a_search_match_with_an_assumed_position_when_requested() {
        let server = MockServer::start().await;
        let mut page: Value =
            serde_json::from_str(include_str!("../tests/fixtures/initial.json")).unwrap();
        let row = &mut page["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]
            ["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"][1]["musicResponsiveListItemRenderer"];
        row["navigationEndpoint"] = json!({"watchEndpoint": {
            "videoId": "demoTrack01",
            "watchEndpointMusicSupportedConfigs": {
                "watchEndpointMusicConfig": {"musicVideoType": "MUSIC_VIDEO_TYPE_ATV"}
            }
        }});
        Mock::given(method("POST"))
            .and(path("/youtubei/v1/search"))
            .respond_with(ResponseTemplate::new(200).set_body_json(page))
            .expect(3)
            .mount(&server)
            .await;
        let (_, config) = Command::parse(
            Operation::Track,
            ["demoVideo01".into(), "--base-url".into(), server.uri()].into_iter(),
        )
        .unwrap();
        let client = CommandClient::local(config).unwrap();
        let versions = TrackVersions {
            selected: TrackVersion {
                kind: TrackVersionKind::OfficialVideo,
                track: Track {
                    video_id: "demoVideo01".into(),
                    title: "Canción de prueba (Video oficial)".into(),
                    artists: vec!["Artista de prueba".into()],
                    album_title: None,
                    thumbnails: Vec::new(),
                    suggestion_details: None,
                    duration_seconds: Some(205),
                },
            },
            counterpart: None,
            counterpart_offset_ms: None,
        };
        assert_eq!(
            track_playback_url(&client, &versions, TrackVersionKind::Audio, None)
                .await
                .unwrap(),
            (
                "https://music.youtube.com/watch?v=demoTrack01".to_owned(),
                None
            )
        );
        assert_eq!(
            track_playback_url(&client, &versions, TrackVersionKind::Audio, Some(60))
                .await
                .unwrap(),
            (
                watch_url("demoTrack01", Some(60)),
                Some(AlignmentNote::Assumed)
            )
        );
        assert!(matches!(
            track_playback_url(&client, &versions, TrackVersionKind::Audio, Some(201)).await,
            Err(Error::PlaybackAlignmentUnavailable)
        ));
    }

    #[tokio::test]
    async fn switches_at_the_measured_billie_jean_position_in_both_directions() {
        for (source_id, source_kind, target_id, target_kind, media_type, target_seconds) in [
            (
                "Kr4EQDVETuA",
                TrackVersionKind::Audio,
                "Zi_XLOBDo_Y",
                TrackVersionKind::OfficialVideo,
                "MUSIC_VIDEO_TYPE_OMV",
                86,
            ),
            (
                "Zi_XLOBDo_Y",
                TrackVersionKind::OfficialVideo,
                "Kr4EQDVETuA",
                TrackVersionKind::Audio,
                "MUSIC_VIDEO_TYPE_ATV",
                82,
            ),
        ] {
            let server = MockServer::start().await;
            let mut page: Value =
                serde_json::from_str(include_str!("../tests/fixtures/initial.json")).unwrap();
            let row = &mut page["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]
                ["content"]["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"]
                [1]["musicResponsiveListItemRenderer"];
            row["playlistItemData"]["videoId"] = target_id.into();
            row["navigationEndpoint"] = json!({"watchEndpoint": {
                "videoId": target_id, "watchEndpointMusicSupportedConfigs": {
                    "watchEndpointMusicConfig": {"musicVideoType": media_type}
                }
            }});
            row["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]
                ["text"] = "Billie Jean".into();
            let details = &mut row["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]["text"]
                ["runs"];
            details[0]["text"] = "Michael Jackson".into();
            details[4]["text"] = "4:55".into();
            Mock::given(method("POST"))
                .and(path("/youtubei/v1/search"))
                .respond_with(ResponseTemplate::new(200).set_body_json(page))
                .expect(1)
                .mount(&server)
                .await;
            let (_, config) = Command::parse(
                Operation::Track,
                [source_id.into(), "--base-url".into(), server.uri()].into_iter(),
            )
            .unwrap();
            let client = CommandClient::local(config).unwrap();
            let track = |id: &str| Track {
                video_id: id.into(),
                title: "Billie Jean".into(),
                artists: vec!["Michael Jackson".into()],
                album_title: None,
                thumbnails: Vec::new(),
                suggestion_details: None,
                duration_seconds: Some(295),
            };
            let mut versions = TrackVersions {
                selected: TrackVersion {
                    kind: source_kind,
                    track: track(source_id),
                },
                counterpart: None,
                counterpart_offset_ms: None,
            };
            let link = track_playback_url(&client, &versions, target_kind, Some(84))
                .await
                .unwrap();
            assert_eq!(
                link,
                (
                    watch_url(target_id, Some(target_seconds)),
                    Some(AlignmentNote::Measured)
                )
            );

            versions.counterpart = Some(TrackVersion {
                kind: target_kind,
                track: track(target_id),
            });
            let link = track_playback_url(&client, &versions, target_kind, Some(84))
                .await
                .unwrap();
            assert_eq!(
                link,
                (
                    watch_url(target_id, Some(target_seconds)),
                    Some(AlignmentNote::Measured)
                )
            );

            versions.counterpart_offset_ms = Some(4_000);
            let link = track_playback_url(&client, &versions, target_kind, Some(84))
                .await
                .unwrap();
            assert_eq!(link, (watch_url(target_id, Some(88)), None));
        }
    }
}
