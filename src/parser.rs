use serde_json::Value;
use std::collections::HashSet;

use crate::{
    AlbumSummary, Continuation, Error, PlaylistResult, RequestError, SearchPage, SearchSuggestions,
    SuggestedTrackKind, SuggestionHit, Track, TrackSuggestionDetails, TrackThumbnail, TrackVersion,
    TrackVersionKind, TrackVersions, is_album_browse_id, is_youtube_video_id, public_playlist_id,
};

mod browse;
mod catalog;
pub(crate) mod discovery_catalog;
pub(crate) mod history;
mod home;
mod playlist;
pub(crate) mod podcast;
mod radio;

pub(crate) use radio::{is_chip_mix, parse_radio, parse_radio_response};

pub(crate) fn parse_playlist(
    body: &[u8],
    playlist_id: &str,
) -> Result<crate::PublicPlaylist, Error> {
    playlist::parse_playlist(body, playlist_id)
}

pub(crate) fn parse_playlist_page(body: &[u8]) -> Result<crate::PublicPlaylistPage, Error> {
    playlist::parse_playlist_page(body)
}

pub(crate) fn parse_album(body: &[u8], browse_id: &str) -> Result<crate::AlbumDetails, Error> {
    browse::parse_modern_album(body, browse_id)
}

pub(crate) fn parse_artist(body: &[u8], browse_id: &str) -> Result<crate::Artist, Error> {
    browse::parse_artist(body, browse_id)
}

pub(crate) fn parse_catalog_search(
    body: &[u8],
    category: crate::SearchCategory,
) -> Result<crate::CatalogSearchPage, Error> {
    catalog::parse_catalog_search(body, category)
}

pub(crate) fn parse_home_page(body: &[u8]) -> Result<(crate::HomePage, Option<String>), Error> {
    home::parse_home_page(body)
}

pub(crate) fn parse_rich_home_page(
    body: &[u8],
) -> Result<(crate::HomeFeedPage, Option<String>), Error> {
    home::parse_rich_home_page(body)
}

pub(crate) fn parse_mood_directory(body: &[u8]) -> Result<Vec<crate::MoodGroup>, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let (primary, secondary) = browse::browse_sections(&response);
    let sections = primary.or(secondary).ok_or(Error::Compatibility)?;
    Ok(sections
        .iter()
        .filter_map(|section| {
            let grid = &section["gridRenderer"];
            let title = joined_text(&grid["header"]["gridHeaderRenderer"]["title"])?;
            let categories: Vec<_> = grid["items"]
                .as_array()?
                .iter()
                .filter_map(|item| {
                    let button = &item["musicNavigationButtonRenderer"];
                    let params = button["clickCommand"]["browseEndpoint"]["params"].as_str()?;
                    if params.trim().is_empty() {
                        return None;
                    }
                    Some(crate::MoodCategory {
                        title: joined_text(&button["buttonText"])?,
                        params: params.to_owned(),
                    })
                })
                .collect();
            (!categories.is_empty()).then_some(crate::MoodGroup { title, categories })
        })
        .collect())
}

pub(crate) fn parse_song_credits(body: &[u8]) -> Result<Vec<crate::SongCredit>, Error> {
    fn credit_sections(value: &Value) -> Option<&[Value]> {
        match value {
            Value::Object(fields) => fields
                .get("dismissableDialogRenderer")
                .and_then(|dialog| dialog["sections"].as_array())
                .map(Vec::as_slice)
                .or_else(|| fields.values().find_map(credit_sections)),
            Value::Array(items) => items.iter().find_map(credit_sections),
            _ => None,
        }
    }

    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let sections = credit_sections(&response).ok_or(Error::Compatibility)?;
    Ok(sections
        .iter()
        .filter_map(|section| {
            let section = &section["dismissableDialogContentSectionRenderer"];
            let role = joined_text(&section["title"])?;
            let subtitle = joined_text(&section["subtitle"])?;
            let names: Vec<_> = subtitle
                .lines()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned)
                .collect();
            (!names.is_empty()).then_some(crate::SongCredit { role, names })
        })
        .collect())
}

pub(crate) fn parse_search_page(body: &[u8]) -> Result<SearchPage, Error> {
    Ok(parse_results(body, parse_track)?)
}

pub(crate) fn parse_search_suggestions(body: &[u8]) -> Result<SearchSuggestions, Error> {
    const MAX_TERMS: usize = 8;
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let sections = response["contents"]
        .as_array()
        .ok_or(Error::Compatibility)?;
    let mut recognized = sections.is_empty();
    let mut suggestions = SearchSuggestions::default();
    let mut seen_terms = HashSet::new();
    let mut seen_hits = HashSet::new();
    for section in sections {
        let Some(items) = section["searchSuggestionsSectionRenderer"]["contents"].as_array() else {
            continue;
        };
        recognized = true;
        for item in items {
            if suggestions.terms.len() < MAX_TERMS
                && let Some(term) = suggestion_term(item)
            {
                let term = term.trim();
                let key = term
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
                    .to_lowercase();
                if seen_terms.insert(key) {
                    suggestions.terms.push(term.to_owned());
                }
            }
            if let Some(hit) = parse_suggestion_hit(item) {
                let (kind, id) = hit.dedup_key();
                if seen_hits.insert((kind, id.to_owned())) {
                    suggestions.hits.push(hit);
                }
            }
        }
    }
    recognized
        .then_some(suggestions)
        .ok_or(Error::Compatibility)
}

fn suggestion_term(item: &Value) -> Option<String> {
    let renderer = item.get("searchSuggestionRenderer")?;
    joined_text(&renderer["suggestion"]).or_else(|| {
        let query = renderer["navigationEndpoint"]["searchEndpoint"]["query"].as_str()?;
        (!query.trim().is_empty()).then(|| query.to_owned())
    })
}

