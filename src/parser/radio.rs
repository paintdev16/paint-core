use serde_json::Value;

use crate::{Error, RadioChip, RadioContinuation, RadioPage, RadioSource, Track};

use super::{joined_text, panel_track_renderer, parse_panel_track, watch_music_video_type};

pub(crate) fn parse_radio(body: &[u8], source: &RadioSource) -> Result<RadioPage, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    parse_radio_response(&response, source)
}

pub(crate) fn parse_radio_response(
    response: &Value,
    source: &RadioSource,
) -> Result<RadioPage, Error> {
    let mut page = RadioPage {
        tracks: Vec::new(),
        chips: Vec::new(),
        continuation: None,
    };
    let mut items: Vec<(Track, bool)> = Vec::new();
    let is_chip = is_chip_mix(&source.playlist_id) && source.params == Some("wAEB");
    if let Some(queue) = first_queue(response) {
        page.chips = parse_radio_chips(queue);
    }
    if let Some(panel) = first_panel(response)
        .or_else(|| response.pointer("/continuationContents/playlistPanelContinuation"))
    {
        let rows = panel["contents"]
            .as_array()
            .or_else(|| panel["items"].as_array())
            .ok_or(Error::RadioCompatibility)?;
        append_rows(&mut items, &mut page.continuation, rows, source);
        if !is_chip
            && let Some(token) = panel_cursor(panel)
        {
            page.continuation = Some(continuation(source, token, true));
        }
        page.tracks = filter_radio_tracks(items, is_chip);
        if is_chip {
            page.continuation = None;
        }
        return Ok(page);
    }

    let mut recognized = false;
    for action in response["onResponseReceivedActions"]
        .as_array()
        .into_iter()
        .flatten()
    {
        if let Some(rows) = action["appendContinuationItemsAction"]["continuationItems"].as_array()
        {
            recognized = true;
            append_rows(&mut items, &mut page.continuation, rows, source);
        }
    }
    page.tracks = filter_radio_tracks(items, is_chip);
    if is_chip {
        page.continuation = None;
    }
    recognized.then_some(page).ok_or(Error::RadioCompatibility)
}

pub(crate) fn is_chip_mix(id: &str) -> bool {
    id.starts_with("RDAT")
}

fn filter_radio_tracks(items: Vec<(Track, bool)>, is_chip: bool) -> Vec<Track> {
    let has_songs = !is_chip && items.iter().any(|(_, is_video)| !is_video);
    items
        .into_iter()
        .filter(|(_, is_video)| !has_songs || !is_video)
        .map(|(track, _)| track)
        .collect()
}

fn first_queue(response: &Value) -> Option<&Value> {
    let tabs = response.pointer(
        "/contents/singleColumnMusicWatchNextResultsRenderer/tabbedRenderer/watchNextTabbedResultsRenderer/tabs",
    )?;
    tabs.as_array()?.iter().find_map(|tab| {
        tab.pointer("/tabRenderer/content/musicQueueRenderer")
    })
}

fn first_panel(response: &Value) -> Option<&Value> {
    first_queue(response)?.pointer("/content/playlistPanelRenderer")
}

fn parse_radio_chips(queue: &Value) -> Vec<RadioChip> {
    let Some(chips) = queue
        .pointer("/subHeaderChipCloud/chipCloudRenderer/chips")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    chips
        .iter()
        .filter_map(|chip| {
            let renderer = &chip["chipCloudChipRenderer"];
            let mix = renderer
                .pointer("/navigationEndpoint/queueUpdateCommand/fetchContentsCommand/watchEndpoint/playlistId")
                .and_then(Value::as_str)?
                .trim();
            if mix.is_empty() {
                return None;
            }
            Some(RadioChip {
                title: joined_text(&renderer["text"])?,
                mix: mix.to_owned(),
                selected: renderer["isSelected"].as_bool().unwrap_or(false),
            })
        })
        .collect()
}

fn is_video_panel_item(item: &Value, video_id: &str) -> bool {
    let watch = &item["navigationEndpoint"]["watchEndpoint"];
    matches!(
        watch_music_video_type(watch, video_id),
        Some(
            "MUSIC_VIDEO_TYPE_OMV"
                | "MUSIC_VIDEO_TYPE_UGC"
                | "MUSIC_VIDEO_TYPE_OFFICIAL_SOURCE_MUSIC"
        )
    )
}

fn append_rows(
    items: &mut Vec<(Track, bool)>,
    next: &mut Option<RadioContinuation>,
    rows: &[Value],
    source: &RadioSource,
) {
    for row in rows {
        let item = panel_track_renderer(row);
        if item["isPlayable"].as_bool() != Some(false)
            && item.get("unplayableText").is_none()
            && let Some(version) = parse_panel_track(item)
        {
            let is_video = is_video_panel_item(item, &version.track.video_id);
            items.push((version.track, is_video));
        }
        if let Some(token) = row
            .pointer("/continuationItemRenderer/continuationEndpoint/continuationCommand/token")
            .and_then(token_text)
        {
            *next = Some(continuation(source, token, false));
        }
    }
}

fn panel_cursor(panel: &Value) -> Option<&str> {
    panel["continuations"].as_array()?.iter().find_map(|item| {
        [
            "/nextRadioContinuationData/continuation",
            "/nextContinuationData/continuation",
        ]
        .into_iter()
        .find_map(|path| item.pointer(path).and_then(token_text))
    })
}

fn token_text(value: &Value) -> Option<&str> {
    value.as_str().filter(|token| !token.is_empty())
}

