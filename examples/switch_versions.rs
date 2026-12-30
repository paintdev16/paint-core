use std::error::Error;
use std::f32::consts::TAU;
use std::ffi::OsString;
use std::fs::File;
use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::mpsc::{self, RecvTimeoutError};
use std::thread;
use std::time::Duration;

use paint_core::session::{
    PlaybackSession, PreparedPlayback, PreparedVersionSwitch, RemoteWav, RepeatMode,
};
use paint_core::{Track, TrackVersion, TrackVersionKind, TrackVersions};
use tokio::task::JoinHandle;

const SAMPLE_RATE: u32 = 8_000;
const INTRO_SECONDS: u32 = 2;
const MUSIC_SECONDS: u32 = 24;
const MAX_WAV_BYTES: u64 = 32 * 1024 * 1024;
const USAGE: &str = "Uso\n  switch_versions [<canción.wav> <video.wav> <desfase-ms>]";
const CONTROLS: &str = "v  Cambiar versión\np  Pausar o reanudar\ns  Ver posición\nq  Salir\nPulsa Entrar después de cada letra.";

type DemoResult<T> = Result<T, Box<dyn Error + Send + Sync>>;

#[derive(Clone)]
enum WavInput {
    Generated(u32),
    File(PathBuf),
}

impl WavInput {
    async fn load(self) -> io::Result<RemoteWav> {
        let bytes = match self {
            Self::Generated(intro) => demo_wav(intro),
            Self::File(path) => tokio::task::spawn_blocking(move || {
                let mut bytes = Vec::new();
                File::open(&path)
                    .and_then(|file| file.take(MAX_WAV_BYTES + 1).read_to_end(&mut bytes))
                    .map_err(|error| {
                        io::Error::new(
                            error.kind(),
                            format!("No se pudo leer {} · {error}", path.display()),
                        )
                    })?;
                Ok::<_, io::Error>(bytes)
            })
            .await
            .map_err(io::Error::other)??,
        };
        RemoteWav::from_bytes(bytes).await.map_err(io::Error::other)
    }
}

struct DemoOptions {
    sources: [WavInput; 2],
    offset_ms: i64,
}

fn parse_options(args: Vec<OsString>) -> io::Result<Option<DemoOptions>> {
    let options = match args.as_slice() {
        [] => DemoOptions {
            sources: [WavInput::Generated(0), WavInput::Generated(INTRO_SECONDS)],
            offset_ms: i64::from(INTRO_SECONDS) * 1_000,
        },
        [flag] if flag == "--help" || flag == "-h" => return Ok(None),
        [song, video, offset] => DemoOptions {
            sources: [WavInput::File(song.into()), WavInput::File(video.into())],
            offset_ms: offset.to_str().and_then(|text| text.parse::<i64>().ok())
                .filter(|offset| *offset != i64::MIN)
                .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "indica un desfase entero en milisegundos que se pueda aplicar en ambos sentidos"))?,
        },
        _ => return Err(io::Error::new(io::ErrorKind::InvalidInput, USAGE)),
    };
    Ok(Some(options))
}

