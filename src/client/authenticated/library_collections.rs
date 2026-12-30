use std::fmt;

use serde_json::{Value, json};

use super::{AuthenticatedClient, AuthenticatedError};
use crate::auth::{SessionError, SessionLease};
use crate::parser::{joined_text, parse_thumbnails, parse_track};
use crate::{
    Error, PodcastEpisodeResult, PodcastShowResult, Track, TrackThumbnail, is_album_browse_id,
    is_catalog_browse_id, is_youtube_video_id, public_playlist_id,
};

mod sorting;
pub use sorting::{LibrarySortMenu, LibrarySortOption};

#[cfg(test)]
mod tests;

/// The account collections served by dedicated authenticated browse routes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum LibraryCollectionKind {
    Songs,
    Albums,
    FollowedArtists,
    Podcasts,
    SavedEpisodes,
    UploadedSongs,
}

impl LibraryCollectionKind {
    fn browse_id(self) -> &'static str {
        match self {
            Self::Songs => "FEmusic_liked_videos",
            Self::Albums => "FEmusic_liked_albums",
            Self::FollowedArtists => "FEmusic_library_corpus_artists",
            Self::Podcasts => "FEmusic_library_non_music_audio_list",
            Self::SavedEpisodes => "VLSE",
            Self::UploadedSongs => "FEmusic_library_privately_owned_tracks",
        }
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub struct LibraryCollectionPage {
    pub kind: LibraryCollectionKind,
    pub items: Vec<LibraryCollectionItem>,
    pub continuation: Option<LibraryCollectionCursor>,
    /// The sort menu, when returned by YouTube Music for this page.
    pub sort: Option<LibrarySortMenu>,
}

/// Opaque continuation valid only for the account activation that obtained it.
#[derive(Clone)]
pub struct LibraryCollectionCursor {
    kind: LibraryCollectionKind,
    continuation: CollectionContinuation,
    session: SessionLease,
    retain_collection_context: bool,
}

impl fmt::Debug for LibraryCollectionCursor {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LibraryCollectionCursor")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}

#[derive(Debug)]
#[non_exhaustive]
pub enum LibraryCollectionItem {
    Song(LibrarySong),
    Album(LibraryAlbum),
    Artist(LibraryArtist),
    Podcast(PodcastShowResult),
    Episode(LibrarySavedEpisode),
    UploadedSong(UploadedSong),
}

/// A privately uploaded track and the service ID needed to remove it.
#[derive(Debug)]
#[non_exhaustive]
pub struct UploadedSong {
    pub entity_id: String,
    pub track: Track,
}

#[derive(Debug)]
#[non_exhaustive]
pub struct LibrarySong {
    pub track: Track,
    pub actions: LibrarySongActions,
}

/// One occurrence of a saved podcast episode.
#[derive(Debug)]
#[non_exhaustive]
pub struct LibrarySavedEpisode {
    pub episode: PodcastEpisodeResult,
    /// Available when the service supplies a removal action for this occurrence.
    pub removal: Option<LibraryEpisodeRemoval>,
}

/// Opaque permission to remove one occurrence in the active account.
pub struct LibraryEpisodeRemoval {
    video_id: String,
    set_video_id: String,
    session: SessionLease,
}

impl fmt::Debug for LibraryEpisodeRemoval {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LibraryEpisodeRemoval")
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LibraryAlbum {
    pub browse_id: String,
    /// Playlist identifier usable with `AuthenticatedClient::set_collection_saved`.
    pub playlist_id: Option<String>,
    pub title: String,
    pub subtitle: Option<String>,
    pub thumbnails: Vec<TrackThumbnail>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct LibraryArtist {
    pub channel_id: String,
    pub title: String,
    pub subtitle: Option<String>,
    pub thumbnails: Vec<TrackThumbnail>,
}

/// The bookmark state and actions issued for a song by the current account.
#[derive(Debug, Default)]
#[non_exhaustive]
pub struct LibrarySongActions {
    pub saved: Option<bool>,
    pub add: Option<LibrarySongAction>,
    pub remove: Option<LibrarySongAction>,
}

/// An opaque bookmark action bound to the session that read the song's menu.
pub struct LibrarySongAction {
    token: String,
    session: SessionLease,
}

impl fmt::Debug for LibrarySongAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LibrarySongAction")
            .finish_non_exhaustive()
    }
}

#[derive(Clone, PartialEq, Eq)]
enum CollectionContinuation {
    Body(String),
    Query(String),
}

impl AuthenticatedClient {
    /// Reads the first page of an authenticated collection at the service's default sort order.
    /// Choose `Songs` for library bookmarks and `load_favorite_tracks` for likes.
    pub async fn library_collection(
        &self,
        kind: LibraryCollectionKind,
    ) -> Result<LibraryCollectionPage, AuthenticatedError> {
        let response = self.browse(kind.browse_id(), None).await?;
        self.parse_library_collection(&response, kind, None, false)
    }

