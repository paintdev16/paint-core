use serde_json::Value;

use crate::home_feed::{
    HomeCompositionMode, HomeFeedChip, HomeFeedItem, HomeFeedPage, HomeFeedSection,
    HomeSectionNavigation, HomeSectionPresentation, HomeSectionProvenance, classify_section,
    stable_chip_id, stable_section_id,
};
use crate::{CatalogRow, Error, HomePage};

use super::catalog::{parse_card_row, parse_row, row_cursor, section_title};
use super::continuation_token;

pub(super) fn parse_home_page(body: &[u8]) -> Result<(HomePage, Option<String>), Error> {
    let (rich, continuation) = parse_rich_home_page(body)?;
    Ok((rich.to_legacy_page(), continuation))
}

pub(super) fn parse_rich_home_page(body: &[u8]) -> Result<(HomeFeedPage, Option<String>), Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let contents_root = &response["contents"];
    let tabbed = &contents_root["singleColumnBrowseResultsRenderer"]["tabs"][0]["tabRenderer"]["content"]
        ["sectionListRenderer"];
    let initial = if tabbed.is_object() {
        tabbed
    } else {
        &contents_root["sectionListRenderer"]
    };
    let section_list = if initial.is_object() {
        initial
    } else {
        &response["continuationContents"]["sectionListContinuation"]
    };
    let chips = initial["header"]["chipCloudRenderer"]["chips"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(parse_rich_chip)
        .collect();
    let contents = section_list["contents"]
        .as_array()
        .or_else(|| {
            response["onResponseReceivedActions"]
                .as_array()?
                .iter()
                .find_map(|action| {
                    action["appendContinuationItemsAction"]["continuationItems"].as_array()
                })
        })
        .or_else(|| {
            response["onResponseReceivedCommands"]
                .as_array()?
                .iter()
                .find_map(|action| {
                    action["appendContinuationItemsAction"]["continuationItems"].as_array()
                })
        })
        .ok_or(Error::Compatibility)?;

    let mut sections = Vec::new();
    let mut direct_rows = Vec::new();
    for item in contents {
        if let Some(section) = parse_rich_section(item, sections.len()) {
            append_direct_rich_rows(&mut sections, &mut direct_rows);
            sections.push(section);
        } else if let Some(row) = parse_row(item) {
            direct_rows.push(row);
        }
    }
    append_direct_rich_rows(&mut sections, &mut direct_rows);
    let recognized = !contents.is_empty()
        || initial["header"]["chipCloudRenderer"].is_object()
        || !initial.is_object();
    if !recognized {
        return Err(Error::Compatibility);
    }
    let continuation = continuation_token(section_list)
        .or_else(|| contents.iter().find_map(row_cursor))
        .map(|token| token.0);
    Ok((
        HomeFeedPage {
            chips,
            sections,
            continuation: continuation.clone(),
            composition_mode: HomeCompositionMode::Original,
            stale: false,
        },
        continuation,
    ))
}

fn append_direct_rich_rows(sections: &mut Vec<HomeFeedSection>, rows: &mut Vec<CatalogRow>) {
    if rows.is_empty() {
        return;
    }
    let index = sections.len();
    let items: Vec<HomeFeedItem> = std::mem::take(rows)
        .iter()
        .map(HomeFeedItem::from)
        .collect();
    let presentation = HomeSectionPresentation::VerticalList;
    let kind = classify_section(None, None, false, None, presentation, None, &items);
    let id = stable_section_id(None, None, index, HomeSectionProvenance::Official);
    sections.push(HomeFeedSection {
        id,
        title: None,
        subtitle: None,
        thumbnail: None,
        own: false,
        kind,
        presentation,
        items_per_column: None,
        navigation: None,
        provenance: HomeSectionProvenance::Official,
        raw_renderer: None,
        items,
    });
}

fn parse_rich_chip(item: &Value) -> Option<HomeFeedChip> {
    let chip = &item["chipCloudChipRenderer"];
    let title = super::joined_text(&chip["text"])?;
    let selected = chip["isSelected"].as_bool().unwrap_or(false);
    let endpoint = if selected {
        &chip["onDeselectedCommand"]["browseEndpoint"]
    } else {
        &chip["navigationEndpoint"]["browseEndpoint"]
    };
    let params = endpoint["params"].as_str().map(str::to_owned);
    let browse_id = endpoint["browseId"].as_str().map(str::to_owned);
    let id = stable_chip_id(&title, params.as_deref());
    Some(HomeFeedChip {
        id,
        title,
        params,
        browse_id,
        selected,
    })
}