fn parse_suggestion_hit(item: &Value) -> Option<SuggestionHit> {
    let row = item.get("musicResponsiveListItemRenderer")?;
    let title_text = &row["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"];
    let endpoint = &row["navigationEndpoint"];
    if let Some(browse_id) = endpoint["browseEndpoint"]["browseId"]
        .as_str()
        .filter(|id| !id.trim().is_empty())
    {
        match browse_page_type(endpoint) {
            Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL") => {
                return Some(SuggestionHit::Artist {
                    browse_id: browse_id.to_owned(),
                    title: joined_text(title_text)?,
                    thumbnails: parse_thumbnails(&row["thumbnail"]),
                });
            }
            Some("MUSIC_PAGE_TYPE_ALBUM") => {
                return Some(SuggestionHit::Album {
                    browse_id: browse_id.to_owned(),
                    title: joined_text(title_text)?,
                    thumbnails: parse_thumbnails(&row["thumbnail"]),
                });
            }
            Some("MUSIC_PAGE_TYPE_PLAYLIST") => {
                let subtitle =
                    &row["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]["text"];
                return Some(SuggestionHit::Playlist(PlaylistResult {
                    playlist_id: public_playlist_id(browse_id)?.to_owned(),
                    title: joined_text(title_text)?,
                    author: playlist_author(subtitle),
                    thumbnails: parse_thumbnails(&row["thumbnail"]),
                }));
            }
            Some("MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE") => {
                let id = browse_id
                    .strip_prefix("MPSP")
                    .filter(|id| crate::is_catalog_browse_id(id))?;
                return Some(SuggestionHit::PodcastShow(crate::PodcastShowResult {
                    browse_id: format!("MPSP{id}"),
                    title: joined_text(title_text)?,
                    thumbnails: parse_thumbnails(&row["thumbnail"]),
                }));
            }
            _ => {}
        }
    }
    let episode_id = endpoint["browseEndpoint"]["browseId"]
        .as_str()
        .and_then(|id| id.strip_prefix("MPED"))
        .filter(|id| is_youtube_video_id(id));
    let video_id =
        episode_id.or_else(|| track_video_ids(row).find(|id| is_youtube_video_id(id)))?;
    let is_podcast = track_watch_endpoints(row).any(|watch| {
        watch_music_video_type(watch, video_id) == Some("MUSIC_VIDEO_TYPE_PODCAST_EPISODE")
    });
    if episode_id.is_some() || is_podcast {
        let track = track_from_row(row, video_id)?;
        return Some(SuggestionHit::PodcastEpisode(crate::PodcastEpisodeResult {
            video_id: track.video_id,
            title: track.title,
            duration_seconds: track.duration_seconds,
            thumbnails: track.thumbnails,
        }));
    }
    let mut track = track_from_row(row, video_id)?;
    track.suggestion_details = suggestion_track_details(row, &track);
    Some(SuggestionHit::Track(track))
}

fn playlist_author(subtitle: &Value) -> Option<String> {
    if let Some(run) = text_runs(subtitle).iter().find(|run| is_linked_artist(run)) {
        return run["text"]
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned);
    }
    let subtitle = joined_text(subtitle)?;
    let mut fields = subtitle
        .split('•')
        .map(str::trim)
        .filter(|part| !part.is_empty());
    let first = fields.next()?;
    let author = if matches!(
        first.to_lowercase().as_str(),
        "playlist" | "lista de reproducción"
    ) {
        fields.next()?
    } else {
        first
    };
    let is_count = author.as_bytes().first().is_some_and(u8::is_ascii_digit)
        && author.to_lowercase().split_whitespace().any(|word| {
            matches!(
                word,
                "canciones"
                    | "canción"
                    | "videos"
                    | "vídeos"
                    | "songs"
                    | "tracks"
                    | "views"
                    | "vistas"
            )
        });
    (!is_count).then(|| author.to_owned())
}

fn suggestion_track_details(row: &Value, track: &Track) -> Option<TrackSuggestionDetails> {
    use SuggestedTrackKind::{Song, Video};

    let columns = row["flexColumns"].as_array()?;
    let mut groups = columns
        .iter()
        .skip(1)
        .flat_map(|column| {
            text_runs(&column["musicResponsiveListItemFlexColumnRenderer"]["text"])
                .split(is_metadata_separator)
        })
        .filter(|group| !group.is_empty());
    let kind = track_watch_endpoints(row)
        .filter_map(|watch| watch_music_video_type(watch, &track.video_id))
        .find_map(|kind| match kind {
            "MUSIC_VIDEO_TYPE_ATV" => Some(Song),
            "MUSIC_VIDEO_TYPE_OMV"
            | "MUSIC_VIDEO_TYPE_UGC"
            | "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC" => Some(Video),
            _ => None,
        })
        .or_else(|| {
            let [label] = groups.clone().next()? else {
                return None;
            };
            if !label["navigationEndpoint"].is_null() {
                return None;
            }
            match label["text"].as_str()?.trim() {
                "Song" | "Canción" => Some(Song),
                "Video" | "Vídeo" | "Video musical" | "Vídeo musical" => Some(Video),
                _ => None,
            }
        });
    let play_count_text = groups.find_map(|group| {
        if group.iter().any(|run| !run["navigationEndpoint"].is_null()) {
            return None;
        }
        let text: String = group
            .iter()
            .filter_map(|run| run["text"].as_str())
            .collect();
        let label = text.trim();
        if !label.chars().any(char::is_numeric)
            || track.artists.iter().any(|artist| artist == label)
            || track.album_title.as_deref() == Some(label)
        {
            return None;
        }
        let has_unit = label.to_lowercase().split_whitespace().any(|word| {
            matches!(
                word,
                "play"
                    | "plays"
                    | "view"
                    | "views"
                    | "reproducción"
                    | "reproducciones"
                    | "vista"
                    | "vistas"
                    | "visualización"
                    | "visualizaciones"
            )
        });
        has_unit.then(|| label.to_owned())
    });
    (kind.is_some() || play_count_text.is_some()).then_some(TrackSuggestionDetails {
        kind,
        play_count_text,
    })
}