    /// Reads one continuation page using the account activation that obtained the cursor.
    pub async fn next_library_collection(
        &self,
        cursor: &LibraryCollectionCursor,
    ) -> Result<LibraryCollectionPage, AuthenticatedError> {
        self.require_library_session(&cursor.session)?;
        let response = match &cursor.continuation {
            CollectionContinuation::Body(token) if cursor.retain_collection_context => {
                self.post(
                    "/youtubei/v1/browse",
                    json!({"browseId": cursor.kind.browse_id(), "continuation": token}),
                )
                .await?
            }
            CollectionContinuation::Body(token) => self.continue_browse(token).await?,
            CollectionContinuation::Query(token) => {
                let token = decode_query_token(token);
                self.post_with_query(
                    "/youtubei/v1/browse",
                    json!({"browseId": cursor.kind.browse_id()}),
                    &[("ctoken", &token), ("continuation", &token)],
                )
                .await?
            }
        };
        self.parse_library_collection(
            &response,
            cursor.kind,
            Some(&cursor.continuation),
            cursor.retain_collection_context,
        )
    }

    fn parse_library_collection(
        &self,
        response: &Value,
        kind: LibraryCollectionKind,
        previous_cursor: Option<&CollectionContinuation>,
        retain_collection_context: bool,
    ) -> Result<LibraryCollectionPage, AuthenticatedError> {
        let rows = CollectionRows::parse(response)?;
        if rows
            .continuation
            .as_ref()
            .is_some_and(|next| Some(next) == previous_cursor)
        {
            return Err(Error::Compatibility.into());
        }
        let items = rows
            .items
            .into_iter()
            .filter_map(|item| match kind {
                LibraryCollectionKind::Songs => {
                    let track = parse_track(item)?;
                    if !is_youtube_video_id(&track.video_id) {
                        return None;
                    }
                    Some(LibraryCollectionItem::Song(LibrarySong {
                        track,
                        actions: self.song_library_actions(item),
                    }))
                }
                LibraryCollectionKind::Albums => {
                    parse_album(item).map(LibraryCollectionItem::Album)
                }
                LibraryCollectionKind::FollowedArtists => {
                    parse_artist(item).map(LibraryCollectionItem::Artist)
                }
                LibraryCollectionKind::Podcasts => {
                    parse_podcast(item).map(LibraryCollectionItem::Podcast)
                }
                LibraryCollectionKind::SavedEpisodes => {
                    let episode = parse_episode(item)?;
                    let removal = episode_removal_id(item, &episode.video_id).map(|set_video_id| {
                        LibraryEpisodeRemoval {
                            video_id: episode.video_id.clone(),
                            set_video_id: set_video_id.to_owned(),
                            session: self.session.clone(),
                        }
                    });
                    Some(LibraryCollectionItem::Episode(LibrarySavedEpisode {
                        episode,
                        removal,
                    }))
                }
                LibraryCollectionKind::UploadedSongs => {
                    parse_uploaded_song(item).map(LibraryCollectionItem::UploadedSong)
                }
            })
            .collect();
        Ok(LibraryCollectionPage {
            kind,
            items,
            continuation: rows
                .continuation
                .map(|continuation| LibraryCollectionCursor {
                    kind,
                    continuation,
                    session: self.session.clone(),
                    retain_collection_context,
                }),
            sort: sorting::parse_sort_menu(response, kind, &self.session),
        })
    }