#[tokio::main]
async fn main() -> DemoResult<()> {
    let Some(options) = parse_options(std::env::args_os().skip(1).collect())? else {
        println!(
            "{USAGE}\nUn desfase positivo indica que el mismo punto cae más tarde en el segundo WAV.\n{CONTROLS}"
        );
        return Ok(());
    };

    let versions = [
        demo_versions(false, options.offset_ms),
        demo_versions(true, options.offset_ms),
    ];
    let first = PreparedPlayback::resolve(
        versions[0].resolve_playback(TrackVersionKind::Audio, None)?,
        |_| options.sources[0].clone().load(),
    )
    .await?;
    let mut session = PlaybackSession::open_default()?;
    session.set_repeat_mode(RepeatMode::Track);
    session.play_prepared(&first)?;
    drop(first);

    let commands = read_commands();
    let mut active = 0;
    let mut next = Some(preload(
        &session,
        &versions[active],
        options.sources[1].clone(),
    )?);
    let mut ready = None;
    if let [WavInput::File(song), WavInput::File(video)] = &options.sources {
        println!(
            "Canción | {}\nVideo (WAV) | {}",
            song.display(),
            video.display()
        );
    } else {
        println!(
            "Dos WAV locales con la misma secuencia de tonos. El segundo añade dos segundos de silencio."
        );
    }
    println!(
        "Desfase del audio al video {:+} ms.\n{CONTROLS}",
        options.offset_ms
    );
    print_position(&session, &versions[active]);

    loop {
        let command = commands.recv_timeout(Duration::from_millis(25));
        session.update()?;
        let command = match command {
            Ok(command) => command?,
            Err(RecvTimeoutError::Timeout) => continue,
            Err(RecvTimeoutError::Disconnected) => break,
        };
        match command.trim() {
            "v" => {
                if ready.is_none() {
                    let pending = match next.take() {
                        Some(pending) => pending,
                        None => preload(
                            &session,
                            &versions[active],
                            options.sources[1 - active].clone(),
                        )?,
                    };
                    match pending.await? {
                        Ok(prepared) => ready = Some(prepared),
                        Err(error) => {
                            eprintln!("No se pudo preparar la otra versión · {error}");
                            continue;
                        }
                    }
                }
                let Some(prepared) = ready.as_ref() else {
                    continue;
                };
                session.update()?;
                let before = session.position().unwrap_or_default();
                if let Err(error) = session.switch_prepared_version(prepared) {
                    eprintln!("No se pudo cambiar de versión · {error}");
                    continue;
                }
                let after = session.position().unwrap_or_default();
                active = 1 - active;
                ready = None;
                println!("{} → {}", timestamp(before), timestamp(after));
                print_position(&session, &versions[active]);
                next = Some(preload(
                    &session,
                    &versions[active],
                    options.sources[1 - active].clone(),
                )?);
            }
            "p" => {
                if !session.pause() {
                    session.play()?;
                }
                print_position(&session, &versions[active]);
            }
            "s" => print_position(&session, &versions[active]),
            "q" => break,
            "" => {}
            _ => println!("{CONTROLS}"),
        }
    }

    if let Some(next) = next {
        next.abort();
    }
    session.stop();
    Ok(())
}

fn read_commands() -> mpsc::Receiver<io::Result<String>> {
    let (sender, receiver) = mpsc::sync_channel(8);
    thread::spawn(move || {
        for line in io::stdin().lines() {
            let done = line.as_ref().map_or(true, |text| text.trim() == "q");
            if sender.send(line).is_err() || done {
                break;
            }
        }
    });
    receiver
}

fn preload(
    session: &PlaybackSession,
    versions: &TrackVersions,
    input: WavInput,
) -> DemoResult<JoinHandle<DemoResult<PreparedVersionSwitch>>> {
    let request = session.request_version_switch(versions)?;
    Ok(tokio::spawn(async move {
        Ok(request
            .resolve(async move |_| input.load().await)
            .await
            .map_err(|error| match error {
                paint_core::session::AuthorizedPlaybackError::Provider(source) => source,
                other => io::Error::other(other),
            })?)
    }))
}

fn demo_versions(video_selected: bool, offset: i64) -> TrackVersions {
    let version = |id: &str, title: &str, kind| TrackVersion {
        track: Track {
            video_id: id.to_owned(),
            title: title.to_owned(),
            artists: vec![],
            album_title: None,
            thumbnails: Vec::new(),
            suggestion_details: None,
            duration_seconds: None,
        },
        kind,
    };
    let song = version("demoAudio01", "Canción", TrackVersionKind::Audio);
    let video = version(
        "demoVideo01",
        "Video (WAV)",
        TrackVersionKind::OfficialVideo,
    );
    let (selected, counterpart, offset) = if video_selected {
        (video, song, -offset)
    } else {
        (song, video, offset)
    };
    TrackVersions {
        selected,
        counterpart: Some(counterpart),
        counterpart_offset_ms: Some(offset),
    }
}