pub(crate) fn parse_official_music_videos(body: &[u8]) -> Result<Vec<Track>, RequestError> {
    parse_media_search(body, |item| {
        parse_search_media(item, "MUSIC_VIDEO_TYPE_OMV")
    })
}

pub(crate) fn parse_audio_tracks(body: &[u8]) -> Result<Vec<Track>, RequestError> {
    parse_media_search(body, |item| {
        parse_search_media(item, "MUSIC_VIDEO_TYPE_ATV")
    })
}

fn parse_media_search(body: &[u8], parse_row: ParseRow) -> Result<Vec<Track>, RequestError> {
    let mut page = parse_results(body, parse_row)?;
    let mut seen = HashSet::new();
    page.tracks
        .retain(|track| seen.insert(track.video_id.clone()));
    Ok(page.tracks)
}

type ParseRow = fn(&Value) -> Option<Track>;

pub(crate) fn parse_track_versions(body: &[u8], video_id: &str) -> Result<TrackVersions, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let items = response["contents"]["singleColumnMusicWatchNextResultsRenderer"]["tabbedRenderer"]
        ["watchNextTabbedResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]["musicQueueRenderer"]
        ["content"]["playlistPanelRenderer"]["contents"].as_array().ok_or(Error::TrackCompatibility)?;
    let mut fallback = None;
    for item in items {
        let wrapper = &item["playlistPanelVideoWrapperRenderer"];
        let primary = panel_track_renderer(item);
        if primary["videoId"].as_str() != Some(video_id) {
            continue;
        }
        let Some(selected) = parse_panel_track(primary) else {
            continue;
        };
        let counterpart = wrapper["counterpart"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|item| {
                let track =
                    parse_panel_track(&item["counterpartRenderer"]["playlistPanelVideoRenderer"])?;
                Some((track, item))
            })
            .find(|(other, _)| {
                other.track.video_id != video_id && selected.kind.pairs_with(other.kind)
            });
        let (counterpart, counterpart_offset_ms) = match counterpart {
            Some((track, relationship)) => (Some(track), segment_offset_ms(relationship)),
            None => (None, None),
        };
        let versions = TrackVersions {
            selected,
            counterpart,
            counterpart_offset_ms,
        };
        if versions.counterpart.is_some() {
            return Ok(versions);
        }
        fallback.get_or_insert(versions);
    }
    fallback.ok_or(Error::TrackCompatibility)
}

fn panel_track_renderer(item: &Value) -> &Value {
    item.pointer("/playlistPanelVideoWrapperRenderer/primaryRenderer/playlistPanelVideoRenderer")
        .unwrap_or(&item["playlistPanelVideoRenderer"])
}

fn segment_offset_ms(relationship: &Value) -> Option<i64> {
    let segment = &relationship["segmentMap"]["segment"][0];
    let time = |key: &str| {
        let value = &segment[key];
        value
            .as_i64()
            .or_else(|| value.as_str()?.parse().ok())
            .filter(|time| *time >= 0)
    };
    let primary = time("primaryVideoStartTimeMilliseconds")?;
    let counterpart = time("counterpartVideoStartTimeMilliseconds")?;
    counterpart.checked_sub(primary)
}

fn parse_panel_track(item: &Value) -> Option<TrackVersion> {
    let id = item["videoId"]
        .as_str()
        .filter(|id| is_youtube_video_id(id))?;
    let watch = &item["navigationEndpoint"]["watchEndpoint"];
    let kind = match watch_music_video_type(watch, id) {
        Some("MUSIC_VIDEO_TYPE_ATV") => TrackVersionKind::Audio,
        Some("MUSIC_VIDEO_TYPE_OMV") => TrackVersionKind::OfficialVideo,
        _ => TrackVersionKind::Other,
    };
    let track = Track {
        video_id: id.to_owned(),
        title: joined_text(&item["title"])?,
        artists: track_artist_names(&item["longBylineText"]),
        album_title: text_runs(&item["longBylineText"])
            .iter()
            .find_map(album_name),
        duration_seconds: extract_duration(
            item,
            &[&item["longBylineText"], &item["shortBylineText"]],
        ),
        thumbnails: parse_thumbnails(&item["thumbnail"]),
        suggestion_details: None,
    };
    Some(TrackVersion { track, kind })
}

fn parse_results(body: &[u8], parse_row: ParseRow) -> Result<SearchPage, RequestError> {
    let response: Value = serde_json::from_slice(body).map_err(|_| RequestError::Decode)?;
    if let Some(sections) = initial_search_sections(&response) {
        return parse_sections(sections, None, parse_row);
    }

    if let Some(actions) = response["onResponseReceivedActions"].as_array() {
        let mut page = SearchPage::default();
        let mut recognized = false;
        for action in actions {
            if let Some(rows) =
                action["appendContinuationItemsAction"]["continuationItems"].as_array()
            {
                recognized = true;
                append_rows(&mut page, rows, parse_row);
            }
        }
        if recognized {
            return Ok(page);
        }
    }

    let continuation = &response["continuationContents"];
    let shelf = &continuation["musicShelfContinuation"];
    if shelf.is_object() {
        let mut page = SearchPage::default();
        append_shelf(&mut page, shelf, parse_row)?;
        return Ok(page);
    }
    let section = &continuation["sectionListContinuation"];
    if let Some(sections) = section["contents"].as_array() {
        return parse_sections(sections, continuation_token(section), parse_row);
    }

    Err(RequestError::Compatibility)
}

