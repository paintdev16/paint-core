use paint_core::{
    Error, Track, TrackVersion, TrackVersionKind, TrackVersions, is_youtube_video_id,
};
use reqwest::Url;

const MUSIC_WATCH_URL: &str = "https://music.youtube.com/watch?v=";
const BILLIE_JEAN_AUDIO: &str = "Kr4EQDVETuA";
const BILLIE_JEAN_VIDEO: &str = "Zi_XLOBDo_Y";
// The two sampled parts put the video about 1.2 to 1.7 seconds after the recording.
const BILLIE_JEAN_OFFSET_MS: i64 = 1_500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum AlignmentNote {
    Measured,
    Assumed,
}

impl AlignmentNote {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Measured => "Se aplicó un ajuste de tiempo aproximado para Billie Jean.",
            Self::Assumed => {
                "Se conservó el mismo segundo. El desfase entre versiones está sin confirmar."
            }
        }
    }
}

pub(crate) fn fallback_position(
    selected: &TrackVersion,
    counterpart: &Track,
    seconds: u32,
) -> Option<(u32, AlignmentNote)> {
    let (offset_ms, note) = match (
        selected.kind,
        selected.track.video_id.as_str(),
        counterpart.video_id.as_str(),
    ) {
        (TrackVersionKind::Audio, BILLIE_JEAN_AUDIO, BILLIE_JEAN_VIDEO) => {
            (BILLIE_JEAN_OFFSET_MS, AlignmentNote::Measured)
        }
        (TrackVersionKind::OfficialVideo, BILLIE_JEAN_VIDEO, BILLIE_JEAN_AUDIO) => {
            (-BILLIE_JEAN_OFFSET_MS, AlignmentNote::Measured)
        }
        _ => (0, AlignmentNote::Assumed),
    };
    // Round the signed difference once. Switching back cancels it away from the start.
    let offset_seconds = (offset_ms.abs() + 500) / 1_000 * offset_ms.signum();
    let adjusted = u32::try_from((i64::from(seconds) + offset_seconds).max(0)).ok()?;
    if counterpart
        .duration_seconds
        .is_some_and(|duration| adjusted > duration)
    {
        return None;
    }
    Some((adjusted, note))
}

pub(crate) fn parse_track_input(
    input: &str,
    position_override: Option<u32>,
) -> Result<(String, Option<u32>), &'static str> {
    const INVALID_INPUT: &str =
        "indica un ID de video de 11 caracteres o un enlace de YouTube Music";
    const INVALID_TIME: &str = "el enlace debe tener una sola marca t con una posición válida";

    let input = input.trim();
    if is_youtube_video_id(input) {
        return Ok((input.to_owned(), position_override));
    }

    let url = Url::parse(input).map_err(|_| INVALID_INPUT)?;
    if url.scheme() != "https"
        || url.host_str() != Some("music.youtube.com")
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.path() != "/watch"
    {
        return Err(INVALID_INPUT);
    }

    let mut ids = url.query_pairs().filter(|(key, _)| key == "v");
    let (_, id) = ids.next().ok_or(INVALID_INPUT)?;
    if ids.next().is_some() || !is_youtube_video_id(&id) {
        return Err(INVALID_INPUT);
    }

    let position = match position_override {
        Some(seconds) => Some(seconds),
        None => {
            let mut timestamps = url.query_pairs().filter(|(key, _)| key == "t");
            match timestamps.next() {
                Some((_, value)) if timestamps.next().is_none() => Some(
                    parse_position_seconds(value.strip_suffix('s').unwrap_or(&value))
                        .ok_or(INVALID_TIME)?,
                ),
                Some(_) => return Err(INVALID_TIME),
                None => None,
            }
        }
    };
    Ok((id.into_owned(), position))
}

pub(crate) fn parse_position_seconds(value: &str) -> Option<u32> {
    let number = |text: &str| {
        if !text.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        text.parse::<u32>().ok()
    };
    if let Some((minutes, seconds)) = value.split_once(':') {
        let seconds = number(seconds).filter(|value| *value < 60)?;
        number(minutes)?.checked_mul(60)?.checked_add(seconds)
    } else {
        number(value)
    }
}

pub(crate) fn watch_url(video_id: &str, seconds: Option<u32>) -> String {
    match seconds {
        Some(seconds) => format!("{MUSIC_WATCH_URL}{video_id}&t={seconds}"),
        None => format!("{MUSIC_WATCH_URL}{video_id}"),
    }
}

pub(crate) fn playback_url(
    versions: &TrackVersions,
    kind: TrackVersionKind,
    position_seconds: Option<u32>,
) -> Result<String, Error> {
    let target = versions.resolve_playback(kind, position_seconds)?;
    Ok(watch_url(
        &target.version.track.video_id,
        target.position_seconds,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use paint_core::{Track, TrackVersion};

    fn version(id: &str, kind: TrackVersionKind) -> TrackVersion {
        TrackVersion {
            kind,
            track: Track {
                video_id: id.to_owned(),
                title: "Pégate Más".to_owned(),
                artists: vec![],
                album_title: None,
                thumbnails: Vec::new(),
                suggestion_details: None,
                duration_seconds: Some(200),
            },
        }
    }

    #[test]
    fn opens_the_selected_or_aligned_version_at_its_own_position() {
        let versions = TrackVersions {
            selected: version("BtprzsSbQZ0", TrackVersionKind::Audio),
            counterpart: Some(version("Ob9dl7Sy2Cg", TrackVersionKind::OfficialVideo)),
            counterpart_offset_ms: Some(4_000),
        };
        for (kind, position, expected) in [
            (
                TrackVersionKind::Audio,
                Some(60),
                "https://music.youtube.com/watch?v=BtprzsSbQZ0&t=60",
            ),
            (
                TrackVersionKind::OfficialVideo,
                Some(60),
                "https://music.youtube.com/watch?v=Ob9dl7Sy2Cg&t=64",
            ),
            (
                TrackVersionKind::OfficialVideo,
                None,
                "https://music.youtube.com/watch?v=Ob9dl7Sy2Cg",
            ),
        ] {
            assert_eq!(playback_url(&versions, kind, position).unwrap(), expected);
        }
    }
}
