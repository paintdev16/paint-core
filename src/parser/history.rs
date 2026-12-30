use serde_json::Value;

use super::{Continuation, catalog::row_cursor, continuation_token, parse_track};
use crate::{Error, Track};

#[derive(Default)]
pub(crate) struct ParsedHistory {
    pub rows: Vec<ParsedHistoryRow>,
    pub continuation: Option<String>,
}

pub(crate) struct ParsedHistoryRow {
    pub track: Track,
    pub feedback_token: Option<String>,
}

pub(crate) fn parse_history(response: &Value) -> Result<ParsedHistory, Error> {
    for renderer in [
        "singleColumnBrowseResultsRenderer",
        "tabbedSearchResultsRenderer",
    ] {
        let section_list = &response["contents"][renderer]["tabs"][0]["tabRenderer"]["content"]["sectionListRenderer"];
        if section_list.is_object() {
            return parse_sections(section_list);
        }
    }

    let mut page = ParsedHistory::default();
    let mut found_actions = false;
    for actions in ["onResponseReceivedActions", "onResponseReceivedCommands"] {
        for items in response[actions]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|action| {
                action["appendContinuationItemsAction"]["continuationItems"].as_array()
            })
        {
            found_actions = true;
            for item in items {
                if let Some(shelf) = item.get("musicShelfRenderer") {
                    append_rows(&mut page, shelf)?;
                } else {
                    append_row(&mut page, item);
                }
            }
        }
    }
    if found_actions {
        return Ok(page);
    }

    let continuation = &response["continuationContents"];
    if let Some(shelf) = continuation.get("musicShelfContinuation") {
        append_rows(&mut page, shelf)?;
        return Ok(page);
    }
    parse_sections(&continuation["sectionListContinuation"])
}

fn parse_sections(section_list: &Value) -> Result<ParsedHistory, Error> {
    let sections = section_list["contents"]
        .as_array()
        .ok_or(Error::Compatibility)?;
    let mut page = ParsedHistory::default();
    let mut recognized = sections.is_empty();
    for section in sections {
        if let Some(shelf) = section.get("musicShelfRenderer") {
            append_rows(&mut page, shelf)?;
            recognized = true;
        } else if section["musicNotifierShelfRenderer"].is_object()
            || section["messageRenderer"].is_object()
            || section["itemSectionRenderer"]["contents"]
                .as_array()
                .is_some_and(|items| items.iter().any(|item| item["messageRenderer"].is_object()))
        {
            recognized = true;
        } else if let Some(Continuation(token)) = row_cursor(section) {
            page.continuation.get_or_insert(token);
            recognized = true;
        }
    }
    if !recognized {
        return Err(Error::Compatibility);
    }
    if let Some(Continuation(token)) = continuation_token(section_list) {
        page.continuation.get_or_insert(token);
    }
    Ok(page)
}

fn append_rows(page: &mut ParsedHistory, shelf: &Value) -> Result<(), Error> {
    let items = shelf["contents"].as_array().ok_or(Error::Compatibility)?;
    if let Some(Continuation(token)) = continuation_token(shelf) {
        page.continuation.get_or_insert(token);
    }
    for item in items {
        append_row(page, item);
    }
    Ok(())
}

fn append_row(page: &mut ParsedHistory, item: &Value) {
    if page.continuation.is_none() {
        page.continuation = row_cursor(item).map(|Continuation(token)| token);
    }
    if let Some(track) = parse_track(item) {
        let feedback_token =
            item["musicResponsiveListItemRenderer"]["menu"]["menuRenderer"]["items"]
                .as_array()
                .into_iter()
                .flatten()
                .map(|item| &item["menuServiceItemRenderer"])
                .find_map(|item| {
                    if item["icon"]["iconType"] != "REMOVE_FROM_HISTORY" {
                        return None;
                    }
                    item["serviceEndpoint"]["feedbackEndpoint"]["feedbackToken"]
                        .as_str()
                        .filter(|token| !token.trim().is_empty())
                        .map(str::to_owned)
                });
        page.rows.push(ParsedHistoryRow {
            track,
            feedback_token,
        });
    }
}