pub(crate) fn parse_album_search(body: &[u8]) -> Result<Vec<AlbumSummary>, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let sections = initial_search_sections(&response).ok_or(Error::Compatibility)?;
    let mut albums = Vec::new();
    for shelf in recognized_search_shelves(sections)? {
        let rows = shelf["contents"].as_array().ok_or(Error::Compatibility)?;
        albums.extend(rows.iter().filter_map(parse_album_summary));
    }
    Ok(albums)
}

fn parse_album_summary(item: &Value) -> Option<AlbumSummary> {
    let row = &item["musicResponsiveListItemRenderer"];
    let endpoint = &row["navigationEndpoint"];
    if browse_page_type(endpoint) != Some("MUSIC_PAGE_TYPE_ALBUM") {
        return None;
    }
    let browse_id = endpoint["browseEndpoint"]["browseId"].as_str()?;
    if !is_album_browse_id(browse_id) {
        return None;
    }
    let columns = &row["flexColumns"];
    let title = joined_text(&columns[0]["musicResponsiveListItemFlexColumnRenderer"]["text"])?;
    let details = &columns[1]["musicResponsiveListItemFlexColumnRenderer"]["text"];
    let artists = details["runs"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|run| is_linked_artist(run))
        .filter_map(|run| run["text"].as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect();
    Some(AlbumSummary {
        browse_id: browse_id.to_owned(),
        title,
        artists,
        thumbnails: parse_thumbnails(&row["thumbnail"]),
    })
}

fn initial_search_sections(response: &Value) -> Option<&[Value]> {
    response["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]
        ["sectionListRenderer"]["contents"]
        .as_array()
        .map(Vec::as_slice)
}

fn parse_sections(
    sections: &[Value],
    fallback: Option<Continuation>,
    parse_row: ParseRow,
) -> Result<SearchPage, RequestError> {
    let mut page = SearchPage::default();
    for shelf in recognized_search_shelves(sections)? {
        append_shelf(&mut page, shelf, parse_row)?;
    }
    page.continuation = page.continuation.or(fallback);
    Ok(page)
}

fn recognized_search_shelves(
    sections: &[Value],
) -> Result<impl Iterator<Item = &Value>, RequestError> {
    let mut shelves = sections
        .iter()
        .filter_map(|section| section.get("musicShelfRenderer"))
        .peekable();
    if shelves.peek().is_some()
        || sections.is_empty()
        || sections.iter().any(|section| {
            section["messageRenderer"].is_object()
                || section["itemSectionRenderer"]["contents"]
                    .as_array()
                    .is_some_and(|items| {
                        items.iter().any(|item| item["messageRenderer"].is_object())
                    })
        })
    {
        return Ok(shelves);
    }
    Err(RequestError::Compatibility)
}

fn append_shelf(
    page: &mut SearchPage,
    shelf: &Value,
    parse_row: ParseRow,
) -> Result<(), RequestError> {
    let rows = shelf["contents"]
        .as_array()
        .ok_or(RequestError::Compatibility)?;
    if page.continuation.is_none() {
        page.continuation = continuation_token(shelf);
    }
    append_rows(page, rows, parse_row);
    Ok(())
}

fn append_rows(page: &mut SearchPage, rows: &[Value], parse_row: ParseRow) {
    page.tracks.extend(rows.iter().filter_map(parse_row));
    if page.continuation.is_none() {
        page.continuation = rows.iter().find_map(|row| {
            let token = &row["continuationItemRenderer"]["continuationEndpoint"]
                ["continuationCommand"]["token"];
            parse_token(token)
        });
    }
}

fn continuation_token(container: &Value) -> Option<Continuation> {
    parse_token(&container["continuations"][0]["nextContinuationData"]["continuation"])
}

fn parse_token(value: &Value) -> Option<Continuation> {
    let value = value.as_str()?;
    (!value.is_empty()).then(|| Continuation(value.to_owned()))
}

pub(crate) fn parse_track(item: &Value) -> Option<Track> {
    let row = &item["musicResponsiveListItemRenderer"];
    let video_id = track_video_ids(row).next()?;
    track_from_row(row, video_id)
}

fn track_video_ids(row: &Value) -> impl Iterator<Item = &str> {
    row["playlistItemData"]["videoId"]
        .as_str()
        .into_iter()
        .chain(track_watch_endpoints(row).filter_map(|watch| watch["videoId"].as_str()))
}

fn track_from_row(row: &Value, video_id: &str) -> Option<Track> {
    let columns = &row["flexColumns"];
    let title_text = &columns[0]["musicResponsiveListItemFlexColumnRenderer"]["text"];
    let title = joined_text(title_text)?;
    if video_id.is_empty() {
        return None;
    }

    let artists =
        track_artist_names(&columns[1]["musicResponsiveListItemFlexColumnRenderer"]["text"]);
    let details = columns
        .as_array()
        .into_iter()
        .flatten()
        .skip(1)
        .flat_map(|column| text_runs(&column["musicResponsiveListItemFlexColumnRenderer"]["text"]));
    let album_title = details.clone().find_map(album_name);
    let flex_texts: Vec<&Value> = columns
        .as_array()
        .into_iter()
        .flatten()
        .skip(1)
        .map(|column| &column["musicResponsiveListItemFlexColumnRenderer"]["text"])
        .collect();
    let duration_seconds = extract_duration(row, &flex_texts);
    Some(Track {
        video_id: video_id.to_owned(),
        title,
        artists,
        album_title,
        duration_seconds,
        thumbnails: parse_thumbnails(&row["thumbnail"]),
        suggestion_details: None,
    })
}

pub(super) fn parse_thumbnails(thumbnail: &Value) -> Vec<TrackThumbnail> {
    let sources = [
        &thumbnail["musicThumbnailRenderer"]["thumbnail"]["thumbnails"],
        &thumbnail["croppedSquareThumbnailRenderer"]["thumbnail"]["thumbnails"],
        &thumbnail["thumbnails"],
    ];
    let mut seen = HashSet::new();
    sources
        .into_iter()
        .filter_map(Value::as_array)
        .flatten()
        .filter_map(|image| {
            let raw_url = image["url"].as_str()?;
            let url = reqwest::Url::parse(raw_url).ok()?;
            if url.scheme() != "https"
                || url.host_str().is_none()
                || !url.username().is_empty()
                || url.password().is_some()
                || !seen.insert(raw_url)
            {
                return None;
            }
            let dimension = |key: &str| {
                image[key]
                    .as_u64()
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0)
            };
            Some(TrackThumbnail {
                url: raw_url.to_owned(),
                width: dimension("width"),
                height: dimension("height"),
            })
        })
        .collect()
}

fn parse_search_media(item: &Value, media_type: &str) -> Option<Track> {
    let track = parse_track(item)?;
    if !is_youtube_video_id(&track.video_id) {
        return None;
    }

    let row = &item["musicResponsiveListItemRenderer"];
    let kind =
        track_watch_endpoints(row).find_map(|watch| watch_music_video_type(watch, &track.video_id));
    (kind == Some(media_type)).then_some(track)
}

fn watch_music_video_type<'a>(watch: &'a Value, video_id: &str) -> Option<&'a str> {
    if watch["videoId"].as_str().is_some_and(|id| id != video_id) {
        return None;
    }
    watch["watchEndpointMusicSupportedConfigs"]["watchEndpointMusicConfig"]["musicVideoType"]
        .as_str()
}

