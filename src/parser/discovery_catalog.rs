use serde_json::Value;

use crate::client::discovery_catalog::{
    ArtistCatalogLink, ArtistCatalogPage, ArtistCatalogSection, ArtistCursorTransport,
    ArtistSectionContinuation, ArtistSectionPage,
};
use crate::{CatalogRow, Continuation, Error, is_catalog_browse_id};

use super::{browse, catalog, continuation_token, text_runs};

type PageCursor = (Continuation, ArtistCursorTransport);

pub(crate) fn parse_artist_catalog(
    body: &[u8],
    browse_id: &str,
) -> Result<ArtistCatalogPage, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let artist = browse::parse_artist_response(&response, browse_id)?;
    let (primary, secondary) = browse::browse_sections(&response);
    let sections = primary.into_iter().chain(secondary).flatten();
    let header = browse::find_artist_header(&response, sections.clone())
        .ok_or(Error::ArtistCompatibility)?;
    let subscription_channel_id =
        header["subscriptionButton"]["subscribeButtonRenderer"]["channelId"]
            .as_str()
            .filter(|id| id.strip_prefix("UC").is_some_and(is_catalog_browse_id))
            .map(str::to_owned);
    let radio = &header["startRadioButton"]["buttonRenderer"]["navigationEndpoint"];
    let radio_playlist_id = ["watchPlaylistEndpoint", "watchEndpoint"]
        .iter()
        .filter_map(|key| radio[*key]["playlistId"].as_str())
        .find(|id| id.strip_prefix("RD").is_some_and(is_catalog_browse_id))
        .map(str::to_owned);
    let sections = sections
        .filter_map(|section| {
            let shelf = artist_shelf(section)?;
            let rows = shelf_items(shelf)?
                .iter()
                .filter_map(catalog::parse_row)
                .collect::<Vec<_>>();
            let browse_link = artist_shelf_link(shelf);
            (!rows.is_empty() || browse_link.is_some()).then(|| ArtistCatalogSection {
                title: catalog::section_title(shelf),
                rows,
                browse_link,
            })
        })
        .collect();
    Ok(ArtistCatalogPage {
        artist,
        sections,
        subscription_channel_id,
        radio_playlist_id,
    })
}

pub(crate) fn parse_artist_section_page(
    body: &[u8],
    link: &ArtistCatalogLink,
) -> Result<ArtistSectionPage, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let mut rows = Vec::new();
    let mut token = None;
    let mut recognized = false;
    let (primary, secondary) = browse::browse_sections(&response);
    for sections in primary.into_iter().chain(secondary) {
        recognized |= sections.is_empty();
        for shelf in sections.iter().filter_map(artist_shelf) {
            recognized |= append_shelf(shelf, &mut rows, &mut token);
        }
        token = token.or_else(|| command_cursor(sections));
    }
    let continuations = &response["continuationContents"];
    for kind in [
        "gridContinuation",
        "musicShelfContinuation",
        "musicPlaylistShelfContinuation",
    ] {
        recognized |= append_shelf(&continuations[kind], &mut rows, &mut token);
    }
    if let Some(items) = continuations["sectionListContinuation"]["contents"].as_array() {
        recognized |= items.is_empty();
        for shelf in items.iter().filter_map(artist_shelf) {
            recognized |= append_shelf(shelf, &mut rows, &mut token);
        }
        token = token.or_else(|| legacy_cursor(&continuations["sectionListContinuation"]));
        token = token.or_else(|| command_cursor(items));
    }
    for command_key in ["onResponseReceivedActions", "onResponseReceivedCommands"] {
        for command in response[command_key].as_array().into_iter().flatten() {
            for action in [
                "appendContinuationItemsAction",
                "reloadContinuationItemsCommand",
            ] {
                if let Some(items) = command[action]["continuationItems"].as_array() {
                    recognized = true;
                    append_rows(items, &mut rows, &mut token);
                }
            }
        }
    }
    if !recognized {
        return Err(Error::ArtistCompatibility);
    }
    Ok(ArtistSectionPage {
        rows,
        continuation: token
            .or_else(|| initial_section_list_cursor(&response))
            .map(|(token, transport)| ArtistSectionContinuation {
                link: link.clone(),
                token: token.0,
                transport,
            }),
    })
}

