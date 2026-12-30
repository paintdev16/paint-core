use reqwest::Url;
use serde_json::{Value, json};

use super::{AuthenticatedClient, AuthenticatedError, UnauthorizedPolicy};
use crate::{Error, public_playlist_id};

#[cfg(test)]
mod tests;

const EDIT_PATH: &str = "/youtubei/v1/browse/edit_playlist";

impl AuthenticatedClient {
    /// Enables collaboration and returns the invitation URL from YouTube Music.
    ///
    /// The account must own the playlist and YouTube Music requires shareable visibility.
    /// Use `edit_playlist_metadata` to change visibility explicitly if needed.
    pub async fn enable_playlist_collaboration(
        &self,
        playlist_id: &str,
    ) -> Result<String, AuthenticatedError> {
        let playlist_id = public_playlist_id(playlist_id).ok_or(Error::InvalidPlaylistId)?;
        let response = self
            .post(
                EDIT_PATH,
                json!({
                    "playlistId": playlist_id,
                    "actions": [{"action": "ACTION_CREATE_COLLABORATION_INVITE_LINK"}],
                }),
            )
            .await?;
        require_success(&response)?;
        response["collaborationInviteLink"]
            .as_str()
            .filter(|link| parse_invitation(link).is_some_and(|(id, _)| id == playlist_id))
            .map(str::to_owned)
            .ok_or(AuthenticatedError::PlaylistMutationRejected)
    }

    /// Closes an owned playlist to collaboration.
    pub async fn disable_playlist_collaboration(
        &self,
        playlist_id: &str,
    ) -> Result<(), AuthenticatedError> {
        let playlist_id = public_playlist_id(playlist_id).ok_or(Error::InvalidPlaylistId)?;
        let response = self
            .post(
                EDIT_PATH,
                json!({
                    "playlistId": playlist_id,
                    "actions": [{
                        "action": "ACTION_SET_CLOSED_TO_CONTRIBUTIONS",
                        "closedToContributions": true,
                    }],
                }),
            )
            .await?;
        require_success(&response)
    }

    /// Accepts a direct YouTube Music playlist invitation URL in the active account.
    pub async fn join_collaborative_playlist(
        &self,
        invitation_url: &str,
    ) -> Result<(), AuthenticatedError> {
        let (playlist_id, token) = parse_invitation(invitation_url).ok_or(Error::InvalidConfig(
            "indica un enlace de invitación de YouTube Music válido",
        ))?;
        // YouTube Music may return 401 when this account is already a collaborator.
        let response = self.post_with_unauthorized_policy(EDIT_PATH, json!({
            "playlistId": playlist_id,
            "actions": [{"action": "ACTION_JOIN_COLLABORATION", "joinCollaborationToken": token}],
        }), UnauthorizedPolicy::PreserveSession).await?;
        require_success(&response)
    }
}

fn require_success(response: &Value) -> Result<(), AuthenticatedError> {
    if response["status"].as_str() != Some("STATUS_SUCCEEDED") {
        return Err(AuthenticatedError::PlaylistMutationRejected);
    }
    Ok(())
}

fn parse_invitation(input: &str) -> Option<(String, String)> {
    let url = Url::parse(input.trim()).ok()?;
    if url.scheme() != "https"
        || !matches!(
            url.host_str(),
            Some("music.youtube.com" | "www.youtube.com" | "youtube.com")
        )
        || url.path() != "/playlist"
        || url.port().is_some()
        || !url.username().is_empty()
        || url.password().is_some()
    {
        return None;
    }
    let mut playlist_id = None;
    let mut token = None;
    for (name, value) in url.query_pairs() {
        let target = match name.as_ref() {
            "list" => &mut playlist_id,
            "jct" => &mut token,
            _ => continue,
        };
        if target.replace(value.into_owned()).is_some() {
            return None;
        }
    }
    let playlist_id = playlist_id?;
    let playlist_id = public_playlist_id(&playlist_id)?.to_owned();
    let token = token.filter(|token| {
        !token.is_empty()
            && !token
                .chars()
                .any(|character| character.is_whitespace() || character.is_control())
    })?;
    Some((playlist_id, token))
}
