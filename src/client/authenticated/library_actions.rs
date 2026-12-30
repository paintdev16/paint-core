use serde_json::{Value, json};

use super::{AuthenticatedClient, AuthenticatedError};
use crate::auth::SessionError;
use crate::library::{
    HistoryEntry, HistoryOccurrence, HistoryOccurrencesPage, HistoryRemovalToken,
};
use crate::{Error, is_catalog_browse_id, public_playlist_id};

#[cfg(test)]
mod tests;

impl AuthenticatedClient {
    /// Reads the account's history without merging separate plays of a track.
    /// Supply the previous page's continuation to read older plays.
    pub async fn history_occurrences_page(
        &self,
        continuation: Option<&str>,
    ) -> Result<HistoryOccurrencesPage, AuthenticatedError> {
        let response = match continuation {
            Some(cursor) => self.continue_browse(cursor).await?,
            None => {
                self.browse("FEmusic_history", Some("oggECgIIAQ%3D%3D"))
                    .await?
            }
        };
        let page = crate::parser::history::parse_history(&response)?;
        Ok(HistoryOccurrencesPage {
            occurrences: page
                .rows
                .into_iter()
                .map(|row| HistoryOccurrence {
                    entry: HistoryEntry {
                        track: row.track,
                        played_at: None,
                    },
                    removal_token: row
                        .feedback_token
                        .map(|feedback_token| HistoryRemovalToken {
                            feedback_token,
                            session: self.session.clone(),
                        }),
                })
                .collect(),
            continuation: page.continuation,
        })
    }

    /// Follows or unfollows one artist by the `UC` channel ID from the catalog.
    pub async fn set_artist_followed(
        &self,
        channel_id: &str,
        followed: bool,
    ) -> Result<(), AuthenticatedError> {
        if !channel_id
            .strip_prefix("UC")
            .is_some_and(is_catalog_browse_id)
        {
            return Err(Error::InvalidArtistId.into());
        }
        let path = if followed {
            "/youtubei/v1/subscription/subscribe"
        } else {
            "/youtubei/v1/subscription/unsubscribe"
        };
        self.post(path, json!({ "channelIds": [channel_id] }))
            .await?;
        Ok(())
    }

    /// Adds or removes a podcast show from the account's library.
    /// Pass the `MPSP…` browse ID returned by search or podcast details.
    pub async fn set_podcast_subscribed(
        &self,
        browse_id: &str,
        subscribed: bool,
    ) -> Result<(), AuthenticatedError> {
        let playlist_id = browse_id
            .strip_prefix("MPSP")
            .and_then(public_playlist_id)
            .filter(|id| id.starts_with("PL"))
            .ok_or(Error::InvalidConfig(
                "indica un ID válido de programa de podcast",
            ))?;
        self.set_collection_saved(playlist_id, subscribed).await
    }

    /// Saves or removes a playlist or album in the account's library.
    ///
    /// For an album, use its audio playlist ID (usually `OLAK5uy_…`).
    /// The album's `MPRE…` browse ID identifies its detail page.
    pub async fn set_collection_saved(
        &self,
        playlist_id: &str,
        saved: bool,
    ) -> Result<(), AuthenticatedError> {
        let playlist_id = public_playlist_id(playlist_id)
            .filter(|id| !id.starts_with("MPRE"))
            .ok_or(Error::InvalidPlaylistId)?;
        let path = if saved {
            "/youtubei/v1/like/like"
        } else {
            "/youtubei/v1/like/removelike"
        };
        self.post(path, json!({ "target": { "playlistId": playlist_id } }))
            .await?;
        Ok(())
    }

    /// Removes one playback history entry using its server-issued removal token.
    ///
    /// Obtain the token from `history_occurrences_page`.
    /// Returns true if YouTube Music reports processing the token.
    /// Reload open history views to observe the updated account data.
    pub async fn remove_history_item(
        &self,
        token: &HistoryRemovalToken,
    ) -> Result<bool, AuthenticatedError> {
        self.session.validate()?;
        if !self.session.matches(&token.session) {
            return Err(SessionError::DifferentSession.into());
        }
        let response = self
            .post(
                "/youtubei/v1/feedback",
                json!({ "feedbackTokens": [token.feedback_token] }),
            )
            .await?;
        Ok(response
            .pointer("/feedbackResponses/0/isProcessed")
            .and_then(Value::as_bool)
            == Some(true))
    }
}