fn track_watch_endpoints(row: &Value) -> impl Iterator<Item = &Value> {
    let overlay = &row["overlay"]["musicItemThumbnailOverlayRenderer"]["content"]["musicPlayButtonRenderer"]
        ["playNavigationEndpoint"];
    let title = &row["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"];
    text_runs(title)
        .iter()
        .map(|run| &run["navigationEndpoint"])
        .chain([overlay, &row["navigationEndpoint"]])
        .map(|endpoint| &endpoint["watchEndpoint"])
}

pub(crate) fn joined_text(value: &Value) -> Option<String> {
    let text = if let Some(text) = value["simpleText"].as_str() {
        text.to_owned()
    } else {
        value["runs"]
            .as_array()?
            .iter()
            .filter_map(|run| run["text"].as_str())
            .collect()
    };
    (!text.trim().is_empty()).then_some(text)
}

fn artist_names(text: &Value) -> Vec<String> {
    let group = text_runs(text)
        .split(is_metadata_separator)
        .next()
        .unwrap_or_default();
    names_from_artist_runs(group)
}

fn track_artist_names(text: &Value) -> Vec<String> {
    let mut groups = text_runs(text)
        .split(is_metadata_separator)
        .filter(|group| !group.is_empty() && !is_track_type_label(group));
    // Search rows can put a localized content-type label before the artist credits.
    let credits = groups
        .clone()
        .find(|group| group.iter().any(is_linked_artist))
        .or_else(|| groups.next())
        .unwrap_or_default();
    names_from_artist_runs(credits)
}