    /// Reads the library bookmark menu for a track from an authenticated album.
    /// Returns no actions if the track is absent or YouTube Music omits its bookmark controls.
    pub async fn album_song_library_actions(
        &self,
        album_browse_id: &str,
        video_id: &str,
    ) -> Result<Option<LibrarySongActions>, AuthenticatedError> {
        if !is_album_browse_id(album_browse_id) {
            return Err(Error::InvalidAlbumId.into());
        }
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        let response = self.browse(album_browse_id, None).await?;
        let rows = CollectionRows::parse(&response)?;
        Ok(rows.items.into_iter().find_map(|item| {
            let track = parse_track(item)?;
            if track.video_id != video_id {
                return None;
            }
            let actions = self.song_library_actions(item);
            (actions.saved.is_some() || actions.add.is_some() || actions.remove.is_some())
                .then_some(actions)
        }))
    }

    /// Applies a previously issued add or remove bookmark action.
    /// Returns true when the server reports that it processed the action.
    pub async fn apply_song_library_action(
        &self,
        action: &LibrarySongAction,
    ) -> Result<bool, AuthenticatedError> {
        self.require_library_session(&action.session)?;
        let response = self
            .post(
                "/youtubei/v1/feedback",
                json!({"feedbackTokens": [action.token]}),
            )
            .await?;
        Ok(response["feedbackResponses"][0]["isProcessed"].as_bool() == Some(true))
    }

    /// Adds a podcast episode to the account's Saved Episodes playlist.
    pub async fn save_podcast_episode(&self, video_id: &str) -> Result<(), AuthenticatedError> {
        if !is_youtube_video_id(video_id) {
            return Err(Error::InvalidVideoId.into());
        }
        self.edit_saved_episodes(json!({
            "action": "ACTION_ADD_VIDEO",
            "addedVideoId": video_id,
            "dedupeOption": "DEDUPE_OPTION_SKIP",
        }))
        .await
    }

    /// Removes just the saved episode occurrence represented by the issued action.
    /// Reload the Saved Episodes page to see the updated playlist.
    pub async fn remove_saved_podcast_episode(
        &self,
        removal: &LibraryEpisodeRemoval,
    ) -> Result<(), AuthenticatedError> {
        self.require_library_session(&removal.session)?;
        self.edit_saved_episodes(json!({
            "action": "ACTION_REMOVE_VIDEO",
            "removedVideoId": removal.video_id,
            "setVideoId": removal.set_video_id,
        }))
        .await
    }

    async fn edit_saved_episodes(&self, action: Value) -> Result<(), AuthenticatedError> {
        let response = self
            .post(
                "/youtubei/v1/browse/edit_playlist",
                json!({"playlistId": "SE", "actions": [action]}),
            )
            .await?;
        if response["status"].as_str() != Some("STATUS_SUCCEEDED") {
            return Err(AuthenticatedError::PlaylistMutationRejected);
        }
        Ok(())
    }