fn continuation(source: &RadioSource, token: &str, in_query: bool) -> RadioContinuation {
    RadioContinuation {
        source: source.clone(),
        token: token.into(),
        in_query,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_wrapped_recommendations_and_an_appended_body_cursor() {
        let body = br#"{"onResponseReceivedActions":[{"appendContinuationItemsAction":{
            "continuationItems":[
                {"playlistPanelVideoWrapperRenderer":{"primaryRenderer":{"playlistPanelVideoRenderer":{
                    "videoId":"Kr4EQDVETuA","title":{"runs":[{"text":"Billie Jean"}]}
                }}}},
                {"playlistPanelVideoRenderer":{
                    "videoId":"Zi_XLOBDo_Y","title":{"runs":[{"text":"Unplayable"}]},"isPlayable":false
                }},
                {"playlistPanelVideoRenderer":{
                    "videoId":"demoTrack01","title":{"simpleText":"Unavailable"},
                    "unplayableText":{"simpleText":"No disponible"}
                }},
                {"continuationItemRenderer":{"continuationEndpoint":{"continuationCommand":{
                    "token":"next-page"
                }}}}
            ]
        }}]}"#;
        let source = RadioSource {
            video_id: Some("lYBUbBu4W08".into()),
            playlist_id: "RDAMVMlYBUbBu4W08".into(),
            params: Some("wAEB8gECeAE%3D"),
        };
        let page = parse_radio(body, &source).unwrap();
        assert_eq!(page.tracks.len(), 1);
        assert_eq!(page.tracks[0].title, "Billie Jean");
        assert_eq!(
            page.continuation,
            Some(continuation(&source, "next-page", false))
        );
    }

    #[test]
    fn filters_videos_from_song_radio_and_parses_mix_chips() {
        let body = serde_json::json!({
            "contents": {"singleColumnMusicWatchNextResultsRenderer": {
                "tabbedRenderer": {"watchNextTabbedResultsRenderer": {"tabs": [
                    {"tabRenderer": {"content": {"musicQueueRenderer": {
                        "subHeaderChipCloud": {"chipCloudRenderer": {"chips": [
                            {"chipCloudChipRenderer": {
                                "text": {"runs": [{"text": "Todos"}]},
                                "isSelected": true,
                                "navigationEndpoint": {"queueUpdateCommand": {"fetchContentsCommand": {
                                    "watchEndpoint": {"playlistId": "RDAMVMdQw4w9WgXcQ"}
                                }}}
                            }},
                            {"chipCloudChipRenderer": {
                                "text": {"runs": [{"text": "Descubrir"}]},
                                "isSelected": false,
                                "navigationEndpoint": {"queueUpdateCommand": {"fetchContentsCommand": {
                                    "watchEndpoint": {"playlistId": "RDATiXvdQw4w9WgXcQ"}
                                }}}
                            }},
                            {"chipCloudChipRenderer": {
                                "text": {"runs": [{"text": "No mix"}]},
                                "navigationEndpoint": {"browseEndpoint": {"browseId": "FEmusic_home"}}
                            }}
                        ]}},
                        "content": {"playlistPanelRenderer": {
                            "contents": [
                                {"playlistPanelVideoRenderer": {
                                    "videoId": "atvSong0001",
                                    "title": {"runs": [{"text": "Audio Song"}]},
                                    "navigationEndpoint": {"watchEndpoint": {
                                        "videoId": "atvSong0001",
                                        "watchEndpointMusicSupportedConfigs": {
                                            "watchEndpointMusicConfig": {"musicVideoType": "MUSIC_VIDEO_TYPE_ATV"}
                                        }
                                    }}
                                }},
                                {"playlistPanelVideoRenderer": {
                                    "videoId": "omvClip0001",
                                    "title": {"runs": [{"text": "Music Video"}]},
                                    "navigationEndpoint": {"watchEndpoint": {
                                        "videoId": "omvClip0001",
                                        "watchEndpointMusicSupportedConfigs": {
                                            "watchEndpointMusicConfig": {"musicVideoType": "MUSIC_VIDEO_TYPE_OMV"}
                                        }
                                    }}
                                }}
                            ],
                            "continuations": [{"nextRadioContinuationData": {"continuation": "tok-1"}}]
                        }}
                    }}}}
                ]}}
            }}
        });
        let song_source = RadioSource {
            video_id: Some("dQw4w9WgXcQ".into()),
            playlist_id: "RDAMVMdQw4w9WgXcQ".into(),
            params: Some("wAEB8gECeAE%3D"),
        };
        let page = parse_radio_response(&body, &song_source).unwrap();
        assert_eq!(page.tracks.len(), 1);
        assert_eq!(page.tracks[0].video_id, "atvSong0001");
        assert_eq!(page.chips.len(), 2);
        assert_eq!(page.chips[0].title, "Todos");
        assert!(page.chips[0].selected);
        assert_eq!(page.chips[1].mix, "RDATiXvdQw4w9WgXcQ");
        assert!(page.continuation.is_some());

        // Chip mixes (RDAT...) keep all tracks and stop after the first page.
        let chip_source = RadioSource {
            video_id: None,
            playlist_id: "RDATiXvdQw4w9WgXcQ".into(),
            params: Some("wAEB"),
        };
        let chip_page = parse_radio_response(&body, &chip_source).unwrap();
        assert_eq!(chip_page.tracks.len(), 2);
        assert!(chip_page.continuation.is_none());
    }
}