fn text_runs(text: &Value) -> &[Value] {
    text["runs"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
}

fn is_metadata_separator(run: &Value) -> bool {
    run["text"].as_str().is_some_and(|text| text.trim() == "•")
}

fn is_track_type_label(group: &[Value]) -> bool {
    let [run] = group else { return false };
    run["navigationEndpoint"].is_null()
        && run["text"]
            .as_str()
            .is_some_and(|text| matches!(text.trim(), "Song" | "Video" | "Canción" | "Vídeo"))
}

fn is_linked_artist(run: &Value) -> bool {
    matches!(
        browse_page_type(&run["navigationEndpoint"]),
        Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL")
    )
}

fn names_from_artist_runs(runs: &[Value]) -> Vec<String> {
    runs.iter()
        .enumerate()
        .filter_map(|(index, run)| run["text"].as_str().map(|text| (index, run, text.trim())))
        .filter(|(index, run, text)| {
            let endpoint = &run["navigationEndpoint"];
            match browse_page_type(endpoint) {
                Some("MUSIC_PAGE_TYPE_ARTIST" | "MUSIC_PAGE_TYPE_USER_CHANNEL") => true,
                Some(_) => false,
                None => {
                    let conjunction = matches!(*text, "y" | "and")
                        && endpoint.is_null()
                        && between_artist_names(runs, *index);
                    !(matches!(*text, "" | "&" | "," | "Song" | "Video")
                        || is_duration(text)
                        || conjunction)
                }
            }
        })
        .map(|(_, _, text)| text.to_owned())
        .collect()
}

fn between_artist_names(runs: &[Value], index: usize) -> bool {
    let Some([before, _, after]) = index
        .checked_sub(1)
        .and_then(|start| runs.get(start..=index + 1))
    else {
        return false;
    };
    [before, after].into_iter().all(|run| {
        run["text"].as_str().is_some_and(|text| {
            text.chars().any(char::is_alphanumeric) && !is_duration(text.trim())
        })
    })
}

pub(super) fn browse_page_type(endpoint: &Value) -> Option<&str> {
    endpoint["browseEndpoint"]["browseEndpointContextSupportedConfigs"]
        ["browseEndpointContextMusicConfig"]["pageType"].as_str()
}

fn album_name(run: &Value) -> Option<String> {
    if browse_page_type(&run["navigationEndpoint"]) != Some("MUSIC_PAGE_TYPE_ALBUM") {
        return None;
    }
    let title = run["text"].as_str()?.trim();
    (!title.is_empty()).then(|| title.to_owned())
}

fn is_duration(text: &str) -> bool {
    duration_seconds(text).is_some()
}

fn extract_duration(item: &Value, text_fields: &[&Value]) -> Option<u32> {
    parse_positive_seconds(&item["lengthSeconds"])
        .or_else(|| {
            parse_positive_u64(&item["approxDurationMs"])
                .and_then(|ms| u32::try_from(ms / 1_000).ok())
                .filter(|&secs| secs > 0)
        })
        .or_else(|| extract_duration_from_value(&item["lengthText"]))
        .or_else(|| {
            item["fixedColumns"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|column| {
                    extract_duration_from_value(
                        &column["musicResponsiveListItemFixedColumnRenderer"]["text"],
                    )
                })
        })
        .or_else(|| {
            text_fields
                .iter()
                .find_map(|value| extract_duration_from_value(value))
        })
}

fn parse_positive_u64(value: &Value) -> Option<u64> {
    value
        .as_u64()
        .or_else(|| value.as_str()?.trim().parse::<u64>().ok())
        .filter(|&n| n > 0)
}

fn parse_positive_seconds(value: &Value) -> Option<u32> {
    parse_positive_u64(value).and_then(|n| u32::try_from(n).ok())
}

fn extract_duration_from_value(value: &Value) -> Option<u32> {
    if value.is_null() {
        return None;
    }
    text_runs(value)
        .iter()
        .filter_map(|run| run["text"].as_str())
        .find_map(extract_duration_from_text)
        .or_else(|| {
            joined_text(value)
                .as_deref()
                .and_then(extract_duration_from_text)
        })
        .or_else(|| {
            value["accessibility"]["accessibilityData"]["label"]
                .as_str()
                .and_then(extract_duration_from_text)
        })
}

fn extract_duration_from_text(text: &str) -> Option<u32> {
    let trimmed = text.trim();
    if let Some(secs) = duration_seconds(trimmed) {
        return Some(secs);
    }
    trimmed
        .split(['•', '·', '|'])
        .map(str::trim)
        .find_map(duration_seconds)
}

fn duration_seconds(text: &str) -> Option<u32> {
    let (leading, seconds) = text.trim().rsplit_once(':')?;
    let seconds = clock_component(seconds)?;
    let minutes = if let Some((hours, minutes)) = leading.split_once(':') {
        hours
            .parse::<u32>()
            .ok()?
            .checked_mul(60)?
            .checked_add(clock_component(minutes)?)?
    } else {
        leading.parse::<u32>().ok()?
    };
    let duration = minutes.checked_mul(60)?.checked_add(seconds)?;
    (duration != 0).then_some(duration)
}

fn clock_component(text: &str) -> Option<u32> {
    if text.len() != 2 || !text.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    text.parse::<u32>().ok().filter(|value| *value < 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    const INITIAL: &[u8] = include_bytes!("../tests/fixtures/initial.json");

    #[test]
    fn suggestions_keep_the_kind_and_localized_play_count_from_youtube_music() {
        let response = include_bytes!("../tests/fixtures/suggestions-pegate.json");
        let suggestions = parse_search_suggestions(response).unwrap();
        let SuggestionHit::Track(track) = &suggestions.hits[0] else {
            panic!("expected a track");
        };
        let details = track.suggestion_details.as_ref().unwrap();
        assert_eq!(details.kind, Some(SuggestedTrackKind::Song));
        assert_eq!(
            details.play_count_text.as_deref(),
            Some("550\u{a0}M reproducciones")
        );
        assert_eq!(track.artists, ["Standly"]);
        assert_eq!(track.album_title.as_deref(), Some("Pégate"));
    }

    #[test]
    fn suggestion_details_distinguish_videos_and_ignore_unrelated_metadata() {
        let mut response: Value =
            serde_json::from_str(include_str!("../tests/fixtures/suggestions-pegate.json"))
                .unwrap();
        let row = &mut response["contents"][1]["searchSuggestionsSectionRenderer"]["contents"][0]["musicResponsiveListItemRenderer"];
        row["flexColumns"][0]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"][0]["navigationEndpoint"]
            ["watchEndpoint"]["watchEndpointMusicSupportedConfigs"]["watchEndpointMusicConfig"]["musicVideoType"] =
            serde_json::json!("MUSIC_VIDEO_TYPE_OMV");
        row["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]["text"]["runs"] = serde_json::json!([
            {"text":"Video"}, {"text":" • "}, linked_artist("550 Plays"),
            {"text":" • "}, {"text":"3:22"}, {"text":" • "}, {"text":"4.2M "}, {"text":"views"}
        ]);
        let suggestions =
            parse_search_suggestions(&serde_json::to_vec(&response).unwrap()).unwrap();
        let SuggestionHit::Track(track) = &suggestions.hits[0] else {
            panic!("expected a track");
        };
        let details = track.suggestion_details.as_ref().unwrap();
        assert_eq!(details.kind, Some(SuggestedTrackKind::Video));
        assert_eq!(details.play_count_text.as_deref(), Some("4.2M views"));
        assert_eq!(track.artists, ["550 Plays"]);
    }

    #[test]
    fn search_and_suggestions_keep_available_track_thumbnails() {
        let mut response: Value = serde_json::from_slice(INITIAL).unwrap();
        let row = &mut response["contents"]["tabbedSearchResultsRenderer"]["tabs"][0]["tabRenderer"]
            ["content"]["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"][1];
        row["musicResponsiveListItemRenderer"]["thumbnail"] = serde_json::json!({
            "musicThumbnailRenderer": {"thumbnail": {"thumbnails": [
                {"url": "https://lh3.googleusercontent.com/cover-small", "width": 60, "height": 60},
                {"url": "https://lh3.googleusercontent.com/cover-large", "width": 240, "height": 240},
                {"url": "https://lh3.googleusercontent.com/cover-unsized"},
                {"url": "https://lh3.googleusercontent.com/cover-small", "width": 60, "height": 60},
                {"url": "javascript:invalid"},
                {"width": 60}
            ]}}
        });
        let suggestions = serde_json::json!({"contents": [
            {"searchSuggestionsSectionRenderer": {"contents": [row.clone()]}}
        ]});
        let page = parse_search_page(&serde_json::to_vec(&response).unwrap()).unwrap();
        let art = &page.tracks[0].thumbnails;
        assert_eq!(art.len(), 3);
        assert_eq!((art[0].width, art[0].height), (Some(60), Some(60)));
        assert_eq!(art[1].url, "https://lh3.googleusercontent.com/cover-large");
        assert_eq!((art[2].width, art[2].height), (None, None));
        let suggestions =
            parse_search_suggestions(&serde_json::to_vec(&suggestions).unwrap()).unwrap();
        assert!(
            matches!(&suggestions.hits[..], [SuggestionHit::Track(track)] if track.thumbnails == *art)
        );
    }

    #[test]
    fn album_tracks_use_the_album_cover_when_the_row_has_no_cover() {
        let mut response: Value =
            serde_json::from_str(include_str!("../tests/fixtures/album.json")).unwrap();
        let page = &mut response["contents"]["twoColumnBrowseResultsRenderer"];
        page["tabs"][0]["tabRenderer"]["content"]["sectionListRenderer"]["contents"][0]["musicResponsiveHeaderRenderer"]
            ["thumbnail"] = serde_json::json!({
            "croppedSquareThumbnailRenderer": {"thumbnail": {"thumbnails": [{"url": "https://lh3.googleusercontent.com/album-cover"}]}}
        });
        page["secondaryContents"]["sectionListRenderer"]["contents"][0]["musicShelfRenderer"]["contents"]
            [0]["musicResponsiveListItemRenderer"]["thumbnail"] = serde_json::json!({
            "musicThumbnailRenderer": {"thumbnail": {"thumbnails": [{"url": "https://lh3.googleusercontent.com/track-cover"}]}}
        });
        let album = parse_album(&serde_json::to_vec(&response).unwrap(), "MPREbTestAlbum")
            .unwrap()
            .album;
        assert_eq!(
            album.tracks[0].thumbnails[0].url,
            "https://lh3.googleusercontent.com/track-cover"
        );
        assert_eq!(
            album.tracks[1].thumbnails[0].url,
            "https://lh3.googleusercontent.com/album-cover"
        );
    }

    #[test]
    fn older_serialized_tracks_without_thumbnails_still_load() {
        let track: Track =
            serde_json::from_str(r#"{"video_id":"demoTrack01","title":"Song","artists":[]}"#)
                .unwrap();
        assert!(track.thumbnails.is_empty());
    }

    fn linked_artist(name: &str) -> Value {
        serde_json::json!({
            "text": name,
            "navigationEndpoint": {"browseEndpoint": {
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                }}
            }}
        })
    }

    fn track_with_credits(runs: Value) -> Track {
        let item = serde_json::json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": "demoTrack01"},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "Pégate Más"}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"runs": runs}}}
            ]
        }});
        parse_track(&item).unwrap()
    }

    #[test]
    fn finds_structured_artists_after_a_localized_type_label() {
        let track = track_with_credits(serde_json::json!([
            {"text": "曲"}, {"text": " • "},
            linked_artist("Sajaty"), {"text": " and "}, linked_artist("Fary & Alex"),
            {"text": " • "}, {"text": "Álbum"}, {"text": " • "}, {"text": "3:20"}
        ]));
        assert_eq!(track.artists, ["Sajaty", "Fary & Alex"]);
    }

    #[test]
    fn preserves_an_unlinked_credit_after_a_song_label() {
        let track = track_with_credits(serde_json::json!([
            {"text": "Canción"}, {"text": " • "},
            {"text": "Sajaty, Fary & Alex"}, {"text": " • "}, {"text": "3:20"}
        ]));
        assert_eq!(track.artists, ["Sajaty, Fary & Alex"]);
    }

    #[test]
    fn ignores_the_artist_conjunction_but_preserves_it_as_a_name() {
        let artist = linked_artist;
        let collaborations = serde_json::json!({"runs": [
            artist("Dance Fruits Music"), {"text": " y "}, artist("DMNDS"),
            {"text": " • "}, {"text": "Álbum"}
        ]});
        assert_eq!(
            artist_names(&collaborations),
            ["Dance Fruits Music", "DMNDS"]
        );

        let unlinked = serde_json::json!({"runs": [
            {"text": "Artista A"}, {"text": "y"}, {"text": "Artista B"}
        ]});
        assert_eq!(artist_names(&unlinked), ["Artista A", "Artista B"]);

        let named_y = serde_json::json!({"runs": [
            artist("Artista A"), {"text": ", "}, artist("y"), {"text": " y "}, artist("Artista B")
        ]});
        assert_eq!(artist_names(&named_y), ["Artista A", "y", "Artista B"]);
        assert_eq!(
            artist_names(&serde_json::json!({"runs": [{"text":"y"}]})),
            ["y"]
        );
    }

    #[test]
    fn parses_initial_page() {
        let page = parse_search_page(INITIAL).unwrap();
        let track = &page.tracks[0];
        assert_eq!(track.video_id, "demoTrack01");
        assert_eq!(track.title, "Canción de prueba");
        assert_eq!(track.artists, ["Artista de prueba"]);
        let cursor = page.continuation.unwrap();
        assert_eq!(cursor.0, "test+/=token");
        assert!(!format!("{cursor:?}").contains("test+/=token"));
    }

    #[test]
    fn parses_continuation_page() {
        let page = parse_search_page(include_bytes!("../tests/fixtures/next.json")).unwrap();
        assert_eq!(page.tracks[0].title, "Segunda canción");
        assert!(page.continuation.is_none());
    }

    #[test]
    fn accepts_recognized_empty_page() {
        let page = parse_search_page(include_bytes!("../tests/fixtures/empty.json")).unwrap();
        assert!(page.tracks.is_empty());
        assert!(page.continuation.is_none());
    }

    #[test]
    fn ignores_unknown_row_in_recognized_page() {
        assert_eq!(parse_search_page(INITIAL).unwrap().tracks.len(), 1);
    }

    #[test]
    fn rejects_unknown_page_shape() {
        let fixture = include_bytes!("../tests/fixtures/unsupported.json");
        assert!(matches!(
            parse_search_page(fixture),
            Err(Error::Compatibility)
        ));
    }

    #[test]
    fn rejects_unknown_section_in_an_otherwise_recognized_page() {
        let fixture = br#"{"contents":{"tabbedSearchResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"sectionListRenderer":{"contents":[{"newShelfRenderer":{"contents":[]}}]}}}}]}}}"#;
        assert!(matches!(
            parse_search_page(fixture),
            Err(Error::Compatibility)
        ));
    }

    #[test]
    fn accepts_a_no_results_message() {
        let fixture = br#"{"contents":{"tabbedSearchResultsRenderer":{"tabs":[{"tabRenderer":{"content":{"sectionListRenderer":{"contents":[{"itemSectionRenderer":{"contents":[{"messageRenderer":{"text":{"runs":[{"text":"No results"}]}}}]}}]}}}}]}}}"#;
        let page = parse_search_page(fixture).unwrap();
        assert!(page.tracks.is_empty());
        assert!(page.continuation.is_none());
    }

    #[test]
    fn rejects_invalid_json() {
        assert!(matches!(parse_search_page(b"{"), Err(Error::Decode)));
    }

    #[test]
    fn parses_durations_from_all_supported_row_and_panel_fields() {
        assert_eq!(duration_seconds("3:45"), Some(225));
        assert_eq!(duration_seconds("1:02:30"), Some(3_750));
        assert_eq!(duration_seconds("0:00"), None);
        assert_eq!(duration_seconds("12:99"), None);
        assert_eq!(
            extract_duration_from_text("Canción • Artista • 3:45"),
            Some(225)
        );
        assert_eq!(extract_duration_from_text("Artista · 1:02:30"), Some(3_750));

        let fixed = serde_json::json!({
            "playlistItemData": {"videoId": "Kr4EQDVETuA"},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "A"}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "Artist"}}}
            ],
            "fixedColumns": [
                {"musicResponsiveListItemFixedColumnRenderer": {"text": {"simpleText": "3:45"}}}
            ]
        });
        assert_eq!(
            track_from_row(&fixed, "Kr4EQDVETuA")
                .unwrap()
                .duration_seconds,
            Some(225)
        );

        let flex = serde_json::json!({
            "playlistItemData": {"videoId": "lYBUbBu4W08"},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "B"}}},
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "Artist • 1:02:30"}}}
            ]
        });
        assert_eq!(
            track_from_row(&flex, "lYBUbBu4W08")
                .unwrap()
                .duration_seconds,
            Some(3_750)
        );

        let length_secs = serde_json::json!({
            "playlistItemData": {"videoId": "BtprzsSbQZ0"},
            "lengthSeconds": "240",
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "C"}}}
            ]
        });
        assert_eq!(
            track_from_row(&length_secs, "BtprzsSbQZ0")
                .unwrap()
                .duration_seconds,
            Some(240)
        );

        let approx = serde_json::json!({
            "playlistItemData": {"videoId": "Zi_XLOBDo_Y"},
            "approxDurationMs": 185_400,
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "D"}}}
            ]
        });
        assert_eq!(
            track_from_row(&approx, "Zi_XLOBDo_Y")
                .unwrap()
                .duration_seconds,
            Some(185)
        );

        let unknown = serde_json::json!({
            "playlistItemData": {"videoId": "Ob9dl7Sy2Cg"},
            "flexColumns": [
                {"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "E"}}}
            ]
        });
        assert_eq!(
            track_from_row(&unknown, "Ob9dl7Sy2Cg")
                .unwrap()
                .duration_seconds,
            None
        );

        let panel = serde_json::json!({
            "videoId": "Kr4EQDVETuA",
            "title": {"simpleText": "Radio Track"},
            "longBylineText": {"simpleText": "Artist • 4:10"}
        });
        assert_eq!(
            parse_panel_track(&panel).unwrap().track.duration_seconds,
            Some(250)
        );

        let panel_ms = serde_json::json!({
            "videoId": "lYBUbBu4W08",
            "title": {"simpleText": "Radio Track MS"},
            "approxDurationMs": "125000"
        });
        assert_eq!(
            parse_panel_track(&panel_ms).unwrap().track.duration_seconds,
            Some(125)
        );
    }
}