fn parse_navigation(header: &Value, shelf: &Value) -> Option<HomeSectionNavigation> {
    let more_button = &header["moreContentButton"]["buttonRenderer"];
    let browse_endpoint = if more_button["navigationEndpoint"]["browseEndpoint"].is_object() {
        &more_button["navigationEndpoint"]["browseEndpoint"]
    } else if more_button["command"]["browseEndpoint"].is_object() {
        &more_button["command"]["browseEndpoint"]
    } else if header["title"]["runs"][0]["navigationEndpoint"]["browseEndpoint"].is_object() {
        &header["title"]["runs"][0]["navigationEndpoint"]["browseEndpoint"]
    } else if header["thumbnail"]["musicThumbnailRenderer"]["onTap"]["browseEndpoint"].is_object() {
        &header["thumbnail"]["musicThumbnailRenderer"]["onTap"]["browseEndpoint"]
    } else {
        &shelf["endpoint"]["browseEndpoint"]
    };
    let watch_endpoint = if more_button["navigationEndpoint"]["watchPlaylistEndpoint"].is_object() {
        &more_button["navigationEndpoint"]["watchPlaylistEndpoint"]
    } else {
        &header["moreContentButton"]["buttonRenderer"]["command"]["watchPlaylistEndpoint"]
    };
    let browse_id = browse_endpoint["browseId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let params = browse_endpoint["params"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned);
    let playlist_id = watch_endpoint["playlistId"]
        .as_str()
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .or_else(|| {
            browse_id
                .as_deref()
                .and_then(|id| id.strip_prefix("VL"))
                .map(str::to_owned)
        });
    let label = super::joined_text(&more_button["text"]);
    let nav = HomeSectionNavigation {
        browse_id,
        params,
        playlist_id,
        label,
    };
    (!nav.is_empty()).then_some(nav)
}

fn parse_rich_section(item: &Value, index: usize) -> Option<HomeFeedSection> {
    if let Some(card) = item.get("musicCardShelfRenderer") {
        let mut rows = parse_card_row(card).into_iter().collect::<Vec<_>>();
        rows.extend(
            card["contents"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(parse_row),
        );
        if rows.is_empty() {
            return None;
        }
        let title = super::joined_text(&card["title"]);
        let subtitle = super::joined_text(&card["subtitle"]);
        let thumbnail = super::parse_thumbnails(&card["thumbnail"])
            .into_iter()
            .next();
        let navigation =
            parse_navigation(&card["header"]["musicCardShelfHeaderBasicRenderer"], card);
        let items: Vec<HomeFeedItem> = rows.iter().map(HomeFeedItem::from).collect();
        let presentation = HomeSectionPresentation::FeaturedCard;
        let kind = classify_section(
            title.as_deref(),
            subtitle.as_deref(),
            false,
            navigation.as_ref(),
            presentation,
            None,
            &items,
        );
        let id = stable_section_id(
            title.as_deref(),
            navigation.as_ref(),
            index,
            HomeSectionProvenance::Official,
        );
        return Some(HomeFeedSection {
            id,
            title,
            subtitle,
            thumbnail,
            own: false,
            kind,
            presentation,
            items_per_column: None,
            navigation,
            provenance: HomeSectionProvenance::Official,
            raw_renderer: Some("musicCardShelfRenderer".to_owned()),
            items,
        });
    }

    let known = [
        "musicCarouselShelfRenderer",
        "musicShelfRenderer",
        "gridRenderer",
    ]
    .into_iter()
    .find_map(|key| item.get(key).map(|shelf| (key, shelf)));

    // Generic fallback for unknown section renderers that contain parseable rows.
    let (renderer_name, shelf) = known.or_else(|| {
        let obj = item.as_object()?;
        obj.iter().find_map(|(key, value)| {
            if value.is_object()
                && (value["contents"].is_array() || value["items"].is_array())
                && key.ends_with("Renderer")
            {
                Some((key.as_str(), value))
            } else {
                None
            }
        })
    })?;

    let rows = shelf["contents"]
        .as_array()
        .or_else(|| shelf["items"].as_array())?;
    let parsed_rows: Vec<CatalogRow> = rows.iter().filter_map(parse_row).collect();
    if parsed_rows.is_empty() && known.is_none() {
        return None;
    }

    let header = if shelf["header"]["musicCarouselShelfBasicHeaderRenderer"].is_object() {
        &shelf["header"]["musicCarouselShelfBasicHeaderRenderer"]
    } else if shelf["header"]["gridHeaderRenderer"].is_object() {
        &shelf["header"]["gridHeaderRenderer"]
    } else {
        &shelf["header"]
    };
    let thumbnail_node = &header["thumbnail"]["musicThumbnailRenderer"];
    let title = section_title(shelf);
    let subtitle =
        super::joined_text(&header["strapline"]).or_else(|| super::joined_text(&shelf["subtitle"]));
    let thumbnail = super::parse_thumbnails(&header["thumbnail"])
        .into_iter()
        .next();
    let own =
        super::browse_page_type(&thumbnail_node["onTap"]) == Some("MUSIC_PAGE_TYPE_USER_CHANNEL");
    let items_per_column = shelf["numItemsPerColumn"]
        .as_str()
        .and_then(|value| value.parse().ok())
        .or_else(|| {
            shelf["numItemsPerColumn"]
                .as_u64()
                .and_then(|n| usize::try_from(n).ok())
        });
    let presentation = match renderer_name {
        "musicCarouselShelfRenderer" if items_per_column.is_some_and(|n| n > 1) => {
            HomeSectionPresentation::MultiRowHorizontalList
        }
        "musicCarouselShelfRenderer" => HomeSectionPresentation::HorizontalCarousel,
        "musicShelfRenderer" => HomeSectionPresentation::VerticalList,
        "gridRenderer" => HomeSectionPresentation::Grid,
        _ => HomeSectionPresentation::Unknown,
    };
    let navigation = parse_navigation(header, shelf);
    let items: Vec<HomeFeedItem> = parsed_rows.iter().map(HomeFeedItem::from).collect();
    let kind = classify_section(
        title.as_deref(),
        subtitle.as_deref(),
        own,
        navigation.as_ref(),
        presentation,
        items_per_column,
        &items,
    );
    let id = stable_section_id(
        title.as_deref(),
        navigation.as_ref(),
        index,
        HomeSectionProvenance::Official,
    );

    Some(HomeFeedSection {
        id,
        title,
        subtitle,
        thumbnail,
        own,
        kind,
        presentation,
        items_per_column,
        navigation,
        provenance: HomeSectionProvenance::Official,
        raw_renderer: Some(renderer_name.to_owned()),
        items,
    })
}
