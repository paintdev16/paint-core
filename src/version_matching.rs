use paint_core::{Track, TrackVersion, TrackVersionKind};

pub(crate) fn search_query(selected: &TrackVersion) -> Option<String> {
    let (title, _) = selected_recording(selected)?;
    Some(format!("{title} {}", selected.track.artists.join(" ")))
}

/// The caller supplies results filtered by InnerTube's media type. Titles need not advertise it.
/// A match is a candidate, with no timing relationship implied.
pub(crate) fn select_candidate<'a>(
    selected: &TrackVersion,
    candidates: &'a [Track],
) -> Option<&'a Track> {
    let (title, selected_duration) = selected_recording(selected)?;
    let title = normalized(title);
    let expected_credits = credits(selected.track.artists.iter().map(String::as_str));
    let mut matches = candidates.iter().filter(|track| {
        let duration_matches = track.duration_seconds.is_some_and(|duration| {
            let max_gap = (selected_duration.max(duration) / 5).clamp(15, 45);
            duration > 0 && selected_duration.abs_diff(duration) <= max_gap
        });
        track.video_id != selected.track.video_id
            && duration_matches
            && credits(track.artists.iter().map(String::as_str)) == expected_credits
            && recording_title(track, selected.kind == TrackVersionKind::Audio)
                .is_some_and(|candidate_title| normalized(candidate_title) == title)
    });

    let first = matches.next()?;
    let Some(second) = matches.next() else {
        return Some(first);
    };
    let album = normalized(selected.track.album_title.as_deref()?);
    if album.is_empty() {
        return None;
    }
    let mut album_matches = [first, second].into_iter().chain(matches).filter(|track| {
        track
            .album_title
            .as_deref()
            .is_some_and(|title| normalized(title) == album)
    });
    let unique = album_matches.next()?;
    album_matches.next().is_none().then_some(unique)
}

fn selected_recording(selected: &TrackVersion) -> Option<(&str, u32)> {
    let duration = selected
        .track
        .duration_seconds
        .filter(|seconds| *seconds > 0)?;
    if selected.kind == TrackVersionKind::Other
        || credits(selected.track.artists.iter().map(String::as_str)).is_empty()
    {
        return None;
    }
    let title = recording_title(
        &selected.track,
        selected.kind == TrackVersionKind::OfficialVideo,
    )?;
    Some((title, duration))
}

fn recording_title(track: &Track, is_video: bool) -> Option<&str> {
    let mut title = track.title.trim();
    // An uploader may repeat the artist before or after the recording title.
    if let Some((prefix, rest)) = title.split_once(" - ")
        && is_artist_credit(prefix, &track.artists)
    {
        title = rest.trim_start();
    }
    loop {
        if let Some((rest, label)) = packaging_suffix(title) {
            if is_video && label == Packaging::NonVideo {
                return None;
            }
            title = rest.trim_end();
        } else if let Some((rest, suffix)) = title.rsplit_once(" - ")
            && is_artist_credit(suffix, &track.artists)
        {
            title = rest.trim_end();
        } else {
            return (!title.is_empty()).then_some(title);
        }
    }
}

#[derive(PartialEq, Eq)]
enum Packaging {
    Video,
    NonVideo,
    Resolution,
}

fn packaging_suffix(title: &str) -> Option<(&str, Packaging)> {
    for (open, close) in [(" (", ')'), (" [", ']')] {
        if let Some((rest, label)) = title
            .strip_suffix(close)
            .and_then(|value| value.rsplit_once(open))
            && let Some(label) = packaging_label(label)
        {
            return Some((rest, label));
        }
    }
    for separator in [" | ", " - "] {
        if let Some((rest, label)) = title.rsplit_once(separator)
            && let Some(label) = packaging_label(label)
        {
            return Some((rest, label));
        }
    }
    // Bare presentation suffixes occur on some official uploads. Keep other title text intact.
    title.match_indices(' ').find_map(|(start, _)| {
        let (rest, label) = title.split_at(start);
        let label = normalized(label);
        if label.starts_with("official ") || label.ends_with(" oficial") {
            packaging_label(&label).map(|kind| (rest, kind))
        } else {
            None
        }
    })
}

fn packaging_label(label: &str) -> Option<Packaging> {
    match normalized(label).as_str() {
        "official video"
        | "official music video"
        | "official videoclip"
        | "music video"
        | "video oficial"
        | "vídeo oficial"
        | "videoclip oficial"
        | "video musical oficial" => Some(Packaging::Video),
        "audio"
        | "official audio"
        | "audio oficial"
        | "lyrics"
        | "lyric video"
        | "official lyric video"
        | "official lyrics video"
        | "letra"
        | "con letra"
        | "video con letra"
        | "visualizer"
        | "visualiser"
        | "official visualizer"
        | "official visualiser" => Some(Packaging::NonVideo),
        "4k" | "hd" | "1080p" => Some(Packaging::Resolution),
        _ => None,
    }
}

fn is_artist_credit(text: &str, artists: &[String]) -> bool {
    let whole = normalized(text);
    artists.iter().any(|artist| normalized(artist) == whole)
        || credits([text]) == credits(artists.iter().map(String::as_str))
}

fn credits<'a>(names: impl IntoIterator<Item = &'a str>) -> Vec<String> {
    let mut names_list = Vec::new();
    for name in names {
        let name = normalized(name)
            .replace(" y ", " & ")
            .replace(" and ", " & ")
            .replace(" | ", " & ")
            .replace(", ", " & ");
        names_list.extend(
            name.split(" & ")
                .map(str::trim)
                .filter(|part| !part.is_empty())
                .map(str::to_owned),
        );
    }
    names_list.sort_unstable();
    names_list
}

