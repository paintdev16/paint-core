use serde_json::Value;

use crate::{CatalogRow, Error, HomeChip, HomePage, HomeSection};

use super::catalog::{parse_card_row, parse_row, row_cursor, section_title};
use super::continuation_token;

pub(super) fn parse_home_page(body: &[u8]) -> Result<(HomePage, Option<String>), Error> {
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
        .filter_map(parse_chip)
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
        if let Some(section) = parse_section(item) {
            append_direct_rows(&mut sections, &mut direct_rows);
            sections.push(section);
        } else if let Some(row) = parse_row(item) {
            direct_rows.push(row);
        }
    }
    append_direct_rows(&mut sections, &mut direct_rows);
    let recognized = !contents.is_empty()
        || initial["header"]["chipCloudRenderer"].is_object()
        || !initial.is_object();
    if !recognized {
        return Err(Error::Compatibility);
    }
    let continuation = continuation_token(section_list)
        .or_else(|| contents.iter().find_map(row_cursor))
        .map(|token| token.0);
    Ok((HomePage { chips, sections }, continuation))
}

fn append_direct_rows(sections: &mut Vec<HomeSection>, rows: &mut Vec<CatalogRow>) {
    if !rows.is_empty() {
        sections.push(HomeSection {
            title: None,
            strapline: None,
            thumbnail: None,
            own: false,
            rows_per_column: None,
            rows: std::mem::take(rows),
        });
    }
}

fn parse_chip(item: &Value) -> Option<HomeChip> {
    let chip = &item["chipCloudChipRenderer"];
    let title = super::joined_text(&chip["text"])?;
    let endpoint = if chip["isSelected"].as_bool() == Some(true) {
        &chip["onDeselectedCommand"]["browseEndpoint"]
    } else {
        &chip["navigationEndpoint"]["browseEndpoint"]
    };
    Some(HomeChip {
        title,
        params: endpoint["params"].as_str().map(str::to_owned),
        selected: chip["isSelected"].as_bool().unwrap_or(false),
    })
}

fn parse_section(item: &Value) -> Option<HomeSection> {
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
        return Some(HomeSection {
            title: super::joined_text(&card["title"]),
            strapline: super::joined_text(&card["subtitle"]),
            thumbnail: super::parse_thumbnails(&card["thumbnail"])
                .into_iter()
                .next(),
            own: false,
            rows_per_column: None,
            rows,
        });
    }
    let shelf = [
        "musicCarouselShelfRenderer",
        "musicShelfRenderer",
        "gridRenderer",
    ]
    .into_iter()
    .find_map(|key| item.get(key))?;
    let rows = shelf["contents"]
        .as_array()
        .or_else(|| shelf["items"].as_array())?;
    let header = &shelf["header"]["musicCarouselShelfBasicHeaderRenderer"];
    let thumbnail = &header["thumbnail"]["musicThumbnailRenderer"];
    Some(HomeSection {
        title: section_title(shelf),
        strapline: super::joined_text(&header["strapline"]),
        thumbnail: super::parse_thumbnails(&header["thumbnail"])
            .into_iter()
            .next(),
        own: super::browse_page_type(&thumbnail["onTap"]) == Some("MUSIC_PAGE_TYPE_USER_CHANNEL"),
        rows_per_column: shelf["numItemsPerColumn"]
            .as_str()
            .and_then(|value| value.parse().ok())
            .or_else(|| {
                shelf["numItemsPerColumn"]
                    .as_u64()
                    .and_then(|n| usize::try_from(n).ok())
            }),
        rows: rows.iter().filter_map(parse_row).collect(),
    })
}