    fn song_library_actions(&self, item: &Value) -> LibrarySongActions {
        let to_action = |value: &Value| {
            value["feedbackEndpoint"]["feedbackToken"]
                .as_str()
                .filter(|value| !value.trim().is_empty())
                .map(|value| LibrarySongAction {
                    token: value.to_owned(),
                    session: self.session.clone(),
                })
        };
        let row = &item["musicResponsiveListItemRenderer"];
        for entry in row["menu"]["menuRenderer"]["items"]
            .as_array()
            .into_iter()
            .flatten()
        {
            if let Some(toggle) = entry.get("toggleMenuServiceItemRenderer") {
                let default = &toggle["defaultServiceEndpoint"];
                let toggled = &toggle["toggledServiceEndpoint"];
                match toggle["defaultIcon"]["iconType"].as_str() {
                    Some("BOOKMARK_BORDER") => {
                        return LibrarySongActions {
                            saved: toggle["isToggled"].as_bool(),
                            add: to_action(default),
                            remove: to_action(toggled),
                        };
                    }
                    Some("BOOKMARK") => {
                        return LibrarySongActions {
                            saved: Some(true),
                            add: to_action(toggled),
                            remove: to_action(default),
                        };
                    }
                    _ => {}
                }
            } else if let Some(action) = entry.get("menuServiceItemRenderer") {
                let service = &action["serviceEndpoint"];
                match action["icon"]["iconType"].as_str() {
                    Some("BOOKMARK_BORDER") => {
                        return LibrarySongActions {
                            saved: Some(false),
                            add: to_action(service),
                            remove: None,
                        };
                    }
                    Some("BOOKMARK") => {
                        return LibrarySongActions {
                            saved: Some(true),
                            add: None,
                            remove: to_action(service),
                        };
                    }
                    _ => {}
                }
            }
        }
        LibrarySongActions::default()
    }

    fn require_library_session(&self, session: &SessionLease) -> Result<(), AuthenticatedError> {
        self.session.validate()?;
        if !self.session.matches(session) {
            return Err(SessionError::DifferentSession.into());
        }
        Ok(())
    }
}

fn decode_query_token(token: &str) -> std::borrow::Cow<'_, str> {
    if !token.contains('%') {
        return std::borrow::Cow::Borrowed(token);
    }
    // Legacy browse cursors may arrive percent-encoded already. Decode one
    // layer before passing the opaque value to reqwest's query encoder.
    let mut input = token.as_bytes();
    let mut decoded = Vec::with_capacity(input.len());
    while let Some((&byte, rest)) = input.split_first() {
        let escape = rest
            .first_chunk::<2>()
            .filter(|digits| byte == b'%' && digits.iter().all(u8::is_ascii_hexdigit))
            .and_then(|digits| u8::from_str_radix(std::str::from_utf8(digits).ok()?, 16).ok());
        if let Some(value) = escape {
            decoded.push(value);
            input = &rest[2..];
        } else {
            decoded.push(byte);
            input = rest;
        }
    }
    String::from_utf8(decoded).map_or(std::borrow::Cow::Borrowed(token), std::borrow::Cow::Owned)
}

#[derive(Default)]
struct CollectionRows<'a> {
    items: Vec<&'a Value>,
    continuation: Option<CollectionContinuation>,
    recognized: bool,
}

impl<'a> CollectionRows<'a> {
    fn parse(response: &'a Value) -> Result<Self, Error> {
        let mut page = Self::default();
        let contents = &response["contents"];
        for columns in [
            "singleColumnBrowseResultsRenderer",
            "twoColumnBrowseResultsRenderer",
        ] {
            let columns = &contents[columns];
            if let Some(tabs) = columns["tabs"].as_array() {
                let tab = tabs
                    .iter()
                    .find(|tab| tab["tabRenderer"]["selected"] == true)
                    .or_else(|| tabs.first());
                if let Some(tab) = tab {
                    page.visit(&tab["tabRenderer"]["content"]);
                }
            }
            page.visit(&columns["secondaryContents"]);
        }
        page.visit(contents);
        page.visit(&response["continuationContents"]);
        for field in ["onResponseReceivedActions", "onResponseReceivedCommands"] {
            for action in response[field].as_array().into_iter().flatten() {
                for renderer in [
                    "appendContinuationItemsAction",
                    "reloadContinuationItemsCommand",
                ] {
                    if let Some(items) = action[renderer]["continuationItems"].as_array() {
                        page.recognized = true;
                        for item in items {
                            page.visit(item);
                        }
                    }
                }
            }
        }
        page.recognized.then_some(page).ok_or(Error::Compatibility)
    }

