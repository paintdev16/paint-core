use std::{env, path::PathBuf, thread, time::Duration};

use paint_core::session::{LocalPlaybackError, PlaybackSession, PlaybackState};

fn main() -> Result<(), LocalPlaybackError> {
    let mut paths: Vec<_> = env::args_os().skip(1).map(PathBuf::from).collect();
    if paths.is_empty() {
        paths.push(PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/tone.wav"));
    }

    let mut session = PlaybackSession::open_default()?;
    for path in paths {
        session.enqueue(path);
    }
    session.play()?;
    println!("Reproduciendo WAV por la salida de audio predeterminada.");

    loop {
        let ended = session.state() == PlaybackState::Ended;
        if !session.update()? && ended {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    Ok(())
}