fn print_position(session: &PlaybackSession, versions: &TrackVersions) {
    let state = if session.state() == paint_core::session::PlaybackState::Paused {
        "en pausa"
    } else {
        "reproduciendo"
    };
    println!(
        "{} | {} | {state}",
        versions.selected.track.title,
        timestamp(session.position().unwrap_or_default())
    );
}

fn timestamp(position: Duration) -> String {
    let seconds = position.as_secs();
    format!(
        "{}:{:02}.{:03}",
        seconds / 60,
        seconds % 60,
        position.subsec_millis()
    )
}

fn demo_wav(intro: u32) -> Vec<u8> {
    const NOTES: [f32; 8] = [262.0, 330.0, 392.0, 349.0, 440.0, 392.0, 294.0, 330.0];
    let data_size = (intro + MUSIC_SECONDS) * SAMPLE_RATE * 2;
    let mut wav = Vec::with_capacity(44 + data_size as usize);
    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&(36 + data_size).to_le_bytes());
    wav.extend_from_slice(b"WAVEfmt ");
    wav.extend_from_slice(&16_u32.to_le_bytes());
    wav.extend_from_slice(&1_u16.to_le_bytes()); // PCM
    wav.extend_from_slice(&1_u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&SAMPLE_RATE.to_le_bytes());
    wav.extend_from_slice(&(SAMPLE_RATE * 2).to_le_bytes());
    wav.extend_from_slice(&2_u16.to_le_bytes());
    wav.extend_from_slice(&16_u16.to_le_bytes());
    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_size.to_le_bytes());
    wav.resize(44 + (intro * SAMPLE_RATE * 2) as usize, 0);
    for index in 0..MUSIC_SECONDS as usize {
        let note = NOTES[index % NOTES.len()];
        for frame in 0..SAMPLE_RATE {
            let time = frame as f32 / SAMPLE_RATE as f32;
            let envelope = (time * 32.0).min(1.0) * ((1.0 - time) * 16.0).min(1.0);
            let sample = ((TAU * note * time).sin() * envelope * 3_200.0) as i16;
            wav.extend_from_slice(&sample.to_le_bytes());
        }
    }
    wav
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_local_paths_and_a_signed_offset() {
        let got = parse_options(vec![
            "canción completa.wav".into(),
            "videoclip audio.wav".into(),
            "-1500".into(),
        ])
        .unwrap()
        .unwrap();
        assert!(
            matches!(&got.sources[0], WavInput::File(path) if path == std::path::Path::new("canción completa.wav"))
        );
        assert!(
            matches!(&got.sources[1], WavInput::File(path) if path == std::path::Path::new("videoclip audio.wav"))
        );
        assert_eq!(got.offset_ms, -1500);
        let examples = [
            vec!["un.wav".into()],
            vec!["un.wav".into(), "dos.wav".into(), "1.5".into()],
            vec![
                "un.wav".into(),
                "dos.wav".into(),
                i64::MIN.to_string().into(),
            ],
        ];
        for arguments in examples {
            assert!(parse_options(arguments).is_err());
        }
    }

    #[test]
    fn the_video_intro_shifts_the_same_musical_samples_by_two_seconds() {
        const WAV_HEADER_BYTES: usize = 44;
        let audio = demo_wav(0);
        let video = demo_wav(INTRO_SECONDS);
        let intro_end = WAV_HEADER_BYTES + (INTRO_SECONDS * SAMPLE_RATE * 2) as usize;
        assert!(
            video[WAV_HEADER_BYTES..intro_end]
                .iter()
                .all(|byte| *byte == 0)
        );
        assert_eq!(audio[WAV_HEADER_BYTES..], video[intro_end..]);
        assert!(audio[WAV_HEADER_BYTES..].iter().any(|byte| *byte != 0));
    }
}
