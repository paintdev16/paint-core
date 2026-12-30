use serde_json::Value;

use crate::{
    Error, PodcastEpisode, PodcastEpisodeResult, PodcastEpisodesContinuation, PodcastEpisodesPage,
    PodcastShow, SuggestionHit, is_catalog_browse_id, is_youtube_video_id,
};

use super::{browse, catalog, continuation_token, duration_seconds, joined_text, text_runs};

pub(crate) fn parse_show(body: &[u8], browse_id: &str) -> Result<PodcastShow, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let (primary, secondary) = browse::browse_sections(&response);
    let header = browse::find_header(
        &response,
        primary.into_iter().flatten(),
        &["musicResponsiveHeaderRenderer"],
    )
    .ok_or(Error::Compatibility)?;
    let shelf = secondary
        .or(primary)
        .into_iter()
        .flatten()
        .find_map(|section| section.get("musicShelfRenderer"))
        .ok_or(Error::Compatibility)?;
    let page = parse_shelf(shelf, browse_id)?;
    Ok(PodcastShow {
        browse_id: browse_id.to_owned(),
        title: joined_text(&header["title"]).ok_or(Error::Compatibility)?,
        author: joined_text(&header["straplineTextOne"]),
        description: header_description(header),
        thumbnails: browse::artwork(header),
        episodes: page.episodes,
        continuation: page.continuation,
    })
}

pub(crate) fn parse_episode(body: &[u8], video_id: &str) -> Result<PodcastEpisode, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    let (primary, secondary) = browse::browse_sections(&response);
    let header = browse::find_header(
        &response,
        primary.into_iter().flatten(),
        &["musicResponsiveHeaderRenderer"],
    )
    .ok_or(Error::Compatibility)?;
    let show = &header["straplineTextOne"];
    let progress = &header["progress"]["musicPlaybackProgressRenderer"];
    Ok(PodcastEpisode {
        episode: PodcastEpisodeResult {
            video_id: video_id.to_owned(),
            title: joined_text(&header["title"]).ok_or(Error::Compatibility)?,
            duration_seconds: progress_duration(progress),
            thumbnails: browse::artwork(header),
        },
        show_browse_id: text_runs(show).iter().find_map(|run| {
            run["navigationEndpoint"]["browseEndpoint"]["browseId"]
                .as_str()
                .filter(|id| id.strip_prefix("MPSP").is_some_and(is_catalog_browse_id))
                .map(str::to_owned)
        }),
        show_title: joined_text(show),
        published_text: joined_text(&header["subtitle"]),
        description: secondary
            .into_iter()
            .flatten()
            .find_map(|section| {
                joined_text(&section["musicDescriptionShelfRenderer"]["description"])
            })
            .or_else(|| header_description(header)),
        playback_progress_percent: progress["playbackProgressPercentage"]
            .as_u64()
            .filter(|percent| *percent <= 100)
            .map(|percent| percent as u8),
    })
}

fn header_description(header: &Value) -> Option<String> {
    let description = &header["description"];
    joined_text(&description["musicDescriptionShelfRenderer"]["description"])
        .or_else(|| joined_text(description))
}

fn progress_duration(progress: &Value) -> Option<u32> {
    let text = &progress["durationText"];
    text_runs(text)
        .iter()
        .rev()
        .filter_map(|run| run["text"].as_str())
        .find_map(duration_seconds)
        .or_else(|| text["simpleText"].as_str().and_then(duration_seconds))
}

pub(crate) fn parse_next(body: &[u8], browse_id: &str) -> Result<PodcastEpisodesPage, Error> {
    let response: Value = serde_json::from_slice(body).map_err(|_| Error::Decode)?;
    if let Some(shelf) = response["continuationContents"].get("musicShelfContinuation") {
        return parse_shelf(shelf, browse_id);
    }
    let rows = ["onResponseReceivedActions", "onResponseReceivedCommands"]
        .into_iter()
        .filter_map(|key| response[key].as_array())
        .flatten()
        .find_map(|action| action["appendContinuationItemsAction"]["continuationItems"].as_array())
        .ok_or(Error::Compatibility)?;
    Ok(parse_rows(rows, browse_id, None))
}

fn parse_shelf(shelf: &Value, browse_id: &str) -> Result<PodcastEpisodesPage, Error> {
    let rows = shelf["contents"].as_array().ok_or(Error::Compatibility)?;
    Ok(parse_rows(rows, browse_id, continuation_token(shelf)))
}

fn parse_rows(
    rows: &[Value],
    browse_id: &str,
    token: Option<crate::Continuation>,
) -> PodcastEpisodesPage {
    let continuation = token.or_else(|| rows.iter().find_map(catalog::row_cursor));
    PodcastEpisodesPage {
        episodes: rows
            .iter()
            .filter_map(|row| {
                multi_row_episode(row).or_else(|| match super::parse_suggestion_hit(row)? {
                    SuggestionHit::PodcastEpisode(episode) => Some(episode),
                    _ => None,
                })
            })
            .collect(),
        continuation: continuation.map(|token| PodcastEpisodesContinuation {
            browse_id: browse_id.to_owned(),
            token: token.0,
        }),
    }
}

pub(super) fn multi_row_episode(row: &Value) -> Option<PodcastEpisodeResult> {
    let row = row.get("musicMultiRowListItemRenderer")?;
    let video_id = row["onTap"]["watchEndpoint"]["videoId"]
        .as_str()
        .filter(|id| is_youtube_video_id(id))
        .or_else(|| {
            text_runs(&row["title"]).iter().find_map(|run| {
                run["navigationEndpoint"]["browseEndpoint"]["browseId"]
                    .as_str()?
                    .strip_prefix("MPED")
                    .filter(|id| is_youtube_video_id(id))
            })
        })?;
    let progress = &row["playbackProgress"]["musicPlaybackProgressRenderer"];
    Some(PodcastEpisodeResult {
        video_id: video_id.to_owned(),
        title: joined_text(&row["title"])?,
        duration_seconds: progress_duration(progress),
        thumbnails: browse::artwork(row),
    })
}
