use std::fmt;

use serde_json::{Value, json};

use super::{AuthenticatedClient, AuthenticatedError};
use crate::auth::{SessionError, SessionLease};
use crate::library::PlaylistSummary;
use crate::parser::joined_text;
use crate::{Error, public_playlist_id};

#[cfg(test)]
mod tests;

const EDIT_PATH: &str = "/youtubei/v1/browse/edit_playlist";

/// Controls who can vote on items in a playlist.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaylistVoting {
    Everyone,
    CollaboratorsOnly,
    Off,
}

/// An account's search-history suggestion, bound to the activation that retrieved it.
pub struct SearchHistorySuggestion {
    query: String,
    feedback_token: Option<String>,
    session: SessionLease,
}

impl SearchHistorySuggestion {
    pub fn query(&self) -> &str {
        &self.query
    }

    /// Whether YouTube Music supplied a removal action for this suggestion.
    pub fn can_remove(&self) -> bool {
        self.feedback_token.is_some()
    }
}

impl fmt::Debug for SearchHistorySuggestion {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("SearchHistorySuggestion")
            .field("can_remove", &self.can_remove())
            .finish_non_exhaustive()
    }
}

impl AuthenticatedClient {
    /// Adds all available items from one playlist to an existing destination.
    ///
    /// The server determines eligible items and duplicate handling. Reload existing views of
    /// the destination after the operation succeeds.
    pub async fn append_playlist(
        &self,
        destination_id: &str,
        source_id: &str,
    ) -> Result<(), AuthenticatedError> {
        let destination_id = public_playlist_id(destination_id).ok_or(Error::InvalidPlaylistId)?;
        let source_id = public_playlist_id(source_id).ok_or(Error::InvalidPlaylistId)?;
        if destination_id == source_id {
            return Err(
                Error::InvalidConfig("elige playlists de origen y destino distintas").into(),
            );
        }
        let response = self
            .post(
                EDIT_PATH,
                json!({
                    "playlistId": destination_id,
                    "actions": [{"action": "ACTION_ADD_PLAYLIST", "addedFullListId": source_id}],
                }),
            )
            .await?;
        require_confirmed_edit(&response)
    }

    /// Creates a private playlist populated with the source's items in one request.
    ///
    /// The title applies to the copy. Other metadata and visibility are set independently.
    pub async fn copy_playlist(
        &self,
        source_id: &str,
        title: &str,
    ) -> Result<PlaylistSummary, AuthenticatedError> {
        let source_id = public_playlist_id(source_id).ok_or(Error::InvalidPlaylistId)?;
        let title = title.trim();
        if title.is_empty() || title.chars().count() > 150 || title.contains(['<', '>']) {
            return Err(Error::InvalidConfig("indica un título válido para la playlist").into());
        }
        let response = self
            .post(
                "/youtubei/v1/playlist/create",
                json!({
                    "title": title,
                    "description": "",
                    "privacyStatus": "PRIVATE",
                    "sourcePlaylistId": source_id,
                }),
            )
            .await?;
        let id = response["playlistId"]
            .as_str()
            .and_then(public_playlist_id)
            .filter(|id| *id != source_id)
            .ok_or(AuthenticatedError::PlaylistMutationRejected)?;
        Ok(PlaylistSummary {
            browse_id: id.to_owned(),
            title: title.to_owned(),
        })
    }

    /// Sets the playlist's voting permission. Collaborators-only voting requires collaboration.
    pub async fn set_playlist_voting(
        &self,
        playlist_id: &str,
        mode: PlaylistVoting,
    ) -> Result<(), AuthenticatedError> {
        let playlist_id = public_playlist_id(playlist_id).ok_or(Error::InvalidPlaylistId)?;
        let permission = match mode {
            PlaylistVoting::Everyone => 1,
            PlaylistVoting::CollaboratorsOnly => 2,
            PlaylistVoting::Off => 3,
        };
        let response = self
            .post(
                EDIT_PATH,
                json!({
                    "playlistId": playlist_id,
                    "actions": [{
                        "action": "ACTION_SET_ALLOW_ITEM_VOTE",
                        "itemVotePermission": permission,
                    }],
                }),
            )
            .await?;
        require_confirmed_edit(&response)
    }

    /// Gets account history suggestions that YouTube Music surfaces for the given prefix.
    ///
    /// Pass an empty prefix to ask for unfiltered suggestions. The response is limited to
    /// suggestions surfaced by the server.
    pub async fn search_history_suggestions(
        &self,
        prefix: &str,
    ) -> Result<Vec<SearchHistorySuggestion>, AuthenticatedError> {
        let response = self
            .post(
                "/youtubei/v1/music/get_search_suggestions",
                json!({"input": prefix}),
            )
            .await?;
        let Some(contents) = response
            .as_object()
            .ok_or(Error::Compatibility)?
            .get("contents")
        else {
            return Ok(Vec::new());
        };
        let sections = contents.as_array().ok_or(Error::Compatibility)?;
        Ok(sections
            .iter()
            .filter_map(|section| {
                section["searchSuggestionsSectionRenderer"]["contents"].as_array()
            })
            .flatten()
            .filter_map(|item| item.get("historySuggestionRenderer"))
            .filter_map(|item| {
                let query = item
                    .pointer("/navigationEndpoint/searchEndpoint/query")
                    .and_then(Value::as_str)
                    .filter(|query| !query.trim().is_empty())
                    .map(str::to_owned)
                    .or_else(|| joined_text(&item["suggestion"]))?;
                let feedback_token = item
                    .pointer("/serviceEndpoint/feedbackEndpoint/feedbackToken")
                    .and_then(Value::as_str)
                    .filter(|token| !token.trim().is_empty())
                    .map(str::to_owned);
                Some(SearchHistorySuggestion {
                    query,
                    feedback_token,
                    session: self.session.clone(),
                })
            })
            .collect())
    }

    /// Removes one suggested query from search history using the activation that loaded it.
    ///
    /// Returns true only when the server reports processing the suggestion's removal.
    pub async fn remove_search_history_suggestion(
        &self,
        suggestion: &SearchHistorySuggestion,
    ) -> Result<bool, AuthenticatedError> {
        self.session.validate()?;
        if !self.session.matches(&suggestion.session) {
            return Err(SessionError::DifferentSession.into());
        }
        let Some(token) = suggestion.feedback_token.as_deref() else {
            return Ok(false);
        };
        let response = self
            .post("/youtubei/v1/feedback", json!({"feedbackTokens": [token]}))
            .await?;
        Ok(response
            .pointer("/feedbackResponses/0/isProcessed")
            .and_then(Value::as_bool)
            == Some(true))
    }
}

pub(super) fn require_confirmed_edit(response: &Value) -> Result<(), AuthenticatedError> {
    if response["status"].as_str() != Some("STATUS_SUCCEEDED") {
        return Err(AuthenticatedError::PlaylistMutationRejected);
    }
    Ok(())
}
