use std::collections::HashSet;

use serde_json::Value;

use crate::{Album, AlbumSummary, Artist, Error, Track, TrackThumbnail, is_album_browse_id};

use super::{
    artist_names, browse_page_type, is_linked_artist, joined_text, parse_album_summary,
    parse_thumbnails, parse_track, text_runs,
};

pub(super) fn parse_artist(body: &[u8], browse_id: &str) -> Result<Artist, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    parse_artist_response(&response, browse_id)
}

pub(super) fn parse_artist_response(response: &Value, browse_id: &str) -> Result<Artist, Error> {
    let (primary, secondary) = browse_sections(response);
    let sections = primary.into_iter().chain(secondary).flatten();
    let header =
        find_artist_header(response, sections.clone()).ok_or(Error::ArtistCompatibility)?;
    let title = joined_text(&header["title"]).ok_or(Error::ArtistCompatibility)?;
    let description = joined_text(&header["description"])
        .or_else(|| {
            joined_text(&header["description"]["musicDescriptionShelfRenderer"]["description"])
        })
        .or_else(|| {
            sections.clone().find_map(|section| {
                joined_text(&section["musicDescriptionShelfRenderer"]["description"])
            })
        });
    let top_tracks = sections
        .clone()
        .filter_map(|section| section["musicShelfRenderer"]["contents"].as_array())
        .map(|rows| rows.iter().filter_map(parse_track).collect::<Vec<_>>())
        .find(|tracks| !tracks.is_empty())
        .unwrap_or_default();

    let mut seen_albums = HashSet::new();
    let albums = sections
        .flat_map(|section| {
            [
                &section["musicCarouselShelfRenderer"]["contents"],
                &section["gridRenderer"]["items"],
                &section["musicShelfRenderer"]["contents"],
            ]
            .into_iter()
            .filter_map(Value::as_array)
            .flatten()
        })
        .filter_map(parse_release)
        .filter(|album| seen_albums.insert(album.browse_id.clone()))
        .map(|mut album| {
            if album.artists.is_empty() {
                album.artists.push(title.clone());
            }
            album
        })
        .collect();

    Ok(Artist {
        browse_id: browse_id.to_owned(),
        title,
        description,
        thumbnails: artwork(header),
        top_tracks,
        albums,
    })
}

pub(super) fn find_artist_header<'a>(
    response: &'a Value,
    sections: impl Iterator<Item = &'a Value>,
) -> Option<&'a Value> {
    find_header(
        response,
        sections,
        &[
            "musicImmersiveHeaderRenderer",
            "musicVisualHeaderRenderer",
            "musicResponsiveHeaderRenderer",
        ],
    )
}

pub(super) fn parse_modern_album(
    body: &[u8],
    browse_id: &str,
) -> Result<crate::AlbumDetails, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let (primary, secondary) = browse_sections(&response);
    let sections = primary.into_iter().chain(secondary).flatten();
    let header = find_header(
        &response,
        sections,
        &[
            "musicResponsiveHeaderRenderer",
            "musicDetailHeaderRenderer",
            "musicEditablePlaylistDetailHeaderRenderer",
        ],
    )
    .ok_or(Error::AlbumCompatibility)?;
    let title = joined_text(&header["title"]).ok_or(Error::AlbumCompatibility)?;
    let thumbnails = artwork(header);
    let mut artists = artist_names(&header["straplineTextOne"]);
    if artists.is_empty() {
        artists.extend(joined_text(&header["straplineTextOne"]));
    }
    if artists.is_empty() {
        artists = linked_artists(&header["subtitle"]);
    }

    // The secondary column holds the album queue on two-column pages.
    let secondary_tracks = secondary.and_then(album_tracks);
    let mut tracks = match secondary_tracks {
        Some(tracks) if !tracks.is_empty() => tracks,
        empty => primary
            .and_then(album_tracks)
            .or(empty)
            .ok_or(Error::AlbumCompatibility)?,
    };
    for track in &mut tracks {
        if track.artists.is_empty() {
            track.artists.clone_from(&artists);
        }
        if track.thumbnails.is_empty() {
            track.thumbnails.clone_from(&thumbnails);
        }
        track.album_title.get_or_insert_with(|| title.clone());
    }

    Ok(crate::AlbumDetails {
        audio_playlist_id: album_audio_playlist_id(header),
        album: Album {
            browse_id: browse_id.to_owned(),
            title,
            artists,
            tracks,
            thumbnails,
        },
    })
}

