use serde_json::Value;

use crate::{Error, PlaylistContinuation, PublicPlaylist, PublicPlaylistPage, is_youtube_video_id};

use super::browse::{artwork, browse_sections, find_header};
use super::{continuation_token, is_linked_artist, joined_text, parse_track, text_runs};

pub(super) fn parse_playlist(body: &[u8], playlist_id: &str) -> Result<PublicPlaylist, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let (primary, secondary) = browse_sections(&response);
    let sections = primary.into_iter().chain(secondary).flatten();
    let header = find_header(
        &response,
        sections.clone(),
        &[
            "musicResponsiveHeaderRenderer",
            "musicDetailHeaderRenderer",
            "musicEditablePlaylistDetailHeaderRenderer",
        ],
    )
    .ok_or(Error::PlaylistCompatibility)?;
    let title = joined_text(&header["title"]).ok_or(Error::PlaylistCompatibility)?;
    let author = header["facepile"]["avatarStackViewModel"]["text"]["content"]
        .as_str()
        .filter(|name| !name.trim().is_empty())
        .map(str::to_owned)
        .or_else(|| joined_text(&header["straplineTextOne"]))
        .or_else(|| {
            text_runs(&header["subtitle"])
                .iter()
                .filter(|run| is_linked_artist(run))
                .filter_map(|run| run["text"].as_str())
                .find(|name| !name.trim().is_empty())
                .map(str::to_owned)
        });
    let description =
        joined_text(&header["description"]["musicDescriptionShelfRenderer"]["description"])
            .or_else(|| joined_text(&header["description"]))
            .or_else(|| {
                sections.clone().find_map(|section| {
                    joined_text(&section["musicDescriptionShelfRenderer"]["description"])
                })
            });
    // The playlist shelf is normally in the second column. Prefer it over a
    // generic shelf so a recommendations section cannot replace its tracks.
    let playlist_sections = secondary.into_iter().chain(primary).flatten();
    let shelf = ["musicPlaylistShelfRenderer", "musicShelfRenderer"]
        .into_iter()
        .find_map(|name| {
            playlist_sections
                .clone()
                .find_map(|section| section.get(name))
        })
        .ok_or(Error::PlaylistCompatibility)?;
    let page = parse_shelf(shelf).ok_or(Error::PlaylistCompatibility)?;
    Ok(PublicPlaylist {
        playlist_id: playlist_id.to_owned(),
        title,
        author,
        description,
        thumbnails: artwork(header),
        tracks: page.tracks,
        continuation: page.continuation,
    })
}

pub(super) fn parse_playlist_page(body: &[u8]) -> Result<PublicPlaylistPage, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let actions = ["onResponseReceivedActions", "onResponseReceivedCommands"]
        .into_iter()
        .filter_map(|key| response[key].as_array())
        .flatten();
    let mut appended = actions.filter_map(|action| {
        [
            "appendContinuationItemsAction",
            "reloadContinuationItemsCommand",
        ]
        .into_iter()
        .find_map(|key| action[key]["continuationItems"].as_array())
        .map(|items| parse_rows(items))
    });
    if let Some(mut page) = appended.next() {
        for next in appended {
            page.tracks.extend(next.tracks);
            page.continuation = next.continuation.or(page.continuation);
        }
        return Ok(page);
    }
    let continuations = &response["continuationContents"];
    ["musicPlaylistShelfContinuation", "musicShelfContinuation"]
        .into_iter()
        .find_map(|key| parse_shelf(&continuations[key]))
        .ok_or(Error::PlaylistCompatibility)
}

fn parse_shelf(shelf: &Value) -> Option<PublicPlaylistPage> {
    let mut page = parse_rows(shelf["contents"].as_array()?);
    if page.continuation.is_none() {
        page.continuation = continuation_token(shelf).map(|cursor| PlaylistContinuation(cursor.0));
    }
    Some(page)
}