fn normalized(text: &str) -> String {
    text.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

#[cfg(test)]
mod tests {
    use paint_core::{Track, TrackVersion, TrackVersionKind};

    use super::{search_query, select_candidate};

    fn track(id: &str, title: &str, artists: &[&str], duration_seconds: Option<u32>) -> Track {
        Track {
            video_id: id.into(),
            title: title.into(),
            artists: artists.iter().map(|name| (*name).into()).collect(),
            album_title: None,
            thumbnails: Vec::new(),
            suggestion_details: None,
            duration_seconds,
        }
    }

    fn audio(title: &str) -> TrackVersion {
        TrackVersion {
            kind: TrackVersionKind::Audio,
            track: track("demoSong001", title, &["Dyland & Lenny"], Some(200)),
        }
    }

    #[test]
    fn matches_official_video_without_a_title_badge() {
        let song = audio("Pégate Más");
        let results = [track(
            "demoVideo01",
            "Dyland y Lenny - PÉGATE MÁS",
            &["Dyland y Lenny"],
            Some(210),
        )];

        assert_eq!(
            search_query(&song).as_deref(),
            Some("Pégate Más Dyland & Lenny")
        );
        assert_eq!(select_candidate(&song, &results), Some(&results[0]));
    }

    #[test]
    fn checks_ambiguity_across_the_downloaded_page() {
        let song = audio("Pégate Más");
        let unrelated = track("demoOther01", "Otro tema", &["Dyland & Lenny"], Some(205));
        let mut hits = vec![unrelated; 5];
        hits.push(track(
            "demoVideo01",
            "Pégate Más",
            &["Dyland & Lenny"],
            Some(205),
        ));
        assert_eq!(select_candidate(&song, &hits), Some(&hits[5]));

        hits[0] = track("demoVideo02", "Pégate Más", &["Dyland & Lenny"], Some(205));
        assert_eq!(select_candidate(&song, &hits), None);
    }

    #[test]
    fn keeps_additional_credits_when_the_name_is_already_in_a_group() {
        let song = audio("Pégate Más");
        let hits = [track(
            "demoVideo01",
            "Pégate Más",
            &["Dyland & Lenny", "Lenny"],
            Some(205),
        )];
        assert_eq!(select_candidate(&song, &hits), None);
    }

    #[test]
    fn removes_video_packaging_from_the_audio_search() {
        let video = TrackVersion {
            kind: TrackVersionKind::OfficialVideo,
            track: track(
                "demoVideo01",
                "Dyland & Lenny - Pégate Más (Official Music Video) [4K]",
                &["Dyland & Lenny"],
                Some(205),
            ),
        };
        let results = [track(
            "demoSong001",
            "Pégate Más",
            &["Lenny", "Dyland"],
            Some(200),
        )];

        assert_eq!(
            search_query(&video).as_deref(),
            Some("Pégate Más Dyland & Lenny")
        );
        assert_eq!(select_candidate(&video, &results), Some(&results[0]));
    }

    #[test]
    fn removes_repeated_artist_credit_after_the_packaging() {
        let song = audio("Pégate Más");
        let hits = [track(
            "demoVideo01",
            "Pégate Más (Official Video) - Dyland & Lenny [HD]",
            &["Dyland & Lenny"],
            Some(200),
        )];
        assert_eq!(select_candidate(&song, &hits), Some(&hits[0]));
    }

    #[test]
    fn rejects_other_recordings_and_non_music_video_uploads() {
        let song = audio("Pégate Más");
        for title in [
            "Pégate Más (Remix Official Video)",
            "Pégate Más | Acoustic Version",
            "Pégate Más (Clean) [Official Video]",
            "Pégate Más (Official Lyric Video)",
            "Pégate Más | Visualizer",
            "Pégate Más - Audio oficial",
            "Pégate Más (Letra)",
        ] {
            let results = [track("demoVideo01", title, &["Dyland & Lenny"], Some(200))];
            assert_eq!(select_candidate(&song, &results), None, "{title}");
        }
        let remix = audio("Pégate Más (Remix)");
        let results = [track(
            "demoVideo01",
            "Pégate Más (Remix) (Official Video)",
            &["Dyland & Lenny"],
            Some(200),
        )];
        assert_eq!(select_candidate(&remix, &results), Some(&results[0]));
    }

    #[test]
    fn requires_full_credits_and_compatible_known_lengths() {
        let song = audio("Pégate Más");
        let results = [
            track("demoVideo01", "Pégate Más", &["Lenny"], Some(200)),
            track(
                "demoVideo02",
                "Pégate Más",
                &["Dyland", "Lenny tribute"],
                Some(200),
            ),
            track("demoVideo03", "Pégate Más", &["Dyland & Lenny"], None),
            track("demoVideo04", "Pégate Más", &["Dyland & Lenny"], Some(330)),
        ];
        assert_eq!(select_candidate(&song, &results), None);

        let mut song = song;
        song.track.duration_seconds = None;
        assert_eq!(search_query(&song), None);
    }

    #[test]
    fn rejects_ambiguous_matches_unless_only_one_shares_the_album() {
        let mut song = audio("Pégate Más");
        song.track.album_title = Some("My World 2".into());
        let mut hits = [
            track("demoVideo01", "Pégate Más", &["Dyland & Lenny"], Some(200)),
            track(
                "demoVideo02",
                "Pégate Más (Official Video)",
                &["Dyland & Lenny"],
                Some(204),
            ),
        ];
        assert_eq!(select_candidate(&song, &hits), None);
        hits[1].album_title = Some("my world 2".into());
        assert_eq!(select_candidate(&song, &hits), Some(&hits[1]));
        hits[0].album_title = Some("My World 2".into());
        assert_eq!(select_candidate(&song, &hits), None);
    }
}