    fn visit(&mut self, item: &'a Value) {
        for (renderer, field) in [
            ("sectionListRenderer", "contents"),
            ("sectionListContinuation", "contents"),
            ("itemSectionRenderer", "contents"),
            ("musicShelfRenderer", "contents"),
            ("musicShelfContinuation", "contents"),
            ("musicPlaylistShelfRenderer", "contents"),
            ("musicPlaylistShelfContinuation", "contents"),
            ("gridRenderer", "items"),
            ("gridContinuation", "items"),
        ] {
            let container = &item[renderer];
            if let Some(items) = container[field].as_array() {
                self.recognized = true;
                for row in items {
                    self.visit(row);
                }
                if self.continuation.is_none() {
                    self.continuation = container["continuations"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .find_map(|row| {
                            row["nextContinuationData"]["continuation"]
                                .as_str()
                                .filter(|token| !token.trim().is_empty())
                                .map(|token| CollectionContinuation::Query(token.to_owned()))
                        });
                }
                return;
            }
        }
        if [
            "musicResponsiveListItemRenderer",
            "musicTwoRowItemRenderer",
            "musicMultiRowListItemRenderer",
        ]
        .into_iter()
        .any(|renderer| item[renderer].is_object())
        {
            self.recognized = true;
            self.items.push(item);
        } else if item["musicNotifierShelfRenderer"].is_object()
            || item["messageRenderer"].is_object()
        {
            self.recognized = true;
        } else if let Some(token) = continuation_item_token(item) {
            self.recognized = true;
            self.continuation
                .get_or_insert_with(|| CollectionContinuation::Body(token.to_owned()));
        }
    }
}

fn continuation_item_token(item: &Value) -> Option<&str> {
    let endpoint = &item["continuationItemRenderer"]["continuationEndpoint"];
    endpoint["continuationCommand"]["token"]
        .as_str()
        .or_else(|| {
            endpoint["commandExecutorCommand"]["commands"]
                .as_array()?
                .iter()
                .find_map(|command| {
                    let continuation = &command["continuationCommand"];
                    (continuation["request"] == "CONTINUATION_REQUEST_TYPE_BROWSE")
                        .then(|| continuation["token"].as_str())
                        .flatten()
                })
        })
        .filter(|token| !token.trim().is_empty())
}

fn card_browse_id(card: &Value) -> Option<&str> {
    card["navigationEndpoint"]["browseEndpoint"]["browseId"]
        .as_str()
        .or_else(|| {
            card["title"]["runs"]
                .as_array()?
                .iter()
                .find_map(|run| run["navigationEndpoint"]["browseEndpoint"]["browseId"].as_str())
        })
}

fn thumbnails(card: &Value) -> Vec<TrackThumbnail> {
    let field = card.get("thumbnailRenderer").unwrap_or(&card["thumbnail"]);
    parse_thumbnails(field)
}

fn parse_album(item: &Value) -> Option<LibraryAlbum> {
    let card = item.get("musicTwoRowItemRenderer")?;
    let browse_id = card_browse_id(card)?;
    if !is_album_browse_id(browse_id) {
        return None;
    }
    let is_album_playlist = |id: &str| {
        id.strip_prefix("OLAK5uy_")
            .is_some_and(is_catalog_browse_id)
    };
    let playlist_id = card["menu"]["menuRenderer"]["items"]
        .as_array()
        .into_iter()
        .flatten()
        .flat_map(|entry| {
            let navigation = &entry["menuNavigationItemRenderer"]["navigationEndpoint"];
            let service = &entry["menuServiceItemRenderer"]["serviceEndpoint"];
            [
                navigation["watchPlaylistEndpoint"]["playlistId"].as_str(),
                navigation["watchEndpoint"]["playlistId"].as_str(),
                service["playlistEditEndpoint"]["playlistId"].as_str(),
            ]
            .into_iter()
            .flatten()
        })
        .find(|id| is_album_playlist(id))
        .or_else(|| is_album_playlist(browse_id).then_some(browse_id))
        .map(str::to_owned);
    Some(LibraryAlbum {
        browse_id: browse_id.to_owned(),
        playlist_id,
        title: joined_text(&card["title"])?,
        subtitle: joined_text(&card["subtitle"]),
        thumbnails: thumbnails(card),
    })
}

fn parse_artist(item: &Value) -> Option<LibraryArtist> {
    let row = item.get("musicResponsiveListItemRenderer")?;
    let channel_id = card_browse_id(row)?;
    if !channel_id
        .strip_prefix("UC")
        .is_some_and(is_catalog_browse_id)
    {
        return None;
    }
    let text = |index: usize| {
        joined_text(&row["flexColumns"][index]["musicResponsiveListItemFlexColumnRenderer"]["text"])
    };
    Some(LibraryArtist {
        channel_id: channel_id.to_owned(),
        title: text(0)?,
        subtitle: text(1),
        thumbnails: thumbnails(row),
    })
}

fn parse_podcast(item: &Value) -> Option<PodcastShowResult> {
    let card = item.get("musicTwoRowItemRenderer")?;
    let browse_id = card_browse_id(card)?;
    if !browse_id
        .strip_prefix("MPSP")
        .is_some_and(is_catalog_browse_id)
    {
        return None;
    }
    Some(PodcastShowResult {
        browse_id: browse_id.to_owned(),
        title: joined_text(&card["title"])?,
        thumbnails: thumbnails(card),
    })
}

fn parse_episode(item: &Value) -> Option<PodcastEpisodeResult> {
    if let Some(row) = item.get("musicMultiRowListItemRenderer") {
        let video_id = row["onTap"]["watchEndpoint"]["videoId"]
            .as_str()
            .or_else(|| card_browse_id(row)?.strip_prefix("MPED"))?;
        return is_youtube_video_id(video_id)
            .then(|| {
                Some(PodcastEpisodeResult {
                    video_id: video_id.to_owned(),
                    title: joined_text(&row["title"])?,
                    duration_seconds: None,
                    thumbnails: thumbnails(row),
                })
            })
            .flatten();
    }
    let track = parse_track(item)?;
    is_youtube_video_id(&track.video_id).then_some(PodcastEpisodeResult {
        video_id: track.video_id,
        title: track.title,
        duration_seconds: track.duration_seconds,
        thumbnails: track.thumbnails,
    })
}

fn parse_uploaded_song(item: &Value) -> Option<UploadedSong> {
    let track = parse_track(item)?;
    let entity_id = find_upload_entity_id(item)?;
    (entity_id.starts_with("t_po_")
        && entity_id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
    .then(|| UploadedSong {
        entity_id: entity_id.to_owned(),
        track,
    })
}

fn find_upload_entity_id(value: &Value) -> Option<&str> {
    match value {
        Value::Object(fields) => fields
            .get("musicDeletePrivatelyOwnedEntityCommand")
            .and_then(|command| command["entityId"].as_str())
            .or_else(|| fields.values().find_map(find_upload_entity_id)),
        Value::Array(values) => values.iter().find_map(find_upload_entity_id),
        _ => None,
    }
}

fn episode_removal_id<'a>(item: &'a Value, video_id: &str) -> Option<&'a str> {
    let row = item
        .get("musicResponsiveListItemRenderer")
        .or_else(|| item.get("musicMultiRowListItemRenderer"))?;
    row["menu"]["menuRenderer"]["items"]
        .as_array()?
        .iter()
        .find_map(|entry| {
            let edit = &entry["menuServiceItemRenderer"]["serviceEndpoint"]["playlistEditEndpoint"];
            if edit.get("playlistId").is_some_and(|playlist| {
                playlist.as_str().and_then(public_playlist_id) != Some("SE")
            }) {
                return None;
            }
            edit["actions"].as_array()?.iter().find_map(|action| {
                if action["action"] != "ACTION_REMOVE_VIDEO" || action["removedVideoId"] != video_id
                {
                    return None;
                }
                action["setVideoId"]
                    .as_str()
                    .filter(|id| !id.trim().is_empty())
            })
        })
}
