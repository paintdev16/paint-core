use std::error::Error;
use std::fmt::Display;
use std::process::ExitCode;
use std::time::Duration;

use paint_core::native_source::load_aac;
use paint_core::session::LocalPlaybackError;
use paint_core::session::native_audio::{AacPlaybackError, AacQueue, PreparedAac};

use crate::playback::{parse_position_seconds, parse_track_input};

const USAGE: &str = "Uso\n  paint-core play <ID-o-enlace-de-YouTube-Music> [<ID-o-enlace> ...] --live [--at <tiempo>] [--preview]\n\n--at fija la posición de la primera pista.\n--preview reproduce hasta tres segundos desde el inicio de cada pista.";
const PREVIEW_LENGTH: Duration = Duration::from_secs(3);

struct PlayCommand {
    tracks: Vec<PlayTrack>,
    preview: bool,
}

struct PlayTrack {
    id: String,
    position: Duration,
}

pub(crate) async fn run(mut args: impl Iterator<Item = String>) -> ExitCode {
    let input = args.next();
    if matches!(input.as_deref(), None | Some("--help" | "-h")) {
        println!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let command = match parse(input.as_deref().unwrap_or_default(), args) {
        Ok(command) => command,
        Err(error) => {
            eprintln!("Error · {error}\n\n{USAGE}");
            return ExitCode::FAILURE;
        }
    };
    let output = match AacQueue::open_default() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("Error · {error}");
            return ExitCode::FAILURE;
        }
    };
    let completed = play_queue(
        command,
        async |track: &PlayTrack, preview| -> Result<_, Box<dyn Error + Send + Sync>> {
            let encoded = load_aac(&track.id, preview).await?;
            let size = encoded.len();
            let position = track.position;
            let prepared = tokio::task::spawn_blocking(move || {
                PreparedAac::decode(encoded, position, preview.then_some(PREVIEW_LENGTH))
            })
            .await??;
            Ok((prepared, size))
        },
        |prepared| output.enqueue(prepared),
        async |track| output.wait(track).await,
    )
    .await;
    let completed = match completed {
        Ok(completed) => completed,
        Err(error) => {
            eprintln!("Error · {error}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(error) = output.drain().await {
        eprintln!("Error · {error}");
        return ExitCode::FAILURE;
    }
    if completed {
        ExitCode::SUCCESS
    } else {
        ExitCode::FAILURE
    }
}

async fn play_queue<Prepared, Ticket, LoadError: Display>(
    command: PlayCommand,
    prepare: impl AsyncFn(&PlayTrack, bool) -> Result<(Prepared, usize), LoadError>,
    enqueue: impl Fn(Prepared) -> Result<Ticket, AacPlaybackError>,
    finish: impl AsyncFn(Ticket) -> Result<Duration, AacPlaybackError>,
) -> Result<bool, AacPlaybackError> {
    let mut tracks = command.tracks.into_iter();
    let mut all_prepared = true;
    let mut enqueue_next = async |ahead: bool| {
        for track in tracks.by_ref() {
            if ahead {
                println!("Preparando siguiente | {}", track.id);
            }
            let (prepared, bytes) = match prepare(&track, command.preview).await {
                Ok(prepared) => prepared,
                Err(error) => {
                    eprintln!("Error · {} · {error}", track.id);
                    all_prepared = false;
                    continue;
                }
            };
            match enqueue(prepared) {
                Ok(ticket) => {
                    println!("Audio AAC de YouTube Music | {} | {bytes} bytes", track.id);
                    if ahead {
                        println!("Siguiente en cola | {}", track.id);
                    }
                    return Ok(Some((track.id, ticket)));
                }
                Err(error @ AacPlaybackError::Output(LocalPlaybackError::OutputStream(_))) => {
                    return Err(error);
                }
                Err(error) => {
                    eprintln!("Error · {} · {error}", track.id);
                    all_prepared = false;
                }
            }
        }
        Ok(None)
    };

    let mut all_played = true;
    let mut current = enqueue_next(false).await?;
    while let Some((id, ticket)) = current {
        let playback = async {
            match finish(ticket).await {
                Ok(elapsed) => {
                    println!("Audio reproducido | {:.2} s | {id}", elapsed.as_secs_f64());
                    Ok(true)
                }
                Err(error @ AacPlaybackError::Output(LocalPlaybackError::OutputStream(_))) => {
                    Err(error)
                }
                Err(error) => {
                    eprintln!("Error · {id} · {error}");
                    Ok(false)
                }
            }
        };
        let (played, next) = tokio::try_join!(playback, enqueue_next(true))?;
        all_played &= played;
        current = next;
    }
    Ok(all_prepared && all_played)
}

fn parse(input: &str, mut args: impl Iterator<Item = String>) -> Result<PlayCommand, &'static str> {
    let mut live = false;
    let mut preview = false;
    let mut position = None;
    let mut inputs = vec![input.to_owned()];
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--live" => live = true,
            "--preview" => preview = true,
            "--at" => {
                position = Some(
                    args.next()
                        .as_deref()
                        .and_then(parse_position_seconds)
                        .ok_or("indica la posición en segundos o m:ss")?,
                );
            }
            _ if !arg.starts_with("--") => inputs.push(arg),
            _ => return Err("opción desconocida"),
        }
    }
    if !live {
        return Err("indica --live para consultar YouTube Music");
    }
    let mut tracks = Vec::with_capacity(inputs.len());
    for input in inputs {
        let (id, seconds) = parse_track_input(&input, position.take())?;
        let seconds = seconds.unwrap_or(0);
        if preview && seconds != 0 {
            return Err("--preview reproduce desde el inicio");
        }
        tracks.push(PlayTrack {
            id,
            position: Duration::from_secs(u64::from(seconds)),
        });
    }
    Ok(PlayCommand { tracks, preview })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use tokio::sync::Notify;

    #[test]
    fn keeps_the_queue_in_order_and_applies_at_to_the_first_track() {
        let command = parse(
            "Kr4EQDVETuA",
            [
                "https://music.youtube.com/watch?v=lYBUbBu4W08&t=12",
                "--live",
                "--at",
                "1:24",
            ]
            .into_iter()
            .map(str::to_owned),
        )
        .unwrap();
        assert_eq!(command.tracks[0].id, "Kr4EQDVETuA");
        assert_eq!(command.tracks[0].position, Duration::from_secs(84));
        assert_eq!(command.tracks[1].id, "lYBUbBu4W08");
        assert_eq!(command.tracks[1].position, Duration::from_secs(12));
    }

    #[tokio::test]
    async fn prefetch_overlaps_playback_and_a_failed_entry_does_not_stop_the_queue() {
        let command = parse(
            "Kr4EQDVETuA",
            ["lYBUbBu4W08", "BtprzsSbQZ0", "--live", "--preview"]
                .into_iter()
                .map(str::to_owned),
        )
        .unwrap();
        let playing_first = Notify::new();
        let queued_third = Notify::new();
        let loaded = RefCell::new(Vec::new());
        let enqueued = RefCell::new(Vec::new());
        let completed = tokio::time::timeout(
            Duration::from_secs(2),
            play_queue(
                command,
                async |track: &PlayTrack, preview| {
                    assert!(preview);
                    assert_eq!(track.position, Duration::ZERO);
                    let id = track.id.as_str();
                    loaded.borrow_mut().push(id.to_owned());
                    match id {
                        "Kr4EQDVETuA" => Ok((1, 100)),
                        "lYBUbBu4W08" => {
                            playing_first.notified().await;
                            Err("fuente de prueba no disponible")
                        }
                        "BtprzsSbQZ0" => Ok((3, 300)),
                        _ => unreachable!(),
                    }
                },
                |number| {
                    enqueued.borrow_mut().push(number);
                    if number == 3 {
                        queued_third.notify_one();
                    }
                    Ok(number)
                },
                async |number| {
                    if number == 1 {
                        playing_first.notify_one();
                        queued_third.notified().await;
                    }
                    Ok(PREVIEW_LENGTH)
                },
            ),
        )
        .await
        .unwrap();
        assert!(!completed.unwrap());
        assert_eq!(
            loaded.into_inner(),
            ["Kr4EQDVETuA", "lYBUbBu4W08", "BtprzsSbQZ0"]
        );
        assert_eq!(enqueued.into_inner(), [1, 3]);
    }

    #[tokio::test]
    async fn an_output_failure_cancels_the_pending_prefetch() {
        use paint_core::session::{LocalPlaybackError, native_audio::AacPlaybackError};
        use rodio::cpal::StreamError;

        let command = parse(
            "Kr4EQDVETuA",
            ["lYBUbBu4W08", "--live"].into_iter().map(str::to_owned),
        )
        .unwrap();
        let preparing_second = Notify::new();
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            play_queue(
                command,
                async |track: &PlayTrack, _| {
                    if track.id == "lYBUbBu4W08" {
                        preparing_second.notify_one();
                        std::future::pending().await
                    } else {
                        Ok::<_, &'static str>(((), 100))
                    }
                },
                Ok::<_, AacPlaybackError>,
                async |()| {
                    preparing_second.notified().await;
                    Err(AacPlaybackError::Output(LocalPlaybackError::OutputStream(
                        StreamError::DeviceNotAvailable,
                    )))
                },
            ),
        )
        .await;
        assert!(matches!(
            result,
            Ok(Err(AacPlaybackError::Output(
                LocalPlaybackError::OutputStream(_)
            )))
        ));
    }
}