fn initial_section_list_cursor(response: &Value) -> Option<PageCursor> {
    let contents = &response["contents"];
    let two = &contents["twoColumnBrowseResultsRenderer"];
    let single = &contents["singleColumnBrowseResultsRenderer"];
    let tabs = two["tabs"].as_array().or_else(|| single["tabs"].as_array());
    let selected_tab = tabs.and_then(|tabs| {
        tabs.iter()
            .find(|tab| tab["tabRenderer"]["selected"].as_bool() == Some(true))
            .or_else(|| tabs.first())
    });
    let tab_content = selected_tab.map(|tab| &tab["tabRenderer"]["content"]);
    let primary = tab_content
        .into_iter()
        .chain([single, contents])
        .map(|container| &container["sectionListRenderer"])
        .find(|section| section["contents"].is_array());
    primary
        .and_then(legacy_cursor)
        .or_else(|| legacy_cursor(&two["secondaryContents"]["sectionListRenderer"]))
}

fn legacy_cursor(container: &Value) -> Option<PageCursor> {
    continuation_token(container).map(|token| (token, ArtistCursorTransport::Query))
}

fn command_cursor(items: &[Value]) -> Option<PageCursor> {
    items
        .iter()
        .find_map(catalog::row_cursor)
        .map(|token| (token, ArtistCursorTransport::Json))
}

fn artist_shelf(section: &Value) -> Option<&Value> {
    [
        "musicCarouselShelfRenderer",
        "gridRenderer",
        "musicShelfRenderer",
        "musicPlaylistShelfRenderer",
    ]
    .into_iter()
    .find_map(|key| section.get(key))
}

fn shelf_items(shelf: &Value) -> Option<&[Value]> {
    shelf["contents"]
        .as_array()
        .or_else(|| shelf["items"].as_array())
        .map(Vec::as_slice)
}

fn append_shelf(shelf: &Value, rows: &mut Vec<CatalogRow>, token: &mut Option<PageCursor>) -> bool {
    let Some(items) = shelf_items(shelf) else {
        return false;
    };
    if token.is_none() {
        *token = legacy_cursor(shelf);
    }
    append_rows(items, rows, token);
    true
}

fn append_rows(items: &[Value], rows: &mut Vec<CatalogRow>, token: &mut Option<PageCursor>) {
    rows.extend(items.iter().filter_map(catalog::parse_row));
    if token.is_none() {
        *token = command_cursor(items);
    }
}

fn artist_shelf_link(shelf: &Value) -> Option<ArtistCatalogLink> {
    let header = &shelf["header"]["musicCarouselShelfBasicHeaderRenderer"];
    let titles = [&shelf["title"], &header["title"]];
    let title_endpoints = titles
        .into_iter()
        .flat_map(text_runs)
        .map(|run| &run["navigationEndpoint"]);
    [
        &shelf["bottomEndpoint"],
        &header["moreContentButton"]["buttonRenderer"]["navigationEndpoint"],
        &header["moreContentButton"]["buttonRenderer"]["command"],
    ]
    .into_iter()
    .chain(title_endpoints)
    .find_map(|endpoint| {
        let endpoint = &endpoint["browseEndpoint"];
        let id = endpoint["browseId"].as_str()?;
        let params = endpoint["params"]
            .as_str()
            .filter(|value| !value.trim().is_empty());
        let is_channel = id.strip_prefix("UC").is_some_and(is_catalog_browse_id);
        let is_playlist = id.strip_prefix("VL").is_some_and(is_catalog_browse_id);
        (is_playlist || (is_channel && params.is_some())).then(|| ArtistCatalogLink {
            browse_id: id.to_owned(),
            params: params.map(str::to_owned),
        })
    })
}