fn parse_rows(items: &[Value]) -> PublicPlaylistPage {
    let tracks = items
        .iter()
        .filter_map(parse_track)
        .filter(|track| is_youtube_video_id(&track.video_id))
        .collect();
    let continuation = items.iter().rev().find_map(|item| {
        item["continuationItemRenderer"]["continuationEndpoint"]["continuationCommand"]["token"]
            .as_str()
            .filter(|token| !token.trim().is_empty())
            .map(|token| PlaylistContinuation(token.to_owned()))
    });
    PublicPlaylistPage {
        tracks,
        continuation,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    fn track(id: &str, title: &str) -> Value {
        json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": id},
            "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {
                "text": {"simpleText": title}
            }}]
        }})
    }

    fn cursor(token: &str) -> Value {
        json!({"continuationItemRenderer": {"continuationEndpoint": {
            "continuationCommand": {"token": token}
        }}})
    }

    #[test]
    fn two_column_playlist_keeps_metadata_cursor_and_repeated_tracks() {
        let response = json!({"contents": {"twoColumnBrowseResultsRenderer": {
            "tabs": [{"tabRenderer": {"content": {"sectionListRenderer": {"contents": [
                {"musicResponsiveHeaderRenderer": {
                    "title": {"simpleText": "Música de prueba"},
                    "facepile": {"avatarStackViewModel": {"text": {"content": "Autora"}}},
                    "description": {"musicDescriptionShelfRenderer": {"description": {"simpleText": "Lista de prueba"}}},
                    "thumbnail": {"croppedSquareThumbnailRenderer": {"thumbnail": {"thumbnails": [
                        {"url": "https://example.com/playlist.jpg", "width": 120, "height": 120}
                    ]}}}
                }}
            ]}}}}],
            "secondaryContents": {"sectionListRenderer": {"contents": [
                {"musicPlaylistShelfRenderer": {"contents": [
                    track("demoTrack01", "Primera"), track("demoTrack02", "Segunda"),
                    track("demoTrack01", "Primera otra vez"), cursor("next-page")
                ]}}
            ]}}
        }}});

        let playlist =
            parse_playlist(&serde_json::to_vec(&response).unwrap(), "PLexample").unwrap();
        assert_eq!(playlist.playlist_id, "PLexample");
        assert_eq!(playlist.title, "Música de prueba");
        assert_eq!(playlist.author.as_deref(), Some("Autora"));
        assert_eq!(playlist.description.as_deref(), Some("Lista de prueba"));
        assert_eq!(playlist.thumbnails[0].width, Some(120));
        assert_eq!(
            playlist
                .tracks
                .iter()
                .map(|track| track.video_id.as_str())
                .collect::<Vec<_>>(),
            ["demoTrack01", "demoTrack02", "demoTrack01"]
        );
        assert_eq!(playlist.continuation.unwrap().0, "next-page");
    }

    #[test]
    fn reads_single_column_playlist_with_a_shelf_cursor() {
        let response = json!({
            "header": {"musicDetailHeaderRenderer": {
                "title": {"simpleText": "Éxitos"}, "straplineTextOne": {"simpleText": "YouTube Music"}
            }},
            "contents": {"singleColumnBrowseResultsRenderer": {"tabs": [{"tabRenderer": {
                "content": {"sectionListRenderer": {"contents": [
                    {"musicPlaylistShelfRenderer": {
                        "contents": [], "continuations": [{"nextContinuationData": {"continuation": "shelf-next"}}]
                    }}
                ]}}
            }}]}}
        });
        let playlist =
            parse_playlist(&serde_json::to_vec(&response).unwrap(), "PLexample").unwrap();
        assert_eq!(playlist.author.as_deref(), Some("YouTube Music"));
        assert!(playlist.tracks.is_empty());
        assert_eq!(playlist.continuation.unwrap().0, "shelf-next");
    }

    #[test]
    fn recognizes_both_playlist_continuation_shapes_and_an_empty_final_page() {
        let shelf = json!({"continuationContents": {"musicPlaylistShelfContinuation": {
            "contents": [track("demoTrack01", "Primera"), track("demoTrack01", "Repetida")],
            "continuations": [{"nextContinuationData": {"continuation": "shelf-next"}}]
        }}});
        let page = parse_playlist_page(&serde_json::to_vec(&shelf).unwrap()).unwrap();
        assert_eq!(page.tracks.len(), 2);
        assert_eq!(page.continuation.unwrap().0, "shelf-next");

        let appended = json!({"onResponseReceivedActions": [{"appendContinuationItemsAction": {
            "continuationItems": [track("demoTrack02", "Segunda"), cursor("row-next")]
        }}]});
        let page = parse_playlist_page(&serde_json::to_vec(&appended).unwrap()).unwrap();
        assert_eq!(page.tracks[0].video_id, "demoTrack02");
        assert_eq!(page.continuation.unwrap().0, "row-next");

        let empty = br#"{"onResponseReceivedActions":[{"appendContinuationItemsAction":{"continuationItems":[]}}]}"#;
        let page = parse_playlist_page(empty).unwrap();
        assert!(page.tracks.is_empty());
        assert!(page.continuation.is_none());

        assert!(matches!(
            parse_playlist_page(b"{}"),
            Err(Error::PlaylistCompatibility)
        ));
    }
}
