use std::collections::HashSet;

use serde_json::{Value, json};

use crate::{
    CatalogFeatured, CatalogRow, CatalogSearchPage, CatalogSection, Continuation, Error,
    SearchCategory, SuggestedTrackKind, SuggestionHit,
};

use super::{
    browse_page_type, continuation_token, joined_text, parse_suggestion_hit, parse_token, text_runs,
};

pub(super) fn parse_catalog_search(
    body: &[u8],
    category: SearchCategory,
) -> Result<CatalogSearchPage, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let mut page = CatalogSearchPage::default();
    let tabs = response["contents"]["tabbedSearchResultsRenderer"]["tabs"].as_array();
    let initial = tabs
        .and_then(|tabs| {
            tabs.iter()
                .find(|tab| tab["tabRenderer"]["selected"] == true)
                .or_else(|| tabs.first())
        })
        .map(|tab| &tab["tabRenderer"]["content"]["sectionListRenderer"])
        .unwrap_or(&response["contents"]["sectionListRenderer"]);
    let continuations = &response["continuationContents"];
    if let Some(sections) = initial["contents"].as_array() {
        append_sections(&mut page, sections, continuation_token(initial), category)?;
    } else if let Some(sections) = continuations["sectionListContinuation"]["contents"].as_array() {
        append_sections(
            &mut page,
            sections,
            continuation_token(&continuations["sectionListContinuation"]),
            category,
        )?;
    } else if let Some(rows) = continuations["musicShelfContinuation"]["contents"].as_array() {
        let rows = read_rows(&mut page, rows, category);
        append_section(&mut page, None, rows);
        page.continuation =
            continuation_token(&continuations["musicShelfContinuation"]).or(page.continuation);
    } else {
        let mut recognized = false;
        for key in ["onResponseReceivedActions", "onResponseReceivedCommands"] {
            for command in response[key].as_array().into_iter().flatten() {
                for action in [
                    "appendContinuationItemsAction",
                    "reloadContinuationItemsCommand",
                ] {
                    if let Some(rows) = command[action]["continuationItems"].as_array() {
                        recognized = true;
                        append_sections(&mut page, rows, None, category)?;
                    }
                }
            }
        }
        if !recognized {
            return Err(Error::Compatibility);
        }
    }
    let mut seen = HashSet::new();
    page.hits.retain(|hit| {
        let (kind, id) = hit.dedup_key();
        seen.insert((kind, id.to_owned()))
    });
    Ok(page)
}

fn append_sections(
    page: &mut CatalogSearchPage,
    sections: &[Value],
    global_cursor: Option<Continuation>,
    category: SearchCategory,
) -> Result<(), Error> {
    let mut recognized = sections.is_empty();
    let global_cursor = global_cursor.or_else(|| sections.iter().find_map(row_cursor));
    for section in sections {
        let shelf = [
            "musicShelfRenderer",
            "musicCarouselShelfRenderer",
            "gridRenderer",
        ]
        .into_iter()
        .find_map(|name| section.get(name));
        if let Some(shelf) = shelf {
            let rows = shelf["contents"]
                .as_array()
                .or_else(|| shelf["items"].as_array())
                .ok_or(Error::Compatibility)?;
            recognized = true;
            if page.continuation.is_none() {
                page.continuation = continuation_token(shelf);
            }
            let rows = read_rows(page, rows, category);
            append_section(page, section_title(shelf), rows);
        } else if let Some(card) = section.get("musicCardShelfRenderer") {
            recognized = true;
            append_card(page, card, category);
        } else if let Some(items) = section.get("itemSectionRenderer")
            && let Some(rows) = items["contents"].as_array()
        {
            recognized = true;
            let rows = read_rows(page, rows, category);
            append_section(page, section_title(items), rows);
        } else if section["messageRenderer"].is_object()
            || section["continuationItemRenderer"].is_object()
        {
            recognized = true;
        } else if section["musicResponsiveListItemRenderer"].is_object()
            || section["musicTwoRowItemRenderer"].is_object()
        {
            recognized = true;
            let rows = read_rows(page, std::slice::from_ref(section), category);
            append_section(page, None, rows);
        }
    }
    if !recognized {
        return Err(Error::Compatibility);
    }
    // On the mixed page, a shelf continuation belongs to only that shelf.
    if matches!(category, SearchCategory::All) {
        page.continuation = global_cursor;
    } else {
        page.continuation = page.continuation.take().or(global_cursor);
    }
    Ok(())
}

fn read_rows(
    page: &mut CatalogSearchPage,
    items: &[Value],
    category: SearchCategory,
) -> Vec<CatalogRow> {
    if page.continuation.is_none() {
        page.continuation = items.iter().find_map(row_cursor);
    }
    items
        .iter()
        .filter_map(parse_row)
        .filter(|row| matches_category(category, &row.hit))
        .collect()
}