fn album_audio_playlist_id(header: &Value) -> Option<String> {
    let endpoint = |button: &Value| {
        [
            "/watchEndpoint/playlistId",
            "/watchPlaylistEndpoint/playlistId",
        ]
        .into_iter()
        .find_map(|path| button.pointer(path)?.as_str())
        .filter(|id| {
            id.strip_prefix("OLAK5uy_")
                .is_some_and(crate::is_catalog_browse_id)
        })
        .map(str::to_owned)
    };
    header["buttons"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|button| endpoint(&button["musicPlayButtonRenderer"]["playNavigationEndpoint"]))
        .or_else(|| {
            header["menu"]["menuRenderer"]["topLevelButtons"]
                .as_array()
                .into_iter()
                .flatten()
                .find_map(|button| endpoint(&button["buttonRenderer"]["navigationEndpoint"]))
        })
}

pub(super) fn browse_sections(response: &Value) -> (Option<&[Value]>, Option<&[Value]>) {
    let contents = &response["contents"];
    let two_columns = &contents["twoColumnBrowseResultsRenderer"];
    let tabs = two_columns["tabs"]
        .as_array()
        .or_else(|| contents["singleColumnBrowseResultsRenderer"]["tabs"].as_array());
    let tab = tabs.and_then(|tabs| {
        tabs.iter()
            .find(|tab| tab["tabRenderer"]["selected"].as_bool() == Some(true))
            .or_else(|| tabs.first())
    });
    let primary = tab
        .and_then(|tab| section_list(&tab["tabRenderer"]["content"]))
        .or_else(|| section_list(&contents["singleColumnBrowseResultsRenderer"]))
        .or_else(|| section_list(contents));
    (primary, section_list(&two_columns["secondaryContents"]))
}

fn section_list(container: &Value) -> Option<&[Value]> {
    container["sectionListRenderer"]["contents"]
        .as_array()
        .map(Vec::as_slice)
}

pub(super) fn find_header<'a>(
    response: &'a Value,
    sections: impl Iterator<Item = &'a Value>,
    keys: &[&str],
) -> Option<&'a Value> {
    std::iter::once(&response["header"])
        .chain(sections)
        .find_map(|container| {
            keys.iter().find_map(|key| {
                let header = container.get(*key)?;
                if *key == "musicEditablePlaylistDetailHeaderRenderer" {
                    header["header"].get("musicResponsiveHeaderRenderer")
                } else {
                    header.is_object().then_some(header)
                }
            })
        })
}

pub(super) fn artwork(renderer: &Value) -> Vec<TrackThumbnail> {
    let images = parse_thumbnails(&renderer["thumbnail"]);
    if images.is_empty() {
        parse_thumbnails(&renderer["thumbnailRenderer"])
    } else {
        images
    }
}

fn linked_artists(text: &Value) -> Vec<String> {
    text_runs(text)
        .iter()
        .filter(|run| is_linked_artist(run))
        .filter_map(|run| run["text"].as_str().map(str::trim))
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .collect()
}

fn parse_release(item: &Value) -> Option<AlbumSummary> {
    if let Some(album) = parse_album_summary(item) {
        return Some(album);
    }
    let row = &item["musicTwoRowItemRenderer"];
    let endpoint = &row["navigationEndpoint"];
    if browse_page_type(endpoint) != Some("MUSIC_PAGE_TYPE_ALBUM") {
        return None;
    }
    let browse_id = endpoint["browseEndpoint"]["browseId"]
        .as_str()
        .filter(|id| is_album_browse_id(id))?;
    Some(AlbumSummary {
        browse_id: browse_id.to_owned(),
        title: joined_text(&row["title"])?,
        artists: linked_artists(&row["subtitle"]),
        thumbnails: artwork(row),
    })
}

fn album_tracks(sections: &[Value]) -> Option<Vec<Track>> {
    let mut tracks = Vec::new();
    let mut recognized = sections.is_empty();
    for section in sections {
        if let Some(shelf) = section
            .get("musicShelfRenderer")
            .or_else(|| section.get("musicPlaylistShelfRenderer"))
        {
            let rows = shelf["contents"].as_array()?;
            recognized = true;
            tracks.extend(rows.iter().filter_map(parse_track));
        }
    }
    recognized.then_some(tracks)
}

#[cfg(test)]
mod tests {
    use super::{parse_artist, parse_modern_album};
    use crate::Error;
    use serde_json::{Value, json};

    fn thumbnail(url: &str) -> Value {
        json!({"musicThumbnailRenderer":{"thumbnail":{"thumbnails":[{"url":url,"width":120,"height":120}]}}})
    }

    fn track(id: &str, title: &str) -> Value {
        json!({"musicResponsiveListItemRenderer":{
            "playlistItemData":{"videoId":id},
            "flexColumns":[{"musicResponsiveListItemFlexColumnRenderer":{"text":{"runs":[{"text":title}]}}}]
        }})
    }

    fn album_card(id: &str, title: &str) -> Value {
        json!({"musicTwoRowItemRenderer":{
            "title":{"runs":[{"text":title}]},
            "subtitle":{"runs":[{"text":"Album"},{"text":" • "},{"text":"1984"}]},
            "navigationEndpoint":{"browseEndpoint":{"browseId":id,"browseEndpointContextSupportedConfigs":{
                "browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}
            }}},
            "thumbnailRenderer":thumbnail("https://images.example/album.jpg")
        }})
    }

    fn tab(sections: Vec<Value>) -> Value {
        json!({"tabRenderer":{"selected":true,"content":{"sectionListRenderer":{"contents":sections}}}})
    }

    #[test]
    fn reads_artist_header_top_tracks_and_unique_releases() {
        let value = json!({
            "header":{"musicImmersiveHeaderRenderer":{
                "title":{"runs":[{"text":"Prince"}]},
                "thumbnail":thumbnail("https://images.example/prince.jpg")
            }},
            "contents":{"singleColumnBrowseResultsRenderer":{"tabs":[tab(vec![
                json!({"musicShelfRenderer":{"contents":[track("p7YXXieghto", "When Doves Cry") ]}}),
                json!({"musicCarouselShelfRenderer":{"contents":[
                    album_card("MPREbTestAlbum", "Purple Rain"),
                    album_card("MPREbTestAlbum", "Purple Rain")
                ]}}),
                json!({"musicDescriptionShelfRenderer":{"description":{"simpleText":"Artist biography"}}})
            ])]}}
        });
        let artist = parse_artist(&serde_json::to_vec(&value).unwrap(), "UCPrince").unwrap();
        assert_eq!(artist.browse_id, "UCPrince");
        assert_eq!(artist.title, "Prince");
        assert_eq!(artist.description.as_deref(), Some("Artist biography"));
        assert_eq!(artist.thumbnails[0].width, Some(120));
        assert_eq!(artist.top_tracks[0].title, "When Doves Cry");
        assert_eq!(artist.albums.len(), 1);
        assert_eq!(artist.albums[0].artists, ["Prince"]);
        assert_eq!(
            artist.albums[0].thumbnails[0].url,
            "https://images.example/album.jpg"
        );
    }

    #[test]
    fn reads_album_from_a_detail_header_and_single_column_shelf() {
        let value = json!({
            "header":{"musicDetailHeaderRenderer":{
                "title":{"simpleText":"Purple Rain"},
                "straplineTextOne":{"simpleText":"Prince"},
                "thumbnail":thumbnail("https://images.example/album.jpg")
            }},
            "contents":{"singleColumnBrowseResultsRenderer":{"tabs":[tab(vec![
                json!({"musicShelfRenderer":{"contents":[track("p7YXXieghto", "When Doves Cry") ]}})
            ])]}}
        });
        let album = parse_modern_album(&serde_json::to_vec(&value).unwrap(), "MPREbTestAlbum")
            .unwrap()
            .album;
        assert_eq!(album.title, "Purple Rain");
        assert_eq!(album.artists, ["Prince"]);
        assert_eq!(album.tracks[0].artists, ["Prince"]);
        assert_eq!(album.tracks[0].album_title.as_deref(), Some("Purple Rain"));
        assert_eq!(album.tracks[0].thumbnails, album.thumbnails);
    }

    #[test]
    fn existing_two_column_albums_and_invalid_responses_are_still_supported() {
        let album = parse_modern_album(
            include_bytes!("../../tests/fixtures/album.json"),
            "MPREbTestAlbum",
        )
        .unwrap()
        .album;
        assert_eq!(album.tracks.len(), 2);
        assert!(matches!(
            parse_modern_album(b"{}", "MPREbTestAlbum"),
            Err(Error::AlbumCompatibility)
        ));
        assert!(matches!(
            parse_artist(b"{}", "UCPrince"),
            Err(Error::ArtistCompatibility)
        ));
        assert!(matches!(parse_artist(b"{", "UCPrince"), Err(Error::Decode)));
    }
}