pub(super) fn parse_row(item: &Value) -> Option<CatalogRow> {
    if let Some(card) = item.get("musicTwoRowItemRenderer") {
        return parse_card_row(card);
    }
    if let Some(episode) = super::podcast::multi_row_episode(item) {
        return Some(CatalogRow {
            hit: SuggestionHit::PodcastEpisode(episode),
            subtitle: joined_text(&item["musicMultiRowListItemRenderer"]["subtitle"]),
            credits_browse_id: None,
        });
    }
    let hit = parse_suggestion_hit(item)?;
    let subtitle = &item["musicResponsiveListItemRenderer"]["flexColumns"][1]["musicResponsiveListItemFlexColumnRenderer"]
        ["text"];
    Some(CatalogRow {
        hit,
        subtitle: joined_text(subtitle),
        credits_browse_id: credits_browse_id(&item["musicResponsiveListItemRenderer"]["menu"]),
    })
}

fn append_card(page: &mut CatalogSearchPage, card: &Value, category: SearchCategory) {
    let result = parse_card_row(card).filter(|row| matches_category(category, &row.hit));
    let items = card["contents"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default();
    let title = items
        .iter()
        .find_map(|item| joined_text(&item["messageRenderer"]["text"]));
    let rows = read_rows(page, items, category);
    if page.featured.is_none()
        && let Some(result) = result
    {
        page.hits.push(result.hit.clone());
        page.hits.extend(rows.iter().map(|row| row.hit.clone()));
        let related = (!rows.is_empty()).then_some(CatalogSection { title, rows });
        page.featured = Some(CatalogFeatured { result, related });
    } else {
        if let Some(result) = result {
            append_section(page, None, vec![result]);
        }
        append_section(page, title, rows);
    }
}

fn append_section(page: &mut CatalogSearchPage, title: Option<String>, rows: Vec<CatalogRow>) {
    if rows.is_empty() {
        return;
    }
    page.hits.extend(rows.iter().map(|row| row.hit.clone()));
    if title.is_none()
        && let Some(last) = page.sections.last_mut()
        && last.title.is_none()
    {
        last.rows.extend(rows);
    } else {
        page.sections.push(CatalogSection { title, rows });
    }
}

pub(super) fn section_title(section: &Value) -> Option<String> {
    [
        &section["title"],
        &section["header"]["title"],
        &section["header"]["musicCarouselShelfBasicHeaderRenderer"]["title"],
        &section["header"]["musicShelfHeaderRenderer"]["title"],
        &section["header"]["gridHeaderRenderer"]["title"],
    ]
    .into_iter()
    .find_map(joined_text)
}

pub(super) fn row_cursor(row: &Value) -> Option<Continuation> {
    parse_token(
        &row["continuationItemRenderer"]["continuationEndpoint"]["continuationCommand"]["token"],
    )
}

fn matches_category(category: SearchCategory, hit: &SuggestionHit) -> bool {
    match (category, hit) {
        (SearchCategory::All, _)
        | (SearchCategory::Artists, SuggestionHit::Artist { .. })
        | (SearchCategory::Albums, SuggestionHit::Album { .. })
        | (SearchCategory::Podcasts, SuggestionHit::PodcastShow(_))
        | (SearchCategory::Episodes, SuggestionHit::PodcastEpisode(_))
        | (
            SearchCategory::CommunityPlaylists | SearchCategory::FeaturedPlaylists,
            SuggestionHit::Playlist(_),
        ) => true,
        (SearchCategory::Songs, SuggestionHit::Track(_)) => true,
        (SearchCategory::Videos, SuggestionHit::Track(track)) => {
            let kind = track
                .suggestion_details
                .as_ref()
                .and_then(|details| details.kind);
            !matches!(kind, Some(SuggestedTrackKind::Song))
        }
        _ => false,
    }
}

pub(super) fn parse_card_row(card: &Value) -> Option<CatalogRow> {
    let buttons = card["buttons"].as_array().into_iter().flatten();
    let title_endpoints = text_runs(&card["title"])
        .iter()
        .map(|run| &run["navigationEndpoint"]);
    let mut endpoints = [
        &card["navigationEndpoint"],
        &card["onTap"],
        &card["titleNavigationEndpoint"],
    ]
    .into_iter()
    .chain(title_endpoints)
    .chain(buttons.map(|button| &button["buttonRenderer"]["navigationEndpoint"]));
    // An artist or album can have a play control beside its navigation link.
    let endpoint = endpoints
        .clone()
        .find(|endpoint| {
            matches!(
                browse_page_type(endpoint),
                Some(
                    "MUSIC_PAGE_TYPE_ARTIST"
                        | "MUSIC_PAGE_TYPE_USER_CHANNEL"
                        | "MUSIC_PAGE_TYPE_ALBUM"
                        | "MUSIC_PAGE_TYPE_PLAYLIST"
                        | "MUSIC_PAGE_TYPE_PODCAST_SHOW_DETAIL_PAGE"
                        | "MUSIC_PAGE_TYPE_PODCAST_EPISODE_DETAIL_PAGE"
                )
            )
        })
        .or_else(|| endpoints.find(|endpoint| endpoint["watchEndpoint"].is_object()))?;
    let thumbnail = card
        .get("thumbnail")
        .or_else(|| card.get("thumbnailRenderer"));
    // Use the same column and endpoint rules for list rows and featured cards.
    let mut row = serde_json::Map::new();
    row.insert("navigationEndpoint".into(), endpoint.clone());
    if let Some(thumbnail) = thumbnail {
        row.insert("thumbnail".into(), thumbnail.clone());
    }
    row.insert(
        "flexColumns".into(),
        json!([
            {"musicResponsiveListItemFlexColumnRenderer": {"text": card["title"]}},
            {"musicResponsiveListItemFlexColumnRenderer": {"text": card["subtitle"]}}
        ]),
    );
    for key in [
        "fixedColumns",
        "lengthText",
        "lengthSeconds",
        "approxDurationMs",
    ] {
        if let Some(value) = card.get(key) {
            row.insert(key.into(), value.clone());
        }
    }
    let hit =
        parse_suggestion_hit(&json!({"musicResponsiveListItemRenderer": Value::Object(row)}))?;
    Some(CatalogRow {
        hit,
        subtitle: joined_text(&card["subtitle"]),
        credits_browse_id: credits_browse_id(&card["menu"]),
    })
}

fn credits_browse_id(menu: &Value) -> Option<String> {
    fn find_browse_id(value: &Value) -> Option<&str> {
        if let Some(id) = value["browseEndpoint"]["browseId"]
            .as_str()
            .filter(|id| crate::client::is_song_credits_browse_id(id))
        {
            return Some(id);
        }
        match value {
            Value::Object(fields) => fields.values().find_map(find_browse_id),
            Value::Array(items) => items.iter().find_map(find_browse_id),
            _ => None,
        }
    }
    find_browse_id(menu).map(str::to_owned)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_the_featured_video_related_rows_and_artist_subtitle() {
        // Anonymous es-PE search for `pegate mas`, with tracking fields removed.
        let response = include_bytes!("../../tests/fixtures/catalog-featured-search.json");
        let page = parse_catalog_search(response, SearchCategory::All).unwrap();
        let featured = page.featured.as_ref().unwrap();
        assert!(
            matches!(&featured.result.hit, SuggestionHit::Track(track) if track.video_id == "Ob9dl7Sy2Cg"
            && !track.thumbnails.is_empty() && track.duration_seconds == Some(238))
        );
        assert!(
            featured
                .result
                .subtitle
                .as_deref()
                .unwrap()
                .contains("102\u{a0}M de visualizaciones")
        );

        let related = featured.related.as_ref().unwrap();
        assert_eq!(related.title.as_deref(), Some("Más de YouTube"));
        assert_eq!(related.rows.len(), 3);
        assert!(
            matches!(&related.rows[0].hit, SuggestionHit::Track(track) if track.video_id == "4p4_xfrpjF0")
        );

        assert_eq!(page.sections.len(), 1);
        assert!(
            matches!(&page.sections[0].rows[0].hit, SuggestionHit::Track(track) if track.video_id == "BtprzsSbQZ0")
        );
        assert!(
            matches!(&page.sections[0].rows[1].hit, SuggestionHit::Artist { title, .. } if title == "Dyland & Lenny")
        );
        assert!(
            page.sections[0].rows[1]
                .subtitle
                .as_deref()
                .unwrap()
                .contains("usuarios mensuales")
        );
        assert_eq!(page.hits.len(), 7);
    }

    #[test]
    fn search_keeps_category_order_and_skips_duplicate_rows() {
        let track = json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": "demoTrack01"},
            "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {
                "text": {"simpleText": "Canción"}
            }}]
        }});
        let card = json!({"musicCardShelfRenderer": {
            "title": {"simpleText": "Artista"},
            "navigationEndpoint": {"browseEndpoint": {
                "browseId": "UCartist",
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {
                    "pageType": "MUSIC_PAGE_TYPE_ARTIST"
                }}
            }},
            "contents": [track.clone()]
        }});
        let response = json!({"contents": {"sectionListRenderer": {"contents": [card, {
            "musicShelfRenderer": {
                "title": {"simpleText": "Canciones"},
                "contents": [track.clone()],
                "continuations": [{"nextContinuationData": {"continuation": "shelf-cursor"}}]
            }
        }, {"itemSectionRenderer": {"contents": [{"musicResponsiveListItemRenderer": {
            "navigationEndpoint": {"browseEndpoint": {"browseId": "MPREbExample",
                "browseEndpointContextSupportedConfigs": {"browseEndpointContextMusicConfig": {"pageType": "MUSIC_PAGE_TYPE_ALBUM"}}}},
            "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {"text": {"simpleText": "Álbum"}}}]
        }}]}}]}}});
        let bytes = serde_json::to_vec(&response).unwrap();
        let all = parse_catalog_search(&bytes, SearchCategory::All).unwrap();
        assert!(
            matches!(&all.hits[..], [SuggestionHit::Artist { browse_id, .. }, SuggestionHit::Track(track), SuggestionHit::Album { browse_id: album_id, .. }]
            if browse_id == "UCartist" && track.video_id == "demoTrack01" && album_id == "MPREbExample")
        );
        assert!(all.continuation.is_none());
        assert_eq!(all.sections[0].title.as_deref(), Some("Canciones"));
        assert_eq!(all.sections[0].rows.len(), 1);

        let songs = parse_catalog_search(&bytes, SearchCategory::Songs).unwrap();
        assert_eq!(songs.hits.len(), 1);
        assert_eq!(
            songs.continuation.as_ref().map(|value| value.0.as_str()),
            Some("shelf-cursor")
        );
    }

    #[test]
    fn songs_category_keeps_music_videos_while_videos_category_excludes_audio_only() {
        let omv = json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": "omvTrack001"},
            "navigationEndpoint": {"watchEndpoint": {
                "videoId": "omvTrack001",
                "watchEndpointMusicSupportedConfigs": {
                    "watchEndpointMusicConfig": {"musicVideoType": "MUSIC_VIDEO_TYPE_OMV"}
                }
            }},
            "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {
                "text": {"simpleText": "Canción con videoclip"}
            }}]
        }});
        let atv = json!({"musicResponsiveListItemRenderer": {
            "playlistItemData": {"videoId": "atvTrack001"},
            "navigationEndpoint": {"watchEndpoint": {
                "videoId": "atvTrack001",
                "watchEndpointMusicSupportedConfigs": {
                    "watchEndpointMusicConfig": {"musicVideoType": "MUSIC_VIDEO_TYPE_ATV"}
                }
            }},
            "flexColumns": [{"musicResponsiveListItemFlexColumnRenderer": {
                "text": {"simpleText": "Audio oficial"}
            }}]
        }});
        let response = json!({"contents": {"sectionListRenderer": {"contents": [{
            "musicShelfRenderer": {"contents": [omv, atv]}
        }]}}});
        let bytes = serde_json::to_vec(&response).unwrap();

        let songs = parse_catalog_search(&bytes, SearchCategory::Songs).unwrap();
        assert_eq!(songs.hits.len(), 2);

        let videos = parse_catalog_search(&bytes, SearchCategory::Videos).unwrap();
        assert!(
            matches!(&videos.hits[..], [SuggestionHit::Track(track)] if track.video_id == "omvTrack001")
        );
    }

    #[test]
    fn reads_global_cursors_and_preserves_album_navigation_on_continued_cards() {
        let response = json!({"onResponseReceivedActions": [{"appendContinuationItemsAction": {
            "continuationItems": [
                {"musicCardShelfRenderer": {
                    "title": {"runs": [{"text":"Álbum", "navigationEndpoint": {"browseEndpoint": {
                        "browseId":"MPREbExample", "browseEndpointContextSupportedConfigs": {
                            "browseEndpointContextMusicConfig":{"pageType":"MUSIC_PAGE_TYPE_ALBUM"}
                        }
                    }}}]},
                    "onTap": {"watchEndpoint": {"videoId":"demoTrack01"}}
                }},
                {"continuationItemRenderer": {"continuationEndpoint": {
                    "continuationCommand":{"token":"catalog-next"}
                }}}
            ]
        }}]});
        let page =
            parse_catalog_search(&serde_json::to_vec(&response).unwrap(), SearchCategory::All)
                .unwrap();
        assert!(
            matches!(&page.hits[..], [SuggestionHit::Album { browse_id, .. }] if browse_id == "MPREbExample")
        );
        assert_eq!(page.continuation.unwrap().0, "catalog-next");
    }
}
